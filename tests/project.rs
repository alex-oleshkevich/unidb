use std::fs;
use std::path::{Path, PathBuf};

use unidb::db::{Access, CertFile, ClientCert, Server, Target, Tls};
use unidb::files::{self, OnDisk};
use unidb::project::{
    Connection, ConnectionKind, NewestFile, Project, described, query_texts, save_query,
};
use unidb::ssh::{SignIn, Ssh};

const FILE: &str = r#"# shared with the team
[[connections]]
id = "shop"
name = "shop" # the main one
kind = "local"
engine = "postgres"
host = "localhost"
user = "ann"
tls = "off"

[[connections]]
id = "till"
name = "till"
kind = "local"
engine = "sqlite"
path = "till.db"
"#;

fn shop() -> Connection {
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
        ssh: None,
    }
}

// Editing one connection leaves the rest of the file as the team wrote it.
// GIVEN a project file with comments and two connections
// WHEN the host of "shop" changes and the file is opened again
// THEN "shop" has the new target
// AND both comments and the connection "till" are still there
#[test]
fn an_edit_keeps_comments_and_other_connections() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unidb.toml");
    fs::write(&path, FILE).unwrap();
    let mut project = Project::open(dir.path()).unwrap();

    project.save_connection(shop()).unwrap();

    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("# shared with the team"), "{text}");
    assert!(text.contains("name = \"shop\" # the main one"), "{text}");
    let reopened = Project::open(dir.path()).unwrap();
    assert_eq!(reopened.connections()[0], shop());
    assert_eq!(
        reopened.connections()[1].target,
        Target::Sqlite(dir.path().join("till.db"))
    );
}

// A change made on disk meanwhile is not overwritten.
// GIVEN an open project whose file then changed, as after "git pull"
// WHEN a connection is saved
// THEN saving fails and the file on disk is the changed one
#[test]
fn does_not_overwrite_a_change_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unidb.toml");
    fs::write(&path, FILE).unwrap();
    let mut project = Project::open(dir.path()).unwrap();
    let pulled = FILE.replace("ann", "bob");
    fs::write(&path, &pulled).unwrap();

    assert!(project.save_connection(shop()).is_err());

    assert_eq!(fs::read_to_string(&path).unwrap(), pulled);
}

// The first connection creates the file, and removing it leaves none.
#[test]
fn starts_from_an_empty_folder() {
    let dir = tempfile::tempdir().unwrap();
    let mut project = Project::open(dir.path()).unwrap();

    project.save_connection(shop()).unwrap();
    assert_eq!(Project::open(dir.path()).unwrap().connections(), [shop()]);
    project.remove_connection("shop").unwrap();
    assert!(Project::open(dir.path()).unwrap().connections().is_empty());
}

// A connection that does not say what it is opens read-only.
// GIVEN a connection without "kind"
// WHEN the project is opened
// THEN it counts as production, and its default access is read-only
#[test]
fn an_unmarked_connection_is_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let text = FILE.replace("kind = \"local\"\n", "");
    fs::write(dir.path().join("unidb.toml"), text).unwrap();

    let kind = Project::open(dir.path()).unwrap().connections()[0].kind;

    assert_eq!(kind, ConnectionKind::Production);
    assert_eq!(kind.default_access(), Access::ReadOnly);
}

// Another certificate at the same path is another server to trust.
// GIVEN a connection with its CA in the project folder
// WHEN the file gets other bytes and the project is opened again
// THEN the approval and the stored password no longer fit
// AND the connection that was read before refuses the new bytes
#[test]
fn a_replaced_ca_is_a_changed_target() {
    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("ca.pem");
    fs::write(&ca, "one").unwrap();
    let mut connection = shop();
    let Target::Postgres(server) = &mut connection.target else {
        unreachable!();
    };
    let before = CertFile::new(ca.clone());
    server.tls = Tls::Verified {
        ca: Some(before.clone()),
    };
    let mut project = Project::open(dir.path()).unwrap();
    project.save_connection(connection.clone()).unwrap();
    assert_eq!(before.read().unwrap(), b"one");

    fs::write(&ca, "two").unwrap();
    let project = Project::open(dir.path()).unwrap();
    let changed = &project.connections()[0];

    assert_ne!(changed.details(), connection.details());
    assert_ne!(
        changed.keyring_account(None),
        connection.keyring_account(None)
    );
    assert!(before.read().is_err());
}

