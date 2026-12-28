use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::SigningKey;
use rcgen::{CertificateParams, DnType, KeyPair};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use x509_parser::extensions::GeneralName;
use x509_parser::pem::parse_x509_pem;

use super::url::{
    node_id_of_secret, node_id_v2_of_secret, truncate_chars, validate_acme_url, NodeIdVersion,
};
use super::AcmeError;

const RENEW_BEFORE_SECS: i64 = 30 * 24 * 60 * 60;
const MAX_BAD_NONCE_RETRIES: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct EcPublicJwk {
    crv: &'static str,
    kty: &'static str,
    x: String,
    y: String,
}

pub(super) enum AuthMode<'a> {
    Kid(&'a str),
    Jwk(&'a EcPublicJwk),
}

pub(super) struct SignedPostReq<'a> {
    pub(super) url: &'a str,
    pub(super) payload: Option<&'a Value>,
    pub(super) auth: AuthMode<'a>,
    pub(super) accept: &'a str,
}

pub(super) struct JwsJsonResponse {
    pub(super) body: Value,
    pub(super) location: Option<String>,
}

pub(super) struct AcmeJwsSession {
    client: reqwest::Client,
    new_nonce_url: String,
    signing_key: SigningKey,
    nonce: Option<String>,
    enforce_https: bool,
}

impl AcmeJwsSession {
    pub(super) fn new(
        client: reqwest::Client,
        new_nonce_url: String,
        signing_key: SigningKey,
        enforce_https: bool,
    ) -> Self {
        Self {
            client,
            new_nonce_url,
            signing_key,
            nonce: None,
            enforce_https,
        }
    }

    pub(super) async fn post_json(
        &mut self,
        url: &str,
        payload: Option<&Value>,
        auth: AuthMode<'_>,
    ) -> Result<JwsJsonResponse, AcmeError> {
        let req = SignedPostReq {
            url,
            payload,
            auth,
            accept: "application/json",
        };
        let res = self.send_signed(&req).await?;
        let location = res
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        let bytes = super::read_acme_bytes_bounded(res).await?;
        let text = String::from_utf8(bytes)
            .map_err(|e| AcmeError(format!("decode ACME response as UTF-8: {e}")))?;
        let body = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text)
                .map_err(|e| AcmeError(format!("parse ACME JSON from {url}: {e}")))?
        };
        Ok(JwsJsonResponse { body, location })
    }

    pub(super) async fn post_for_text(
        &mut self,
        url: &str,
        account_url: &str,
    ) -> Result<String, AcmeError> {
        let req = SignedPostReq {
            url,
            payload: None,
            auth: AuthMode::Kid(account_url),
            accept: "application/pem-certificate-chain",
        };
        let res = self.send_signed(&req).await?;
        let bytes = super::read_acme_bytes_bounded(res).await?;
        String::from_utf8(bytes)
            .map_err(|e| AcmeError(format!("decode ACME cert PEM as UTF-8: {e}")))
    }

    async fn send_signed(
        &mut self,
        req: &SignedPostReq<'_>,
    ) -> Result<reqwest::Response, AcmeError> {
        validate_acme_url(req.url, self.enforce_https)?;
        for attempt in 0..=MAX_BAD_NONCE_RETRIES {
            let nonce = self.take_nonce().await?;
            let body = self.sign_jws(req, &nonce)?;
            let res = self
                .client
                .post(req.url)
                .header(reqwest::header::CONTENT_TYPE, "application/jose+json")
                .header(reqwest::header::ACCEPT, req.accept)
                .body(body)
                .send()
                .await
                .map_err(|e| AcmeError(format!("ACME request {}: {e}", req.url)))?;

            if let Some(next_nonce) = res
                .headers()
                .get("replay-nonce")
                .and_then(|v| v.to_str().ok())
            {
                self.nonce = Some(next_nonce.to_string());
            }
            if res.status().is_success() {
                return Ok(res);
            }
            let status = res.status();
            let err_bytes = super::read_acme_bytes_bounded(res)
                .await
                .unwrap_or_default();
            let err_text = String::from_utf8_lossy(&err_bytes).into_owned();
            if attempt < MAX_BAD_NONCE_RETRIES && err_text.contains("badNonce") {
                continue;
            }
            return Err(AcmeError(format!(
                "ACME {} failed ({status}): {}",
                req.url,
                truncate_chars(&err_text, 240)
            )));
        }
        Err(AcmeError("ACME badNonce retry limit exceeded".into()))
    }

    async fn take_nonce(&mut self) -> Result<String, AcmeError> {
        if let Some(n) = self.nonce.take() {
            return Ok(n);
        }
        validate_acme_url(&self.new_nonce_url, self.enforce_https)?;
        let res = self
            .client
            .head(&self.new_nonce_url)
            .send()
            .await
            .map_err(|e| AcmeError(format!("ACME newNonce: {e}")))?;
        let replay = res
            .headers()
            .get("replay-nonce")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| AcmeError("ACME newNonce missing Replay-Nonce header".into()))?;
        Ok(replay.to_string())
    }

    fn sign_jws(&self, req: &SignedPostReq<'_>, nonce: &str) -> Result<String, AcmeError> {
        let mut header = serde_json::json!({
            "alg": "ES256",
            "nonce": nonce,
            "url": req.url,
        });
        match &req.auth {
            AuthMode::Kid(kid) => header["kid"] = Value::String((*kid).to_string()),
            AuthMode::Jwk(jwk) => {
                header["jwk"] = serde_json::to_value(jwk).map_err(|e| AcmeError(e.to_string()))?;
            }
        }
        let protected_b64 = URL_SAFE_NO_PAD.encode(header.to_string().as_bytes());
        let payload_b64 = match req.payload {
            Some(val) => URL_SAFE_NO_PAD.encode(val.to_string().as_bytes()),
            None => String::new(),
        };
        let signing_input = format!("{protected_b64}.{payload_b64}");
        let sig: p256::ecdsa::Signature = self.signing_key.sign(signing_input.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.to_bytes());
        Ok(serde_json::json!({
            "protected": protected_b64,
            "payload": payload_b64,
            "signature": sig_b64,
        })
        .to_string())
    }
}

