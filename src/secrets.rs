use std::collections::HashMap;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use keyring::{Entry, Error};
use secrecy::ExposeSecret as _;

use crate::db::Password;
use crate::project::Connection;

const SERVICE: &str = "unidb";
const MAX_ACCOUNTS: usize = 500;
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SecretError {
    #[error("no system keyring")]
    NoService,
    #[error("the keyring refused: {0}")]
    Refused(String),
    #[error("the keyring did not answer in time")]
    TimedOut,
}

pub trait Keyring: Send + Sync {
    fn get(&self, account: &str) -> Result<Option<Password>, SecretError>;
    fn set(&self, account: &str, password: &Password) -> Result<(), SecretError>;
    fn delete(&self, account: &str) -> Result<(), SecretError>;
    // Names only: no password is read
    fn accounts(&self) -> Result<Vec<String>, SecretError>;
}

// Which password opens a connection. The account is the one it was opened with: the kind
// is a part of it, and changing the kind does not change who signs in
#[derive(Clone, Debug)]
pub enum Login {
    Given(Password),
    Stored(String),
}

impl Login {
    pub fn of(connection: &Connection, password: Option<Password>) -> Self {
        password.map_or_else(|| Self::Stored(connection.keyring_account()), Self::Given)
    }

    pub fn given(&self) -> Option<&Password> {
        match self {
            Self::Given(password) => Some(password),
            Self::Stored(_) => None,
        }
    }

    pub fn password(&self, keyring: &dyn Keyring) -> Result<Option<Password>, SecretError> {
        match self {
            Self::Given(password) => Ok(Some(password.clone())),
            Self::Stored(account) => keyring.get(account),
        }
    }
}

pub struct SystemKeyring;

impl Keyring for SystemKeyring {
    fn get(&self, account: &str) -> Result<Option<Password>, SecretError> {
        bounded(account, |entry| match entry.get_password() {
            Ok(password) => Ok(Some(Password::from(password))),
            Err(Error::NoEntry) => Ok(None),
            Err(error) => Err(secret_error(error)),
        })
    }

    fn set(&self, account: &str, password: &Password) -> Result<(), SecretError> {
        let password = password.clone();
        bounded(account, move |entry| {
            entry
                .set_password(password.expose_secret())
                .map_err(secret_error)
        })
    }

    fn delete(&self, account: &str) -> Result<(), SecretError> {
        bounded(account, |entry| match entry.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(error) => Err(secret_error(error)),
        })
    }

    fn accounts(&self) -> Result<Vec<String>, SecretError> {
        in_time(|| {
            if Entry::store_status().is_err() {
                return Err(SecretError::NoService);
            }
            let found = keyring_core::Entry::search(&HashMap::from([("service", SERVICE)]))
                .map_err(secret_error)?;
            let mut accounts: Vec<String> = found
                .iter()
                .take(MAX_ACCOUNTS)
                .filter_map(|entry| entry.get_specifiers())
                .filter(|(service, _)| service == SERVICE)
                .map(|(_, account)| account)
                .collect();
            accounts.sort();

            Ok(accounts)
        })
    }
}

fn bounded<T: Send + 'static>(
    account: &str,
    job: impl FnOnce(Entry) -> Result<T, SecretError> + Send + 'static,
) -> Result<T, SecretError> {
    let account = account.to_string();

    in_time(move || {
        Entry::new(SERVICE, &account)
            .map_err(secret_error)
            .and_then(job)
    })
}

// A locked keyring waits for its own prompt, which the user may never answer
fn in_time<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, SecretError> + Send + 'static,
) -> Result<T, SecretError> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(job());
    });

    receiver
        .recv_timeout(TIMEOUT)
        .unwrap_or(Err(SecretError::TimedOut))
}

// BadEncoding and BadDataFormat carry the stored bytes, so they are never formatted
fn secret_error(error: Error) -> SecretError {
    match error {
        Error::NoDefaultStore => SecretError::NoService,
        Error::BadEncoding(_) | Error::BadDataFormat(..) => {
            SecretError::Refused("the stored value is not text".to_string())
        }
        error => SecretError::Refused(error.to_string()),
    }
}
