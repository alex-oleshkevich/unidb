use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::searchable_list::SearchableVec;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, FocusHandle,
    Focusable as _, FontWeight, Global, Hsla, InteractiveElement as _, IntoElement, Keystroke,
    KeystrokeEvent, MouseDownEvent, ParentElement as _, PathPromptOptions, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, WeakEntity, Window,
    WindowBounds, div, px, size,
};
use rever_ui::{Palette, icon_button, title_bar};

use super::clipboard::watch_kit_copies;
use super::controls::{SMALL_TEXT, segments, small, text_input};
use super::grid::short;
use super::keys::{self, COMMANDS, ChosenKeys, Command};
use super::preferences::{self, Preferences};
use super::saves::Saves;
use super::window_controls::window_controls;
use super::{APP_ID, CloseWindow, Runtime, theme};
use crate::local::State;
use crate::project::{Project, described};
use crate::secrets::{self, SecretError};
use crate::settings::{
    Control, Layer, MAX_TEXT_CHARS, Origin, Page, SPECS, Setting, Settings, Spec, Value, matches,
    search,
};
use crate::visible::visible;

const WIDTH: f32 = 860.;
const HEIGHT: f32 = 560.;
const PAGES_WIDTH: f32 = 148.;
const LABEL_WIDTH: f32 = 140.;
const CONTROL_WIDTH: f32 = 220.;
const MAX_PROJECTS: usize = 100;
const MAX_ACCOUNT_CHARS: usize = 2_000;
const FIRST_FONT: &str = "Default";

#[derive(Clone)]
pub struct OpenProject {
    pub name: SharedString,
    pub project: Arc<Mutex<Project>>,
    pub settings: Entity<Settings>,
    pub saves: Saves,
}

#[derive(Default)]
struct Slot(Option<(AnyWindowHandle, WeakEntity<SettingsWindow>)>);

impl Global for Slot {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    User,
    Project,
}

// A password in the keyring, without the password
struct Stored {
    account: String,
    name: String,
    detail: String,
    is_forgotten: bool,
    // Why it was not forgotten
    error: Option<SharedString>,
}

enum Passwords {
    Unread,
    Reading,
    Known(Vec<Stored>),
    Failed(SharedString),
}

struct Recording {
    command: &'static Command,
    _keys: Subscription,
}

// What was typed or chosen for a setting and is not saved
struct Unsaved {
    setting: Setting,
    refusal: Option<String>,
    // Closing was refused once with this one on the screen
    is_told: bool,
}

enum Field {
    Text(Entity<InputState>),
    Font(Entity<SelectState<SearchableVec<SharedString>>>),
}

pub struct SettingsWindow {
    project: Option<OpenProject>,
    scope: Scope,
    page: Page,
    search: Entity<InputState>,
    fields: HashMap<&'static str, Field>,
    unsaved: Vec<Unsaved>,
    error: Option<SharedString>,
    recording: Option<Recording>,
    // The key of a command that was not taken, and why
    refused: Option<(&'static str, String)>,
    passwords: Passwords,
    focus: FocusHandle,
    _fields: Vec<Subscription>,
    _project: Option<Subscription>,
    _passwords: Option<Task<()>>,
}

// One for the program. From another project it shows that one
pub fn open(project: Option<OpenProject>, cx: &mut App) {
    let known = cx.default_global::<Slot>().0.clone();
    if let Some((window, view)) = known {
        let is_shown = window.update(cx, |_, window, cx| {
            window.activate_window();
            view.update(cx, |view, cx| {
                view.save_fields(window, cx);
                view.bind(project.clone(), window, cx);
            })
        });
        if matches!(is_shown, Ok(Ok(()))) {
            return;
        }
    }

    let mut options = rever_ui::window_options(APP_ID, "Settings", cx);
    options.window_bounds = Some(WindowBounds::Windowed(Bounds::centered(
        None,
        size(px(WIDTH), px(HEIGHT)),
        cx,
    )));
    #[cfg(target_os = "linux")]
    {
        options.kind = gpui_kit::WindowKind::Floating;
    }
    gpui_kit::open_window(options, cx, move |window, cx| {
        theme::follow(window, cx);
        let view = cx.new(|cx| SettingsWindow::new(project, window, cx));
        cx.set_global(Slot(Some((window.window_handle(), view.downgrade()))));
        view
    })
    .detach();
}

// The settings stay, and are shown, when closing would drop a typed value they have not said so of.
// `closes` is whose project window closes, None for the whole program
pub fn hold(closes: Option<&Entity<Settings>>, cx: &mut App) -> bool {
    let Some((window, view)) = cx.default_global::<Slot>().0.clone() else {
        return false;
    };

    window
        .update(cx, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.save_fields(window, cx);
                // Another project window keeps the settings open, and only loses its own side
                let is_its_side = |closes: &Entity<Settings>| {
                    let project = view.project.as_ref();
                    view.scope == Scope::Project
                        && project.is_some_and(|project| project.settings == *closes)
                };
                match closes {
                    Some(closes) if !is_its_side(closes) => false,
                    _ => view.hold(closes.is_some(), window, cx),
                }
            })
            .unwrap_or(false)
        })
        .unwrap_or(false)
}