pub(super) fn export_ec_public_jwk(key: &SigningKey) -> Result<EcPublicJwk, AcmeError> {
    let pt = key.verifying_key().to_encoded_point(false);
    let x = pt
        .x()
        .ok_or_else(|| AcmeError("EC P-256 key missing X coordinate".into()))?;
    let y = pt
        .y()
        .ok_or_else(|| AcmeError("EC P-256 key missing Y coordinate".into()))?;
    Ok(EcPublicJwk {
        crv: "P-256",
        kty: "EC",
        x: URL_SAFE_NO_PAD.encode(x),
        y: URL_SAFE_NO_PAD.encode(y),
    })
}

pub(super) fn dns01_txt_digest(token: &str, jwk: &EcPublicJwk) -> String {
    let canonical = format!(
        r#"{{"crv":"{}","kty":"{}","x":"{}","y":"{}"}}"#,
        jwk.crv, jwk.kty, jwk.x, jwk.y
    );
    let thumbprint = URL_SAFE_NO_PAD.encode(Sha256::digest(canonical.as_bytes()));
    let key_auth = format!("{token}.{thumbprint}");
    URL_SAFE_NO_PAD.encode(Sha256::digest(key_auth.as_bytes()))
}

pub(super) fn build_external_account_binding(
    kid: &str,
    hmac_key: &str,
    new_account_url: &str,
    account_jwk: &EcPublicJwk,
) -> Result<Value, AcmeError> {
    let protected_json = serde_json::json!({
        "alg": "HS256",
        "kid": kid,
        "url": new_account_url,
    });
    let protected_b64 = URL_SAFE_NO_PAD.encode(protected_json.to_string().as_bytes());
    let payload_b64 = URL_SAFE_NO_PAD.encode(
        serde_json::to_string(account_jwk)
            .map_err(|e| AcmeError(e.to_string()))?
            .as_bytes(),
    );
    let key_bytes = URL_SAFE_NO_PAD
        .decode(hmac_key.trim_end_matches('='))
        .map_err(|e| AcmeError(format!("invalid EAB hmacKey: {e}")))?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&key_bytes)
        .map_err(|e| AcmeError(format!("HMAC init failed: {e}")))?;
    mac.update(format!("{protected_b64}.{payload_b64}").as_bytes());
    let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    Ok(serde_json::json!({
        "protected": protected_b64,
        "payload": payload_b64,
        "signature": signature,
    }))
}

