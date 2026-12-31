use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use gpui_kit::component::button::Button;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::searchable_list::SearchableVec;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, IconName, IndexPath, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, FocusHandle,
    FontWeight, Global, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window,
    WindowBounds, div, px, size,
};
use rever_ui::{Palette, icon_button, title_bar};

use super::controls::{segments, small, text_input};
use super::preferences::{self, Preferences};
use super::window_controls::window_controls;
use super::{APP_ID, CloseWindow, theme};
use crate::project::Project;
use crate::settings::{
    Control, Layer, Origin, Page, SPECS, Setting, Settings, Spec, Value, search,
};

const WIDTH: f32 = 860.;
const HEIGHT: f32 = 560.;
const PAGES_WIDTH: f32 = 148.;
const CONTROL_WIDTH: f32 = 220.;
const FIRST_FONT: &str = "Default";

// Until each of them does something, the window does not show it
const NOT_READY: [Setting; 8] = [
    Setting::ExportFolder,
    Setting::TableRows,
    Setting::RowCounts,
    Setting::LongValues,
    Setting::FormatDocuments,
    Setting::NullText,
    Setting::Dates,
    Setting::ThousandsSeparator,
];

#[derive(Clone)]
pub struct OpenProject {
    pub name: SharedString,
    pub project: Arc<Mutex<Project>>,
    pub settings: Entity<Settings>,
}

#[derive(Default)]
struct Slot(Option<(AnyWindowHandle, WeakEntity<SettingsWindow>)>);

impl Global for Slot {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    User,
    Project,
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
    mistake: Option<(Setting, String)>,
    error: Option<SharedString>,
    focus: FocusHandle,
    _fields: Vec<Subscription>,
    _project: Option<Subscription>,
}

