//! Port of `node:src/tls/index.ts`: reads and checks the TLS certificate/key pairs (design D5).
//!
//! Node accepts the certificate as PEM (first `CERTIFICATE` block) or DER (`X509Certificate`), the private key only as PEM
//! (`createPrivateKey` without a format option). The same here: PEM through `rustls-pki-types`, DER for the certificate
//! when the file has no PEM certificate block. The certificate must parse as X.509 (`rustls::server::ParsedCertificate`),
//! the key must load into the ring provider and its public key must equal the certificate's (`CertifiedKey::keys_match`,
//! the counterpart of `X509Certificate.checkPrivateKey`).
//! Known difference: keys that OpenSSL reads but ring cannot use (RSA below 2048 bits, EC P-521, DSA, ...) are reported
//! as "not a valid private key"; rustls could not serve them either.

use std::fmt;

use rustls::crypto::ring::sign::any_supported_type;
use rustls::server::ParsedCertificate;
use rustls::sign::CertifiedKey;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

use crate::config::Config;
use crate::nodeerr;

/// Certificate and private key, read once at start (design D5). `cert` and `key` are the file contents as Node's
/// `TlsMaterial` holds them; `chain` and `private_key` are the parsed forms for the TLS server.
pub struct TlsMaterial {
    pub cert: Vec<u8>,
    pub key: Vec<u8>,
    /// All certificates of the file, leaf first.
    pub chain: Vec<CertificateDer<'static>>,
    pub private_key: PrivateKeyDer<'static>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsError {
    pub message: String,
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TlsError {}

pub struct TlsPaths<'a> {
    pub cert_path: &'a str,
    pub key_path: &'a str,
}

/// Certificates of a PEM file; when it has none, the whole file as one DER certificate.
fn parse_certificates(bytes: &[u8]) -> Vec<CertificateDer<'static>> {
    let pem: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(bytes)
        .map_while(Result::ok)
        .collect();
    if !pem.is_empty() {
        return pem;
    }
    vec![CertificateDer::from(bytes.to_vec())]
}

/// Reads and parses one certificate/key pair; errors when a file is unreadable, unparseable or the pair does not match.
pub fn load_tls_material(name: &str, paths: &TlsPaths) -> Result<TlsMaterial, TlsError> {
    let read = |what: &str, path: &str| -> Result<Vec<u8>, TlsError> {
        std::fs::read(path).map_err(|e| TlsError {
            message: format!(
                "{name}: cannot read {what} file {path}: {}",
                nodeerr::io_error_code(&e).unwrap_or_else(|| e.to_string())
            ),
        })
    };
    let cert = read("certPath", paths.cert_path)?;
    let key = read("keyPath", paths.key_path)?;
    let chain = parse_certificates(&cert);
    if ParsedCertificate::try_from(&chain[0]).is_err() {
        return Err(TlsError {
            message: format!(
                "{name}: certPath {} is not a valid certificate",
                paths.cert_path
            ),
        });
    }
    let invalid_key = || TlsError {
        message: format!(
            "{name}: keyPath {} is not a valid private key",
            paths.key_path
        ),
    };
    let private_key = PrivateKeyDer::from_pem_slice(&key).map_err(|_| invalid_key())?;
    let signing = any_supported_type(&private_key).map_err(|_| invalid_key())?;
    let matches = match CertifiedKey::new(chain.clone(), signing).keys_match() {
        Ok(()) => true,
        // The key does not expose its public key: consistency unknown, not an error (as `CertifiedKey::from_der`).
        Err(rustls::Error::InconsistentKeys(rustls::InconsistentKeys::Unknown)) => true,
        Err(_) => false,
    };
    if !matches {
        return Err(TlsError {
            message: format!(
                "{name}: keyPath {} does not match certPath {}",
                paths.key_path, paths.cert_path
            ),
        });
    }
    Ok(TlsMaterial {
        cert,
        key,
        chain,
        private_key,
    })
}

#[derive(Default)]
pub struct TlsConfigs {
    pub http: Option<TlsMaterial>,
    pub rtmps: Option<TlsMaterial>,
}

/// Loads all TLS material the config asks for.
pub fn load_all_tls(config: &Config) -> Result<TlsConfigs, TlsError> {
    let mut out = TlsConfigs::default();
    if let Some(t) = &config.http.tls {
        out.http = Some(load_tls_material(
            "http.tls",
            &TlsPaths {
                cert_path: &t.cert_path,
                key_path: &t.key_path,
            },
        )?);
    }
    if let Some(r) = &config.rtmps {
        out.rtmps = Some(load_tls_material(
            "rtmps",
            &TlsPaths {
                cert_path: &r.cert_path,
                key_path: &r.key_path,
            },
        )?);
    }
    Ok(out)
}
