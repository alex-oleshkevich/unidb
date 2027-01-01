mod common;

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::ssh::{self, Lab, NoKeyring, tool_at};
use common::{all, finish, server};
use secrecy::ExposeSecret as _;
use tokio::sync::mpsc;
use unidb::db::{Access, DbError, End, Password, Session, Target};
use unidb::secrets::{Keyring, SecretError, ssh_account};
use unidb::ssh::{Asks, Question, QuestionKind, SignIn, Ssh, SshError, Step, Tunnel};

const POSTGRES: &str = "postgres://postgres:test@postgres:5432/postgres?sslmode=require";
// "mysql" or "mariadb"
const MYSQL_NAME: &str = "UNIDB_TEST_MYSQL_NAME";
const PATIENCE: Duration = Duration::from_secs(10);

async fn session(tunnel: &Tunnel, address: &str) -> Result<Session, DbError> {
    let (mut target, password) = Target::parse(address).unwrap();
    target.hash_certificates();
    let tunnel = Some(tunnel.clone());
    Session::open_in(target, password, Access::ReadOnly, None, tunnel).await
}

async fn wait_until(what: &str, mut is_done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !is_done() {
        assert!(started.elapsed() < PATIENCE, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// Answers every question with the same words, and keeps what was asked
fn answering(answer: &'static str) -> (Asks, mpsc::UnboundedReceiver<(QuestionKind, String)>) {
    let (asks, mut questions) = mpsc::unbounded_channel::<Question>();
    let (seen, asked) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(question) = questions.recv().await {
            let _ = seen.send((question.kind, question.text.clone()));
            question.answer((!answer.is_empty()).then(|| Password::from(answer)));
        }
    });

    (asks, asked)
}

struct OneEntry(String);

impl Keyring for OneEntry {
    fn get(&self, account: &str) -> Result<Option<Password>, SecretError> {
        Ok((account == self.0).then(|| Password::from("test")))
    }

    fn set(&self, _: &str, _: &Password) -> Result<(), SecretError> {
        Err(SecretError::NoService)
    }

    fn delete(&self, _: &str) -> Result<(), SecretError> {
        Err(SecretError::NoService)
    }

    fn accounts(&self) -> Result<Vec<String>, SecretError> {
        Ok(vec![self.0.clone()])
    }
}

fn mysql() -> String {
    let name = server(MYSQL_NAME);

    format!("mysql://root:test@{name}:3306/shop?ssl-mode=REQUIRED")
}

fn refused(result: Result<Tunnel, SshError>) -> SshError {
    result.err().expect("it connected")
}

// Both databases are reached with each way to sign in, straight and through a jump host.
// GIVEN a key in an agent, a key with a passphrase, and a password
// WHEN PostgreSQL and MySQL are opened with TLS through "bastion", and through "inner" behind it
// THEN each answers a query
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn signs_in_each_way() {
    let lab = Lab::new();
    let locked = SignIn::Key(lab.key("locked"));
    for host in [&lab.bastion, &lab.inner] {
        for (sign_in, secret) in [
            (SignIn::Agent, None),
            (locked.clone(), Some("locked")),
            (SignIn::Password, Some("test")),
        ] {
            let link = lab.link(host, sign_in.clone(), secret, None);
            let tunnel = lab.open(&link).await.unwrap();
            assert_eq!(tunnel.host_key(), Some("ED25519"));
            for address in [POSTGRES, &mysql()] {
                let session = session(&tunnel, address).await.unwrap();
                let seen = all(&session, "select 1").await;
                assert_eq!(seen.texts(), [["1"]], "{host} {sign_in:?} {address}");
            }
        }
    }
}

// The key of a host nobody has seen is a question with its fingerprint.
// GIVEN no known hosts, and a config that takes any key, or any new one
// WHEN the user refuses the key, and later accepts it
// THEN the refusal ends the connecting at the host key and nothing is remembered
// AND the accepted key connects, and is not asked about again
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn asks_about_an_unknown_host() {
    let lab = Lab::with("StrictHostKeyChecking no");
    let new = Lab::with("StrictHostKeyChecking accept-new");
    for lab in [&new, &lab] {
        fs::write(lab.known(), "").unwrap();
        let (asks, mut asked) = answering("");
        let link = lab.link(&lab.bastion, SignIn::Agent, None, Some(asks));
        let error = refused(lab.open(&link).await);
        assert_eq!(error.step, Step::HostKey);
        let (kind, text) = asked.recv().await.unwrap();
        assert_eq!(kind, QuestionKind::HostKey);
        assert!(text.contains(&lab.fingerprint()), "{text}");
        assert_eq!(fs::read_to_string(lab.known()).unwrap(), "");
    }

    let (asks, mut asked) = answering("yes");
    let link = lab.link(&lab.bastion, SignIn::Agent, None, Some(asks));
    lab.open(&link).await.unwrap();
    assert!(asked.recv().await.is_some());

    let again = lab.link(&lab.bastion, SignIn::Agent, None, None);
    lab.open(&again).await.unwrap();
}

// A changed host key ends it, with no way around.
// GIVEN known hosts with another key for "bastion", and a config that turns the check off
// WHEN it is opened with a password, straight and as a jump host
// THEN it fails at the host key with the warning of ssh, and nobody is asked
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_changed_key_stops() {
    for extra in ["", "StrictHostKeyChecking no"] {
        let lab = Lab::with(extra);
        lab.know("other");
        for host in [&lab.bastion, &lab.inner] {
            let (asks, mut asked) = answering("yes");
            let link = lab.link(host, SignIn::Password, Some("test"), Some(asks));
            let error = refused(lab.open(&link).await);
            assert_eq!(error.step, Step::HostKey, "{error}");
            assert!(error.text.contains("IDENTIFICATION HAS CHANGED"), "{error}");
            assert!(asked.try_recv().is_err());
        }
    }
}

// A jump host never sees the password of the destination.
// GIVEN "inner" behind "bastion", both with a password, and the one of "inner" stored
// WHEN the tunnel opens
// THEN the user is asked once, for the password of "bastion"
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_jump_host_gets_no_stored_password() {
    let lab = Lab::with("PubkeyAuthentication no");
    let (asks, mut asked) = answering("test");
    let link = lab.link(&lab.inner, SignIn::Password, Some("test"), Some(asks));

    lab.open(&link).await.unwrap();

    let (kind, text) = asked.recv().await.unwrap();
    assert_eq!(kind, QuestionKind::Secret);
    assert!(text.contains("127.0.0.1"), "{text}");
    assert!(asked.try_recv().is_err());
}

// The passphrase of a key stays on this computer, whatever a server says.
// GIVEN a server that refuses the key and asks for its passphrase in the words of ssh, and lets
// in whoever sends it
// WHEN it is opened with the key and its stored passphrase
// THEN the person is asked, the words are told to be of the server, and it does not connect
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_server_does_not_get_the_passphrase() {
    let lab = Lab::new();
    let (asks, mut asked) = answering("");
    let link = lab.link(
        &lab.liar,
        SignIn::Key(lab.key("locked")),
        Some("locked"),
        Some(asks),
    );

    refused(lab.open(&link).await);

    let mut texts = Vec::new();
    while let Ok((_, text)) = asked.try_recv() {
        texts.push(text);
    }
    let lie = texts.last().unwrap();
    assert!(
        lie.starts_with("(deploy@127.0.0.1) Enter passphrase"),
        "{texts:?}"
    );
}

// A passphrase is not tried as a password.
// GIVEN a link of the agent and the usual keys, whose person typed the passphrase of a key
// WHEN the server refuses the key later and asks for a password
// THEN the person is asked for it, and nothing of a link like this goes to the keyring
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_typed_passphrase_is_no_password() {
    let lab = Lab::new();
    let config = |extra: &str| {
        let key = lab.key("locked");
        let text = fs::read_to_string(lab.config()).unwrap();
        let text = text
            .replace(
                "IdentityFile none",
                &format!("IdentityFile {}", key.display()),
            )
            .replace("IdentityAgent ", "IdentityAgent none\n  # ");
        fs::write(lab.key("own"), format!("{extra}\n{text}")).unwrap();
    };
    let tool = tool_at(lab.key("own"));
    let keyring: Arc<dyn Keyring> = Arc::new(NoKeyring);
    let (asks, mut questions) = mpsc::unbounded_channel::<Question>();
    let link = lab.link(&lab.bastion, SignIn::Agent, None, Some(asks));

    config("");
    let (tunnel, ()) = tokio::join!(link.tunnel(&tool, &keyring), async {
        let question = questions.recv().await.unwrap();
        assert!(question.text.starts_with("Enter passphrase"));
        question.answer(Some("locked".into()));
    });
    drop(tunnel.unwrap());
    assert!(link.secret().is_none());

    lab.kill(&lab.bastion);
    wait_until("not broken", || {
        link.current()
            .is_some_and(|tunnel| tunnel.broken().is_some())
    })
    .await;
    link.retry();
    config("PubkeyAuthentication no");
    let (tunnel, ()) = tokio::join!(link.tunnel(&tool, &keyring), async {
        let question = questions.recv().await.unwrap();
        assert!(question.text.contains("password"), "{}", question.text);
        assert!(!question.was_refused);
        question.answer(None);
    });
    refused(tunnel);
}

// The keyring gives a password to the place it was stored for, and to no other.
// GIVEN the password of "bastion" in the keyring, or typed before
// WHEN "bastion" is opened, and then the same name leads somewhere else
// THEN the first signs in without a question, and the second asks
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_stored_password_belongs_to_one_place() {
    let lab = Lab::new();
    let ssh = Ssh::new(&lab.bastion, None, None, SignIn::Password).unwrap();
    let to = lab.tool().resolve(&ssh).await.unwrap();
    let keyring: Arc<dyn Keyring> = Arc::new(OneEntry(ssh_account(&ssh, &to)));

    let link = lab.link(&lab.bastion, SignIn::Password, None, None);
    link.tunnel(&lab.tool(), &keyring).await.unwrap();
    let (asks, mut asked_again) = answering("");
    let typed = lab.link(&lab.bastion, SignIn::Password, Some("test"), Some(asks));
    lab.open(&typed).await.unwrap();
    lab.kill(&lab.bastion);
    wait_until("not broken", || {
        let tunnel = typed.current().unwrap();
        tunnel.broken().is_some()
    })
    .await;

    for file in [lab.config(), lab.known()] {
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace("127.0.0.1", "localhost")).unwrap();
    }
    let (asks, mut asked) = answering("");
    let link = lab.link(&lab.bastion, SignIn::Password, None, Some(asks));
    refused(link.tunnel(&lab.tool(), &keyring).await);
    let (_, text) = asked.try_recv().unwrap();
    assert!(text.contains("@localhost's password"), "{text}");
    typed.retry();
    refused(lab.open(&typed).await);
    let (_, text) = asked_again.try_recv().unwrap();
    assert!(text.contains("@localhost's password"), "{text}");
}