// The certificate, its bytes and the path of the key are all part of the target.
// GIVEN a connection with the client certificate ann.pem and the key ann.key
// WHEN the project is saved and opened again, unchanged and then changed in one of the three
// THEN unchanged it is the same target
// AND each change is another target and another keyring entry
#[test]
fn a_replaced_client_certificate_is_a_changed_target() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["ann.pem", "bob.pem"] {
        fs::write(dir.path().join(name), name).unwrap();
    }
    let mut connection = shop();
    let Target::Postgres(server) = &mut connection.target else {
        unreachable!();
    };
    server.client_cert = Some(ClientCert {
        cert: CertFile::new(dir.path().join("ann.pem")),
        key: dir.path().join("ann.key"),
    });
    let mut project = Project::open(dir.path()).unwrap();
    project.save_connection(connection.clone()).unwrap();
    let opened = || Project::open(dir.path()).unwrap().connections()[0].clone();
    assert_eq!(opened(), connection);

    let path = dir.path().join("unidb.toml");
    let text = fs::read_to_string(&path).unwrap();
    let mut changed = Vec::new();
    for (from, to) in [("ann.pem", "bob.pem"), ("ann.key", "bob.key")] {
        fs::write(&path, text.replace(from, to)).unwrap();
        changed.push(opened());
    }
    fs::write(&path, &text).unwrap();
    fs::write(dir.path().join("ann.pem"), "other bytes").unwrap();
    changed.push(opened());

    for changed in changed {
        assert_ne!(changed.details(), connection.details());
        assert_ne!(
            changed.keyring_account(None),
            connection.keyring_account(None)
        );
    }
}

