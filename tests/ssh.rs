use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use secrecy::ExposeSecret as _;
use tempfile::TempDir;
use unidb::app::{Opened, save_to_project};
use unidb::db::{Access, Password, Server, Target, Tls};
use unidb::local::{Approval, Local};
use unidb::project::{Connection, ConnectionKind, Project, described};
use unidb::secrets::{Keyring, Login, SecretError, destination, ssh_account};
use unidb::ssh::{Destination, SignIn, Ssh, SshTool, hosts};

const HOSTILE: [&str; 14] = [
    "",
    "-oProxyCommand=touch /tmp/x",
    "-J",
    "a b",
    "a;id",
    "$(id)",
    "`id`",
    "a|id",
    "a&id",
    "a\nProxyCommand id",
    "%h",
    "a'b",
    "a\"b",
    "a/../b",
];

#[derive(Default)]
struct Memory(Mutex<BTreeMap<String, String>>);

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

fn through(ssh: Option<Ssh>) -> Connection {
    Connection {
        connection_id: "shop".into(),
        name: "shop".into(),
        kind: ConnectionKind::Production,
        target: Target::Postgres(Server {
            host: "db.acme.dev".into(),
            port: 5432,
            user: "ann".into(),
            database: Some("shop".into()),
            tls: Tls::Verified { ca: None },
            client_cert: None,
        }),
        ssh,
    }
}

fn bastion(sign_in: SignIn) -> Ssh {
    Ssh::new("bastion:2222", Some("deploy"), Some("ann@gate:22"), sign_in).unwrap()
}

fn tool(dir: &Path, config: &str) -> SshTool {
    let path = dir.join("config");
    fs::write(&path, config).unwrap();
    SshTool {
        askpass: PathBuf::from("/bin/false"),
        config: Some(path),
    }
}

// Names from a project file can not become an option of ssh or a command.
// GIVEN names that start with a dash, hold spaces, or hold what a shell or a config reads
// WHEN each is a host, a user, a jump host or one hop of several
// THEN none is accepted
// AND a key path that would end its line in a config is not either
#[test]
fn refuses_hostile_names() {
    for name in HOSTILE {
        assert!(Ssh::new(name, None, None, SignIn::Agent).is_err(), "{name}");
        let hop = format!("gate,{name}");
        for (user, jump) in [
            (Some(name), None),
            (None, Some(name)),
            (None, Some(hop.as_str())),
        ] {
            let ssh = Ssh::new("bastion", user, jump, SignIn::Agent);
            assert!(ssh.is_err(), "{name}: {ssh:?}");
        }
    }
    for host in ["-l@bastion", "ann@-x", "bastion:0", "bastion:99999", "[::1"] {
        assert!(Ssh::new(host, None, None, SignIn::Agent).is_err(), "{host}");
    }
    for path in ["a\"b", "a\nHost *", "$HOME/key", "a\\b"] {
        let key = SignIn::Key(path.into());
        assert!(Ssh::new("bastion", None, None, key).is_err(), "{path}");
    }
}

// GIVEN hosts written the ways people write them
// WHEN they are read
// THEN each part is told apart, and a user of its own field wins
#[test]
fn reads_a_typed_host() {
    let read = |host: &str, user| {
        let ssh = Ssh::new(host, user, None, SignIn::Agent).unwrap();
        (ssh.host(), ssh.user().map(str::to_string))
    };

    assert_eq!(read("bastion", None), ("bastion".into(), None));
    assert_eq!(
        read("ann@acme.com@bastion:2222", None),
        ("bastion:2222".into(), Some("ann@acme.com".into()))
    );
    assert_eq!(
        read("ann@[fe80::1]:22", Some("deploy")),
        ("[fe80::1]:22".into(), Some("deploy".into()))
    );
    assert_eq!(read("::1", None), ("::1".into(), None));

    let ssh = Ssh::new("db", None, Some("fe80::1,ann@fe80::2"), SignIn::Agent).unwrap();
    assert_eq!(ssh.jump(), Some("[fe80::1],ann@[fe80::2]"));
}

// A project file with a hostile SSH host does not open a connection to it.
// GIVEN project files whose SSH host, user, jump host and key are hostile
// WHEN each project is opened
// THEN it is refused
#[test]
fn a_project_with_a_hostile_host_is_refused() {
    for line in [
        "ssh_host = \"-oProxyCommand=id\"",
        "ssh_host = \"bastion\"\nssh_user = \"-l\"",
        "ssh_host = \"bastion\"\nssh_jump = \"a b\"",
        "ssh_host = \"bastion\"\nssh_sign_in = \"key\"\nssh_key = \"a\\nb\"",
        "ssh_host = \"bastion\"\nssh_sign_in = \"magic\"",
    ] {
        let root = tempfile::tempdir().unwrap();
        let file = format!(
            "[[connections]]\nid = \"a\"\nname = \"a\"\nengine = \"postgres\"\nhost = \"db\"\nuser = \"a\"\n{line}\n"
        );
        fs::write(root.path().join("unidb.toml"), file).unwrap();

        assert!(Project::open(root.path()).is_err(), "{line}");
    }
}

