mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use common::slow::{Loses, SlowWay};
use common::ssh::{self, Lab};
use gpui_kit::component::Theme;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    Action, AnyWindowHandle, App, AppContext as _, ClipboardItem, ElementId, InputEvent as _,
    KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, TestAppContext, Window, point, px, size,
};
use secrecy::ExposeSecret as _;
use tempfile::TempDir;
use tokio::runtime::Runtime;
use unidb::app::preferences::{self, Preferences};
use unidb::app::{self, CloseWindow, Opened, OpenedProject, Quit, ShowValue, updates};
use unidb::db::{Access, Password};
use unidb::history::{Command, History, Outcome, now};
use unidb::layout::SavedTab;
use unidb::local::{Approval, Claim, Local};
use unidb::project::{ConnectionKind, Project};
use unidb::secrets::{Keyring, SecretError};
use unidb::settings::{Setting, Value};
use unidb::ssh::SshTool;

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

// A file on a server, so there is an approval to give and no password to type
const FAR_SQLITE_FILE: &str = r#"
[[connections]]
id = "till"
name = "till"
engine = "sqlite"
path = "/srv/till.db"
ssh_host = "gate"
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
        history: History::new(local.clone(), &known.project_id),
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
    opened: Opened,
    root: TempDir,
    data: TempDir,
    runtime: Runtime,
    cx: &mut TestAppContext,
) -> Opening {
    // Not the config of whoever runs the tests
    show_through(
        ssh::tool_at("/dev/null".into()),
        opened,
        root,
        data,
        runtime,
        cx,
    )
}

fn show_through(
    ssh: SshTool,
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
        ssh,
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

    // Replaces what the field has, and leaves the caret in it
    fn type_over(&self, label: &str, text: &str, cx: &mut TestAppContext) {
        self.with(cx, |window, _| window.activate_window());
        self.with(cx, |window, cx| {
            let field = window.find_by_label(label).bounds().center();
            click_at(window, field, MouseButton::Left, cx);
            window.press("secondary-a", cx);
            window.input(text, cx);
        });
        cx.run_until_parked();
    }

    fn says_unsaved(&self, name: &str, cx: &mut TestAppContext) -> bool {
        let id = format!("unsaved {name}");
        self.with(cx, |window, _| window.try_find(id).is_some())
    }

    fn close(&self, cx: &mut TestAppContext) {
        self.with(cx, |window, cx| {
            window.dispatch_action(Box::new(CloseWindow), cx);
        });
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

    // Before the background has run
    fn with_no_pause(&self, cx: &mut TestAppContext, act: impl FnOnce(&mut Window, &mut App)) {
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            act(window, cx);
        })
        .unwrap();
    }

    fn sees(&self, label: &str, cx: &mut TestAppContext) -> bool {
        self.with(cx, |window, _| !window.find_all_by_label(label).is_empty())
    }

    // The tab says that a lost statement may have been carried out
    fn is_in_doubt(&self, cx: &mut TestAppContext) -> bool {
        self.with(cx, |window, _| {
            window.try_find("may-have-written").is_some()
        })
    }

    // Opens the form of the first connection and saves it as it is
    fn save_connection(&self, cx: &mut TestAppContext) {
        self.with(cx, |window, cx| click(window, 79., MouseButton::Right, cx));
        for key in ["down", "down", "enter"] {
            self.press(key, cx);
        }
        self.with(cx, |window, cx| window.click("save", cx));
    }

    fn remove_first_connection(&self, cx: &mut TestAppContext) {
        self.with(cx, |window, cx| click(window, 79., MouseButton::Right, cx));
        for key in ["up", "enter", "enter"] {
            self.press(key, cx);
        }
        cx.run_until_parked();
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
        self.start_again(cx);
    }

    fn start_again(&mut self, cx: &mut TestAppContext) {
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

    // What the keyboard sends for a key that was down before: repeats, then the release
    fn hold(&self, key: &'static str, cx: &mut TestAppContext) {
        self.with(cx, |window, cx| {
            let keystroke = Keystroke::parse_with_os(key, cx.platform_info().os).unwrap();
            for _ in 0..3 {
                let down = KeyDownEvent {
                    keystroke: keystroke.clone(),
                    is_held: true,
                    prefer_character_input: false,
                };
                window.dispatch_event(down.to_platform_input(), cx);
                window.render_frame(cx);
            }
            let keystroke = keystroke.clone();
            window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx);
        });
        cx.run_until_parked();
    }

    fn is_waiting_for_approval(&self, cx: &mut TestAppContext) -> bool {
        self.with(cx, |window, _| window.try_find("approve").is_some())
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
    open_timed(0, cx)
}

// Also with a statement timeout, in seconds
fn open_timed(timeout: u32, cx: &mut TestAppContext) -> Opening {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    fs::write(root.path().join("unidb.toml"), SQLITE_FILE).unwrap();
    fs::create_dir(root.path().join("queries")).unwrap();
    let opened = opened_at(root.path(), data.path());
    let project = opened.project.as_ref().unwrap();
    let approval = Approval::new(&opened.connections[0], Access::Write);
    project
        .local
        .update(|state| {
            state.approve(&project.known.project_id, "till", approval);
            let timeout = Some(Value::Number(timeout));
            state.settings.set(Setting::StatementTimeout, timeout);
        })
        .unwrap();
    let opened = opened_at(root.path(), data.path());

    show(opened, root, data, Runtime::new().unwrap(), cx)
}