// An update of unidb still finds the passwords stored by the version before it.
// GIVEN connections as version 0.1.0 stored them
// WHEN their keyring entries are named
// THEN the names are the ones 0.1.0 used
#[test]
fn keeps_the_names_of_stored_passwords() {
    assert_eq!(
        shop().keyring_account(None),
        r#"postgres production "db.acme.dev" 5432 "ann" Some("shop") Verified { ca: None }"#
    );

    let mut own_ca = shop();
    let Target::Postgres(server) = &mut own_ca.target else {
        unreachable!();
    };
    server.tls = Tls::Verified {
        ca: Some(CertFile {
            path: PathBuf::from("/ca.pem"),
            sha256: Some("ab".into()),
        }),
    };
    assert!(
        own_ca
            .keyring_account(None)
            .ends_with(r#"Verified { ca: Some(CaFile { path: "/ca.pem", sha256: Some("ab") }) }"#)
    );
}

// A stored password is found only for the exact target it was saved for.
// GIVEN the connection "shop"
// WHEN the host, port, user, database, TLS mode or kind changes
// THEN the keyring entry is another one each time
// AND a new name keeps the entry
#[test]
fn a_changed_target_does_not_find_the_password() {
    let account = shop().keyring_account(None);
    let changes: [fn(&mut Server); 7] = [
        |server| server.host = "evil.dev".into(),
        |server| server.port = 6432,
        |server| server.user = "bob".into(),
        |server| server.database = None,
        |server| server.tls = Tls::Off,
        |server| {
            server.tls = Tls::Verified {
                ca: Some(CertFile::new(PathBuf::from("evil.pem"))),
            }
        },
        |server| {
            server.client_cert = Some(ClientCert {
                cert: CertFile::new(PathBuf::from("evil.pem")),
                key: PathBuf::from("evil.key"),
            })
        },
    ];

    for change in changes {
        let mut changed = shop();
        let Target::Postgres(server) = &mut changed.target else {
            unreachable!();
        };
        change(server);
        assert_ne!(changed.keyring_account(None), account, "{changed:?}");
    }
    let staging = Connection {
        kind: ConnectionKind::Staging,
        ..shop()
    };
    assert_ne!(staging.keyring_account(None), account);
    let renamed = Connection {
        name: "store".into(),
        ..shop()
    };
    assert_eq!(renamed.keyring_account(None), account);
}

#[test]
fn saves_a_new_query_and_keeps_the_one_that_exists() {
    let dir = tempfile::tempdir().unwrap();
    let project = Project::open(dir.path()).unwrap();

    let path = project.new_query("late", "select 1").unwrap();
    assert_eq!(project.queries().unwrap(), std::slice::from_ref(&path));
    assert!(project.new_query("late.sql", "select 2").is_err());
    assert_eq!(std::fs::read_to_string(path).unwrap(), "select 1");
    // Nothing of the refused one is left
    assert_eq!(fs::read_dir(dir.path().join("queries")).unwrap().count(), 1);
    for name in ["", " ", "../late", ".sql", ".hidden"] {
        assert!(project.new_query(name, "").is_err(), "{name:?}");
    }
}

// A project file sent by someone else can not fill the memory or hang the program.
// GIVEN a unidb.toml of 2 MB, and one that is a link to a device without an end
// WHEN the project is opened
// THEN both are refused
#[test]
fn refuses_a_project_file_without_an_end() {
    let large = tempfile::tempdir().unwrap();
    fs::write(large.path().join("unidb.toml"), "#".repeat(2_000_000)).unwrap();
    let error = format!("{:#}", Project::open(large.path()).err().unwrap());
    assert!(error.contains("larger than 1 MB"), "{error}");

    let endless = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("/dev/zero", endless.path().join("unidb.toml")).unwrap();
    let error = format!("{:#}", Project::open(endless.path()).err().unwrap());
    assert!(error.contains("not a file"), "{error}");
}

// A pipe in a shared folder does not hang the program.
// GIVEN a project whose unidb.toml and one query are pipes nobody writes to
// WHEN the project is opened, and the queries are read for the palette
// THEN the project is refused as no file, and the query has no text
#[test]
fn a_pipe_does_not_hang_the_reader() {
    let dir = tempfile::tempdir().unwrap();
    let [project, query] = ["unidb.toml", "a.sql"].map(|name| dir.path().join(name));
    let made = std::process::Command::new("mkfifo")
        .args([&project, &query])
        .status();
    assert!(made.unwrap().success());

    let error = format!("{:#}", Project::open(dir.path()).err().unwrap());

    assert!(error.contains("not a file"), "{error}");
    assert_eq!(query_texts(&[query]), [None]);
}

// The cap counts what was read, not the size the file tells.
// GIVEN a file that says it has 0 bytes and holds more
// WHEN it is read with a cap of 0 MB
// THEN it is refused with the cap in the message
#[test]
fn the_cap_counts_what_was_read() {
    if !cfg!(target_os = "linux") {
        return;
    }
    let path = Path::new("/proc/self/status");
    assert_eq!(fs::metadata(path).unwrap().len(), 0);

    let error = files::read(path, 0).unwrap_err().to_string();

    assert_eq!(error, "it is larger than 0 MB");
}

// What is saved can be opened again, so a file does not outgrow what is read back.
// GIVEN a project file just under 1 MB
// WHEN a connection is added that would take it over
// THEN the save is refused with the reason, and the file and the project stay as they were
// AND removing a connection from the same project still works
#[test]
fn does_not_save_a_project_it_could_not_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unidb.toml");
    let text = format!("{FILE}# {}\n", "x".repeat(1024 * 1024 - FILE.len() - 10));
    fs::write(&path, &text).unwrap();
    let mut project = Project::open(dir.path()).unwrap();
    let mut added = shop();
    added.connection_id = "added".into();

    let error = format!("{:#}", project.save_connection(added).unwrap_err());

    assert!(error.contains("larger than 1 MB"), "{error}");
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    assert_eq!(project.connections().len(), 2);
    project.remove_connection("till").unwrap();
    assert_eq!(Project::open(dir.path()).unwrap().connections().len(), 1);
}