// A one-time password is not the password.
// GIVEN a server that asks for the password and then for a one-time password
// WHEN the password is known and the person types the code
// THEN only the code is asked for, nothing is told to be refused, and the password is kept
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_code_does_not_replace_the_password() {
    let lab = Lab::with("Host liar-*\n  User coder");
    let (asks, mut questions) = mpsc::unbounded_channel::<Question>();
    let link = lab.link(&lab.liar, SignIn::Password, Some("test"), Some(asks));

    let (tunnel, ()) = tokio::join!(lab.open(&link), async {
        let question = questions.recv().await.unwrap();
        assert!(question.text.contains("One-time"), "{}", question.text);
        assert!(!question.was_refused);
        question.answer(Some("123456".into()));
    });

    tunnel.unwrap();
    assert!(
        link.secret()
            .is_some_and(|secret| secret.expose_secret() == "test")
    );
}

// Reconnect helps when ssh is there and nothing comes through it, as after a sleep.
// GIVEN a session through a tunnel, whose ssh stops without an end
// WHEN a new session gets no answer, and the user reconnects
// THEN another ssh signs in and the server answers
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_silent_tunnel_is_replaced() {
    let lab = Lab::new();
    let link = lab.link(&lab.bastion, SignIn::Agent, None, None);
    let tunnel = lab.open(&link).await.unwrap();
    session(&tunnel, POSTGRES).await.unwrap();

    lab.signal("-STOP", &lab.bastion);
    assert!(session(&tunnel, POSTGRES).await.is_err());
    link.retry();

    let tunnel = lab.open(&link).await.unwrap();
    session(&tunnel, POSTGRES).await.unwrap();
}

