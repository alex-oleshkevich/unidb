use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, ClipboardItem, ElementId, InputEvent as _, Modifiers,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, TestAppContext, Window, point, px,
    size,
};
use secrecy::ExposeSecret as _;
use tempfile::TempDir;
use tokio::runtime::Runtime;
use unidb::app::{self, CloseWindow, Opened, OpenedProject};
use unidb::db::Password;
use unidb::history::{History, Outcome};
use unidb::local::{Claim, Local};
use unidb::project::{ConnectionKind, Project};
use unidb::secrets::{Keyring, SecretError};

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
    let local = Local::at(data.path());
    let known = local.opened(root.path()).unwrap();
    let project = Project::open(root.path()).unwrap();
    let opened = Opened {
        name: "test".into(),
        connections: project.connections().to_vec(),
        queries: project.queries().unwrap(),
        password: None,
        scratchpad: local.scratchpad(&known.project_id),
        history: History::new(local.clone(), &known.project_id),
        project: Some(OpenedProject {
            state: local.read().unwrap(),
            project,
            known,
            local,
        }),
    };

    show(opened, root, data, runtime, cx)
}

fn show(
    opened: Opened,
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
        let claim = Claim::new(&opened.scratchpad).unwrap();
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

impl Opening {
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

    fn lists(&self, label: &str, cx: &mut TestAppContext) -> bool {
        self.with(cx, |window, _| {
            let palette = window.within("palette");
            !palette.find_all_by_label(label).is_empty()
        })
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
    opened.history = History::new(Local::at(data.path()), "test");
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
    let position = point(px(70.), px(y));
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

impl Opening {
    fn wait_for(&self, what: &str, cx: &mut TestAppContext, seen: impl Fn(&mut Window) -> bool) {
        let started = Instant::now();
        while !self.with(cx, |window, _| seen(window)) {
            assert!(started.elapsed() < PATIENCE, "no {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn open_table(script: &str, cx: &mut TestAppContext) -> Opening {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let file = root.path().join("till.db");
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch(script)
        .unwrap();
    let mut opened = Opened::quick(&format!("sqlite://{}", file.display())).unwrap();
    opened.scratchpad = data.path().join("scratchpad.sql");
    let opening = show(opened, root, data, Runtime::new().unwrap(), cx);

    // The palette knows the tables that were read before it opened, and the tree shows one more
    let started = Instant::now();
    loop {
        opening.with(cx, |window, cx| window.press("secondary-p", cx));
        opening.with(cx, |window, cx| window.input("orders", cx));
        if opening.with(cx, |window, _| window.find_all_by_label("orders").len() > 1) {
            break;
        }
        assert!(started.elapsed() < PATIENCE, "the table never came");
        opening.with(cx, |window, cx| window.press("escape", cx));
        thread::sleep(Duration::from_millis(10));
    }
    opening.with(cx, |window, cx| window.press("enter", cx));

    opening
}

const ORDERS: &str = "create table orders (id integer primary key, note text);
                      insert into orders values (1, 'first'), (2, null), (3, 'third')";

// Several cells are marked with the keyboard, and copied and exported.
// GIVEN a table of three orders with the focus on its first cell
// WHEN the user presses Shift+Down, Shift+Right and copies
// THEN the clipboard has the four cells with tabs between them
// AND after "Export", "Selected" and "Save…" the chosen file has the two marked rows
#[gpui_kit::test]
fn marks_copies_and_exports_cells(cx: &mut TestAppContext) {
    let opening = open_table(ORDERS, cx);
    opening.wait_for("rows", cx, |window| {
        !window.find_all_by_label("first").is_empty()
    });

    opening.with(cx, |window, cx| window.press("shift-down", cx));
    opening.with(cx, |window, cx| window.press("shift-right", cx));
    opening.with(cx, |window, cx| window.press("secondary-c", cx));
    let started = Instant::now();
    let copied = loop {
        opening.with(cx, |_, _| {});
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            break text;
        }
        assert!(started.elapsed() < PATIENCE, "nothing was copied");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(copied, "1\tfirst\n2\t\n");

    opening.with(cx, |window, cx| window.click("export-button", cx));
    opening.with(cx, |window, cx| {
        window.click(ElementId::from(("export-rows", 2_usize)), cx);
    });
    opening.with(cx, |window, cx| window.click("export-save", cx));
    opening.with(cx, |_, _| {});
    let path = opening.root.path().join("out.csv");
    cx.simulate_new_path_selection(|_| Some(path.clone()));

    opening.wait_for("file", cx, |_| path.exists());
    assert_eq!(fs::read_to_string(&path).unwrap(), "id,note\n1,first\n2,\n");
}

// A copy that ends late does not take the place of a newer one from a text field.
// GIVEN a table with two marked cells that are being copied
// WHEN the user copies "newer" from the search field before the cells are ready
// THEN the clipboard keeps "newer"
#[gpui_kit::test]
fn a_late_copy_leaves_a_newer_one(cx: &mut TestAppContext) {
    let opening = open_table(ORDERS, cx);
    opening.wait_for("rows", cx, |window| {
        !window.find_all_by_label("first").is_empty()
    });

    opening.with(cx, |window, cx| window.press("shift-down", cx));

    // No answer reaches the window before this closure ends
    opening.with(cx, |window, cx| {
        window.press("secondary-c", cx);
        window.press("secondary-p", cx);
        window.input("newer", cx);
        window.press("secondary-a", cx);
        window.press("secondary-c", cx);
    });

    // The cells cross from the thread that writes them to the window
    for _ in 0..30 {
        opening.with(cx, |_, _| {});
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("newer"));
        thread::sleep(Duration::from_millis(10));
    }
}

// The export form is about the rows on the screen.
// GIVEN a table with the export form open
// WHEN the user reads the rows again with F5
// THEN the form is closed
#[gpui_kit::test]
fn new_rows_close_the_export_form(cx: &mut TestAppContext) {
    let opening = open_table(ORDERS, cx);
    opening.wait_for("rows", cx, |window| {
        !window.find_all_by_label("first").is_empty()
    });
    opening.with(cx, |window, cx| window.click("export-button", cx));
    opening.with(cx, |window, _| {
        assert!(window.try_find_by_label("Save…").is_some());
    });

    opening.press("f5", cx);

    opening.with(cx, |window, _| {
        assert!(window.try_find_by_label("Save…").is_none());
    });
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

    // The schema crosses from another thread to the window
    let started = Instant::now();
    loop {
        opening.press("secondary-p", cx);
        opening.with(cx, |window, cx| window.input("items", cx));
        if opening.lists("items", cx) {
            break;
        }
        assert!(started.elapsed() < PATIENCE, "the schema did not load");
        opening.press("escape", cx);
        thread::sleep(Duration::from_millis(20));
    }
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

// The export form of a query is about the result on the screen.
// GIVEN the result of "select 'first'" with no cell selected
// WHEN the user picks "Selected" in the export form and saves
// THEN no file is asked for
// AND a new run by the keyboard closes the form when it is open again
#[gpui_kit::test]
fn the_export_form_belongs_to_one_result(cx: &mut TestAppContext) {
    let opening = open_table(ORDERS, cx);
    opening.press("secondary-shift-s", cx);
    opening.with(cx, |window, cx| window.input("select 'first' as a", cx));
    opening.press("secondary-enter", cx);
    opening.wait_for("result", cx, |window| {
        window.try_find("copy-output").is_some() && !window.find_all_by_label("first").is_empty()
    });

    opening.with(cx, |window, cx| window.click("export-button", cx));
    opening.with(cx, |window, cx| {
        window.click(ElementId::from(("export-rows", 1_usize)), cx);
    });
    opening.with(cx, |window, cx| window.click("export-save", cx));
    opening.with(cx, |_, _| {});
    assert!(!cx.did_prompt_for_new_path());

    opening.with(cx, |window, cx| window.click("export-button", cx));
    assert!(opening.sees("Save…", cx));
    opening.press("secondary-enter", cx);
    assert!(!opening.sees("Save…", cx));
}

// Hiding a column at the end of the marked cells marks no column the user did not choose.
// GIVEN two rows marked over the columns id and note, with the column more behind them
// WHEN note is hidden from the menu that Shift+F10 opens, and the cells are copied
// THEN the clipboard has the two ids alone
#[gpui_kit::test]
fn a_hidden_column_leaves_the_marked_cells(cx: &mut TestAppContext) {
    let script = "create table orders (id integer primary key, note text, more text);
                  insert into orders values (1, 'first', 'a'), (2, 'second', 'b')";
    let opening = open_table(script, cx);
    opening.wait_for("rows", cx, |window| {
        !window.find_all_by_label("first").is_empty()
    });
    opening.press("shift-down", cx);
    opening.press("shift-right", cx);

    // The last item of the menu hides the column
    opening.press("shift-f10", cx);
    opening.press("up", cx);
    opening.press("enter", cx);
    opening.press("secondary-c", cx);

    let started = Instant::now();
    let copied = loop {
        opening.with(cx, |_, _| {});
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            break text;
        }
        assert!(started.elapsed() < PATIENCE, "nothing was copied");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(copied, "1\n2\n");
}

// A pinned column does not bring others between the ends of the marked cells.
// GIVEN the columns id, note and more, and one row marked over note and more
// WHEN more is pinned, which puts id between the two, and the cells are copied
// THEN only the selected cell is copied
#[gpui_kit::test]
fn a_pinned_column_marks_no_other(cx: &mut TestAppContext) {
    let script = "create table orders (id integer primary key, note text, more text);
                  insert into orders values (1, 'first', 'a')";
    let opening = open_table(script, cx);
    opening.wait_for("rows", cx, |window| {
        !window.find_all_by_label("first").is_empty()
    });
    opening.press("right", cx);
    opening.press("shift-right", cx);

    // The last but one item of the menu pins the column
    opening.press("shift-f10", cx);
    opening.press("up", cx);
    opening.press("up", cx);
    opening.press("enter", cx);
    opening.press("secondary-c", cx);

    opening.with(cx, |_, _| {});
    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some("a"));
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
    opening.press("secondary-shift-p", cx);
    opening.with(cx, |window, cx| window.input("Scratchpad", cx));
    opening.press("enter", cx);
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
    opened.history = History::new(Local::at(data.path()), "test");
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

// A SQLite file with an empty table "sales", opened by its address
fn open_sales(cx: &mut TestAppContext) -> (Opening, rusqlite::Connection, History) {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("till.db");
    let table = rusqlite::Connection::open(&file).unwrap();
    table.execute("create table sales (n integer)", []).unwrap();
    let mut opened = Opened::quick(&format!("sqlite://{}", file.display())).unwrap();
    let data = tempfile::tempdir().unwrap();
    let history = History::new(Local::at(data.path()), "test");
    opened.scratchpad = data.path().join("scratchpad.sql");
    opened.history = history.clone();
    let opening = show(opened, root, data, Runtime::new().unwrap(), cx);

    (opening, table, history)
}

// A past command comes back as text, and only the user runs it.
// GIVEN an insert and a failed command that were run
// WHEN the user opens the history and clicks the insert
// THEN both are listed, and a search for "missing" leaves the failed one
// AND the insert is the text of a new tab, and the table still has one row
#[gpui_kit::test]
fn a_past_command_opens_without_running(cx: &mut TestAppContext) {
    let (opening, table, history) = open_sales(cx);
    let insert = "insert into sales values (7)";
    let failed = "select * from missing";
    opening.paste(&format!("{insert};\n{failed}"), cx);
    opening.with(cx, |window, cx| window.press("secondary-shift-enter", cx));

    opening.with(cx, |window, cx| window.click("toggle-history", cx));
    opening.wait_for("command", cx, |window| {
        window.try_find_by_label(insert).is_some() && window.try_find_by_label(failed).is_some()
    });
    let outcomes: Vec<Outcome> = history
        .list("")
        .unwrap()
        .iter()
        .map(|past| past.outcome)
        .collect();
    assert_eq!(outcomes, [Outcome::Failed, Outcome::Done]);

    opening.type_into("Search history", "missing", cx);
    opening.wait_for("command", cx, |window| {
        window.try_find_by_label(insert).is_none()
    });
    opening.with(cx, |window, _| {
        assert!(window.try_find_by_label(failed).is_some());
    });
    opening.type_into("Search history", "", cx);
    for _ in 0.."missing".len() {
        opening.with(cx, |window, cx| window.press("backspace", cx));
    }
    opening.wait_for("command", cx, |window| {
        window.try_find_by_label(insert).is_some()
    });

    opening.with(cx, |window, cx| {
        let row = window.find_by_label(insert).bounds().center();
        window.drag(row, row, cx);
    });
    opening.wait_for("new tab", cx, |window| {
        window.try_find_by_label("Query 1").is_some()
    });
    let rows: i64 = table
        .query_row("select count(*) from sales", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);
    assert_eq!(history.list("").unwrap().len(), 2);
}

// The palette finds past commands too.
// GIVEN an insert that was run
// WHEN the user types "sales values" in the palette and presses Enter
// THEN the insert opens in a new tab and the table still has one row
#[gpui_kit::test]
fn the_palette_opens_a_past_command(cx: &mut TestAppContext) {
    let (opening, table, history) = open_sales(cx);
    let insert = "insert into sales values (7)";
    opening.paste(insert, cx);
    opening.with(cx, |window, cx| window.press("secondary-enter", cx));
    opening.wait_for("command", cx, |_| !history.list("").unwrap().is_empty());

    opening.with(cx, |window, cx| window.press("secondary-k", cx));
    opening.with(cx, |window, cx| window.input("sales values", cx));
    opening.wait_for("command", cx, |window| {
        window.try_find_by_label(insert).is_some()
    });
    opening.with(cx, |window, cx| window.press("enter", cx));

    opening.wait_for("new tab", cx, |window| {
        window.try_find_by_label("Query 1").is_some()
    });
    let rows: i64 = table
        .query_row("select count(*) from sales", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);
}

// Clearing asks first.
// GIVEN a command in the history
// WHEN the user presses "Clear" and answers "Cancel", then presses it again and agrees
// THEN the command stays after the first answer and is gone after the second
#[gpui_kit::test]
fn clearing_the_history_asks_once(cx: &mut TestAppContext) {
    let (opening, _table, history) = open_sales(cx);
    opening.paste("select 1", cx);
    opening.with(cx, |window, cx| window.press("secondary-enter", cx));
    opening.with(cx, |window, cx| window.click("toggle-history", cx));
    opening.wait_for("command", cx, |window| {
        window.try_find_by_label("select 1").is_some()
    });

    opening.with(cx, |window, cx| window.click("clear-history", cx));
    opening.with(cx, |window, _| assert!(window.has_active_prompt()));
    opening.with(cx, |window, cx| window.press("escape", cx));
    opening.with(cx, |window, _| assert!(!window.has_active_prompt()));
    assert_eq!(history.list("").unwrap().len(), 1);

    opening.with(cx, |window, cx| window.click("clear-history", cx));
    opening.with(cx, |window, cx| window.press("enter", cx));
    opening.wait_for("empty history", cx, |_| {
        history.list("").unwrap().is_empty()
    });
}

// The keyboard works on after the panels are switched.
// GIVEN a history without commands, and the focus in the database tree
// WHEN the user shows the history and presses the key for a new query
// THEN a new query opens
#[gpui_kit::test]
fn an_empty_history_keeps_the_keyboard(cx: &mut TestAppContext) {
    let (opening, _table, _history) = open_sales(cx);
    opening.with(cx, |window, cx| window.press("f6", cx));

    opening.with(cx, |window, cx| window.click("toggle-history", cx));
    opening.with(cx, |window, cx| window.press("secondary-t", cx));

    opening.with(cx, |window, _| {
        assert!(window.try_find_by_label("Query 1").is_some());
    });
}

// The history gives its place to the value panel and comes back as it was.
// GIVEN an 800 px wide window with the history open and the focus in it
// WHEN the value panel opens, a new query opens by its key, and the panel closes
// THEN the history is hidden, and then it is back instead of the databases
#[gpui_kit::test]
fn the_history_comes_back_after_the_value_panel(cx: &mut TestAppContext) {
    let (opening, _table, _history) = open_sales(cx);
    let has_history = |cx: &mut TestAppContext| {
        opening.with(cx, |window, _| window.try_find("clear-history").is_some())
    };
    cx.simulate_window_resize(opening.window, size(px(800.), px(600.)));
    opening.with(cx, |window, cx| window.click("toggle-history", cx));
    opening.with(cx, |window, cx| window.press("f6", cx));
    assert!(has_history(cx));

    opening.press("secondary-alt-b", cx);
    assert!(!has_history(cx));
    opening.press("secondary-t", cx);
    assert!(opening.sees("Query 1", cx));
    opening.press("secondary-alt-b", cx);

    assert!(has_history(cx));
}

// Ctrl+P is for tables and queries, so past commands are not in it.
// GIVEN "select 41" was run
// WHEN "select 41" is typed after Ctrl+K, and then after Ctrl+P
// THEN only the first list has it
#[gpui_kit::test]
fn only_the_palette_shows_past_commands(cx: &mut TestAppContext) {
    let (opening, _table, history) = open_sales(cx);
    opening.paste("select 41", cx);
    opening.press("secondary-enter", cx);
    opening.wait_for("command", cx, |_| !history.list("").unwrap().is_empty());

    opening.press("secondary-k", cx);
    opening.with(cx, |window, cx| window.input("select 41", cx));
    opening.wait_for("command", cx, |window| {
        let palette = window.within("palette");
        !palette.find_all_by_label("select 41").is_empty()
    });
    opening.press("escape", cx);

    opening.press("secondary-p", cx);
    opening.with(cx, |window, cx| window.input("select 41", cx));
    assert!(!opening.lists("select 41", cx));
}