pub(super) fn build_csr_base64url(
    domains: &[String],
    key_pair: &KeyPair,
) -> Result<String, AcmeError> {
    let mut params = CertificateParams::new(domains.to_vec())
        .map_err(|e| AcmeError(format!("CSR params: {e}")))?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    if let Some(first) = domains.first() {
        if first.len() <= 64 {
            params.distinguished_name.push(DnType::CommonName, first);
        }
    }
    let csr = params
        .serialize_request(key_pair)
        .map_err(|e| AcmeError(format!("CSR serialize: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(csr.der()))
}

pub(super) fn certificate_needs_renewal(
    cert_pem: &str,
    expected_domains: &[String],
    now_epoch_secs: i64,
) -> bool {
    let Ok((_, pem)) = parse_x509_pem(cert_pem.as_bytes()) else {
        return true;
    };
    let Ok(cert) = pem.parse_x509() else {
        return true;
    };
    if cert.validity().not_after.timestamp() - now_epoch_secs <= RENEW_BEFORE_SECS {
        return true;
    }
    let Ok(Some(san)) = cert.subject_alternative_name() else {
        return !expected_domains.is_empty();
    };
    let present: Vec<String> = san
        .value
        .general_names
        .iter()
        .filter_map(|gn| match gn {
            GeneralName::DNSName(name) => Some(name.to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    expected_domains
        .iter()
        .any(|d| !present.contains(&d.to_ascii_lowercase()))
}

pub(super) fn cert_matches_key(cert_pem: &str, key_pem: &str) -> bool {
    let Ok(key) = KeyPair::from_pem(key_pem) else {
        return false;
    };
    let Ok((_, pem)) = parse_x509_pem(cert_pem.as_bytes()) else {
        return false;
    };
    let Ok(cert) = pem.parse_x509() else {
        return false;
    };
    cert.public_key().raw == key.public_key_der().as_slice()
}

pub(super) fn certificate_still_serves(
    cert_pem: &str,
    expected_domains: &[String],
    now: i64,
) -> bool {
    let Ok((_, pem)) = parse_x509_pem(cert_pem.as_bytes()) else {
        return false;
    };
    let Ok(cert) = pem.parse_x509() else {
        return false;
    };
    if cert.validity().not_after.timestamp() <= now {
        return false;
    }
    !certificate_needs_renewal(cert_pem, expected_domains, 0)
}

fn pick_local_node_id(
    cert_pem: Option<&str>,
    secret: &str,
    domain: &str,
) -> (String, NodeIdVersion) {
    let v1 = node_id_of_secret(secret);
    let v2 = node_id_v2_of_secret(secret);
    if let (Some(pem), false) = (cert_pem, domain.is_empty()) {
        let v1_san = [format!("*.{v1}.{domain}")];
        let v2_san = [format!("*.{v2}.{domain}")];
        if !certificate_needs_renewal(pem, &v1_san, 0) && certificate_needs_renewal(pem, &v2_san, 0)
        {
            return (v1, NodeIdVersion::V1);
        }
    }
    (v2, NodeIdVersion::V2)
}

/// Read-only inspection of the node ID on disk without creating files or directories.
pub(crate) fn inspect_local_node_id_sync(
    tls_dir: &std::path::Path,
    domain: &str,
) -> Option<String> {
    let clean_domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let cert_pem = std::fs::read_to_string(tls_dir.join("cert.pem")).ok();
    if let Ok(raw_secret) = std::fs::read_to_string(tls_dir.join("node-secret")) {
        let secret = raw_secret.trim();
        if !secret.is_empty() {
            return Some(pick_local_node_id(cert_pem.as_deref(), secret, &clean_domain).0);
        }
    }
    let pem = cert_pem?;
    let (_, parsed_pem) = parse_x509_pem(pem.as_bytes()).ok()?;
    let cert = parsed_pem.parse_x509().ok()?;
    let san = cert.subject_alternative_name().ok().flatten()?;
    let suffix = if clean_domain.is_empty() {
        String::new()
    } else {
        format!(".{clean_domain}")
    };
    for name in &san.value.general_names {
        if let GeneralName::DNSName(dns) = name {
            let lower = dns.to_ascii_lowercase();
            let Some(rest) = lower.strip_prefix("*.") else {
                continue;
            };
            let candidate = if !suffix.is_empty() {
                rest.strip_suffix(&suffix)
            } else {
                rest.split('.').next()
            };
            if let Some(nid) = candidate.filter(|s| !s.is_empty() && !s.contains('.')) {
                return Some(nid.to_string());
            }
        }
    }
    None
}

pub(super) async fn resolve_local_node_id(
    existing_cert: Option<&str>,
    secret: &str,
    domain: &str,
) -> (String, NodeIdVersion) {
    let cert = existing_cert.map(str::to_string);
    let secret_owned = secret.to_string();
    let domain_owned = domain.to_string();
    tokio::task::spawn_blocking(move || {
        pick_local_node_id(cert.as_deref(), &secret_owned, &domain_owned)
    })
    .await
    .unwrap_or_else(|_| (node_id_of_secret(secret), NodeIdVersion::V1))
}
