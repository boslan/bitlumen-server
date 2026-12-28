#![forbid(unsafe_code)]

mod challenge;
mod client;
mod crypto;
mod renew;
mod url;

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ring::rand::{SecureRandom, SystemRandom};
use tokio::sync::watch;

use crate::tls::{DynamicCertResolver, TlsMaterial};

use self::challenge::fetch_public_ip_best_effort;
use self::client::{obtain_certificate, CertObtainReq};
use self::crypto::{
    cert_matches_key, certificate_needs_renewal, certificate_still_serves, resolve_local_node_id,
};
use self::renew::spawn_renewal_loop;
use self::url::now_epoch_secs;

pub(crate) use crypto::inspect_local_node_id_sync;
pub(crate) use url::{direct_hostname, is_valid_node_id_v2, parse_base36_ipv4};

const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);
const DEFAULT_MAX_POLLS: usize = 45;
pub(super) const MAX_ACME_RESPONSE_BYTES: usize = 256 * 1024;

pub(super) async fn read_acme_bytes_bounded(res: reqwest::Response) -> Result<Vec<u8>, AcmeError> {
    crate::net_guard::read_capped_body(res, MAX_ACME_RESPONSE_BYTES)
        .await
        .map_err(|e| AcmeError(format!("ACME HTTP response: {e}")))
}

#[derive(Debug)]
pub(crate) struct AcmeError(pub(crate) String);

impl std::fmt::Display for AcmeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AcmeError {}

/// A failed ACME attempt, with the coordinator's own wait when it refused for load
/// (`429`/`503` with `Retry-After`, already bounded to 1 min … 1 h).
#[derive(Debug)]
pub(crate) struct AcmeFailure {
    pub(crate) error: AcmeError,
    pub(crate) retry_after: Option<Duration>,
}

impl From<AcmeError> for AcmeFailure {
    fn from(error: AcmeError) -> Self {
        Self {
            error,
            retry_after: None,
        }
    }
}

impl std::fmt::Display for AcmeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.retry_after {
            Some(wait) => write!(f, "{} (coordinator asks to wait {wait:?})", self.error),
            None => self.error.fmt(f),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct IssuedCertificate {
    pub(super) node_id: String,
    pub(super) domain: String,
    pub(super) cert_pem: String,
    pub(super) key_pem: String,
    pub(super) account_key_pem: String,
    pub(super) public_ip: Option<IpAddr>,
}

#[derive(Debug, Clone)]
pub(super) struct AcmeOptions {
    pub(super) tls_dir: PathBuf,
    pub(super) coordinator_url: String,
    pub(super) domain: Option<String>,
    pub(super) poll_interval: Duration,
    pub(super) max_polls: usize,
    pub(super) http_client: Option<reqwest::Client>,
}

impl AcmeOptions {
    pub(super) fn new(tls_dir: PathBuf, coordinator_url: String) -> Self {
        Self {
            tls_dir,
            coordinator_url,
            domain: None,
            poll_interval: DEFAULT_POLL_INTERVAL,
            max_polls: DEFAULT_MAX_POLLS,
            http_client: None,
        }
    }
}

/// What the direct-TLS URLs are built from. The background ACME loop publishes a new value
/// when the first certificate or a public IP arrives after the server is already serving.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TlsInfo {
    pub(crate) node_id: Option<String>,
    pub(crate) direct_domain: Option<String>,
    pub(crate) public_ip: Option<IpAddr>,
    pub(crate) has_cert: bool,
    /// The loop has made its first ACME attempt, so a public IP that is still unknown will not
    /// come from this start.
    pub(crate) attempted: bool,
}

pub(crate) struct TlsManagerHandle {
    info: watch::Receiver<TlsInfo>,
    shutdown_tx: watch::Sender<bool>,
}

impl TlsManagerHandle {
    /// A handle without a loop: the info sender drops here, so `updates()` ends at once.
    fn fixed(info: TlsInfo) -> Self {
        Self {
            info: watch::channel(info).1,
            shutdown_tx: watch::channel(false).0,
        }
    }

    pub(crate) fn info(&self) -> TlsInfo {
        self.info.borrow().clone()
    }

    /// A receiver that wakes on each later change; it ends when the manager has no loop.
    pub(crate) fn updates(&self) -> watch::Receiver<TlsInfo> {
        self.info.clone()
    }

    pub(crate) fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

pub(crate) struct TlsManagerCfg<'a> {
    pub(crate) tls_dir: &'a Path,
    pub(crate) cert_file: Option<&'a Path>,
    pub(crate) key_file: Option<&'a Path>,
    pub(crate) coordinator_url: Option<&'a str>,
    pub(crate) direct_domain: &'a str,
    pub(crate) resolver: Arc<DynamicCertResolver>,
}