// The same goes for a query.
// GIVEN a text of 16 MB and one of a byte more
// WHEN each is saved as a query
// THEN the first is saved, and the second is refused and leaves no file
#[test]
fn does_not_save_a_query_it_could_not_open() {
    let dir = tempfile::tempdir().unwrap();
    let project = Project::open(dir.path()).unwrap();
    let mut text = "x".repeat(16 * 1024 * 1024);

    project.new_query("fits", &text).unwrap();
    text.push('x');
    let error = format!("{:#}", project.new_query("large", &text).unwrap_err());

    assert!(error.contains("larger than 16 MB"), "{error}");
    assert_eq!(project.queries().unwrap().len(), 1);
}

// The palette reads the start of a query and is not stopped by the ones it can not read.
// GIVEN a query of 100 KB, one that was deleted, and one in another encoding
// WHEN their texts are read for the palette
// THEN the first is cut at 64 KB, the second has no text, and the third keeps its readable part
#[test]
fn reads_the_start_of_every_query() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    fs::write(path("long.sql"), "x".repeat(100 * 1024)).unwrap();
    fs::write(path("latin.sql"), b"select 'caf\xe9'").unwrap();

    let texts = query_texts(&[path("long.sql"), path("gone.sql"), path("latin.sql")]);

    assert_eq!(texts[0].as_ref().unwrap().len(), 64 * 1024);
    assert_eq!(texts[1], None);
    assert!(texts[2].as_ref().unwrap().starts_with("select 'caf"));
}

// A folder full of long queries does not fill the memory.
// GIVEN 70 queries of 64 KB each
// WHEN their texts are read for the palette
// THEN 4 MB of them are read, and the rest have no text
#[test]
fn reads_no_more_than_the_palette_may_hold() {
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<PathBuf> = (0..70)
        .map(|number| dir.path().join(format!("{number}.sql")))
        .collect();
    for path in &paths {
        fs::write(path, "x".repeat(64 * 1024)).unwrap();
    }

    let texts = query_texts(&paths);

    assert_eq!(texts.iter().flatten().count(), 64);
    assert_eq!(texts[64], None);
}

// A save replaces only what it knows.
// GIVEN a file that says "theirs", and a tab that read "before"
// WHEN the tab saves "mine", and then saves it again with the user's consent to lose "theirs"
// THEN the first save tells what is there and leaves the folder as it was, and the second writes
#[test]
fn a_save_tells_what_it_would_replace() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.sql");
    fs::write(&path, "theirs").unwrap();

    let found = save_query(&path, "mine", "before", None).unwrap();
    assert_eq!(found, Some(OnDisk::Text("theirs".into())));
    assert_eq!(fs::read_to_string(&path).unwrap(), "theirs");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

    let found = save_query(&path, "mine", "before", found.as_ref()).unwrap();
    assert_eq!(found, None);
    assert_eq!(fs::read_to_string(&path).unwrap(), "mine");
}

// A slow write does not bring an old text back.
// GIVEN a file with two writes on their way
// WHEN the newer one lands first
// THEN the file keeps its text
#[test]
fn a_late_write_loses_to_a_newer_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scratchpad.sql");
    let file = NewestFile::new(path.clone());

    assert!(file.clone().write(2, "newer").unwrap());
    assert!(!file.write(1, "older").unwrap());

    assert_eq!(fs::read_to_string(&path).unwrap(), "newer");
}

