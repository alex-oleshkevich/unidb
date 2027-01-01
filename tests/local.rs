use std::fs;
use std::path::PathBuf;

use unidb::db::{Access, CertFile, ClientCert, Server, Target, Tls};
use unidb::layout::{Layout, SavedQuery, SavedTab};
use unidb::local::{AlreadyOpen, Approval, Claim, Local, State};
use unidb::project::{Connection, ConnectionKind};

fn connection(path: &str) -> Connection {
    Connection {
        connection_id: "till".into(),
        name: "till".into(),
        kind: ConnectionKind::Local,
        target: Target::Sqlite(PathBuf::from(path)),
        ssh: None,
    }
}

#[test]
fn keeps_a_project_id_and_puts_the_last_one_first() {
    let dir = tempfile::tempdir().unwrap();
    let local = Local::at(dir.path());

    let shop = local.opened("/work/shop".as_ref()).unwrap();
    local.opened("/work/clinic".as_ref()).unwrap();
    let again = local.opened("/work/shop".as_ref()).unwrap();

    assert_eq!(shop, again);
    let roots: Vec<_> = local
        .read()
        .unwrap()
        .projects
        .into_iter()
        .map(|known| known.root)
        .collect();
    assert_eq!(roots, ["/work/shop", "/work/clinic"].map(PathBuf::from));
}

#[test]
fn an_approval_ends_when_the_target_changes() {
    let dir = tempfile::tempdir().unwrap();
    let local = Local::at(dir.path());
    local
        .update(|state| {
            let approval = Approval::new(&connection("/a.db"), Access::Write);
            state.approve("shop", "till", approval);
        })
        .unwrap();

    let state = local.read().unwrap();
    let approval = state.approval("shop", "till").unwrap();
    assert!(approval.covers(&connection("/a.db")));
    assert_eq!(state.access("shop", &connection("/a.db")), Access::Write);
    assert!(!approval.covers(&connection("/b.db")));
    assert_eq!(state.access("shop", &connection("/b.db")), Access::ReadOnly);
    assert!(state.approval("clinic", "till").is_none());
}

// A project file can not give itself the right to write.
// GIVEN a connection that calls itself local, never approved on this computer
// WHEN its access is asked for
// THEN it is read-only
#[test]
fn an_unknown_connection_is_read_only() {
    let access = State::default().access("shop", &connection("/a.db"));

    assert_eq!(access, Access::ReadOnly);
}

// A project file can not make the program sign in with a key the user has not approved here.
// GIVEN a connection from a project file that names a client certificate and a key
// WHEN it was never approved, then approved, then points at another key
// THEN it needs approval, needs none, and needs it again
// AND a connection without a key needs none the first time
#[test]
fn a_key_file_needs_approval_first() {
    let mut signed = connection("");
    let server = |key: &str| {
        Target::Postgres(Server {
            host: "db.acme.dev".into(),
            port: 5432,
            user: "ann".into(),
            database: None,
            tls: Tls::Verified { ca: None },
            client_cert: Some(ClientCert {
                cert: CertFile::new(PathBuf::from("ann.pem")),
                key: PathBuf::from(key),
            }),
        })
    };
    signed.target = server("ann.key");
    assert!(Approval::is_needed(None, &signed));

    let approval = Approval::new(&signed, Access::ReadOnly);
    assert!(!Approval::is_needed(Some(&approval), &signed));
    signed.target = server("/home/ann/.ssh/id_ed25519");
    assert!(Approval::is_needed(Some(&approval), &signed));

    assert!(!Approval::is_needed(None, &connection("/a.db")));
}

