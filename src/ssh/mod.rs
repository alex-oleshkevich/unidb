mod askpass;
mod hosts;
mod link;
mod tool;
mod tunnel;

use std::fmt;
use std::net::Ipv6Addr;
use std::path::PathBuf;

pub(crate) use askpass::plain;
pub use askpass::{Asks, Question, QuestionKind, SOCKET, ask_program};
pub use hosts::hosts;
pub use link::Link;
pub use tool::{Destination, SshTool};
pub use tunnel::Tunnel;

const MAX_NAME_CHARS: usize = 255;
const MAX_JUMPS: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignIn {
    // As in a terminal: what the config, the agent and the usual keys give
    Agent,
    Key(PathBuf),
    Password,
}

// Where the tunnel begins. A project file names it, so nothing here can become an option of `ssh`
// or a command: the fields are private and only made of checked parts
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ssh {
    host: String,
    port: Option<u16>,
    user: Option<String>,
    jump: Option<String>,
    sign_in: SignIn,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SshNameError {
    #[error("{0:?} is not an SSH host")]
    Host(String),
    // Without the text: in ann:secret@bastion it holds a password
    #[error("the SSH user can hold only letters, digits and . _ - + @")]
    User,
    #[error("{0:?} is not a port")]
    Port(String),
    #[error("the path of the SSH key can not hold quotes, dollar signs and line breaks")]
    Key,
    #[error("more than {MAX_JUMPS} jump hosts")]
    TooManyJumps,
}

impl Ssh {
    // The host as a person writes it: bastion, ann@bastion, bastion:2222
    pub fn new(
        host: &str,
        user: Option<&str>,
        jump: Option<&str>,
        sign_in: SignIn,
    ) -> Result<Self, SshNameError> {
        let place = Place::parse(host)?;
        let user = match user {
            Some(user) => Some(checked_user(user)?),
            None => place.user,
        };
        let jump = jump
            .map(|jump| {
                let hops: Vec<&str> = jump.split(',').take(MAX_JUMPS + 1).collect();
                if hops.len() > MAX_JUMPS {
                    return Err(SshNameError::TooManyJumps);
                }
                let hops = hops
                    .into_iter()
                    .map(|hop| Place::parse(hop).map(|hop| hop.to_string()))
                    .collect::<Result<Vec<_>, _>>()?;

                Ok(hops.join(","))
            })
            .transpose()?;
        // `ssh` reads the path as a line of its config
        if let SignIn::Key(path) = &sign_in {
            let is_odd = |next: char| next.is_control() || matches!(next, '"' | '\\' | '$');
            if path.to_str().is_none_or(|path| path.contains(is_odd)) {
                return Err(SshNameError::Key);
            }
        }

        Ok(Self {
            host: place.host,
            port: place.port,
            user,
            jump,
            sign_in,
        })
    }

    pub fn host(&self) -> String {
        if self.port.is_none() {
            return self.host.clone();
        }

        Place {
            user: None,
            host: self.host.clone(),
            port: self.port,
        }
        .to_string()
    }

    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    pub fn jump(&self) -> Option<&str> {
        self.jump.as_deref()
    }

    pub fn sign_in(&self) -> &SignIn {
        &self.sign_in
    }
}

struct Place {
    user: Option<String>,
    host: String,
    port: Option<u16>,
}

impl Place {
    fn parse(text: &str) -> Result<Self, SshNameError> {
        let text = text.trim();
        let (user, rest) = match text.rsplit_once('@') {
            Some((user, rest)) => (Some(checked_user(user)?), rest),
            None => (None, text),
        };

        let bracketed = rest
            .strip_prefix('[')
            .and_then(|rest| rest.split_once(']'))
            .map(|(host, port)| {
                (
                    host,
                    port.strip_prefix(':').or(port.is_empty().then_some("")),
                )
            });
        let (host, port) = match bracketed {
            Some((host, Some(port))) => (host, port),
            Some((_, None)) => return Err(SshNameError::Host(shown(rest))),
            None if rest.parse::<Ipv6Addr>().is_ok() => (rest, ""),
            None => rest.split_once(':').unwrap_or((rest, "")),
        };
        let port = match port {
            "" => None,
            port => Some(
                port.parse()
                    .ok()
                    .filter(|port| *port > 0)
                    .ok_or_else(|| SshNameError::Port(shown(port)))?,
            ),
        };

        Ok(Self {
            user,
            host: checked_host(host)?,
            port,
        })
    }
}

impl fmt::Display for Place {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(user) = &self.user {
            write!(out, "{user}@")?;
        }
        if self.host.contains(':') {
            write!(out, "[{}]", self.host)?;
        } else {
            write!(out, "{}", self.host)?;
        }
        match self.port {
            Some(port) => write!(out, ":{port}"),
            None => Ok(()),
        }
    }
}

fn shown(text: &str) -> String {
    text.chars().take(MAX_NAME_CHARS).collect()
}

// The config of the user can hand both names to a shell, as in ProxyCommand or Match exec
fn is_plain(text: &str, others: &str) -> bool {
    !text.is_empty()
        && text.chars().count() <= MAX_NAME_CHARS
        && !text.starts_with('-')
        && text
            .chars()
            .all(|next| next.is_alphanumeric() || others.contains(next))
}

fn checked_host(host: &str) -> Result<String, SshNameError> {
    let is_host = is_plain(host, "._-+") || host.parse::<Ipv6Addr>().is_ok();

    is_host
        .then(|| host.to_string())
        .ok_or_else(|| SshNameError::Host(shown(host)))
}

fn checked_user(user: &str) -> Result<String, SshNameError> {
    is_plain(user, "._-+@")
        .then(|| user.to_string())
        .ok_or(SshNameError::User)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    HostKey,
    SignIn,
    Database,
}

// The text is the one of `ssh`
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{text}")]
pub struct SshError {
    pub step: Step,
    pub text: String,
}
