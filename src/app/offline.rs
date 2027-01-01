use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, h_flex, v_flex};
use gpui_kit::{
    App, ClickEvent, Context, Div, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, WeakEntity,
    Window, div, px,
};
use rever_ui::Palette;

use super::controls::normal;
use super::shell::Shell;
use crate::db::DbError;
use crate::project::Connection;

const REASON_CHARS: usize = 2_000;

// A connection whose server can not be reached
pub struct Offline {
    connection_id: String,
    title: SharedString,
    reason: SharedString,
    is_trying: bool,
    // A database opened by its address has no form
    has_form: bool,
    shell: WeakEntity<Shell>,
}

impl Offline {
    pub fn new(
        connection: &Connection,
        error: &DbError,
        is_trying: bool,
        has_form: bool,
        shell: WeakEntity<Shell>,
    ) -> Self {
        let lines = [
            Some(&error.message),
            error.detail.as_ref(),
            error.hint.as_ref(),
        ];
        let lines: Vec<&str> = lines.into_iter().flatten().map(String::as_str).collect();
        let reason: String = lines.join("\n").chars().take(REASON_CHARS).collect();

        // A server that answers with a refusal is not offline
        let title = if error.code.is_none() {
            format!("{} is offline", connection.shown_name())
        } else {
            format!("Cannot connect to {}", connection.shown_name())
        };

        Self {
            connection_id: connection.connection_id.clone(),
            title: title.into(),
            reason: reason.into(),
            is_trying,
            has_form,
            shell,
        }
    }

    // In place of the rows
    pub fn page(&self, cx: &App) -> impl IntoElement + use<> {
        let palette = *cx.global::<Palette>();

        v_flex()
            .id("offline")
            .size_full()
            .overflow_y_scroll()
            .items_center()
            .justify_center()
            .p(px(20.))
            .gap(px(12.))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.title.clone()),
            )
            .child(
                div()
                    .max_w(px(560.))
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(cx.theme().mono_font_size)
                    .text_color(palette.muted)
                    .child(self.reason.clone()),
            )
            .child(self.buttons())
    }

    // Under rows that were read before
    pub fn strip(&self, cx: &App) -> impl IntoElement + use<> {
        let palette = *cx.global::<Palette>();

        h_flex()
            .id("offline")
            .flex_none()
            .flex_wrap()
            .gap(px(10.))
            .px(px(10.))
            .py(px(4.))
            .border_t_1()
            .border_color(palette.line)
            .bg(palette.panel)
            .child(
                // The warning about a changed host key is long, and the buttons stay in sight
                div()
                    .id("offline-reason")
                    .flex_1()
                    .min_w(px(200.))
                    .max_h(px(120.))
                    .overflow_y_scroll()
                    .text_color(palette.error)
                    .child(format!("{}: {}", self.title, self.reason)),
            )
            .child(self.buttons())
    }

    fn buttons(&self) -> Div {
        let on_shell = |act: fn(&mut Shell, &str, &mut Window, &mut Context<Shell>)| {
            let shell = self.shell.clone();
            let connection_id = self.connection_id.clone();
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                shell
                    .update(cx, |shell, cx| act(shell, &connection_id, window, cx))
                    .ok();
            }
        };
        let edit = self.has_form.then(|| {
            normal(Button::new("edit-connection"))
                .ghost()
                .label("Edit connection")
                .on_click(on_shell(Shell::edit_connection))
        });

        h_flex()
            .gap(px(8.))
            .child(
                normal(Button::new("reconnect"))
                    .icon(Lucide::RefreshCw)
                    .label(if self.is_trying {
                        "Connecting…"
                    } else {
                        "Reconnect"
                    })
                    .disabled(self.is_trying)
                    .on_click(on_shell(Shell::reconnect)),
            )
            .children(edit)
    }
}
