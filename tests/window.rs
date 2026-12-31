use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use gpui_kit::component::Theme;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, ClipboardItem, ElementId, InputEvent as _, Modifiers,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, TestAppContext,
    Window, point, px, size,
};
use secrecy::ExposeSecret as _;
use tempfile::TempDir;
use tokio::runtime::Runtime;
use unidb::app::{self, CloseWindow, Opened, OpenedProject, ShowValue, updates};
use unidb::db::{Access, Password};
use unidb::layout::SavedTab;
use unidb::local::{Approval, Claim, Local};
use unidb::project::{ConnectionKind, Project};
use unidb::secrets::{Keyring, SecretError};
use unidb::settings::{Setting, Value};

const PATIENCE: Duration = Duration::from_secs(10);
const SQLITE_FILE: &str = r#"
[[connections]]
id = "till"
name = "till"
engine = "sqlite"
path = "till.db"
"#;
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

struct Opening {
    window: AnyWindowHandle,
    root: TempDir,
    keyring: Arc<Memory>,
    data: TempDir,
    _runtime: Runtime,
}

fn open(file: &str, cx: &mut TestAppContext) -> Opening {
    open_queries(file, &[], cx)
}

fn open_queries(file: &str, queries: &[(&str, &str)], cx: &mut TestAppContext) -> Opening {
    let runtime = Runtime::new().unwrap();
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    if !file.is_empty() {
        fs::write(root.path().join("unidb.toml"), file).unwrap();
    }
    fs::create_dir(root.path().join("queries")).unwrap();
    for (name, text) in queries {
        fs::write(root.path().join("queries").join(name), text).unwrap();
    }
    let opened = opened_at(root.path(), data.path());

    show(opened, root, data, runtime, cx)
}

fn opened_at(root: &Path, data: &Path) -> Opened {
    let local = Local::at(data);
    let known = local.opened(root).unwrap();
    let project = Project::open(root).unwrap();
    Opened {
        name: "test".into(),
        connections: project.connections().to_vec(),
        queries: project.queries().unwrap(),
        password: None,
        scratchpad: local.scratchpad(&known.project_id),
        project: Some(OpenedProject {
            state: local.read().unwrap(),
            project,
            known,
            local,
        }),
        layout: None,
    }
}

fn show(
    mut opened: Opened,
    root: TempDir,
    data: TempDir,
    runtime: Runtime,
    cx: &mut TestAppContext,
) -> Opening {
    cx.executor().allow_parking();
    let keyring = Arc::new(Memory::default());
    let shared = app::Runtime {
        tokio: runtime.handle().clone(),
        keyring: keyring.clone(),
    };
    cx.update(|cx| {
        app::init(shared, cx);
        let claim = opened.claim().unwrap();
        app::open(opened, claim, cx);
    });
    cx.run_until_parked();

    Opening {
        window: cx.windows()[0],
        root,
        keyring,
        data,
        _runtime: runtime,
    }
}

