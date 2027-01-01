use std::collections::HashMap;
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::Duration;

use keyring::{Entry, Error};
use secrecy::ExposeSecret as _;

use crate::db::{Password, Target, Tls};
use crate::local::{Approval, State};
use crate::project::{Connection, FILE, Project, ssh_part};
use crate::ssh::{Asks, Destination, Link, SignIn, Ssh, SshTool};

const SERVICE: &str = "unidb";
const MAX_ACCOUNTS: usize = 500;
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SecretError {
    #[error("no system keyring")]
    NoService,
    #[error("the keyring refused: {0}")]
    Refused(String),
    #[error("the keyring did not answer in time")]
    TimedOut,
    #[error("{0}")]
    NoDestination(String),
}

pub trait Keyring: Send + Sync {
    fn get(&self, account: &str) -> Result<Option<Password>, SecretError>;
    fn set(&self, account: &str, password: &Password) -> Result<(), SecretError>;
    fn delete(&self, account: &str) -> Result<(), SecretError>;
    // Names only: no password is read
    fn accounts(&self) -> Result<Vec<String>, SecretError>;
}

#[derive(Clone, Debug)]
enum Source {
    // With the end of the tunnel it was first used at: the user's config can move it
    Given(Password, Arc<OnceLock<Destination>>),
    // The one the login was made with: the kind is a part of the account, and changing the kind
    // does not change who signs in
    Stored(Box<Connection>),
}

// How to get into a connection: the password, and the way when it leads through SSH
#[derive(Clone, Debug)]
pub struct Login {
    source: Source,
    pub link: Option<Link>,
}

impl Login {
    pub fn of(connection: &Connection, password: Option<Password>) -> Self {
        Self::through(connection, password, None, None)
    }

    pub fn through(
        connection: &Connection,
        password: Option<Password>,
        ssh_secret: Option<Password>,
        asks: Option<Asks>,
    ) -> Self {
        Self {
            source: password.map_or_else(
                || Source::Stored(Box::new(connection.clone())),
                |password| Source::Given(password, Arc::default()),
            ),
            link: connection
                .ssh
                .clone()
                .map(|ssh| Link::new(ssh, &connection.name, ssh_secret, asks)),
        }
    }

    // The way stays: only the server has refused
    pub fn with_password(&self, password: Password) -> Self {
        Self {
            source: Source::Given(password, Arc::default()),
            link: self.link.clone(),
        }
    }

    pub fn given(&self) -> Option<&Password> {
        match &self.source {
            Source::Given(password, _) => Some(password),
            Source::Stored(_) => None,
        }
    }

    pub fn password(
        &self,
        keyring: &dyn Keyring,
        destination: Option<&Destination>,
    ) -> Result<Option<Password>, SecretError> {
        match &self.source {
            Source::Given(password, used_at) => {
                let is_there =
                    destination.is_none_or(|to| used_at.get_or_init(|| to.clone()) == to);
                Ok(is_there.then(|| password.clone()))
            }
            Source::Stored(connection) => keyring.get(&connection.keyring_account(destination)),
        }
    }

    pub fn is_stored_as(&self, account: &str, destination: Option<&Destination>) -> bool {
        matches!(&self.source, Source::Stored(connection)
            if connection.keyring_account(destination) == account)
    }
}

// Where the passwords of a connection are. It asks `ssh`, so it stays off the main thread, and
// `ssh` can run a command of the user's config: a host the user has not agreed to is not named to
// it, and has no password
pub fn destination(
    connection: &Connection,
    approval: Option<&Approval>,
    tool: &SshTool,
    runtime: &tokio::runtime::Handle,
) -> Result<Option<Destination>, SecretError> {
    let Some(ssh) = &connection.ssh else {
        return Ok(None);
    };
    if Approval::is_needed(approval, connection) {
        let host = ssh.host();
        return Err(SecretError::NoDestination(format!(
            "{host} is not approved on this computer"
        )));
    }

    runtime
        .block_on(tool.resolve(ssh))
        .map(Some)
        .map_err(|error| SecretError::NoDestination(error.text))
}

// Of the password or the passphrase that `ssh` wants
pub fn ssh_account(ssh: &Ssh, destination: &Destination) -> String {
    let secret = match ssh.sign_in() {
        SignIn::Key(path) => format!("key {path:?}"),
        SignIn::Agent | SignIn::Password => "password".to_string(),
    };

    format!("{} {secret}", ssh_part(destination))
}

