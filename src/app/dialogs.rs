use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Div, Entity, EventEmitter, FocusHandle, Focusable as _,
    FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Pixels,
    Render, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    point, px,
};
use rever_ui::{Palette, icon_button};

use super::CloseForm;
use super::controls::{normal, text_input};
use super::theme::Colors;
use super::value_panel::ValuePanel;
use crate::db::{Engine, Password};
use crate::local::Approval;
use crate::project::Connection;

const VALUE_WIDTH: f32 = 860.;
const VALUE_HEIGHT: f32 = 600.;
const NAME_WIDTH: f32 = 110.;
const LINE: Pixels = px(32.);
const TITLE_CHARS: usize = 60;
// A SHA-256 is 64
const VALUE_CHARS: usize = 72;

pub fn dialog_frame(width: f32, cx: &App) -> Div {
    let palette = *cx.global::<Palette>();

    v_flex()
        .w(px(width))
        .max_w_full()
        .bg(cx.global::<Colors>().raised)
        .text_color(palette.text)
        .border_1()
        .border_color(palette.line_strong)
        .rounded(px(7.))
        .shadow_lg()
}

pub fn dialog_head(palette: Palette) -> Div {
    h_flex()
        .h(px(32.))
        .flex_none()
        .pl(px(10.))
        .pr(px(5.))
        .border_b_1()
        .border_color(palette.line)
        .font_weight(FontWeight::SEMIBOLD)
}

pub fn dialog_foot(palette: Palette) -> Div {
    h_flex()
        .flex_none()
        .px(px(10.))
        .py(px(8.))
        .gap(px(6.))
        .border_t_1()
        .border_color(palette.line)
}

// A key that was down before a question came up is no answer to it. A field answers Enter before
// this is asked, so a dialog that guards its field also takes Enter from it in `keys`
pub fn ignore_held(event: &KeyDownEvent, window: &mut Window, cx: &mut App) {
    if event.is_held && matches!(event.keystroke.key.as_str(), "enter" | "space") {
        window.prevent_default();
        cx.stop_propagation();
    }
}

pub fn is_enter(event: &KeyDownEvent) -> bool {
    event.keystroke.key == "enter" && !event.keystroke.modifiers.modified()
}

pub enum DialogEvent<T> {
    Closed,
    Done(T),
}

// The value panel in the middle of the window
pub struct ValueDialog {
    panel: Entity<ValuePanel>,
    focus: FocusHandle,
}

impl EventEmitter<DialogEvent<()>> for ValueDialog {}

impl ValueDialog {
    pub fn new(panel: Entity<ValuePanel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);

        Self { panel, focus }
    }
}

impl Render for ValueDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        dialog_frame(VALUE_WIDTH, cx)
            .h(px(VALUE_HEIGHT))
            .max_h_full()
            .overflow_hidden()
            .track_focus(&self.focus)
            .key_context("ConnectionForm")
            .on_action(cx.listener(|_, _: &CloseForm, _, cx| cx.emit(DialogEvent::Closed)))
            .child(self.panel.clone())
    }
}

pub struct SaveAs {
    name: Entity<InputState>,
    // A second Enter would find the file of the first one
    is_saving: bool,
    error: Option<SharedString>,
}

impl EventEmitter<DialogEvent<SharedString>> for SaveAs {}

impl SaveAs {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx));
        name.update(cx, |name, cx| name.focus(window, cx));
        cx.subscribe(&name, |this, _, event: &InputEvent, cx| match event {
            InputEvent::PressEnter { .. } => this.save(cx),
            InputEvent::Change => {
                this.error = None;
                cx.notify();
            }
            _ => {}
        })
        .detach();

        Self {
            name,
            is_saving: false,
            error: None,
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.is_saving, true) {
            return;
        }

        let name = self.name.read(cx).value();
        cx.emit(DialogEvent::Done(name));
    }

    pub fn fail(&mut self, message: String, cx: &mut Context<Self>) {
        self.is_saving = false;
        self.error = Some(message.into());
        cx.notify();
    }
}

impl Render for SaveAs {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let is_empty = self.name.read(cx).value().trim().is_empty();

        dialog_frame(400., cx)
            .key_context("ConnectionForm")
            .on_action(cx.listener(|_, _: &CloseForm, _, cx| cx.emit(DialogEvent::Closed)))
            .child(dialog_head(palette).child("Save query"))
            .child(
                v_flex()
                    .p(px(12.))
                    .gap(px(8.))
                    .child(
                        text_input(&self.name)
                            .aria_label("Name")
                            .suffix(div().text_color(palette.faint).child(".sql")),
                    )
                    .children(
                        self.error
                            .clone()
                            .map(|error| div().text_color(palette.error).child(error)),
                    ),
            )
            .child(
                dialog_foot(palette)
                    .child(div().flex_1())
                    .child(
                        normal(Button::new("cancel"))
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DialogEvent::Closed))),
                    )
                    .child(
                        normal(Button::new("save"))
                            .primary()
                            .label("Save")
                            .disabled(is_empty)
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    ),
            )
    }
}

