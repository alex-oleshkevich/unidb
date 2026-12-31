use std::sync::Arc;

use gpui_kit::component::highlighter::ThemeStyle;
use gpui_kit::component::{Theme, ThemeMode, oklch};
use gpui_kit::{App, Global, Hsla, SharedString, Window, WindowAppearance, px, transparent_black};
use rever_ui::{Palette, apply_theme};

use super::preferences::{self, Preferences};
use crate::settings::{Layer, Setting, Settings, Value};

const UI_FONTS: [&str; 5] = [
    "Inter",
    "Adwaita Sans",
    "Cantarell",
    "Noto Sans",
    "DejaVu Sans",
];
const CODE_FONTS: [&str; 4] = [
    "JetBrains Mono",
    "Adwaita Mono",
    "DejaVu Sans Mono",
    "Noto Sans Mono",
];

#[derive(Clone, Copy)]
pub struct Colors {
    pub keyword: Hsla,
    pub string: Hsla,
    pub number: Hsla,
    pub type_name: Hsla,
    pub function: Hsla,
    pub raised: Hsla,
    pub draft: Hsla,
    // The accent at 16 %: a selected row
    pub soft: Hsla,
}

impl Global for Colors {}

pub struct RowHeight(pub f32);

impl Global for RowHeight {}

impl Colors {
    fn of(mode: ThemeMode) -> Self {
        if mode.is_dark() {
            Self {
                keyword: oklch(0.8, 0.09, 300.),
                string: oklch(0.81, 0.08, 140.),
                number: oklch(0.81, 0.08, 60.),
                type_name: oklch(0.81, 0.07, 210.),
                function: oklch(0.8, 0.08, 255.),
                raised: oklch(0.25, 0.008, 255.),
                draft: oklch(0.82, 0.1, 80.),
                soft: oklch(0.77, 0.1, 255.).alpha(0.16),
            }
        } else {
            Self {
                keyword: oklch(0.45, 0.16, 300.),
                string: oklch(0.43, 0.1, 140.),
                number: oklch(0.45, 0.11, 60.),
                type_name: oklch(0.44, 0.09, 210.),
                function: oklch(0.44, 0.14, 255.),
                raised: oklch(0.995, 0.003, 255.),
                draft: oklch(0.47, 0.1, 70.),
                soft: oklch(0.46, 0.15, 255.).alpha(0.16),
            }
        }
    }
}

pub fn follow(window: &mut Window, cx: &mut App) {
    apply(mode_of(window.appearance(), cx), cx);
    window
        .observe_window_appearance(|window, cx| apply(mode_of(window.appearance(), cx), cx))
        .detach();
}

pub fn toggle(cx: &mut App) {
    let next = if Theme::global(cx).mode.is_dark() {
        "light"
    } else {
        "dark"
    };
    preferences::set(Setting::Theme, Some(Value::Text(next.to_string())), cx);
}

pub fn apply_chosen(cx: &mut App) {
    apply(mode_of(cx.window_appearance(), cx), cx);
    cx.refresh_windows();
}

// How the program looks is the user's choice alone, one for all windows
fn chosen(cx: &App) -> Settings {
    Settings {
        user: cx.global::<Preferences>().user.clone(),
        project: Layer::default(),
    }
}

fn mode_of(appearance: WindowAppearance, cx: &App) -> ThemeMode {
    match chosen(cx).text(Setting::Theme).as_str() {
        "light" => return ThemeMode::Light,
        "dark" => return ThemeMode::Dark,
        _ => {}
    }

    match appearance {
        WindowAppearance::Dark | WindowAppearance::VibrantDark => ThemeMode::Dark,
        WindowAppearance::Light | WindowAppearance::VibrantLight => ThemeMode::Light,
    }
}

fn apply(mode: ThemeMode, cx: &mut App) {
    let palette = if mode.is_dark() {
        Palette::dark()
    } else {
        Palette::light()
    };
    let colors = Colors::of(mode);
    let installed = cx.text_system().all_font_names();
    let first = |wanted: &[&str]| {
        wanted
            .iter()
            .find(|name| installed.iter().any(|font| font == *name))
            .map(|name| SharedString::from(name.to_string()))
    };
    let settings = chosen(cx);
    let chosen = |setting| first(&[settings.text(setting).as_str()]);
    let ui_font = chosen(Setting::UiFont).or_else(|| first(&UI_FONTS));
    let code_font = chosen(Setting::CodeFont).or_else(|| first(&CODE_FONTS));
    let size = |setting| px(settings.number(setting) as f32);

    apply_theme(
        mode,
        palette,
        size(Setting::UiSize),
        size(Setting::CodeSize),
        cx,
    );

    // Theme::change inside apply_theme reloads every colour, so these go in a second update
    Theme::update(cx, |theme| {
        // The kit fills its inputs with this one
        theme.colors.background = palette.editor;
        theme.colors.button = transparent_black();
        theme.colors.button_hover = palette.hover;
        theme.colors.button_active = palette.active;
        theme.colors.button_foreground = palette.text;
        theme.colors.popover = colors.raised;
        // Stronger than the active line it lies on
        theme.colors.selection = palette.accent.alpha(0.3);
        theme.colors.tab_active = palette.editor;
        theme.colors.list_active = colors.soft;
        // The grid draws its own lines and selection, so both end at the last column
        theme.colors.table = palette.editor;
        theme.colors.table_head = palette.editor;
        theme.colors.table_head_foreground = palette.text;
        theme.colors.table_row_border = transparent_black();
        theme.colors.table_hover = transparent_black();
        theme.colors.table_active = transparent_black();
        theme.colors.table_active_border = transparent_black();
        let style = &mut Arc::make_mut(&mut theme.highlight_theme).style;
        style.editor_background = Some(palette.editor);
        style.editor_gutter_background = Some(palette.editor);
        style.editor_active_line = Some(palette.hover);

        let syntax = &mut style.syntax;
        syntax.string = syntax_style(colors.string, false);
        syntax.number = syntax_style(colors.number, false);
        syntax.boolean = syntax_style(colors.keyword, false);
        syntax.constant = syntax_style(colors.keyword, false);
        syntax.keyword = syntax_style(colors.keyword, false);
        syntax.type_ = syntax_style(colors.type_name, false);
        syntax.attribute = syntax_style(colors.type_name, false);
        syntax.function = syntax_style(colors.function, false);
        syntax.comment = syntax_style(palette.faint, true);

        if let Some(font) = ui_font {
            theme.font_family = font;
        }
        if let Some(font) = code_font {
            theme.mono_font_family = font;
        }
    });
    cx.set_global(colors);
    // 24 and 30 at the usual size of the code
    let around_text = match settings.text(Setting::TableRows).as_str() {
        "normal" => 17.,
        _ => 11.,
    };
    let code_size = settings.number(Setting::CodeSize) as f32;
    cx.set_global(RowHeight(code_size + around_text));
}

fn syntax_style(color: Hsla, italic: bool) -> Option<ThemeStyle> {
    let rgb = color.to_rgb();
    let channel = |value: f32| (value * 255.).round() as u8;
    let hex = format!(
        "#{:02x}{:02x}{:02x}",
        channel(rgb.r),
        channel(rgb.g),
        channel(rgb.b)
    );
    let font_style = italic.then_some("italic");

    serde_json::from_value(serde_json::json!({ "color": hex, "font_style": font_style })).ok()
}
