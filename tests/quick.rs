use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

use secrecy::ExposeSecret as _;
use unidb::app::{Opened, save_to_project};
use unidb::db::{Access, Password, Target, Tls};
use unidb::local::Local;
use unidb::project::{ConnectionKind, Project};
use unidb::secrets::{Keyring, Login, SecretError};

const ADDRESS: &str = "postgres://ann@db.acme.dev/shop";
const PASSWORD: &str = "hunter2";

fn with_password() -> String {
    ADDRESS.replace("ann@", &format!("ann:{PASSWORD}@"))
}

#[derive(Default)]
struct Memory(Mutex<HashMap<String, String>>);

impl Keyring for Memory {
    fn get(&self, account: &str) -> Result<Option<Password>, SecretError> {
        let stored = self.0.lock().unwrap().get(account).cloned();
        Ok(stored.map(Password::from))
    }

    fn set(&self, account: &str, password: &Password) -> Result<(), SecretError> {
        let password = password.expose_secret().to_string();
        self.0.lock().unwrap().insert(account.into(), password);
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        self.0.lock().unwrap().remove(account);
        Ok(())
    }

    fn accounts(&self) -> Result<Vec<String>, SecretError> {
        Ok(self.0.lock().unwrap().keys().cloned().collect())
    }
}

struct Locked;

impl Keyring for Locked {
    fn get(&self, _: &str) -> Result<Option<Password>, SecretError> {
        Err(SecretError::NoService)
    }

    fn set(&self, _: &str, _: &Password) -> Result<(), SecretError> {
        Err(SecretError::NoService)
    }

    fn delete(&self, _: &str) -> Result<(), SecretError> {
        Err(SecretError::NoService)
    }

    fn accounts(&self) -> Result<Vec<String>, SecretError> {
        Err(SecretError::NoService)
    }
}

fn holds(dir: &Path, text: &str) -> bool {
    fs::read_dir(dir).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        if path.is_dir() {
            holds(&path, text)
        } else {
            String::from_utf8_lossy(&fs::read(path).unwrap()).contains(text)
        }
    })
}

// A remote address opens as production, so nothing is written before the user says what it is.
// GIVEN a remote address, a local one and a file
// WHEN each is opened
// THEN the remote one is production and read-only, the other two are local and writable
#[test]
fn a_remote_address_starts_read_only() {
    let kind = |address: &str| Opened::quick(address, None).unwrap().connections[0].kind;

    assert_eq!(kind(ADDRESS), ConnectionKind::Production);
    assert_eq!(kind(ADDRESS).default_access(), Access::ReadOnly);
    for local in ["mysql://ann@127.0.0.1/shop", "./till.db"] {
        assert_eq!(kind(local), ConnectionKind::Local, "{local}");
        assert_eq!(kind(local).default_access(), Access::Write, "{local}");
    }
}

// A file on a server is no local file.
// GIVEN a path and an SSH host
// WHEN it is opened
// THEN the path is not looked for here, and the connection is production and read-only
// AND a path without a start is refused
#[test]
fn a_file_through_ssh_starts_read_only() {
    let opened = Opened::quick("/srv/no such/till.db", Some("gate")).unwrap();
    let connection = &opened.connections[0];
    assert_eq!(
        connection.target,
        Target::Sqlite("/srv/no such/till.db".into())
    );
    assert!(connection.ssh.is_some());
    assert_eq!(connection.kind, ConnectionKind::Production);

    assert!(Opened::quick("till.db", Some("gate")).is_err());
}

// The scratchpad of a database is found again by its address, and by nothing else.
// GIVEN an address opened with a password
// WHEN it is opened again without one, and then with another database
// THEN the first two share a scratchpad and the third has its own
#[test]
fn an_address_keeps_its_scratchpad() {
    let scratchpad = |address: &str| Opened::quick(address, None).unwrap().scratchpad;

    assert_eq!(scratchpad(&with_password()), scratchpad(ADDRESS));
    assert_ne!(
        scratchpad(ADDRESS),
        scratchpad("postgres://ann@db.acme.dev/till")
    );
}

