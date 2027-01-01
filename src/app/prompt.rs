use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, PromptButton, PromptHandle, PromptLevel, PromptResponse,
    Render, RenderablePromptHandle, SharedString, Styled as _, Window, div, px,
};
use rever_ui::Palette;

use super::dialogs::ignore_held;

struct ThemedPrompt {
    message: SharedString,
    detail: Option<SharedString>,
    labels: Vec<SharedString>,
    cancel: usize,
    // One per answer, the default first.
    focus: Vec<FocusHandle>,
    trap: FocusHandle,
}

impl EventEmitter<PromptResponse> for ThemedPrompt {}

impl Focusable for ThemedPrompt {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus[0].clone()
    }
}

impl Render for ThemedPrompt {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let cancel = self.cancel;

        // The first answer is the default; they show in the reverse order
        let buttons = self.labels.iter().enumerate().rev().map(|(index, label)| {
            let button = Button::new(("prompt-answer", index))
                .track_focus(&self.focus[index])
                .label(label.clone())
                .h(px(28.))
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(PromptResponse(index))));

            if index == 0 {
                button.primary()
            } else if index == cancel {
                button.ghost()
            } else {
                button
            }
        });

        let card = v_flex()
            .w(px(360.))
            .p(px(12.))
            .gap(px(10.))
            .bg(palette.panel)
            .border_1()
            .border_color(palette.line)
            .rounded(px(6.))
            .shadow_lg()
            .text_color(palette.text)
            .capture_key_down(ignore_held)
            .on_key_down(
                cx.listener(move |this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    let focused = this
                        .focus
                        .iter()
                        .position(|handle| handle.is_focused(window))
                        .unwrap_or(0);
                    match event.keystroke.key.as_str() {
                        "enter" | "space" => cx.emit(PromptResponse(focused)),
                        "escape" => cx.emit(PromptResponse(cancel)),
                        _ => return,
                    }
                    cx.stop_propagation();
                    window.prevent_default();
                }),
            )
            .child(
                div()
                    .text_base()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(self.message.clone()),
            )
            .children(
                self.detail
                    .clone()
                    .map(|detail| div().mt(px(-6.)).text_color(palette.muted).child(detail)),
            )
            .child(h_flex().justify_end().gap(px(6.)).children(buttons))
            // The window behind has its own Tab stops.
            .focus_trap("prompt", &self.trap);

        div()
            .size_full()
            .occlude()
            .absolute()
            .top_0()
            .left_0()
            .flex()
            .items_center()
            .justify_center()
            // A prompt is drawn beside the view that sets the font
            .font_family(cx.theme().font_family.clone())
            .child(card)
    }
}

pub fn themed_prompt(
    _level: PromptLevel,
    message: &str,
    detail: Option<&str>,
    actions: &[PromptButton],
    handle: PromptHandle,
    window: &mut Window,
    cx: &mut App,
) -> RenderablePromptHandle {
    let prompt = cx.new(|cx| ThemedPrompt {
        message: message.to_string().into(),
        detail: detail.map(|detail| detail.to_string().into()),
        labels: actions
            .iter()
            .map(|action| action.label().clone())
            .collect(),
        cancel: actions
            .iter()
            .position(PromptButton::is_cancel)
            .unwrap_or(actions.len() - 1),
        focus: actions
            .iter()
            .map(|_| cx.focus_handle().tab_stop(true))
            .collect(),
        trap: cx.focus_handle(),
    });

    handle.with_view(prompt, window, cx)
}
