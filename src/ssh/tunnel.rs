use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::net::Ipv6Addr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, BufReader};
use tokio::net::UnixListener;
use tokio::process::{Child, ChildStderr, ChildStdin, Command};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};

use super::askpass::{Asked, Askpass, SOCKET, Secret, plain};
use super::tool::{Resolved, arguments};
use super::{Asks, Destination, Ssh, SshError, SshTool, Step};

// The whole path of a socket has about a hundred bytes, and `ssh` adds 17 while it makes one
const MAX_DIR_BYTES: usize = 60;
const LOOK_AGAIN: Duration = Duration::from_millis(20);
// With no word from `ssh` and no question that waits for a person
const SILENCE: Duration = Duration::from_secs(40);
const FORWARD_TIMEOUT: Duration = Duration::from_secs(10);
// How long the reason for a closed connection may come after it
const REASON_WAIT: Duration = Duration::from_millis(500);
const MAX_LINE_BYTES: usize = 2_000;
// The warning about a changed host key has 14
const MAX_LINES: usize = 20;

// Shares one signed-in `ssh`. The last clone that goes ends it
#[derive(Clone)]
pub struct Tunnel(Arc<Inner>);

struct Inner {
    dir: PathBuf,
    // As the user calls it
    host: String,
    // Of the processes that end with the tunnel
    group: i32,
    destination: Destination,
    host_key: Option<String>,
    signed_in_after: Duration,
    log: Arc<Log>,
    broken: watch::Receiver<Option<String>>,
    // `ssh` is there, but nothing comes through it
    is_silent: AtomicBool,
    forwards: tokio::sync::Mutex<HashMap<String, PathBuf>>,
    // Dropped with the last clone
    _in_use: watch::Sender<()>,
}

// What `ssh` has said so far
#[derive(Default)]
struct Log {
    said: Mutex<Said>,
    refused: watch::Sender<(u64, String)>,
}

#[derive(Default)]
struct Said {
    lines: VecDeque<String>,
    // The host whose key was accepted last, and the kind of the key
    known: Option<(String, String)>,
    signed_in: Option<String>,
    at: Option<Instant>,
}

impl Log {
    fn said(&self) -> MutexGuard<'_, Said> {
        self.said.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn hear(&self, line: &str) {
        let line = plain(line.trim_end());
        let mut said = self.said();
        said.at = Some(Instant::now());

        if let Some(known) = accepted_key(&line) {
            said.known = Some(known);
        } else if let Some(rest) = line.strip_prefix("Authenticated to ") {
            said.signed_in = rest.split(' ').next().map(str::to_string);
        } else if let Some(reason) = refused_channel(&line) {
            self.refused
                .send_modify(|(count, last)| (*count, *last) = (*count + 1, reason.to_string()));
        } else if is_for_people(&line) {
            said.lines.push_back(line);
            if said.lines.len() > MAX_LINES {
                said.lines.pop_front();
            }
        }
    }

    fn text(&self) -> String {
        readable(self.said().lines.iter().map(String::as_str))
    }
}

// Host 'bastion' is known and matches the ED25519 host key.
// Warning: Permanently added 'bastion' (ED25519) to the list of known hosts.
fn accepted_key(line: &str) -> Option<(String, String)> {
    let (name, kind) = if let Some(rest) = line.strip_prefix("debug1: Host '") {
        rest.split_once("' is known and matches the ")?
    } else {
        line.strip_prefix("Warning: Permanently added '")?
            .split_once("' (")?
    };
    let kind = kind.split([' ', ')']).next()?;

    Some((name.to_lowercase(), kind.to_string()))
}

// channel 3: open failed: connect failed: Connection refused
fn refused_channel(line: &str) -> Option<&str> {
    line.strip_prefix("channel ")?
        .split_once(": open failed: ")
        .map(|(_, reason)| reason)
}

// What only -v says
const NOISE: [&str; 6] = [
    "debug1: ",
    "debug2: ",
    "debug3: ",
    "OpenSSH_",
    "Transferred: ",
    "Bytes per second: ",
];

fn is_for_people(line: &str) -> bool {
    !line.trim().is_empty()
        && !NOISE.iter().any(|start| line.starts_with(start))
        && !line.chars().all(|next| next == '@')
}

// What is left of the output of `ssh -v` for a person to read
pub(super) fn readable<'a>(lines: impl Iterator<Item = &'a str>) -> String {
    let lines: Vec<String> = lines
        .filter(|line| is_for_people(line))
        .map(|line| plain(line.trim_matches(['@', ' ', '\r'])))
        .collect();
    let first = lines.len().saturating_sub(MAX_LINES);

    lines[first..].join("\n")
}

