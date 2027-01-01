use std::path::Path;
use std::process::{Command, Stdio};

const PASSWORD: &str = "made-up-secret";
const ADDRESS: &str = "postgres://ann:made-up-secret@127.0.0.1:1/shop";

// Nothing of the user is in reach: no home, no session bus, no keyring
fn unidb(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_unidb"));
    command
        .env_clear()
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", home)
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .stdin(Stdio::null());
    command
}

// The password of an address is in no argument by the time the program talks to the desktop.
// GIVEN a desktop that notices a new client and does not answer it
// WHEN unidb starts with --db postgres://ann:made-up-secret@127.0.0.1:1/shop --ssh bastion
// THEN its arguments are --db - --ssh=bastion
// AND its environment does not hold the password
#[cfg(target_os = "linux")]
#[test]
fn a_running_program_does_not_show_the_password() {
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::time::Duration;

    let home = tempfile::tempdir().unwrap();
    let desktop = UnixListener::bind(home.path().join("wayland-test")).unwrap();
    let mut program = unidb(home.path())
        .env("WAYLAND_DISPLAY", "wayland-test")
        .args(["--db", ADDRESS, "--ssh", "bastion"])
        .spawn()
        .unwrap();

    let (arrived, client) = mpsc::channel();
    std::thread::spawn(move || arrived.send(desktop.accept()));
    let client = client.recv_timeout(Duration::from_secs(30));
    let read = |name| std::fs::read(format!("/proc/{}/{name}", program.id()));
    let (arguments, environment) = (read("cmdline"), read("environ"));
    program.kill().unwrap();
    program.wait().unwrap();

    client.unwrap().unwrap();
    let arguments = String::from_utf8(arguments.unwrap()).unwrap();
    let (_, arguments) = arguments.split_once('\0').unwrap();
    assert_eq!(arguments, "--db\0-\0--ssh=bastion\0");
    let environment = String::from_utf8(environment.unwrap()).unwrap();
    assert!(!environment.contains(PASSWORD));
}

// A refused command line does not repeat the password: started from a desktop, its errors go to
// the system journal.
// GIVEN an address with a password where unidb does not take one, or one it can not use
// WHEN unidb starts
// THEN it fails, and what it prints does not hold the password
#[test]
fn a_refused_address_is_not_repeated() {
    let long = format!("{ADDRESS}?{}", "x".repeat(4096));
    let refused: [&[&str]; 9] = [
        &[ADDRESS],
        &["shop", ADDRESS],
        &["shop", "--db", ADDRESS],
        &["--db", &long],
        &["--db", "postgres://ann:made-up-secret@127.0.0.1:port/shop"],
        &["--db", "oracle://ann:made-up-secret@127.0.0.1/shop"],
        &["--db", "ann:made-up-secret@127.0.0.1/shop"],
        &["--db", "host=127.0.0.1 user=ann password=made-up-secret"],
        &["--db", "shop.db", "--ssh", "ann:made-up-secret@bastion"],
    ];
    let home = tempfile::tempdir().unwrap();

    for arguments in refused {
        let output = unidb(home.path()).args(arguments).output().unwrap();
        let said = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(!said.is_empty());
        assert!(!said.contains(PASSWORD), "{said}");
    }
}