// The project file keeps the way to the server.
// GIVEN connections through SSH that sign in with the agent, a password, and three kinds of key
// WHEN each is saved, and the project opened again
// THEN the connection is the same
// AND after the way is taken out no line about SSH is left
#[test]
fn a_project_keeps_the_tunnel() {
    let root = tempfile::tempdir().unwrap();
    for sign_in in [
        SignIn::Agent,
        SignIn::Password,
        SignIn::Key("/keys/deploy".into()),
        SignIn::Key("~/.ssh/deploy".into()),
        SignIn::Key(root.path().join("deploy")),
    ] {
        let connection = through(Some(bastion(sign_in)));
        let mut project = Project::open(root.path()).unwrap();
        project.save_connection(connection.clone()).unwrap();

        let project = Project::open(root.path()).unwrap();
        assert_eq!(project.connections(), [connection]);
    }

    let mut project = Project::open(root.path()).unwrap();
    project.save_connection(through(None)).unwrap();
    let file = fs::read_to_string(root.path().join("unidb.toml")).unwrap();
    assert!(!file.contains("ssh"), "{file}");
}

// A changed way asks again, and shows what changed.
// GIVEN a connection approved through "bastion"
// WHEN the host, the user, the jump host or the sign in changes, or the way is taken out
// THEN it needs approval, and the details differ
// AND a connection through SSH that nobody has approved needs approval
#[test]
fn a_changed_tunnel_needs_approval() {
    let approved = through(Some(bastion(SignIn::Agent)));
    let approval = Approval::new(&approved, Access::ReadOnly);
    assert!(!Approval::is_needed(Some(&approval), &approved));
    assert!(Approval::is_needed(None, &approved));

    let agent = SignIn::Agent;
    let changed = [
        Ssh::new(
            "other:2222",
            Some("deploy"),
            Some("ann@gate:22"),
            agent.clone(),
        ),
        Ssh::new(
            "bastion:2222",
            Some("root"),
            Some("ann@gate:22"),
            agent.clone(),
        ),
        Ssh::new("bastion:2222", Some("deploy"), None, agent),
        Ok(bastion(SignIn::Password)),
    ];
    for ssh in changed
        .into_iter()
        .map(|ssh| Some(ssh.unwrap()))
        .chain([None])
    {
        let connection = through(ssh);
        assert!(Approval::is_needed(Some(&approval), &connection));
        assert_ne!(connection.details(), approved.details());
    }
    let shown = approved.details();
    assert!(shown.contains(&("SSH".to_string(), "bastion:2222".to_string())));
}

// A password belongs to where ssh really goes, not to the name in the project.
// GIVEN the host "bastion", which the config sends to one address and then to another
// WHEN ssh is asked about it both times
// THEN the accounts of the database password and of the SSH password both change
// AND without an answer of ssh there is an account that nothing is stored under
#[tokio::test]
async fn accounts_follow_the_destination() {
    let dir = tempfile::tempdir().unwrap();
    let ssh = Ssh::new("bastion", None, None, SignIn::Password).unwrap();
    let connection = through(Some(ssh.clone()));
    let mut seen = Vec::new();
    for host in ["10.0.0.1", "10.0.0.2"] {
        let config = format!("Host bastion\nHostName {host}\nUser deploy\nPort 2222\n");
        let to = tool(dir.path(), &config).resolve(&ssh).await.unwrap();
        assert_eq!(
            to,
            Destination {
                user: "deploy".into(),
                host: host.into(),
                port: 2222,
                jump: None
            }
        );
        let own = ssh_account(&ssh, &to);
        let (name, details) = described(&own).unwrap();
        assert_eq!(
            (name.as_str(), details),
            (host, format!("ssh deploy@{host}:2222"))
        );
        seen.extend([own, connection.keyring_account(Some(&to))]);
    }
    seen.push(connection.keyring_account(None));
    seen.push(through(None).keyring_account(None));

    let count = seen.len();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), count, "{seen:?}");
}

// A typed database password stays with the server it was typed for.
// GIVEN a login with a typed password that was used behind one host
// WHEN the config sends the same name to another host, and then the user types another password
// THEN the first one is not given there, and the other one is
#[test]
fn a_typed_database_password_does_not_follow_the_config() {
    let connection = through(Some(bastion(SignIn::Agent)));
    let end = |host: &str| Destination {
        user: "deploy".into(),
        host: host.into(),
        port: 22,
        jump: None,
    };
    let (first, second) = (end("10.0.0.1"), end("10.0.0.2"));
    let given = |login: &Login, to: &Destination| {
        let password = login.password(&Memory::default(), Some(to)).unwrap();
        password.map(|password| password.expose_secret().to_string())
    };
    let login = Login::through(&connection, Some("typed".into()), None, None);

    assert_eq!(given(&login, &first).as_deref(), Some("typed"));
    assert_eq!(given(&login.clone(), &second), None);
    assert_eq!(given(&login, &first).as_deref(), Some("typed"));

    let login = login.with_password("other".into());
    assert_eq!(given(&login, &second).as_deref(), Some("other"));
}