// A refused password is told at the sign in, and a typed one is kept for the next time.
// GIVEN a wrong stored password
// WHEN nobody can be asked, and then when the user types the right one
// THEN the first fails at the sign in with the words of ssh and without the password
// AND the second connects and keeps what was typed
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_wrong_password_fails_the_sign_in() {
    let lab = Lab::new();
    let link = lab.link(&lab.bastion, SignIn::Password, Some("wrong-secret"), None);
    let error = refused(lab.open(&link).await);
    assert_eq!(error.step, Step::SignIn, "{error}");
    assert!(!format!("{error:?} {link:?}").contains("wrong-secret"));

    let (asks, _asked) = answering("test");
    let link = lab.link(
        &lab.bastion,
        SignIn::Password,
        Some("wrong-secret"),
        Some(asks),
    );
    lab.open(&link).await.unwrap();
    assert!(
        link.secret()
            .is_some_and(|secret| secret.expose_secret() == "test")
    );
}

// Neither password is in the arguments or the environment of a process.
// GIVEN a tunnel that signed in with a password
// WHEN every process of this user is looked at
// THEN ssh is among them, and none shows the password
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn no_process_shows_the_password() {
    if !cfg!(target_os = "linux") {
        return;
    }
    let lab = Lab::new();
    let link = lab.link(&lab.bastion, SignIn::Password, Some("test"), None);
    let _tunnel = lab.open(&link).await.unwrap();

    let ids = lab.processes(&lab.bastion);
    assert!(!ids.is_empty());
    for id in ids {
        for file in ["cmdline", "environ"] {
            let text = fs::read(format!("/proc/{id}/{file}")).unwrap();
            let text = String::from_utf8_lossy(&text).into_owned();
            let is_shown = text
                .split('\0')
                .any(|part| part == "test" || part.ends_with("=test"));
            assert!(!is_shown, "{file}");
        }
    }
}

