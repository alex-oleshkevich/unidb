use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::{Selectable as _, Sizable as _, h_flex};
use gpui_kit::{
    App, Context, Div, Entity, FontWeight, IntoElement, ParentElement as _, Rems, SharedString,
    Styled as _, Window, div, px, transparent_black,
};
use rever_ui::Palette;

// 12 px at the usual size of the interface, and it grows with it
pub const SMALL_TEXT: Rems = Rems(12. / 14.);
// The kit draws an icon at three quarters of this, so icons come out at 14 px
const BUTTON_SIZE: f32 = 18.7;
const LABEL_WIDTH: f32 = 116.;

pub fn small(button: Button) -> Button {
    button
        .with_size(px(BUTTON_SIZE))
        .h(px(24.))
        .px(px(8.))
        .rounded(px(5.))
}

pub fn normal(button: Button) -> Button {
    small(button).h(px(28.)).px(px(10.))
}

pub fn text_input(state: &Entity<InputState>) -> Input {
    Input::new(state)
        .h(px(28.))
        .text_base()
        .bg(transparent_black())
}

// The kit's own rows are 12 px text
pub fn menu_item(label: impl Into<SharedString>) -> PopupMenuItem {
    let label = label.into();
    let shown = label.clone();

    PopupMenuItem::element(move |_, _| div().text_base().child(shown.clone()))
        .accessibility_label(label)
}

pub fn heading(text: impl Into<SharedString>) -> Div {
    div()
        .px(px(4.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

pub fn segments<V: 'static>(
    id: &'static str,
    labels: impl IntoIterator<Item = impl Into<SharedString>>,
    selected: usize,
    cx: &mut Context<V>,
    choose: impl Fn(&mut V, usize, &mut Window, &mut Context<V>) + Copy + 'static,
) -> Div {
    let palette = *cx.global::<Palette>();
    let buttons = labels.into_iter().enumerate().map(|(index, label)| {
        let is_selected = index == selected;
        let variant = ButtonCustomVariant::new(cx)
            .foreground(if is_selected {
                palette.text
            } else {
                palette.muted
            })
            .hover_foreground(palette.text)
            .hover(palette.hover)
            .active(palette.active);
        let button = Button::new((id, index))
            .custom(variant)
            .label(label)
            .selected(is_selected)
            .on_click(cx.listener(move |this, _, window, cx| choose(this, index, window, cx)));

        small(button)
    });
    let buttons: Vec<Button> = buttons.collect();

    h_flex().flex_none().gap(px(2.)).children(buttons)
}

pub fn form_row(label: &'static str, control: impl IntoElement, cx: &App) -> Div {
    h_flex()
        .w_full()
        .min_h(px(28.))
        .gap(px(10.))
        .child(
            div()
                .w(px(LABEL_WIDTH))
                .flex_none()
                .text_color(cx.global::<Palette>().muted)
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(control))
}
