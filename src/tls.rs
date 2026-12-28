#![forbid(unsafe_code)]

use std::io::BufReader;
use std::sync::{Arc, RwLock};

use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::ServerConfig;
use rustls_pki_types::CertificateDer;

#[derive(Debug, Clone)]
pub(crate) struct TlsMaterial {
    pub(crate) cert_pem: String,
    pub(crate) key_pem: String,
}

#[derive(Debug)]
pub(crate) struct TlsError(pub(crate) String);

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TlsError {}

#[derive(Debug, Default)]
pub(crate) struct DynamicCertResolver {
    current: RwLock<Option<Arc<CertifiedKey>>>,
}

impl DynamicCertResolver {
    #[cfg(test)]
    pub(crate) fn new(initial: Option<&TlsMaterial>) -> Result<Self, TlsError> {
        let resolver = Self::default();
        if let Some(mat) = initial {
            resolver.update(Some(mat))?;
        }
        Ok(resolver)
    }

    pub(crate) fn update(&self, material: Option<&TlsMaterial>) -> Result<(), TlsError> {
        let next = match material {
            Some(mat) => Some(parse_certified_key(mat)?),
            None => None,
        };
        let mut guard = self
            .current
            .write()
            .map_err(|_| TlsError("TLS cert lock poisoned".into()))?;
        *guard = next;
        Ok(())
    }

    pub(crate) fn has_cert(&self) -> bool {
        self.current.read().map(|g| g.is_some()).unwrap_or(false)
    }
}

impl ResolvesServerCert for DynamicCertResolver {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.current.read().ok().and_then(|g| g.clone())
    }
}

pub(crate) fn build_rustls_server_config(
    resolver: Arc<DynamicCertResolver>,
) -> Result<Arc<ServerConfig>, TlsError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| TlsError(format!("TLS protocol versions: {e}")))?
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

fn parse_certified_key(mat: &TlsMaterial) -> Result<Arc<CertifiedKey>, TlsError> {
    let mut cert_reader = BufReader::new(mat.cert_pem.as_bytes());
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| TlsError(format!("invalid TLS cert PEM: {e}")))?;
    if certs.is_empty() {
        return Err(TlsError("TLS cert PEM contains no certificates".into()));
    }

    let mut key_reader = BufReader::new(mat.key_pem.as_bytes());
    let key_der = rustls_pemfile::private_key(&mut key_reader)
        .map_err(|e| TlsError(format!("invalid TLS private key PEM: {e}")))?
        .ok_or_else(|| TlsError("TLS private key PEM is empty".into()))?;

    let signing_key = rustls::crypto::ring::sign::any_supported_type(&key_der)
        .map_err(|e| TlsError(format!("unsupported TLS private key: {e}")))?;

    let ck = CertifiedKey::new(certs, signing_key);
    ck.keys_match()
        .map_err(|e| TlsError(format!("certificate does not match private key: {e}")))?;
    Ok(Arc::new(ck))
}