fn build_acme_http_client() -> Result<reqwest::Client, AcmeError> {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() > 2
                || crate::net_guard::validate_external_https_url(attempt.url()).is_err()
            {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        .dns_resolver(Arc::new(crate::net_guard::SafeDnsResolver {
            allow_private_loopback: cfg!(test),
        }))
        .build()
        .map_err(|e| AcmeError(format!("build http client: {e}")))
}

pub(super) async fn ensure_certificate(
    opts: &AcmeOptions,
) -> Result<IssuedCertificate, AcmeFailure> {
    tokio::fs::create_dir_all(&opts.tls_dir)
        .await
        .map_err(|e| AcmeError(format!("create tls dir: {e}")))?;

    let secret_path = opts.tls_dir.join("node-secret");
    let account_key_path = opts.tls_dir.join("account-key.pem");
    let cert_path = opts.tls_dir.join("cert.pem");
    let key_path = opts.tls_dir.join("key.pem");

    let node_secret = load_or_create_secret(&secret_path).await?;
    let existing_cert = read_text_if_present(&cert_path).await?;
    let existing_key = read_text_if_present(&key_path).await?;
    let existing_account_key = read_text_if_present(&account_key_path).await?;

    let known_domain = opts
        .domain
        .as_deref()
        .map(|d| d.trim().trim_end_matches('.').to_ascii_lowercase())
        .filter(|d| !d.is_empty());

    let (node_id, preferred_version) = resolve_local_node_id(
        existing_cert.as_deref(),
        &node_secret,
        known_domain.as_deref().unwrap_or(""),
    )
    .await;

    let enforce_https = opts.http_client.is_none();
    let client = match &opts.http_client {
        Some(c) => c.clone(),
        None => build_acme_http_client()?,
    };

    if let (Some(cert_pem), Some(key_pem), Some(domain)) =
        (existing_cert, existing_key, known_domain.as_ref())
    {
        let expected = vec![format!("*.{node_id}.{domain}")];
        if !certificate_needs_renewal(&cert_pem, &expected, now_epoch_secs())
            && cert_matches_key(&cert_pem, &key_pem)
        {
            let public_ip =
                fetch_public_ip_best_effort(&client, &opts.coordinator_url, enforce_https).await;
            return Ok(IssuedCertificate {
                node_id,
                domain: domain.clone(),
                cert_pem,
                key_pem,
                account_key_pem: existing_account_key.unwrap_or_default(),
                public_ip,
            });
        }
    }

    let issued = obtain_certificate(CertObtainReq {
        client: &client,
        coordinator_url: &opts.coordinator_url,
        node_secret: &node_secret,
        preferred_version,
        domain_override: known_domain.as_deref(),
        existing_account_key_pem: existing_account_key.as_deref(),
        poll_interval: opts.poll_interval,
        max_polls: opts.max_polls,
        enforce_https,
    })
    .await?;

    // A spawned task finishes the three writes even when the loop is stopped meanwhile, so a
    // stop never leaves a new key beside an old certificate.
    let to_write = issued.clone();
    tokio::spawn(async move {
        if !cert_matches_key(&to_write.cert_pem, &to_write.key_pem) {
            return Err(AcmeError(
                "issued ACME certificate does not match private key".into(),
            ));
        }
        write_atomic(&account_key_path, &to_write.account_key_pem, 0o600).await?;
        write_atomic(&key_path, &to_write.key_pem, 0o600).await?;
        write_atomic(&cert_path, &to_write.cert_pem, 0o644).await
    })
    .await
    .map_err(|e| AcmeError(format!("certificate write task: {e}")))??;

    Ok(issued)
}

/// Sets up direct TLS without waiting on the network.
///
/// Manual cert files load at once. With a coordinator, only local work runs here (node secret,
/// a certificate on disk that still serves); issuance, renewal and the public IP run in the
/// background loop, so the port binds and serves plain HTTP first.
pub(crate) async fn start_tls_manager(
    cfg: TlsManagerCfg<'_>,
) -> Result<TlsManagerHandle, AcmeError> {
    if let (Some(cf), Some(kf)) = (cfg.cert_file, cfg.key_file) {
        let cert_pem = tokio::fs::read_to_string(cf)
            .await
            .map_err(|e| AcmeError(format!("read cert file: {e}")))?;
        let key_pem = tokio::fs::read_to_string(kf)
            .await
            .map_err(|e| AcmeError(format!("read key file: {e}")))?;
        cfg.resolver
            .update(Some(&TlsMaterial { cert_pem, key_pem }))
            .map_err(|e| AcmeError(e.to_string()))?;
        let info = TlsInfo {
            has_cert: true,
            ..TlsInfo::default()
        };
        return Ok(TlsManagerHandle::fixed(info));
    }

    let Some(coord_url) = cfg.coordinator_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(TlsManagerHandle::fixed(TlsInfo::default()));
    };

    let clean_domain = cfg
        .direct_domain
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let mut opts = AcmeOptions::new(cfg.tls_dir.to_path_buf(), coord_url.to_string());
    opts.domain = Some(clean_domain);
    Ok(start_acme_manager(opts, cfg.resolver).await)
}

