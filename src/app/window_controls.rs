use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Decorations, Hsla, InteractiveElement as _, IntoElement as _,
    ParentElement as _, Styled as _, Window, WindowControlArea, div, px,
};
use rever_ui::Palette;

use super::CloseWindow;

fn variant(
    foreground: Hsla,
    hover_foreground: Hsla,
    hover: Hsla,
    active: Hsla,
    cx: &App,
) -> ButtonCustomVariant {
    ButtonCustomVariant::new(cx)
        .foreground(foreground)
        .hover_foreground(hover_foreground)
        .hover(hover)
        .active(active)
}

fn control(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    palette: Palette,
    cx: &App,
) -> Button {
    Button::new(id)
        .custom(variant(
            palette.muted,
            palette.text,
            palette.active,
            palette.active,
            cx,
        ))
        .bg(palette.hover)
        .size(px(22.))
        .px_0()
        .rounded_full()
        .child(Icon::new(icon).size(px(12.)))
        .tooltip(label)
        .accessibility_label(label)
}

pub fn window_controls(window: &Window, cx: &App) -> AnyElement {
    if cfg!(target_os = "macos") || matches!(window.window_decorations(), Decorations::Server) {
        return div().into_any_element();
    }

    let palette = *cx.global::<Palette>();
    let supported = window.window_controls();
    let (maximize_icon, maximize_label) = if window.is_maximized() {
        (IconName::WindowRestore, "Restore")
    } else {
        (IconName::WindowMaximize, "Maximize")
    };

    h_flex()
        .px(px(10.))
        .gap(px(8.))
        .when(supported.minimize, |controls| {
            controls.child(
                control(
                    "window-minimize",
                    IconName::WindowMinimize,
                    "Minimize",
                    palette,
                    cx,
                )
                .window_control_area(WindowControlArea::Min)
                .on_click(|_, window, _| window.minimize_window()),
            )
        })
        .when(supported.maximize, |controls| {
            controls.child(
                control(
                    "window-maximize",
                    maximize_icon,
                    maximize_label,
                    palette,
                    cx,
                )
                .window_control_area(WindowControlArea::Max)
                .on_click(|_, window, _| window.zoom_window()),
            )
        })
        .child(
            control("window-close", IconName::WindowClose, "Close", palette, cx)
                .window_control_area(WindowControlArea::Close)
                .on_click(|_, window, cx| window.dispatch_action(Box::new(CloseWindow), cx)),
        )
        .into_any_element()
}
