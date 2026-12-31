use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::task::spawn_blocking;

use super::askpass::{Secret, SecretKind};
use super::{Asks, Destination, SignIn, Ssh, SshError, SshTool, Step, Tunnel};
use crate::db::Password;
use crate::secrets::{Keyring, ssh_account};

// The way of one connection to its server. Its sessions share the tunnel, and a broken one stays
// broken until the user asks for a new one
#[derive(Clone)]
pub struct Link(Arc<Inner>);

struct Inner {
    ssh: Ssh,
    about: String,
    asks: Option<Asks>,
    // Given in the form, or typed when `ssh` asked
    secret: Mutex<Option<Secret>>,
    // Where the secret was used
    destination: Mutex<Option<Destination>>,
    tunnel: Mutex<Option<Tunnel>>,
    // Held while connecting, so that a second caller waits for the same tunnel
    failure: tokio::sync::Mutex<Option<SshError>>,
    attempts: AtomicU64,
}

impl fmt::Debug for Link {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_tuple("Link").field(&self.0.ssh).finish()
    }
}

impl Link {
    pub fn new(
        ssh: Ssh,
        about: impl Into<String>,
        secret: Option<Password>,
        asks: Option<Asks>,
    ) -> Self {
        let secret = kept_kind(&ssh.sign_in).zip(secret);

        Self(Arc::new(Inner {
            ssh,
            about: about.into(),
            asks,
            secret: Mutex::new(secret),
            destination: Mutex::new(None),
            tunnel: Mutex::new(None),
            failure: Default::default(),
            attempts: AtomicU64::new(0),
        }))
    }

    // For the keyring
    pub fn secret(&self) -> Option<Password> {
        kept_kind(&self.0.ssh.sign_in)?;

        self.lock_secret().clone().map(|(_, secret)| secret)
    }

    fn lock_secret(&self) -> std::sync::MutexGuard<'_, Option<Secret>> {
        self.0.secret.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub async fn tunnel(
        &self,
        tool: &SshTool,
        keyring: &Arc<dyn Keyring>,
    ) -> Result<Tunnel, SshError> {
        let seen = self.0.attempts.load(Ordering::SeqCst);
        let mut last_failure = self.0.failure.lock().await;
        if let Some(tunnel) = self.current() {
            return match tunnel.broken() {
                None => Ok(tunnel),
                Some(text) => Err(SshError {
                    step: Step::HostKey,
                    text,
                }),
            };
        }
        // Another caller has failed while this one waited, and nobody is asked twice
        if self.0.attempts.load(Ordering::SeqCst) != seen
            && let Some(failure) = &*last_failure
        {
            return Err(failure.clone());
        }

        let opened = self.open(tool, keyring).await;
        self.0.attempts.fetch_add(1, Ordering::SeqCst);
        match opened {
            Ok(tunnel) => {
                *last_failure = None;
                *self.lock_tunnel() = Some(tunnel.clone());
                Ok(tunnel)
            }
            Err(error) => {
                *last_failure = Some(error.clone());
                Err(error)
            }
        }
    }

    async fn open(&self, tool: &SshTool, keyring: &Arc<dyn Keyring>) -> Result<Tunnel, SshError> {
        let resolved = tool.resolved(&self.0.ssh).await?;
        self.bind(&resolved.destination);
        let known = self.lock_secret().clone();
        let secret = match known {
            Some(secret) => Some(secret),
            None => self.stored(&resolved.destination, keyring).await,
        };
        let asks = self.0.asks.clone();
        let (tunnel, typed) =
            Tunnel::open(tool, &self.0.ssh, resolved, &self.0.about, asks, secret).await?;
        if typed.is_some() {
            *self.lock_secret() = typed;
        }

        Ok(tunnel)
    }

    // The user's config can send the same name somewhere else while the program runs
    fn bind(&self, destination: &Destination) {
        let mut bound = self
            .0
            .destination
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let before = bound.replace(destination.clone());
        if before.is_some_and(|before| before != *destination) {
            *self.lock_secret() = None;
        }
    }

    // A keyring that does not answer costs a question, not the connection
    async fn stored(
        &self,
        destination: &Destination,
        keyring: &Arc<dyn Keyring>,
    ) -> Option<Secret> {
        let kind = kept_kind(&self.0.ssh.sign_in)?;

        let account = ssh_account(&self.0.ssh, destination);
        let keyring = keyring.clone();
        spawn_blocking(move || keyring.get(&account).ok().flatten())
            .await
            .ok()
            .flatten()
            .map(|secret| (kind, secret))
    }

    fn lock_tunnel(&self) -> std::sync::MutexGuard<'_, Option<Tunnel>> {
        self.0.tunnel.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // The open tunnel, without waiting for one
    pub fn current(&self) -> Option<Tunnel> {
        self.lock_tunnel().clone()
    }

    // Asked for by the user: the next session opens a new tunnel in place of one that is
    // broken or silent
    pub fn retry(&self) {
        self.lock_tunnel()
            .take_if(|tunnel| tunnel.broken().is_some() || tunnel.is_silent());
    }
}

// What is typed for the usual keys and logins of a terminal can be either, and is not kept
fn kept_kind(sign_in: &SignIn) -> Option<SecretKind> {
    match sign_in {
        SignIn::Agent => None,
        SignIn::Key(_) => Some(SecretKind::Passphrase),
        SignIn::Password => Some(SecretKind::Password),
    }
}
