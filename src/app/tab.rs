use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::table::TableState;
use gpui_kit::{AnyView, App, Entity, EntityId, SharedString, Task, Window};

use super::exporter::Exporter;
use super::grid::Grid;
use super::query_tab::{QueryTab, Source};
use super::shell::Entry;
use super::table_tab::TableTab;
use crate::catalog::ObjectKind;
use crate::db::Access;
use crate::layout::SavedTab;
use crate::project::Connection;
use crate::visible::visible;

#[derive(Clone, PartialEq)]
pub enum OpenTab {
    Query(Entity<QueryTab>),
    Table(Entity<TableTab>),
}

impl OpenTab {
    pub fn entity_id(&self) -> EntityId {
        match self {
            Self::Query(tab) => tab.entity_id(),
            Self::Table(tab) => tab.entity_id(),
        }
    }

    pub fn view(&self) -> AnyView {
        match self {
            Self::Query(tab) => tab.clone().into(),
            Self::Table(tab) => tab.clone().into(),
        }
    }

    pub fn query(&self) -> Option<&Entity<QueryTab>> {
        match self {
            Self::Query(tab) => Some(tab),
            Self::Table(_) => None,
        }
    }

    pub fn source<'a>(&self, cx: &'a App) -> Option<&'a Source> {
        match self {
            Self::Query(tab) => Some(&tab.read(cx).source),
            Self::Table(_) => None,
        }
    }

    pub fn title(&self, cx: &App) -> SharedString {
        match self {
            Self::Query(tab) => visible(&tab.read(cx).title).into(),
            Self::Table(tab) => visible(&tab.read(cx).title()).into(),
        }
    }

    pub fn icon(&self, cx: &App) -> Lucide {
        match self {
            Self::Query(tab) => match tab.read(cx).source {
                Source::Scratchpad(_) => Lucide::Pencil,
                Source::File(_) | Source::Untitled => Lucide::FileCode,
            },
            Self::Table(tab) => table_icon(tab.read(cx).table.kind),
        }
    }

    pub fn connection<'a>(&self, cx: &'a App) -> &'a Connection {
        match self {
            Self::Query(tab) => &tab.read(cx).connection,
            Self::Table(tab) => &tab.read(cx).connection,
        }
    }

    pub fn access(&self, cx: &App) -> Access {
        match self {
            Self::Query(tab) => tab.read(cx).access,
            Self::Table(tab) => tab.read(cx).access,
        }
    }

    pub fn status(&self, cx: &App) -> Vec<String> {
        match self {
            Self::Query(tab) => vec![tab.read(cx).position()],
            Self::Table(tab) => tab.read(cx).status(),
        }
    }

    pub fn is_dirty(&self, cx: &App) -> bool {
        self.query().is_some_and(|tab| tab.read(cx).is_dirty())
    }

    pub fn saved(&self, cx: &App) -> SavedTab {
        match self {
            Self::Query(tab) => SavedTab::Query(tab.read(cx).as_saved()),
            Self::Table(tab) => SavedTab::Table(tab.read(cx).saved()),
        }
    }

    pub fn needs_write(&self, cx: &App) -> bool {
        match self {
            Self::Query(tab) => tab.read(cx).needs_write(),
            Self::Table(_) => false,
        }
    }

    pub fn write_scratchpad(&self, cx: &mut App) -> Option<Task<bool>> {
        match self {
            Self::Query(tab) => tab.update(cx, |tab, cx| tab.write_scratchpad(cx)),
            Self::Table(_) => None,
        }
    }

    pub fn connect_to(&self, entry: &Entry, window: &mut Window, cx: &mut App) {
        match self {
            Self::Query(tab) => tab.update(cx, |tab, cx| tab.connect_to(entry, window, cx)),
            Self::Table(tab) => tab.update(cx, |tab, cx| tab.connect_to(entry, window, cx)),
        }
    }

    pub fn grid(&self, cx: &App) -> Option<Entity<TableState<Grid>>> {
        match self {
            Self::Query(tab) => tab.read(cx).shown_grid(),
            Self::Table(tab) => Some(tab.read(cx).grid.clone()),
        }
    }

    pub fn exporter(&self, cx: &App) -> Entity<Exporter> {
        match self {
            Self::Query(tab) => tab.read(cx).exporter.clone(),
            Self::Table(tab) => tab.read(cx).exporter.clone(),
        }
    }

    pub fn stop(&self, cx: &mut App) {
        match self {
            Self::Query(tab) => tab.update(cx, |tab, cx| tab.stop(cx)),
            Self::Table(tab) => tab.update(cx, |tab, cx| tab.stop(cx)),
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        match self {
            Self::Query(tab) => tab.update(cx, |tab, cx| tab.focus(window, cx)),
            Self::Table(tab) => tab.update(cx, |tab, cx| tab.focus(window, cx)),
        }
    }

    pub fn close_menu(&self, window: &mut Window, cx: &mut App) {
        match self {
            Self::Query(tab) => tab.update(cx, |tab, cx| tab.close_menu(window, cx)),
            Self::Table(tab) => tab.update(cx, |tab, cx| tab.close_menu(window, cx)),
        }
    }

    // False when no rows are shown, or when they have the focus already
    pub fn focus_result(&self, window: &mut Window, cx: &mut App) -> bool {
        match self {
            Self::Query(tab) => tab.update(cx, |tab, cx| tab.focus_result(window, cx)),
            Self::Table(tab) => tab.update(cx, |tab, cx| tab.focus_rows(window, cx)),
        }
    }
}

pub fn table_icon(kind: ObjectKind) -> Lucide {
    match kind {
        ObjectKind::Table => Lucide::Table2,
        ObjectKind::View => Lucide::Eye,
    }
}
