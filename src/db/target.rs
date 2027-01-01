use std::borrow::Cow;
use std::path::PathBuf;

use percent_encoding::percent_decode_str;
use secrecy::SecretString;
use url::Url;

use super::tls::{CertFile, ClientCert};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    ReadOnly,
    Write,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Postgres,
    MySql,
    Sqlite,
}

pub type Password = SecretString;

// The weaker mode is the smaller one
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TlsMode {
    Off,
    Unverified,
    Verified,
}

impl TlsMode {
    // A password for a remote server does not leave this computer unchecked
    pub fn default_for(host: &str) -> Self {
        if is_local_host(host) {
            Self::Off
        } else {
            Self::Verified
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tls {
    Off,
    Unverified,
    Verified { ca: Option<CertFile> },
}

impl Tls {
    pub fn mode(&self) -> TlsMode {
        match self {
            Self::Off => TlsMode::Off,
            Self::Unverified => TlsMode::Unverified,
            Self::Verified { .. } => TlsMode::Verified,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub database: Option<String>,
    pub tls: Tls,
    pub client_cert: Option<ClientCert>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Postgres(Server),
    MySql(Server),
    Sqlite(PathBuf),
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TargetError {
    #[error("the address is not valid: {0}")]
    Invalid(String),
    #[error("{0}:// is not supported")]
    Scheme(String),
    #[error("an address starts with postgres:// or mysql://, and a path to such a file with ./")]
    NoScheme,
    #[error("the address has no user name")]
    NoUser,
    #[error("{0} is not a TLS mode")]
    TlsMode(String),
    #[error("a client certificate needs both sslcert and sslkey")]
    HalfClientCert,
}

impl Target {
    pub fn parse(address: &str) -> Result<(Self, Option<Password>), TargetError> {
        if !address.contains("://") {
            if may_hold_password(address) {
                return Err(TargetError::NoScheme);
            }
            return Ok((Self::Sqlite(PathBuf::from(address)), None));
        }

        let url = Url::parse(address).map_err(|error| TargetError::Invalid(error.to_string()))?;
        let (make, default_port): (fn(Server) -> Self, u16) = match url.scheme() {
            "postgres" | "postgresql" => (Self::Postgres, 5432),
            "mysql" | "mariadb" => (Self::MySql, 3306),
            "sqlite" => {
                let path = address.trim_start_matches("sqlite://");
                return Ok((Self::Sqlite(decode(path)?.into()), None));
            }
            scheme => return Err(TargetError::Scheme(scheme.to_string())),
        };

        let host = match url.host_str() {
            None | Some("") => "localhost".to_string(),
            Some(host) => host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string(),
        };
        let user = decode(url.username())?;
        if user.is_empty() {
            return Err(TargetError::NoUser);
        }
        let database = Some(decode(url.path().trim_start_matches('/'))?)
            .filter(|database| !database.is_empty());
        let password = url.password().map(decode).transpose()?.map(Password::from);
        let client_cert = client_cert(&url)?;
        let tls = tls_mode(&url, &host, client_cert.is_some())?;

        let server = Server {
            port: url.port().unwrap_or(default_port),
            host,
            user,
            database,
            client_cert: client_cert.filter(|_| tls != Tls::Off),
            tls,
        };

        Ok((make(server), password))
    }

    pub fn engine(&self) -> Engine {
        match self {
            Self::Postgres(_) => Engine::Postgres,
            Self::MySql(_) => Engine::MySql,
            Self::Sqlite(_) => Engine::Sqlite,
        }
    }

    // Reads the files the target names, so it stays off the main thread
    pub fn hash_certificates(&mut self) {
        let (Self::Postgres(server) | Self::MySql(server)) = self else {
            return;
        };

        if let Tls::Verified { ca: Some(ca) } = &mut server.tls {
            ca.hash();
        }
        if let Some(client_cert) = &mut server.client_cert {
            client_cert.cert.hash();
        }
    }

    pub fn server(&self) -> Option<&Server> {
        match self {
            Self::Postgres(server) | Self::MySql(server) => Some(server),
            Self::Sqlite(_) => None,
        }
    }
}

// ann:secret@host without its scheme, or host=db password=secret. As the name of a file it would
// stand in the title of the window
fn may_hold_password(address: &str) -> bool {
    let has_login = address
        .rsplit_once('@')
        .is_some_and(|(login, _)| login.contains(':'));
    let has_field = address
        .to_lowercase()
        .replace(' ', "")
        .contains("password=");

    !address.starts_with(['/', '.', '~']) && (has_login || has_field)
}

// Tells what the address asks for from what it leaves to the default
pub fn names_tls(address: &str) -> bool {
    Url::parse(address).is_ok_and(|url| {
        [MODE, CA, CERT]
            .iter()
            .any(|names| option(&url, *names).is_some())
    })
}

// PostgreSQL's name, then MySQL's
const MODE: [&str; 2] = ["sslmode", "ssl-mode"];
const CA: [&str; 2] = ["sslrootcert", "ssl-ca"];
const CERT: [&str; 2] = ["sslcert", "ssl-cert"];
const KEY: [&str; 2] = ["sslkey", "ssl-key"];

fn option(url: &Url, names: [&str; 2]) -> Option<String> {
    url.query_pairs()
        .find(|(name, _)| names.contains(&name.as_ref()))
        .map(|(_, value)| value.into_owned())
}

fn client_cert(url: &Url) -> Result<Option<ClientCert>, TargetError> {
    match (option(url, CERT), option(url, KEY)) {
        (None, None) => Ok(None),
        (Some(cert), Some(key)) => Ok(Some(ClientCert {
            cert: CertFile::named(cert.into()),
            key: key.into(),
        })),
        _ => Err(TargetError::HalfClientCert),
    }
}

fn tls_mode(url: &Url, host: &str, has_client_cert: bool) -> Result<Tls, TargetError> {
    let ca = option(url, CA).map(|path| CertFile::named(path.into()));

    let Some(mode) = option(url, MODE) else {
        return Ok(if ca.is_some() || has_client_cert {
            Tls::Verified { ca }
        } else {
            match TlsMode::default_for(host) {
                TlsMode::Off => Tls::Off,
                TlsMode::Unverified => Tls::Unverified,
                TlsMode::Verified => Tls::Verified { ca: None },
            }
        });
    };

    match mode.to_ascii_lowercase().replace('_', "-").as_str() {
        "disable" | "disabled" => Ok(Tls::Off),
        "allow" | "prefer" | "preferred" | "require" | "required" if ca.is_none() => {
            Ok(Tls::Unverified)
        }
        "allow" | "prefer" | "preferred" | "require" | "required" => Ok(Tls::Verified { ca }),
        "verify-ca" | "verify-full" | "verify-identity" => Ok(Tls::Verified { ca }),
        _ => Err(TargetError::TlsMode(mode)),
    }
}

pub fn is_local_host(host: &str) -> bool {
    host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        // A folder with a Unix socket
        || host.starts_with('/')
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn decode(text: &str) -> Result<String, TargetError> {
    percent_decode_str(text)
        .decode_utf8()
        .map(Cow::into_owned)
        .map_err(|_| TargetError::Invalid("it is not UTF-8".to_string()))
}