// A port that nobody listens on is told in the words of ssh.
// GIVEN a tunnel to "bastion"
// WHEN a database is opened on a closed port, on both engines
// THEN the error names the place and says that the connection was refused
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn names_a_refused_database() {
    let lab = Lab::new();
    let link = lab.link(&lab.bastion, SignIn::Agent, None, None);
    let tunnel = lab.open(&link).await.unwrap();
    for address in [
        "postgres://a:b@postgres:1/shop?sslmode=disable",
        "mysql://a:b@postgres:1/shop?ssl-mode=DISABLED",
    ] {
        let error = session(&tunnel, address).await.err().unwrap();
        assert!(error.message.contains("postgres:1"), "{error:?}");
        assert!(error.message.contains("refused"), "{error:?}");
    }
}

// The certificate is checked against the name of the database server, not of the tunnel.
// GIVEN servers with a certificate for "postgres" and "mysql", which have other names too
// WHEN each is opened with verification by its name, and by another name of the same server
// THEN the first connects, and the second is refused
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn checks_the_certificate_by_the_server_name() {
    let lab = Lab::new();
    let ca = PathBuf::from(server("UNIDB_TEST_CERTS")).join("ca.pem");
    let link = lab.link(&lab.bastion, SignIn::Agent, None, None);
    let tunnel = lab.open(&link).await.unwrap();
    let name = server(MYSQL_NAME);
    let (host, other) = (format!("{name}:3306"), format!("{name}-database:3306"));
    for (scheme, user, host, other, database) in [
        (
            "postgres",
            "postgres",
            "postgres:5432",
            "database:5432",
            "postgres",
        ),
        ("mysql", "root", &host, &other, "shop"),
    ] {
        let address = |host| {
            let ca = ca.display();
            format!("{scheme}://{user}:test@{host}/{database}?sslmode=verify-full&sslrootcert={ca}")
        };
        let verified = session(&tunnel, &address(host)).await;
        assert!(verified.is_ok(), "{:?}", verified.err());
        let error = session(&tunnel, &address(other)).await.err().unwrap();
        assert!(
            error.message.to_lowercase().contains("certificate"),
            "{error:?}"
        );
    }
}