// A project file does not start ssh by itself: a config can run a command for a host.
// GIVEN a config that leaves a mark when ssh reads it, and a connection through SSH
// WHEN its passwords are looked for before and after the user agreed to the host
// THEN ssh is started only after
#[test]
fn an_unapproved_host_is_not_looked_up() {
    let dir = tempfile::tempdir().unwrap();
    let mark = dir.path().join("mark");
    let tool = tool(
        dir.path(),
        &format!("Match exec \"touch {}\"\n  Port 22\n", mark.display()),
    );
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let connection = through(Some(bastion(SignIn::Agent)));

    let told = destination(&connection, None, &tool, runtime.handle());
    assert!(matches!(told, Err(SecretError::NoDestination(_))));
    assert!(!mark.exists());

    let approval = Approval::new(&connection, Access::ReadOnly);
    destination(&connection, Some(&approval), &tool, runtime.handle()).unwrap();
    assert!(mark.exists());
}

// Saving keeps both passwords in the keyring only.
// GIVEN a connection through SSH with a password for the server and one for the SSH host
// WHEN it is saved to a project
// THEN the keyring has both under the destination, and no file of the project has either
// AND when ssh can not say where it goes, neither is stored and the reason is told
#[test]
fn saving_binds_both_passwords_to_the_destination() {
    let ssh = bastion(SignIn::Password);
    let connection = through(Some(ssh.clone()));
    let to = Destination {
        user: "deploy".into(),
        host: "10.0.0.1".into(),
        port: 2222,
        jump: None,
    };
    let login = Login::through(
        &connection,
        Some("db-secret".into()),
        Some("ssh-secret".into()),
        None,
    );
    let save = |keyring: &Memory, root: &Path, to| {
        let data = tempfile::tempdir().unwrap();
        let local = Local::at(data.path());
        save_to_project(
            root,
            &local,
            keyring,
            &connection,
            Access::ReadOnly,
            &login,
            to,
        )
        .unwrap()
    };

    let (keyring, root) = (Memory::default(), tempfile::tempdir().unwrap());
    assert_eq!(save(&keyring, root.path(), Ok(Some(to.clone()))), None);
    let stored = keyring.0.lock().unwrap().clone();
    assert_eq!(
        stored,
        BTreeMap::from([
            (
                connection.keyring_account(Some(&to)),
                "db-secret".to_string()
            ),
            (ssh_account(&ssh, &to), "ssh-secret".to_string()),
        ])
    );
    let file = fs::read_to_string(root.path().join("unidb.toml")).unwrap();
    assert!(!file.contains("secret"), "{file}");
    assert!(!format!("{login:?}").contains("secret"));

    let keyring = Memory::default();
    let reason = || SecretError::NoDestination("no such host".into());
    let told = save(&keyring, tempfile::tempdir().unwrap().path(), Err(reason()));
    assert_eq!(told, Some(reason()));
    assert!(keyring.0.lock().unwrap().is_empty());
}

// GIVEN a config with hosts, patterns, an included file and a file that includes itself
// WHEN its hosts are listed
// THEN the names come in order and once, without patterns and without what is no host
#[test]
fn lists_the_hosts_of_a_config() {
    let dir: TempDir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("conf.d")).unwrap();
    fs::write(
        dir.path().join("config"),
        "Include conf.d/*\n# Host no\nHost bastion \"gate\" *.acme.dev !no db?\n  HostName 10.0.0.1\n\
         host=inner\nMatch all\nHost bastion -oBad\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("conf.d/work"),
        "Host work\nInclude ../config\n",
    )
    .unwrap();

    let found = hosts(&dir.path().join("config"));

    assert_eq!(found, ["work", "bastion", "gate", "inner"]);
    assert!(hosts(&dir.path().join("none")).is_empty());
}

// --ssh opens a database as somebody else's server.
// GIVEN an address of localhost with --ssh bastion
// WHEN it is opened
// THEN it goes through "bastion", as production
// AND a file or a hostile host with --ssh is refused
#[test]
fn an_address_opens_through_ssh() {
    let opened = Opened::quick("postgres://ann@localhost/shop", Some("ann@bastion:2222")).unwrap();
    let connection = &opened.connections[0];

    let ssh = connection.ssh.as_ref().unwrap();
    assert_eq!(
        (ssh.host().as_str(), ssh.user()),
        ("bastion:2222", Some("ann"))
    );
    assert_eq!(connection.kind, ConnectionKind::Production);
    assert!(Opened::quick("sqlite:///a.db", Some("bastion")).is_err());
    assert!(Opened::quick("postgres://ann@localhost/shop", Some("-J")).is_err());
}
