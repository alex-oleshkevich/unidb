use std::time::{Duration, Instant};

use gpui_kit::base::{FocusTrapElement as _, TestSupportExt as _};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::v_flex;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use rever_ui::Palette;

use super::CloseForm;
use super::controls::{normal, text_input};
use super::dialogs::{dialog_foot, dialog_frame, dialog_head, ignore_held, is_enter};
use crate::db::Password;
use crate::ssh::{Question, QuestionKind};
use crate::visible::{short, visible};

const TITLE_CHARS: usize = 60;
// What is typed before the first pause was meant for the place that had the focus
const PAUSE: Duration = Duration::from_millis(500);

// What `ssh` asks while it signs in. It can come at any moment, so no key pressed for something
// else says yes
pub struct SshQuestion {
    kind: QuestionKind,
    title: SharedString,
    lines: Vec<SharedString>,
    was_refused: bool,
    secret: Entity<InputState>,
    cancel_focus: FocusHandle,
    trap: FocusHandle,
    // While it is empty, how long no key was pressed
    quiet_since: Instant,
}

// None is a refusal
impl EventEmitter<Option<Password>> for SshQuestion {}

impl SshQuestion {
    pub fn new(question: &Question, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let secret = cx.new(|cx| InputState::new(window, cx).masked(true));
        cx.subscribe_in(
            &secret,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.is_too_soon(window, cx);
                }
            },
        )
        .detach();
        let cancel_focus = cx.focus_handle();
        if question.kind == QuestionKind::Secret {
            secret.update(cx, |secret, cx| secret.focus(window, cx));
        } else {
            cancel_focus.focus(window, cx);
        }

        let about = short(&question.about, TITLE_CHARS);
        let title = match question.kind {
            QuestionKind::HostKey => format!("{about}: unknown SSH host"),
            QuestionKind::Secret => format!("{about}: SSH sign in"),
            QuestionKind::Confirm | QuestionKind::Notice => format!("{about}: SSH key"),
        };
        // The buttons ask it
        let lines = question
            .text
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.contains("(yes/no"))
            .map(|line| visible(&line.trim_end_matches([' ', '\r']).replace('\t', "    ")).into())
            .collect();

        Self {
            kind: question.kind,
            title: title.into(),
            lines,
            was_refused: question.was_refused,
            secret,
            cancel_focus,
            trap: cx.focus_handle(),
            quiet_since: Instant::now(),
        }
    }

    fn is_too_soon(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let is_too_soon = self.quiet_since.elapsed() < PAUSE;
        if is_too_soon {
            self.quiet_since = Instant::now();
            self.secret
                .update(cx, |secret, cx| secret.set_value("", window, cx));
        }

        is_too_soon
    }

    // A key that answers nothing is still a key, and the pause starts after it
    fn before_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        // Shift+Space types a space, so its own change restarts the pause or keeps the text
        let answers_nothing = match stroke.key.as_str() {
            "enter" => event.is_held || stroke.modifiers.modified(),
            "space" => event.is_held,
            _ => false,
        };
        if answers_nothing && self.secret.read(cx).value().is_empty() {
            self.quiet_since = Instant::now();
        }
        ignore_held(event, window, cx);
    }

    // The buttons answer Enter themselves
    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if is_enter(event) && self.secret.focus_handle(cx).is_focused(window) {
            window.prevent_default();
            cx.stop_propagation();
            if !self.is_too_soon(window, cx) {
                self.accept(cx);
            }
        }
    }

    fn accept(&mut self, cx: &mut Context<Self>) {
        let answer = match self.kind {
            QuestionKind::HostKey | QuestionKind::Confirm => "yes".to_string(),
            QuestionKind::Secret => self.secret.read(cx).value().to_string(),
            QuestionKind::Notice => return,
        };
        cx.emit(Some(Password::from(answer)));
    }
}

impl Render for SshQuestion {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let accept = match self.kind {
            QuestionKind::HostKey => Some("Trust and connect"),
            QuestionKind::Secret => Some("Connect"),
            QuestionKind::Confirm => Some("Allow"),
            QuestionKind::Notice => None,
        };
        let said: Vec<&str> = self.lines.iter().map(|line| line.as_ref()).collect();
        let text = v_flex()
            .id("ssh-text")
            .role(Role::Status)
            .aria_label(said.join("\n"))
            .test_support()
            .max_h(px(280.))
            .overflow_y_scroll()
            .gap(px(4.))
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(cx.theme().mono_font_size)
            .children(self.lines.iter().map(|line| div().child(line.clone())));

        dialog_frame(560., cx)
            .key_context("ConnectionForm Guarded")
            .capture_key_down(cx.listener(Self::before_key))
            .on_key_down(cx.listener(Self::on_key))
            .on_action(cx.listener(|_, _: &CloseForm, _, cx| cx.emit(None)))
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
                    .gap(px(10.))
                    .child(text)
                    .children((self.kind == QuestionKind::Secret).then(|| {
                        text_input(&self.secret)
                            .aria_label("SSH answer")
                            .into_any_element()
                    }))
                    .children(self.was_refused.then(|| {
                        div()
                            .text_color(palette.error)
                            .child("The saved one was refused")
                    })),
            )
            .child(
                dialog_foot(palette)
                    .child(div().flex_1())
                    .child(
                        normal(Button::new("refuse"))
                            .track_focus(&self.cancel_focus)
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(None))),
                    )
                    .children(accept.map(|label| {
                        normal(Button::new("accept"))
                            .primary()
                            .label(label)
                            .on_click(cx.listener(|this, _, _, cx| this.accept(cx)))
                    })),
            )
            // What is open behind it has its own Tab stops
            .focus_trap("ssh-question", &self.trap)
    }
}