// Ends `ssh` with everything it started when this program is gone, however it ended. The group
// has only what belongs to the tunnel, and `sh` waits in it for the end of a pipe
struct Watchdog {
    child: Child,
    alive: ChildStdin,
    group: i32,
}

impl Watchdog {
    fn new(dir: &Path) -> std::io::Result<Self> {
        let mut child = Command::new("/bin/sh")
            .args(["-c", r#"read -r _; /bin/rm -rf -- "$1"; kill -9 0"#, "sh"])
            .arg(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let gone = || std::io::Error::other("the watchdog did not start");
        let alive = child.stdin.take().ok_or_else(gone)?;
        let group = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .ok_or_else(gone)?;

        Ok(Self {
            child,
            alive,
            group,
        })
    }
}

impl Tunnel {
    pub(super) async fn open(
        tool: &SshTool,
        ssh: &Ssh,
        resolved: Resolved,
        about: &str,
        asks: Option<Asks>,
        secret: Option<Secret>,
    ) -> Result<(Self, Option<Secret>), SshError> {
        let started = Instant::now();
        let failed = |error: std::io::Error| SshError {
            step: Step::HostKey,
            text: format!("cannot start ssh: {error}"),
        };
        let dir = private_dir().map_err(failed)?;
        let path = dir.path().to_path_buf();
        let config = path.join("config");
        fs::write(&config, &resolved.config).map_err(failed)?;
        let asking = path.join("ask");
        let listener = UnixListener::bind(&asking).map_err(failed)?;

        // First: were this program to end right here, nothing would be left
        let watchdog = Watchdog::new(&path).map_err(failed)?;
        let mut child = Command::new("ssh")
            .arg("-F")
            .arg(&config)
            .args(["-v", "-N", "-T", "-M", "-S"])
            .arg(path.join("control"))
            // Ports of the user's own config would be taken from their terminal
            .args(["-o", "ClearAllForwardings=yes", "-o", "ControlPersist=no"])
            .args(arguments(ssh))
            .env("SSH_ASKPASS", &tool.askpass)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env(SOCKET, &asking)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(watchdog.group)
            .spawn()
            .map_err(failed)?;
        let log = Arc::new(Log::default());
        let reading = child
            .stderr
            .take()
            .map(|stderr| tokio::spawn(listen(stderr, log.clone())));
        let askpass = Askpass::new(
            listener,
            Asked {
                about: about.to_string(),
                asks,
                sign_in: ssh.sign_in.clone(),
                secret,
                destination_pid: child.id().unwrap_or_default(),
            },
        );

        let is_ready = wait_ready(&mut child, &path.join("control"), &log, &askpass).await;
        let waited = match is_ready {
            Ok(waited) => waited,
            Err(reason) => {
                drop(watchdog.alive);
                let _ = child.wait().await;
                // Its last words are still in the pipe, unless something it started has kept it
                if let Some(reading) = reading {
                    let _ = timeout(REASON_WAIT, reading).await;
                }
                let step = failed_step(&log, &resolved, &askpass);
                let text = match reason {
                    Failure::Ended(status) => Some(log.text())
                        .filter(|text| !text.is_empty())
                        .unwrap_or_else(|| ended(status)),
                    Failure::Refused => "ssh asked for an answer and got none".to_string(),
                    Failure::Silent => "ssh did not answer in time".to_string(),
                };
                return Err(SshError { step, text });
            }
        };
        log.said().lines.clear();

        let typed = {
            let mut answers = askpass
                .answers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            answers.typed.take()
        };
        let host_key = log.said().known.take().map(|(_, kind)| kind);
        let in_use = watch::Sender::new(());
        let group = watchdog.group;
        let (told, broken) = watch::channel(None);
        tokio::spawn(watch_over(
            child,
            watchdog,
            dir,
            in_use.subscribe(),
            log.clone(),
            told,
        ));

        let tunnel = Self(Arc::new(Inner {
            dir: path,
            host: ssh.host(),
            group,
            destination: resolved.destination,
            host_key,
            signed_in_after: started.elapsed().saturating_sub(waited),
            log,
            broken,
            is_silent: AtomicBool::new(false),
            forwards: Default::default(),
            _in_use: in_use,
        }));

        Ok((tunnel, typed))
    }

    pub fn destination(&self) -> &Destination {
        &self.0.destination
    }

    pub fn host(&self) -> &str {
        &self.0.host
    }

    // ED25519, when `ssh` named it
    pub fn host_key(&self) -> Option<&str> {
        self.0.host_key.as_deref()
    }

    pub fn signed_in_after(&self) -> Duration {
        self.0.signed_in_after
    }

    // The last words of `ssh`, once it has ended
    pub fn broken(&self) -> Option<String> {
        self.0.broken.borrow().clone()
    }

    // After a sleep or on another network `ssh` can wait for minutes before it gives up
    pub(crate) fn set_silent(&self, is_silent: bool) {
        self.0.is_silent.store(is_silent, Ordering::Relaxed);
    }

    pub(super) fn is_silent(&self) -> bool {
        self.0.is_silent.load(Ordering::Relaxed)
    }

    // Holds nothing of the tunnel. None when the program ended it itself
    pub fn wait_broken(&self) -> impl Future<Output = Option<String>> + Send + use<> {
        let mut broken = self.0.broken.clone();

        async move {
            broken
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|reason| reason.clone())
        }
    }

    // A socket only this user can open, which leads to the port as the far end sees it
    pub async fn forward(&self, host: &str, port: u16) -> Result<PathBuf, SshError> {
        let failed = |text: String| SshError {
            step: Step::Database,
            text,
        };
        let to = far_end(host, port).ok_or_else(|| failed(format!("{host:?} is not a host")))?;
        // Held while asking, so that a second caller finds the socket
        let mut forwards = self.0.forwards.lock().await;
        if let Some(socket) = forwards.get(&to) {
            return Ok(socket.clone());
        }

        let socket = self.0.dir.join(format!("to{}", forwards.len()));
        let mut spec = OsString::from(&socket);
        spec.push(":");
        spec.push(&to);
        let output = Command::new("ssh")
            .args(["-F", "none", "-S"])
            .arg(self.0.dir.join("control"))
            .args(["-O", "forward", "-L"])
            .arg(spec)
            // The control socket knows the way, but `ssh` wants a name
            .arg("tunnel")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        let output = timeout(FORWARD_TIMEOUT, output)
            .await
            .map_err(|_| {
                self.set_silent(true);
                failed("ssh did not answer in time".to_string())
            })?
            .map_err(|error| failed(format!("cannot start ssh: {error}")))?;
        if !output.status.success() {
            let said = String::from_utf8_lossy(&output.stderr);
            let text = self.broken().unwrap_or_else(|| readable(said.lines()));
            return Err(failed(text));
        }
        forwards.insert(to, socket.clone());

        Ok(socket)
    }

    // `ssh` hands the command to a shell on the server, so it is a constant of this program, and
    // what the user or a file names goes through the input
    pub(crate) fn run(&self, command: &'static str) -> Result<Child, SshError> {
        let failed = |text: String| SshError {
            step: Step::Database,
            text,
        };
        if let Some(reason) = self.broken() {
            return Err(failed(reason));
        }

        Command::new("ssh")
            .args(["-F", "none", "-S"])
            .arg(self.0.dir.join("control"))
            // Without the control socket it would look for a host of the name below
            .args(["-T", "-o", "ControlMaster=no", "-o", "ProxyCommand=false"])
            .args(["-o", "BatchMode=yes", "tunnel", command])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(self.0.group)
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| failed(format!("cannot start ssh: {error}")))
    }

    // To tell a refusal that comes later from the ones before
    pub(crate) fn refusals(&self) -> u64 {
        self.0.log.refused.borrow().0
    }

    // The database only sees a closed connection; why it closed, `ssh` knows
    pub(crate) async fn reason(&self, refusals: u64, place: Option<&str>) -> Option<String> {
        let mut refused = self.0.log.refused.subscribe();
        let refused = async {
            let last = refused
                .wait_for(|(count, _)| *count > refusals)
                .await
                .ok()
                .map(|last| last.1.clone());
            match last.zip(place) {
                Some((last, place)) => format!("{place} {last}"),
                None => std::future::pending().await,
            }
        };
        let broken = async {
            match self.wait_broken().await {
                Some(reason) => reason,
                None => std::future::pending().await,
            }
        };

        timeout(REASON_WAIT, async {
            tokio::select! {
                biased;
                reason = refused => plain(&reason),
                reason = broken => reason,
            }
        })
        .await
        .ok()
    }
}

// None for a name that would read as something else in host:port
fn far_end(host: &str, port: u16) -> Option<String> {
    if host.starts_with('/') {
        // The folder of a PostgreSQL socket
        let is_odd = |next: char| next.is_control() || matches!(next, ':' | '%' | '$');
        return (!host.contains(is_odd)).then(|| format!("{host}/.s.PGSQL.{port}"));
    }
    if host.parse::<Ipv6Addr>().is_ok() {
        return Some(format!("[{host}]:{port}"));
    }

    super::is_plain(host, "._-").then(|| format!("{host}:{port}"))
}

enum Failure {
    Ended(ExitStatus),
    Refused,
    Silent,
}

// The control socket appears when `ssh` has signed in. Gives the time a person took to answer
async fn wait_ready(
    child: &mut Child,
    control: &Path,
    log: &Log,
    askpass: &Askpass,
) -> Result<Duration, Failure> {
    let mut refused = askpass.refused.clone();
    let mut quiet_since = Instant::now();
    let mut waited = Duration::ZERO;
    loop {
        let looked_at = Instant::now();
        tokio::select! {
            biased;
            _ = refused.wait_for(|refused| *refused) => return Err(Failure::Refused),
            status = child.wait() => {
                return Err(status.map_or(Failure::Silent, Failure::Ended));
            }
            () = sleep(LOOK_AGAIN) => {}
        }
        if control.exists() {
            return Ok(waited);
        }
        if *askpass.waiting.borrow() > 0 {
            quiet_since = Instant::now();
            waited += looked_at.elapsed();
        }
        if let Some(at) = log.said().at {
            quiet_since = quiet_since.max(at);
        }
        if quiet_since.elapsed() > SILENCE {
            return Err(Failure::Silent);
        }
    }
}

fn failed_step(log: &Log, resolved: &Resolved, askpass: &Askpass) -> Step {
    let said = log.said();
    let is_own = |name: &String| {
        [&resolved.key_name, &resolved.destination.host]
            .into_iter()
            .any(|own| name == own || *name == format!("[{own}]:{}", resolved.destination.port))
    };
    let has_accepted = askpass
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .accepted_key;
    let is_known = said.known.as_ref().is_some_and(|(name, _)| is_own(name));

    if is_known || has_accepted || said.signed_in.as_ref().is_some_and(is_own) {
        Step::SignIn
    } else {
        Step::HostKey
    }
}

fn ended(status: ExitStatus) -> String {
    format!("ssh ended: {status}")
}

async fn watch_over(
    mut child: Child,
    watchdog: Watchdog,
    dir: TempDir,
    mut in_use: watch::Receiver<()>,
    log: Arc<Log>,
    told: watch::Sender<Option<String>>,
) {
    let Watchdog {
        child: mut guard,
        alive,
        ..
    } = watchdog;
    let ended_with = tokio::select! {
        status = child.wait() => Some(status),
        // Without it nothing would end `ssh` after a crash
        _ = guard.wait() => {
            let _ = child.start_kill();
            Some(child.wait().await)
        }
        // Nothing is ever sent, so this is the last clone that goes
        _ = in_use.changed() => None,
    };
    if let Some(status) = ended_with {
        // Its last words can still be in the pipe
        sleep(LOOK_AGAIN).await;
        let text = Some(log.text())
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| status.map_or_else(|error| error.to_string(), ended));
        told.send_replace(Some(text));
    }

