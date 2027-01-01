use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Copy, Editor, EditorState};
use gpui_kit::component::scroll::{ScrollableElement as _, ScrollbarAxis};
use gpui_kit::component::table::TableState;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, ElementExt as _, Icon, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, EntityId, Focusable as _, FontFeatures,
    InteractiveElement as _, IntoElement, ListHorizontalSizingBehavior, ParentElement as _, Pixels,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    UniformListScrollHandle, Window, div, px, uniform_list,
};
use rever_ui::{Palette, icon_button};

use super::ToggleValue;
use super::clipboard::copy as copy_text;
use super::controls::{normal, segments};
use super::grid::{Grid, is_whole, short};
use super::reader::Heard;
use super::result::grouped;
use super::shell::Shell;
use super::tab::OpenTab;
use crate::catalog::Catalog;
use crate::db::Cell;
use crate::export::{Format, Options};
use crate::settings::{Setting, Settings};
use crate::text::CellStyle;
use crate::value::{HEX_ROW_BYTES, Related, Relations, folded, hex_row, pretty, unfolded};

// The arrow keys pass over many cells, and only the one they stop at is worth a query
const SETTLE: Duration = Duration::from_millis(120);
// The editor measures every line it wraps, which takes seconds for a long text
const WRAPPED_BYTES: usize = 4 * 1024;
// JetBrains Mono, in parts of the font size
const CHAR_WIDTH: f32 = 0.6;
const TEXT_PADDING: f32 = 34.;
const NAME_WIDTH: f32 = 120.;

#[derive(Clone, Copy, PartialEq)]
enum View {
    Value,
    Row,
    Related,
}

// One cell of one read of the rows
#[derive(Clone, Copy, PartialEq)]
struct Place {
    grid_id: EntityId,
    version: usize,
    row: usize,
    column: usize,
}

enum Content {
    Nothing,
    Reading,
    Null,
    Text {
        raw: SharedString,
        pretty: Option<SharedString>,
        len: usize,
    },
    Bytes {
        bytes: Rc<Vec<u8>>,
        len: usize,
    },
}

pub struct ValuePanel {
    tab: Option<OpenTab>,
    grid: Option<(Entity<TableState<Grid>>, Subscription)>,
    place: Option<Place>,
    // The relations come from it, and a refresh replaces it
    catalog: Option<Arc<Catalog>>,
    view: View,
    content: Content,
    is_raw: bool,
    // What the settings say; the button changes the one above
    opens_raw: bool,
    style: CellStyle,
    error: Option<SharedString>,
    relations: Relations,
    editor: Option<Entity<EditorState>>,
    // Where a long text was broken to fit into so many columns
    breaks: Vec<usize>,
    columns: Option<usize>,
    width: Rc<std::cell::Cell<Pixels>>,
    hex_scroll: UniformListScrollHandle,
    _read: Option<Task<()>>,
    _fold: Option<Task<()>>,
}

impl ValuePanel {
    pub fn new(
        shell: &Entity<Shell>,
        settings: &Entity<Settings>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe_in(settings, window, |this, settings, window, cx| {
            let settings = settings.read(cx);
            let style = CellStyle::of(settings);
            let is_raw = !settings.is_on(Setting::FormatDocuments);
            if this.opens_raw != is_raw {
                this.opens_raw = is_raw;
                this.is_raw = is_raw;
                this.fill_editor(window, cx);
            }
            this.style = style;
            cx.notify();
        })
        .detach();
        let opens_raw = !settings.read(cx).is_on(Setting::FormatDocuments);
        let style = CellStyle::of(settings.read(cx));
        cx.observe_in(shell, window, |this, shell, window, cx| {
            this.follow(shell.read(cx).inspected_tab(cx), window, cx);
        })
        .detach();

        Self {
            tab: None,
            grid: None,
            place: None,
            catalog: None,
            view: View::Value,
            content: Content::Nothing,
            is_raw: opens_raw,
            opens_raw,
            style,
            error: None,
            relations: Relations::default(),
            editor: None,
            breaks: Vec::new(),
            columns: None,
            width: Rc::default(),
            hex_scroll: UniformListScrollHandle::new(),
            _read: None,
            _fold: None,
        }
    }