// The caret can still be in a field when another window closes or the program quits
pub fn save_fields(cx: &mut App) {
    let Some((window, view)) = cx.default_global::<Slot>().0.clone() else {
        return;
    };

    window
        .update(cx, |_, window, cx| {
            view.update(cx, |view, cx| view.save_fields(window, cx))
                .ok();
        })
        .ok();
}

// The next window of a closed project reads its file anew, and would not see what is set here
pub fn leave(settings: &Entity<Settings>, cx: &mut App) {
    let Some((window, view)) = cx.default_global::<Slot>().0.clone() else {
        return;
    };

    window
        .update(cx, |_, window, cx| {
            view.update(cx, |view, cx| {
                let project = view.project.as_ref();
                if project.is_some_and(|project| project.settings == *settings) {
                    view.save_fields(window, cx);
                    view.bind(None, window, cx);
                }
            })
            .ok();
        })
        .ok();
}

// With the last project gone, it would keep the program running
pub fn close(cx: &mut App) {
    save_fields(cx);
    if let Some((window, _)) = cx.default_global::<Slot>().0.take() {
        window
            .update(cx, |_, window, _| window.remove_window())
            .ok();
    }
}

impl SettingsWindow {
    fn new(project: Option<OpenProject>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search settings"));
        cx.observe(&search, |_, _, cx| cx.notify()).detach();
        cx.observe_global_in::<Preferences>(window, |this, window, cx| {
            this.error = cx.global::<Preferences>().error.clone();
            this.show_values(window, cx);
        })
        .detach();
        // The field with the caret can leave the screen, and then no key would reach the window
        cx.on_focus_lost(window, |this, window, cx| {
            this.focus.focus(window, cx);
            window.defer(cx, |window, _| window.refresh());
        })
        .detach();
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            !view
                .update(cx, |view, cx| view.hold(false, window, cx))
                .unwrap_or(false)
        });

        let mut this = Self {
            project: None,
            scope: Scope::User,
            page: Page::General,
            search,
            fields: HashMap::new(),
            unsaved: Vec::new(),
            error: cx.global::<Preferences>().error.clone(),
            recording: None,
            refused: None,
            passwords: Passwords::Unread,
            focus: cx.focus_handle(),
            _fields: Vec::new(),
            _project: None,
            _passwords: None,
        };
        this.build_fields(window, cx);
        this.bind(project, window, cx);
        this.focus.focus(window, cx);

        this
    }

    fn bind(&mut self, project: Option<OpenProject>, window: &mut Window, cx: &mut Context<Self>) {
        self._project = project.as_ref().map(|project| {
            cx.observe_in(&project.settings, window, |this, _, window, cx| {
                this.show_values(window, cx);
            })
        });
        let side = |project: &Option<OpenProject>| {
            project.as_ref().map(|project| project.settings.entity_id())
        };
        // What was typed for one project must not be saved to another
        if side(&self.project) != side(&project) && self.scope == Scope::Project {
            self.forget_those_of_a_project();
        }
        self.project = project;
        if self.project.is_none() {
            self.scope = Scope::User;
        }
        self.show_values(window, cx);
    }

    fn build_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut names = cx.text_system().all_font_names();
        names.retain(|name| !name.starts_with('.'));
        names.sort();
        names.dedup();
        let fonts: Vec<SharedString> = std::iter::once(SharedString::from(FIRST_FONT))
            .chain(names.into_iter().map(SharedString::from))
            .collect();

        for spec in &SPECS {
            let setting = spec.setting;
            let field = match spec.control {
                Control::Switch(_) | Control::Choice(_) => continue,
                Control::Number { .. } | Control::Text(_) | Control::Folder => {
                    let state = cx.new(|cx| {
                        let state = InputState::new(window, cx);
                        match spec.control {
                            Control::Folder => state.placeholder("Downloads"),
                            _ => state,
                        }
                    });
                    self._fields.push(cx.subscribe_in(
                        &state,
                        window,
                        move |this, _, event, window, cx| match event {
                            InputEvent::Change => this.note_typed(setting, cx),
                            InputEvent::Blur => this.save_field(setting, false, window, cx),
                            InputEvent::PressEnter { .. } => {
                                this.save_field(setting, true, window, cx);
                            }
                            InputEvent::Focus => {}
                        },
                    ));
                    Field::Text(state)
                }
                Control::Font => {
                    let items = SearchableVec::new(fonts.clone());
                    let state =
                        cx.new(|cx| SelectState::new(items, None, window, cx).searchable(true));
                    self._fields.push(cx.subscribe_in(
                        &state,
                        window,
                        move |this, _, event: &SelectEvent<SearchableVec<SharedString>>, _, cx| {
                            let SelectEvent::Confirm(Some(name)) = event else {
                                return;
                            };
                            let name = if name == FIRST_FONT {
                                ""
                            } else {
                                name.as_ref()
                            };
                            this.set(setting, Some(Value::Text(name.to_string())), cx);
                        },
                    ));
                    Field::Font(state)
                }
            };
            self.fields.insert(spec.name, field);
        }
    }

    // What the chosen side has: the user's own value is shown though the project covers it
    fn settings(&self, cx: &App) -> Settings {
        Settings {
            user: cx.global::<Preferences>().user.clone(),
            project: match (self.scope, &self.project) {
                (Scope::Project, Some(project)) => project.settings.read(cx).project.clone(),
                _ => Layer::default(),
            },
        }
    }

    fn show_values(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = self.settings(cx);
        for spec in &SPECS {
            let (value, _) = settings.find(spec.setting);
            let text = match value {
                Value::Number(number) => number.to_string(),
                Value::Text(text) => text,
                Value::Switch(_) => continue,
            };
            match self.fields.get(spec.name) {
                Some(Field::Text(state)) => {
                    let is_unsaved = self.find_unsaved(spec.setting).is_some();
                    if !is_unsaved && state.read(cx).value() != text {
                        state.update(cx, |state, cx| state.set_value(text, window, cx));
                    }
                }
                Some(Field::Font(state)) => {
                    let name = if text.is_empty() {
                        FIRST_FONT.into()
                    } else {
                        SharedString::from(text)
                    };
                    state.update(cx, |state, cx| {
                        state.set_selected_value(&name, window, cx);
                    });
                }
                None => {}
            }
        }
        cx.notify();
    }

    // A window can close with the caret still in a field
    fn save_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for spec in &SPECS {
            self.save_field(spec.setting, false, window, cx);
        }
    }

    // What the field says, if the setting could be that
    fn typed_value(&self, setting: Setting, cx: &App) -> Option<Value> {
        let Some(Field::Text(state)) = self.fields.get(setting.spec().name) else {
            return None;
        };
        let text = state.read(cx).value().trim().to_string();

        match setting.spec().control {
            Control::Number { .. } => text.parse().ok().map(Value::Number),
            _ => Some(Value::Text(text)),
        }
    }

    fn find_unsaved(&self, setting: Setting) -> Option<&Unsaved> {
        self.unsaved.iter().find(|it| it.setting == setting)
    }

    // The entry of a setting, made when it has none
    fn unsaved_mut(&mut self, setting: Setting) -> &mut Unsaved {
        let place = self.unsaved.iter().position(|it| it.setting == setting);
        let place = place.unwrap_or_else(|| {
            self.unsaved.push(Unsaved {
                setting,
                refusal: None,
                is_told: false,
            });
            self.unsaved.len() - 1
        });

        &mut self.unsaved[place]
    }

    fn forget_unsaved(&mut self, setting: Setting) {
        self.unsaved.retain(|it| it.setting != setting);
    }

    fn forget_those_of_a_project(&mut self) {
        self.unsaved.retain(|it| !it.setting.is_for_project());
    }

    fn note_typed(&mut self, setting: Setting, cx: &mut Context<Self>) {
        let in_force = self.settings(cx).find(setting).0;
        if self.typed_value(setting, cx) == Some(in_force) {
            self.forget_unsaved(setting);
        } else {
            let typed = self.unsaved_mut(setting);
            typed.refusal = None;
            typed.is_told = false;
        }
        cx.notify();
    }

    // True while closing would drop a value that was not yet put in front of the user
    fn hold(&mut self, only_project: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.save_fields(window, cx);
        let is_dropped =
            |it: &Unsaved| !it.is_told && (!only_project || it.setting.is_for_project());
        let untold: Vec<Setting> = self
            .unsaved
            .iter()
            .filter(|it| is_dropped(it))
            .map(|it| it.setting)
            .collect();
        // Those of the shown side first: a change of side forgets them
        let shown = untold
            .iter()
            .find(|setting| self.is_in_scope(setting.spec()));
        let Some(&setting) = shown.or(untold.first()) else {
            return false;
        };

        if !self.is_in_scope(setting.spec()) {
            self.choose_scope(Scope::User, window, cx);
        }
        let page = setting.spec().page;
        self.show_page(page, cx);
        self.search
            .update(cx, |search, cx| search.set_value("", window, cx));
        if let Some(Field::Text(state)) = self.fields.get(setting.spec().name) {
            state.focus_handle(cx).focus(window, cx);
        }
        let is_user = self.scope == Scope::User;
        for it in &mut self.unsaved {
            let shows = it.setting.spec().page == page && (is_user || it.setting.is_for_project());
            if shows && (!only_project || it.setting.is_for_project()) {
                it.is_told = true;
            }
        }
        window.activate_window();
        cx.notify();

        true
    }

    // Saves what was typed, if the setting takes it
    fn save_field(
        &mut self,
        setting: Setting,
        is_enter: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_text = matches!(self.fields.get(setting.spec().name), Some(Field::Text(_)));
        if !is_text || self.find_unsaved(setting).is_none() {
            return;
        }
        if self.scope == Scope::Project && !setting.is_for_project() {
            return;
        }

        let value = self.typed_value(setting, cx);
        let settings = self.settings(cx);
        let accepted = value.filter(|value| {
            setting.accepts(value)
                && (self.scope == Scope::User || settings.may_replace(setting, value))
        });
        match accepted {
            Some(value) => {
                let is_new = settings.find(setting).0 != value;
                // A shorter time deletes for good, and only Enter says that the number is whole.
                // A longer one waits too: another unidb may have saved a still longer one
                if setting == Setting::KeepHistory && is_new && !is_enter {
                    self.unsaved_mut(setting).refusal = None;
                } else {
                    self.forget_unsaved(setting);
                    if is_new {
                        self.set(setting, Some(value), cx);
                        self.show_values(window, cx);
                    }
                }
            }
            None => {
                let message = match setting.spec().control {
                    Control::Number { min, max, .. } => {
                        let is_theirs = self.scope == Scope::Project;
                        let most = match settings.own(setting).0 {
                            Value::Number(own) if is_theirs && setting.is_users_most() => own,
                            _ => max,
                        };
                        format!("From {min} to {most}")
                    }
                    Control::Folder => "Use a full path".to_string(),
                    _ => format!("From 1 to {MAX_TEXT_CHARS} characters"),
                };
                self.unsaved_mut(setting).refusal = Some(message);
            }
        }
        cx.notify();
    }

    fn set(&mut self, setting: Setting, value: Option<Value>, cx: &mut Context<Self>) {
        match (self.scope, &self.project) {
            (Scope::Project, Some(open)) => preferences::set_of_project(
                open.project.clone(),
                open.settings.clone(),
                setting,
                value,
                &open.saves,
                cx,
            ),
            _ => preferences::set(setting, value, cx),
        }
    }

    fn choose_folder(&mut self, setting: Setting, cx: &mut Context<Self>) {
        let folders = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let Ok(answer) = folders.await else {
                return;
            };
            this.update(cx, |this, cx| {
                match answer {
                    Ok(folders) => {
                        let Some(folder) = folders.into_iter().flatten().next() else {
                            return;
                        };
                        let folder = folder.to_str().map(|folder| Value::Text(folder.into()));
                        match folder.filter(|folder| setting.accepts(folder)) {
                            Some(folder) => {
                                this.forget_unsaved(setting);
                                preferences::set(setting, Some(folder), cx);
                            }
                            None => {
                                let message = "The name of this folder can not be saved";
                                this.unsaved_mut(setting).refusal = Some(message.to_string());
                            }
                        }
                    }
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn reset(&mut self, setting: Setting, cx: &mut Context<Self>) {
        self.forget_unsaved(setting);
        self.set(setting, None, cx);
    }

    fn show_page(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        self.recording = None;
        self.refused = None;
        // The keyring may ask to be unlocked, so it is read only when it is looked at
        if page == Page::Passwords {
            self.read_passwords(cx);
        }
        cx.notify();
    }

    fn record(&mut self, command: &'static Command, window: &mut Window, cx: &mut Context<Self>) {
        self.refused = None;
        let own_window = window.window_handle();
        let view = cx.weak_entity();
        // It sees a key before any command does
        let keys = cx.intercept_keystrokes(move |event: &KeystrokeEvent, window, cx| {
            if window.window_handle() != own_window || event.keystroke.is_modifier_key() {
                return;
            }

            cx.stop_propagation();
            let key = event.keystroke.clone();
            view.update(cx, |this, cx| {
                this.recording = None;
                let is_escape = key.key == "escape" && !key.modifiers.modified();
                if !is_escape {
                    let chosen = &cx.global::<Preferences>().keys;
                    match keys::problem(command, &key, chosen, cx) {
                        Some(problem) => this.refused = Some((command.name, problem)),
                        None => {
                            let key = keys::written(&key, cx);
                            preferences::set_key(command, Some(key), cx);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.recording = Some(Recording {
            command,
            _keys: keys,
        });
        cx.notify();
    }

    fn key_row(
        &self,
        command: &'static Command,
        keys: &[Keystroke],
        ignored: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *cx.global::<Palette>();
        let chosen = &cx.global::<Preferences>().keys;
        let is_own = chosen.contains_key(command.name);
        let shown: Vec<Kbd> = keys.iter().cloned().map(Kbd::new).collect();
        let is_recording = self
            .recording
            .as_ref()
            .is_some_and(|recording| recording.command.name == command.name);
        let refused = self
            .refused
            .as_ref()
            .filter(|(name, _)| *name == command.name)
            .map(|(_, problem)| problem.clone())
            .or(ignored);

        let button = small(rever_ui::text_button(
            command.name,
            if is_recording { "Press keys…" } else { "" },
            cx,
        ))
        .accessibility_label(format!("Change the key of {}", command.label))
        .when(is_recording, |button| {
            button.border_1().border_color(palette.accent)
        })
        .when(!is_recording && shown.is_empty(), |button| {
            button.label("Set")
        })
        .when(!is_recording, |button| {
            button.child(h_flex().gap(px(6.)).children(shown))
        })
        .on_click(cx.listener(move |this, _, window, cx| this.record(command, window, cx)));

        h_flex()
            .id(("key", keys_place(command)))
            .min_h(px(44.))
            // A tiling desktop can make the window very narrow
            .flex_wrap()
            .gap(px(12.))
            .border_b_1()
            .border_color(palette.line)
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(LABEL_WIDTH))
                    .child(command.label)
                    .children(refused.map(|problem| {
                        div()
                            .text_size(SMALL_TEXT)
                            .text_color(palette.error)
                            .child(problem)
                    })),
            )
            .when(is_own, |row| {
                row.child(
                    icon_button(
                        ("reset-key", keys_place(command)),
                        IconName::Undo2,
                        false,
                        cx,
                    )
                    .tooltip("Reset")
                    .accessibility_label(format!("Reset {}", command.label))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.refused = None;
                        this.reset_key(command, cx);
                    })),
                )
            })
            .child(
                div()
                    .when(is_recording, |field| {
                        field.on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                            this.recording = None;
                            cx.notify();
                        }))
                    })
                    .child(button),
            )
            .into_any_element()
    }

    // Another command may have taken the key in the meantime
    fn reset_key(&mut self, command: &'static Command, cx: &mut Context<Self>) {
        let chosen = &cx.global::<Preferences>().keys;
        let problem = command
            .keys(&ChosenKeys::new(), cx)
            .iter()
            .find_map(|key| keys::problem(command, key, chosen, cx));
        match problem {
            Some(problem) => self.refused = Some((command.name, problem)),
            None => preferences::set_key(command, None, cx),
        }
        cx.notify();
    }

    fn read_passwords(&mut self, cx: &mut Context<Self>) {
        self.passwords = Passwords::Reading;
        let runtime = cx.global::<Runtime>().clone();
        let local = cx.global::<Preferences>().local();
        let work = cx.background_spawn(async move {
            let state = local.and_then(|local| local.read().ok());
            stored(&runtime, &state.unwrap_or_default())
        });
        self._passwords = Some(cx.spawn(async move |this, cx| {
            let found = work.await;
            this.update(cx, |this, cx| {
                this.passwords = match found {
                    Ok(stored) => Passwords::Known(stored),
                    Err(error) => Passwords::Failed(error.to_string().into()),
                };
                cx.notify();
            })
            .ok();
        }));
    }

    fn forget(&mut self, account: String, cx: &mut Context<Self>) {
        let keyring = cx.global::<Runtime>().keyring.clone();
        let deleted = account.clone();
        let work = cx.background_spawn(async move { keyring.delete(&deleted) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                if let Passwords::Known(known) = &mut this.passwords {
                    let error: Option<SharedString> =
                        result.err().map(|error| error.to_string().into());
                    // The row stays, or the next one would come under a click meant for another
                    for stored in known.iter_mut().filter(|it| it.account == account) {
                        stored.is_forgotten = error.is_none();
                        stored.error = error.clone();
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn keyring_error(&self) -> Option<SharedString> {
        let Passwords::Known(known) = &self.passwords else {
            return None;
        };
        if self.page != Page::Passwords {
            return None;
        }

        known.iter().find_map(|stored| {
            let error = stored.error.as_ref()?;
            Some(format!("{}: {error}", stored.name).into())
        })
    }

    fn password_rows(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let palette = *cx.global::<Palette>();
        let line = |text: SharedString, color: Hsla| {
            vec![
                div()
                    .py(px(12.))
                    .text_color(color)
                    .child(text)
                    .into_any_element(),
            ]
        };
        let known = match &self.passwords {
            Passwords::Unread | Passwords::Reading => {
                return line("Reading the keyring…".into(), palette.muted);
            }
            Passwords::Failed(error) => return line(error.clone(), palette.error),
            Passwords::Known(known) if known.is_empty() => {
                return line("No saved passwords".into(), palette.muted);
            }
            Passwords::Known(known) => known,
        };

        known
            .iter()
            .enumerate()
            .map(|(index, stored)| {
                let account = stored.account.clone();
                h_flex()
                    .id(("password", index))
                    .min_h(px(44.))
                    .py(px(6.))
                    .gap(px(12.))
                    .border_b_1()
                    .border_color(palette.line)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(stored.name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_size(SMALL_TEXT)
                            .text_color(palette.muted)
                            .child(stored.detail.clone()),
                    )
                    .child(if stored.is_forgotten {
                        div()
                            .text_color(palette.muted)
                            .child("Forgotten")
                            .into_any_element()
                    } else {
                        icon_button(format!("forget {account}"), Lucide::Trash, false, cx)
                            .tooltip("Forget")
                            .accessibility_label(format!(
                                "Forget the password of {}, {}",
                                stored.name, stored.detail
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.forget(account.clone(), cx);
                            }))
                            .into_any_element()
                    })
                    .into_any_element()
            })
            .collect()
    }

    fn choose_scope(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
        self.save_fields(window, cx);
        if self.scope != scope {
            self.forget_those_of_a_project();
        }
        self.scope = scope;
        if !self.pages().contains(&self.page) {
            self.show_page(self.pages()[0], cx);
        }
        self.show_values(window, cx);
    }

    fn pages(&self) -> Vec<Page> {
        let mut pages: Vec<Page> = Vec::new();
        for spec in SPECS.iter().filter(|spec| self.is_in_scope(spec)) {
            if !pages.contains(&spec.page) {
                pages.push(spec.page);
            }
        }
        if self.scope == Scope::User {
            pages.extend([Page::Keys, Page::Passwords]);
        }

        pages
    }

    fn is_in_scope(&self, spec: &Spec) -> bool {
        self.scope == Scope::User || spec.setting.is_for_project()
    }

    // Which value is in force, when it is not the one of this side
    fn note(&self, setting: Setting, cx: &App) -> Option<String> {
        let project = self.project.as_ref()?;
        let settings = project.settings.read(cx);
        let (value, origin) = settings.find(setting);
        if self.scope == Scope::Project
            && let Some(asked) = settings.project.get(setting)
            && !settings.may_replace(setting, &asked)
        {
            let asked = shown(setting, &asked);
            return Some(format!("The project asks for {asked}, over your own"));
        }

        match (self.scope, origin) {
            (Scope::User, Origin::Project) => {
                Some(format!("{} uses {}", project.name, shown(setting, &value)))
            }
            (Scope::Project, Origin::User) => Some("From your settings".to_string()),
            (Scope::Project, Origin::Default) => Some("Default".to_string()),
            _ => None,
        }
    }

    // Any other field is saved as it is left, so it is spoken of only when closing was refused
    fn says_unsaved(&self, it: &Unsaved, cx: &App) -> Option<&'static str> {
        if it.is_told {
            return Some("Not saved. Close again to discard it");
        }
        if it.setting != Setting::KeepHistory {
            return None;
        }

        let value = self.typed_value(it.setting, cx);
        let value = value.filter(|value| it.setting.accepts(value));
        Some(match value {
            Some(Value::Number(days)) if days < self.settings(cx).number(it.setting) => {
                "Not saved. Enter saves it and deletes older history"
            }
            Some(_) => "Not saved. Press Enter",
            None => "Not saved",
        })
    }

    fn row(&self, spec: &'static Spec, settings: &Settings, cx: &mut Context<Self>) -> AnyElement {
        let palette = *cx.global::<Palette>();
        let setting = spec.setting;
        let (value, origin) = settings.find(setting);
        let is_own = match self.scope {
            Scope::User => origin == Origin::User,
            Scope::Project => settings.project.get(setting).is_some(),
        };
        let typed = self.find_unsaved(setting);
        let refusal = typed.and_then(|it| it.refusal.clone());
        let unsaved = typed.and_then(|it| self.says_unsaved(it, cx));
        // Reset sets the default at once, which is no way to take back what is being typed
        let has_reset = is_own && !(setting == Setting::KeepHistory && typed.is_some());

        h_flex()
            .id(spec.name)
            .min_h(px(44.))
            // A tiling desktop can make the window very narrow
            .flex_wrap()
            .py(px(6.))
            .gap(px(12.))
            .border_b_1()
            .border_color(palette.line)
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(LABEL_WIDTH))
                    .child(spec.label)
                    .children(self.note(setting, cx).map(|note| {
                        div()
                            .text_size(SMALL_TEXT)
                            .text_color(palette.muted)
                            .child(note)
                    }))
                    .children(refusal.map(|message| {
                        div()
                            .id(SharedString::from(format!("refused {}", spec.name)))
                            .test_support()
                            .text_size(SMALL_TEXT)
                            .text_color(palette.error)
                            .child(message)
                    }))
                    .children(unsaved.map(|unsaved| {
                        div()
                            .id(SharedString::from(format!("unsaved {}", spec.name)))
                            .test_support()
                            .text_size(SMALL_TEXT)
                            .child(unsaved)
                    })),
            )
            .when(has_reset, |row| {
                row.child(
                    icon_button(("reset", setting as usize), IconName::Undo2, false, cx)
                        .tooltip("Reset")
                        .accessibility_label(format!("Reset {}", spec.label))
                        .on_click(cx.listener(move |this, _, _, cx| this.reset(setting, cx))),
                )
            })
            .child(
                h_flex()
                    .w(px(CONTROL_WIDTH))
                    .flex_none()
                    .gap(px(8.))
                    .child(self.control(spec, &value, cx)),
            )
            .into_any_element()
    }

    fn control(&self, spec: &'static Spec, value: &Value, cx: &mut Context<Self>) -> AnyElement {
        let palette = *cx.global::<Palette>();
        let setting = spec.setting;
        match (spec.control, self.fields.get(spec.name)) {
            (Control::Switch(_), _) => Switch::new((spec.name, 0usize))
                .checked(*value == Value::Switch(true))
                .accessibility_label(spec.label)
                .on_click(cx.listener(move |this, on: &bool, _, cx| {
                    this.set(setting, Some(Value::Switch(*on)), cx);
                }))
                .into_any_element(),
            (Control::Choice(choices), _) => {
                let chosen = choices
                    .iter()
                    .position(|(name, _)| *value == Value::Text(name.to_string()));
                segments(
                    spec.name,
                    choices.iter().map(|(_, label)| *label),
                    chosen.unwrap_or_default(),
                    cx,
                    move |this: &mut Self, index, _, cx| {
                        let name = choices[index].0.to_string();
                        this.set(setting, Some(Value::Text(name)), cx);
                    },
                )
                .into_any_element()
            }
            (control, Some(Field::Text(state))) => h_flex()
                .w_full()
                .gap(px(8.))
                .child(text_input(state).aria_label(spec.label))
                .when_some(
                    match control {
                        Control::Number { unit, .. } => Some(unit),
                        _ => None,
                    },
                    |field, unit| {
                        field.child(
                            div()
                                .w(px(48.))
                                .flex_none()
                                .text_color(palette.muted)
                                .child(unit),
                        )
                    },
                )
                .when(matches!(control, Control::Folder), |field| {
                    field.child(
                        icon_button("choose-folder", Lucide::Folder, false, cx)
                            .tooltip("Choose folder")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.choose_folder(setting, cx);
                            })),
                    )
                })
                .into_any_element(),
            (_, Some(Field::Font(state))) => Select::new(state)
                .accessibility_label(spec.label)
                .into_any_element(),
            (_, None) => div().into_any_element(),
        }
    }
}

