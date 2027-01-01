use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

use tempfile::TempDir;
use tokio::runtime::Runtime;
use unidb::db::{Access, Password};
use unidb::local::{Approval, Local};
use unidb::project::{Connection, Project};
use unidb::secrets::{Keyring, SecretError, release, ssh_account};
use unidb::ssh::SshTool;

#[derive(Default)]
struct Memory(Mutex<BTreeSet<String>>);

impl Keyring for Memory {
    fn get(&self, _: &str) -> Result<Option<Password>, SecretError> {
        Ok(None)
    }

    fn set(&self, account: &str, _: &Password) -> Result<(), SecretError> {
        self.0.lock().unwrap().insert(account.into());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        self.0.lock().unwrap().remove(account);
        Ok(())
    }

    fn accounts(&self) -> Result<Vec<String>, SecretError> {
        Ok(self.0.lock().unwrap().iter().cloned().collect())
    }
}

fn connection(connection_id: &str, database: &str, ssh: &str) -> String {
    format!(
        "[[connections]]
id = {connection_id:?}
name = {connection_id:?}
engine = \"postgres\"
host = \"127.0.0.1\"
port = 5432
user = \"ann\"
database = {database:?}
tls = \"off\"
{ssh}
"
    )
}

// What `ssh` reads is an empty file, not the config of whoever runs the tests
struct Computer {
    data: TempDir,
    folders: Vec<TempDir>,
    keyring: Memory,
    tool: SshTool,
    runtime: Runtime,
}

impl Computer {
    fn new() -> Self {
        let data = tempfile::tempdir().unwrap();
        let config = data.path().join("ssh_config");
        fs::write(&config, "").unwrap();
        Self {
            folders: Vec::new(),
            keyring: Memory::default(),
            tool: SshTool {
                askpass: env!("CARGO_BIN_EXE_unidb").into(),
                config: Some(config),
            },
            data,
            runtime: Runtime::new().unwrap(),
        }
    }

    // A project opened here, whose connections the user has agreed to
    fn project(&mut self, file: &str) -> &Path {
        let folder = tempfile::tempdir().unwrap();
        fs::write(folder.path().join("unidb.toml"), file).unwrap();
        let local = Local::at(self.data.path());
        let project_id = local.opened(folder.path()).unwrap().project_id;
        for connection in Project::open(folder.path()).unwrap().connections() {
            let approval = Approval::new(connection, Access::ReadOnly);
            local
                .update(|state| state.approve(&project_id, &connection.connection_id, approval))
                .unwrap();
        }
        self.folders.push(folder);

        self.folders.last().unwrap().path()
    }

    // The entries of a connection, as saving it leaves them
    fn store(&self, connection: &Connection) -> Vec<String> {
        let to = connection
            .ssh
            .as_ref()
            .map(|ssh| self.runtime.block_on(self.tool.resolve(ssh)).unwrap());
        let mut accounts = vec![connection.keyring_account(to.as_ref())];
        accounts.extend(
            connection
                .ssh
                .as_ref()
                .zip(to.as_ref())
                .map(|(ssh, to)| ssh_account(ssh, to)),
        );
        for account in &accounts {
            self.keyring
                .set(account, &"secret".to_string().into())
                .unwrap();
        }

        accounts
    }

    // As the window does it, which holds the connection as it was read at the start
    fn remove(&self, root: &Path, removed: &Connection) {
        let mut project = Project::open(root).unwrap();
        let connection_id = &removed.connection_id;
        let local = Local::at(self.data.path());
        let state = local.read().unwrap();
        let project_id = local.opened(root).unwrap().project_id;
        project.remove_connection(connection_id).unwrap();
        release(
            removed,
            state.approval(&project_id, connection_id),
            &state,
            &self.keyring,
            &self.tool,
            self.runtime.handle(),
        );
    }

    fn has(&self, account: &str) -> bool {
        self.keyring
            .accounts()
            .unwrap()
            .iter()
            .any(|it| it == account)
    }
}

