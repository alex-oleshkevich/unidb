use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::task::spawn_blocking;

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
    secret: Mutex<Option<Password>>,
    slot: tokio::sync::Mutex<Slot>,
    attempts: AtomicU64,
}

#[derive(Default)]
struct Slot {
    tunnel: Option<Tunnel>,
    failure: Option<SshError>,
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
        Self(Arc::new(Inner {
            ssh,
            about: about.into(),
            asks,
            secret: Mutex::new(secret),
            slot: Default::default(),
            attempts: AtomicU64::new(0),
        }))
    }

    pub fn secret(&self) -> Option<Password> {
        self.lock_secret().clone()
    }

    fn lock_secret(&self) -> std::sync::MutexGuard<'_, Option<Password>> {
        self.0.secret.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub async fn tunnel(
        &self,
        tool: &SshTool,
        keyring: &Arc<dyn Keyring>,
    ) -> Result<Tunnel, SshError> {
        let seen = self.0.attempts.load(Ordering::SeqCst);
        // Held while connecting, so that a second caller waits for the same tunnel
        let mut slot = self.0.slot.lock().await;
        if let Some(tunnel) = &slot.tunnel {
            return match tunnel.broken() {
                None => Ok(tunnel.clone()),
                Some(text) => Err(SshError {
                    step: Step::HostKey,
                    text,
                }),
            };
        }
        // Another caller has failed while this one waited, and nobody is asked twice
        if self.0.attempts.load(Ordering::SeqCst) != seen
            && let Some(failure) = &slot.failure
        {
            return Err(failure.clone());
        }

        let opened = self.open(tool, keyring).await;
        self.0.attempts.fetch_add(1, Ordering::SeqCst);
        match opened {
            Ok(tunnel) => {
                slot.failure = None;
                slot.tunnel = Some(tunnel.clone());
                Ok(tunnel)
            }
            Err(error) => {
                slot.failure = Some(error.clone());
                Err(error)
            }
        }
    }

    async fn open(&self, tool: &SshTool, keyring: &Arc<dyn Keyring>) -> Result<Tunnel, SshError> {
        let resolved = tool.resolved(&self.0.ssh).await?;
        let secret = match self.secret() {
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

    // A keyring that does not answer costs a question, not the connection
    async fn stored(
        &self,
        destination: &Destination,
        keyring: &Arc<dyn Keyring>,
    ) -> Option<Password> {
        if self.0.ssh.sign_in == SignIn::Agent {
            return None;
        }

        let account = ssh_account(&self.0.ssh, destination);
        let keyring = keyring.clone();
        spawn_blocking(move || keyring.get(&account).ok().flatten())
            .await
            .ok()
            .flatten()
    }

    // The open tunnel, without waiting for one
    pub fn current(&self) -> Option<Tunnel> {
        self.0.slot.try_lock().ok()?.tunnel.clone()
    }

    // Asked for by the user: the next session opens a new tunnel in place of a broken one
    pub fn retry(&self) {
        // Taken only while a new one is being opened
        if let Ok(mut slot) = self.0.slot.try_lock() {
            slot.tunnel.take_if(|tunnel| tunnel.broken().is_some());
        }
    }
}
