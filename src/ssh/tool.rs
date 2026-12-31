use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::timeout;

use super::hosts::hosts;
use super::tunnel::readable;
use super::{SignIn, Ssh, SshError, Step};

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HOPS: usize = 10;

// How this program starts the `ssh` of the system
#[derive(Clone, Debug, Default)]
pub struct SshTool {
    // Runs in place of a terminal when `ssh` asks for something: this program itself
    pub askpass: PathBuf,
    // In place of the configs of the user and the system
    pub config: Option<PathBuf>,
}

// Where `ssh -G` says the connection ends, with the user's config applied
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination {
    pub user: String,
    pub host: String,
    pub port: u16,
    pub jump: Option<String>,
}

pub(super) struct Resolved {
    pub destination: Destination,
    // How `ssh` calls the host when it talks about its key
    pub key_name: String,
    // The configs to read, and what stands before and after them
    pub config: String,
}

struct Answer {
    values: Vec<(String, String)>,
    // The configs it came from
    read: Vec<PathBuf>,
}

impl Answer {
    fn get(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(other, _)| other == name)
            .map(|(_, value)| value.as_str())
    }

    fn jump(&self) -> Option<&str> {
        self.get("proxyjump").filter(|jump| *jump != "none")
    }

    // A key nobody has looked at would let anybody in between read the password
    fn trusts_any_key(&self) -> bool {
        !matches!(
            self.get("stricthostkeychecking"),
            Some("ask" | "yes" | "true")
        )
    }
}

pub(super) fn arguments(ssh: &Ssh) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = Vec::new();
    let mut add = |all: &[&str]| arguments.extend(all.iter().map(OsString::from));
    if let Some(user) = &ssh.user {
        add(&["-l", user]);
    }
    if let Some(port) = ssh.port {
        add(&["-p", &port.to_string()]);
    }
    if let Some(jump) = &ssh.jump {
        add(&["-J", jump]);
    }
    match &ssh.sign_in {
        SignIn::Agent => {}
        SignIn::Key(path) => {
            // Not -i, which looks for the file by the escaped name
            let path = path.to_string_lossy().replace('%', "%%");
            add(&[
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "PasswordAuthentication=no",
                "-o",
                &format!("IdentityFile=\"{path}\""),
            ]);
        }
        SignIn::Password => add(&[
            "-o",
            "PubkeyAuthentication=no",
            "-o",
            "PreferredAuthentications=password,keyboard-interactive",
        ]),
    }
    arguments.extend(["--".into(), ssh.host.clone().into()]);

    arguments
}

impl SshTool {
    pub fn system() -> Self {
        Self {
            askpass: std::env::current_exe().unwrap_or_default(),
            config: None,
        }
    }

    // The names the user's config knows. It reads files, so it stays off the main thread
    pub fn hosts(&self) -> Vec<String> {
        let config = self.config.clone().or_else(|| {
            let home = std::env::home_dir()?;
            Some(home.join(".ssh/config"))
        });

        config.map_or_else(Vec::new, |config| hosts(&config))
    }

    pub async fn resolve(&self, ssh: &Ssh) -> Result<Destination, SshError> {
        self.resolved(ssh)
            .await
            .map(|resolved| resolved.destination)
    }

    pub(super) async fn resolved(&self, ssh: &Ssh) -> Result<Resolved, SshError> {
        let answer = ask(self.config.as_deref(), &arguments(ssh)).await?;
        // OpenSSH before 8.5 does not know the first option and stops: it does not tell the words
        // of a server from its own
        let mut config = String::from(
            "PermitRemoteOpen any\nControlMaster no\nControlPath none\nControlPersist no\n\
             ForwardAgent no\n",
        );
        if answer.get("forkafterauthentication").is_some() {
            config += "ForkAfterAuthentication no\n";
        }
        // The files these include are read again with them
        let files = match &self.config {
            Some(config) => vec![config],
            None => [".ssh/config", "ssh/ssh_config"]
                .iter()
                .filter_map(|end| answer.read.iter().find(|path| path.ends_with(end)))
                .collect(),
        };
        for file in files {
            config += &format!("Include \"{}\"\n", file.display());
        }
        // The first value counts, so these are for a config that says nothing
        config += "ConnectTimeout 15\nServerAliveInterval 15\n";

        // Asked again with the config the tunnel gets, so that the password belongs to the place
        // the tunnel goes to
        let file = tempfile::Builder::new()
            .prefix("unidb-")
            .tempfile()
            .and_then(|file| std::fs::write(file.path(), &config).map(|()| file))
            .map_err(|error| failed(format!("cannot start ssh: {error}")))?;
        let answer = ask(Some(file.path()), &arguments(ssh)).await?;
        if answer.trusts_any_key() || is_any_hop_loose(file.path(), &answer).await? {
            config.insert_str(0, "StrictHostKeyChecking ask\n");
        }
        let host = answer.get("hostname").unwrap_or(&ssh.host).to_lowercase();
        let port = answer.get("port").and_then(|port| port.parse().ok());

        Ok(Resolved {
            key_name: answer
                .get("hostkeyalias")
                .filter(|name| *name != "none")
                .map_or_else(|| host.clone(), str::to_lowercase),
            destination: Destination {
                user: answer.get("user").unwrap_or_default().to_string(),
                host,
                port: port.unwrap_or(22),
                jump: answer.jump().map(str::to_string),
            },
            config,
        })
    }
}

// Only the first hop is reached by its own config, the others through the one before
async fn is_any_hop_loose(config: &Path, answer: &Answer) -> Result<bool, SshError> {
    let mut jump = answer.jump().map(str::to_string);
    for _ in 0..MAX_HOPS {
        let Some(hops) = jump.take() else {
            return Ok(false);
        };
        for (index, hop) in hops.split(',').enumerate() {
            let hop = hop.strip_prefix("ssh://").unwrap_or(hop);
            // Too many, or a name in the user's own config that can not be asked about
            let hop = Ssh::new(hop, None, None, SignIn::Agent);
            let (Ok(hop), 0..MAX_HOPS) = (hop, index) else {
                return Ok(true);
            };
            let answer = ask(Some(config), &arguments(&hop)).await?;
            if answer.trusts_any_key() {
                return Ok(true);
            }
            if index == 0 {
                jump = answer.jump().map(str::to_string);
            }
        }
    }

    Ok(true)
}

fn failed(text: String) -> SshError {
    SshError {
        step: Step::HostKey,
        text,
    }
}

async fn ask(config: Option<&Path>, arguments: &[OsString]) -> Result<Answer, SshError> {
    let mut command = Command::new("ssh");
    if let Some(config) = config {
        command.arg("-F").arg(config);
    }
    command
        .args(["-v", "-G"])
        .args(arguments)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = timeout(RESOLVE_TIMEOUT, command.output())
        .await
        .map_err(|_| failed("ssh -G did not answer in time".to_string()))?
        .map_err(|error| failed(format!("cannot start ssh: {error}")))?;
    let said = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(failed(readable(said.lines())));
    }

    let read = said
        .lines()
        .filter_map(|line| {
            line.trim_end()
                .strip_prefix("debug1: Reading configuration data ")
        })
        .map(PathBuf::from)
        .collect();
    let values = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(name, value)| (name.to_lowercase(), value.trim().to_string()))
        .collect();

    Ok(Answer { values, read })
}