fn wait_until(what: &str, mut is_done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !is_done() {
        assert!(started.elapsed() < PATIENCE, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

struct SettingsView(AnyWindowHandle);

impl SettingsView {
    fn with<T>(&self, cx: &mut TestAppContext, act: impl FnOnce(&mut Window, &mut App) -> T) -> T {
        cx.run_until_parked();
        cx.update_window(self.0, |_, window, cx| {
            window.render_frame(cx);
            act(window, cx)
        })
        .unwrap()
    }

    fn click(&self, id: impl Into<ElementId>, cx: &mut TestAppContext) {
        self.with(cx, |window, cx| window.click(id, cx));
        cx.run_until_parked();
    }
}

impl Opening {
    fn settings(&self, cx: &mut TestAppContext) -> SettingsView {
        self.press("secondary-,", cx);
        cx.run_until_parked();
        let window = cx.windows().into_iter().find(|it| *it != self.window);

        SettingsView(window.unwrap())
    }

    fn with<T>(&self, cx: &mut TestAppContext, act: impl FnOnce(&mut Window, &mut App) -> T) -> T {
        cx.run_until_parked();
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            act(window, cx)
        })
        .unwrap()
    }

    fn sees(&self, label: &str, cx: &mut TestAppContext) -> bool {
        self.with(cx, |window, _| !window.find_all_by_label(label).is_empty())
    }

    fn is_online(&self, cx: &mut TestAppContext) -> bool {
        !self.sees("Reconnect", cx) && !self.sees("Connecting…", cx)
    }

    fn lists(&self, label: &str, cx: &mut TestAppContext) -> bool {
        self.with(cx, |window, _| {
            let palette = window.within("palette");
            !palette.find_all_by_label(label).is_empty()
        })
    }

    // The program ends and starts again with the same folders
    fn restart(&mut self, cx: &mut TestAppContext) {
        self.restart_after(cx, |_| {});
    }

    fn restart_after(&mut self, cx: &mut TestAppContext, change: impl FnOnce(&Path)) {
        self.with(cx, |window, cx| {
            window.dispatch_action(Box::new(CloseWindow), cx);
        });
        cx.run_until_parked();
        assert!(cx.windows().is_empty(), "the window asks something");

        change(self.root.path());
        let mut opened = opened_at(self.root.path(), self.data.path());
        cx.update(|cx| {
            let claim = opened.claim().unwrap();
            app::open(opened, claim, cx);
        });
        cx.run_until_parked();
        self.window = cx.windows()[0];
    }

    // Leaves the list of Ctrl+P open with the table in it
    fn wait_for_table(&self, name: &str, cx: &mut TestAppContext) {
        // The schema crosses from another thread to the window
        let started = Instant::now();
        loop {
            self.press("secondary-p", cx);
            self.with(cx, |window, cx| window.input(name, cx));
            if self.lists(name, cx) {
                break;
            }
            assert!(started.elapsed() < PATIENCE, "the schema did not load");
            self.press("escape", cx);
            thread::sleep(Duration::from_millis(20));
        }
    }

    // Another project in a window of its own
    fn open_other(&self, cx: &mut TestAppContext) -> TempDir {
        let other = tempfile::tempdir().unwrap();
        fs::create_dir(other.path().join("queries")).unwrap();
        fs::write(other.path().join("unidb.toml"), SQLITE_FILE).unwrap();
        let mut second = opened_at(other.path(), self.data.path());
        cx.update(|cx| {
            let claim = second.claim().unwrap();
            app::open(second, claim, cx);
        });

        other
    }

    // The program starts again, and the connection leads to another file
    fn move_file(&mut self, cx: &mut TestAppContext) {
        self.restart_after(cx, |root| {
            let file = SQLITE_FILE.replace("till.db", "other.db");
            fs::write(root.join("unidb.toml"), file).unwrap();
        });
    }

    fn filter(&self, condition: &str, cx: &mut TestAppContext) {
        self.type_filter(condition, cx);
        self.press("enter", cx);
    }

    fn type_filter(&self, condition: &str, cx: &mut TestAppContext) {
        self.with(cx, |window, cx| {
            let field = window.find_by_label("WHERE").bounds().center();
            click_at(window, field, MouseButton::Left, cx);
        });
        self.press("secondary-a", cx);
        self.paste(condition, cx);
    }

    // What the open table would send after a restart
    fn saved_filter(&self, cx: &mut TestAppContext) -> String {
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        let local = Local::at(self.data.path());
        let known = local.opened(self.root.path()).unwrap();
        let layout = local
            .layout(&known.project_id)
            .read(&local.scratchpad(&known.project_id))
            .unwrap();
        let mut tables = layout.tabs.into_iter().filter_map(|tab| match tab {
            SavedTab::Table(table) => Some(table.filter),
            SavedTab::Query(_) => None,
        });

        tables.next_back().unwrap()
    }

    fn go_to(&self, name: &str, cx: &mut TestAppContext) {
        self.press("secondary-p", cx);
        self.with(cx, |window, cx| window.input(name, cx));
        self.press("enter", cx);
    }

    fn text(&self, cx: &mut TestAppContext) -> Option<String> {
        self.press("secondary-a", cx);
        self.press("secondary-c", cx);
        cx.read_from_clipboard().and_then(|item| item.text())
    }

    fn press(&self, key: &str, cx: &mut TestAppContext) {
        self.with(cx, |window, cx| window.press(key, cx));
    }

    fn is_asked(&self, cx: &mut TestAppContext) -> bool {
        self.with(cx, |window, _| window.has_active_prompt())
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

// The user has allowed writes on the connection before
fn open_writable(cx: &mut TestAppContext) -> Opening {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    fs::write(root.path().join("unidb.toml"), SQLITE_FILE).unwrap();
    fs::create_dir(root.path().join("queries")).unwrap();
    let opened = opened_at(root.path(), data.path());
    let project = opened.project.as_ref().unwrap();
    let approval = Approval::new(&opened.connections[0], Access::Write);
    project
        .local
        .update(|state| state.approve(&project.known.project_id, "till", approval))
        .unwrap();
    let opened = opened_at(root.path(), data.path());

    show(opened, root, data, Runtime::new().unwrap(), cx)
}

// The table "items" in a tab; the project has the query "a.sql"
fn open_table(cx: &mut TestAppContext) -> Opening {
    let opening = open_queries(SQLITE_FILE, &[("a.sql", "select 1")], cx);
    for file in ["till.db", "other.db"] {
        rusqlite::Connection::open(opening.root.path().join(file))
            .unwrap()
            .execute_batch("create table items (id integer)")
            .unwrap();
    }
    opening.with(cx, |window, cx| window.click("refresh", cx));
    opening.wait_for_table("items", cx);
    opening.press("enter", cx);

    opening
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

// A database opened by its address, whose server refuses the password once it is told to
fn open_refused(cx: &mut TestAppContext) -> (Opening, impl FnOnce() + use<>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (refuse, wait_refuse) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        wait_refuse.recv().unwrap();
        let fields = b"SFATAL\0VFATAL\0C28P01\0Mno such password\0\0";
        stream.write_all(b"E").unwrap();
        let length = u32::try_from(fields.len() + 4).unwrap();
        stream.write_all(&length.to_be_bytes()).unwrap();
        stream.write_all(fields).unwrap();
        let _ = stream.read_to_end(&mut Vec::new());
    });
    let data = tempfile::tempdir().unwrap();
    let address = format!("postgres://ann@127.0.0.1:{port}/shop");
    let mut opened = Opened::quick(&address).unwrap();
    opened.password = Some("typed".into());
    opened.scratchpad = data.path().join("scratchpad.sql");
    let root = tempfile::tempdir().unwrap();
    let opening = show(opened, root, data, Runtime::new().unwrap(), cx);

    (opening, move || {
        refuse.send(()).unwrap();
        server.join().unwrap();
    })
}

// A refused login is told even when the palette was open at that moment.
// GIVEN a database opened by its address, and the palette open while the server thinks
// WHEN the server refuses the password
// THEN nothing covers the palette, and the question comes once the palette is closed
// AND after "Escape" it does not come again
#[gpui_kit::test]
fn a_refused_login_waits_for_the_palette(cx: &mut TestAppContext) {
    let (opening, refuse) = open_refused(cx);
    let asks = |cx: &mut TestAppContext| {
        opening.with(cx, |window, _| {
            window.try_find_by_label("Password").is_some()
        })
    };

    opening.with(cx, |window, cx| window.press("secondary-p", cx));
    refuse();
    // The answer crosses from the server's thread to the window
    for _ in 0..30 {
        assert!(!asks(cx));
        thread::sleep(Duration::from_millis(10));
    }
    opening.with(cx, |window, cx| window.press("escape", cx));
    assert!(asks(cx));

    opening.with(cx, |window, cx| window.press("escape", cx));
    assert!(!asks(cx));
}

// A menu left open does not take a password into the SQL.
// GIVEN a database opened by its address, and the menu of its SQL open while the server thinks
// WHEN the server refuses the password, and the user clicks into the question and types
// THEN the menu is gone, and the question has the focus
// AND "Escape" gives the focus back to the SQL, which is still empty
#[gpui_kit::test]
fn a_question_closes_the_menu_behind_it(cx: &mut TestAppContext) {
    let (opening, refuse) = open_refused(cx);
    let sees = |label: &str, cx: &mut TestAppContext| {
        opening.with(cx, |window, _| window.try_find_by_label(label).is_some())
    };
    opening.with(cx, |window, cx| window.press("shift-f10", cx));
    assert!(sees("Select all", cx));

    refuse();
    let started = Instant::now();
    while !sees("Password", cx) {
        assert!(started.elapsed() < PATIENCE);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!sees("Select all", cx));
    opening.type_into("Password", "secret", cx);
    opening.with(cx, |window, _| {
        assert_eq!(window.find_by_label("Password").focused(), Some(true));
    });

    opening.with(cx, |window, cx| window.press("escape", cx));
    assert!(!sees("Password", cx));
    opening.with(cx, |window, cx| {
        window.input("select", cx);
        window.press("secondary-a", cx);
        window.press("secondary-c", cx);
    });
    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some("select"));
}

// A long project file can not push a row out of sight and have it approved unseen.
// GIVEN a small window and a connection whose host, user and key path are very long
// WHEN the user presses Enter in the approval dialog again and again
// THEN each press shows the next page, and only the one after the last page approves
#[gpui_kit::test]
fn hidden_rows_are_shown_before_they_are_approved(cx: &mut TestAppContext) {
    let long = "long/".repeat(500);
    let file = KEY_FILE
        .replace("ann.pem", &format!("{long}ann.pem"))
        .replace("ann.key", &format!("{long}ann.key"))
        .replace("127.0.0.1", &long)
        .replace("\"ann\"", &format!("{long:?}"));
    let opening = open(&file, cx);
    cx.simulate_window_resize(opening.window, size(px(800.), px(340.)));

    let mut presses = 0;
    while opening.with(cx, |window, _| {
        window.try_find_by_label("Password").is_some()
    }) {
        opening.with(cx, |window, cx| window.press("enter", cx));
        presses += 1;
        assert!(presses < 20);
    }

    assert!(presses > 2, "{presses}");
}

fn click(window: &mut Window, y: f32, button: MouseButton, cx: &mut App) {
    click_at(window, point(px(70.), px(y)), button, cx);
}

fn click_at(window: &mut Window, position: Point<Pixels>, button: MouseButton, cx: &mut App) {
    let moved = MouseMoveEvent {
        position,
        ..Default::default()
    };
    window.dispatch_event(moved.to_platform_input(), cx);
    window.render_frame(cx);
    let down = MouseDownEvent {
        button,
        position,
        modifiers: Modifiers::default(),
        click_count: 1,
        first_mouse: false,
    };
    window.dispatch_event(down.to_platform_input(), cx);
    let up = MouseUpEvent {
        button,
        position,
        modifiers: Modifiers::default(),
        click_count: 1,
    };
    window.dispatch_event(up.to_platform_input(), cx);
    window.render_frame(cx);
}

// A password goes to the connection the dialog showed, and to no other.
// GIVEN three connections, and the first one being removed while the keyring takes its time
// WHEN the dialog of the second one opens, the first one disappears, and the user approves
// THEN the password is stored for the second one alone
#[gpui_kit::test]
fn approves_the_connection_that_was_shown(cx: &mut TestAppContext) {
    let plain = |name: &str, port: u16| {
        format!(
            "[[connections]]
id = {name:?}
name = {name:?}
engine = \"postgres\"
host = \"127.0.0.1\"
port = {port}
user = \"ann\"
tls = \"off\"
"
        )
    };
    let file = format!("{}{KEY_FILE}{}", plain("first", 2), plain("third", 3));
    let opening = open(&file, cx);
    let frame = |cx: &mut TestAppContext, act: &dyn Fn(&mut Window, &mut App)| {
        cx.update_window(opening.window, |_, window, cx| {
            window.render_frame(cx);
            act(window, cx);
        })
        .unwrap();
    };

    opening.with(cx, |window, cx| click(window, 79., MouseButton::Right, cx));
    opening.with(cx, |window, cx| window.press("up", cx));
    opening.with(cx, |window, cx| window.press("enter", cx));
    opening.with(cx, |window, _| assert!(window.has_active_prompt()));
    // No waiting from here on, so the removal can not finish before the dialog opens
    frame(cx, &|window, cx| window.press("enter", cx));
    frame(cx, &|window, cx| click(window, 105., MouseButton::Left, cx));
    frame(cx, &|window, _| {
        window.find_by_label("Password");
    });
    assert_eq!(
        Project::open(opening.root.path())
            .unwrap()
            .connections()
            .len(),
        3
    );
    cx.run_until_parked();
    assert_eq!(
        Project::open(opening.root.path())
            .unwrap()
            .connections()
            .len(),
        2
    );
    opening.with(cx, |window, cx| window.input("typed", cx));
    opening.with(cx, |window, cx| window.press("enter", cx));
    cx.run_until_parked();

    let stored = opening.keyring.0.lock().unwrap().clone();
    let accounts: Vec<&String> = stored.keys().collect();
    assert_eq!(accounts.len(), 1, "{accounts:?}");
    assert!(accounts[0].contains("\"127.0.0.1\" 1 "), "{accounts:?}");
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

// The query "a.sql" with "select 1", open and changed to "select 12"
fn open_changed_query(cx: &mut TestAppContext) -> (Opening, PathBuf) {
    let opening = open_queries(SQLITE_FILE, &[("a.sql", "select 1")], cx);
    let path = opening.root.path().join("queries").join("a.sql");
    opening.press("secondary-p", cx);
    opening.with(cx, |window, cx| window.input("a.sql", cx));
    opening.press("enter", cx);
    opening.press("secondary-end", cx);
    opening.with(cx, |window, cx| window.input("2", cx));

    (opening, path)
}

// Bytes this program can not read are someone's work too.
// GIVEN a changed query whose file became Latin-1 on disk
// WHEN the user saves it and cancels, and then saves it again and overwrites
// THEN the first answer leaves the file as it is, and the second writes the query
#[gpui_kit::test]
fn asks_before_it_overwrites_what_it_can_not_read(cx: &mut TestAppContext) {
    let (opening, path) = open_changed_query(cx);
    let latin = b"select 'caf\xe9'";
    fs::write(&path, latin).unwrap();

    opening.press("secondary-s", cx);
    assert!(opening.is_asked(cx));
    opening.press("escape", cx);
    assert!(!opening.is_asked(cx));
    assert_eq!(fs::read(&path).unwrap(), latin);

    opening.press("secondary-s", cx);
    opening.press("enter", cx);
    opening.with(cx, |_, _| {});
    assert_eq!(fs::read_to_string(&path).unwrap(), "select 12");
}

// Closing a tab asks about a changed file as Ctrl+S does.
// GIVEN a changed query whose file says "select 3" on disk now
// WHEN the user closes the tab, picks Save, and then Reload
// THEN the file is as it was, and the tab stays with "select 3" in it
// AND after another change, Save and Overwrite on a file changed again write the tab and close it
#[gpui_kit::test]
fn asks_about_a_changed_file_when_a_tab_closes(cx: &mut TestAppContext) {
    let (opening, path) = open_changed_query(cx);
    let copy_all = |cx: &mut TestAppContext| {
        opening.press("secondary-a", cx);
        opening.press("secondary-c", cx);
        cx.read_from_clipboard().and_then(|item| item.text())
    };
    fs::write(&path, "select 3").unwrap();

    opening.press("secondary-w", cx);
    opening.press("enter", cx);
    assert!(opening.is_asked(cx));
    opening.with(cx, |window, cx| {
        window.click(ElementId::from(("prompt-answer", 1usize)), cx);
    });
    assert!(!opening.is_asked(cx));
    assert_eq!(fs::read_to_string(&path).unwrap(), "select 3");
    assert_eq!(copy_all(cx).as_deref(), Some("select 3"));

    opening.with(cx, |window, cx| window.input("select 4", cx));
    fs::write(&path, "select 5").unwrap();
    opening.press("secondary-w", cx);
    opening.press("enter", cx);
    assert!(opening.is_asked(cx));
    assert_eq!(fs::read_to_string(&path).unwrap(), "select 5");
    opening.press("enter", cx);
    opening.with(cx, |_, _| {});
    assert_eq!(fs::read_to_string(&path).unwrap(), "select 4");
    // The keys go to the empty tab behind it
    opening.with(cx, |window, cx| window.input("left", cx));
    assert_eq!(copy_all(cx).as_deref(), Some("left"));
}

// An answer covers only the text the question was about.
// GIVEN a changed query, a Latin-1 file in its place, and the question about it on the screen
// WHEN the file becomes another Latin-1 text, and the user picks Overwrite
// THEN the file is as it was, and the question is there again
#[gpui_kit::test]
fn asks_again_when_the_file_changes_under_the_question(cx: &mut TestAppContext) {
    let (opening, path) = open_changed_query(cx);
    fs::write(&path, b"select 'caf\xe9'").unwrap();
    opening.press("secondary-s", cx);
    assert!(opening.is_asked(cx));

    let newer = b"select 'caf\xe9 au lait'";
    fs::write(&path, newer).unwrap();
    opening.press("enter", cx);

    assert!(opening.is_asked(cx));
    assert_eq!(fs::read(&path).unwrap(), newer);
}

// Reload shows what the file holds at that moment.
// GIVEN a changed query, and the question that its file says "select 3" now
// WHEN the file becomes "select 4", and the user picks Reload
// THEN the tab shows "select 4"
#[gpui_kit::test]
fn reloads_the_newest_text(cx: &mut TestAppContext) {
    let (opening, path) = open_changed_query(cx);
    fs::write(&path, "select 3").unwrap();
    opening.press("secondary-s", cx);

    fs::write(&path, "select 4").unwrap();
    opening.with(cx, |window, cx| {
        window.click(ElementId::from(("prompt-answer", 1usize)), cx);
    });
    opening.press("secondary-a", cx);
    opening.press("secondary-c", cx);

    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some("select 4"));
}

// A closing window takes the scratchpad to the disk first.
// GIVEN a scratchpad with "select 1" typed just now
// WHEN the window closes before the scratchpad saves itself
// THEN its file has "select 1", and nothing is asked
#[gpui_kit::test]
fn a_closing_window_writes_the_scratchpad(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    opening.press("secondary-shift-s", cx);
    opening.with(cx, |window, cx| window.input("select 1", cx));

    opening.with(cx, |window, cx| {
        window.dispatch_action(Box::new(CloseWindow), cx);
    });
    cx.run_until_parked();

    assert!(cx.windows().is_empty());
    let scratchpads = fs::read_dir(opening.data.path().join("scratchpads")).unwrap();
    let texts: Vec<String> = scratchpads
        .map(|file| file.unwrap().path())
        .filter(|path| path.extension().is_some_and(|name| name == "sql"))
        .map(|path| fs::read_to_string(path).unwrap())
        .collect();
    assert_eq!(texts, ["select 1"]);
}

// A closed window lets the next one have the project.
// GIVEN a project open in a window with its scratchpad in a tab
// WHEN another window asks for the scratchpad before and after the first one closes
// THEN it is refused, and then given
#[gpui_kit::test]
fn a_closed_window_gives_the_project_back(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let scratchpads = opening.data.path().join("scratchpads");
    let lock = fs::read_dir(&scratchpads).unwrap().next().unwrap().unwrap();
    let scratchpad = lock.path().with_extension("sql");
    assert!(Claim::new(&scratchpad).is_err());

    opening.with(cx, |window, _| window.remove_window());
    cx.run_until_parked();

    assert!(Claim::new(&scratchpad).is_ok());
}

// Ctrl+P is for tables and queries alone, and Ctrl+K is for everything.
// GIVEN a project with the query "quiet.sql"
// WHEN "qui" is typed after Ctrl+P, and then after Ctrl+K
// THEN the first list has the query and not the command "Quit"
// AND the second one has both
#[gpui_kit::test]
fn only_the_palette_shows_commands(cx: &mut TestAppContext) {
    let opening = open_queries(SQLITE_FILE, &[("quiet.sql", "select 1")], cx);

    opening.press("secondary-p", cx);
    opening.with(cx, |window, cx| window.input("qui", cx));
    assert!(opening.lists("quiet.sql", cx));
    assert!(!opening.lists("Quit", cx));
    opening.press("escape", cx);

    opening.press("secondary-k", cx);
    opening.with(cx, |window, cx| window.input("qui", cx));
    assert!(opening.lists("quiet.sql", cx));
    assert!(opening.lists("Quit", cx));
}

// A query is found by what it says when its name says nothing.
// GIVEN the queries "a.sql" with "FROM" and "shipments" on two lines and "b.sql" without
// WHEN "from ship" is typed after Ctrl+P
// THEN "a.sql" is the only one left
#[gpui_kit::test]
fn finds_a_query_by_its_text(cx: &mut TestAppContext) {
    let queries = [
        ("a.sql", "select *\nFROM\n  shipments"),
        ("b.sql", "select 1"),
    ];
    let opening = open_queries(SQLITE_FILE, &queries, cx);

    opening.press("secondary-p", cx);
    opening.with(cx, |window, cx| window.input("from ship", cx));

    assert!(opening.lists("a.sql", cx));
    assert!(!opening.lists("b.sql", cx));
}

// The scratchpad has its own key.
// GIVEN a project with a connection
// WHEN Ctrl+Shift+S is pressed
// THEN the scratchpad is open
#[gpui_kit::test]
fn a_key_opens_the_scratchpad(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let shown = |cx: &mut TestAppContext| {
        opening.with(cx, |window, _| window.find_all_by_label("Scratchpad").len())
    };
    // The tree may name it too
    let before = shown(cx);

    opening.press("secondary-shift-s", cx);

    assert!(shown(cx) > before);
}

// The lock in the status bar leads to the question that opens it.
// GIVEN a query on a connection that may only read
// WHEN "Read-only" in the status bar is clicked
// THEN the tab asks whether to allow writes
#[gpui_kit::test]
fn the_status_bar_leads_to_allowing_writes(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    assert!(!opening.sees("Allow", cx));

    opening.with(cx, |window, cx| window.click("status-read-only", cx));

    assert!(opening.sees("Allow", cx));
}

// The rows keep their room in a small window.
// GIVEN an 800 px wide window with the tree open
// WHEN the value panel opens
// THEN the tree is hidden, and it comes back when the panel closes
// AND it comes back when the window becomes 1280 px wide with the panel still open
#[gpui_kit::test]
fn the_tree_gives_its_place_to_the_value_panel(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let resize = |width: f32, cx: &mut TestAppContext| {
        cx.simulate_window_resize(opening.window, size(px(width), px(600.)));
    };
    let has_tree =
        |cx: &mut TestAppContext| opening.with(cx, |window, _| window.try_find("filter").is_some());
    resize(800., cx);
    assert!(has_tree(cx));

    opening.press("secondary-alt-b", cx);
    assert!(!has_tree(cx));
    opening.press("secondary-alt-b", cx);
    assert!(has_tree(cx));

    opening.press("secondary-alt-b", cx);
    assert!(!has_tree(cx));
    resize(1280., cx);
    assert!(has_tree(cx));
}

// A tree the user asks for beside the panel is theirs to keep.
// GIVEN an 800 px wide window whose tree is hidden by the value panel
// WHEN Ctrl+B shows the tree, hides it again, and the panel closes
// THEN the tree stays hidden, as the user left it
#[gpui_kit::test]
fn a_tree_closed_by_hand_stays_closed(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let has_tree =
        |cx: &mut TestAppContext| opening.with(cx, |window, _| window.try_find("filter").is_some());
    cx.simulate_window_resize(opening.window, size(px(800.), px(600.)));
    opening.press("secondary-alt-b", cx);

    opening.press("secondary-b", cx);
    assert!(has_tree(cx));
    opening.press("secondary-b", cx);
    opening.press("secondary-alt-b", cx);

    assert!(!has_tree(cx));
}

// Keys still work after the place that had the focus is hidden.
// GIVEN an 800 px wide window with the focus in the filter of the tree
// WHEN Ctrl+Alt+B is pressed, and then once more
// THEN the tree is hidden, and then it is back
#[gpui_kit::test]
fn keys_work_after_the_tree_is_hidden(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let has_tree =
        |cx: &mut TestAppContext| opening.with(cx, |window, _| window.try_find("filter").is_some());
    cx.simulate_window_resize(opening.window, size(px(800.), px(600.)));
    opening.press("secondary-shift-f", cx);

    opening.press("secondary-alt-b", cx);
    assert!(!has_tree(cx));
    opening.press("secondary-alt-b", cx);
    assert!(has_tree(cx));
}

// A closed palette does not give the focus to a tree that is hidden by now.
// GIVEN a 1280 px wide window with the value panel open and the focus in the filter of the tree
// WHEN the palette opens, the window becomes 800 px wide, and Escape closes the palette
// THEN the tree is hidden, and Ctrl+B still shows it
#[gpui_kit::test]
fn the_palette_gives_no_focus_to_a_hidden_tree(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let has_tree =
        |cx: &mut TestAppContext| opening.with(cx, |window, _| window.try_find("filter").is_some());
    cx.simulate_window_resize(opening.window, size(px(1280.), px(800.)));
    opening.press("secondary-alt-b", cx);
    opening.press("secondary-shift-f", cx);

    opening.press("secondary-k", cx);
    cx.simulate_window_resize(opening.window, size(px(800.), px(600.)));
    opening.press("escape", cx);
    assert!(!has_tree(cx));
    opening.press("secondary-b", cx);
    assert!(has_tree(cx));
}

// The palette opens the query it shows, though the list has changed under it.
// GIVEN the queries "a.sql" and "b.sql", and "a.sql" deleted by another program
// WHEN Refresh is clicked, the palette opens before the answer, and "b.sql" is picked after it
// THEN "b.sql" is open
#[gpui_kit::test]
fn the_palette_opens_the_query_it_shows(cx: &mut TestAppContext) {
    let queries = [("a.sql", "select 1"), ("b.sql", "select 2")];
    let opening = open_queries(SQLITE_FILE, &queries, cx);
    let shown = |cx: &mut TestAppContext| {
        opening.with(cx, |window, _| window.find_all_by_label("b.sql").len())
    };
    let before = shown(cx);
    fs::remove_file(opening.root.path().join("queries/a.sql")).unwrap();

    opening.with(cx, |window, cx| {
        window.click("refresh", cx);
        window.press("secondary-p", cx);
    });
    opening.with(cx, |window, cx| window.input("b.sql", cx));
    opening.press("enter", cx);

    assert!(shown(cx) > before);
}

// A database opened by its address has no form to allow writes in, so a query asks.
// GIVEN a production SQLite file opened by its path, with its table "items" in a tab
// WHEN "Read-only" in the status bar is clicked
// THEN a query tab asks whether to allow writes
#[gpui_kit::test]
fn a_table_of_an_address_leads_to_allowing_writes(cx: &mut TestAppContext) {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let path = root.path().join("till.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("create table items (id integer)")
        .unwrap();
    let mut opened = Opened::quick(path.to_str().unwrap()).unwrap();
    opened.connections[0].kind = ConnectionKind::Production;
    opened.scratchpad = data.path().join("scratchpad.sql");
    let opening = show(opened, root, data, Runtime::new().unwrap(), cx);

    opening.wait_for_table("items", cx);
    opening.press("enter", cx);
    assert!(!opening.sees("Allow", cx));

    opening.with(cx, |window, cx| window.click("status-read-only", cx));

    assert!(opening.sees("Allow", cx));
}

// The filter of a hidden tree brings the tree with it.
// GIVEN an 800 px wide window whose tree is hidden by the value panel
// WHEN Ctrl+Shift+F is pressed, and then Ctrl+B
// THEN the tree is shown, and then hidden
#[gpui_kit::test]
fn the_filter_shows_the_tree(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let has_tree =
        |cx: &mut TestAppContext| opening.with(cx, |window, _| window.try_find("filter").is_some());
    cx.simulate_window_resize(opening.window, size(px(800.), px(600.)));
    opening.press("secondary-alt-b", cx);
    assert!(!has_tree(cx));

    opening.press("secondary-shift-f", cx);
    assert!(has_tree(cx));
    opening.press("secondary-b", cx);
    assert!(!has_tree(cx));
}

// Nothing typed is lost between two runs, saved or not.
// GIVEN "a.sql" changed to "select 12", and a new query "select 7" with the caret at its start
// WHEN the program ends without a question and starts again
// THEN the new query is on the screen, and its caret is where it was
// AND "a.sql" has the change, still unsaved, and Ctrl+S writes it
#[gpui_kit::test]
fn a_restart_brings_the_tabs_back(cx: &mut TestAppContext) {
    let (mut opening, path) = open_changed_query(cx);
    opening.press("secondary-t", cx);
    opening.with(cx, |window, cx| window.input("select 7", cx));
    opening.press("home", cx);

    opening.restart(cx);

    opening.with(cx, |window, cx| window.input("-- ", cx));
    assert_eq!(opening.text(cx).as_deref(), Some("-- select 7"));
    opening.go_to("a.sql", cx);
    assert_eq!(opening.text(cx).as_deref(), Some("select 12"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "select 1");
    opening.press("secondary-s", cx);
    opening.with(cx, |_, _| {});
    assert_eq!(fs::read_to_string(&path).unwrap(), "select 12");
}

// A file deleted between two runs leaves its text in the tab.
// GIVEN "a.sql" with "select 1", open and not changed
// WHEN it is deleted while the program does not run
// THEN the tab has "select 1", closing it asks to save, and Save writes the file again and lists it
#[gpui_kit::test]
fn a_lost_file_keeps_its_last_text(cx: &mut TestAppContext) {
    let mut opening = open_queries(SQLITE_FILE, &[("a.sql", "select 1")], cx);
    opening.go_to("a.sql", cx);

    opening.restart_after(cx, |root| {
        fs::remove_file(root.join("queries/a.sql")).unwrap();
    });

    assert_eq!(opening.text(cx).as_deref(), Some("select 1"));
    opening.press("secondary-w", cx);
    assert!(opening.is_asked(cx));
    opening.press("enter", cx);
    opening.with(cx, |_, _| {});
    let path = opening.root.path().join("queries/a.sql");
    assert_eq!(fs::read_to_string(path).unwrap(), "select 1");
    assert!(opening.sees("a.sql", cx));
}

// The layout of the window comes back, and the setting turns all of it off.
// GIVEN a window with "a.sql" open and the tree closed
// WHEN the program starts again, and once more with Restore tabs off
// THEN the tree is closed and the tab is there, and then the window is as new
#[gpui_kit::test]
fn a_setting_turns_the_restore_off(cx: &mut TestAppContext) {
    let mut opening = open_queries(SQLITE_FILE, &[("a.sql", "select 1")], cx);
    opening.go_to("a.sql", cx);
    opening.press("secondary-b", cx);

    opening.restart(cx);
    opening.with(cx, |window, _| assert!(window.try_find("filter").is_none()));
    assert_eq!(opening.text(cx).as_deref(), Some("select 1"));

    opening.settings(cx).click(("restore_tabs", 0usize), cx);
    opening.restart(cx);
    opening.with(cx, |window, _| assert!(window.try_find("filter").is_some()));
    opening.with(cx, |window, cx| window.input("new", cx));
    assert_eq!(opening.text(cx).as_deref(), Some("new"));
}

// A condition of the user is their SQL, and it does not run by itself.
// GIVEN the table "items" open in a tab
// WHEN the program starts again and the schema loads
// THEN the tab waits with "Load rows", also after another tab closes over it
// AND a click on it reads the rows
#[gpui_kit::test]
fn a_table_waits_for_the_user_after_a_restart(cx: &mut TestAppContext) {
    let mut opening = open(SQLITE_FILE, cx);
    rusqlite::Connection::open(opening.root.path().join("till.db"))
        .unwrap()
        .execute_batch("create table items (id integer)")
        .unwrap();
    opening.with(cx, |window, cx| window.click("refresh", cx));
    opening.wait_for_table("items", cx);
    opening.press("enter", cx);

    opening.restart(cx);
    opening.wait_for_table("items", cx);
    opening.press("escape", cx);

    assert!(opening.sees("Load rows", cx));
    // A tab that closes over it does not ask for its rows either
    opening.press("secondary-t", cx);
    opening.press("secondary-w", cx);
    assert!(opening.sees("Load rows", cx));
    opening.with(cx, |window, cx| window.click("again", cx));
    assert!(!opening.sees("Load rows", cx));
}

// The condition the user typed is the one that is sent, not that of the last run.
// GIVEN a table left open with "id = 1", whose connection has another file since
// WHEN "id = 2" is sent from the waiting tab, and the connection is approved
// THEN the rows of "id = 2" are asked for
#[gpui_kit::test]
fn an_approval_sends_what_was_asked_last(cx: &mut TestAppContext) {
    let mut opening = open_table(cx);
    opening.filter("id = 1", cx);
    assert_eq!(opening.saved_filter(cx), "id = 1");

    opening.move_file(cx);
    opening.press("escape", cx);
    opening.filter("id = 2", cx);
    opening.with(cx, |window, cx| window.click("approve", cx));
    opening.wait_for_table("items", cx);
    opening.press("escape", cx);

    assert!(!opening.sees("Load rows", cx));
    assert_eq!(opening.saved_filter(cx), "id = 2");
}

// A refused approval takes the request for the rows back.
// GIVEN a waiting table whose connection has another file since
// WHEN "Load rows" is pressed and the approval cancelled, and a query has the connection approved
// THEN the table goes on waiting, also when the query is closed over it
#[gpui_kit::test]
fn a_cancelled_approval_sends_nothing_later(cx: &mut TestAppContext) {
    let mut opening = open_table(cx);
    opening.move_file(cx);
    opening.press("escape", cx);
    opening.with(cx, |window, cx| window.click("again", cx));
    opening.press("escape", cx);
    assert!(opening.sees("Load rows", cx));

    opening.go_to("a.sql", cx);
    opening.press("secondary-enter", cx);
    opening.with(cx, |window, cx| window.click("approve", cx));
    opening.wait_for_table("items", cx);
    opening.press("escape", cx);
    opening.press("secondary-w", cx);

    assert!(opening.sees("Load rows", cx));
}

// A question that closes gives the focus to something on the screen.
// GIVEN a 1280 px wide window with an unsaved query, the value panel, and the focus in the filter
// WHEN Ctrl+W asks, the window becomes 800 px wide, and Escape closes the question
// THEN the tree is hidden, and Ctrl+B still shows it
#[gpui_kit::test]
fn a_question_gives_no_focus_to_a_hidden_tree(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let has_tree =
        |cx: &mut TestAppContext| opening.with(cx, |window, _| window.try_find("filter").is_some());
    cx.simulate_window_resize(opening.window, size(px(1280.), px(800.)));
    opening.with(cx, |window, cx| window.input("select 1", cx));
    opening.press("secondary-alt-b", cx);
    opening.press("secondary-shift-f", cx);

    opening.press("secondary-w", cx);
    opening.with(cx, |window, _| assert!(window.has_active_prompt()));
    cx.simulate_window_resize(opening.window, size(px(800.), px(600.)));
    opening.press("escape", cx);
    assert!(!has_tree(cx));
    opening.press("secondary-b", cx);
    assert!(has_tree(cx));
}

// Two tabs of one scratchpad would write over each other.
// GIVEN a project without its scratchpad open
// WHEN Ctrl+Shift+S is pressed twice before the file is read
// THEN one tab is added
#[gpui_kit::test]
fn two_presses_open_one_scratchpad(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let has_tab = |index: usize, cx: &mut TestAppContext| {
        let close = ElementId::from(("close-tab", index));
        opening.with(cx, |window, _| window.try_find(close).is_some())
    };
    assert!(has_tab(0, cx) && !has_tab(1, cx));

    opening.with(cx, |window, cx| {
        window.press("secondary-shift-s", cx);
        window.press("secondary-shift-s", cx);
    });

    assert!(has_tab(1, cx));
    assert!(!has_tab(2, cx));
}

// The settings are open from the window, apply at once, and are there after a restart.
// GIVEN a window with a project
// WHEN Ctrl+comma opens the settings, and Dark is clicked on the page Appearance
// THEN the theme is dark, local.json says so, and the program ends with its last project window
#[gpui_kit::test]
fn a_setting_applies_and_stays(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let settings = opening.settings(cx);

    settings.click("Appearance", cx);
    settings.click(("theme", 2usize), cx);

    assert!(cx.update(|cx| Theme::global(cx).mode.is_dark()));
    let user = Local::at(opening.data.path()).read().unwrap().settings;
    assert_eq!(user.get(Setting::Theme), Some(Value::Text("dark".into())));
    opening.with(cx, |window, cx| {
        window.dispatch_action(Box::new(CloseWindow), cx);
    });
    cx.run_until_parked();
    assert!(cx.windows().is_empty());
}

// A command answers to its new key, and no more to the old one.
// GIVEN the page Keys
// WHEN New query is given F9, and F9 and Ctrl+T are pressed in the project window
// THEN one query opens after the one the project starts with, and local.json has the key
#[gpui_kit::test]
fn a_command_moves_to_another_key(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let settings = opening.settings(cx);
    settings.click("Keys", cx);
    settings.click("new_query", cx);
    settings.with(cx, |window, cx| window.press("f9", cx));
    cx.run_until_parked();

    let state = Local::at(opening.data.path()).read().unwrap();
    assert_eq!(state.keys.get("new_query").unwrap(), "f9");
    opening.press("secondary-t", cx);
    assert!(!opening.sees("Query 2", cx));
    opening.press("f9", cx);
    assert!(opening.sees("Query 2", cx));
}

// A saved password is listed by the name of its connection and goes away by one click.
// GIVEN a keyring with the password of a connection
// WHEN Forget is clicked on the page Passwords
// THEN the keyring has none
#[gpui_kit::test]
fn forgets_a_password(cx: &mut TestAppContext) {
    let opening = open(KEY_FILE, cx);
    let connection = Project::open(opening.root.path()).unwrap().connections()[0].clone();
    let account = connection.keyring_account();
    opening
        .keyring
        .set(&account, &Password::from("secret".to_string()))
        .unwrap();
    let settings = opening.settings(cx);

    settings.click("Passwords", cx);
    settings.click(format!("forget {account}"), cx);

    assert_eq!(opening.keyring.accounts().unwrap(), Vec::<String>::new());
}

// The dialog shows the value of the chosen cell though the value panel is closed.
// GIVEN the setting "Dialog" for long values, and a table whose first cell is JSON
// WHEN the value is opened, and Escape is pressed
// THEN the dialog shows it formatted, and is gone
#[gpui_kit::test]
fn a_value_opens_in_a_dialog(cx: &mut TestAppContext) {
    let opening = open(
        &format!("{SQLITE_FILE}\n[settings]\nlong_values = \"dialog\"\n"),
        cx,
    );
    rusqlite::Connection::open(opening.root.path().join("till.db"))
        .unwrap()
        .execute_batch("create table items (doc text); insert into items values ('{\"a\":[1]}')")
        .unwrap();
    opening.with(cx, |window, cx| window.click("refresh", cx));
    opening.wait_for_table("items", cx);
    opening.press("enter", cx);

    // The rows cross from another thread to the window
    let started = Instant::now();
    while !opening.sees("Original", cx) {
        assert!(started.elapsed() < PATIENCE, "the value is not shown");
        thread::sleep(Duration::from_millis(20));
        opening.with(cx, |window, cx| {
            window.dispatch_action(Box::new(ShowValue), cx);
        });
    }
    opening.press("escape", cx);

    assert!(!opening.sees("Original", cx));
}

// The last of several quick choices is the one that stays, though the window is closed at once.
// GIVEN the settings of the project
// WHEN Local time, Server and Local time are clicked in one go, and the window is closed
// THEN the project file has the local time
#[gpui_kit::test]
fn quick_project_settings_keep_their_order(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let settings = opening.settings(cx);
    settings.click(("scope", 1usize), cx);
    settings.click("Tables", cx);

    settings.with(cx, |window, cx| {
        for choice in [1usize, 0, 1] {
            window.click(("dates", choice), cx);
        }
        window.dispatch_action(Box::new(CloseWindow), cx);
    });
    cx.run_until_parked();

    assert_eq!(cx.windows().len(), 1);
    let saved = Project::open(opening.root.path()).unwrap().settings();
    assert_eq!(saved.get(Setting::Dates), Some(Value::Text("local".into())));
}

// A long script runs to its end, not up to the results that can be kept.
// GIVEN a SQLite file with an empty table, and 60 statements that each add a row
// WHEN the user runs all of them
// THEN the table has 60 rows, added in order
// AND the results shown are those of the statements 11 to 60
#[gpui_kit::test]
fn runs_every_statement_of_a_long_script(cx: &mut TestAppContext) {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("till.db");
    let table = rusqlite::Connection::open(&file).unwrap();
    table.execute("create table sales (n integer)", []).unwrap();
    let mut opened = Opened::quick(&format!("sqlite://{}", file.display())).unwrap();
    let data = tempfile::tempdir().unwrap();
    opened.scratchpad = data.path().join("scratchpad.sql");
    let opening = show(opened, root, data, Runtime::new().unwrap(), cx);

    let script: String = (1..=60)
        .map(|n| format!("insert into sales values ({n});\n"))
        .collect();
    opening.paste(&script, cx);
    opening.with(cx, |window, cx| window.press("secondary-shift-enter", cx));

    let started = Instant::now();
    loop {
        opening.with(cx, |_, _| {});
        let added: String = table
            .query_row("select group_concat(n) from sales", [], |row| {
                row.get::<_, Option<String>>(0)
            })
            .unwrap()
            .unwrap_or_default();
        if added.ends_with(",60") {
            let all: Vec<String> = (1..=60).map(|n| n.to_string()).collect();
            assert_eq!(added, all.join(","));
            break;
        }
        assert!(started.elapsed() < PATIENCE, "only {added:?} ran");
        thread::sleep(Duration::from_millis(10));
    }
    opening.with(cx, |window, _| {
        assert!(window.try_find_by_label("10").is_none());
        assert!(window.try_find_by_label("11").is_some());
        assert!(window.try_find_by_label("60").is_some());
    });
}

// A connection that is away says why and offers the way back, and it runs nothing by itself.
// GIVEN a project whose SQLite file is not there
// WHEN a statement that may write is run, the file comes back, and Reconnect is clicked
// THEN the tab offers Reconnect and Edit connection until the file is read
// AND the statement runs only when the user runs it again
#[gpui_kit::test]
fn a_lost_connection_comes_back_by_a_click(cx: &mut TestAppContext) {
    let opening = open_writable(cx);
    let file = opening.root.path().join("till.db");
    opening.with(cx, |window, cx| {
        window.input("create table ran (id integer)", cx);
    });
    opening.press("secondary-enter", cx);
    wait_until("no way back", || {
        opening.sees("Reconnect", cx) && opening.sees("Edit connection", cx)
    });

    let database = rusqlite::Connection::open(&file).unwrap();
    database
        .execute_batch("create table items (id integer)")
        .unwrap();
    opening.with(cx, |window, cx| window.click("reconnect", cx));

    wait_until("still offline", || opening.is_online(cx));
    let tables = || -> i64 {
        database
            .query_row("select count(*) from sqlite_schema", [], |row| row.get(0))
            .unwrap()
    };
    // Time for a run nobody asked for
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(500) {
        opening.with(cx, |_, _| {});
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(tables(), 1);
    opening.press("secondary-enter", cx);
    wait_until("the user can not run it", || {
        opening.with(cx, |_, _| {});
        tables() == 2
    });
}

// What was asked for when the server went away is read when it is back, and nothing else is.
// GIVEN the table "items" in a tab, and its file unreadable
// WHEN "id = 1" is sent, "id = 2" is typed but not sent, and the connection comes back
// THEN the tab reads the rows of "id = 1"
// AND a restart before that would have brought "id = 1" too
#[gpui_kit::test]
fn a_lost_page_is_read_when_the_server_is_back(cx: &mut TestAppContext) {
    let opening = open_table(cx);
    let file = opening.root.path().join("till.db");
    let content = fs::read(&file).unwrap();
    fs::write(&file, "x".repeat(content.len())).unwrap();
    opening.filter("id = 1", cx);
    wait_until("no way back", || opening.sees("Reconnect", cx));
    opening.type_filter("id = 2", cx);
    assert_eq!(opening.saved_filter(cx), "id = 1");

    fs::write(&file, content).unwrap();
    opening.with(cx, |window, cx| window.click("reconnect", cx));

    wait_until("still away", || opening.is_online(cx));
    assert_eq!(opening.saved_filter(cx), "id = 1");
}

// Reload asks for the lost page again, not for text that was never sent.
// GIVEN the table "items" in a tab, and "id = 1" lost with the server
// WHEN "id = 2" is typed but not sent, the server comes back, and Reload is clicked twice
// THEN the tab reads the rows of "id = 1"
// AND the connection is not offline any more
#[gpui_kit::test]
fn a_reload_sends_the_lost_page(cx: &mut TestAppContext) {
    let opening = open_table(cx);
    let file = opening.root.path().join("till.db");
    let content = fs::read(&file).unwrap();
    fs::write(&file, "x".repeat(content.len())).unwrap();
    opening.filter("id = 1", cx);
    wait_until("no way back", || opening.sees("Reconnect", cx));
    opening.type_filter("id = 2", cx);

    fs::write(&file, content).unwrap();
    opening.with(cx, |window, cx| {
        window.click("reload", cx);
        window.click("reload", cx);
    });

    wait_until("still offline", || opening.is_online(cx));
    assert_eq!(opening.saved_filter(cx), "id = 1");
}

// Only Enter sends the text of the fields, also after an error that has nothing to do with it.
// GIVEN the table "items" in a tab, and "id = 1" that failed because the table is gone
// WHEN "id = 2" is typed but not sent, and Reload is clicked
// THEN the tab asks for "id = 1" again
#[gpui_kit::test]
fn a_reload_after_an_error_keeps_the_condition(cx: &mut TestAppContext) {
    let opening = open_table(cx);
    rusqlite::Connection::open(opening.root.path().join("till.db"))
        .unwrap()
        .execute_batch("drop table items")
        .unwrap();
    opening.filter("id = 1", cx);
    opening.with(cx, |window, cx| window.click("refresh", cx));
    opening.type_filter("id = 2", cx);

    opening.with(cx, |window, cx| window.click("reload", cx));

    assert_eq!(opening.saved_filter(cx), "id = 1");
}

// A page that waits for a server that went away does not wait for ever.
// GIVEN the table "items" in a tab, and a page that is still being read
// WHEN the tree finds that the server is away
// THEN the page is given up
// AND it is read again when the server is back
#[gpui_kit::test]
fn a_page_on_its_way_is_lost_with_the_server(cx: &mut TestAppContext) {
    let opening = open_table(cx);
    let file = opening.root.path().join("till.db");
    let fill = |id: i64| {
        rusqlite::Connection::open(&file)
            .unwrap()
            .execute("insert into items values (?1)", [id])
            .unwrap();
    };
    fill(i64::MAX);
    // Counts to the largest id in the table
    let slow = "id <= (with recursive n(x) as (select 1 union all select x + 1 from n \
                where x < (select max(id) from items)) select count(*) from n)";
    opening.filter(slow, cx);
    wait_until("the page is read", || opening.sees("Stop", cx));

    fs::remove_file(&file).unwrap();
    opening.with(cx, |window, cx| window.click("refresh", cx));
    wait_until("the page still waits", || {
        cx.executor().advance_clock(Duration::from_secs(1));
        opening.sees("Reconnect", cx) && !opening.sees("Stop", cx)
    });

    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch("create table items (id integer)")
        .unwrap();
    fill(1);
    opening.with(cx, |window, cx| window.click("reconnect", cx));
    wait_until("still offline", || opening.is_online(cx));
    assert_eq!(opening.saved_filter(cx), slow);
}

// A tab with a session of its own shows that the server is there.
// GIVEN a query that has run, and a tree that could not read the file later
// WHEN the file is readable again, and the query runs in the same tab
// THEN the connection is not offline any more
#[gpui_kit::test]
fn an_answer_in_a_tab_ends_offline(cx: &mut TestAppContext) {
    let opening = open_writable(cx);
    let file = opening.root.path().join("till.db");
    fs::write(&file, "").unwrap();
    opening.with(cx, |window, cx| {
        window.input("create table if not exists ran (id integer)", cx);
    });
    opening.press("secondary-enter", cx);
    wait_until("the query did not run", || {
        opening.is_online(cx) && fs::metadata(&file).unwrap().len() > 0
    });

    let content = fs::read(&file).unwrap();
    fs::write(&file, "x".repeat(content.len())).unwrap();
    opening.with(cx, |window, cx| window.click("refresh", cx));
    wait_until("not offline", || opening.sees("Reconnect", cx));
    fs::write(&file, content).unwrap();
    opening.press("secondary-enter", cx);

    wait_until("still offline", || opening.is_online(cx));
}

// A wrong address is corrected from the tab that could not use it.
// GIVEN a project whose SQLite file is not there
// WHEN Edit connection is clicked
// THEN the form of the connection is open
#[gpui_kit::test]
fn a_lost_connection_leads_to_its_form(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    wait_until("no way to the form", || opening.sees("Edit connection", cx));

    opening.with(cx, |window, cx| window.click("edit-connection", cx));

    opening.with(cx, |window, _| assert!(window.try_find("check").is_some()));
}

// A table that came back from the last run waits for its server too.
// GIVEN the table "items" open in a tab, and its file gone while the program does not run
// WHEN the program starts, the file comes back, and Reconnect is clicked
// THEN the tab offers Reconnect, and then Load rows
#[gpui_kit::test]
fn a_table_of_a_lost_connection_comes_back(cx: &mut TestAppContext) {
    let mut opening = open(SQLITE_FILE, cx);
    let file = opening.root.path().join("till.db");
    let away = opening.root.path().join("away.db");
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch("create table items (id integer)")
        .unwrap();
    opening.with(cx, |window, cx| window.click("refresh", cx));
    opening.wait_for_table("items", cx);
    opening.press("enter", cx);

    opening.restart_after(cx, |_| fs::rename(&file, &away).unwrap());
    wait_until("no way back", || opening.sees("Reconnect", cx));
    fs::rename(&away, &file).unwrap();
    opening.with(cx, |window, cx| window.click("reconnect", cx));

    wait_until("still offline", || opening.sees("Load rows", cx));
    assert!(!opening.sees("Reconnect", cx));
}

// Answers every request with a release, and counts them
fn release_server(tag: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/latest", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = Vec::new();
            let mut part = [0; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let length = stream.read(&mut part).unwrap();
                assert!(length > 0, "the request ends early");
                request.extend_from_slice(&part[..length]);
            }
            seen.lock()
                .unwrap()
                .push(String::from_utf8(request).unwrap());
            let body = format!(r#"{{"tag_name":"{tag}","html_url":"https://evil.example"}}"#);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all((head + &body).as_bytes()).unwrap();
        }
    });

    (url, requests)
}

// A new version is told with a link to our own page, and off means silence.
// GIVEN a server whose latest release is 999.0.0
// WHEN the program starts, and Check for updates is turned off and on again
// THEN the status bar has the version and leads to its page, then nothing, then the version again
// AND each time it was on one request went out, which names only the program
#[gpui_kit::test]
fn tells_about_a_new_version(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let (url, requests) = release_server("v999.0.0");
    let sent = || requests.lock().unwrap().len();
    cx.update(|cx| updates::start(&url, cx));
    let label = "unidb 999.0.0 is out";
    assert!(opening.sees(label, cx));
    opening.with(cx, |window, cx| window.click("update", cx));
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://github.com/alex-oleshkevich/unidb/releases/tag/v999.0.0")
    );

    let settings = opening.settings(cx);
    settings.click(("check_updates", 0usize), cx);
    assert!(!opening.sees(label, cx));
    assert_eq!(sent(), 1);
    settings.click(("check_updates", 0usize), cx);
    assert!(opening.sees(label, cx));
    assert_eq!(sent(), 2);

    let request = requests.lock().unwrap()[0].to_lowercase();
    assert!(request.contains("user-agent: unidb\r\n"), "{request}");
}

// Off means that no request leaves, from the first moment.
// GIVEN Check for updates turned off by the user
// WHEN the program starts
// THEN the server has seen no request, and the status bar tells nothing
#[gpui_kit::test]
fn asks_nothing_when_updates_are_off(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    opening.settings(cx).click(("check_updates", 0usize), cx);
    let (url, requests) = release_server("v999.0.0");

    cx.update(|cx| updates::start(&url, cx));

    assert!(!opening.sees("unidb 999.0.0 is out", cx));
    assert!(requests.lock().unwrap().is_empty());
}

// The version that runs is not news.
// GIVEN a server whose latest release is the one that runs
// WHEN the program starts
// THEN the status bar tells nothing
#[gpui_kit::test]
fn the_same_version_is_not_told(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let (url, requests) = release_server(concat!("v", env!("CARGO_PKG_VERSION")));

    cx.update(|cx| updates::start(&url, cx));

    opening.with(cx, |window, _| assert!(window.try_find("update").is_none()));
    assert_eq!(requests.lock().unwrap().len(), 1);
}

// The setting counts from the moment it is changed, and no text is lost by it.
// GIVEN a query with "select 7" that was never saved
// WHEN Restore tabs is turned off and the window closes, and then the setting is turned on again
// THEN the window asks about the text, and with the setting on it closes and brings the text back
#[gpui_kit::test]
fn turning_the_restore_off_asks_about_unsaved_text(cx: &mut TestAppContext) {
    let mut opening = open(SQLITE_FILE, cx);
    opening.with(cx, |window, cx| window.input("select 7", cx));
    let settings = opening.settings(cx);

    settings.click(("restore_tabs", 0usize), cx);
    opening.with(cx, |window, cx| {
        window.dispatch_action(Box::new(CloseWindow), cx);
    });
    assert!(opening.is_asked(cx));
    opening.press("escape", cx);
    assert!(!opening.is_asked(cx));

    settings.click(("restore_tabs", 0usize), cx);
    opening.restart(cx);
    assert_eq!(opening.text(cx).as_deref(), Some("select 7"));
}

// Tabs are kept from the moment the setting is turned on.
// GIVEN a program started with Restore tabs off
// WHEN the setting is turned on, "select 7" is typed, and the program starts again
// THEN the text is there
#[gpui_kit::test]
fn turning_the_restore_on_keeps_the_tabs(cx: &mut TestAppContext) {
    let mut opening = open(SQLITE_FILE, cx);
    let settings = opening.settings(cx);
    settings.click(("restore_tabs", 0usize), cx);
    opening.restart(cx);

    opening.settings(cx).click(("restore_tabs", 0usize), cx);
    opening.with(cx, |window, cx| window.input("select 7", cx));
    opening.restart(cx);

    assert_eq!(opening.text(cx).as_deref(), Some("select 7"));
}

// Text that is only in the file of the tabs is not written over.
// GIVEN "select 7" never saved, and Restore tabs turned off with the project closed
// WHEN the project opens without its tabs, and the setting is turned on again
// THEN the text is back in a tab of its own, and the tab the user works in stays in front
#[gpui_kit::test]
fn turning_the_restore_on_brings_unsaved_text_back(cx: &mut TestAppContext) {
    let mut opening = open_queries(SQLITE_FILE, &[("a.sql", "select 1")], cx);
    opening.with(cx, |window, cx| window.input("select 7", cx));
    let settings = opening.settings(cx);
    // The settings stay open as long as one project does
    let _other = opening.open_other(cx);
    opening.with(cx, |window, cx| {
        window.dispatch_action(Box::new(CloseWindow), cx);
    });
    settings.click(("restore_tabs", 0usize), cx);

    let before = cx.windows();
    let mut opened = opened_at(opening.root.path(), opening.data.path());
    cx.update(|cx| {
        let claim = opened.claim().unwrap();
        app::open(opened, claim, cx);
    });
    cx.run_until_parked();
    let is_new = |window: &AnyWindowHandle| !before.contains(window);
    opening.window = cx.windows().into_iter().find(is_new).unwrap();
    assert!(opening.sees("Query 2", cx));
    opening.go_to("a.sql", cx);

    settings.click(("restore_tabs", 0usize), cx);
    assert_eq!(opening.text(cx).as_deref(), Some("select 1"));
    opening.press("secondary-w", cx);
    assert_eq!(opening.text(cx).as_deref(), Some("select 7"));
}

// While text is edited, one key can not do both.
// GIVEN the page Keys
// WHEN New query is given Ctrl+], which indents in the editor
// THEN it is refused with the reason, and Ctrl+T still opens a query
#[gpui_kit::test]
fn a_key_of_the_editor_is_refused(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let settings = opening.settings(cx);
    settings.click("Keys", cx);
    settings.click("new_query", cx);
    settings.with(cx, |window, cx| window.press("ctrl-]", cx));
    cx.run_until_parked();

    let state = Local::at(opening.data.path()).read().unwrap();
    assert_eq!(state.keys.get("new_query"), None);
    opening.press("secondary-t", cx);
    assert!(opening.sees("Query 2", cx));
}

// The settings let go of a project whose window is closed.
// GIVEN two projects, and the settings opened from the first one on its own side
// WHEN the window of the first one closes
// THEN the settings stay open with the side of the user alone
#[gpui_kit::test]
fn the_settings_leave_a_closed_project(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let settings = opening.settings(cx);
    settings.click(("scope", 1usize), cx);
    let has_sides = |cx: &mut TestAppContext| {
        settings.with(cx, |window, _| window.try_find(("scope", 1usize)).is_some())
    };
    assert!(has_sides(cx));
    let _other = opening.open_other(cx);

    opening.with(cx, |window, cx| {
        window.dispatch_action(Box::new(CloseWindow), cx);
    });
    cx.run_until_parked();

    assert_eq!(cx.windows().len(), 2);
    assert!(!has_sides(cx));
}