    fn follow(&mut self, tab: Option<OpenTab>, window: &mut Window, cx: &mut Context<Self>) {
        let grid = tab.as_ref().and_then(|tab| tab.grid(cx));
        let followed = self.grid.as_ref().map(|(grid, _)| grid.entity_id());
        self.tab = tab;
        if grid.as_ref().map(Entity::entity_id) != followed {
            self.grid = grid.map(|grid| {
                let changes = cx.observe_in(&grid, window, |this, _, window, cx| {
                    this.sync(window, cx);
                });
                (grid, changes)
            });
        }
        self.sync(window, cx);
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let place = self.grid.as_ref().and_then(|(grid, _)| {
            let rows = grid.read(cx).delegate();
            let (row, column) = rows.selected_place()?;
            Some(Place {
                grid_id: grid.entity_id(),
                version: rows.version,
                row,
                column,
            })
        });
        let catalog = match &self.tab {
            Some(OpenTab::Table(tab)) => tab.read(cx).catalog(),
            _ => None,
        };
        let is_same_catalog = match (&self.catalog, &catalog) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (old, new) => old.is_none() && new.is_none(),
        };
        self.catalog = catalog;
        if place == self.place && (is_same_catalog || self.view != View::Related) {
            return;
        }

        // The relations belong to the row
        let is_same_row = self.view == View::Related
            && is_same_catalog
            && self.place.zip(place).is_some_and(|(old, new)| {
                Place {
                    column: new.column,
                    ..old
                } == new
            });
        self.place = place;
        if is_same_row {
            return;
        }
        self.load(window, cx);
        cx.notify();
    }

    pub fn show_value(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.view != View::Value {
            self.set_view(View::Value, window, cx);
        }
    }

    fn set_view(&mut self, view: View, window: &mut Window, cx: &mut Context<Self>) {
        self.view = view;
        self.load(window, cx);
        cx.notify();
    }

    // Only what is on the screen is worked out
    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._read = None;
        self._fold = None;
        self.editor = None;
        self.columns = None;
        self.error = None;
        self.relations = Relations::default();
        self.content = Content::Nothing;
        if self.view == View::Related && !matches!(self.tab, Some(OpenTab::Table(_))) {
            self.view = View::Value;
        }
        let Some((place, (grid, _))) = self.place.zip(self.grid.as_ref()) else {
            return;
        };

        match (self.view, &self.tab) {
            (View::Value, _) => {
                let rows = grid.read(cx).delegate();
                let cell = rows.row(place.row).and_then(|row| row.get(place.column));
                if let Some(cell) = cell.cloned() {
                    self.load_value(cell, place, window, cx);
                }
            }
            (View::Related, Some(OpenTab::Table(tab))) => {
                self.relations = tab.update(cx, |tab, cx| tab.relations(place.row, cx));
            }
            _ => {}
        }
    }

    fn load_value(
        &mut self,
        cell: Cell,
        place: Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cell = match cell {
            Cell::Number(text) => Cell::Text(text),
            cell => cell,
        };
        let len = match &cell {
            Cell::Null => {
                self.content = Content::Null;
                return;
            }
            Cell::Text(text) if text.len() <= WRAPPED_BYTES => {
                let pretty = pretty(text);
                let len = text.len();
                self.show(cell, pretty, len, window, cx);
                return;
            }
            Cell::Bytes { head, len, .. } if head.len() == *len => {
                let len = *len;
                self.show(cell, None, len, window, cx);
                return;
            }
            Cell::Number(text) | Cell::Text(text) => text.len(),
            Cell::CutText { len, .. } | Cell::Bytes { len, .. } => *len,
        };

        let read = match &self.tab {
            Some(OpenTab::Table(tab)) if !matches!(cell, Cell::Text(_)) => {
                tab.read(cx).read_value(place.row, place.column, cx)
            }
            _ => None,
        };
        self.content = Content::Reading;
        self._read = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            let (cell, len, heard, error) = match read {
                None => (cell, len, None, None),
                Some(read) => match read.await {
                    Ok((whole, len)) => (whole, len, Some(Heard::Answer), None),
                    Err(error) => (cell, len, Some(Heard::of(&error)), Some(error)),
                },
            };
            let (cell, pretty) = cx
                .background_spawn(async move {
                    let pretty = match &cell {
                        Cell::Text(text) => pretty(text),
                        _ => None,
                    };
                    (cell, pretty)
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                if let Some(heard) = heard
                    && let Some(OpenTab::Table(tab)) = &this.tab
                {
                    tab.update(cx, |tab, cx| tab.recheck(heard, window, cx));
                }
                this.error = error.map(|error| error.message.into());
                this.show(cell, pretty, len, window, cx);
                cx.notify();
            })
            .ok();
        }));
    }

    fn show(
        &mut self,
        cell: Cell,
        pretty: Option<String>,
        len: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.content = match cell {
            Cell::Null => Content::Null,
            Cell::Number(text) | Cell::Text(text) | Cell::CutText { head: text, .. } => {
                Content::Text {
                    raw: text.into(),
                    pretty: pretty.map(SharedString::from),
                    len,
                }
            }
            Cell::Bytes { head, .. } => Content::Bytes {
                bytes: Rc::new(head),
                len,
            },
        };
        self.fill_editor(window, cx);
        self.hex_scroll
            .scroll_to_item(0, gpui_kit::ScrollStrategy::Top);
    }

    fn fill_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // It would put its text in place of this one
        self._fold = None;
        let Content::Text { raw, pretty, .. } = &self.content else {
            return;
        };
        let text = pretty.as_ref().filter(|_| !self.is_raw).unwrap_or(raw);
        let text = text.clone();
        let is_json = pretty
            .as_ref()
            .is_some_and(|pretty| !pretty.starts_with('<'));
        if text.len() <= WRAPPED_BYTES {
            self.breaks.clear();
            self.columns = None;
            self.editor = Some(cx.new(|cx| viewer(text, is_json, true, window, cx)));
            return;
        }

        let columns = self.fitting_columns(cx);
        let is_new = self.columns.replace(columns).is_none();
        self._fold = Some(cx.spawn_in(window, async move |this, cx| {
            // A dragged edge asks for many widths
            if !is_new {
                cx.background_executor().timer(SETTLE).await;
            }
            let (text, breaks) = cx
                .background_spawn(async move { folded(&text, columns) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.breaks = breaks;
                this.editor = Some(cx.new(|cx| viewer(text.into(), is_json, false, window, cx)));
                cx.notify();
            })
            .ok();
        }));
    }

    fn fitting_columns(&self, cx: &Context<Self>) -> usize {
        let char_width = f32::from(cx.theme().mono_font_size) * CHAR_WIDTH;
        let columns = (f32::from(self.width.get()) - TEXT_PADDING) / char_width;

        columns.max(20.) as usize
    }

    // The breaks are ours, so a copied part must not bring them along
    fn copy_selection(&self, window: &Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.as_ref().filter(|_| !self.breaks.is_empty()) else {
            return;
        };
        // Its search field has a selection of its own
        if !editor.focus_handle(cx).is_focused(window) {
            return;
        }
        let editor = editor.read(cx);
        let mut ranges: Vec<_> = editor
            .selections()
            .into_iter()
            .map(|(range, _)| range)
            .filter(|range| !range.is_empty())
            .collect();
        if ranges.is_empty() {
            return;
        }

        ranges.sort_by_key(|range| range.start);
        let value = editor.value();
        let texts: Vec<String> = ranges
            .into_iter()
            .map(|range| unfolded(&value, range, &self.breaks))
            .collect();
        copy_text(texts.join("\n"), cx);
        cx.stop_propagation();
    }

    fn copy_row(&self, cx: &mut Context<Self>) -> Option<()> {
        let (grid, _) = self.grid.as_ref()?;
        let (columns, _, rows) = grid.read(cx).delegate().only_row(self.place?.row);
        // The panel shows the hidden ones too
        let every = (0..columns.len()).collect();
        let exporter = self.tab.as_ref()?.exporter(cx);
        exporter.update(cx, |exporter, cx| {
            exporter.copy(Options::new(Format::JsonLines), (columns, every, rows), cx);
        });

        Some(())
    }

    fn copied(&self) -> Option<String> {
        // Half a value must not pass for the whole one
        match &self.content {
            Content::Null => Some(String::new()),
            Content::Text { raw, len, .. } if raw.len() == *len => Some(raw.to_string()),
            Content::Bytes { bytes, len } if bytes.len() == *len => Some(hex::encode(&**bytes)),
            _ => None,
        }
    }

    fn head(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let views: &[(&'static str, View)] = match &self.tab {
            Some(OpenTab::Query(_)) => &[("Value", View::Value), ("Row", View::Row)],
            _ => &[
                ("Value", View::Value),
                ("Row", View::Row),
                ("Related", View::Related),
            ],
        };
        let selected = views.iter().position(|(_, view)| *view == self.view);
        let can_copy = self.view != View::Related && self.place.is_some() && self.can_copy(cx);

        h_flex()
            .h(px(32.))
            .flex_none()
            .pl(px(8.))
            .pr(px(5.))
            .gap(px(2.))
            .border_b_1()
            .border_color(palette.line)
            .child(segments(
                "value-view",
                views.iter().map(|(label, _)| *label),
                selected.unwrap_or_default(),
                cx,
                |this: &mut Self, index, window, cx| {
                    this.set_view([View::Value, View::Row, View::Related][index], window, cx);
                },
            ))
            .child(div().flex_1())
            .when(self.view != View::Related, |head| {
                head.child(
                    icon_button("copy-value", Lucide::Copy, false, cx)
                        .tooltip("Copy")
                        .disabled(!can_copy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.view == View::Row {
                                this.copy_row(cx);
                            } else if let Some(text) = this.copied() {
                                copy_text(text, cx);
                            }
                        })),
                )
            })
            .child(
                icon_button("close-value", Lucide::X, false, cx)
                    .tooltip_with_action("Close", &ToggleValue, None)
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(ToggleValue), cx)),
            )
    }

    fn can_copy(&self, cx: &Context<Self>) -> bool {
        if self.view == View::Value {
            return self
                .sizes()
                .map_or(matches!(self.content, Content::Null), |(shown, len)| {
                    shown >= len
                });
        }

        let row = self
            .place
            .zip(self.grid.as_ref())
            .and_then(|(place, (grid, _))| {
                let row = grid.read(cx).delegate().row(place.row)?;
                Some(row.iter().all(is_whole))
            });
        row.unwrap_or_default()
    }

    // The bytes shown and the bytes there are
    fn sizes(&self) -> Option<(usize, usize)> {
        match &self.content {
            Content::Text { raw, len, .. } => Some((raw.len(), *len)),
            Content::Bytes { bytes, len } => Some((bytes.len(), *len)),
            Content::Nothing | Content::Reading | Content::Null => None,
        }
    }

    fn foot(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let size = self.sizes().map(|(shown, len)| {
            let missing = len.saturating_sub(shown);
            if missing == 0 {
                format!("{} B", grouped(len))
            } else {
                format!("{} B, {} B not shown", grouped(len), grouped(missing))
            }
        });
        let size = if matches!(&self.content, Content::Reading) {
            Some("Reading…".to_string())
        } else {
            size
        };
        let has_pretty = matches!(
            &self.content,
            Content::Text {
                pretty: Some(_),
                ..
            }
        );

        h_flex()
            .h(px(36.))
            .flex_none()
            .px(px(10.))
            .gap(px(8.))
            .border_t_1()
            .border_color(palette.line)
            .text_color(palette.muted)
            .child(div().flex_1().min_w_0().truncate().children(size))
            .when(has_pretty, |foot| {
                let label = if self.is_raw { "Format" } else { "Original" };
                foot.child(
                    normal(Button::new("format-value"))
                        .ghost()
                        .label(label)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.is_raw = !this.is_raw;
                            this.fill_editor(window, cx);
                            cx.notify();
                        })),
                )
            })
    }

    fn value(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mono = cx.theme().mono_font_family.clone();
        let size = cx.theme().mono_font_size;
        let body = div()
            .flex_1()
            .min_h_0()
            .bg(palette.editor)
            .font_family(mono)
            // Data shows its characters as they are
            .font_features(FontFeatures::disable_ligatures())
            .text_size(size);

        match &self.content {
            Content::Nothing | Content::Reading => body,
            Content::Null => body.child(
                div()
                    .p(px(10.))
                    .italic()
                    .text_color(palette.faint)
                    .child(self.style.shown(&Cell::Null, "")),
            ),
            Content::Text { .. } => body
                .on_prepaint({
                    let width = self.width.clone();
                    move |bounds, _, _| width.set(bounds.size.width)
                })
                .capture_action(cx.listener(|this, _: &Copy, window, cx| {
                    this.copy_selection(window, cx);
                }))
                .children(self.editor.as_ref().map(|editor| {
                    Editor::new(editor)
                        .appearance(false)
                        .readonly(true)
                        .size_full()
                        .text_size(size)
                        .aria_label("Value")
                })),
            Content::Bytes { bytes, .. } => {
                let bytes = bytes.clone();
                let rows = bytes.len().div_ceil(HEX_ROW_BYTES);
                let row_height = size * 1.55;
                let list = uniform_list("hex", rows, move |range, _, _| {
                    range
                        .map(|row| {
                            div()
                                .h(row_height)
                                .px(px(10.))
                                .whitespace_nowrap()
                                .child(hex_row(&bytes, row))
                        })
                        .collect()
                })
                .track_scroll(&self.hex_scroll)
                .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                .size_full();
                body.relative()
                    .child(list)
                    .scrollbar(&self.hex_scroll, ScrollbarAxis::Both)
            }
        }
    }

    fn row(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mono = cx.theme().mono_font_family.clone();
        let size = cx.theme().mono_font_size;
        let Some((place, (grid, _))) = self.place.zip(self.grid.as_ref()) else {
            return div().flex_1().into_any_element();
        };
        let grid = grid.clone();
        let count = grid.read(cx).delegate().columns().len();
        let this = cx.weak_entity();

        let style = self.style.clone();
        uniform_list("row-values", count, move |range, _, cx| {
            let rows = grid.read(cx).delegate();
            range
                .filter_map(|column| {
                    let name = short(&rows.columns()[column].name);
                    let type_name = &rows.columns()[column].type_name;
                    let cell = rows.row(place.row)?.get(column)?;
                    let is_faint = matches!(cell, Cell::Null | Cell::Bytes { .. });
                    let this = this.clone();
                    let soft = cx.global::<super::theme::Colors>().soft;
                    let row = Button::new(("row-value", column))
                        .ghost()
                        .with_size(px(18.7))
                        .w_full()
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(px(0.))
                        .when(column == place.column, |row| row.bg(soft))
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .w(px(NAME_WIDTH))
                                        .flex_none()
                                        .truncate()
                                        .text_color(palette.muted)
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(mono.clone())
                                        .text_size(size)
                                        .text_color(if is_faint {
                                            palette.faint
                                        } else {
                                            palette.text
                                        })
                                        .when(matches!(cell, Cell::Null), |text| text.italic())
                                        .child(style.shown(cell, type_name)),
                                ),
                        )
                        .on_click(move |_, window, cx| {
                            this.update(cx, |this, cx| this.open_column(column, window, cx))
                                .ok();
                        });
                    Some(row)
                })
                .collect()
        })
        .flex_1()
        .min_h_0()
        .into_any_element()
    }

    // A hidden column has no cell in the grid, but its value can be read all the same
    fn open_column(&mut self, column: usize, window: &mut Window, cx: &mut Context<Self>) {
        let grid = self.grid.as_ref().map(|(grid, _)| grid.clone());
        let Some((place, grid)) = self.place.zip(grid) else {
            return;
        };

        self.set_view(View::Value, window, cx);
        grid.update(cx, |grid, cx| {
            if let Some(shown_column) = grid.delegate().shown_place(column) {
                grid.set_selected_cell(place.row, shown_column, cx);
            } else {
                grid.delegate_mut().inspected = Some(column);
                cx.notify();
            }
        });
    }

    fn related(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let group = |label: &'static str, id: &'static str, found: &[Related]| {
            let rows: Vec<_> = found
                .iter()
                .enumerate()
                .map(|(index, related)| {
                    let mono = cx.theme().mono_font_family.clone();
                    let target = related.clone();
                    Button::new((id, index))
                        .ghost()
                        .with_size(px(18.7))
                        .w_full()
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(px(0.))
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .gap(px(6.))
                                .child(
                                    Icon::new(Lucide::Table2)
                                        .size(px(14.))
                                        .flex_none()
                                        .text_color(palette.faint),
                                )
                                .child(div().flex_none().child(short(&related.table)))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_right()
                                        .font_family(mono)
                                        .text_size(px(12.))
                                        .text_color(palette.muted)
                                        .child(short(&related.filter)),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(OpenTab::Table(tab)) = this.tab.clone() {
                                // Opening a tab changes the shell, which this panel watches
                                let related = target.clone();
                                window.defer(cx, move |window, cx| {
                                    let (shell, connection_id) = tab.read(cx).home();
                                    shell
                                        .update(cx, |shell, cx| {
                                            shell.open_related(
                                                &connection_id,
                                                &related,
                                                window,
                                                cx,
                                            );
                                        })
                                        .ok();
                                });
                            }
                        }))
                })
                .collect();

            (!rows.is_empty()).then(|| {
                v_flex()
                    .child(
                        div()
                            .h(px(26.))
                            .px(px(10.))
                            .line_height(px(26.))
                            .text_color(palette.muted)
                            .child(label),
                    )
                    .children(rows)
            })
        };
        let is_empty = self.relations.targets.is_empty() && self.relations.sources.is_empty();

        v_flex()
            .id("related")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .py(px(4.))
            .gap(px(4.))
            .children(group("Points to", "target", &self.relations.targets))
            .children(group("Referenced by", "source", &self.relations.sources))
            .when(is_empty && self.place.is_some(), |list| {
                list.child(
                    div()
                        .px(px(10.))
                        .text_color(palette.muted)
                        .child("No related rows"),
                )
            })
    }
}

