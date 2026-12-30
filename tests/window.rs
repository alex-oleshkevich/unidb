use std::fs;
use std::io::Read as _;
use std::net::TcpListener;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, ClipboardItem, ElementId, TestAppContext, Window, px,
    size,
};
use tempfile::TempDir;
use tokio::runtime::Runtime;
use unidb::app::{self, Opened, OpenedProject};
use unidb::local::Local;
use unidb::project::Project;

const PATIENCE: Duration = Duration::from_secs(10);
const KEY_FILE: &str = r#"
[[connections]]
id = "shop"
name = "shop"
engine = "postgres"
host = "127.0.0.1"
port = 1
user = "ann"
tls = "unverified"
cert = "ann.pem"
key = "ann.key"
"#;

struct Opening {
    window: AnyWindowHandle,
    root: TempDir,
    _data: TempDir,
    _runtime: Runtime,
}

fn open(file: &str, cx: &mut TestAppContext) -> Opening {
    cx.executor().allow_parking();
    let runtime = Runtime::new().unwrap();
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    if !file.is_empty() {
        fs::write(root.path().join("unidb.toml"), file).unwrap();
    }
    let local = Local::at(data.path());
    let known = local.opened(root.path()).unwrap();
    let project = Project::open(root.path()).unwrap();
    let opened = Opened {
        name: "test".into(),
        connections: project.connections().to_vec(),
        queries: Vec::new(),
        password: None,
        scratchpad: local.scratchpad(&known.project_id),
        project: Some(OpenedProject {
            state: local.read().unwrap(),
            project,
            known,
            local,
        }),
    };

    let handle = runtime.handle().clone();
    cx.update(|cx| {
        app::init(handle, cx);
        app::open(opened, cx);
    });
    cx.run_until_parked();

    Opening {
        window: cx.windows()[0],
        root,
        _data: data,
        _runtime: runtime,
    }
}