/// The coordinator path of `start_tls_manager`: local setup now, the network in the loop.
async fn start_acme_manager(
    opts: AcmeOptions,
    resolver: Arc<DynamicCertResolver>,
) -> TlsManagerHandle {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let domain = opts.domain.clone().unwrap_or_default();
    let info = load_local_tls(&opts.tls_dir, &domain, &resolver).await;
    let (info_tx, info_rx) = watch::channel(info);
    spawn_renewal_loop(opts, resolver, info_tx, shutdown_rx);
    TlsManagerHandle {
        info: info_rx,
        shutdown_tx,
    }
}

/// The node id and, when the certificate on disk still serves this node, that certificate
/// in the resolver. Nothing here touches the network.
async fn load_local_tls(tls_dir: &Path, domain: &str, resolver: &DynamicCertResolver) -> TlsInfo {
    let mut info = TlsInfo {
        direct_domain: Some(domain.to_string()),
        ..TlsInfo::default()
    };
    let secret = match load_or_create_secret(&tls_dir.join("node-secret")).await {
        Ok(secret) => secret,
        Err(err) => {
            eprintln!("[bitlumen:tls] node secret unavailable: {err}");
            return info;
        }
    };
    let existing_cert = read_text_if_present(&tls_dir.join("cert.pem"))
        .await
        .ok()
        .flatten();
    let (node_id, _version) =
        resolve_local_node_id(existing_cert.as_deref(), &secret, domain).await;
    if let Some(material) = load_serving_cert(tls_dir, &node_id, domain).await {
        match resolver.update(Some(&material)) {
            Ok(()) => info.has_cert = true,
            Err(e) => eprintln!("[bitlumen:tls] certificate on disk unusable: {e}"),
        }
    }
    info.node_id = Some(node_id);
    info
}

/// The certificate and key on disk while the certificate names `*.<node_id>.<domain>` and has
/// not expired, even inside the renewal window: serving it beats an empty resolver while a
/// renewal keeps failing.
async fn load_serving_cert(tls_dir: &Path, node_id: &str, domain: &str) -> Option<TlsMaterial> {
    let cert_pem = read_text_if_present(&tls_dir.join("cert.pem"))
        .await
        .ok()
        .flatten()?;
    let key_pem = read_text_if_present(&tls_dir.join("key.pem"))
        .await
        .ok()
        .flatten()?;
    let expected = [format!("*.{node_id}.{domain}")];
    if !certificate_still_serves(&cert_pem, &expected, now_epoch_secs()) {
        return None;
    }
    if !cert_matches_key(&cert_pem, &key_pem) {
        eprintln!(
            "[bitlumen:tls] cert.pem and key.pem in {} do not match; no certificate until the next issuance",
            tls_dir.display()
        );
        return None;
    }
    Some(TlsMaterial { cert_pem, key_pem })
}

async fn load_or_create_secret(path: &Path) -> Result<String, AcmeError> {
    if let Some(existing) = read_text_if_present(path).await? {
        let trimmed = existing.trim();
        if trimmed.len() >= 32
            && trimmed.len() <= 128
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Ok(trimmed.to_string());
        }
    }
    let mut raw = [0u8; 32];
    SystemRandom::new()
        .fill(&mut raw)
        .map_err(|_| AcmeError("CSPRNG failure".into()))?;
    let secret = URL_SAFE_NO_PAD.encode(raw);
    write_atomic(path, &format!("{secret}\n"), 0o600).await?;
    Ok(secret)
}

async fn read_text_if_present(path: &Path) -> Result<Option<String>, AcmeError> {
    match tokio::fs::read_to_string(path).await {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(AcmeError(format!("read {}: {e}", path.display()))),
    }
}

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