// Certificates named beside the address are not lost when the folder changes.
// GIVEN an address with the relative path "ca.pem"
// WHEN it is opened
// THEN the path is absolute
#[test]
fn certificate_paths_do_not_depend_on_the_folder() {
    let opened = Opened::quick(&format!("{ADDRESS}?sslrootcert=ca.pem"), None).unwrap();

    let Target::Postgres(server) = &opened.connections[0].target else {
        unreachable!();
    };
    let Tls::Verified { ca: Some(ca) } = &server.tls else {
        panic!("{:?}", server.tls);
    };
    assert_eq!(ca.path, std::env::current_dir().unwrap().join("ca.pem"));
}

// Saving keeps the connection and what was allowed, and the password reaches only the keyring.
// GIVEN a database opened by an address with the password "hunter2", then allowed to write
// WHEN it is saved to a project
// THEN the project has the connection with that access and the keyring has the password
// AND no file of the project or of the program holds "hunter2"
#[test]
fn saving_to_a_project_writes_no_password() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let local = Local::at(data.path());
    let keyring = Memory::default();
    let opened = Opened::quick(&with_password(), None).unwrap();
    let connection = &opened.connections[0];

    let refused = save_to_project(
        root.path(),
        &local,
        &keyring,
        connection,
        Access::Write,
        &Login::of(connection, opened.password.clone()),
        Ok(None),
    );

    assert_eq!(refused.unwrap(), None);
    let project = Project::open(root.path()).unwrap();
    assert_eq!(project.connections(), std::slice::from_ref(connection));
    let state = local.read().unwrap();
    let project_id = &state.projects[0].project_id;
    assert_eq!(state.access(project_id, connection), Access::Write);
    let stored = keyring.get(&project.connections()[0].keyring_account(None));
    assert_eq!(stored.unwrap().unwrap().expose_secret(), PASSWORD);
    assert!(!holds(root.path(), PASSWORD));
    assert!(!holds(data.path(), PASSWORD));
}

// A keyring that refuses costs the password, not the connection.
// GIVEN a computer without a keyring
// WHEN a database is saved to a project
// THEN the connection is in the project, the refusal is reported and no file holds the password
#[test]
fn a_missing_keyring_still_saves_the_connection() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let opened = Opened::quick(&with_password(), None).unwrap();
    let connection = &opened.connections[0];

    let refused = save_to_project(
        root.path(),
        &Local::at(data.path()),
        &Locked,
        connection,
        Access::ReadOnly,
        &Login::of(connection, opened.password.clone()),
        Ok(None),
    );

    assert_eq!(refused.unwrap(), Some(SecretError::NoService));
    assert_eq!(Project::open(root.path()).unwrap().connections().len(), 1);
    assert!(!holds(root.path(), PASSWORD));
    assert!(!holds(data.path(), PASSWORD));
}

// Another kind is another keyring entry, and the password that opened the database moves along.
// GIVEN a database opened by its address with the password a project keeps for it as production
// WHEN it becomes staging and is saved to a project
// THEN the login still finds the password, and the project has it under staging
// AND the entry of the first project stays
#[test]
fn a_changed_kind_keeps_the_password() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let keyring = Memory::default();
    let mut connection = Opened::quick(ADDRESS, None).unwrap().connections.remove(0);
    let production = connection.keyring_account(None);
    keyring.set(&production, &PASSWORD.into()).unwrap();
    let login = Login::of(&connection, None);

    connection.kind = ConnectionKind::Staging;
    let found = login.password(&keyring, None).unwrap().unwrap();
    assert_eq!(found.expose_secret(), PASSWORD);
    let refused = save_to_project(
        root.path(),
        &Local::at(data.path()),
        &keyring,
        &connection,
        Access::ReadOnly,
        &login,
        Ok(None),
    );

    assert_eq!(refused.unwrap(), None);
    for account in [production, connection.keyring_account(None)] {
        let stored = keyring.get(&account).unwrap().unwrap();
        assert_eq!(stored.expose_secret(), PASSWORD, "{account}");
    }
}
