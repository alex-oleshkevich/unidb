use std::fmt;
use std::path::PathBuf;

use url::Url;
use zeroize::Zeroizing;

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

#[derive(Clone)]
pub struct Password(Zeroizing<String>);

impl Password {
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Password(…)")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tls {
    Off,
    Unverified,
    Verified { ca: Option<PathBuf> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub database: Option<String>,
    pub tls: Tls,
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
    #[error("the address has no user name")]
    NoUser,
    #[error("{0} is not a TLS mode")]
    TlsMode(String),
}

impl Target {
    pub fn parse(address: &str) -> Result<(Self, Option<Password>), TargetError> {
        if !address.contains("://") {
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
        let password = url.password().map(decode).transpose()?.map(Password::new);
        let tls = tls_mode(&url, &host)?;

        let server = Server {
            port: url.port().unwrap_or(default_port),
            host,
            user,
            database,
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

    pub fn is_local(&self) -> bool {
        match self {
            Self::Postgres(server) | Self::MySql(server) => is_loopback(&server.host),
            Self::Sqlite(_) => true,
        }
    }
}

fn tls_mode(url: &Url, host: &str) -> Result<Tls, TargetError> {
    let option = |names: [&str; 2]| {
        url.query_pairs()
            .find(|(name, _)| names.contains(&name.as_ref()))
            .map(|(_, value)| value.into_owned())
    };
    let ca = option(["sslrootcert", "ssl-ca"]).map(PathBuf::from);

    let Some(mode) = option(["sslmode", "ssl-mode"]) else {
        return Ok(if is_loopback(host) && ca.is_none() {
            Tls::Off
        } else {
            Tls::Verified { ca }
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

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn decode(text: &str) -> Result<String, TargetError> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escaped = (bytes[index] == b'%')
            .then(|| text.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        decoded.push(escaped.unwrap_or(bytes[index]));
        index += if escaped.is_some() { 3 } else { 1 };
    }

    String::from_utf8(decoded).map_err(|_| TargetError::Invalid("it is not UTF-8".to_string()))
}