// One for the program. From another project it shows that one
pub fn open(project: Option<OpenProject>, cx: &mut App) {
    let known = cx.default_global::<Slot>().0.clone();
    if let Some((window, view)) = known {
        let is_shown = window.update(cx, |_, window, cx| {
            window.activate_window();
            view.update(cx, |view, cx| view.bind(project.clone(), window, cx))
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

// With the last project gone, it would keep the program running
pub fn close(cx: &mut App) {
    if let Some((window, view)) = cx.default_global::<Slot>().0.take() {
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |view, cx| view.save_fields(window, cx))
                    .ok();
                window.remove_window();
            })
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
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            view.update(cx, |view, cx| view.save_fields(window, cx))
                .ok();
            true
        });

        let mut this = Self {
            project: None,
            scope: Scope::User,
            page: Page::General,
            search,
            fields: HashMap::new(),
            mistake: None,
            error: None,
            focus: cx.focus_handle(),
            _fields: Vec::new(),
            _project: None,
        };
        this.build_fields(window, cx);
        this.bind(project, window, cx);
        this.focus.focus(window, cx);

        this
    }

    fn bind(&mut self, project: Option<OpenProject>, window: &mut Window, cx: &mut Context<Self>) {
        self.save_fields(window, cx);
        self._project = project.as_ref().map(|project| {
            cx.observe_in(&project.settings, window, |this, _, window, cx| {
                this.show_values(window, cx);
            })
        });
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

        for spec in ready() {
            let setting = spec.setting;
            let field = match spec.control {
                Control::Switch(_) | Control::Choice(_) => continue,
                Control::Number { .. } | Control::Text(_) | Control::Folder => {
                    let state = cx.new(|cx| InputState::new(window, cx));
                    self._fields.push(cx.subscribe_in(
                        &state,
                        window,
                        move |this, _, event, window, cx| {
                            if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                                this.save_field(setting, window, cx);
                            }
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
        for spec in ready() {
            let (value, _) = settings.find(spec.setting);
            let text = match value {
                Value::Number(number) => number.to_string(),
                Value::Text(text) => text,
                Value::Switch(_) => continue,
            };
            match self.fields.get(spec.name) {
                Some(Field::Text(state)) => {
                    let is_wrong = self
                        .mistake
                        .as_ref()
                        .is_some_and(|(setting, _)| *setting == spec.setting);
                    if !is_wrong && state.read(cx).value() != text {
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
        for spec in ready() {
            self.save_field(spec.setting, window, cx);
        }
    }

    fn save_field(&mut self, setting: Setting, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Field::Text(state)) = self.fields.get(setting.spec().name) else {
            return;
        };
        if self.scope == Scope::Project && !setting.is_for_project() {
            return;
        }

        let text = state.read(cx).value().trim().to_string();
        let value = match setting.spec().control {
            Control::Number { .. } => text.parse().ok().map(Value::Number),
            _ => Some(Value::Text(text)),
        };
        let accepted = value.filter(|value| setting.accepts(value));
        let is_wrong = |mistake: &Option<(Setting, String)>| {
            mistake.as_ref().is_some_and(|(wrong, _)| *wrong == setting)
        };
        match accepted {
            Some(value) => {
                if is_wrong(&self.mistake) {
                    self.mistake = None;
                    cx.notify();
                }
                if self.settings(cx).find(setting).0 != value {
                    self.set(setting, Some(value), cx);
                    self.show_values(window, cx);
                }
            }
            None => {
                let message = match setting.spec().control {
                    Control::Number { min, max, .. } => format!("From {min} to {max}"),
                    _ => "This text is too long".to_string(),
                };
                self.mistake = Some((setting, message));
                cx.notify();
            }
        }
    }

    fn set(&mut self, setting: Setting, value: Option<Value>, cx: &mut Context<Self>) {
        match (self.scope, &self.project) {
            (Scope::Project, Some(open)) => {
                let project = open.project.clone();
                let settings = open.settings.clone();
                let work = cx.background_spawn(async move {
                    let mut project = project.lock().unwrap_or_else(PoisonError::into_inner);
                    project.save_setting(setting, value)?;
                    anyhow::Ok(project.settings())
                });
                cx.spawn(async move |this, cx| {
                    let saved = work.await;
                    this.update(cx, |this, cx| {
                        this.error = match saved {
                            Ok(project) => {
                                settings.update(cx, |settings, cx| {
                                    settings.project = project;
                                    cx.notify();
                                });
                                None
                            }
                            Err(error) => Some(format!("{error:#}").into()),
                        };
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            _ => preferences::set(setting, value, cx),
        }
    }

    fn reset(&mut self, setting: Setting, cx: &mut Context<Self>) {
        self.mistake = None;
        self.set(setting, None, cx);
    }

    fn choose_scope(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
        self.save_fields(window, cx);
        self.mistake = None;
        self.scope = scope;
        if !self.pages().contains(&self.page) {
            self.page = self.pages()[0];
        }
        self.show_values(window, cx);
    }

    fn pages(&self) -> Vec<Page> {
        let mut pages: Vec<Page> = Vec::new();
        for spec in ready().filter(|spec| self.is_in_scope(spec)) {
            if !pages.contains(&spec.page) {
                pages.push(spec.page);
            }
        }

        pages
    }

    fn is_in_scope(&self, spec: &Spec) -> bool {
        self.scope == Scope::User || spec.setting.is_for_project()
    }

    // Which value is in force, when it is not the one of this side
    fn note(&self, setting: Setting, cx: &App) -> Option<String> {
        let project = self.project.as_ref()?;
        let (value, origin) = project.settings.read(cx).find(setting);

        match (self.scope, origin) {
            (Scope::User, Origin::Project) => {
                Some(format!("{} uses {}", project.name, shown(setting, &value)))
            }
            (Scope::Project, Origin::User) => Some("From your settings".to_string()),
            (Scope::Project, Origin::Default) => Some("Default".to_string()),
            _ => None,
        }
    }

    fn row(&self, spec: &'static Spec, settings: &Settings, cx: &mut Context<Self>) -> AnyElement {
        let palette = *cx.global::<Palette>();
        let setting = spec.setting;
        let (value, origin) = settings.find(setting);
        let is_own = match self.scope {
            Scope::User => origin == Origin::User,
            Scope::Project => origin == Origin::Project,
        };
        let mistake = self
            .mistake
            .as_ref()
            .filter(|(wrong, _)| *wrong == setting)
            .map(|(_, message)| message.clone());

        h_flex()
            .id(spec.name)
            .min_h(px(44.))
            .py(px(6.))
            .gap(px(12.))
            .border_b_1()
            .border_color(palette.line)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(spec.label)
                    .children(self.note(setting, cx).map(|note| {
                        div()
                            .text_size(px(12.))
                            .text_color(palette.muted)
                            .child(note)
                    }))
                    .children(mistake.map(|message| {
                        div()
                            .text_size(px(12.))
                            .text_color(palette.error)
                            .child(message)
                    })),
            )
            .when(is_own, |row| {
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
                .into_any_element(),
            (_, Some(Field::Font(state))) => Select::new(state)
                .accessibility_label(spec.label)
                .into_any_element(),
            (_, None) => div().into_any_element(),
        }
    }
}

fn ready() -> impl Iterator<Item = &'static Spec> {
    SPECS
        .iter()
        .filter(|spec| !NOT_READY.contains(&spec.setting))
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
        let rows: Vec<AnyElement> = found
            .into_iter()
            .filter(|spec| !NOT_READY.contains(&spec.setting) && self.is_in_scope(spec))
            .map(|spec| self.row(spec, &settings, cx))
            .collect();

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
                    .justify_start()
                    .when(is_shown, |button| button.bg(palette.active))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.save_fields(window, cx);
                        this.page = page;
                        this.search
                            .update(cx, |search, cx| search.set_value("", window, cx));
                        cx.notify();
                    }))
            })
            .collect();

        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .key_context("Settings")
            .bg(palette.editor)
            .text_color(palette.text)
            .text_size(px(14.))
            .font_family(cx.theme().font_family.clone())
            .on_action(cx.listener(|this, _: &CloseWindow, window, cx| {
                this.save_fields(window, cx);
                window.remove_window();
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
            .children(self.error.clone().map(|error| {
                div()
                    .flex_none()
                    .px(px(16.))
                    .py(px(6.))
                    .border_b_1()
                    .border_color(palette.line)
                    .text_color(palette.error)
                    .child(error)
            }))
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
    }
}