impl Opening {
    fn with<T>(&self, cx: &mut TestAppContext, act: impl FnOnce(&mut Window, &mut App) -> T) -> T {
        cx.run_until_parked();
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            act(window, cx)
        })
        .unwrap()
    }

    fn check(&self, cx: &mut TestAppContext) -> String {
        self.with(cx, |window, _| {
            window.find("check").label().unwrap_or_default().to_string()
        })
    }

    // Connecting runs on real threads, which the test clock does not wait for
    fn wait_for_check(&self, text: &str, cx: &mut TestAppContext) {
        let started = Instant::now();
        loop {
            let check = self.check(cx);
            if check.contains(text) {
                return;
            }
            assert!(started.elapsed() < PATIENCE, "{check:?} is not {text:?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn value(&self, label: &str, cx: &mut TestAppContext) -> String {
        self.with(cx, |window, _| {
            let input = window.find_by_label(label);
            input.value().unwrap_or_default().to_string()
        })
    }

    fn type_into(&self, label: &str, text: &str, cx: &mut TestAppContext) {
        self.with(cx, |window, cx| {
            // Every input has the same last name, so the one around it tells them apart
            let path: Vec<ElementId> = window.find_by_label(label).path().to_vec();
            let [.., input, _, state] = &path[..] else {
                panic!("{path:?}");
            };
            window.within(input.clone()).click(state.clone(), cx);
            window.input(text, cx);
        });
    }

    fn paste(&self, address: &str, cx: &mut TestAppContext) {
        cx.write_to_clipboard(ClipboardItem::new_string(address.to_string()));
        self.with(cx, |window, cx| window.press("secondary-v", cx));
    }
}

fn sqlite_address(root: &Path) -> String {
    let file = root.join("till.db");
    // An empty file is an empty database
    fs::write(&file, "").unwrap();
    format!("sqlite://{}", file.display())
}

// A password being typed never lands in a tab that opens behind the dialog.
// GIVEN a dialog that waits for a password
// WHEN a query opens behind it and the user types on
// THEN the password field still has the focus
// AND closing the dialog gives the focus to the query
#[gpui_kit::test]
fn a_dialog_keeps_the_focus(cx: &mut TestAppContext) {
    let opening = open(KEY_FILE, cx);
    let is_focused = |cx: &mut TestAppContext| {
        opening.with(cx, |window, _| {
            window.find_by_label("Password").focused() == Some(true)
        })
    };
    assert!(is_focused(cx));

    opening.with(cx, |window, cx| {
        window.press("secondary-t", cx);
        window.input("typed", cx);
    });

    assert!(is_focused(cx));
    opening.with(cx, |window, cx| window.press("escape", cx));
    opening.with(cx, |window, cx| {
        assert!(window.try_find_by_label("Password").is_none());
        window.input("select", cx);
    });
    opening.with(cx, |window, cx| window.press("secondary-w", cx));
    // Only a query with text in it asks before it closes
    opening.with(cx, |window, _| assert!(window.has_active_prompt()));
}

// A long project file can not push a row out of sight and have it approved unseen.
// GIVEN a small window and a connection whose host, user and key path are very long
// WHEN the user presses Enter in the approval dialog
// THEN nothing is approved yet and the dialog stays
#[gpui_kit::test]
fn hidden_rows_are_shown_before_they_are_approved(cx: &mut TestAppContext) {
    let long = "long/".repeat(500);
    let file = KEY_FILE
        .replace("ann.pem", &format!("{long}ann.pem"))
        .replace("ann.key", &format!("{long}ann.key"))
        .replace("127.0.0.1", &long)
        .replace("\"ann\"", &format!("{long:?}"));
    let opening = open(&file, cx);
    cx.simulate_window_resize(opening.window, size(px(800.), px(500.)));

    opening.with(cx, |window, cx| window.press("enter", cx));

    opening.with(cx, |window, _| {
        assert!(window.try_find_by_label("Password").is_some());
    });
}

// "It works" is said about the values on screen and about nothing else.
// GIVEN a SQLite file that was tested
// WHEN one letter of its path changes
// THEN the answer is gone
#[gpui_kit::test]
fn an_edit_takes_the_answer_back(cx: &mut TestAppContext) {
    let opening = open("", cx);
    opening.with(cx, |window, cx| window.click("new-connection", cx));
    opening.paste(&sqlite_address(opening.root.path()), cx);
    opening.with(cx, |window, cx| window.click("test", cx));
    opening.wait_for_check("SQLite", cx);

    opening.type_into("File", "x", cx);

    assert_eq!(opening.check(cx), "");
}

// A test that is still running does not answer for values typed after it began.
// GIVEN a server that accepts and says nothing, and a test of it
// WHEN the password is edited
// THEN the connection is closed at once and no answer appears
#[gpui_kit::test]
fn an_edit_stops_a_running_test(cx: &mut TestAppContext) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accepted, wait_accepted) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        accepted.send(()).unwrap();
        // Ends when the client gives up
        let _ = stream.read_to_end(&mut Vec::new());
    });
    let opening = open("", cx);
    opening.with(cx, |window, cx| window.click("new-connection", cx));
    let user = ["ann", "typed"].join(":");
    opening.paste(&format!("postgres://{user}@127.0.0.1:{port}/shop"), cx);
    opening.with(cx, |window, cx| window.click("test", cx));
    let started = Instant::now();
    while wait_accepted.try_recv().is_err() {
        assert!(started.elapsed() < PATIENCE, "the test never connected");
        assert_eq!(opening.check(cx), "Connecting…");
        thread::sleep(Duration::from_millis(10));
    }

    opening.type_into("Password", "x", cx);
    assert_eq!(opening.check(cx), "");

    let edited = Instant::now();
    server.join().unwrap();
    assert!(edited.elapsed() < Duration::from_secs(5));
    assert_eq!(opening.check(cx), "");
}

// Certificates named for one server are not shown to the next one.
// GIVEN a new form with an address that names a CA, a certificate and a key
// WHEN an address of another server without them is pasted
// THEN the three fields are empty and the server is verified by the system
#[gpui_kit::test]
fn a_second_address_brings_no_certificates_of_the_first(cx: &mut TestAppContext) {
    let opening = open("", cx);
    opening.with(cx, |window, cx| window.click("new-connection", cx));
    let files = "sslrootcert=/tmp/ca.pem&sslcert=/tmp/ann.pem&sslkey=/tmp/ann.key";
    opening.paste(&format!("postgres://ann@db.acme.dev/shop?{files}"), cx);
    assert_eq!(opening.value("Client key", cx), "/tmp/ann.key");

    opening.paste("postgres://ann@db.beta.dev/shop", cx);

    assert_eq!(opening.value("Host", cx), "db.beta.dev");
    for label in ["CA file", "Client cert", "Client key"] {
        assert_eq!(opening.value(label, cx), "", "{label}");
    }
}
