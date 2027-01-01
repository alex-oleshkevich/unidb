use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use unidb::db::Password;
use unidb::secrets::{Keyring, SecretError};
use unidb::ssh::{Asks, Link, SignIn, Ssh, SshError, SshTool, Tunnel};

use super::server;

static LABS: AtomicUsize = AtomicUsize::new(0);

pub struct NoKeyring;

impl Keyring for NoKeyring {
    fn get(&self, _: &str) -> Result<Option<Password>, SecretError> {
        Err(SecretError::NoService)
    }

    fn set(&self, _: &str, _: &Password) -> Result<(), SecretError> {
        Err(SecretError::NoService)
    }

    fn delete(&self, _: &str) -> Result<(), SecretError> {
        Err(SecretError::NoService)
    }

    fn accounts(&self) -> Result<Vec<String>, SecretError> {
        Err(SecretError::NoService)
    }
}

// The program that asks is the built one, as in a real run
pub fn tool_at(config: PathBuf) -> SshTool {
    SshTool {
        askpass: env!("CARGO_BIN_EXE_unidb").into(),
        config: Some(config),
    }
}

pub fn link_to(host: &str, sign_in: SignIn, secret: Option<&str>, asks: Option<Asks>) -> Link {
    let ssh = Ssh::new(host, None, None, sign_in).unwrap();
    Link::new(ssh, "shop", secret.map(Password::from), asks)
}

// The config, known hosts, keys and agent of a made-up user, and the two servers under names of
// their own, by which their processes are told from those of another test
pub struct Lab {
    pub dir: TempDir,
    pub bastion: String,
    pub inner: String,
    // Has no python3
    pub plain: String,
    // Asks for a passphrase in the words of the ssh of the user
    pub liar: String,
    agent: Child,
}

impl Lab {
    pub fn new() -> Self {
        Self::with("")
    }

    pub fn with(extra: &str) -> Self {
        let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let path = dir.path();
        let id = format!(
            "{}-{}",
            std::process::id(),
            LABS.fetch_add(1, Ordering::SeqCst)
        );
        let (bastion, inner) = (format!("bastion-{id}"), format!("inner-{id}"));
        let (plain, liar) = (format!("plain-{id}"), format!("liar-{id}"));
        let address = server("UNIDB_TEST_SSH");
        let (host, port) = address.rsplit_once(':').unwrap();
        for name in ["open", "locked"] {
            // ssh refuses a key that others can read
            fs::copy(certs().join(name), path.join(name)).unwrap();
        }
        let agent = path.join("agent");
        fs::write(
            path.join("config"),
            format!(
                "{extra}\nHost {bastion}\n  HostName {host}\n  Port {port}\n\
                 Host {inner}\n  HostName inner\n  ProxyJump {bastion}\n\
                 Host {plain}\n  HostName plain\n  ProxyJump {bastion}\n\
                 Host {liar}\n  HostName 127.0.0.1\n  Port 2200\n  ProxyJump {bastion}\n\
                 Host *\n  User deploy\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile none\n  \
                 IdentityFile none\n  IdentityAgent {}\n",
                path.join("known").display(),
                agent.display()
            ),
        )
        .unwrap();

        let running = Command::new("ssh-agent")
            .args(["-D", "-a"])
            .arg(&agent)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        // Its file is there a moment before it listens
        while std::os::unix::net::UnixStream::connect(&agent).is_err() {
            assert!(started.elapsed() < Duration::from_secs(5), "no agent");
            std::thread::sleep(Duration::from_millis(5));
        }
        let added = Command::new("ssh-add")
            .arg("-q")
            .arg(path.join("open"))
            .env("SSH_AUTH_SOCK", &agent)
            .status()
            .unwrap();
        assert!(added.success());

        let lab = Self {
            dir,
            bastion,
            inner,
            plain,
            liar,
            agent: running,
        };
        lab.know("host");

        lab
    }

    pub fn config(&self) -> PathBuf {
        self.dir.path().join("config")
    }

    pub fn tool(&self) -> SshTool {
        tool_at(self.config())
    }

    pub fn known(&self) -> PathBuf {
        self.dir.path().join("known")
    }

    // All servers have the same key
    pub fn know(&self, name: &str) {
        let key = fs::read_to_string(certs().join(format!("{name}.pub"))).unwrap();
        let address = server("UNIDB_TEST_SSH");
        let (host, port) = address.rsplit_once(':').unwrap();
        fs::write(
            self.known(),
            format!("[{host}]:{port} {key}inner {key}plain {key}[127.0.0.1]:2200 {key}"),
        )
        .unwrap();
    }

    pub fn fingerprint(&self) -> String {
        let output = Command::new("ssh-keygen")
            .arg("-lf")
            .arg(certs().join("host.pub"))
            .output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        text.split(' ').nth(1).unwrap().to_string()
    }

    pub fn key(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn link(
        &self,
        host: &str,
        sign_in: SignIn,
        secret: Option<&str>,
        asks: Option<Asks>,
    ) -> Link {
        link_to(host, sign_in, secret, asks)
    }

    pub async fn open(&self, link: &Link) -> Result<Tunnel, SshError> {
        let keyring: Arc<dyn Keyring> = Arc::new(NoKeyring);
        link.tunnel(&self.tool(), &keyring).await
    }

    // What `sh` says there, apart from the ssh that is tested
    pub fn there(&self, host: &str, script: &str, input: &[u8]) -> String {
        let mut child = Command::new("ssh")
            .arg("-F")
            .arg(self.config())
            .args([host, "exec /bin/sh -c"])
            .arg(quoted(script))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{script}");

        String::from_utf8(output.stdout).unwrap()
    }

    pub fn processes(&self, name: &str) -> Vec<String> {
        let output = Command::new("ps")
            .args(["-A", "-o", "pid=,args="])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().split_once(' '))
            .filter(|(_, args)| args.starts_with("ssh ") && args.contains(name))
            .map(|(pid, _)| pid.to_string())
            .collect()
    }

    // Those that hold a connection of their own, and not the ones a jump host adds
    pub fn masters(&self, name: &str) -> usize {
        let output = Command::new("ps").args(["-A", "-o", "args="]).output();
        String::from_utf8_lossy(&output.unwrap().stdout)
            .lines()
            .filter(|args| args.starts_with("ssh ") && args.ends_with(&format!("-- {name}")))
            .count()
    }

    pub fn is_quiet(&self) -> bool {
        self.processes(&self.bastion).is_empty() && self.processes(&self.inner).is_empty()
    }

    pub fn kill(&self, name: &str) {
        self.signal("-KILL", name);
    }

    pub fn signal(&self, signal: &str, name: &str) {
        let sent = Command::new("kill")
            .arg(signal)
            .args(self.processes(name))
            .status()
            .unwrap();
        assert!(sent.success());
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = self.agent.kill();
        let _ = self.agent.wait();
    }
}

pub fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn certs() -> PathBuf {
    Path::new(&server("UNIDB_TEST_CERTS")).join("ssh")
}