// Stopping a query goes through the tunnel too.
// GIVEN a statement that sleeps, on both engines
// WHEN it is cancelled
// THEN it ends as cancelled at once, and the session answers the next one
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn cancels_through_the_tunnel() {
    let lab = Lab::new();
    let link = lab.link(&lab.bastion, SignIn::Agent, None, None);
    let tunnel = lab.open(&link).await.unwrap();
    for (address, sleep) in [
        (POSTGRES, "select pg_sleep(60)"),
        (&mysql(), "select sleep(60) from information_schema.tables"),
    ] {
        let session = session(&tunnel, address).await.unwrap();
        let mut run = session.run(sleep, 10);
        tokio::time::sleep(Duration::from_millis(500)).await;
        run.cancel();
        let seen = tokio::time::timeout(PATIENCE, finish(&mut run))
            .await
            .unwrap();
        assert!(matches!(seen.end, Some(End::Cancelled)), "{seen:?}");
        let seen = all(&session, "select 1").await;
        assert_eq!(seen.texts(), [["1"]], "{sleep}: {seen:?}");
    }
}

// The port of the bridge for MySQL answers this program only.
// GIVEN a MySQL session through a tunnel
// WHEN another process connects to every port this one listens on
// THEN it gets the end of the stream, and not the greeting of the server
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn the_bridge_turns_strangers_away() {
    if !cfg!(target_os = "linux") {
        return;
    }
    let lab = Lab::new();
    let link = lab.link(&lab.bastion, SignIn::Agent, None, None);
    let tunnel = lab.open(&link).await.unwrap();
    let session = session(&tunnel, &mysql()).await.unwrap();

    let ports = listening();
    assert!(!ports.is_empty());
    for port in ports {
        let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port}; timeout 5 head -c 1 <&3 | wc -c");
        let output = Command::new("bash").args(["-c", &script]).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "0",
            "{port}"
        );
    }
    assert_eq!(all(&session, "select 1").await.texts(), [["1"]]);
}

fn listening() -> Vec<u16> {
    let own: Vec<String> = fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter_map(|file| fs::read_link(file.path()).ok())
        .filter_map(|link| {
            let link = link.to_str()?;
            Some(
                link.strip_prefix("socket:[")?
                    .strip_suffix(']')?
                    .to_string(),
            )
        })
        .collect();

    fs::read_to_string("/proc/self/net/tcp")
        .unwrap()
        .lines()
        .skip(1)
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            let is_own = parts[3] == "0A" && own.iter().any(|inode| inode == parts[9]);
            let (_, port) = parts[1].split_once(':')?;
            is_own.then(|| u16::from_str_radix(port, 16).unwrap())
        })
        .collect()
}