// The middle goes: a path tells where it is at the start and what it is at the end.
// Marks that hide or reorder text would let a value look like another one
fn short(text: &str, max: usize) -> String {
    let chars: Vec<char> = text
        .chars()
        .map(|c| match c {
            '\u{ad}'
            | '\u{61c}'
            | '\u{180e}'
            | '\u{feff}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}' => char::REPLACEMENT_CHARACTER,
            c if c.is_control() => char::REPLACEMENT_CHARACTER,
            c => c,
        })
        .collect();
    if chars.len() <= max {
        return chars.into_iter().collect();
    }

    let half = max / 2;
    let start: String = chars[..half].iter().collect();
    let end: String = chars[chars.len() - half..].iter().collect();
    format!("{start}…{end}")
}

// Shown when a pulled project file points a known connection at another place
pub struct Changed {
    pub connection: Connection,
    // None for a connection never opened on this computer
    approved: Option<Vec<(String, String)>>,
    password: Entity<InputState>,
    approve_focus: FocusHandle,
    // A click beside the controls leaves the keys in the dialog
    trap: FocusHandle,
    scroll: ScrollHandle,
}

impl EventEmitter<DialogEvent<Option<Password>>> for Changed {}

impl Changed {
    pub fn new(
        connection: Connection,
        approval: Option<&Approval>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let password = cx.new(|cx| {
            let host = connection
                .target
                .server()
                .map_or("", |server| server.host.as_str());
            InputState::new(window, cx)
                .masked(true)
                .placeholder(format!("Password for {}", short(host, TITLE_CHARS)))
        });
        let approve_focus = cx.focus_handle();
        // A file has no password, and keys do not reach the dialog from a field that is not there
        if connection.target.server().is_some() {
            password.update(cx, |password, cx| password.focus(window, cx));
        } else {
            approve_focus.focus(window, cx);
        }

        Self {
            connection,
            approved: approval.map(|approval| approval.target.clone()),
            password,
            approve_focus,
            trap: cx.focus_handle(),
            scroll: ScrollHandle::new(),
        }
    }

    // Nobody approves a row they could not see: each try shows the next page first
    fn approve(&mut self, cx: &mut Context<Self>) {
        let offset = self.scroll.offset();
        let hidden = self.scroll.max_offset().y + offset.y;
        if hidden > px(1.) {
            // The last line of one page is the first of the next
            let page = (self.scroll.bounds().size.height - LINE).max(LINE);
            self.scroll
                .set_offset(point(offset.x, offset.y - hidden.min(page)));
            cx.notify();
            return;
        }

        let password = self.password.read(cx).value();
        let password = (!password.is_empty()).then(|| Password::from(password.to_string()));
        cx.emit(DialogEvent::Done(password));
    }

    // A focused button answers Enter itself
    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let is_ours =
            self.trap.is_focused(window) || self.password.focus_handle(cx).is_focused(window);
        if is_enter(event) && is_ours {
            window.prevent_default();
            cx.stop_propagation();
            self.approve(cx);
        }
    }
}

