use std::fs::{self, File, Permissions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context as _, Result, bail};
use atomic_write_file::AtomicWriteFile;
use nix::libc::ENOTSUP;
use serde::{Deserialize, Serialize};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};

use crate::db::{Access, CertFile, ClientCert, Engine, Server, Target, Tls, is_local_host};
use crate::files::{self, OnDisk};
use crate::settings::{Layer, SPECS, Setting, Value};
use crate::ssh::{Destination, SignIn, Ssh};
use crate::visible::visible;

pub const FILE: &str = "unidb.toml";
const QUERIES: &str = "queries";
const SETTINGS: &str = "settings";
const MAX_SEARCHED_FILE: u64 = 64 * 1024;
const MAX_SEARCHED: usize = 4 * 1024 * 1024;
// A folder from someone else can hold any number of files
const MAX_QUERIES: usize = 10_000;
const MAX_MEGABYTES: u64 = 1;
pub const MAX_QUERY_MEGABYTES: u64 = 16;
// Of a file that holds text which is nowhere else: the scratchpad and the tabs
pub const MAX_KEPT_MEGABYTES: u64 = 256;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionKind {
    Local,
    Staging,
    // An unmarked connection is treated as the one that can do harm
    #[default]
    Production,
}

impl ConnectionKind {
    pub fn default_for(host: &str) -> Self {
        if is_local_host(host) {
            Self::Local
        } else {
            Self::Production
        }
    }