impl Render for ValuePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self
            .columns
            .is_some_and(|columns| columns != self.fitting_columns(cx))
        {
            self.fill_editor(window, cx);
        }
        let palette = *cx.global::<Palette>();

        v_flex()
            .size_full()
            .key_context("Value")
            .child(self.head(palette, cx))
            .map(|panel| match self.view {
                View::Value => panel
                    .child(self.value(palette, cx))
                    .children(self.error.clone().map(|error| {
                        div()
                            .id("value-error")
                            .flex_none()
                            .max_h(px(120.))
                            .overflow_y_scroll()
                            .px(px(10.))
                            .py(px(8.))
                            .border_t_1()
                            .border_color(palette.line)
                            .text_color(palette.error)
                            .child(error)
                    }))
                    .when(
                        !matches!(self.content, Content::Nothing | Content::Null),
                        |panel| panel.child(self.foot(palette, cx)),
                    ),
                View::Row => panel.child(self.row(palette, cx)),
                View::Related => panel.child(self.related(palette, cx)),
            })
    }
}

// The highlighter colours a new text best in a new editor: an old tree would be shifted under it
fn viewer(
    text: SharedString,
    is_json: bool,
    is_wrapped: bool,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) -> EditorState {
    let mut state = EditorState::new(window, cx)
        .language(if is_json { "json" } else { "text" })
        .line_number(is_wrapped)
        .folding(false)
        .indent_guides(false)
        .soft_wrap(is_wrapped)
        .active_line_only_when_focused(true)
        .scroll_beyond_last_line(Some(0));
    state.set_value(text, window, cx);

    state
}