#[test]
fn loses_nothing_when_two_windows_write() {
    let dir = tempfile::tempdir().unwrap();
    let threads: Vec<_> = (0..8)
        .map(|index| {
            let local = Local::at(dir.path());
            std::thread::spawn(move || {
                local.opened(format!("/work/{index}").as_ref()).unwrap();
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }

    assert_eq!(Local::at(dir.path()).read().unwrap().projects.len(), 8);
}

#[test]
fn names_new_projects_apart() {
    let dir = tempfile::tempdir().unwrap();
    let local = Local::at(dir.path());

    let first = local.new_project().unwrap();
    let second = local.new_project().unwrap();

    assert!(first.ends_with("untitled"));
    assert!(second.ends_with("untitled 2"));
}

// Starting empty does not leave one more folder behind every time.
// GIVEN an untitled project that was opened and left as it was
// WHEN the program starts empty again
// THEN it is the same project
// AND it is another one while a window has the first, and once the first has a file, a text in its
// scratchpad or a tab
#[test]
fn starts_empty_in_an_unused_project() {
    let dir = tempfile::tempdir().unwrap();
    let local = Local::at(dir.path());
    let start = || local.opened(&local.empty_project().unwrap().canonicalize().unwrap());
    let first = start().unwrap();
    assert_eq!(start().unwrap(), first);

    let scratchpad = local.scratchpad(&first.project_id);
    let claim = Claim::new(&scratchpad).unwrap();
    let second = start().unwrap();
    assert_ne!(second, first);
    drop(claim);

    let layout = Layout {
        tabs: vec![SavedTab::Query(SavedQuery::default())],
        ..Layout::default()
    };
    local.layout(&first.project_id).write(1, &layout).unwrap();
    fs::write(local.scratchpad(&second.project_id), "select 1").unwrap();
    let third = start().unwrap();
    assert!(third != first && third != second);

    fs::write(third.root.join("unidb.toml"), "").unwrap();
    assert!(![first, second, third].contains(&start().unwrap()));
}

// Two windows never write one scratchpad.
// GIVEN a scratchpad that one window has
// WHEN another window asks for it, and asks again after the first one is gone
// THEN it is refused as already open, and then it is given
#[test]
fn a_scratchpad_has_one_window() {
    let dir = tempfile::tempdir().unwrap();
    let scratchpad = Local::at(dir.path()).scratchpad("shop");

    let first = Claim::new(&scratchpad).unwrap();
    let refused = Claim::new(&scratchpad).err().unwrap();
    assert!(refused.is::<AlreadyOpen>(), "{refused:#}");

    drop(first);
    assert!(Claim::new(&scratchpad).is_ok());
}

// The id of a project names its scratchpad, so it is never forgotten.
// GIVEN a project, and 60 others opened after it
// WHEN it is opened again
// THEN it has the same id
#[test]
fn a_project_keeps_its_id_after_many_others() {
    let dir = tempfile::tempdir().unwrap();
    let local = Local::at(dir.path());
    let shop = local.opened("/work/shop".as_ref()).unwrap();
    for number in 0..60 {
        local.opened(format!("/work/{number}").as_ref()).unwrap();
    }

    assert_eq!(local.opened("/work/shop".as_ref()).unwrap(), shop);
}

// A project first opened through a link keeps its scratchpad under its real path.
// GIVEN a project known by a link to its folder
// WHEN it is opened by the folder itself
// THEN it has the same id, and is known by the folder
#[test]
fn a_link_and_its_folder_are_one_project() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let (folder, link) = (base.join("shop"), base.join("link"));
    std::fs::create_dir(&folder).unwrap();
    std::os::unix::fs::symlink(&folder, &link).unwrap();
    let local = Local::at(base.join("data"));

    let by_link = local.opened(&link).unwrap();
    let by_folder = local.opened(&folder).unwrap();

    assert_eq!(by_link.project_id, by_folder.project_id);
    assert_eq!(by_folder.root, folder);
    assert_eq!(local.read().unwrap().projects.len(), 1);
}

// A state file grown by mistake does not fill the memory.
// GIVEN a local.json of 17 MB
// WHEN it is read, and when a project is opened
// THEN both are refused with the cap in the message, and the file is as it was
#[test]
fn refuses_a_state_file_over_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("local.json");
    let size = 17 * 1024 * 1024;
    fs::write(&path, " ".repeat(size)).unwrap();
    let local = Local::at(dir.path());

    for error in [
        local.read().unwrap_err(),
        local.opened("/work/shop".as_ref()).unwrap_err(),
    ] {
        let error = format!("{error:#}");
        assert!(error.contains("larger than 16 MB"), "{error}");
    }
    assert_eq!(fs::metadata(&path).unwrap().len(), size as u64);
}

// What the program writes, it can read again.
// GIVEN a local.json with one project
// WHEN a change would make it larger than 16 MB
// THEN the change is refused with the cap in the message, and the project is still there
#[test]
fn writes_no_state_file_over_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let local = Local::at(dir.path());
    local.opened("/work/shop".as_ref()).unwrap();

    let huge = "x".repeat(17 * 1024 * 1024);
    let saved = local.update(|state| state.keys.insert("quit".into(), huge.into()));

    let error = format!("{:#}", saved.unwrap_err());
    assert!(error.contains("larger than 16 MB"), "{error}");
    assert_eq!(local.read().unwrap().projects.len(), 1);
}