pub fn is_open(cx: &App) -> bool {
    cx.try_global::<Slot>()
        .and_then(|slot| slot.0.as_ref())
        .is_some_and(|(_, view)| view.upgrade().is_some())
}

fn keys_place(command: &Command) -> usize {
    COMMANDS
        .iter()
        .position(|known| known.name == command.name)
        .unwrap_or_default()
}

// An entry is named after the connection that uses it; one of a gone project by itself
fn stored(runtime: &Runtime, state: &State) -> Result<Vec<Stored>, SecretError> {
    let accounts = runtime.keyring.accounts()?;
    let mut names: HashMap<String, String> = HashMap::new();
    for known in state.projects.iter().take(MAX_PROJECTS) {
        let Ok(project) = Project::open(&known.root) else {
            continue;
        };
        for connection in project.connections() {
            let approval = state.approval(&known.project_id, &connection.connection_id);
            let to = secrets::destination(connection, approval, &runtime.ssh, &runtime.tokio);
            let Ok(to) = to else {
                continue;
            };
            names
                .entry(connection.keyring_account(to.as_ref()))
                .or_insert_with(|| short(&connection.shown_name()));
        }
    }

    let mut found: Vec<Stored> = accounts
        .into_iter()
        .map(|account| {
            let (name, detail) =
                described(&account).unwrap_or_else(|| (account.clone(), account.clone()));
            Stored {
                name: names
                    .remove(&account)
                    .unwrap_or_else(|| short(&visible(&name))),
                detail: short(&visible(&detail)),
                account,
                is_forgotten: false,
                error: None,
            }
        })
        .collect();

    // Two with the same details show all that tells them apart. The name does not count: the
    // window cuts it
    let shown: Vec<String> = found.iter().map(|stored| stored.detail.clone()).collect();
    for (index, stored) in found.iter_mut().enumerate() {
        let is_like_another = shown
            .iter()
            .enumerate()
            .any(|(place, other)| place != index && *other == shown[index]);
        if is_like_another {
            let account = visible(&stored.account);
            stored.detail = account.chars().take(MAX_ACCOUNT_CHARS).collect();
        }
    }

    Ok(found)
}

