use std::path::PathBuf;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
use rustls_platform_verifier::BuilderVerifierExt as _;
use sha2::{Digest as _, Sha256};

use super::{DbError, Server, Tls};
use crate::files;

const MAX_MEGABYTES: u64 = 1;

// The hash ties what the user agreed to and the stored password to the certificate, not to its path
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertFile {
    pub path: PathBuf,
    pub sha256: Option<String>,
}

impl CertFile {
    // Reads the file, so it stays off the main thread
    pub fn new(path: PathBuf) -> Self {
        let mut file = Self::named(path);
        file.hash();

        file
    }

    // Without a hash the file is refused when a connection needs it
    pub fn named(path: PathBuf) -> Self {
        Self { path, sha256: None }
    }

    pub fn hash(&mut self) {
        self.sha256 = files::read(&self.path, MAX_MEGABYTES)
            .ok()
            .map(|pem| fingerprint(&pem));
    }

    pub fn read(&self) -> Result<Vec<u8>, DbError> {
        let pem =
            files::read(&self.path, MAX_MEGABYTES).map_err(|error| self.unreadable(&error))?;
        if self.sha256.as_ref() != Some(&fingerprint(&pem)) {
            return Err(DbError::new(format!(
                "the certificate file {} changed, open the project again",
                self.path.display()
            )));
        }

        Ok(pem)
    }

    fn certificates(&self, pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, DbError> {
        let certificates = CertificateDer::pem_slice_iter(pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| self.unreadable(&"it is not in the PEM format"))?;
        if certificates.is_empty() {
            return Err(self.unreadable(&"it holds no certificate"));
        }

        Ok(certificates)
    }

    fn unreadable(&self, error: &dyn std::fmt::Display) -> DbError {
        DbError::new(format!(
            "cannot read the certificate file {}: {error}",
            self.path.display()
        ))
    }
}

// The key has no hash: it is opened only to connect, never while a project file is read.
// Another key under the same path does not fit the certificate, and TLS refuses the pair
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientCert {
    pub cert: CertFile,
    pub key: PathBuf,
}

pub struct Identity {
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}

impl ClientCert {
    pub fn read(&self) -> Result<Identity, DbError> {
        let cert_pem = self.cert.read()?;
        let chain = self.cert.certificates(&cert_pem)?;

        let key_pem =
            files::read(&self.key, MAX_MEGABYTES).map_err(|error| self.unreadable_key(&error))?;
        if String::from_utf8_lossy(&key_pem).contains("ENCRYPTED") {
            return Err(self.unreadable_key(&"it is protected with a passphrase"));
        }
        // The parser's own error quotes a line of the file
        let key = PrivateKeyDer::from_pem_slice(&key_pem)
            .map_err(|_| self.unreadable_key(&"it holds no private key in the PEM format"))?;

        Ok(Identity {
            cert_pem,
            key_pem,
            chain,
            key,
        })
    }

    fn unreadable_key(&self, error: &dyn std::fmt::Display) -> DbError {
        DbError::new(format!(
            "cannot read the key file {}: {error}",
            self.key.display()
        ))
    }
}

fn fingerprint(pem: &[u8]) -> String {
    hex::encode(Sha256::digest(pem))
}

// Certificate files may lie on a dead network share, and the timeout has to work there too
pub async fn read_files<T: Send + 'static>(
    server: &Server,
    read: fn(&Server) -> Result<T, DbError>,
) -> Result<T, DbError> {
    let server = server.clone();

    tokio::task::spawn_blocking(move || read(&server))
        .await
        .unwrap_or_else(|_| Err(DbError::new("cannot read the certificate files")))
}

pub fn client_config(server: &Server) -> Result<ClientConfig, DbError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(tls_error)?;

    let builder = match &server.tls {
        Tls::Off | Tls::Unverified => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny(provider))),
        Tls::Verified { ca: None } => builder.with_platform_verifier().map_err(tls_error)?,
        Tls::Verified { ca: Some(ca) } => builder.with_root_certificates(roots(ca)?),
    };

    match &server.client_cert {
        None => Ok(builder.with_no_client_auth()),
        Some(client_cert) => {
            let Identity { chain, key, .. } = client_cert.read()?;
            builder.with_client_auth_cert(chain, key).map_err(tls_error)
        }
    }
}

fn roots(ca: &CertFile) -> Result<RootCertStore, DbError> {
    let mut store = RootCertStore::empty();
    for certificate in ca.certificates(&ca.read()?)? {
        store.add(certificate).map_err(tls_error)?;
    }

    Ok(store)
}

// For a driver that builds its own verifier and stops at the first certificate it can not parse
pub fn system_roots() -> Result<Vec<Vec<u8>>, DbError> {
    let found = rustls_native_certs::load_native_certs();
    let mut store = RootCertStore::empty();
    let roots: Vec<Vec<u8>> = found
        .certs
        .into_iter()
        .filter(|certificate| store.add(certificate.clone()).is_ok())
        .map(|certificate| certificate.to_vec())
        .collect();
    if roots.is_empty() {
        let reason = found
            .errors
            .first()
            .map_or_else(|| "it is empty".to_string(), ToString::to_string);
        return Err(DbError::new(format!(
            "TLS: no certificates in the system store: {reason}"
        )));
    }

    Ok(roots)
}

fn tls_error(error: Error) -> DbError {
    DbError::new(format!("TLS: {error}"))
}

#[derive(Debug)]
struct AcceptAny(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.0.signature_verification_algorithms;
        verify_tls12_signature(message, certificate, signature, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.0.signature_verification_algorithms;
        verify_tls13_signature(message, certificate, signature, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