async fn write_atomic(path: &Path, content: &str, mode: u32) -> Result<(), AcmeError> {
    use tokio::io::AsyncWriteExt;

    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| AcmeError(format!("mkdir {}: {e}", parent.display())))?;
    }
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));

    let mut open_opts = tokio::fs::OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    open_opts.mode(mode);
    #[cfg(not(unix))]
    let _ = mode;

    let mut file = open_opts
        .open(&tmp_path)
        .await
        .map_err(|e| AcmeError(format!("create {}: {e}", tmp_path.display())))?;

    if let Err(e) = file.write_all(content.as_bytes()).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(AcmeError(format!("write {}: {e}", tmp_path.display())));
    }
    if let Err(e) = file.flush().await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(AcmeError(format!("flush {}: {e}", tmp_path.display())));
    }
    if let Err(e) = file.sync_all().await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(AcmeError(format!("sync {}: {e}", tmp_path.display())));
    }
    drop(file);

    if let Err(e) = tokio::fs::rename(&tmp_path, path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(AcmeError(format!("rename {}: {e}", path.display())));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::url::{node_id_of_secret, node_id_v2_of_secret, NODE_ID_HEX_LEN};
    use super::*;
    use axum::extract::{Path as AxumPath, State};
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, head, post};
    use axum::{Json, Router};
    use rcgen::{CertificateParams as RcParams, KeyPair, PKCS_ECDSA_P256_SHA256};
    use sha2::{Digest, Sha256};
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockCoordState {
        base_url: String,
        challenges: Arc<Mutex<Vec<(String, String)>>>,
        deletes: Arc<Mutex<usize>>,
        ca_cert: Option<Arc<rcgen::Certificate>>,
        ca_key: Option<Arc<KeyPair>>,
        issued_domains: Arc<Mutex<Vec<String>>>,
        nonce_seq: Arc<Mutex<u64>>,
        /// When set, `/acme/eab` answers only after a permit is added.
        eab_gate: Option<Arc<tokio::sync::Semaphore>>,
        eab_calls: Arc<Mutex<usize>>,
        /// When set, `/acme/eab` refuses with this status and `Retry-After` value.
        eab_refusal: Option<(StatusCode, Option<String>)>,
        /// Last DER CSR received at `/acme/order/1/finalize`, so `/acme/cert/1` signs the caller's key.
        last_csr_der: Option<Vec<u8>>,
        /// Simulates an older coordinator that ignores `nodeIdVersion: 2` and always answers v1.
        legacy_v1_only: bool,
    }

    impl MockCoordState {
        fn next_nonce(&self) -> String {
            let mut g = self.nonce_seq.lock().unwrap();
            *g += 1;
            format!("nonce-{}", *g)
        }
    }

    async fn mock_coord_acct(
        State(st): State<Arc<Mutex<MockCoordState>>>,
        Json(jws): Json<serde_json::Value>,
    ) -> Response {
        let payload_b64 = jws.get("payload").and_then(|v| v.as_str()).unwrap();
        let payload: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload_b64).unwrap()).unwrap();
        let (base, nonce) = {
            let g = st.lock().unwrap();
            (g.base_url.clone(), g.next_nonce())
        };
        if payload.get("contact") != Some(&serde_json::json!(["mailto:acme@bitlumen.org"])) {
            return IntoResponse::into_response((
                StatusCode::BAD_REQUEST,
                [(header::HeaderName::from_static("replay-nonce"), nonce)],
                Json(serde_json::json!({
                    "type": "urn:ietf:params:acme:error:malformed",
                    "detail": "Accounts must have at least one contact.",
                })),
            ));
        }
        IntoResponse::into_response((
            StatusCode::CREATED,
            [
                (header::LOCATION, format!("{base}/acme/acct/1")),
                (header::HeaderName::from_static("replay-nonce"), nonce),
            ],
            Json(serde_json::json!({ "status": "valid" })),
        ))
    }

    async fn mock_coord_order(
        State(st): State<Arc<Mutex<MockCoordState>>>,
        Json(jws): Json<serde_json::Value>,
    ) -> impl IntoResponse {
        let payload_b64 = jws.get("payload").and_then(|v| v.as_str()).unwrap();
        let payload: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload_b64).unwrap()).unwrap();
        let domains: Vec<String> = payload["identifiers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["value"].as_str().unwrap().to_string())
            .collect();
        let (base, nonce) = {
            let g = st.lock().unwrap();
            *g.issued_domains.lock().unwrap() = domains;
            (g.base_url.clone(), g.next_nonce())
        };
        (
            StatusCode::CREATED,
            [
                (header::LOCATION, format!("{base}/acme/order/1")),
                (header::HeaderName::from_static("replay-nonce"), nonce),
            ],
            Json(serde_json::json!({
                "status": "pending",
                "authorizations": [format!("{base}/acme/authz/1")],
                "finalize": format!("{base}/acme/order/1/finalize"),
            })),
        )
    }

    async fn mock_coord_authz(
        State(st): State<Arc<Mutex<MockCoordState>>>,
        AxumPath(_id): AxumPath<String>,
    ) -> impl IntoResponse {
        let (base, nonce, done) = {
            let g = st.lock().unwrap();
            let done = !g.challenges.lock().unwrap().is_empty();
            (g.base_url.clone(), g.next_nonce(), done)
        };
        let status = if done { "valid" } else { "pending" };
        (
            [(header::HeaderName::from_static("replay-nonce"), nonce)],
            Json(serde_json::json!({
                "status": status,
                "challenges": [
                    { "type": "dns-persist-01", "url": format!("{base}/acme/chall/0") },
                    { "type": "dns-01", "url": format!("{base}/acme/chall/1"), "token": "mock-acme-token-123456" }
                ]
            })),
        )
    }

    async fn mock_coord_cert(State(st): State<Arc<Mutex<MockCoordState>>>) -> Response {
        let (domains, csr_der, ca_cert, ca_kp, nonce) = {
            let g = st.lock().unwrap();
            let domains = g.issued_domains.lock().unwrap().clone();
            (
                domains,
                g.last_csr_der.clone(),
                g.ca_cert.clone().unwrap(),
                g.ca_key.clone().unwrap(),
                g.next_nonce(),
            )
        };
        let leaf_cert = if let Some(der) = csr_der {
            use x509_parser::prelude::FromDer;
            struct CsrPublicKey {
                raw_bits: Vec<u8>,
            }
            impl rcgen::PublicKeyData for CsrPublicKey {
                fn der_bytes(&self) -> &[u8] {
                    &self.raw_bits
                }
                fn algorithm(&self) -> &rcgen::SignatureAlgorithm {
                    &PKCS_ECDSA_P256_SHA256
                }
            }
            let (_, csr) =
                x509_parser::certification_request::X509CertificationRequest::from_der(&der)
                    .unwrap();
            let raw_bits = csr
                .certification_request_info
                .subject_pki
                .subject_public_key
                .data
                .to_vec();
            let leaf_params = RcParams::new(domains).unwrap();
            leaf_params
                .signed_by(&CsrPublicKey { raw_bits }, &ca_cert, &ca_kp)
                .unwrap()
        } else {
            let leaf_kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
            let leaf_params = RcParams::new(domains).unwrap();
            leaf_params.signed_by(&leaf_kp, &ca_cert, &ca_kp).unwrap()
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HeaderName::from_static("replay-nonce"),
            nonce.parse().unwrap(),
        );
        (headers, leaf_cert.pem()).into_response()
    }

    async fn mock_coord_eab(
        State(st): State<Arc<Mutex<MockCoordState>>>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        *st.lock().unwrap().eab_calls.lock().unwrap() += 1;
        let (gate, refusal) = {
            let g = st.lock().unwrap();
            (g.eab_gate.clone(), g.eab_refusal.clone())
        };
        if let Some(gate) = gate {
            gate.acquire().await.unwrap().forget();
        }
        if let Some((status, retry_after)) = refusal {
            let mut headers = HeaderMap::new();
            if let Some(value) = retry_after {
                headers.insert(header::RETRY_AFTER, value.parse().unwrap());
            }
            return (status, headers, "busy").into_response();
        }
        let secret = body.get("nodeSecret").and_then(|v| v.as_str()).unwrap();
        let req_v2 = body.get("nodeIdVersion").and_then(|v| v.as_u64()) == Some(2);
        let (base, legacy_v1) = {
            let g = st.lock().unwrap();
            (g.base_url.clone(), g.legacy_v1_only)
        };
        let node_id = if req_v2 && !legacy_v1 {
            node_id_v2_of_secret(secret)
        } else {
            node_id_of_secret(secret)
        };
        Json(serde_json::json!({
            "nodeId": node_id,
            "domain": "d.bitlumen.org",
            "publicIp": "203.0.113.10",
            "directoryUrl": format!("{base}/acme/dir"),
            "kid": "eab-kid-1",
            "hmacKey": URL_SAFE_NO_PAD.encode(b"secret-eab-hmac-key")
        }))
        .into_response()
    }

    async fn mock_coord_chall_post(
        State(st): State<Arc<Mutex<MockCoordState>>>,
        Json(body): Json<serde_json::Value>,
    ) -> impl IntoResponse {
        let secret = body.get("nodeSecret").and_then(|v| v.as_str()).unwrap();
        let txt = body
            .get("txt")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        let req_v2 = body.get("nodeIdVersion").and_then(|v| v.as_u64()) == Some(2);
        let node_id = if req_v2 {
            node_id_v2_of_secret(secret)
        } else {
            node_id_of_secret(secret)
        };
        st.lock()
            .unwrap()
            .challenges
            .lock()
            .unwrap()
            .push((node_id, txt));
        Json(serde_json::json!({ "ok": true }))
    }

    fn build_mock_coord_router(state: Arc<Mutex<MockCoordState>>) -> Router {
        Router::new()
            .route("/acme/eab", post(mock_coord_eab))
            .route(
                "/acme/challenge",
                post(mock_coord_chall_post).delete(
                    |State(st): State<Arc<Mutex<MockCoordState>>>| async move {
                        *st.lock().unwrap().deletes.lock().unwrap() += 1;
                        Json(serde_json::json!({ "ok": true }))
                    },
                ),
            )
            .route(
                "/acme/dir",
                get(|State(st): State<Arc<Mutex<MockCoordState>>>| async move {
                    let base = st.lock().unwrap().base_url.clone();
                    Json(serde_json::json!({
                        "newNonce": format!("{base}/acme/nonce"),
                        "newAccount": format!("{base}/acme/acct"),
                        "newOrder": format!("{base}/acme/order"),
                    }))
                }),
            )
            .route(
                "/acme/nonce",
                head(|State(st): State<Arc<Mutex<MockCoordState>>>| async move {
                    let nonce = st.lock().unwrap().next_nonce();
                    (
                        [(header::HeaderName::from_static("replay-nonce"), nonce)],
                        StatusCode::NO_CONTENT,
                    )
                }),
            )
            .route("/acme/acct", post(mock_coord_acct))
            .route("/acme/order", post(mock_coord_order))
            .route("/acme/authz/{id}", post(mock_coord_authz))
            .route(
                "/acme/chall/1",
                post(|State(st): State<Arc<Mutex<MockCoordState>>>| async move {
                    let nonce = st.lock().unwrap().next_nonce();
                    (
                        [(header::HeaderName::from_static("replay-nonce"), nonce)],
                        Json(serde_json::json!({ "status": "processing" })),
                    )
                }),
            )
            .route(
                "/acme/order/1/finalize",
                post(
                    |State(st): State<Arc<Mutex<MockCoordState>>>,
                     Json(jws): Json<serde_json::Value>| async move {
                        let csr_der = jws
                            .get("payload")
                            .and_then(|v| v.as_str())
                            .and_then(|b64| URL_SAFE_NO_PAD.decode(b64).ok())
                            .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
                            .and_then(|p| p.get("csr").and_then(|v| v.as_str()).map(str::to_string))
                            .and_then(|csr_b64| URL_SAFE_NO_PAD.decode(csr_b64).ok());
                        let (base, nonce) = {
                            let mut g = st.lock().unwrap();
                            if let Some(der) = csr_der {
                                g.last_csr_der = Some(der);
                            }
                            (g.base_url.clone(), g.next_nonce())
                        };
                        (
                            [(header::HeaderName::from_static("replay-nonce"), nonce)],
                            Json(serde_json::json!({
                                "status": "valid",
                                "authorizations": [],
                                "finalize": format!("{base}/acme/order/1/finalize"),
                                "certificate": format!("{base}/acme/cert/1"),
                            })),
                        )
                    },
                ),
            )
            .route("/acme/cert/1", post(mock_coord_cert))
            .with_state(state)
    }

    struct MockCoordinator {
        state: Arc<Mutex<MockCoordState>>,
        addr: std::net::SocketAddr,
        task: tokio::task::JoinHandle<()>,
    }

    async fn start_mock_coordinator() -> MockCoordinator {
        crate::config::install_ring_crypto_provider();

        let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut ca_params = RcParams::new(vec!["Mock ACME Root".to_string()]).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();

        let state = Arc::new(Mutex::new(MockCoordState {
            ca_cert: Some(Arc::new(ca_cert)),
            ca_key: Some(Arc::new(ca_key)),
            ..Default::default()
        }));
        let app = build_mock_coord_router(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        state.lock().unwrap().base_url = format!("http://{addr}");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        MockCoordinator { state, addr, task }
    }

    fn mock_acme_options(dir: &Path, addr: std::net::SocketAddr) -> AcmeOptions {
        let mut opts = AcmeOptions::new(dir.to_path_buf(), format!("http://{addr}"));
        opts.domain = Some("d.bitlumen.org".to_string());
        opts.poll_interval = Duration::from_millis(10);
        opts.max_polls = 10;
        opts.http_client = Some(reqwest::Client::new());
        opts
    }

    fn test_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("bitlumen-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[tokio::test]
    async fn mock_coordinator_acme_dns01_issues_wildcard_cert() {
        let MockCoordinator {
            state,
            addr,
            task: server_task,
        } = start_mock_coordinator().await;
        let dir = test_dir("acme-test");
        let opts = mock_acme_options(&dir, addr);

        let issued = ensure_certificate(&opts).await.expect("ACME cert issued");
        assert!(is_valid_node_id_v2(&issued.node_id));
        let expected_domains = vec![format!("*.{}.d.bitlumen.org", issued.node_id)];
        assert_eq!(
            *state.lock().unwrap().issued_domains.lock().unwrap(),
            expected_domains
        );
        assert_eq!(issued.public_ip, Some("203.0.113.10".parse().unwrap()));
        assert!(!certificate_needs_renewal(
            &issued.cert_pem,
            &expected_domains,
            now_epoch_secs()
        ));
        assert_eq!(*state.lock().unwrap().deletes.lock().unwrap(), 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let key_mode = std::fs::metadata(dir.join("key.pem"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let acct_mode = std::fs::metadata(dir.join("account-key.pem"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let cert_mode = std::fs::metadata(dir.join("cert.pem"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(key_mode, 0o600);
            assert_eq!(acct_mode, 0o600);
            assert_eq!(cert_mode, 0o644);
        }

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn production_ensure_certificate_rejects_http_and_private_urls() {
        let dir = std::env::temp_dir().join(format!("bitlumen-acme-ssrf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for bad_url in [
            "http://example.com",
            "https://127.0.0.1:8443",
            "https://169.254.169.254",
        ] {
            let opts = AcmeOptions::new(dir.clone(), bad_url.to_string());
            let err = ensure_certificate(&opts)
                .await
                .expect_err("production ACME must reject http/private URL");
            assert!(
                err.error.0.contains("blocked ACME URL"),
                "unexpected error for {bad_url}: {err}"
            );
        }
        let id = node_id_of_secret("test-secret");
        assert_eq!(id.len(), NODE_ID_HEX_LEN);
        assert!(id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        let expected_prefix = hex::encode(&Sha256::digest(b"test-secret")[..NODE_ID_HEX_LEN / 2]);
        assert_eq!(id, expected_prefix);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_issuance_backs_off_from_five_minutes_with_jitter() {
        use super::renew::{jittered, retry_delay};
        let minutes = |failures| retry_delay(failures).as_secs() / 60;
        let schedule: Vec<u64> = (1..=7).map(minutes).collect();
        assert_eq!(schedule, [5, 10, 20, 40, 60, 60, 60]);
        assert_eq!(minutes(0), 5);
        assert_eq!(minutes(u32::MAX), 60);
        // Even with every wait 20 % short, the first hour holds at most 5 attempts (the CA
        // allows 5 failed validations per hostname per hour).
        let mut at = Duration::ZERO;
        let mut in_first_hour = 0;
        for failures in 0..10 {
            if at < Duration::from_secs(60 * 60) {
                in_first_hour += 1;
            }
            at += jittered(retry_delay(failures + 1), -1.0);
        }
        assert!(
            in_first_hour <= 5,
            "{in_first_hour} attempts in the first hour"
        );
        let ten = Duration::from_secs(600);
        assert_eq!(jittered(ten, 1.0), Duration::from_secs(720));
        assert_eq!(jittered(ten, -1.0), Duration::from_secs(480));
        assert_eq!(jittered(ten, 5.0), Duration::from_secs(720), "clamped");
        assert_eq!(jittered(ten, 0.0), ten);
    }

    #[test]
    fn saved_backoff_is_bounded_and_retry_after_is_never_shortened() {
        use super::renew::{next_wait, saved_wait, RetryState};
        let at = |next_attempt_epoch| RetryState {
            failures: 3,
            next_attempt_epoch,
        };
        let hour = Duration::from_secs(60 * 60);
        assert_eq!(saved_wait(at(1_000 + 300), 1_000), Duration::from_secs(300));
        assert_eq!(
            saved_wait(at(i64::MAX), 1_000),
            hour,
            "far future is one step"
        );
        assert_eq!(saved_wait(at(1_000 + 10 * 86_400), 1_000), hour);
        assert_eq!(saved_wait(at(0), 1_000), Duration::ZERO);

        let asked = Some(Duration::from_secs(120));
        assert_eq!(next_wait(asked, 1, -1.0), Duration::from_secs(144));
        assert_eq!(next_wait(asked, 1, 0.0), Duration::from_secs(120));
        assert_eq!(next_wait(None, 2, -1.0), Duration::from_secs(480));
    }

    #[tokio::test]
    async fn a_failed_attempt_is_remembered_across_restarts() {
        use super::renew::load_retry_state;
        let dir = test_dir("acme-retry");
        let (handle, _resolver) = start_with_failing_coordinator(&dir).await;
        let mut updates = handle.updates();
        tokio::time::timeout(Duration::from_secs(5), updates.wait_for(|i| i.attempted))
            .await
            .expect("the first attempt runs at once")
            .unwrap();
        handle.stop();
        let saved = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state = load_retry_state(&dir).await;
                if state.failures > 0 {
                    break state;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(saved.failures, 1);
        let wait = saved.next_attempt_epoch - now_epoch_secs();
        assert!((239..=361).contains(&wait), "5 min ± 20 %, got {wait} s");

        // The next start waits for that time instead of asking the coordinator at once.
        let coord = start_mock_coordinator().await;
        let resolver = Arc::new(DynamicCertResolver::default());
        let handle = start_acme_manager(mock_acme_options(&dir, coord.addr), resolver).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(*coord.state.lock().unwrap().eab_calls.lock().unwrap(), 0);
        assert!(!handle.info().attempted);
        handle.stop();
        coord.task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `y-m-d` of a Unix day number (Howard Hinnant's `civil_from_days`).
    fn civil_from_days(days: i64) -> (i32, u8, u8) {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
        let year = (yoe + era * 400 + i64::from(month <= 2)) as i32;
        (year, month, day)
    }

    /// Writes a node secret and a certificate for that node expiring `days_left` days from now.
    fn write_disk_cert(dir: &Path, days_left: i64) -> String {
        std::fs::create_dir_all(dir).unwrap();
        let secret = "disk-cert-test-secret-0123456789abcdef";
        std::fs::write(dir.join("node-secret"), format!("{secret}\n")).unwrap();
        let node_id = node_id_of_secret(secret);
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params = RcParams::new(vec![format!("*.{node_id}.d.bitlumen.org")]).unwrap();
        let (y, m, d) = civil_from_days(now_epoch_secs() / 86_400 + days_left);
        params.not_before = rcgen::date_time_ymd(2020, 1, 1);
        params.not_after = rcgen::date_time_ymd(y, m, d);
        let cert = params.self_signed(&key).unwrap();
        std::fs::write(dir.join("cert.pem"), cert.pem()).unwrap();
        std::fs::write(dir.join("key.pem"), key.serialize_pem()).unwrap();
        node_id
    }

    async fn start_with_failing_coordinator(
        dir: &Path,
    ) -> (TlsManagerHandle, Arc<DynamicCertResolver>) {
        crate::config::install_ring_crypto_provider();
        let resolver = Arc::new(DynamicCertResolver::default());
        // A blocked coordinator URL: every issuance and renewal attempt fails.
        let handle = tokio::time::timeout(
            Duration::from_secs(5),
            start_tls_manager(TlsManagerCfg {
                tls_dir: dir,
                cert_file: None,
                key_file: None,
                coordinator_url: Some("https://127.0.0.1:9"),
                direct_domain: "d.bitlumen.org",
                resolver: resolver.clone(),
            }),
        )
        .await
        .expect("start_tls_manager must not wait on the network")
        .unwrap();
        (handle, resolver)
    }

    #[tokio::test]
    async fn unexpired_disk_cert_is_served_while_renewal_fails() {
        let dir = test_dir("acme-disk");
        let node_id = write_disk_cert(&dir, 2);
        let (handle, resolver) = start_with_failing_coordinator(&dir).await;
        assert!(
            resolver.has_cert(),
            "a cert in its renewal window still serves"
        );
        let info = handle.info();
        assert!(info.has_cert);
        assert_eq!(info.node_id.as_deref(), Some(node_id.as_str()));
        assert_eq!(info.direct_domain.as_deref(), Some("d.bitlumen.org"));
        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);

        let dir = test_dir("acme-expired");
        write_disk_cert(&dir, -2);
        let (handle, resolver) = start_with_failing_coordinator(&dir).await;
        assert!(!resolver.has_cert(), "an expired cert is not served");
        assert!(!handle.info().has_cert);
        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn disk_cert_with_another_key_is_not_served() {
        let dir = test_dir("acme-mismatch");
        write_disk_cert(&dir, 20);
        let other = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        std::fs::write(dir.join("key.pem"), other.serialize_pem()).unwrap();
        let (handle, resolver) = start_with_failing_coordinator(&dir).await;
        assert!(
            !resolver.has_cert(),
            "a key from another issuance is not served"
        );
        assert!(!handle.info().has_cert);
        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn coordinator_refusal_carries_its_bounded_retry_after() {
        let coord = start_mock_coordinator().await;
        let dir = test_dir("acme-busy");
        let cases = [
            (StatusCode::TOO_MANY_REQUESTS, Some("120"), Some(120)),
            (StatusCode::TOO_MANY_REQUESTS, Some("5"), Some(60)),
            (StatusCode::SERVICE_UNAVAILABLE, Some("99999"), Some(3600)),
            (StatusCode::SERVICE_UNAVAILABLE, None, None),
            (StatusCode::SERVICE_UNAVAILABLE, Some("soon"), None),
            (StatusCode::INTERNAL_SERVER_ERROR, Some("120"), None),
        ];
        for (status, header, want) in cases {
            coord.state.lock().unwrap().eab_refusal = Some((status, header.map(str::to_string)));
            let err = ensure_certificate(&mock_acme_options(&dir, coord.addr))
                .await
                .expect_err("a refused EAB fails the attempt");
            assert_eq!(
                err.retry_after,
                want.map(Duration::from_secs),
                "{status} Retry-After {header:?}"
            );
        }
        coord.task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn manager_returns_before_issuance_and_publishes_the_late_certificate() {
        let coord = start_mock_coordinator().await;
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        coord.state.lock().unwrap().eab_gate = Some(gate.clone());
        let dir = test_dir("acme-late");
        let resolver = Arc::new(DynamicCertResolver::default());

        let handle = tokio::time::timeout(
            Duration::from_secs(2),
            start_acme_manager(mock_acme_options(&dir, coord.addr), resolver.clone()),
        )
        .await
        .expect("the manager must not wait for the coordinator");
        let first = handle.info();
        assert!(!first.has_cert && !resolver.has_cert());
        assert!(first.node_id.is_some(), "the node id is local");
        assert_eq!(first.public_ip, None);

        let mut updates = handle.updates();
        gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(10), updates.changed())
            .await
            .expect("the first certificate is issued without waiting 12 h")
            .unwrap();
        let info = updates.borrow_and_update().clone();
        assert!(resolver.has_cert());
        assert!(info.has_cert);
        assert_eq!(info.public_ip, Some("203.0.113.10".parse().unwrap()));
        assert_eq!(info.direct_domain.as_deref(), Some("d.bitlumen.org"));
        assert_eq!(info.node_id, first.node_id);

        handle.stop();
        coord.task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn existing_v1_cert_preserves_v1_node_id_and_legacy_coordinator_falls_back() {
        // 1. Existing v1 disk cert keeps its v1 node_id (devices stay paired).
        let dir_v1 = test_dir("acme-keep-v1");
        let v1_id = write_disk_cert(&dir_v1, 45);
        assert!(url::is_valid_node_id_v1(&v1_id));
        let (handle_v1, resolver_v1) = start_with_failing_coordinator(&dir_v1).await;
        assert!(resolver_v1.has_cert());
        assert_eq!(handle_v1.info().node_id.as_deref(), Some(v1_id.as_str()));
        handle_v1.stop();
        let _ = std::fs::remove_dir_all(&dir_v1);

        // 2. Fresh install against a legacy v1-only coordinator falls back smoothly to v1.
        let coord = start_mock_coordinator().await;
        coord.state.lock().unwrap().legacy_v1_only = true;
        let dir_fb = test_dir("acme-v1-fallback");
        let opts = mock_acme_options(&dir_fb, coord.addr);
        let issued = ensure_certificate(&opts).await.expect("v1 fallback issued");
        assert!(url::is_valid_node_id_v1(&issued.node_id));
        coord.task.abort();
        let _ = std::fs::remove_dir_all(&dir_fb);
    }
}