    drop(alive);
    let _ = guard.wait().await;
    let _ = child.wait().await;
    drop(dir);
}

async fn listen(stderr: ChildStderr, log: Arc<Log>) {
    let mut stderr = BufReader::new(stderr);
    let mut line = Vec::new();
    while let Ok(byte) = stderr.read_u8().await {
        // A host can send a line without an end
        if byte != b'\n' {
            if line.len() < MAX_LINE_BYTES {
                line.push(byte);
            }
            continue;
        }
        log.hear(&String::from_utf8_lossy(&line));
        line.clear();
    }
}

// Other users can not enter it, so they reach neither the sockets nor the config
fn private_dir() -> std::io::Result<TempDir> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let parents = runtime
        .into_iter()
        .chain([std::env::temp_dir(), PathBuf::from("/tmp")]);
    // `ssh` puts the path of its config into a command for the jump host
    let fits = |path: &PathBuf| {
        path.is_absolute()
            && path.as_os_str().len() <= MAX_DIR_BYTES
            && path
                .to_str()
                .is_some_and(|path| super::is_plain(path, "/._-+"))
            && path.is_dir()
    };
    let parent = parents
        .into_iter()
        .find(fits)
        .ok_or_else(|| std::io::Error::other("no folder for its sockets"))?;

    tempfile::Builder::new()
        .prefix("unidb-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
}