// The password and the passphrase of an SSH host stay while another connection signs in with them.
// GIVEN "shop" and "blog", two databases behind "bastion", signing in there the same way
// WHEN "shop" is removed
// THEN its database password is gone and what signs in to "bastion" stays
// AND removing "blog" takes that away too, though "logs" reaches "bastion" through the agent
#[test]
fn an_ssh_secret_goes_with_its_last_connection() {
    for sign_in in [
        "ssh_sign_in = \"password\"",
        "ssh_sign_in = \"key\"\nssh_key = \"/keys/ann\"",
    ] {
        let mut computer = Computer::new();
        let through = format!("ssh_host = \"bastion\"\n{sign_in}");
        let here = computer
            .project(&connection("shop", "shop", &through))
            .to_path_buf();
        let there = computer
            .project(&format!(
                "{}{}",
                connection("blog", "blog", &through),
                connection("logs", "logs", "ssh_host = \"bastion\"")
            ))
            .to_path_buf();
        let first = |root: &Path| Project::open(root).unwrap().connections()[0].clone();
        let (first_here, first_there) = (first(&here), first(&there));
        let shop = computer.store(&first_here);
        let blog = computer.store(&first_there);
        assert_eq!(shop[1], blog[1]);

        computer.remove(&here, &first_here);
        assert!(!computer.has(&shop[0]), "{sign_in}");
        assert!(computer.has(&shop[1]), "{sign_in}");

        computer.remove(&there, &first_there);
        assert_eq!(computer.keyring.accounts().unwrap(), Vec::<String>::new());
    }
}

// When in doubt the passwords stay.
// GIVEN a connection through "bastion", and beside it a project that can not be read, a project
// whose folder is away, or a connection with the same target that nobody has agreed to
// AND the same beside a project whose file is gone from its folder, or is larger than 1 MB
// WHEN the connection is removed
// THEN both of its entries are still there
#[test]
fn a_doubt_keeps_the_passwords() {
    let through = "ssh_host = \"bastion\"\nssh_sign_in = \"password\"";
    let broken = |root: &Path| fs::write(root.join("unidb.toml"), "[[connections]").unwrap();
    let away = |root: &Path| fs::remove_dir_all(root).unwrap();
    let changed = |root: &Path| {
        let file = connection(
            "other",
            "shop",
            "ssh_host = \"elsewhere\"\nssh_sign_in = \"password\"",
        );
        fs::write(root.join("unidb.toml"), file).unwrap();
    };

    let no_file = |root: &Path| fs::remove_file(root.join("unidb.toml")).unwrap();
    let too_large = |root: &Path| {
        let file = root.join("unidb.toml");
        let text = fs::read_to_string(&file).unwrap();
        fs::write(file, format!("{text}\n# {}", "x".repeat(1024 * 1024))).unwrap();
    };

    for (doubt, make) in [
        ("broken", &broken as &dyn Fn(&Path)),
        ("away", &away),
        ("changed", &changed),
        ("no file", &no_file),
        ("too large", &too_large),
    ] {
        let mut computer = Computer::new();
        let here = computer
            .project(&connection("shop", "shop", through))
            .to_path_buf();
        make(computer.project(&connection("blog", "blog", "")));
        let shop = Project::open(&here).unwrap().connections()[0].clone();
        let accounts = computer.store(&shop);

        computer.remove(&here, &shop);

        for account in &accounts {
            assert!(computer.has(account), "{doubt}: {account}");
        }
    }
}

// A certificate file that reads differently now does not make the same target look like another.
// GIVEN "shop" and "copy" with one target, checked by one CA file
// WHEN the file changes or goes away after "shop" was read, and "shop" is removed
// THEN the password is still there
#[test]
fn a_changed_certificate_keeps_the_password() {
    let keys = tempfile::tempdir().unwrap();
    let ca = keys.path().join("ca.pem");
    let verified = |connection_id: &str| {
        connection(connection_id, "shop", "")
            .replace("tls = \"off\"", &format!("tls = \"verified\"\nca = {ca:?}"))
    };
    let changed = || fs::write(&ca, "another branch").unwrap();
    let away = || fs::remove_file(&ca).unwrap();

    for make in [&changed as &dyn Fn(), &away] {
        fs::write(&ca, "made up").unwrap();
        let mut computer = Computer::new();
        let here = computer.project(&verified("shop")).to_path_buf();
        computer.project(&verified("copy"));
        let shop = Project::open(&here).unwrap().connections()[0].clone();
        let accounts = computer.store(&shop);

        make();
        computer.remove(&here, &shop);

        assert!(computer.has(&accounts[0]));
    }
}