impl Render for Changed {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let colors = *cx.global::<Colors>();
        let mono = cx.theme().mono_font_family.clone();
        let now = self.connection.details();
        let approved = self.approved.as_deref().unwrap_or_default();
        let mut names: Vec<&String> = approved.iter().chain(&now).map(|(name, _)| name).collect();
        let mut seen = std::collections::HashSet::new();
        names.retain(|name| seen.insert(*name));
        let find = |details: &[(String, String)], name: &str| {
            details
                .iter()
                .find(|(other, _)| other == name)
                .map(|(_, value)| value.clone())
        };
        let row = || {
            h_flex()
                .flex_none()
                .items_start()
                .gap(px(12.))
                .px(px(12.))
                .py(px(4.))
                .border_b_1()
                .border_color(palette.line)
        };
        let rows = names.into_iter().map(|name| {
            let before = find(approved, name);
            let after = find(&now, name);
            let is_changed = self.approved.is_some() && before != after;
            let shown = |value: Option<String>| {
                value.map_or_else(|| "–".to_string(), |value| short(&value, VALUE_CHARS))
            };

            row()
                .when(is_changed, |row| row.bg(colors.soft))
                .child(
                    div()
                        .w(px(NAME_WIDTH))
                        .flex_none()
                        .text_color(palette.muted)
                        .child(name.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(mono.clone())
                        .text_size(px(13.))
                        .child(shown(before)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(mono.clone())
                        .text_size(px(13.))
                        .when(is_changed, |value| value.text_color(colors.draft))
                        .child(shown(after)),
                )
        });
        let has_password = self.connection.target.engine() != Engine::Sqlite;
        let connection_name = short(&self.connection.name, TITLE_CHARS);
        let title = if self.approved.is_some() {
            format!("{connection_name} changed in unidb.toml")
        } else if self.connection.ssh.is_some() {
            format!("{connection_name} connects through SSH")
        } else {
            format!("{connection_name} signs in with a key file")
        };

        dialog_frame(560., cx)
            .max_h_full()
            .key_context("ConnectionForm Guarded")
            .capture_key_down(ignore_held)
            .on_key_down(cx.listener(Self::on_key))
            .on_action(cx.listener(|_, _: &CloseForm, _, cx| cx.emit(DialogEvent::Closed)))
            .child(
                dialog_head(palette)
                    .child(div().flex_1().min_w_0().truncate().child(title))
                    .child(
                        icon_button("close-changed", IconName::Close, false, cx)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DialogEvent::Closed))),
                    ),
            )
            .child(
                row()
                    .text_color(palette.muted)
                    .child(div().w(px(NAME_WIDTH)).flex_none())
                    .child(div().flex_1().child("Approved"))
                    .child(div().flex_1().child("Now")),
            )
            .child(
                v_flex()
                    .relative()
                    .min_h_0()
                    .child(
                        v_flex()
                            .id("changed-rows")
                            .track_scroll(&self.scroll)
                            .min_h_0()
                            .overflow_y_scroll()
                            .children(rows),
                    )
                    .vertical_scrollbar(&self.scroll),
            )
            .when(has_password, |dialog| {
                dialog.child(
                    h_flex()
                        .flex_none()
                        .p(px(12.))
                        .gap(px(12.))
                        .child(
                            div()
                                .w(px(NAME_WIDTH))
                                .flex_none()
                                .text_color(palette.muted)
                                .child("Password"),
                        )
                        .child(text_input(&self.password).aria_label("Password")),
                )
            })
            .child(
                dialog_foot(palette)
                    .child(div().flex_1())
                    .child(
                        normal(Button::new("cancel"))
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DialogEvent::Closed))),
                    )
                    .child(
                        normal(Button::new("approve"))
                            .track_focus(&self.approve_focus)
                            .primary()
                            .label("Approve and connect")
                            .on_click(cx.listener(|this, _, _, cx| this.approve(cx))),
                    ),
            )
            // What is open behind it has its own Tab stops
            .focus_trap("changed", &self.trap)
    }
}

// A database opened by its address has no form to type the password into
pub struct SignIn {
    title: SharedString,
    error: Option<SharedString>,
    password: Entity<InputState>,
}

impl EventEmitter<DialogEvent<Password>> for SignIn {}

impl SignIn {
    pub fn new(
        connection: &Connection,
        error: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let title = connection
            .target
            .server()
            .map(|server| {
                let user = short(&server.user, TITLE_CHARS);
                format!(
                    "Password for {user} at {}",
                    short(&server.host, TITLE_CHARS)
                )
            })
            .unwrap_or_default();
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        password.update(cx, |password, cx| password.focus(window, cx));
        cx.subscribe(&password, |this, _, event: &InputEvent, cx| match event {
            InputEvent::PressEnter { .. } => this.connect(cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        })
        .detach();

        Self {
            title: title.into(),
            error,
            password,
        }
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        let password = self.password.read(cx).value();
        if !password.is_empty() {
            cx.emit(DialogEvent::Done(Password::from(password.to_string())));
        }
    }
}

impl Render for SignIn {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let is_empty = self.password.read(cx).value().is_empty();

        dialog_frame(400., cx)
            .key_context("ConnectionForm")
            .on_action(cx.listener(|_, _: &CloseForm, _, cx| cx.emit(DialogEvent::Closed)))
            .child(
                dialog_head(palette).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(self.title.clone()),
                ),
            )
            .child(
                v_flex()
                    .p(px(12.))
                    .gap(px(8.))
                    .child(text_input(&self.password).aria_label("Password"))
                    .children(
                        self.error
                            .clone()
                            .map(|error| div().text_color(palette.error).child(error)),
                    ),
            )
            .child(
                dialog_foot(palette)
                    .child(div().flex_1())
                    .child(
                        normal(Button::new("cancel"))
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DialogEvent::Closed))),
                    )
                    .child(
                        normal(Button::new("connect"))
                            .primary()
                            .label("Connect")
                            .disabled(is_empty)
                            .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
                    ),
            )
    }
}
