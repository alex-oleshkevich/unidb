use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
use rustls_platform_verifier::BuilderVerifierExt as _;
use sha2::{Digest as _, Sha256};

use super::{DbError, Tls};

const MAX_CA_BYTES: u64 = 1024 * 1024;

// The hash ties what the user agreed to and the stored password to the certificate, not to its path
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaFile {
    pub path: PathBuf,
    pub sha256: Option<String>,
}

impl CaFile {
    pub fn new(path: PathBuf) -> Self {
        let sha256 = read(&path).ok().map(|pem| fingerprint(&pem));

        Self { path, sha256 }
    }

    pub fn read(&self) -> Result<Vec<u8>, DbError> {
        let pem = read(&self.path).map_err(|error| self.unreadable(&error))?;
        if self.sha256.as_ref() != Some(&fingerprint(&pem)) {
            return Err(DbError::new(format!(
                "the CA file {} changed, open the project again",
                self.path.display()
            )));
        }

        Ok(pem)
    }

    fn unreadable(&self, error: &dyn std::fmt::Display) -> DbError {
        DbError::new(format!(
            "cannot read the CA file {}: {error}",
            self.path.display()
        ))
    }
}

fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    // Opening a pipe would wait forever
    if !fs::metadata(path)?.is_file() {
        return Err(std::io::Error::other("it is not a file"));
    }

    let mut pem = Vec::new();
    File::open(path)?
        .take(MAX_CA_BYTES + 1)
        .read_to_end(&mut pem)?;
    if pem.len() as u64 > MAX_CA_BYTES {
        return Err(std::io::Error::other("it is larger than 1 MB"));
    }

    Ok(pem)
}

fn fingerprint(pem: &[u8]) -> String {
    hex::encode(Sha256::digest(pem))
}

pub fn client_config(tls: &Tls) -> Result<ClientConfig, DbError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(tls_error)?;

    let config = match tls {
        Tls::Off | Tls::Unverified => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny(provider)))
            .with_no_client_auth(),
        Tls::Verified { ca: None } => builder
            .with_platform_verifier()
            .map_err(tls_error)?
            .with_no_client_auth(),
        Tls::Verified { ca: Some(ca) } => builder
            .with_root_certificates(roots(ca)?)
            .with_no_client_auth(),
    };

    Ok(config)
}

fn roots(ca: &CaFile) -> Result<RootCertStore, DbError> {
    let pem = ca.read()?;

    let mut store = RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(&pem) {
        let certificate = certificate.map_err(|error| ca.unreadable(&error))?;
        store.add(certificate).map_err(tls_error)?;
    }
    if store.is_empty() {
        return Err(ca.unreadable(&"it holds no certificate"));
    }

    Ok(store)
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
