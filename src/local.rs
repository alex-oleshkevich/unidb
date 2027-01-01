use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::db::{Access, Target};
use crate::files;
use crate::layout::LayoutFile;
use crate::project::{Connection, replace_file};
use crate::settings::{Layer, MAX_KEEP_DAYS, Setting, Settings, Value};

const FILE: &str = "local.json";
const LOCK: &str = "local.lock";
const MAX_MEGABYTES: u64 = 16;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("it is open in another window")]
pub struct AlreadyOpen;

// The right to write a scratchpad: one window at a time has it, and it ends with the process
pub struct Claim {
    _lock: File,
}

impl Claim {
    pub fn new(scratchpad: &Path) -> Result<Self> {
        let dir = scratchpad
            .parent()
            .context("the scratchpad has no folder")?;
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let lock =
            File::create(scratchpad.with_extension("lock")).context("cannot open the lock file")?;
        match lock.try_lock() {
            Ok(()) => Ok(Self { _lock: lock }),
            Err(TryLockError::WouldBlock) => Err(AlreadyOpen.into()),
            Err(TryLockError::Error(error)) => Err(error).context("cannot lock the scratchpad"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownProject {
    pub project_id: String,
    pub root: PathBuf,
}

// What the user agreed to on this computer. A project file from git can not change it
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub target: Vec<(String, String)>,
    pub can_write: bool,
}

impl Approval {
    pub fn new(connection: &Connection, access: Access) -> Self {
        Self {
            target: connection.details(),
            can_write: access == Access::Write,
        }
    }

    pub fn covers(&self, connection: &Connection) -> bool {
        self.target == connection.details()
    }

    // A key signs in as the user, and so does `ssh`, so a project file can not pick a key or a
    // host for them before the user has seen it
    pub fn is_needed(approval: Option<&Self>, connection: &Connection) -> bool {
        match approval {
            Some(approval) => !approval.covers(connection),
            None => {
                let server = connection.target.server();
                connection.ssh.is_some()
                    || server.is_some_and(|server| server.client_cert.is_some())
            }
        }
    }

    fn access(&self) -> Access {
        if self.can_write {
            Access::Write
        } else {
            Access::ReadOnly
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    // The one opened last comes first. None is dropped: its id names its scratchpad
    pub projects: Vec<KnownProject>,
    pub settings: Layer,
    // The key a command has in place of its own, by the name of the command. One that is no text
    // must not make the file unreadable
    pub keys: BTreeMap<String, serde_json::Value>,
    approvals: BTreeMap<String, Approval>,
    // Where 0.4.0 kept the settings of the history
    #[serde(rename = "history", skip_serializing)]
    old_history: serde_json::Value,
}

impl State {
    pub fn approval(&self, project_id: &str, connection_id: &str) -> Option<&Approval> {
        self.approvals.get(&key(project_id, connection_id))
    }

    pub fn has_approvals(&self, project_id: &str) -> bool {
        let own = key(project_id, "");
        self.approvals.keys().any(|it| it.starts_with(&own))
    }

    // Never from the project file: it comes from git, and its "kind" is only what it claims
    pub fn access(&self, project_id: &str, connection: &Connection) -> Access {
        self.approval(project_id, &connection.connection_id)
            .filter(|approval| approval.covers(connection))
            .map_or(Access::ReadOnly, Approval::access)
    }

    // Without them the history would go by the defaults, and lose what the user keeps for longer
    fn adopt_old_history(&mut self) {
        let old = std::mem::take(&mut self.old_history);
        let days = old["keep_days"].as_u64().map(|days| {
            let days = days.clamp(1, MAX_KEEP_DAYS.into());
            Value::Number(u32::try_from(days).unwrap_or(MAX_KEEP_DAYS))
        });
        let production = old["keeps_production_sql"].as_bool().map(Value::Switch);

        for (setting, value) in [
            (Setting::KeepHistory, days),
            (Setting::ProductionSql, production),
        ] {
            // 0.4.0 wrote its defaults down too, and nobody chose them
            let value = value.filter(|value| *value != Settings::default().own(setting).0);
            if value.is_some() && self.settings.get(setting).is_none() {
                self.settings.set(setting, value);
            }
        }
    }

    pub fn approve(&mut self, project_id: &str, connection_id: &str, approval: Approval) {
        self.approvals
            .insert(key(project_id, connection_id), approval);
    }
}

#[derive(Clone)]
pub struct Local {
    dir: PathBuf,
}

impl Local {
    pub fn system() -> Result<Self> {
        let dirs = ProjectDirs::from("me", "aresa", "unidb").context("no home folder")?;
        Ok(Self::at(dirs.data_dir()))
    }

    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn read(&self) -> Result<State> {
        let path = self.dir.join(FILE);
        match files::read_text(&path, MAX_MEGABYTES) {
            Ok(text) => {
                let mut state: State = serde_json::from_str(&text)
                    .with_context(|| format!("cannot read {}", path.display()))?;
                state.adopt_old_history();

                Ok(state)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub fn update<T>(&self, change: impl FnOnce(&mut State) -> T) -> Result<T> {
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("cannot create {}", self.dir.display()))?;
        // Its own file: the state file is replaced on every write, and a lock stays on the old one
        let lock = File::create(self.dir.join(LOCK)).context("cannot open the lock file")?;
        lock.lock().context("cannot lock the state file")?;

        let mut state = self.read()?;
        let result = change(&mut state);
        let text = serde_json::to_string_pretty(&state)?;
        files::check_size(text.len(), MAX_MEGABYTES)
            .with_context(|| format!("cannot save {FILE}"))?;
        replace_file(&self.dir.join(FILE), &text)?;

        Ok(result)
    }

    pub fn opened(&self, root: &Path) -> Result<KnownProject> {
        self.update(|state| {
            let known = &state.projects;
            let place = known
                .iter()
                .position(|known| known.root == root)
                // Kept under a link by an earlier version
                .or_else(|| {
                    known
                        .iter()
                        .position(|known| known.root.canonicalize().is_ok_and(|it| it == root))
                });
            let project = match place {
                Some(index) => KnownProject {
                    root: root.to_path_buf(),
                    ..state.projects.remove(index)
                },
                None => KnownProject {
                    project_id: uuid::Uuid::new_v4().to_string(),
                    root: root.to_path_buf(),
                },
            };
            state.projects.insert(0, project.clone());

            project
        })
    }

    pub fn scratchpad(&self, project_id: &str) -> PathBuf {
        self.dir
            .join("scratchpads")
            .join(format!("{project_id}.sql"))
    }

    pub fn layout(&self, project_id: &str) -> LayoutFile {
        LayoutFile::new(self.dir.join("tabs").join(format!("{project_id}.json")))
    }

    // A database opened by its address has no project, so its address stands for the id
    pub fn id_of(connection: &Connection) -> String {
        let target = &connection.target;
        let mut place = match target {
            Target::Sqlite(path) => format!("{path:?}"),
            Target::Postgres(server) | Target::MySql(server) => format!(
                "{:?} {} {} {:?} {:?}",
                target.engine(),
                server.host.to_ascii_lowercase(),
                server.port,
                server.user,
                server.database
            ),
        };
        if let Some(ssh) = &connection.ssh {
            place += &format!(" ssh {:?} {:?} {:?}", ssh.user(), ssh.host(), ssh.jump());
        }

        hex::encode(Sha256::digest(place))
    }

    // The first untitled project that nothing was put into and no window has, else a new one
    pub fn empty_project(&self) -> Result<PathBuf> {
        // The known roots have no links in them
        let untitled = self.dir.join("projects").canonicalize().ok();
        let empty = self.read()?.projects.into_iter().find(|known| {
            known.root.parent().map(Path::to_path_buf) == untitled && self.is_unused(known)
        });

        match empty {
            Some(known) => Ok(known.root),
            None => self.new_project(),
        }
    }

    fn is_unused(&self, known: &KnownProject) -> bool {
        let is_empty = |mut files: fs::ReadDir| files.next().is_none();
        let scratchpad = self.scratchpad(&known.project_id);
        let has_text = fs::metadata(&scratchpad).is_ok_and(|file| file.len() > 0);

        fs::read_dir(&known.root).is_ok_and(is_empty)
            && !has_text
            && Claim::new(&scratchpad).is_ok()
            && self
                .layout(&known.project_id)
                .read(&scratchpad)
                .is_ok_and(|layout| layout.tabs.is_empty())
    }

    pub fn new_project(&self) -> Result<PathBuf> {
        let dir = self.dir.join("projects");
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        for number in 1.. {
            let name = match number {
                1 => "untitled".to_string(),
                number => format!("untitled {number}"),
            };
            let root = dir.join(name);
            match fs::create_dir(&root) {
                Ok(()) => return Ok(root),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error).context("cannot create the project folder"),
            }
        }

        unreachable!("the numbers do not end")
    }
}

fn key(project_id: &str, connection_id: &str) -> String {
    format!("{project_id} {connection_id}")
}