// The table "items" in a tab; the project has the query "a.sql"
fn open_items(cx: &mut TestAppContext) -> Opening {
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
    let mut opened = Opened::quick(&address, None).unwrap();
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
// GIVEN a small window and a connection whose values are very long, with and without a password
// WHEN the user presses Enter in the approval dialog again and again
// THEN each press shows the next page, and only the one after the last page approves
#[gpui_kit::test]
fn hidden_rows_are_shown_before_they_are_approved(cx: &mut TestAppContext) {
    let long = "long/".repeat(500);
    let server = KEY_FILE
        .replace("ann.pem", &format!("{long}ann.pem"))
        .replace("ann.key", &format!("{long}ann.key"))
        .replace("127.0.0.1", &long)
        .replace("\"ann\"", &format!("{long:?}"));
    let file = FAR_SQLITE_FILE.replace("till.db", &format!("{long}{long}till.db"));

    // The file has fewer rows, so it takes a lower window to hide one
    for (file, height) in [(server, 340.), (file, 200.)] {
        let opening = open(&file, cx);
        cx.simulate_window_resize(opening.window, size(px(800.), px(height)));

        let mut presses = 0;
        while opening.is_waiting_for_approval(cx) {
            opening.press("enter", cx);
            presses += 1;
            assert!(presses < 20);
        }

        assert!(presses > 1, "{presses} at {height}");
        opening.with(cx, |window, cx| {
            window.dispatch_action(Box::new(CloseWindow), cx)
        });
        cx.run_until_parked();
    }
}

// A key that was down before the approval came up is no answer to it.
// GIVEN an approval dialog with a password field, and one of a SQLite file on a server without
// WHEN Enter, Ctrl+Enter, Shift+Enter or Space repeat in it and are released
// THEN the connection still waits for approval
// AND a new press of Enter approves it
#[gpui_kit::test]
fn a_held_key_approves_nothing(cx: &mut TestAppContext) {
    for file in [KEY_FILE, FAR_SQLITE_FILE] {
        let opening = open(file, cx);

        for key in ["enter", "secondary-enter", "shift-enter", "space"] {
            opening.hold(key, cx);
            assert!(opening.is_waiting_for_approval(cx), "{key} in {file}");
        }
        opening.press("enter", cx);

        assert!(!opening.is_waiting_for_approval(cx), "{file}");
        opening.with(cx, |window, cx| {
            window.dispatch_action(Box::new(CloseWindow), cx)
        });
        cx.run_until_parked();
    }
}

// Enter is for the dialog, wherever in it the focus is.
// GIVEN an approval dialog with a password field, and one without
// WHEN the user clicks an empty place of the dialog and presses Enter
// THEN the connection is approved
#[gpui_kit::test]
fn enter_approves_after_a_click_in_the_dialog(cx: &mut TestAppContext) {
    for file in [KEY_FILE, FAR_SQLITE_FILE] {
        let opening = open(file, cx);

        opening.with(cx, |window, cx| {
            let button = window.find("approve").bounds();
            let beside = point(button.left() - px(200.), button.center().y);
            click_at(window, beside, MouseButton::Left, cx);
        });
        opening.press("enter", cx);

        assert!(!opening.is_waiting_for_approval(cx), "{file}");
        opening.with(cx, |window, cx| {
            window.dispatch_action(Box::new(CloseWindow), cx)
        });
        cx.run_until_parked();
    }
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

// Escape closes the form, also when what had the focus is gone.
// GIVEN a form with the focus in a field, and another one whose test is running
// WHEN its other page is opened, or its Test button is off, and Escape is pressed
// THEN the form is closed
#[gpui_kit::test]
fn a_form_without_its_focus_closes(cx: &mut TestAppContext) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let opening = open("", cx);
    let is_open =
        |cx: &mut TestAppContext| opening.with(cx, |window, _| window.try_find("save").is_some());

    opening.with(cx, |window, cx| window.click("new-connection", cx));
    opening.type_into("Host", "db", cx);
    opening.with(cx, |window, cx| window.click(("page", 1_usize), cx));
    assert!(is_open(cx));
    opening.press("escape", cx);
    assert!(!is_open(cx));

    opening.with(cx, |window, cx| window.click("new-connection", cx));
    opening.paste(&format!("postgres://ann@127.0.0.1:{port}/shop"), cx);
    opening.with(cx, |window, cx| window.click("test", cx));
    assert_eq!(opening.check(cx), "Connecting…");
    opening.press("escape", cx);
    assert!(!is_open(cx));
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
    opening.press("end", cx);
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
    // Overwrite is the default answer, and a key still held does not give it
    opening.hold("enter", cx);
    assert!(opening.is_asked(cx));
    assert_eq!(fs::read(&path).unwrap(), latin);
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

// A window that closes right after Ctrl+S does not hide that the save was refused.
// GIVEN a changed query whose file says "select 3" on disk now
// WHEN the user saves it and closes the window before the save has ended
// THEN the window stays with the question about the file, which is as it was
// AND a window closed after a save that lands closes, with the text in the file and no change left
#[gpui_kit::test]
fn a_closing_window_waits_for_a_save(cx: &mut TestAppContext) {
    let (mut opening, path) = open_changed_query(cx);
    let save_and_close = |opening: &Opening, cx: &mut TestAppContext| {
        opening.with(cx, |window, cx| {
            window.press("secondary-s", cx);
            window.dispatch_action(Box::new(CloseWindow), cx);
        });
        cx.run_until_parked();
    };
    fs::write(&path, "select 3").unwrap();

    save_and_close(&opening, cx);
    assert!(opening.is_asked(cx));
    assert_eq!(fs::read_to_string(&path).unwrap(), "select 3");
    opening.press("escape", cx);

    fs::write(&path, "select 1").unwrap();
    save_and_close(&opening, cx);
    assert!(cx.windows().is_empty());
    assert_eq!(fs::read_to_string(&path).unwrap(), "select 12");

    opening.start_again(cx);
    // A tab without changes follows its file
    fs::write(&path, "select 4").unwrap();
    opening.restart(cx);
    assert_eq!(opening.text(cx).as_deref(), Some("select 4"));
}

// The second of two quick saves lands after the first and takes it for no change by others.
// GIVEN a changed query
// WHEN the user saves it, types "3" and saves again before the first save has ended
// THEN nothing is asked, and the file has the newer text
#[gpui_kit::test]
fn two_quick_saves_keep_their_order(cx: &mut TestAppContext) {
    let (opening, path) = open_changed_query(cx);

    opening.with(cx, |window, cx| {
        window.press("secondary-s", cx);
        window.input("3", cx);
        window.press("secondary-s", cx);
    });

    assert!(!opening.is_asked(cx));
    assert_eq!(fs::read_to_string(&path).unwrap(), "select 123");
}

// A tab closed during a save loses nothing the user has asked to save.
// GIVEN a changed query, saved, changed with "3" and saved again before the first save has ended
// WHEN the user closes the tab in the same moment
// THEN nothing is asked, the file has the newer text, and the tab is gone
// AND text typed after the last save is asked about, and is not in the file
#[gpui_kit::test]
fn a_closing_tab_waits_for_its_saves(cx: &mut TestAppContext) {
    let (opening, path) = open_changed_query(cx);
    opening.with(cx, |window, cx| {
        window.press("secondary-s", cx);
        window.input("3", cx);
        window.press("secondary-s", cx);
        window.press("secondary-w", cx);
    });

    assert!(!opening.is_asked(cx));
    assert_eq!(fs::read_to_string(&path).unwrap(), "select 123");
    opening.with(cx, |window, cx| window.input("left", cx));
    assert_eq!(opening.text(cx).as_deref(), Some("left"));

    opening.go_to("a.sql", cx);
    opening.press("end", cx);
    opening.with(cx, |window, cx| {
        window.input("4", cx);
        window.press("secondary-s", cx);
        window.input("5", cx);
        window.press("secondary-w", cx);
    });
    assert!(opening.is_asked(cx));
    assert_eq!(fs::read_to_string(&path).unwrap(), "select 1234");
}

// A save that never ends leaves the choice to the user.
// GIVEN a save of the settings that does not end
// WHEN the user closes the window, waits, and picks Cancel, and then does it again and picks Close
// THEN the window is asked about both times, stays after the first answer and goes after the second
#[gpui_kit::test]
fn a_stuck_save_does_not_lock_the_window(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let _stuck = cx.update(|cx| cx.global::<Preferences>().saves.start("settings"));
    let close = |cx: &mut TestAppContext| {
        opening.with(cx, |window, cx| {
            window.dispatch_action(Box::new(CloseWindow), cx);
        });
        assert!(!opening.is_asked(cx));
        cx.executor().advance_clock(Duration::from_secs(4));
        assert!(opening.is_asked(cx));
    };

    close(cx);
    opening.press("escape", cx);
    assert!(!opening.is_asked(cx));

    close(cx);
    opening.press("enter", cx);
    cx.run_until_parked();
    assert!(cx.windows().is_empty());
}

// A project closed during a save opens again only after it: the older text could land last.
// GIVEN two projects, and a save of the settings that does not end
// WHEN the user closes the first window and picks Close
// THEN the window is gone, and nobody gets its scratchpad until the save ends
#[gpui_kit::test]
fn a_project_stays_taken_until_its_saves_end(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let scratchpads = opening.data.path().join("scratchpads");
    let lock = fs::read_dir(&scratchpads).unwrap().next().unwrap().unwrap();
    let scratchpad = lock.path().with_extension("sql");
    let _other = opening.open_other(cx);
    let stuck = cx.update(|cx| cx.global::<Preferences>().saves.start("settings"));

    opening.with(cx, |window, cx| {
        window.dispatch_action(Box::new(CloseWindow), cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(4));
    opening.press("enter", cx);
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    assert!(Claim::new(&scratchpad).is_err());

    drop(stuck);
    cx.run_until_parked();
    assert!(Claim::new(&scratchpad).is_ok());
}

// A setting still in its field is saved before the window goes, and a refusal is seen.
// GIVEN a folder typed into the settings, the caret still in it, and a local.json nobody can write
// WHEN the project window closes
// THEN it stays
// AND the same with a local.json that can be written closes it, with the folder in the file
#[gpui_kit::test]
fn a_typed_setting_is_saved_before_the_window_closes(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let settings = opening.settings(cx);
    let type_and_close = |folder: &str, cx: &mut TestAppContext| {
        settings.with(cx, |window, cx| {
            let field = window.find_by_label("Save exports to").bounds().center();
            click_at(window, field, MouseButton::Left, cx);
            window.press("secondary-a", cx);
            window.input(folder, cx);
        });
        opening.with(cx, |window, cx| {
            window.dispatch_action(Box::new(CloseWindow), cx);
        });
        cx.run_until_parked();
    };
    let file = opening.data.path().join("local.json");
    let kept = opening.data.path().join("kept.json");
    fs::rename(&file, &kept).unwrap();
    fs::create_dir(&file).unwrap();

    type_and_close("/work/one", cx);
    assert_eq!(cx.windows().len(), 2);

    fs::remove_dir(&file).unwrap();
    fs::rename(&kept, &file).unwrap();
    type_and_close("/work/two", cx);
    assert!(cx.windows().is_empty());
    let user = Local::at(opening.data.path()).read().unwrap().settings;
    let folder = user.get(Setting::ExportFolder);
    assert_eq!(folder, Some(Value::Text("/work/two".into())));
}

// The end of the program makes the saves that are still waiting.
// GIVEN the theme changed in the settings a moment ago
// WHEN the program ends before the background has run
// THEN local.json has the theme
#[gpui_kit::test]
fn the_end_of_the_program_saves_the_settings(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let settings = opening.settings(cx);
    settings.click("Appearance", cx);
    let local = Local::at(opening.data.path());

    settings.with(cx, |window, cx| {
        window.click(("theme", 2usize), cx);
        assert_eq!(local.read().unwrap().settings.get(Setting::Theme), None);
        preferences::queue(cx).finish();
    });

    let theme = local.read().unwrap().settings.get(Setting::Theme);
    assert_eq!(theme, Some(Value::Text("dark".into())));
}

// A query that could not be saved says so though its dialog is closed.
// GIVEN a new query, and a file a.sql in the project
// WHEN the user saves it as "a" and closes the dialog before the save has ended
// THEN the window shows a message, and the file is as it was
#[gpui_kit::test]
fn a_refused_name_is_told_without_its_dialog(cx: &mut TestAppContext) {
    let opening = open_queries(SQLITE_FILE, &[("a.sql", "select 1")], cx);
    let has_message = |cx: &mut TestAppContext| {
        opening.with(cx, |window, _| window.try_find("close-message").is_some())
    };
    opening.with(cx, |window, cx| window.input("select 2", cx));
    opening.press("secondary-s", cx);
    opening.with(cx, |window, cx| window.input("a", cx));
    assert!(!has_message(cx));

    opening.press("enter", cx);
    opening.with_no_pause(cx, |window, cx| window.press("escape", cx));

    assert!(has_message(cx));
    let path = opening.root.path().join("queries").join("a.sql");
    assert_eq!(fs::read_to_string(path).unwrap(), "select 1");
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

impl Opening {
    fn wait_for(&self, what: &str, cx: &mut TestAppContext, seen: impl Fn(&mut Window) -> bool) {
        let started = Instant::now();
        while !self.with(cx, |window, _| seen(window)) {
            assert!(started.elapsed() < PATIENCE, "no {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    // The palette knows the tables that were read before it opened, and the tree shows one more
    fn show_orders(&self, cx: &mut TestAppContext) {
        let started = Instant::now();
        loop {
            self.with(cx, |window, cx| window.press("secondary-p", cx));
            self.with(cx, |window, cx| window.input("orders", cx));
            if self.with(cx, |window, _| window.find_all_by_label("orders").len() > 1) {
                break;
            }
            assert!(started.elapsed() < PATIENCE, "the table never came");
            self.with(cx, |window, cx| window.press("escape", cx));
            thread::sleep(Duration::from_millis(10));
        }
        self.with(cx, |window, cx| window.press("enter", cx));
    }

    // Commands of 20 days ago, 5 days ago and now, listed in the panel that is then shown
    fn remember_old_and_new(&self, cx: &mut TestAppContext) {
        let local = Local::at(self.data.path());
        let known = local.opened(self.root.path()).unwrap();
        let history = History::new(local, &known.project_id);
        for (days, sql) in [
            (20, "select 'old'"),
            (5, "select 'week'"),
            (0, "select 'new'"),
        ] {
            history.push(Command {
                connection_id: "till".into(),
                connection_name: "till".into(),
                is_production: false,
                at: now() - days * 24 * 60 * 60 * 1_000,
                millis: 18,
                outcome: Outcome::Done,
                sql: sql.into(),
            });
        }
        history.flush().unwrap();

        self.with(cx, |window, cx| window.click("toggle-history", cx));
        self.wait_for("old command", cx, |window| {
            !window.find_all_by_label("select 'old'").is_empty()
        });
    }

    fn outcomes(&self) -> Vec<Outcome> {
        let local = Local::at(self.data.path());
        let known = local.opened(self.root.path()).unwrap();

        outcomes(&History::new(local, &known.project_id))
    }
}

fn outcomes(history: &History) -> Vec<Outcome> {
    let past = history.list("").unwrap();

    past.iter().map(|past| past.outcome).collect()
}

fn open_table(script: &str, cx: &mut TestAppContext) -> Opening {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let file = root.path().join("till.db");
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch(script)
        .unwrap();
    let mut opened = Opened::quick(&format!("sqlite://{}", file.display()), None).unwrap();
    opened.scratchpad = data.path().join("scratchpad.sql");
    let opening = show(opened, root, data, Runtime::new().unwrap(), cx);
    opening.show_orders(cx);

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

// How values look on the screen is not what is copied and exported, and the file goes where the user
// said.
// GIVEN a NULL shown as "(none)", grouped digits, local time and a folder for exports
// WHEN a row with 1234567, a NULL and a time is on the screen, and is copied and exported
// THEN the screen follows the settings
// AND the copy and the file have the values of the server, and the file is offered in that folder
#[gpui_kit::test]
fn the_look_of_values_stays_on_the_screen(cx: &mut TestAppContext) {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let out = root.path().join("out");
    fs::create_dir(&out).unwrap();
    fs::create_dir(root.path().join("queries")).unwrap();
    fs::write(root.path().join("unidb.toml"), SQLITE_FILE).unwrap();
    rusqlite::Connection::open(root.path().join("till.db"))
        .unwrap()
        .execute_batch(
            "create table items (id integer, note text, at timestamptz);
             insert into items values (1234567, null, '2026-12-31 10:00:00+00'),
                 (2, 'x', '2026-12-31 11:00:00+00')",
        )
        .unwrap();
    let text = |text: &str| Some(Value::Text(text.into()));
    Local::at(data.path())
        .update(|state| {
            let user = &mut state.settings;
            user.set(Setting::NullText, text("(none)"));
            user.set(Setting::ThousandsSeparator, Some(Value::Switch(true)));
            user.set(Setting::Dates, text("local"));
            user.set(Setting::ExportFolder, text(&out.display().to_string()));
        })
        .unwrap();
    let opened = opened_at(root.path(), data.path());
    let opening = show(opened, root, data, Runtime::new().unwrap(), cx);
    opening.wait_for_table("items", cx);
    opening.press("enter", cx);

    opening.wait_for("rows", cx, |window| {
        window.try_find_by_label("1,234,567").is_some()
    });
    assert!(opening.sees("(none)", cx));
    assert!(!opening.sees("2026-12-31 10:00:00+00", cx));

    for key in ["shift-down", "shift-right", "shift-right", "secondary-c"] {
        opening.press(key, cx);
    }
    let started = Instant::now();
    let copied = loop {
        opening.with(cx, |_, _| {});
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            break text;
        }
        assert!(started.elapsed() < PATIENCE, "nothing was copied");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(
        copied,
        "1234567\t\t2026-12-31 10:00:00+00\n2\tx\t2026-12-31 11:00:00+00\n"
    );

    opening.with(cx, |window, cx| window.click("export-button", cx));
    opening.with(cx, |window, cx| window.click("export-save", cx));
    opening.with(cx, |_, _| {});
    let path = out.join("items.csv");
    cx.simulate_new_path_selection(|folder| Some(folder.join("items.csv")));

    opening.wait_for("file", cx, |_| path.exists());
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "id,note,at\n1234567,,2026-12-31 10:00:00+00\n2,x,2026-12-31 11:00:00+00\n"
    );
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
// AND an Enter that repeats does not allow them, and a new press does
#[gpui_kit::test]
fn the_status_bar_leads_to_allowing_writes(cx: &mut TestAppContext) {
    // Production asks for the name first, and there a key alone allows nothing
    let opening = open(&format!("{SQLITE_FILE}kind = \"local\"\n"), cx);
    assert!(!opening.sees("Allow", cx));

    opening.with(cx, |window, cx| window.click("status-read-only", cx));

    assert!(opening.sees("Allow", cx));
    opening.hold("enter", cx);
    assert!(opening.sees("Allow", cx));
    opening.press("enter", cx);
    assert!(!opening.sees("Allow", cx));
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
    let mut opened = Opened::quick(path.to_str().unwrap(), None).unwrap();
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
    let mut opening = open_items(cx);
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
    let mut opening = open_items(cx);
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

// No dialog takes the place of the one that waits for an approval, and its cancel is not forgotten.
// GIVEN the approval that "Load rows" of a waiting table has opened
// WHEN Ctrl+T and Ctrl+S are pressed over it, it is cancelled, and a query has it approved later
// THEN the approval stays on the screen until it is cancelled
// AND the table goes on waiting
#[gpui_kit::test]
fn nothing_replaces_an_approval(cx: &mut TestAppContext) {
    let mut opening = open_items(cx);
    opening.move_file(cx);
    opening.press("escape", cx);
    opening.with(cx, |window, cx| window.click("again", cx));

    opening.press("secondary-t", cx);
    opening.press("secondary-s", cx);
    opening.with(cx, |window, _| {
        assert!(window.try_find("approve").is_some());
    });
    opening.press("escape", cx);
    opening.with(cx, |window, _| {
        assert!(window.try_find("approve").is_none());
    });
    opening.press("secondary-w", cx);
    opening.go_to("a.sql", cx);
    opening.press("secondary-enter", cx);
    opening.with(cx, |window, cx| window.click("approve", cx));
    opening.wait_for_table("items", cx);
    opening.press("escape", cx);
    opening.press("secondary-w", cx);

    assert!(opening.sees("Load rows", cx));
}

// Ctrl+S is for the query, and it does not throw away a connection that is being typed.
// GIVEN the form of a new connection with "shop.db" typed for the host
// WHEN Ctrl+S is pressed
// THEN the form is there with the host in it
#[gpui_kit::test]
fn saving_a_query_keeps_the_connection_form(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    opening.with(cx, |window, cx| window.click("new-connection", cx));
    opening.type_into("Host", "shop.db", cx);
    let host = opening.value("Host", cx);
    assert!(host.contains("shop.db"));

    opening.press("secondary-s", cx);

    assert_eq!(opening.value("Host", cx), host);
}

// The left panel comes back with what it showed.
// GIVEN the history in place of the databases, hidden by the value panel in an 800 px wide window
// WHEN the program starts again, and the value panel closes
// THEN the history is there
#[gpui_kit::test]
fn a_restart_brings_the_history_panel_back(cx: &mut TestAppContext) {
    let mut opening = open(SQLITE_FILE, cx);
    let narrow = size(px(800.), px(600.));
    cx.simulate_window_resize(opening.window, narrow);
    opening.with(cx, |window, cx| window.click("toggle-history", cx));
    opening.press("secondary-alt-b", cx);
    let has_history = |opening: &Opening, cx: &mut TestAppContext| {
        opening.with(cx, |window, _| window.try_find("clear-history").is_some())
    };
    assert!(!has_history(&opening, cx));

    opening.restart(cx);
    cx.simulate_window_resize(opening.window, narrow);
    assert!(!has_history(&opening, cx));
    opening.press("secondary-alt-b", cx);

    assert!(has_history(&opening, cx));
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

// Alt+Down and Alt+Up move a column in Order columns.
// GIVEN a table with the columns id, note and more, and Order columns with id selected
// WHEN Alt+Down, Alt+Down, Alt+Up and Enter are pressed, and all cells are copied
// THEN id is between note and more
#[gpui_kit::test]
fn alt_down_and_up_move_a_column(cx: &mut TestAppContext) {
    let script = "create table orders (id integer primary key, note text, more text);
                  insert into orders values (1, 'first', 'a')";
    let opening = open_table(script, cx);
    opening.wait_for("rows", cx, |window| {
        !window.find_all_by_label("first").is_empty()
    });
    opening.with(cx, |window, cx| {
        window.dispatch_action(Box::new(app::OrderColumns), cx)
    });
    opening.press("alt-down", cx);
    opening.press("alt-down", cx);
    opening.press("alt-up", cx);
    opening.press("enter", cx);
    opening.press("secondary-a", cx);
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
    assert_eq!(copied, "first\t1\ta\n");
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

// A look at the settings changes none of them.
// GIVEN a folder for the exports, which may also be empty
// WHEN the settings are opened
// THEN the folder is still there
#[gpui_kit::test]
fn opening_the_settings_changes_nothing(cx: &mut TestAppContext) {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let local = Local::at(data.path());
    let folder = Value::Text("/work/exports".into());
    local
        .update(|state| {
            let user = &mut state.settings;
            user.set(Setting::ExportFolder, Some(folder.clone()));
        })
        .unwrap();
    let opened = opened_at(root.path(), data.path());
    let opening = show(opened, root, data, Runtime::new().unwrap(), cx);

    opening.settings(cx);
    cx.run_until_parked();

    let user = local.read().unwrap().settings;
    assert_eq!(user.get(Setting::ExportFolder), Some(folder));
}

// A number half typed deletes no history: only a finished one does.
// GIVEN "3" typed into Keep history, on the way to 365
// WHEN the user looks at the project window, comes back and presses Enter
// THEN nothing is saved before Enter, and 3 is saved after it
#[gpui_kit::test]
fn a_half_typed_time_deletes_no_history(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let settings = opening.settings(cx);
    let local = Local::at(opening.data.path());
    let saved = || local.read().unwrap().settings.get(Setting::KeepHistory);
    settings.with(cx, |window, _| window.activate_window());
    settings.click("Queries", cx);
    settings.with(cx, |window, cx| {
        let field = window.find_by_label("Keep history").bounds().center();
        click_at(window, field, MouseButton::Left, cx);
        window.press("secondary-a", cx);
        window.input("3", cx);
    });

    opening.with(cx, |window, _| window.activate_window());
    settings.with(cx, |_, _| {});
    cx.run_until_parked();
    assert_eq!(saved(), None);

    settings.with(cx, |window, _| window.activate_window());
    settings.with(cx, |window, cx| window.press("enter", cx));
    cx.run_until_parked();
    assert_eq!(saved(), Some(Value::Number(3)));
}

// A shorter time deletes history, so it waits for Enter, and says so.
// GIVEN "3" typed into Keep history, where 30 days are in force
// WHEN the settings window is asked to close, and then once more
// THEN the note is there before, the window stays the first time and closes the second
// AND no time for the history is saved
#[gpui_kit::test]
fn a_time_not_saved_holds_the_settings_window_once(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let local = Local::at(opening.data.path());
    let settings = opening.settings(cx);
    settings.click("Queries", cx);
    assert!(!settings.says_unsaved("keep_history", cx));

    settings.type_over("Keep history", "3", cx);
    assert!(settings.says_unsaved("keep_history", cx));

    settings.click("General", cx);
    settings.close(cx);
    assert_eq!(cx.windows().len(), 2);
    assert!(settings.says_unsaved("keep_history", cx));

    settings.close(cx);
    assert_eq!(cx.windows().len(), 1);
    let saved = local.read().unwrap().settings.get(Setting::KeepHistory);
    assert_eq!(saved, None);
}

// Neither the project window nor Quit drops a typed time without a word.
// GIVEN "3" typed into Keep history, and then the project window in front
// WHEN the project window is closed, or the program quit
// THEN both windows stay and the settings say that it is not saved
// AND the second time both close, with 30 days still in force
#[gpui_kit::test]
fn a_time_not_saved_holds_the_program_once(cx: &mut TestAppContext) {
    let quit: fn() -> Box<dyn Action> = || Box::new(Quit);
    let close: fn() -> Box<dyn Action> = || Box::new(CloseWindow);
    for leave in [close, quit] {
        let opening = open(SQLITE_FILE, cx);
        let local = Local::at(opening.data.path());
        let settings = opening.settings(cx);
        settings.click("Queries", cx);
        settings.type_over("Keep history", "3", cx);
        opening.with(cx, |window, _| window.activate_window());

        opening.with(cx, |window, cx| window.dispatch_action(leave(), cx));
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 2);
        assert!(settings.says_unsaved("keep_history", cx));

        opening.with(cx, |window, cx| window.dispatch_action(leave(), cx));
        cx.run_until_parked();
        assert!(cx.windows().is_empty());
        let saved = local.read().unwrap().settings.get(Setting::KeepHistory);
        assert_eq!(saved, None);
    }
}

// What a removal takes out of the history leaves the screen at once.
// GIVEN the history panel with a command of 20 days ago and one of now
// WHEN Enter saves "7" in Keep history
// THEN the panel has only the later command
// AND the same with a command of 5 days ago after 3 days are kept and the list of Ctrl+Shift+P
// is what reads the history first
// AND that list, left open, loses the last command once it is cleared
#[gpui_kit::test]
fn removed_commands_leave_the_screen(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let local = Local::at(opening.data.path());
    let known = local.opened(opening.root.path()).unwrap();
    let history = History::new(local.clone(), &known.project_id);
    opening.remember_old_and_new(cx);
    let wait_for = |label: &str, is_there: bool, cx: &mut TestAppContext| {
        wait_until(label, || opening.sees(label, cx) == is_there);
    };

    let settings = opening.settings(cx);
    settings.click("Queries", cx);
    settings.type_over("Keep history", "7", cx);
    settings.with(cx, |window, cx| window.press("enter", cx));
    wait_for("select 'old'", false, cx);
    assert!(opening.sees("select 'week'", cx));
    settings.close(cx);

    // Written by hand, so nothing is removed until something reads the history
    local
        .update(|state| {
            let days = Some(Value::Number(3));
            state.settings.set(Setting::KeepHistory, days);
        })
        .unwrap();
    opening.with(cx, |window, _| window.activate_window());
    opening.press("secondary-shift-p", cx);
    wait_for("select 'week'", false, cx);
    assert!(opening.sees("select 'new'", cx));

    opening.with(cx, |window, cx| window.input("select", cx));
    wait_until("the list of Ctrl+Shift+P", || {
        opening.lists("select 'new'", cx)
    });
    history.clear().unwrap();
    wait_until("the list of Ctrl+Shift+P, cleared", || {
        !opening.lists("select 'new'", cx)
    });
    wait_for("select 'new'", false, cx);
}

// A hidden history panel comes back without what was removed meanwhile.
// GIVEN the history panel shown once with a command of 20 days ago, and hidden again
// WHEN 7 days are kept and a query runs, and the panel is shown again
// THEN its first frame has no command of 20 days ago
#[gpui_kit::test]
fn a_hidden_panel_comes_back_without_removed_commands(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let local = Local::at(opening.data.path());
    opening.remember_old_and_new(cx);
    opening.with(cx, |window, cx| window.click("toggle-history", cx));

    let days = Some(Value::Number(7));
    local
        .update(|state| state.settings.set(Setting::KeepHistory, days))
        .unwrap();
    opening.press("secondary-shift-s", cx);
    opening.with(cx, |window, cx| window.input("select 'first' as a", cx));
    opening.press("secondary-enter", cx);
    opening.wait_for("result", cx, |window| {
        window.try_find("copy-output").is_some()
    });
    cx.run_until_parked();

    opening.with_no_pause(cx, |window, cx| {
        window.click("toggle-history", cx);
        window.render_frame(cx);
        assert!(window.find_all_by_label("select 'old'").is_empty());
        assert!(!window.find_all_by_label("select 'new'").is_empty());
    });
}

// An error of the history goes once the history is read again.
// GIVEN the history panel shown with a local.json that cannot be read, and then hidden
// WHEN the file is repaired to keep 7 days and the panel is shown again
// THEN the error is gone, and so is the command of 20 days ago
#[gpui_kit::test]
fn a_repaired_history_loses_its_error(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let local = Local::at(opening.data.path());
    let file = opening.data.path().join("local.json");
    opening.remember_old_and_new(cx);
    opening.with(cx, |window, cx| window.click("toggle-history", cx));
    let kept = fs::read(&file).unwrap();
    fs::write(&file, "{").unwrap();
    opening.with(cx, |window, cx| window.click("toggle-history", cx));
    opening.wait_for("error", cx, |window| {
        window.try_find("history-message").is_some()
    });
    opening.with(cx, |window, cx| window.click("toggle-history", cx));

    fs::write(&file, kept).unwrap();
    let days = Some(Value::Number(7));
    local
        .update(|state| state.settings.set(Setting::KeepHistory, days))
        .unwrap();
    opening.with(cx, |window, cx| window.click("toggle-history", cx));

    opening.wait_for("repaired history", cx, |window| {
        window.try_find("history-message").is_none()
            && window.find_all_by_label("select 'old'").is_empty()
            && !window.find_all_by_label("select 'new'").is_empty()
    });
}

// Another unidb may have saved a longer time than this one knows of.
// GIVEN 3650 in the file, saved after this program read 30 days
// WHEN "36" is typed into Keep history and the field is left
// THEN the file still has 3650
#[gpui_kit::test]
fn a_typed_time_never_shortens_without_enter(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let local = Local::at(opening.data.path());
    let settings = opening.settings(cx);
    settings.click("Queries", cx);
    local
        .update(|state| {
            let days = Some(Value::Number(3650));
            state.settings.set(Setting::KeepHistory, days);
        })
        .unwrap();

    settings.type_over("Keep history", "36", cx);
    settings.click("General", cx);
    settings.close(cx);

    let saved = local.read().unwrap().settings.get(Setting::KeepHistory);
    assert_eq!(saved, Some(Value::Number(3650)));
}

// Each typed value is shown before closing drops it.
// GIVEN "3" typed into Keep history, then "0" into Row limit of the project side
// WHEN the settings window is asked to close three times
// THEN Row limit is shown first, then Keep history of the user, and the third time it closes
#[gpui_kit::test]
fn every_unsaved_value_is_shown_before_closing(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let settings = opening.settings(cx);
    settings.click("Queries", cx);
    settings.type_over("Keep history", "3", cx);
    settings.click(("scope", 1usize), cx);
    settings.type_over("Row limit", "0", cx);

    settings.close(cx);
    assert!(settings.says_unsaved("row_limit", cx));
    settings.close(cx);
    assert!(settings.says_unsaved("keep_history", cx));
    assert_eq!(cx.windows().len(), 2);
    settings.close(cx);
    assert_eq!(cx.windows().len(), 1);
}

// A refused value keeps its message while another one is refused.
// GIVEN "0" typed into Row limit
// WHEN "0" is typed into Keep history and the field is left
// THEN both rows say why they were refused
#[gpui_kit::test]
fn each_refused_value_keeps_its_message(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let settings = opening.settings(cx);
    settings.click("Queries", cx);

    settings.type_over("Row limit", "0", cx);
    settings.type_over("Keep history", "0", cx);
    settings.type_over("Statement timeout, 0 for none", "5", cx);

    for id in ["refused row_limit", "refused keep_history"] {
        assert!(settings.with(cx, |window, _| window.try_find(id).is_some()));
    }
}

// Another setting does not wipe or save a time that is still being typed.
// GIVEN "3" typed into Keep history
// WHEN the SQL text of production is switched on
// THEN nothing is saved for the history
// AND Enter in the field saves 3
#[gpui_kit::test]
fn a_typed_time_outlives_another_change(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let local = Local::at(opening.data.path());
    let saved = || local.read().unwrap().settings.get(Setting::KeepHistory);
    let settings = opening.settings(cx);
    settings.click("Queries", cx);
    settings.type_over("Keep history", "3", cx);

    settings.click(("production_sql", 0usize), cx);
    assert_eq!(saved(), None);

    settings.with(cx, |window, cx| {
        let field = window.find_by_label("Keep history").bounds().center();
        click_at(window, field, MouseButton::Left, cx);
        window.press("enter", cx);
    });
    cx.run_until_parked();
    assert_eq!(saved(), Some(Value::Number(3)));
}

// A refused value is not dropped by closing either.
// GIVEN "0" typed into Row limit, which takes 10 at least
// WHEN the settings window is asked to close, and then once more
// THEN it stays the first time and says that 0 is not saved, and closes the second
#[gpui_kit::test]
fn a_refused_value_holds_the_settings_window_once(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let settings = opening.settings(cx);
    settings.click("Queries", cx);
    settings.type_over("Row limit", "0", cx);

    settings.close(cx);
    assert_eq!(cx.windows().len(), 2);
    assert!(settings.says_unsaved("row_limit", cx));

    settings.close(cx);
    assert_eq!(cx.windows().len(), 1);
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
    let account = connection.keyring_account(None);
    opening
        .keyring
        .set(&account, &Password::from("secret".to_string()))
        .unwrap();
    let settings = opening.settings(cx);

    settings.click("Passwords", cx);
    settings.click(format!("forget {account}"), cx);

    assert_eq!(opening.keyring.accounts().unwrap(), Vec::<String>::new());
}

// A password shared by two connections stays until the last of them is removed.
// GIVEN "a" and "b" here, and "c" in another project, all with one target and its password
// WHEN "a" and then "b" are removed
// THEN the keyring still has the password
// AND removing "c" there as well takes it away
#[gpui_kit::test]
fn a_shared_password_goes_with_its_last_connection(cx: &mut TestAppContext) {
    let named = |name: &str| {
        format!(
            "[[connections]]
id = {name:?}
name = {name:?}
engine = \"postgres\"
host = \"127.0.0.1\"
port = 1
user = \"ann\"
tls = \"off\"
"
        )
    };
    let mut opening = open(&format!("{}{}", named("a"), named("b")), cx);
    let other = tempfile::tempdir().unwrap();
    fs::write(other.path().join("unidb.toml"), named("c")).unwrap();
    Local::at(opening.data.path()).opened(other.path()).unwrap();
    let connection = Project::open(opening.root.path()).unwrap().connections()[0].clone();
    let account = connection.keyring_account(None);
    opening
        .keyring
        .set(&account, &Password::from("secret".to_string()))
        .unwrap();

    opening.remove_first_connection(cx);
    opening.remove_first_connection(cx);
    assert_eq!(opening.keyring.accounts().unwrap(), vec![account]);

    fs::write(other.path().join("unidb.toml"), "").unwrap();
    fs::write(opening.root.path().join("unidb.toml"), named("c")).unwrap();
    opening.restart(cx);
    opening.remove_first_connection(cx);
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
    let mut opened = Opened::quick(&format!("sqlite://{}", file.display()), None).unwrap();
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
    // It never left, so nothing hints that it may have run
    assert!(!opening.is_in_doubt(cx));
    wait_until("no history", || opening.outcomes() == [Outcome::Failed]);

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
    let opening = open_items(cx);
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
    let opening = open_items(cx);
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
    let opening = open_items(cx);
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
    let opening = open_items(cx);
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

// A saved connection is opened again, but it is no wish to read a heavy page once more.
// GIVEN the table "items" in a tab, and a page that is still being read
// WHEN the connection is saved in its form as it was
// THEN the page is stopped, and it is read again when the user asks for it
#[gpui_kit::test]
fn a_saved_connection_does_not_repeat_a_page(cx: &mut TestAppContext) {
    let opening = open_items(cx);
    rusqlite::Connection::open(opening.root.path().join("till.db"))
        .unwrap()
        .execute("insert into items values (1)", [])
        .unwrap();
    opening.filter(
        "id <= (with recursive n(x) as (select 1 union all select x + 1 from n) \
         select count(*) from n)",
        cx,
    );
    wait_until("the page is not read", || opening.sees("Stop", cx));

    opening.save_connection(cx);

    let again =
        |cx: &mut TestAppContext| opening.with(cx, |window, _| window.try_find("again").is_some());
    wait_until("the page is not stopped", || again(cx));
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(1) {
        assert!(again(cx));
        thread::sleep(Duration::from_millis(20));
    }
    opening.with(cx, |window, cx| window.click("again", cx));
    wait_until("the page is not read again", || opening.sees("Stop", cx));

    // The test ends only when the endless page is over
    opening.filter("id = 1", cx);
    opening.wait_for("rows", cx, |window| {
        !window.find_all_by_label("1").is_empty()
    });
}

// A page that was refused before it left waits for the reason to go, not for a click.
// GIVEN the table "items" in a tab, which the tree does not have any more
// WHEN the table is there again, and the connection is saved in its form as it was
// THEN the rows are read without Reload
#[gpui_kit::test]
fn a_table_that_is_back_is_read_with_its_connection(cx: &mut TestAppContext) {
    let opening = open_items(cx);
    let run = |sql: &str| {
        rusqlite::Connection::open(opening.root.path().join("till.db"))
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    };
    run("drop table items; create table others (id integer)");
    opening.with(cx, |window, cx| window.click("refresh", cx));
    opening.wait_for_table("others", cx);
    opening.press("escape", cx);
    opening.with(cx, |window, cx| window.click("reload", cx));

    run("create table items (id integer); insert into items values (7)");
    opening.save_connection(cx);

    opening.wait_for("rows", cx, |window| {
        !window.find_all_by_label("7").is_empty()
    });
}

// A mistake found here has nothing to do with the server, so "offline" does not hide it.
// GIVEN the rows of a table, and a connection that is offline
// WHEN a condition with an open bracket is sent
// THEN the tab shows the error beside Reconnect
#[gpui_kit::test]
fn offline_does_not_hide_a_mistake(cx: &mut TestAppContext) {
    let opening = open_items(cx);
    let file = opening.root.path().join("till.db");
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute("insert into items values (7)", [])
        .unwrap();
    opening.filter("id = 7", cx);
    opening.wait_for("rows", cx, |window| {
        !window.find_all_by_label("7").is_empty()
    });
    let length = fs::read(&file).unwrap().len();
    fs::write(&file, "x".repeat(length)).unwrap();
    opening.with(cx, |window, cx| window.click("refresh", cx));
    wait_until("not offline", || opening.sees("Reconnect", cx));

    opening.filter("id in (1, 2", cx);

    assert!(opening.with(cx, |window, _| window.try_find("table-error").is_some()));
    assert!(opening.sees("Reconnect", cx));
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

// The statement timeout is unidb's own, so it tells nothing about the server.
// GIVEN a tab with a session of its own, a tree that could not read the file, and the file back
// WHEN a statement of that tab is stopped by the timeout
// THEN the connection is still offline, and nothing connects again
#[gpui_kit::test]
fn a_timeout_does_not_end_offline(cx: &mut TestAppContext) {
    let opening = open_timed(1, cx);
    let file = opening.root.path().join("till.db");
    fs::write(&file, "").unwrap();
    opening.with(cx, |window, cx| {
        window.input("create table ran (id integer)", cx);
    });
    opening.press("secondary-enter", cx);
    wait_until("the query did not run", || {
        opening.is_online(cx) && opening.outcomes() == [Outcome::Done]
    });
    let content = fs::read(&file).unwrap();
    fs::write(&file, "x".repeat(content.len())).unwrap();
    opening.with(cx, |window, cx| window.click("refresh", cx));
    wait_until("not offline", || opening.sees("Reconnect", cx));
    fs::write(&file, content).unwrap();

    opening.press("secondary-a", cx);
    let endless = "insert into ran with recursive n(i) as \
                   (select 1 union all select i + 1 from n) select count(*) from n";
    opening.paste(endless, cx);
    opening.press("secondary-enter", cx);
    wait_until("it was not stopped", || {
        opening.with(cx, |_, _| {});
        opening.outcomes() == [Outcome::TimedOut, Outcome::Done]
    });

    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(500) {
        assert!(opening.sees("Reconnect", cx));
        thread::sleep(Duration::from_millis(10));
    }
}

// A tab with a session, a tree that could not read the file, and the file readable again
fn open_marked(timeout: u32, cx: &mut TestAppContext) -> Opening {
    let opening = open_timed(timeout, cx);
    let file = opening.root.path().join("till.db");
    fs::write(&file, "").unwrap();
    opening.with(cx, |window, cx| {
        window.input("create table ran (id integer)", cx);
    });
    opening.press("secondary-enter", cx);
    wait_until("the query did not run", || {
        opening.is_online(cx) && opening.outcomes() == [Outcome::Done]
    });
    let content = fs::read(&file).unwrap();
    fs::write(&file, "x".repeat(content.len())).unwrap();
    opening.with(cx, |window, cx| window.click("refresh", cx));
    wait_until("not offline", || opening.sees("Reconnect", cx));
    fs::write(&file, content).unwrap();

    opening
}

// The second statement answers nothing by itself
const ANSWER_THEN_ENDLESS: &str = "select 1; insert into ran with recursive n(i) as \
    (select 1 union all select i + 1 from n where i < 300000000) select count(*) from n";

// An answer clears "offline" also when the script is stopped after it.
// GIVEN a connection that is offline, and a tab whose server answers again
// WHEN a script of "select 1" and an endless insert is run, and Stop is clicked
// THEN the connection is not offline any more
#[gpui_kit::test]
fn a_stopped_script_ends_offline(cx: &mut TestAppContext) {
    let opening = open_marked(0, cx);
    opening.press("secondary-a", cx);
    opening.paste(ANSWER_THEN_ENDLESS, cx);
    opening.with(cx, |window, cx| window.press("secondary-shift-enter", cx));
    wait_until("the insert does not run", || {
        opening.with(cx, |_, _| {});
        opening.outcomes().len() == 2 && opening.sees("Stop", cx)
    });

    opening.with(cx, |window, cx| window.click("stop", cx));

    wait_until("not stopped", || {
        opening.with(cx, |_, _| {});
        opening.outcomes().len() == 3
    });
    wait_until("still offline", || opening.is_online(cx));
}

// The statement timeout of a later statement does not take back the answer of an earlier one.
// GIVEN a connection that is offline, and a tab whose server answers again
// WHEN a script of "select 1" and an endless insert is stopped by the timeout of 1 s
// THEN the connection is not offline any more
#[gpui_kit::test]
fn a_timed_out_script_ends_offline(cx: &mut TestAppContext) {
    let opening = open_marked(1, cx);
    opening.press("secondary-a", cx);
    opening.paste(ANSWER_THEN_ENDLESS, cx);
    opening.with(cx, |window, cx| window.press("secondary-shift-enter", cx));

    wait_until("it was not stopped", || {
        opening.with(cx, |_, _| {});
        opening.outcomes().first() == Some(&Outcome::TimedOut)
    });
    wait_until("still offline", || opening.is_online(cx));
}

// The table "items" with two rows on the screen, a tree that could not read the file, and the file
// readable again
fn open_marked_items(cx: &mut TestAppContext) -> Opening {
    let opening = open_items(cx);
    let file = opening.root.path().join("till.db");
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch("insert into items values (7), (9223372036854775807)")
        .unwrap();
    opening.filter("id > 0", cx);
    opening.wait_for("rows", cx, |window| {
        !window.find_all_by_label("7").is_empty()
    });
    let content = fs::read(&file).unwrap();
    fs::write(&file, "x".repeat(content.len())).unwrap();
    opening.with(cx, |window, cx| window.click("refresh", cx));
    wait_until("not offline", || opening.sees("Reconnect", cx));
    fs::write(&file, content).unwrap();

    opening
}

// A page that has begun to come is an answer, also when it is stopped.
// GIVEN a table and a connection that is offline
// WHEN a page gives its first row and no more
// THEN the connection is not offline any more, while Stop is still offered
#[gpui_kit::test]
fn a_page_that_begins_ends_offline(cx: &mut TestAppContext) {
    let opening = open_marked_items(cx);

    // The second row counts to the largest id in the table
    opening.filter(
        "id = 7 or id <= (with recursive n(x) as (select 1 union all select x + 1 from n \
         where x < 300000000) select count(*) from n)",
        cx,
    );

    wait_until("still offline", || {
        cx.executor().advance_clock(Duration::from_secs(1));
        opening.sees("Stop", cx) && opening.is_online(cx)
    });
    opening.with(cx, |window, cx| window.click("stop", cx));
    assert!(opening.is_online(cx));
}

// An export reads the server too, also one that then fails.
// GIVEN a table and a connection that is offline
// WHEN the rows of the filter are saved into a folder that is not there
// THEN the connection is not offline any more
#[gpui_kit::test]
fn an_export_ends_offline(cx: &mut TestAppContext) {
    let opening = open_marked_items(cx);

    opening.with(cx, |window, cx| window.click("export-button", cx));
    opening.with(cx, |window, cx| window.click("export-save", cx));
    opening.with(cx, |_, _| {});
    let path = opening.root.path().join("gone/items.csv");
    cx.simulate_new_path_selection(|_| Some(path.clone()));

    wait_until("still offline", || {
        opening.with(cx, |_, _| {});
        opening.is_online(cx)
    });
}

// A database of its own on the test server, with ORDERS in it
struct Served {
    runtime: Runtime,
    address: String,
    history: History,
}

impl Served {
    fn run(&self, sql: &str) -> common::Seen {
        self.run_at(&self.address, sql)
    }

    fn run_at(&self, address: &str, sql: &str) -> common::Seen {
        self.runtime.block_on(async {
            let session = common::open(address, Access::Write).await;
            let seen = common::all(&session, sql).await;
            assert!(seen.is_complete(), "{seen:?}");
            seen
        })
    }

    fn end_sessions(&self) {
        let ended = self.run(
            "select pg_terminate_backend(pid) from pg_stat_activity \
             where datname = current_database() and pid <> pg_backend_pid()",
        );
        assert!(!ended.rows.is_empty());
        // The end of a session crosses from another thread
        thread::sleep(Duration::from_millis(500));
    }

    // Takes no new session, and ends the ones it is told to
    fn go_away(&self, ended: &str) {
        self.accept(false);
        let (_, database) = self.address.rsplit_once('/').unwrap();
        self.run_at(
            &common::server("UNIDB_TEST_POSTGRES"),
            &format!(
                "select pg_terminate_backend(pid) from pg_stat_activity \
                 where datname = '{database}' and {ended}"
            ),
        );
    }

    fn accept(&self, accepts: bool) {
        let (_, database) = self.address.rsplit_once('/').unwrap();
        self.run_at(
            &common::server("UNIDB_TEST_POSTGRES"),
            &format!("alter database {database} allow_connections {accepts}"),
        );
    }

    fn sleepers(&self) -> usize {
        let active = self.run(
            "select 1 from pg_stat_activity where datname = current_database() \
             and pid <> pg_backend_pid() and state = 'active' and query like '%pg_sleep%'",
        );
        active.rows.len()
    }
}

fn open_served(database: &str, cx: &mut TestAppContext) -> (Opening, Served) {
    open_served_as(None, database, cx)
}

fn open_served_as(
    role: Option<&str>,
    database: &str,
    cx: &mut TestAppContext,
) -> (Opening, Served) {
    let address = common::server("UNIDB_TEST_POSTGRES");
    let (server, _) = address.rsplit_once('/').unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut served = Served {
        runtime: Runtime::new().unwrap(),
        address: address.clone(),
        history: History::new(Local::at(data.path()), "test"),
    };
    served.run(&format!("drop database if exists {database}"));
    served.run(&format!("create database {database}"));
    served.address = format!("{server}/{database}");
    for statement in ORDERS.split(';') {
        served.run(statement);
    }

    let address = if let Some(role) = role {
        served.run(&format!("drop role if exists {role}"));
        served.run(&format!("create role {role} login password 'test'"));
        served.run(&format!("grant select on orders to {role}"));
        let (_, place) = served.address.rsplit_once('@').unwrap();
        format!("postgres://{role}:test@{place}")
    } else {
        served.address.clone()
    };

    let mut opened = Opened::quick(&address, None).unwrap();
    opened.scratchpad = data.path().join("scratchpad.sql");
    opened.history = served.history.clone();
    let root = tempfile::tempdir().unwrap();
    let opening = show(opened, root, data, Runtime::new().unwrap(), cx);
    opening.show_orders(cx);
    opening.wait_for("rows", cx, |window| {
        !window.find_all_by_label("first").is_empty()
    });

    (opening, served)
}

// A session that ended while nobody used it costs the user no second click.
// GIVEN the rows of a table, a new row, and every session ended by the server
// WHEN Reload is clicked once
// THEN the new row is there
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_reload_outlives_an_idle_session(cx: &mut TestAppContext) {
    let (opening, served) = open_served("ended_idle", cx);
    served.run("insert into orders values (4, 'later')");
    served.end_sessions();

    opening.with(cx, |window, cx| window.click("reload", cx));

    opening.wait_for("new row", cx, |window| {
        !window.find_all_by_label("later").is_empty()
    });
}

// A page that may have reached the server is not sent again: somebody can have ended it on purpose.
// GIVEN a page that the server is still reading
// WHEN the server ends its session
// THEN the page is lost, and the server does not get it again
#[gpui_kit::test]
#[ignore = "needs a server"]
fn an_ended_page_is_not_sent_again(cx: &mut TestAppContext) {
    let (opening, served) = open_served("ended_page", cx);
    opening.filter("pg_sleep(60) is not null and 1 = 1", cx);
    wait_until("the page was not sent", || {
        opening.with(cx, |_, _| {});
        served.sleepers() == 1
    });
    wait_until("no way to stop", || opening.sees("Stop", cx));

    served.end_sessions();

    wait_until("still waiting", || !opening.sees("Stop", cx));
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(1) {
        opening.with(cx, |_, _| {});
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(served.sleepers(), 0);
    assert!(!opening.sees("Stop", cx));
}

// The page can be what took the server down, so an answer to something else does not send it again.
// GIVEN a page lost while the server was reading it, and a server that takes no new session
// WHEN the server is back, and a query in another tab is answered
// THEN the page is not sent, also when its tab is in front
// AND Reconnect sends it
#[gpui_kit::test]
#[ignore = "needs a server"]
fn only_the_user_sends_an_ended_page_again(cx: &mut TestAppContext) {
    let (opening, served) = open_served("ended_twice", cx);
    let run_query = |cx: &mut TestAppContext| {
        let runs = outcomes(&served.history).len();
        opening.press("secondary-enter", cx);
        wait_until("the query did not run", || {
            opening.with(cx, |_, _| {});
            outcomes(&served.history).len() > runs
        });
        assert_eq!(outcomes(&served.history)[0], Outcome::Done);
    };
    opening.press("secondary-shift-s", cx);
    opening.with(cx, |window, cx| window.input("select 1", cx));
    run_query(cx);
    opening.show_orders(cx);
    opening.filter("pg_sleep(60) is not null", cx);
    wait_until("the page was not sent", || {
        opening.with(cx, |_, _| {});
        served.sleepers() == 1
    });

    served.go_away("state = 'active'");
    wait_until("not offline", || {
        opening.sees("Reconnect", cx) && !opening.sees("Stop", cx)
    });
    served.accept(true);
    opening.press("secondary-shift-s", cx);
    run_query(cx);
    wait_until("still offline", || opening.is_online(cx));
    opening.show_orders(cx);

    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(1) {
        assert!(!opening.sees("Stop", cx));
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(served.sleepers(), 0);

    served.go_away("true");
    opening.with(cx, |window, cx| window.click("refresh", cx));
    wait_until("not offline again", || opening.sees("Reconnect", cx));
    served.accept(true);
    opening.with(cx, |window, cx| window.click("reconnect", cx));
    wait_until("the page was not sent again", || {
        opening.with(cx, |_, _| {});
        served.sleepers() == 1
    });
}

// An answer clears "offline" also when the mark came in the middle of the script.
// GIVEN a script whose first statement has answered, and a tree that loses the server after that
// WHEN the server is back and the second statement answers
// THEN the connection is not offline any more, and it stays so after Stop
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_later_answer_of_a_script_ends_offline(cx: &mut TestAppContext) {
    let (opening, served) = open_served("ended_mid_script", cx);
    opening.press("secondary-shift-s", cx);
    opening.with(cx, |window, cx| {
        // The last one answers nothing before its end
        let last = "do 'begin perform pg_sleep(60); end'";
        window.input(&format!("select 1; select pg_sleep(8); {last}"), cx);
    });
    opening.with(cx, |window, cx| window.press("secondary-shift-enter", cx));
    wait_until("the first statement did not answer", || {
        opening.with(cx, |_, _| {});
        served.sleepers() == 1 && outcomes(&served.history).len() == 1
    });

    served.go_away("state <> 'active'");
    opening.with(cx, |window, cx| window.click("refresh", cx));
    wait_until("not offline", || opening.sees("Reconnect", cx));
    served.accept(true);
    // The second statement is still running, so nothing has answered since the mark
    assert_eq!(outcomes(&served.history).len(), 1);

    wait_until("still offline", || {
        opening.with(cx, |_, _| {});
        outcomes(&served.history).len() == 2 && opening.is_online(cx)
    });
    opening.with(cx, |window, cx| window.click("stop", cx));
    wait_until("not stopped", || {
        opening.with(cx, |_, _| {});
        served.sleepers() == 0
    });
    assert!(opening.is_online(cx));
}

// The last statement of a script is heard, also when an earlier one could not bring the tree back.
// GIVEN a connection that is offline, and a server that still takes no new session
// WHEN "select 1" answers, the server takes sessions again, and the last statement ends
// THEN the connection is not offline any more
#[gpui_kit::test]
#[ignore = "needs a server"]
fn the_last_statement_of_a_script_ends_offline(cx: &mut TestAppContext) {
    let (opening, served) = open_served("ended_last", cx);
    opening.press("secondary-shift-s", cx);
    opening.with(cx, |window, cx| window.input("select 0", cx));
    opening.press("secondary-enter", cx);
    wait_until("the tab has no session", || {
        opening.with(cx, |_, _| {});
        outcomes(&served.history).len() == 1
    });
    // The session of the tab is the newest one
    served.go_away(
        "backend_start < (select max(backend_start) from pg_stat_activity \
         where datname = 'ended_last')",
    );
    opening.with(cx, |window, cx| window.click("refresh", cx));
    wait_until("not offline", || opening.sees("Reconnect", cx));

    opening.press("secondary-a", cx);
    opening.paste("select 1; do 'begin perform pg_sleep(8); end'", cx);
    opening.with(cx, |window, cx| window.press("secondary-shift-enter", cx));
    wait_until("the first statement did not answer", || {
        opening.with(cx, |_, _| {});
        served.history.list("").unwrap().len() == 2
    });
    // The look that this answer started is refused
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(2) {
        opening.with(cx, |_, _| {});
        thread::sleep(Duration::from_millis(20));
    }
    assert!(opening.sees("Reconnect", cx));
    served.accept(true);

    wait_until("still offline", || {
        opening.with(cx, |_, _| {});
        outcomes(&served.history).len() == 3 && opening.is_online(cx)
    });
    assert_eq!(outcomes(&served.history), [Outcome::Done; 3]);
}

// A refused login is not "offline", and the page it kept back is read all the same.
// GIVEN the rows of a table, and a server that has ended the session and refuses the role
// WHEN Reload is clicked, the role is let in again, and the tree is refreshed
// THEN the page is read without another click
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_page_that_never_left_is_read_after_a_refusal(cx: &mut TestAppContext) {
    let (opening, served) = open_served_as(Some("shut_out"), "refused_page", cx);
    served.run("alter role shut_out nologin");
    served.run("insert into orders values (4, 'later')");
    served.end_sessions();
    opening.with(cx, |window, cx| window.click("reload", cx));
    opening.wait_for("refusal", cx, |window| {
        window.try_find("table-error").is_some()
    });

    served.run("alter role shut_out login");
    opening.with(cx, |window, cx| window.click("refresh", cx));

    opening.wait_for("new row", cx, |window| {
        !window.find_all_by_label("later").is_empty()
    });
}

// The rest of a long value is read on its own, and that costs no second try either.
// GIVEN a table whose first note is JSON longer than the grid keeps, and every session ended
// WHEN the note is opened
// THEN it is formatted, which only a whole document can be
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_long_value_outlives_an_idle_session(cx: &mut TestAppContext) {
    let (opening, served) = open_served("ended_value", cx);
    served.run("insert into orders values (0, '[\"' || repeat('x', 100000) || '\"]')");
    opening.with(cx, |window, cx| window.click("reload", cx));
    opening.wait_for("long note", cx, |window| {
        !window.find_all_by_label("0").is_empty()
    });
    opening.press("right", cx);
    served.end_sessions();

    opening.with(cx, |window, cx| {
        window.dispatch_action(Box::new(ShowValue), cx);
    });

    wait_until("the value is not whole", || {
        cx.executor().advance_clock(Duration::from_secs(1));
        opening.sees("Original", cx)
    });
}

// The session of a query tab has settings, temporary tables and a transaction: it never changes
// without a word.
// GIVEN a query tab that has run a statement, and its session ended by the server
// WHEN the statement is run again
// THEN it is lost with the connection, and the tab says that it may have been carried out
// AND only the next run opens a session
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_query_tab_does_not_reconnect_by_itself(cx: &mut TestAppContext) {
    let (opening, served) = open_served("ended_query", cx);
    opening.press("secondary-shift-s", cx);
    opening.with(cx, |window, cx| window.input("select 1", cx));
    let run = |expected: &[Outcome], cx: &mut TestAppContext| {
        opening.press("secondary-enter", cx);
        wait_until("the query did not end so", || {
            opening.with(cx, |_, _| {});
            outcomes(&served.history) == expected
        });
    };
    run(&[Outcome::Done], cx);

    served.end_sessions();

    run(&[Outcome::Lost, Outcome::Done], cx);
    assert!(opening.is_in_doubt(cx));
    run(&[Outcome::Done, Outcome::Lost, Outcome::Done], cx);
    assert!(!opening.is_in_doubt(cx));
}

// A session that had to be closed after Stop is not replaced without a word.
// GIVEN a way to PostgreSQL that loses every cancel, and a statement of two seconds
// WHEN Stop is clicked
// THEN the statement is done, as the server says, and the tab says that the connection was closed
// AND the next run opens another one
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_stop_without_an_answer_tells_of_the_closed_session(cx: &mut TestAppContext) {
    let runtime = Runtime::new().unwrap();
    let address = common::server("UNIDB_TEST_POSTGRES");
    let way = runtime.block_on(SlowWay::that(&address, Loses::Cancels));
    let data = tempfile::tempdir().unwrap();
    let history = History::new(Local::at(data.path()), "test");
    let mut opened = Opened::quick(&way.address, None).unwrap();
    opened.scratchpad = data.path().join("scratchpad.sql");
    opened.history = history.clone();
    let root = tempfile::tempdir().unwrap();
    let opening = show(opened, root, data, runtime, cx);
    wait_until("offline", || opening.is_online(cx));
    opening.press("secondary-shift-s", cx);
    opening.with(cx, |window, cx| window.input("select pg_sleep(2)", cx));
    opening.press("secondary-enter", cx);
    wait_until("no way to stop", || opening.sees("Stop", cx));
    wait_until("the statement is not sent", || {
        opening.with(cx, |_, _| {});
        way.sleeps() > 0
    });

    opening.with(cx, |window, cx| window.click("stop", cx));

    let is_told = |cx: &mut TestAppContext| {
        opening.with(cx, |window, _| window.try_find("session-closed").is_some())
    };
    let stopped = Instant::now();
    while !is_told(cx) {
        assert!(stopped.elapsed() < 2 * PATIENCE, "nothing is told");
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(outcomes(&history), [Outcome::Done]);
    assert!(!opening.is_in_doubt(cx));

    opening.press("secondary-enter", cx);
    wait_until("the query did not run again", || {
        opening.with(cx, |_, _| {});
        outcomes(&history) == [Outcome::Done, Outcome::Done]
    });
    assert!(!is_told(cx));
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
// WHEN New query is given Ctrl+] (Cmd+] on macOS), which indents in the editor
// THEN it is refused with the reason, and Ctrl+T still opens a query
#[gpui_kit::test]
fn a_key_of_the_editor_is_refused(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    let settings = opening.settings(cx);
    settings.click("Keys", cx);
    settings.click("new_query", cx);
    settings.with(cx, |window, cx| window.press("secondary-]", cx));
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

// A SQLite file with an empty table "sales", opened by its address
fn open_sales(cx: &mut TestAppContext) -> (Opening, rusqlite::Connection, History) {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("till.db");
    let table = rusqlite::Connection::open(&file).unwrap();
    table.execute("create table sales (n integer)", []).unwrap();
    let mut opened = Opened::quick(&format!("sqlite://{}", file.display()), None).unwrap();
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
    assert_eq!(outcomes(&history), [Outcome::Failed, Outcome::Done]);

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

// The way through SSH is typed on a page of its own.
// GIVEN an SSH config with the host "bastion", and the form of a new connection to a server
// WHEN "bastion" is picked from the hosts, a jump host is typed, and the connection is saved
// THEN the project has both
#[gpui_kit::test]
fn the_form_takes_an_ssh_host(cx: &mut TestAppContext) {
    let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let config = data.path().join("ssh_config");
    fs::write(&config, "Host bastion\n").unwrap();
    fs::create_dir(root.path().join("queries")).unwrap();
    let opened = opened_at(root.path(), data.path());
    let runtime = Runtime::new().unwrap();
    let opening = show_through(ssh::tool_at(config), opened, root, data, runtime, cx);
    opening.with(cx, |window, cx| window.click("new-connection", cx));
    opening.paste("postgres://ann@localhost/shop", cx);

    opening.with(cx, |window, cx| window.click(("page", 1_usize), cx));
    opening.with(cx, |window, cx| window.click("through-ssh", cx));
    opening.with(cx, |window, cx| window.click("save", cx));
    assert_eq!(opening.check(cx), "Enter an SSH host");
    opening.with(cx, |window, cx| window.click("ssh-hosts", cx));
    opening.press("down", cx);
    opening.press("enter", cx);
    assert_eq!(opening.value("SSH host", cx), "bastion");
    opening.type_into("Jump host", "-oBad", cx);
    opening.with(cx, |window, cx| window.click("save", cx));
    assert!(opening.check(cx).contains("not an SSH host"));
    opening.type_into("Jump host", "gate", cx);
    opening.press("secondary-a", cx);
    opening.with(cx, |window, cx| window.input("gate", cx));
    opening.with(cx, |window, cx| window.click("save", cx));

    let project = || Project::open(opening.root.path()).unwrap();
    wait_until("not saved", || {
        cx.run_until_parked();
        !project().connections().is_empty()
    });
    let project = project();
    let connection = &project.connections()[0];
    let ssh = connection.ssh.as_ref().unwrap();
    assert_eq!((ssh.host().as_str(), ssh.jump()), ("bastion", Some("gate")));
    // Its localhost is not this computer
    assert_eq!(connection.kind, ConnectionKind::Production);
}

fn open_through(lab: &Lab, cx: &mut TestAppContext) -> Opening {
    let data = tempfile::tempdir().unwrap();
    let address = "postgres://postgres:test@postgres/postgres?sslmode=require";
    let mut opened = Opened::quick(address, Some(&lab.bastion)).unwrap();
    opened.scratchpad = data.path().join("scratchpad.sql");
    opened.history = History::new(Local::at(data.path()), "test");
    let root = tempfile::tempdir().unwrap();

    show_through(lab.tool(), opened, root, data, Runtime::new().unwrap(), cx)
}

// A window goes through SSH, and tells when the way is gone while nobody uses it.
// GIVEN a server behind "bastion", whose key nobody has seen
// WHEN the window opens, and the user trusts the key shown with its fingerprint
// THEN the server is online
// AND after ssh dies it is offline without a click, and Reconnect brings it back
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_window_connects_through_ssh(cx: &mut TestAppContext) {
    let lab = Lab::new();
    fs::write(lab.known(), "").unwrap();
    let opening = open_through(&lab, cx);
    wait_until("no question", || {
        opening.with(cx, |window, _| window.try_find("ssh-text").is_some())
    });
    assert!(!opening.sees("SSH answer", cx));
    opening.with(cx, |window, cx| window.click("accept", cx));
    wait_until("still asking", || {
        opening.with(cx, |window, _| window.try_find("ssh-text").is_none())
    });
    wait_until("not online", || opening.is_online(cx));
    let known = fs::read_to_string(lab.known()).unwrap();
    assert!(known.contains("ssh-ed25519"), "{known}");

    lab.kill(&lab.bastion);
    wait_until("not offline", || opening.sees("Reconnect", cx));
    opening.with(cx, |window, cx| window.click("reconnect", cx));
    wait_until("no way back", || opening.is_online(cx));
}

// A key that was down before `ssh` asked is no answer to it.
// GIVEN a server behind "bastion", whose key nobody has seen
// WHEN Enter repeats in the question and is released
// THEN the question stays, neither trusted nor refused
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_held_enter_answers_no_host_key(cx: &mut TestAppContext) {
    let lab = Lab::new();
    fs::write(lab.known(), "").unwrap();
    let opening = open_through(&lab, cx);
    let is_asked = |cx: &mut TestAppContext| {
        opening.with(cx, |window, _| window.try_find("ssh-text").is_some())
    };
    wait_until("no question", || is_asked(cx));

    opening.hold("enter", cx);

    assert!(is_asked(cx));
    assert_eq!(fs::read_to_string(lab.known()).unwrap(), "");
}

// The same for the field of a passphrase.
// GIVEN a server whose key file has a passphrase
// WHEN Enter repeats in the field after its first moment, and typing goes on right after it
// THEN nothing is sent, and the question stays
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_held_enter_sends_no_passphrase(cx: &mut TestAppContext) {
    let lab = Lab::new();
    let config = fs::read_to_string(lab.config()).unwrap();
    let locked = format!(
        "Host {}\n  IdentityFile {}\n  IdentityAgent none\n",
        lab.bastion,
        lab.key("locked").display()
    );
    fs::write(lab.config(), locked + &config).unwrap();
    let opening = open_through(&lab, cx);
    wait_until("no question", || {
        opening.with(cx, |window, _| window.try_find("ssh-text").is_some())
    });
    assert!(opening.sees("SSH answer", cx));
    thread::sleep(Duration::from_millis(600));

    opening.hold("enter", cx);

    assert!(opening.sees("SSH answer", cx));

    // The key stays down past the pause, and typing goes on right after it is released
    for _ in 0..3 {
        thread::sleep(Duration::from_millis(300));
        opening.hold("enter", cx);
    }
    opening.with(cx, |window, cx| window.input("select", cx));
    opening.press("enter", cx);

    assert!(opening.sees("SSH answer", cx));
}

// A refused host key is no connection, and nobody asks again by itself.
// GIVEN a server behind "bastion", whose key nobody has seen
// WHEN the user cancels the question
// THEN the server is offline, and no other question comes
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_refused_host_key_stays_offline(cx: &mut TestAppContext) {
    let lab = Lab::new();
    fs::write(lab.known(), "").unwrap();
    let opening = open_through(&lab, cx);
    let is_asked = |cx: &mut TestAppContext| {
        opening.with(cx, |window, _| window.try_find("ssh-text").is_some())
    };
    wait_until("no question", || is_asked(cx));

    opening.press("escape", cx);

    wait_until("not offline", || opening.sees("Reconnect", cx));
    thread::sleep(Duration::from_millis(300));
    assert!(!is_asked(cx));
    assert_eq!(fs::read_to_string(lab.known()).unwrap(), "");
}

fn steps_shown(opening: &Opening, cx: &mut TestAppContext) -> Vec<String> {
    let started = Instant::now();
    loop {
        let said = opening.with(cx, |window, _| {
            let steps = window.try_find("steps")?;
            steps.label().map(|label| label.to_string())
        });
        if let Some(said) = said {
            return said.lines().map(str::to_string).collect();
        }
        assert!(started.elapsed() < PATIENCE, "{}", opening.check(cx));
        thread::sleep(Duration::from_millis(20));
    }
}

// Test tells which part of the way failed.
// GIVEN the form of a connection through "bastion"
// WHEN it is tested with a server that answers, a closed port, a wrong password, and a changed
// host key
// THEN three steps pass, the database fails after two, the sign in after one, and the host key
// fails alone
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_test_tells_the_failed_step(cx: &mut TestAppContext) {
    let lab = Lab::new();
    let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::create_dir(root.path().join("queries")).unwrap();
    let opened = opened_at(root.path(), data.path());
    let runtime = Runtime::new().unwrap();
    let opening = show_through(lab.tool(), opened, root, data, runtime, cx);
    let steps = |cx: &mut TestAppContext| {
        opening.with(cx, |window, cx| window.click("test", cx));
        steps_shown(&opening, cx)
    };
    opening.with(cx, |window, cx| window.click("new-connection", cx));
    opening.paste(
        "postgres://postgres:test@postgres/postgres?sslmode=require",
        cx,
    );
    opening.with(cx, |window, cx| window.click(("page", 1_usize), cx));
    opening.with(cx, |window, cx| window.click("through-ssh", cx));
    opening.type_into("SSH host", &lab.bastion, cx);

    let said = steps(cx);
    assert_eq!(said.len(), 3, "{said:?}");
    assert_eq!(
        said[0],
        format!("passed: {}, ED25519 key known", lab.bastion)
    );
    assert!(
        said[1].starts_with("passed: signed in as deploy, "),
        "{said:?}"
    );
    assert!(said[2].starts_with("passed: PostgreSQL 18"), "{said:?}");

    opening.paste(
        "postgres://postgres:test@postgres:1/postgres?sslmode=require",
        cx,
    );
    let said = steps(cx);
    assert_eq!(said.len(), 3, "{said:?}");
    assert!(said[2].starts_with("failed: postgres:1 "), "{said:?}");

    opening.with(cx, |window, cx| window.click(("page", 1_usize), cx));
    opening.with(cx, |window, cx| window.click(("sign-in", 2_usize), cx));
    opening.type_into("SSH password", "wrong", cx);
    opening.with(cx, |window, cx| window.click("test", cx));
    wait_until("no second question", || {
        opening.with(cx, |window, _| window.try_find("ssh-text").is_some())
    });
    opening.press("escape", cx);
    let said = steps_shown(&opening, cx);
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said[1].starts_with("failed: "), "{said:?}");

    lab.know("other");
    let said = steps(cx);
    assert!(said[0].starts_with("failed: "), "{said:?}");
    assert!(said[0].contains("IDENTIFICATION HAS CHANGED"), "{said:?}");
    assert!(!said.iter().any(|line| line.starts_with("passed: ")));
}

// The passwords typed in the form are the ones the next start signs in with.
// GIVEN a server behind "bastion" that wants a password
// WHEN the connection is saved with both passwords, and the program starts again
// THEN both are in the keyring, and the server is reached without a question
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_saved_connection_signs_in_again(cx: &mut TestAppContext) {
    let lab = Lab::new();
    let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::create_dir(root.path().join("queries")).unwrap();
    let opened = opened_at(root.path(), data.path());
    let runtime = Runtime::new().unwrap();
    let mut opening = show_through(lab.tool(), opened, root, data, runtime, cx);
    opening.with(cx, |window, cx| window.click("new-connection", cx));
    opening.paste(
        "postgres://postgres:test@postgres/postgres?sslmode=require",
        cx,
    );
    opening.with(cx, |window, cx| window.click(("page", 1_usize), cx));
    opening.with(cx, |window, cx| window.click("through-ssh", cx));
    opening.type_into("SSH host", &lab.bastion, cx);
    opening.with(cx, |window, cx| window.click(("sign-in", 2_usize), cx));
    opening.type_into("SSH password", "test", cx);
    let mut seen = Vec::new();
    let mut is_reached = |opening: &Opening, cx: &mut TestAppContext| {
        assert!(!opening.with(cx, |window, _| window.try_find("ssh-text").is_some()));
        let running = lab.processes(&lab.bastion);
        let is_new = running.len() == 1 && running != seen;
        let is_reached = is_new && opening.is_online(cx) && !opening.sees("Password", cx);
        if is_reached {
            seen = running;
        }
        is_reached
    };

    opening.with(cx, |window, cx| window.click("save", cx));
    wait_until("not reached", || is_reached(&opening, cx));
    wait_until("not stored", || {
        opening.keyring.accounts().unwrap().len() == 2
    });
    opening.restart(cx);

    wait_until("not reached again", || is_reached(&opening, cx));
}

// A file on a server is picked, opened and copied without leaving the form.
// GIVEN a file on a host with python3 and one on a host without it
// WHEN the first is found by looking through its folder, and the connection is saved
// THEN the tree shows the host beside it, and its table is there
// AND for the second the test names what is missing, Save is off, and the downloaded copy becomes a
// local connection whose name says that it is a copy
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_file_on_a_server_opens_or_is_copied(cx: &mut TestAppContext) {
    let lab = Lab::new();
    let file = tempfile::tempdir().unwrap().path().with_extension("db");
    let conn = rusqlite::Connection::open(&file).unwrap();
    conn.execute_batch("create table orders (id integer)")
        .unwrap();
    drop(conn);
    let bytes = fs::read(&file).unwrap();
    fs::remove_file(&file).unwrap();
    let folders = [&lab.bastion, &lab.plain].map(|host| {
        let folder = lab.there(host, "mktemp -d", b"").trim().to_string();
        lab.there(host, &format!("cat > {folder}/shop.db"), &bytes);
        folder
    });
    let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::create_dir(root.path().join("queries")).unwrap();
    let opened = opened_at(root.path(), data.path());
    let runtime = Runtime::new().unwrap();
    let opening = show_through(lab.tool(), opened, root, data, runtime, cx);
    let connections = || {
        let project = Project::open(opening.root.path()).unwrap();
        project.connections().to_vec()
    };

    opening.with(cx, |window, cx| window.click("new-connection", cx));
    opening.paste(&format!("sqlite://{}/none.db", folders[0]), cx);
    opening.with(cx, |window, cx| window.click(("place", 1_usize), cx));
    opening.type_into("SSH host", &lab.bastion, cx);
    opening.with(cx, |window, cx| window.click("choose-file", cx));
    wait_until("no files", || opening.sees("shop.db", cx));
    // Up and back, by a click and by the search: the keyboard stays in the search
    opening.with(cx, |window, cx| {
        let up = window.find_by_label("..").bounds().center();
        click_at(window, up, MouseButton::Left, cx);
    });
    let name = folders[0].trim_start_matches("/tmp/");
    // The folder is shared with the other tests, and only the rows in view are drawn
    let above = format!("{}:/tmp/", lab.bastion);
    wait_until("not above", || opening.sees(&above, cx));
    opening.with(cx, |window, cx| window.input(name, cx));
    wait_until("no folder", || opening.sees(name, cx));
    opening.press("enter", cx);
    wait_until("not back", || opening.sees("shop.db", cx));
    opening.with(cx, |window, cx| window.input("shop", cx));
    opening.press("enter", cx);
    assert_eq!(opening.value("File", cx), format!("{}/shop.db", folders[0]));
    opening.with(cx, |window, cx| window.click("save", cx));
    wait_until("not saved", || {
        cx.run_until_parked();
        connections().len() == 1
    });
    assert_eq!(connections()[0].kind, ConnectionKind::Production);
    wait_until("no host in the tree", || opening.sees(&lab.bastion, cx));
    opening.wait_for_table("orders", cx);
    opening.press("escape", cx);

    opening.with(cx, |window, cx| window.click("new-connection", cx));
    opening.paste(&format!("sqlite://{}/shop.db", folders[1]), cx);
    opening.with(cx, |window, cx| window.click(("place", 1_usize), cx));
    opening.type_into("SSH host", &lab.plain, cx);
    opening.with(cx, |window, cx| window.click("test", cx));
    let said = steps_shown(&opening, cx);
    let missing = format!("failed: No python3 on {}", lab.plain);
    assert_eq!(said[2], missing);
    opening.with(cx, |window, cx| window.click("copy-file", cx));
    wait_until("no dialog", || {
        cx.run_until_parked();
        cx.did_prompt_for_new_path()
    });
    cx.simulate_new_path_selection(|_| None);
    assert_eq!(steps_shown(&opening, cx)[2], missing);
    opening.with(cx, |window, cx| window.click("save", cx));
    cx.run_until_parked();
    assert_eq!(connections().len(), 1);

    // A password is for the host it was typed for
    opening.with(cx, |window, cx| window.click(("page", 1_usize), cx));
    opening.with(cx, |window, cx| window.click(("sign-in", 2_usize), cx));
    opening.type_into("SSH password", "test", cx);
    opening.with(cx, |window, cx| window.click("test", cx));
    let said = steps_shown(&opening, cx);
    assert!(said[1].starts_with("passed: signed in"), "{said:?}");
    opening.type_into("SSH user", "deploy", cx);
    opening.with(cx, |window, cx| window.click("test", cx));
    wait_until("the password went to another user", || {
        opening.with(cx, |window, _| window.try_find("ssh-text").is_some())
    });
    opening.press("escape", cx);
    steps_shown(&opening, cx);
    opening.type_into("SSH password", "test", cx);
    opening.with(cx, |window, cx| window.click("ssh-hosts", cx));
    opening.press("down", cx);
    opening.press("enter", cx);
    assert_ne!(opening.value("SSH host", cx), lab.plain);
    opening.with(cx, |window, cx| window.click("test", cx));
    wait_until("the password went to another host", || {
        opening.with(cx, |window, _| window.try_find("ssh-text").is_some())
    });
    opening.press("escape", cx);
    steps_shown(&opening, cx);
    opening.type_into("SSH host", "", cx);
    opening.press("secondary-a", cx);
    opening.with(cx, |window, cx| window.input(&lab.plain, cx));
    assert_eq!(opening.value("SSH host", cx), lab.plain);
    opening.with(cx, |window, cx| window.click(("sign-in", 0_usize), cx));
    opening.with(cx, |window, cx| window.click(("page", 0_usize), cx));

    let to = opening.data.path().join("shop copy.db");
    opening.with(cx, |window, cx| window.click("copy-file", cx));
    cx.run_until_parked();
    cx.simulate_new_path_selection(|_| Some(to.clone()));
    let started = Instant::now();
    while connections().len() < 2 {
        let check = opening.with(cx, |window, _| {
            let check = window.try_find("check")?;
            check.label().map(str::to_string)
        });
        assert!(started.elapsed() < PATIENCE, "no copy: {check:?}");
        cx.executor().advance_clock(Duration::from_secs(1));
        thread::sleep(Duration::from_millis(20));
    }
    let copy = &connections()[1];
    assert!(copy.name.ends_with(" copy"), "{}", copy.name);
    assert!(copy.ssh.is_none());
    assert!(to.exists());
}

// What happens behind a question of ssh does not take the keyboard from it, and what was meant for
// a query is no answer.
// GIVEN a server behind "bastion" that wants a password, and a query on the screen
// WHEN ssh asks while the user types, and the user opens another query behind the question, and
// then types the password
// THEN the password alone reaches ssh, the server is online, and no query has it
#[gpui_kit::test]
#[ignore = "needs a server"]
fn a_question_of_ssh_keeps_the_focus(cx: &mut TestAppContext) {
    let lab = Lab::with("PubkeyAuthentication no");
    let opening = open_through(&lab, cx);
    wait_until("no question", || {
        opening.with(cx, |window, _| window.try_find("ssh-text").is_some())
    });

    opening.with(cx, |window, cx| window.input("select 1", cx));
    opening.press("enter", cx);
    opening.press("secondary-t", cx);
    opening.press("secondary-p", cx);
    thread::sleep(Duration::from_millis(600));
    opening.with(cx, |window, cx| window.input("test", cx));
    opening.press("enter", cx);

    wait_until("still asking", || {
        opening.with(cx, |window, _| window.try_find("ssh-text").is_none())
    });
    wait_until("not online", || opening.is_online(cx));
    opening.with(cx, |window, cx| window.input("select 2", cx));
    assert_eq!(opening.text(cx).as_deref(), Some("select 2"));
}

const LONG_INSERT: &str = "insert into ran with recursive n(i) as \
                           (select 1 union all select i + 1 from n limit 60000) \
                           select i from n returning id";

fn open_at_limit(cx: &mut TestAppContext) -> Opening {
    let opening = open_writable(cx);
    let file = opening.root.path().join("till.db");
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch("create table ran (id integer)")
        .unwrap();
    opening.with(cx, |window, cx| window.input(LONG_INSERT, cx));
    opening.press("secondary-enter", cx);
    opening.wait_for("the limit", cx, |window| {
        !window.find_all_by_label("Load 1,000 more").is_empty()
    });

    opening
}

// The history does not say that a write was done before anybody knows.
// GIVEN an insert that waits at the row limit, and is not in the history yet
// WHEN the user presses Stop, and the file takes it back
// THEN the history has it as stopped, and the table is empty
#[gpui_kit::test]
fn the_history_waits_for_the_end_of_a_write(cx: &mut TestAppContext) {
    let opening = open_at_limit(cx);
    assert!(opening.outcomes().is_empty());

    opening.press("secondary-.", cx);

    wait_until("no history", || {
        opening.with(cx, |_, _| {});
        opening.outcomes() == [Outcome::Stopped]
    });
    let file = rusqlite::Connection::open(opening.root.path().join("till.db")).unwrap();
    let rows: i64 = file
        .query_row("select count(*) from ran", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0);
}

// A write that is let go at the row limit is in the history, and as nobody knows its end.
// GIVEN an insert that waits at the row limit
// WHEN the user runs it again, and then closes the tab and its text
// THEN the history has both, each with an end that is not known
#[gpui_kit::test]
fn a_write_that_was_let_go_has_no_known_end(cx: &mut TestAppContext) {
    let opening = open_at_limit(cx);

    opening.press("secondary-enter", cx);
    wait_until("the first is not in the history", || {
        opening.with(cx, |_, _| {});
        opening.outcomes() == [Outcome::Unknown]
    });
    opening.wait_for("the limit", cx, |window| {
        !window.find_all_by_label("Load 1,000 more").is_empty()
    });
    opening.press("secondary-w", cx);
    opening.with(cx, |window, cx| {
        window.click(ElementId::from(("prompt-answer", 1usize)), cx);
    });

    wait_until("the second is not in the history", || {
        opening.with(cx, |_, _| {});
        opening.outcomes() == [Outcome::Unknown, Outcome::Unknown]
    });
}

// A page of it loads, and an export of all of it writes these rows and then searches for more for
// longer than a test takes. It does end, so a failed test does not wait for it forever
const ENDLESS_ORDERS: &str = "create view orders as with recursive n(id) as
     (select 1 union all select id + 1 from n where id < 300000000)
     select id, 'row' as note from n where id <= 5000";

// The view is not in the shown part of the tree, so `open_table` would not see it come
fn open_endless(cx: &mut TestAppContext) -> Opening {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let file = root.path().join("till.db");
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch(ENDLESS_ORDERS)
        .unwrap();
    let mut opened = Opened::quick(&format!("sqlite://{}", file.display()), None).unwrap();
    opened.scratchpad = data.path().join("scratchpad.sql");
    let opening = show(opened, root, data, Runtime::new().unwrap(), cx);
    opening.wait_for_table("orders", cx);
    opening.press("enter", cx);

    opening
}

// The rows of the view go to a file in the returned folder
fn start_export(opening: &Opening, cx: &mut TestAppContext) -> TempDir {
    let out = tempfile::tempdir().unwrap();
    // The button does nothing until the rows are read
    opening.wait_for("rows", cx, |window| {
        !window.find_all_by_label("row").is_empty()
    });
    opening.with(cx, |window, cx| window.click("export-button", cx));
    opening.with(cx, |window, cx| window.click("export-save", cx));
    opening.with(cx, |_, _| {});
    let path = out.path().join("rows.csv");
    cx.simulate_new_path_selection(|_| Some(path));
    wait_for_export(opening, cx);

    out
}

fn wait_for_export(opening: &Opening, cx: &mut TestAppContext) {
    wait_until("no running export", || {
        cx.executor().advance_clock(Duration::from_secs(1));
        opening.sees("Stop export", cx)
    });
}

// The window goes once the stopped export has let go of its file
fn wait_for_no_window(cx: &mut TestAppContext) {
    wait_until("the window stays", || {
        cx.run_until_parked();
        cx.windows().is_empty()
    });
}

// Quitting during an export asks once, also about the text that is not saved.
// GIVEN an export of an endless view into rows.csv
// WHEN the user quits and picks Cancel
// THEN the export still runs
// AND quitting again, with a new query that has text in it, and picking Close closes the window
// without a second question
// AND the folder of rows.csv is empty
#[gpui_kit::test]
fn quitting_during_an_export_asks_once(cx: &mut TestAppContext) {
    let opening = open_endless(cx);
    let out = start_export(&opening, cx);
    let quit = |cx: &mut TestAppContext| {
        opening.with(cx, |window, cx| window.dispatch_action(Box::new(Quit), cx));
        cx.run_until_parked();
    };

    quit(cx);
    assert!(opening.is_asked(cx));
    opening.press("escape", cx);
    assert!(!opening.is_asked(cx));
    wait_for_export(&opening, cx);

    opening.with(cx, |window, cx| window.press("secondary-t", cx));
    opening.with(cx, |window, cx| window.input("select 1", cx));
    quit(cx);
    opening.press("enter", cx);

    wait_for_no_window(cx);
    assert_eq!(fs::read_dir(out.path()).unwrap().count(), 0);
}

// Closing the tab of a running export asks first.
// GIVEN an export of an endless view into rows.csv
// WHEN the user closes the tab and picks Cancel
// THEN the export still runs
// AND closing the tab again and picking Close removes the tab
// AND the window then closes without a question, and the folder of rows.csv is empty
#[gpui_kit::test]
fn closing_the_tab_of_an_export_asks(cx: &mut TestAppContext) {
    let opening = open_endless(cx);
    let out = start_export(&opening, cx);

    opening.with(cx, |window, cx| window.press("secondary-w", cx));
    assert!(opening.is_asked(cx));
    opening.press("escape", cx);
    wait_for_export(&opening, cx);

    opening.with(cx, |window, cx| window.press("secondary-w", cx));
    opening.press("enter", cx);
    assert!(!opening.sees("Stop export", cx));
    opening.with(cx, |window, cx| {
        window.dispatch_action(Box::new(CloseWindow), cx);
    });

    wait_for_no_window(cx);
    assert_eq!(fs::read_dir(out.path()).unwrap().count(), 0);
}

// Closing many tabs at once keeps the tab of a running export.
// GIVEN an export of an endless view into rows.csv, and a new query tab beside it
// WHEN the user picks "Close others" on the query tab
// THEN the export still runs in its tab
#[gpui_kit::test]
fn closing_other_tabs_keeps_an_export(cx: &mut TestAppContext) {
    let opening = open_endless(cx);
    let _out = start_export(&opening, cx);
    opening.with(cx, |window, cx| window.press("secondary-t", cx));

    opening.with(cx, |window, cx| {
        let tab = window.find_by_label("Query 1").bounds().center();
        click_at(window, tab, MouseButton::Right, cx);
    });
    for key in ["down", "down", "enter"] {
        opening.press(key, cx);
    }

    opening.go_to("orders", cx);
    wait_for_export(&opening, cx);
}

// Removing a connection says that its export stops, and asks nothing more.
// GIVEN an export of an endless view of the connection "till" into rows.csv
// WHEN the user removes the connection and confirms
// THEN the tab is gone with no second question
#[gpui_kit::test]
fn removing_a_connection_stops_its_export(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    rusqlite::Connection::open(opening.root.path().join("till.db"))
        .unwrap()
        .execute_batch(ENDLESS_ORDERS)
        .unwrap();
    opening.with(cx, |window, cx| window.click("refresh", cx));
    opening.wait_for_table("orders", cx);
    opening.press("enter", cx);
    let _out = start_export(&opening, cx);

    opening.remove_first_connection(cx);

    assert!(!opening.is_asked(cx));
    assert!(!opening.sees("Stop export", cx));
}

// A file the disk is still taking after the user agreed to close is no second question so soon.
// GIVEN an export into rows.csv, and another save of a file with that name that does not end
// WHEN the user closes the window and picks Close
// THEN nothing more is asked after 4 seconds
// AND after a minute more the window asks, because it still waits
#[gpui_kit::test]
fn a_slow_exported_file_is_not_asked_about_at_once(cx: &mut TestAppContext) {
    let opening = open_endless(cx);
    let _out = start_export(&opening, cx);
    let _slow = cx.update(|cx| cx.global::<Preferences>().saves.start("rows.csv"));

    opening.with(cx, |window, cx| {
        window.dispatch_action(Box::new(CloseWindow), cx);
    });
    assert!(opening.is_asked(cx));
    opening.press("enter", cx);
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(4));

    assert!(!opening.is_asked(cx));
    cx.executor().advance_clock(Duration::from_secs(61));
    assert!(opening.is_asked(cx));
}

// Saves the shown table, with the path still to be picked in the dialog of the system
fn ask_for_path(opening: &Opening, cx: &mut TestAppContext) {
    opening.wait_for("rows", cx, |window| {
        !window.find_all_by_label("row").is_empty()
    });
    opening.with(cx, |window, cx| window.click("export-button", cx));
    opening.with(cx, |window, cx| window.click("export-save", cx));
    opening.with(cx, |_, _| {});
}

// The answer to a question covers only the exports it names.
// GIVEN an export of an endless view into rows.csv, and another view waiting for its path
// WHEN the user closes the window, then picks the path late.csv, then picks Close
// THEN the window asks again, about the export that began later
// AND after Close it is gone, with both folders empty
#[gpui_kit::test]
fn an_export_begun_during_the_question_is_asked_about(cx: &mut TestAppContext) {
    let opening = open_endless(cx);
    rusqlite::Connection::open(opening.root.path().join("till.db"))
        .unwrap()
        .execute_batch("create view payments as select * from orders")
        .unwrap();
    opening.with(cx, |window, cx| window.click("refresh", cx));
    let out = start_export(&opening, cx);
    opening.wait_for_table("payments", cx);
    opening.press("enter", cx);
    ask_for_path(&opening, cx);
    let late = tempfile::tempdir().unwrap();

    opening.with(cx, |window, cx| {
        window.dispatch_action(Box::new(CloseWindow), cx);
    });
    assert!(opening.is_asked(cx));
    let path = late.path().join("late.csv");
    cx.simulate_new_path_selection(|_| Some(path));
    wait_for_export(&opening, cx);
    opening.press("enter", cx);

    assert!(opening.is_asked(cx));
    opening.press("enter", cx);
    wait_for_no_window(cx);
    assert_eq!(fs::read_dir(out.path()).unwrap().count(), 0);
    assert_eq!(fs::read_dir(late.path()).unwrap().count(), 0);
}

// An export that begins while "Remove" is asked about still asks for itself.
// GIVEN a table of the connection "till" waiting for the path of its export
// WHEN the user asks to remove the connection, picks the path, and confirms
// THEN the window asks about the export
#[gpui_kit::test]
fn an_export_begun_during_a_removal_is_asked_about(cx: &mut TestAppContext) {
    let opening = open(SQLITE_FILE, cx);
    rusqlite::Connection::open(opening.root.path().join("till.db"))
        .unwrap()
        .execute_batch(ENDLESS_ORDERS)
        .unwrap();
    opening.with(cx, |window, cx| window.click("refresh", cx));
    opening.wait_for_table("orders", cx);
    opening.press("enter", cx);
    ask_for_path(&opening, cx);
    let out = tempfile::tempdir().unwrap();

    opening.with(cx, |window, cx| click(window, 79., MouseButton::Right, cx));
    for key in ["up", "enter"] {
        opening.press(key, cx);
    }
    assert!(opening.is_asked(cx));
    let path = out.path().join("rows.csv");
    cx.simulate_new_path_selection(|_| Some(path));
    wait_for_export(&opening, cx);
    opening.press("enter", cx);

    wait_until("no question about the export", || {
        cx.run_until_parked();
        opening.is_asked(cx)
    });
    opening.press("enter", cx);
    assert!(!opening.sees("Stop export", cx));
}
