use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::files::{self, OnDisk};
use crate::project::{MAX_QUERY_MEGABYTES, NewestFile};

const MAX_MEGABYTES: u64 = 256;

// A file of another version can lack a field, and it holds text that is nowhere else
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub tabs: Vec<SavedTab>,
    pub active: usize,
    // How many queries got a number for a name
    pub untitled: usize,
    pub left: LeftPanel,
    pub tree: SavedPanel,
    pub value: SavedPanel,
    // What could not be brought back
    #[serde(skip)]
    pub problem: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeftPanel {
    #[default]
    Databases,
    History,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedPanel {
    pub is_open: bool,
    pub size: f32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SavedTab {
    Query(SavedQuery),
    Table(SavedTable),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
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
            left: LeftPanel::default(),
            tree: SavedPanel {
                is_open: true,
                size: 252.,
            },
            value: SavedPanel {
                is_open: false,
                size: 372.,
            },
            problem: None,
        }
    }
}

impl Default for SavedPanel {
    fn default() -> Self {
        Self {
            is_open: false,
            size: 252.,
        }
    }
}

impl Default for Place {
    fn default() -> Self {
        Self::Untitled("Query".into())
    }
}

impl SavedTab {
    pub fn connection_id(&self) -> &str {
        match self {
            Self::Query(query) => &query.connection_id,
            Self::Table(table) => &table.connection_id,
        }
    }

    // Text that is in no other file
    pub fn has_unsaved(&self) -> bool {
        matches!(
            self,
            Self::Query(SavedQuery {
                saved: Some(_),
                place: Place::Untitled(_) | Place::File(_),
                ..
            })
        )
    }
}

impl SavedQuery {
    // A file nobody changed here shows what it holds now; a lost one keeps its last text, unsaved
    fn read(&mut self, scratchpad: &Path) -> Result<(), String> {
        match &self.place {
            Place::Untitled(_) => {}
            Place::Scratchpad => match OnDisk::read(scratchpad, MAX_QUERY_MEGABYTES) {
                OnDisk::Text(text) => self.text = text.into(),
                OnDisk::Gone => {}
                // An empty tab would write itself over the file
                OnDisk::Unreadable { error, .. } => return Err(error),
            },
            Place::File(path) if self.saved.is_none() => {
                match OnDisk::read(path, MAX_QUERY_MEGABYTES) {
                    OnDisk::Text(text) => self.text = text.into(),
                    OnDisk::Gone => self.saved = Some("".into()),
                    OnDisk::Unreadable { error, .. } => {
                        self.saved = Some("".into());
                        return Err(error);
                    }
                }
            }
            Place::File(_) => {}
        }

        Ok(())
    }
}

// Whoever holds the claim on the scratchpad of the project owns this file too
#[derive(Clone)]
pub struct LayoutFile {
    path: PathBuf,
    newest: NewestFile,
}

impl LayoutFile {
    pub fn new(path: PathBuf) -> Self {
        Self {
            newest: NewestFile::new(path.clone()),
            path,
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
        let mut problems = Vec::new();
        for place in (0..layout.tabs.len()).rev() {
            let SavedTab::Query(query) = &mut layout.tabs[place] else {
                continue;
            };
            let Err(error) = query.read(scratchpad) else {
                continue;
            };
            if let Place::File(path) = &query.place {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                problems.push(format!("cannot read {name}: {error}"));
                continue;
            }
            problems.push(format!("cannot open the scratchpad: {error}"));
            layout.tabs.remove(place);
            if place < layout.active {
                layout.active -= 1;
            }
        }

        layout.problem = (!problems.is_empty()).then(|| problems.join(", "));

        Ok(layout)
    }

    // False when the file has a newer layout already
    pub fn write(&self, number: u64, layout: &Layout) -> Result<bool> {
        let text = serde_json::to_string(layout)?;
        files::check_size(text.len(), MAX_MEGABYTES).context("cannot keep the tabs")?;

        self.newest.write(number, &text)
    }
}