// For a connection that has left its project file: its entries go only when no other known
// connection uses them. When in doubt they stay, and Settings can still forget them
pub fn release(
    removed: &Connection,
    approval: Option<&Approval>,
    state: &State,
    keyring: &dyn Keyring,
    tool: &SshTool,
    runtime: &tokio::runtime::Handle,
) {
    let end_of =
        |connection: &Connection, approval| destination(connection, approval, tool, runtime);
    let (Ok(to), Some(others)) = (end_of(removed, approval), known_connections(state)) else {
        return;
    };

    // Only one with the same target can have the same account, so `ssh` is asked about those
    let account = removed.keyring_account(to.as_ref());
    let (target, is_unread) = without_hashes(removed);
    let is_used = others.iter().any(|(other, approval)| {
        let (other_target, is_other_unread) = without_hashes(other);
        other_target == target
            && (is_unread
                || is_other_unread
                || end_of(other, *approval)
                    .map_or(true, |to| other.keyring_account(to.as_ref()) == account))
    });
    if !is_used {
        keyring.delete(&account).ok();
    }

    let (Some(ssh), Some(to)) = (&removed.ssh, &to) else {
        return;
    };
    // Through the agent nothing is stored or read
    if *ssh.sign_in() == SignIn::Agent {
        return;
    }
    let is_used = others.iter().any(|(other, approval)| {
        other
            .ssh
            .as_ref()
            .is_some_and(|it| it.sign_in() == ssh.sign_in())
            && end_of(other, *approval).map_or(true, |end| end.as_ref() == Some(to))
    });
    if !is_used {
        keyring.delete(&ssh_account(ssh, to)).ok();
    }
}

// The account names a hash of each certificate, and a file that can not be read now has none. The
// target without them, and whether one is missing
fn without_hashes(connection: &Connection) -> (String, bool) {
    let mut connection = connection.clone();
    let mut is_unread = false;
    if let Target::Postgres(server) | Target::MySql(server) = &mut connection.target {
        let ca = match &mut server.tls {
            Tls::Verified { ca } => ca.as_mut(),
            Tls::Off | Tls::Unverified => None,
        };
        let cert = server.client_cert.as_mut().map(|it| &mut it.cert);
        for file in ca.into_iter().chain(cert) {
            is_unread |= file.sha256.take().is_none();
        }
    }

    (connection.keyring_account(None), is_unread)
}

// Of every project opened on this computer, or nothing when one of them can not be read. A folder
// that is not there, on a drive that is away, is not an empty project, and neither is one whose
// connections the user has agreed to and whose file is gone, as on another branch
fn known_connections(state: &State) -> Option<Vec<(Connection, Option<&Approval>)>> {
    let mut found = Vec::new();
    for known in &state.projects {
        let is_gone = !known.root.join(FILE).exists() && state.has_approvals(&known.project_id);
        if !known.root.is_dir() || is_gone {
            return None;
        }
        let project = Project::open(&known.root).ok()?;
        found.extend(project.connections().iter().map(|connection| {
            let approval = state.approval(&known.project_id, &connection.connection_id);
            (connection.clone(), approval)
        }));
    }

    Some(found)
}

pub struct SystemKeyring;

impl Keyring for SystemKeyring {
    fn get(&self, account: &str) -> Result<Option<Password>, SecretError> {
        bounded(account, |entry| match entry.get_password() {
            Ok(password) => Ok(Some(Password::from(password))),
            Err(Error::NoEntry) => Ok(None),
            Err(error) => Err(secret_error(error)),
        })
    }

    fn set(&self, account: &str, password: &Password) -> Result<(), SecretError> {
        let password = password.clone();
        bounded(account, move |entry| {
            entry
                .set_password(password.expose_secret())
                .map_err(secret_error)
        })
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        bounded(account, |entry| match entry.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(error) => Err(secret_error(error)),
        })
    }

    fn accounts(&self) -> Result<Vec<String>, SecretError> {
        in_time(|| {
            if Entry::store_status().is_err() {
                return Err(SecretError::NoService);
            }
            let found = keyring_core::Entry::search(&HashMap::from([("service", SERVICE)]))
                .map_err(secret_error)?;
            let mut accounts: Vec<String> = found
                .iter()
                .take(MAX_ACCOUNTS)
                .filter_map(|entry| entry.get_specifiers())
                .filter(|(service, _)| service == SERVICE)
                .map(|(_, account)| account)
                .collect();
            accounts.sort();

            Ok(accounts)
        })
    }
}

fn bounded<T: Send + 'static>(
    account: &str,
    job: impl FnOnce(Entry) -> Result<T, SecretError> + Send + 'static,
) -> Result<T, SecretError> {
    let account = account.to_string();

    in_time(move || {
        Entry::new(SERVICE, &account)
            .map_err(secret_error)
            .and_then(job)
    })
}

// A locked keyring waits for its own prompt, which the user may never answer
fn in_time<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, SecretError> + Send + 'static,
) -> Result<T, SecretError> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(job());
    });

    receiver
        .recv_timeout(TIMEOUT)
        .unwrap_or(Err(SecretError::TimedOut))
}

// BadEncoding and BadDataFormat carry the stored bytes, so they are never formatted
fn secret_error(error: Error) -> SecretError {
    match error {
        Error::NoDefaultStore => SecretError::NoService,
        Error::BadEncoding(_) | Error::BadDataFormat(..) => {
            SecretError::Refused("the stored value is not text".to_string())
        }
        error => SecretError::Refused(error.to_string()),
    }
}
