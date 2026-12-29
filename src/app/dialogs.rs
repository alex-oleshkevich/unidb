use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Div, Entity, EventEmitter, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, Styled as _, Window, div, px,
};
use rever_ui::{Palette, icon_button};

use super::CloseForm;
use super::controls::{normal, text_input};
use super::theme::Colors;
use crate::db::{Engine, Password, Target};
use crate::local::Approval;
use crate::project::Connection;

const NAME_WIDTH: f32 = 110.;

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

pub enum DialogEvent<T> {
    Closed,
    Done(T),
}

pub struct SaveAs {
    name: Entity<InputState>,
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

        Self { name, error: None }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let name = self.name.read(cx).value();
        cx.emit(DialogEvent::Done(name));
    }

    pub fn fail(&mut self, message: String, cx: &mut Context<Self>) {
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

// Shown when a pulled project file points a known connection at another place
pub struct Changed {
    pub index: usize,
    connection: Connection,
    approved: Vec<(String, String)>,
    password: Entity<InputState>,
}

impl EventEmitter<DialogEvent<Option<Password>>> for Changed {}

impl Changed {
    pub fn new(
        index: usize,
        connection: Connection,
        approval: &Approval,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let password = cx.new(|cx| {
            let host = match &connection.target {
                Target::Sqlite(_) => String::new(),
                Target::Postgres(server) | Target::MySql(server) => server.host.clone(),
            };
            InputState::new(window, cx)
                .masked(true)
                .placeholder(format!("Password for {host}"))
        });
        password.update(cx, |password, cx| password.focus(window, cx));
        cx.subscribe(&password, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.approve(cx);
            }
        })
        .detach();

        Self {
            index,
            connection,
            approved: approval.target.clone(),
            password,
        }
    }

    fn approve(&mut self, cx: &mut Context<Self>) {
        let password = self.password.read(cx).value();
        let password = (!password.is_empty()).then(|| Password::from(password.to_string()));
        cx.emit(DialogEvent::Done(password));
    }
}

impl Render for Changed {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let colors = *cx.global::<Colors>();
        let mono = cx.theme().mono_font_family.clone();
        let now = self.connection.details();
        let mut names: Vec<&String> = self
            .approved
            .iter()
            .chain(&now)
            .map(|(name, _)| name)
            .collect();
        let mut seen = std::collections::HashSet::new();
        names.retain(|name| seen.insert(*name));
        let find = |details: &[(String, String)], name: &str| {
            details
                .iter()
                .find(|(other, _)| other == name)
                .map_or_else(|| "–".to_string(), |(_, value)| value.clone())
        };
        let row = || {
            h_flex()
                .items_start()
                .gap(px(12.))
                .px(px(12.))
                .py(px(4.))
                .border_b_1()
                .border_color(palette.line)
        };
        let rows = names.into_iter().map(|name| {
            let before = find(&self.approved, name);
            let after = find(&now, name);
            let is_changed = before != after;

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
                        .child(before),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(mono.clone())
                        .text_size(px(13.))
                        .when(is_changed, |value| value.text_color(colors.draft))
                        .child(after),
                )
        });
        let has_password = self.connection.target.engine() != Engine::Sqlite;

        dialog_frame(560., cx)
            .key_context("ConnectionForm")
            .on_action(cx.listener(|_, _: &CloseForm, _, cx| cx.emit(DialogEvent::Closed)))
            .child(
                dialog_head(palette)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(format!("{} changed in unidb.toml", self.connection.name)),
                    )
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
            .children(rows)
            .when(has_password, |dialog| {
                dialog.child(
                    h_flex()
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
                            .primary()
                            .label("Approve and connect")
                            .on_click(cx.listener(|this, _, _, cx| this.approve(cx))),
                    ),
            )
    }
}