    pub fn default_access(self) -> Access {
        match self {
            Self::Local => Access::Write,
            Self::Staging | Self::Production => Access::ReadOnly,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    pub connection_id: String,
    pub name: String,
    pub kind: ConnectionKind,
    pub target: Target,
    pub ssh: Option<Ssh>,
}

impl Connection {
    // The project file is someone else's text
    pub fn shown_name(&self) -> String {
        visible(&self.name)
    }

    // What a person reads when the target changes, so every part that decides it is here
    pub fn details(&self) -> Vec<(String, String)> {
        let kind = match self.kind {
            ConnectionKind::Local => "Local",
            ConnectionKind::Staging => "Staging",
            ConnectionKind::Production => "Production",
        };
        let mut details = vec![("Kind", kind.to_string())];
        match &self.target {
            Target::Sqlite(path) => details.push(("File", path.display().to_string())),
            Target::Postgres(server) | Target::MySql(server) => details.extend([
                (
                    "Database",
                    match self.target.engine() {
                        Engine::MySql => "MySQL".to_string(),
                        _ => "PostgreSQL".to_string(),
                    },
                ),
                ("Host", format!("{}:{}", server.host, server.port)),
                (
                    "Database name",
                    server.database.clone().unwrap_or_else(|| "–".to_string()),
                ),
                ("User", server.user.clone()),
                (
                    "TLS",
                    match &server.tls {
                        Tls::Off => "Off".to_string(),
                        Tls::Unverified => "Not verified".to_string(),
                        Tls::Verified { ca: None } => "Verified".to_string(),
                        Tls::Verified { ca: Some(ca) } => {
                            format!("Verified by {}", ca.path.display())
                        }
                    },
                ),
            ]),
        }
        let hash = |file: &CertFile| file.sha256.clone().unwrap_or_else(|| "–".to_string());
        if let Some(server) = self.target.server() {
            if let Tls::Verified { ca: Some(ca) } = &server.tls {
                details.push(("CA SHA-256", hash(ca)));
            }
            if let Some(ClientCert { cert, key }) = &server.client_cert {
                details.extend([
                    ("Client cert", cert.path.display().to_string()),
                    ("Cert SHA-256", hash(cert)),
                    ("Client key", key.display().to_string()),
                ]);
            }
        }
        if let Some(ssh) = &self.ssh {
            details.push(("SSH", ssh.host()));
            details.extend(ssh.user().map(|user| ("SSH user", user.to_string())));
            details.push((
                "SSH sign in",
                match ssh.sign_in() {
                    SignIn::Agent => "Agent".to_string(),
                    SignIn::Key(path) => path.display().to_string(),
                    SignIn::Password => "Password".to_string(),
                },
            ));
            details.extend(ssh.jump().map(|jump| ("Jump host", jump.to_string())));
        }

        details
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect()
    }

    // Every part that decides who receives the password: change one, and the stored one is not found
    // The destination is what `ssh -G` says about the SSH host, not the name of it
    pub fn keyring_account(&self, destination: Option<&Destination>) -> String {
        let direct = self.direct_account();
        match (&self.ssh, destination) {
            (None, _) => direct,
            (Some(_), Some(destination)) => format!("{direct} {}", ssh_part(destination)),
            // Nothing is ever stored under it
            (Some(_), None) => format!("{direct} ssh nowhere"),
        }
    }

    fn direct_account(&self) -> String {
        let kind = match self.kind {
            ConnectionKind::Local => "local",
            ConnectionKind::Staging => "staging",
            ConnectionKind::Production => "production",
        };

        match &self.target {
            Target::Sqlite(path) => format!("sqlite {kind} {path:?}"),
            Target::Postgres(server) | Target::MySql(server) => {
                // Stored passwords are found by this text, so a renamed type must not change it
                let tls = match &server.tls {
                    Tls::Off => "Off".to_string(),
                    Tls::Unverified => "Unverified".to_string(),
                    Tls::Verified { ca: None } => "Verified { ca: None }".to_string(),
                    Tls::Verified { ca: Some(ca) } => format!(
                        "Verified {{ ca: Some(CaFile {{ path: {:?}, sha256: {:?} }}) }}",
                        ca.path, ca.sha256
                    ),
                };
                let mut account = format!(
                    "{} {kind} {:?} {} {:?} {:?} {tls}",
                    engine_name(self.target.engine()),
                    server.host.to_ascii_lowercase(),
                    server.port,
                    server.user,
                    server.database,
                );
                if let Some(ClientCert { cert, key }) = &server.client_cert {
                    account += &format!(" {:?} {:?} {key:?}", cert.path, cert.sha256);
                }

                account
            }
        }
    }
}

pub fn ssh_part(destination: &Destination) -> String {
    let Destination {
        user,
        host,
        port,
        jump,
    } = destination;

    format!("ssh {user:?} {host:?} {port} {jump:?}")
}

// The name and the details of a keyring account, for the user to tell it from the others
pub fn described(account: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = account.split(' ').collect();
    if let ["ssh", user, host, port, ..] = parts[..] {
        let [user, host] = [user, host].map(|text| text.trim_matches('"'));
        let port = if port == "22" {
            String::new()
        } else {
            format!(":{port}")
        };
        return Some((host.to_string(), format!("ssh {user}@{host}{port}")));
    }
    let [engine, kind, host, port, user, database, tls, ..] = parts[..] else {
        return None;
    };
    let quoted = |text: &str| {
        text.strip_prefix('"')?
            .strip_suffix('"')
            .map(str::to_string)
    };
    let host = quoted(host)?;
    let user = quoted(user)?;
    port.parse::<u16>().ok()?;
    // One with a space in it came apart above
    let database = match database {
        "None" => None,
        some => Some(quoted(some.strip_prefix("Some(")?.strip_suffix(')')?)?),
    };

    let name = database.clone().unwrap_or_else(|| host.clone());
    let place = database.map_or_else(String::new, |database| format!("/{database}"));
    let tls = tls.to_lowercase();
    Some((
        name,
        format!("{kind} {engine} {user}@{host}:{port}{place} TLS {tls}"),
    ))
}

#[derive(Deserialize)]
struct Stored {
    #[serde(default)]
    connections: Vec<StoredConnection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredConnection {
    id: String,
    name: String,
    #[serde(default)]
    kind: ConnectionKind,
    engine: String,
    path: Option<PathBuf>,
    host: Option<String>,
    port: Option<u16>,
    user: Option<String>,
    database: Option<String>,
    tls: Option<String>,
    ca: Option<PathBuf>,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
    ssh_host: Option<String>,
    ssh_user: Option<String>,
    ssh_sign_in: Option<String>,
    ssh_key: Option<PathBuf>,
    ssh_jump: Option<String>,
}

pub struct Project {
    root: PathBuf,
    document: DocumentMut,
    seen: Option<String>,
    connections: Vec<Connection>,
}

impl Project {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        let seen = read(&root.join(FILE))?;
        let text = seen.as_deref().unwrap_or_default();

        let document: DocumentMut = text
            .parse()
            .with_context(|| format!("cannot read {FILE}"))?;
        let stored: Stored =
            toml_edit::de::from_str(text).with_context(|| format!("cannot read {FILE}"))?;
        let connections = stored
            .connections
            .into_iter()
            .map(|stored| connection(stored, &root))
            .collect::<Result<Vec<_>>>()?;
        for (index, connection) in connections.iter().enumerate() {
            let is_taken = connections[..index]
                .iter()
                .any(|other| other.connection_id == connection.connection_id);
            if is_taken {
                bail!(
                    "{FILE} names the connection {:?} twice",
                    connection.connection_id
                );
            }
        }

        Ok(Self {
            root,
            document,
            seen,
            connections,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn connections(&self) -> &[Connection] {
        &self.connections
    }

    pub fn save_connection(&mut self, connection: Connection) -> Result<()> {
        let mut document = self.document.clone();
        let tables = document
            .entry("connections")
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .with_context(|| format!("\"connections\" in {FILE} is not a list of tables"))?;
        let index = position(tables, &connection.connection_id);
        match index.and_then(|index| tables.get_mut(index)) {
            Some(table) => write_connection(table, &connection, &self.root)?,
            None => {
                let mut table = Table::new();
                write_connection(&mut table, &connection, &self.root)?;
                tables.push(table);
            }
        }
        self.write(document)?;

        let existing = self
            .connections
            .iter_mut()
            .find(|other| other.connection_id == connection.connection_id);
        match existing {
            Some(existing) => *existing = connection,
            None => self.connections.push(connection),
        }

        Ok(())
    }

    pub fn remove_connection(&mut self, connection_id: &str) -> Result<()> {
        let mut document = self.document.clone();
        if let Some(tables) = document
            .get_mut("connections")
            .and_then(Item::as_array_of_tables_mut)
            && let Some(index) = position(tables, connection_id)
        {
            tables.remove(index);
        }
        self.write(document)?;
        self.connections
            .retain(|connection| connection.connection_id != connection_id);

        Ok(())
    }

    // Refuses to replace a query that is there already
    pub fn new_query(&self, name: &str, text: &str) -> Result<PathBuf> {
        let name = name.trim().trim_end_matches(".sql");
        if name.is_empty() || name.starts_with('.') || name.contains(['/', '\\', '\0']) {
            bail!("{name:?} can not be a file name");
        }

        let path = self.root.join(QUERIES).join(format!("{name}.sql"));
        check_capped(&path, text, MAX_QUERY_MEGABYTES)?;
        let dir = self.root.join(QUERIES);
        fs::create_dir_all(&dir).context("cannot create the queries folder")?;
        let save = || -> std::io::Result<()> {
            let mut file = tempfile::Builder::new()
                .permissions(Permissions::from_mode(0o666))
                .tempfile_in(&dir)?;
            file.write_all(text.as_bytes())?;
            file.as_file().sync_all()?;
            // Another program can take the name at any moment, so the system decides who is first
            match file.persist_noclobber(&path) {
                Ok(_) => Ok(()),
                // Some file systems, exFAT for one, can not do both in one step
                Err(refused) if is_unsupported(&refused.error) => write_new(&path, text),
                Err(refused) => Err(refused.error),
            }
        };
        match save() {
            Ok(()) => Ok(path),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => bail!("{name}.sql exists"),
            Err(error) => Err(error).with_context(|| format!("cannot save {}", path.display())),
        }
    }

    pub fn queries(&self) -> Result<Vec<PathBuf>> {
        let entries = match fs::read_dir(self.root.join(QUERIES)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).context("cannot list the queries"),
        };

        let mut paths = Vec::new();
        for entry in entries {
            let path = entry.context("cannot list the queries")?.path();
            if path.extension().is_some_and(|extension| extension == "sql") {
                paths.push(path);
            }
            if paths.len() == MAX_QUERIES {
                break;
            }
        }
        paths.sort();

        Ok(paths)
    }

    // What the file may set and sets rightly. The rest of it, a right to write too, is not read
    pub fn settings(&self) -> Layer {
        let mut layer = Layer::default();
        let Some(table) = self.document.get(SETTINGS).and_then(Item::as_table_like) else {
            return layer;
        };
        for spec in SPECS.iter().filter(|spec| spec.setting.is_for_project()) {
            let Some(item) = table.get(spec.name) else {
                continue;
            };
            let number = item.as_integer().and_then(|it| u32::try_from(it).ok());
            let found = item
                .as_bool()
                .map(Value::Switch)
                .or(number.map(Value::Number))
                .or(item.as_str().map(|text| Value::Text(text.to_string())))
                .filter(|found| spec.setting.accepts(found));
            layer.set(spec.setting, found);
        }

        layer
    }

    pub fn save_setting(&mut self, setting: Setting, value: Option<Value>) -> Result<()> {
        let name = setting.spec().name;
        if !setting.is_for_project() {
            bail!("{name} is not a setting of a project");
        }

        // One value goes into the file as it is now, unless the connections changed with it
        if read(&self.root.join(FILE))? != self.seen {
            let newest = Self::open(&self.root)?;
            if newest.connections != self.connections {
                bail!("the connections in {FILE} changed on disk, open the project again");
            }
            *self = newest;
        }

        let mut document = self.document.clone();
        let table = document
            .entry(SETTINGS)
            .or_insert(Item::Table(Table::new()))
            .as_table_like_mut()
            .with_context(|| format!("\"{SETTINGS}\" in {FILE} is not a table"))?;
        let new = value.map(|value| match value {
            Value::Switch(on) => toml_edit::Value::from(on),
            Value::Number(number) => toml_edit::Value::from(i64::from(number)),
            Value::Text(text) => toml_edit::Value::from(text),
        });
        let old = table.get_mut(name).and_then(Item::as_value_mut);
        match (new, old) {
            // An insert would drop the comments around the old value
            (Some(mut new), Some(old)) => {
                *new.decor_mut() = old.decor().clone();
                *old = new;
            }
            (Some(new), None) => {
                table.insert(name, Item::Value(new));
            }
            (None, _) => {
                table.remove(name);
            }
        }

        self.write(document)
    }

    fn write(&mut self, document: DocumentMut) -> Result<()> {
        let path = self.root.join(FILE);
        if read(&path)? != self.seen {
            bail!("{FILE} changed on disk");
        }

        let text = document.to_string();
        check_capped(&path, &text, MAX_MEGABYTES)?;
        let is_replaced = replace_if(&path, &text, |path| {
            read(path).is_ok_and(|now| now == self.seen)
        })?;
        if !is_replaced {
            bail!("{FILE} changed on disk");
        }
        self.document = document;
        self.seen = Some(text);

        Ok(())
    }
}

// macOS has a code of its own for it
fn is_unsupported(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(ENOTSUP)
        || matches!(
            error.kind(),
            ErrorKind::Unsupported | ErrorKind::InvalidInput | ErrorKind::PermissionDenied
        )
}

fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = File::create_new(path)?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    if written.is_err() {
        fs::remove_file(path).ok();
    }

    written
}

// What is read up to a limit is written up to it, or the file could not be opened again
fn check_capped(path: &Path, text: &str, max_megabytes: u64) -> Result<()> {
    files::check_size(text.len(), max_megabytes)
        .with_context(|| format!("cannot save {}", path.display()))
}

// What the palette searches: the start of every query, None for one it can not read
pub fn query_texts(paths: &[PathBuf]) -> Vec<Option<String>> {
    let mut left = MAX_SEARCHED;

    paths
        .iter()
        .map(|path| {
            if left == 0 {
                return None;
            }

            let mut bytes = Vec::new();
            files::open(path)
                .ok()?
                .take(MAX_SEARCHED_FILE.min(left as u64))
                .read_to_end(&mut bytes)
                .ok()?;
            left -= bytes.len();

            Some(String::from_utf8_lossy(&bytes).into_owned())
        })
        .collect()
}

// Writes over nothing but `before` and what the user agreed to lose; else tells what is there
pub fn save_query(
    path: &Path,
    text: &str,
    before: &str,
    agreed: Option<&OnDisk>,
) -> Result<Option<OnDisk>> {
    check_capped(path, text, MAX_QUERY_MEGABYTES)?;

    let mut now = OnDisk::Gone;
    // The file behind a link: the link can lead elsewhere by now
    let is_replaced = replace_if(path, text, |path| {
        now = OnDisk::read(path, MAX_QUERY_MEGABYTES);
        match &now {
            OnDisk::Gone => true,
            // Or what an earlier save of the same text has just put there
            OnDisk::Text(now) if now == before || now == text => true,
            now => agreed == Some(now),
        }
    })?;

    Ok((!is_replaced).then_some(now))
}

// One file written from several threads: a late write does not replace a newer text
#[derive(Clone)]
pub struct NewestFile {
    path: PathBuf,
    written: Arc<Mutex<u64>>,
}

impl NewestFile {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            written: Arc::default(),
        }
    }

    // False when the file has a newer text already
    pub fn write(&self, number: u64, text: &str) -> Result<bool> {
        check_capped(&self.path, text, MAX_KEPT_MEGABYTES)?;

        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        if number <= *written {
            return Ok(false);
        }
        replace_file(&self.path, text)?;
        *written = number;

        Ok(true)
    }
}

pub fn replace_file(path: &Path, text: &str) -> Result<()> {
    replace_if(path, text, |_| true).map(|_| ())
}

// Asked when the new text is ready beside the old one, so that nobody has time to write between
fn replace_if(path: &Path, text: &str, may_replace: impl FnOnce(&Path) -> bool) -> Result<bool> {
    // Writing through a link keeps the link; a rename would replace it
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path.parent().context("the file has no folder")?;
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;

    let save = || -> std::io::Result<bool> {
        let mut file = AtomicWriteFile::open(&path)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        if !may_replace(&path) {
            file.discard()?;
            return Ok(false);
        }
        file.commit()?;
        Ok(true)
    };

    save().with_context(|| format!("cannot save {}", path.display()))
}

fn read(path: &Path) -> Result<Option<String>> {
    match files::read_text(path, MAX_MEGABYTES) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn position(tables: &ArrayOfTables, connection_id: &str) -> Option<usize> {
    tables
        .iter()
        .position(|table| table.get("id").and_then(Item::as_str) == Some(connection_id))
}

fn connection(stored: StoredConnection, root: &Path) -> Result<Connection> {
    let name = stored.name.clone();
    let missing = |field: &str| format!("the connection {name:?} in {FILE} has no {field}");

    let ssh = match &stored.ssh_host {
        None => None,
        Some(host) => {
            let sign_in = match stored.ssh_sign_in.as_deref() {
                None | Some("agent") => SignIn::Agent,
                Some("key") => {
                    let key = stored.ssh_key.as_ref();
                    let key = key.with_context(|| missing("ssh_key"))?;
                    SignIn::Key(ssh_key(key, root))
                }
                Some("password") => SignIn::Password,
                Some(other) => {
                    bail!("the connection {name:?} in {FILE} signs in to SSH with {other:?}")
                }
            };
            let (user, jump) = (stored.ssh_user.as_deref(), stored.ssh_jump.as_deref());
            Some(
                Ssh::new(host, user, jump, sign_in)
                    .with_context(|| format!("the connection {name:?} in {FILE}"))?,
            )
        }
    };
    let target = match stored.engine.as_str() {
        "sqlite" => {
            let path = stored.path.with_context(|| missing("path"))?;
            Target::Sqlite(match &ssh {
                Some(_) => {
                    remote_path(&path).with_context(|| format!("the connection {name:?}"))?
                }
                None => root.join(path),
            })
        }
        engine @ ("postgres" | "mysql") => {
            let ca = stored.ca.map(|ca| CertFile::new(root.join(ca)));
            let tls = match stored.tls.as_deref() {
                Some("off") => Tls::Off,
                Some("unverified") => Tls::Unverified,
                Some("verified") | None => Tls::Verified { ca },
                Some(other) => {
                    bail!("the connection {name:?} in {FILE} has the TLS mode {other:?}")
                }
            };
            let client_cert = match (stored.cert, stored.key) {
                (None, None) => None,
                (Some(cert), Some(key)) => Some(ClientCert {
                    cert: CertFile::new(root.join(cert)),
                    key: root.join(key),
                }),
                (Some(_), None) => bail!(missing("key")),
                (None, Some(_)) => bail!(missing("cert")),
            };
            let is_postgres = engine == "postgres";
            let server = Server {
                host: stored.host.with_context(|| missing("host"))?,
                port: stored.port.unwrap_or(if is_postgres { 5432 } else { 3306 }),
                user: stored.user.with_context(|| missing("user"))?,
                database: stored.database,
                client_cert: client_cert.filter(|_| tls != Tls::Off),
                tls,
            };
            if is_postgres {
                Target::Postgres(server)
            } else {
                Target::MySql(server)
            }
        }
        other => bail!("the connection {name:?} in {FILE} has the engine {other:?}"),
    };

    Ok(Connection {
        connection_id: stored.id,
        name: stored.name,
        kind: stored.kind,
        target,
        ssh,
    })
}

// A file on a server has nothing to do with the folders of this computer
pub fn remote_path(path: &Path) -> Result<PathBuf> {
    let is_whole = path.is_absolute() || path.starts_with("~") && path != Path::new("~");
    if !is_whole || path.to_str().is_none_or(|path| path.contains('\0')) {
        bail!("the path of a file on a server starts with / or ~/");
    }

    Ok(path.to_path_buf())
}

// `ssh` knows the home folder by its sign
pub fn ssh_key(path: &Path, root: &Path) -> PathBuf {
    if path.starts_with("~") {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn write_connection(table: &mut Table, connection: &Connection, root: &Path) -> Result<()> {
    set(table, "id", Some(connection.connection_id.as_str()));
    set(table, "name", Some(connection.name.as_str()));
    set(
        table,
        "kind",
        Some(match connection.kind {
            ConnectionKind::Local => "local",
            ConnectionKind::Staging => "staging",
            ConnectionKind::Production => "production",
        }),
    );
    set(
        table,
        "engine",
        Some(engine_name(connection.target.engine())),
    );

    let (path, server) = match &connection.target {
        Target::Sqlite(path) if connection.ssh.is_some() => {
            (Some(path.to_str().context("the path is not UTF-8")?), None)
        }
        Target::Sqlite(path) => (Some(relative(path, root)?), None),
        Target::Postgres(server) | Target::MySql(server) => (None, Some(server)),
    };
    set(table, "path", path);
    set(table, "host", server.map(|server| server.host.as_str()));
    set(table, "port", server.map(|server| i64::from(server.port)));
    set(table, "user", server.map(|server| server.user.as_str()));
    set(
        table,
        "database",
        server.and_then(|server| server.database.as_deref()),
    );
    set(
        table,
        "tls",
        server.map(|server| match server.tls {
            Tls::Off => "off",
            Tls::Unverified => "unverified",
            Tls::Verified { .. } => "verified",
        }),
    );
    let ca = match server.map(|server| &server.tls) {
        Some(Tls::Verified { ca: Some(ca) }) => Some(relative(&ca.path, root)?),
        _ => None,
    };
    set(table, "ca", ca);
    let client_cert = server.and_then(|server| server.client_cert.as_ref());
    let cert = client_cert
        .map(|client_cert| relative(&client_cert.cert.path, root))
        .transpose()?;
    set(table, "cert", cert);
    let key = client_cert
        .map(|client_cert| relative(&client_cert.key, root))
        .transpose()?;
    set(table, "key", key);

    let ssh = connection.ssh.as_ref();
    let key = match ssh.map(Ssh::sign_in) {
        Some(SignIn::Key(path)) => Some(relative(path, root)?),
        _ => None,
    };
    set(table, "ssh_host", ssh.map(Ssh::host));
    set(table, "ssh_user", ssh.and_then(Ssh::user));
    set(
        table,
        "ssh_sign_in",
        ssh.map(|ssh| match ssh.sign_in() {
            SignIn::Agent => "agent",
            SignIn::Key(_) => "key",
            SignIn::Password => "password",
        }),
    );
    set(table, "ssh_key", key);
    set(table, "ssh_jump", ssh.and_then(Ssh::jump));

    Ok(())
}

fn set(table: &mut Table, key: &str, new: Option<impl Into<toml_edit::Value>>) {
    let Some(new) = new else {
        table.remove(key);
        return;
    };

    // Assigning in place keeps a comment that follows the value
    let mut new: toml_edit::Value = new.into();
    if let Some(old) = table.get(key).and_then(Item::as_value) {
        *new.decor_mut() = old.decor().clone();
    }
    table.insert(key, value(new));
}

fn relative<'a>(path: &'a Path, root: &Path) -> Result<&'a str> {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_str()
        .context("the path is not UTF-8")
}

fn engine_name(engine: Engine) -> &'static str {
    match engine {
        Engine::Postgres => "postgres",
        Engine::MySql => "mysql",
        Engine::Sqlite => "sqlite",
    }
}
