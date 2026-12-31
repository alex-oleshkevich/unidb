use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::files::{self, OnDisk};
use crate::project::{MAX_QUERY_MEGABYTES, replace_capped};

const MAX_MEGABYTES: u64 = 256;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    pub tabs: Vec<SavedTab>,
    pub active: usize,
    // How many queries got a number for a name
    pub untitled: usize,
    pub tree: SavedPanel,
    pub value: SavedPanel,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedPanel {
    pub is_open: bool,
    pub size: f32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SavedTab {
    Query(SavedQuery),
    Table(SavedTable),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedQuery {
    pub connection_id: String,
    pub place: Place,
    pub text: Arc<str>,
    // What the file held when it was read; None when the tab shows just that
    pub saved: Option<Arc<str>>,
    pub line: u32,
    pub column: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Place {
    Untitled(String),
    File(PathBuf),
    Scratchpad,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTable {
    pub connection_id: String,
    pub schema: String,
    pub name: String,
    pub is_view: bool,
    pub filter: String,
    pub order: String,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            tabs: Vec::new(),
            active: 0,
            untitled: 0,
            tree: SavedPanel {
                is_open: true,
                size: 252.,
            },
            value: SavedPanel {
                is_open: false,
                size: 372.,
            },
        }
    }
}

impl SavedTab {
    pub fn connection_id(&self) -> &str {
        match self {
            Self::Query(query) => &query.connection_id,
            Self::Table(table) => &table.connection_id,
        }
    }
}

impl SavedQuery {
    // A file nobody changed here shows what it holds now; a lost one keeps its last text, unsaved
    fn read(&mut self, scratchpad: &Path) {
        match &self.place {
            Place::Untitled(_) => {}
            Place::Scratchpad => {
                if let Ok(text) = std::fs::read_to_string(scratchpad) {
                    self.text = text.into();
                }
            }
            Place::File(path) if self.saved.is_none() => {
                match OnDisk::read(path, MAX_QUERY_MEGABYTES) {
                    OnDisk::Text(text) => self.text = text.into(),
                    OnDisk::Gone | OnDisk::Unreadable(_) => self.saved = Some("".into()),
                }
            }
            Place::File(_) => {}
        }
    }
}

// Whoever holds the claim on the scratchpad of the project owns this file too
#[derive(Clone)]
pub struct LayoutFile {
    path: PathBuf,
    // The newest layout written, so that a late write does not replace a newer one
    written: Arc<Mutex<u64>>,
}

impl LayoutFile {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            written: Arc::default(),
        }
    }

    pub fn read(&self, scratchpad: &Path) -> Result<Layout> {
        let text = match files::read_text(&self.path, MAX_MEGABYTES) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Layout::default());
            }
            Err(error) => return Err(error).context("cannot read the tabs of the last run"),
        };
        let mut layout: Layout =
            serde_json::from_str(&text).context("cannot read the tabs of the last run")?;
        for tab in &mut layout.tabs {
            if let SavedTab::Query(query) = tab {
                query.read(scratchpad);
            }
        }

        Ok(layout)
    }

    pub fn write(&self, number: u64, layout: &Layout) -> Result<()> {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        if number <= *written {
            return Ok(());
        }

        replace_capped(&self.path, &serde_json::to_string(layout)?, MAX_MEGABYTES)?;
        *written = number;

        Ok(())
    }
}