fn shown(setting: Setting, value: &Value) -> String {
    match (setting.spec().control, value) {
        (Control::Choice(choices), Value::Text(name)) => choices
            .iter()
            .find(|(choice, _)| choice == name)
            .map_or_else(|| name.clone(), |(_, label)| label.to_string()),
        (Control::Number { unit, .. }, Value::Number(number)) => format!("{number} {unit}"),
        (_, Value::Switch(true)) => "on".to_string(),
        (_, Value::Switch(false)) => "off".to_string(),
        (_, Value::Number(number)) => number.to_string(),
        (_, Value::Text(text)) => text.clone(),
    }
}

fn page_name(page: Page) -> &'static str {
    match page {
        Page::General => "General",
        Page::Appearance => "Appearance",
        Page::Editor => "Editor",
        Page::Tables => "Tables",
        Page::Queries => "Queries",
        Page::Keys => "Keys",
        Page::Passwords => "Passwords",
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let settings = self.settings(cx);
        let words = self.search.read(cx).value();
        let is_searching = !words.trim().is_empty();
        let found: Vec<&'static Spec> = if is_searching {
            search(&words)
        } else {
            SPECS.iter().filter(|spec| spec.page == self.page).collect()
        };
        let mut rows: Vec<AnyElement> = found
            .into_iter()
            .filter(|spec| self.is_in_scope(spec))
            .map(|spec| self.row(spec, &settings, cx))
            .collect();
        if self.scope == Scope::User && (is_searching || self.page == Page::Keys) {
            // Resolved once for all the rows
            let chosen = &cx.global::<Preferences>().keys;
            let resolved = keys::resolve(chosen, cx);
            let found: Vec<_> = COMMANDS
                .iter()
                .zip(&resolved)
                .filter(|(command, _)| !is_searching || matches(command.label, &words))
                .map(|(command, keys)| {
                    let ignored = keys::ignored(command, chosen, &resolved, cx);
                    (command, keys, ignored)
                })
                .collect();
            rows.extend(
                found
                    .into_iter()
                    .map(|(command, keys, ignored)| self.key_row(command, keys, ignored, cx)),
            );
        }
        if self.page == Page::Passwords && !is_searching {
            rows = self.password_rows(cx);
        }

        let scopes = self.project.as_ref().map(|project| {
            segments(
                "scope",
                [SharedString::from("User"), project.name.clone()],
                usize::from(self.scope == Scope::Project),
                cx,
                |this: &mut Self, index, window, cx| {
                    let scope = [Scope::User, Scope::Project][index];
                    this.choose_scope(scope, window, cx);
                },
            )
        });
        let pages: Vec<Button> = self
            .pages()
            .into_iter()
            .map(|page| {
                let is_shown = page == self.page && !is_searching;
                small(rever_ui::text_button(page_name(page), page_name(page), cx))
                    .w_full()
                    // The kit centres what is in a button
                    .child(div().flex_1())
                    .when(is_shown, |button| button.bg(palette.active))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.save_fields(window, cx);
                        this.show_page(page, cx);
                        this.search
                            .update(cx, |search, cx| search.set_value("", window, cx));
                        cx.notify();
                    }))
            })
            .collect();

        watch_kit_copies(v_flex())
            .size_full()
            .track_focus(&self.focus)
            .key_context("Settings")
            .bg(palette.editor)
            .text_color(palette.text)
            .text_base()
            .font_family(cx.theme().font_family.clone())
            .on_action(cx.listener(|this, _: &CloseWindow, window, cx| {
                if !this.hold(false, window, cx) {
                    window.remove_window();
                }
            }))
            .child(
                title_bar(cx).child(
                    h_flex()
                        .size_full()
                        .gap(px(12.))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child("Settings"))
                        .children(scopes)
                        .child(div().flex_1())
                        .child(
                            div()
                                .w(px(CONTROL_WIDTH))
                                .child(text_input(&self.search).aria_label("Search settings")),
                        )
                        .child(window_controls(window, cx)),
                ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(
                        v_flex()
                            .w(px(PAGES_WIDTH))
                            .h_full()
                            .flex_none()
                            .p(px(6.))
                            .gap(px(2.))
                            .bg(palette.panel)
                            .border_r_1()
                            .border_color(palette.line)
                            .children(pages),
                    )
                    .child(
                        div()
                            .id("settings")
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_y_scroll()
                            .px(px(16.))
                            .py(px(4.))
                            .when(rows.is_empty(), |page| {
                                page.child(
                                    div()
                                        .py(px(12.))
                                        .text_color(palette.muted)
                                        .child("No settings found"),
                                )
                            })
                            .children(rows),
                    ),
            )
            // Above the rows it would move them under a click
            .children(
                self.keyring_error()
                    .or_else(|| self.error.clone())
                    .map(|error| {
                        div()
                            .flex_none()
                            .px(px(16.))
                            .py(px(6.))
                            .border_t_1()
                            .border_color(palette.line)
                            .text_color(palette.error)
                            .child(error)
                    }),
            )
    }
}