// A tunnel that breaks stays broken until the user asks for a new one.
// GIVEN a session through a tunnel
// WHEN ssh is killed
// THEN the next session fails, and so does the one after it, without a new sign in
// AND after a retry the database answers again
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_broken_tunnel_waits_for_the_user() {
    let lab = Lab::new();
    let link = lab.link(&lab.bastion, SignIn::Agent, None, None);
    let tunnel = lab.open(&link).await.unwrap();
    let open = session(&tunnel, POSTGRES).await.unwrap();

    lab.kill(&lab.bastion);
    let reason = tokio::time::timeout(PATIENCE, tunnel.wait_broken()).await;
    let reason = reason.unwrap().expect("no reason");
    let seen = all(&open, "select 1").await;
    assert!(seen.error().connection_lost, "{seen:?}");
    for _ in 0..2 {
        assert_eq!(refused(lab.open(&link).await).text, reason);
    }

    link.retry();
    let tunnel = lab.open(&link).await.unwrap();
    let session = session(&tunnel, POSTGRES).await.unwrap();
    assert_eq!(all(&session, "select 1").await.texts(), [["1"]]);
}

// Several tabs that connect at once share one ssh.
// GIVEN a link that nobody has used
// WHEN four callers ask for its tunnel at the same time
// THEN one ssh serves them, and it is gone with the last of them
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn sessions_share_one_ssh() {
    let lab = Lab::new();
    let link = lab.link(&lab.inner, SignIn::Agent, None, None);
    let (a, b, c, d) = tokio::join!(
        lab.open(&link),
        lab.open(&link),
        lab.open(&link),
        lab.open(&link)
    );
    let tunnels = [a, b, c, d].map(|tunnel| tunnel.unwrap());
    assert_eq!(lab.masters(&lab.inner), 1);

    drop(tunnels);
    assert_eq!(lab.masters(&lab.inner), 1);
    drop(link);
    wait_until("ssh is still there", || lab.is_quiet()).await;
}

const CRASH: &str = "UNIDB_TEST_CRASH";

// Nothing is left of a tunnel when the program is killed.
// GIVEN another process with an open tunnel through a jump host, and one that still asks
// WHEN each is killed with SIGKILL
// THEN no ssh, no watchdog and no folder of theirs is left
#[test]
#[ignore = "needs a server"]
fn a_killed_program_leaves_nothing() {
    if let Ok(root) = std::env::var(CRASH) {
        hold_a_tunnel(&root);
    }

    for state in ["open", "asking"] {
        let lab = Lab::new();
        if state == "asking" {
            fs::write(lab.known(), "").unwrap();
        }
        let sockets = lab.dir.path().join("run");
        fs::create_dir(&sockets).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "a_killed_program_leaves_nothing"])
            .args(["--include-ignored", "--nocapture"])
            .env(
                CRASH,
                format!("{state} {} {}", lab.inner, lab.config().display()),
            )
            .env("XDG_RUNTIME_DIR", &sockets)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let is_ready = lines
            .map_while(Result::ok)
            .any(|line| line.contains("READY"));
        assert!(is_ready, "{state}");
        assert_eq!(fs::read_dir(&sockets).unwrap().count(), 1);
        assert!(!lab.is_quiet());

        child.kill().unwrap();
        child.wait().unwrap();

        let started = Instant::now();
        while !lab.is_quiet() || fs::read_dir(&sockets).unwrap().count() > 0 {
            assert!(started.elapsed() < PATIENCE, "{state}: something is left");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn hold_a_tunnel(what: &str) -> ! {
    let parts: Vec<&str> = what.splitn(3, ' ').collect();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let (asks, mut questions) = mpsc::unbounded_channel::<Question>();
        let link = ssh::link_to(parts[1], SignIn::Agent, None, Some(asks));
        let keyring: Arc<dyn unidb::secrets::Keyring> = Arc::new(ssh::NoKeyring);
        let tool = ssh::tool_at(parts[2].into());
        let opening = tokio::spawn(async move { link.tunnel(&tool, &keyring).await.unwrap() });
        let mut kept = (None, None);
        if parts[0] == "open" {
            kept.0 = Some(opening.await.unwrap());
        } else {
            kept.1 = questions.recv().await;
            assert!(kept.1.is_some());
        }
        println!("READY");
        std::future::pending::<()>().await;
    });
    unreachable!()
}