// Consent to lose one unreadable file does not cover the next one.
// GIVEN a Latin-1 file the user agreed to lose
// WHEN another one of the same size and time takes its place before the save
// THEN the save tells about it and leaves it alone
#[test]
fn consent_covers_one_unreadable_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.sql");
    fs::write(&path, b"caf\xe9").unwrap();
    let time = fs::metadata(&path).unwrap().modified().unwrap();
    let agreed = save_query(&path, "mine", "before", None).unwrap();

    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&path, b"th\xe9s").unwrap();
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(time).unwrap();
    let found = save_query(&path, "mine", "before", agreed.as_ref()).unwrap();

    assert!(matches!(found, Some(OnDisk::Unreadable { .. })));
    assert_eq!(fs::read(&path).unwrap(), b"th\xe9s");
}

// A password of a connection that is gone is still told from the others.
// GIVEN the account of a connection with a database, of one without, one of another form, and one
// whose database has a space in its name
// WHEN each is described
// THEN the first two have a name and details, and the others have none
#[test]
fn describes_an_account() {
    let mut connection = shop();
    assert_eq!(
        described(&connection.keyring_account(None)),
        Some((
            "shop".to_string(),
            "production postgres ann@db.acme.dev:5432/shop TLS verified".to_string()
        ))
    );

    let Target::Postgres(server) = &mut connection.target else {
        panic!("shop is on PostgreSQL");
    };
    server.database = None;
    assert_eq!(
        described(&connection.keyring_account(None)),
        Some((
            "db.acme.dev".to_string(),
            "production postgres ann@db.acme.dev:5432 TLS verified".to_string()
        ))
    );
    assert_eq!(described("sqlite local \"/a b.db\""), None);

    let Target::Postgres(server) = &mut connection.target else {
        panic!("shop is on PostgreSQL");
    };
    server.database = Some("shop prod".to_string());
    assert_eq!(described(&connection.keyring_account(None)), None);
}

// Ctrl+S pressed twice is no change by another program.
// GIVEN a query file that an earlier save has just written
// WHEN the same text is saved again by a tab that still knows the text before it
// THEN nothing is asked, and the file has the text
#[test]
fn the_same_text_is_saved_twice() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.sql");
    fs::write(&path, "before").unwrap();

    for _ in 0..2 {
        assert!(save_query(&path, "mine", "before", None).unwrap().is_none());
    }

    assert_eq!(fs::read_to_string(&path).unwrap(), "mine");
}

// A file on a server keeps its path, whatever the folders of this computer are.
// GIVEN connections to files behind an SSH host, one of them at a path inside the project
// WHEN they are saved and the project is opened again
// THEN each path is as it was, and in the file as it was typed
#[test]
fn a_file_on_a_server_keeps_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let inside = dir.path().join("till.db");
    let mut project = Project::open(dir.path()).unwrap();

    for path in [
        Path::new("/srv/it's a \"shop\".db"),
        Path::new("~/till.db"),
        &inside,
    ] {
        let connection = Connection {
            target: Target::Sqlite(path.into()),
            ssh: Some(Ssh::new("gate", None, None, SignIn::Agent).unwrap()),
            ..shop()
        };
        project.save_connection(connection.clone()).unwrap();

        let reopened = Project::open(dir.path()).unwrap();
        assert_eq!(reopened.connections(), [connection]);
    }
    let text = fs::read_to_string(dir.path().join("unidb.toml")).unwrap();
    assert!(text.contains(inside.to_str().unwrap()), "{text}");
}

// A path on a server has no folder to start from.
// GIVEN a project file with a relative path behind an SSH host
// WHEN the project is opened
// THEN it fails and says how such a path starts
#[test]
fn refuses_a_relative_path_on_a_server() {
    for path in ["till.db", "../till.db", "~", "~ann/till.db", ""] {
        let dir = tempfile::tempdir().unwrap();
        let file = format!(
            "[[connections]]\nid = \"till\"\nname = \"till\"\nengine = \"sqlite\"\n\
             path = \"{path}\"\nssh_host = \"gate\"\n"
        );
        fs::write(dir.path().join("unidb.toml"), file).unwrap();

        let error = Project::open(dir.path()).err().expect(path);
        assert!(
            format!("{error:#}").contains("starts with / or ~/"),
            "{error:#}"
        );
    }
}
