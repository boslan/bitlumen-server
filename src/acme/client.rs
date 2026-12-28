use std::net::IpAddr;
use std::time::Duration;

use p256::ecdsa::SigningKey;
use p256::pkcs8::DecodePrivateKey;
use rcgen::{KeyPair, PKCS_ECDSA_P256_SHA256};
use serde::Deserialize;

use super::challenge::{
    cleanup_coordinator_challenges, fulfill_dns_authorization, wait_for_valid_order, AcmeOrder,
    ChallengeCtx, OrderCtx,
};
use super::crypto::{
    build_csr_base64url, build_external_account_binding, export_ec_public_jwk, AcmeJwsSession,
    AuthMode, EcPublicJwk,
};
use super::url::{
    default_acme_contact, node_id_of_secret, node_id_v2_of_secret, validate_acme_url, NodeIdVersion,
};
use super::{AcmeError, AcmeFailure, IssuedCertificate};

#[derive(Debug, Deserialize)]
struct EabResponse {
    #[serde(rename = "nodeId")]
    node_id: Option<String>,
    domain: String,
    #[serde(rename = "directoryUrl")]
    directory_url: String,
    kid: Option<String>,
    #[serde(rename = "hmacKey")]
    hmac_key: Option<String>,
    #[serde(rename = "publicIp")]
    public_ip: Option<String>,
}

struct ParsedEab {
    node_id: Option<String>,
    domain: String,
    directory_url: String,
    kid: Option<String>,
    hmac_key: Option<String>,
    public_ip: Option<IpAddr>,
}

#[derive(Debug, Deserialize)]
struct AcmeDirectory {
    #[serde(rename = "newNonce")]
    new_nonce: String,
    #[serde(rename = "newAccount")]
    new_account: String,
    #[serde(rename = "newOrder")]
    new_order: String,
}

pub(super) struct CertObtainReq<'a> {
    pub(super) client: &'a reqwest::Client,
    pub(super) coordinator_url: &'a str,
    pub(super) node_secret: &'a str,
    pub(super) preferred_version: NodeIdVersion,
    pub(super) domain_override: Option<&'a str>,
    pub(super) existing_account_key_pem: Option<&'a str>,
    pub(super) poll_interval: Duration,
    pub(super) max_polls: usize,
    pub(super) enforce_https: bool,
}

struct AccountAndOrder {
    session: AcmeJwsSession,
    account_url: String,
    account_jwk: EcPublicJwk,
    account_key_pair: KeyPair,
    cert_key_pair: KeyPair,
    order_url: Option<String>,
    order: AcmeOrder,
}

async fn compute_node_id_pair(node_secret: &str) -> Result<(String, String), AcmeError> {
    let v1_id = node_id_of_secret(node_secret);
    let owned = node_secret.to_string();
    let v2_id = tokio::task::spawn_blocking(move || node_id_v2_of_secret(&owned))
        .await
        .map_err(|e| AcmeError(format!("compute v2 nodeId: {e}")))?;
    Ok((v1_id, v2_id))
}

pub(super) async fn obtain_certificate(
    req: CertObtainReq<'_>,
) -> Result<IssuedCertificate, AcmeFailure> {
    let base_url = req.coordinator_url.trim_end_matches('/');
    validate_acme_url(base_url, req.enforce_https)?;
    let eab = request_coordinator_eab(req.client, base_url, req.node_secret, req.preferred_version)
        .await?;
    validate_acme_url(&eab.directory_url, req.enforce_https)?;

    let domain = req
        .domain_override
        .unwrap_or(&eab.domain)
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let (v1_id, v2_id) = compute_node_id_pair(req.node_secret).await?;
    let (node_id, effective_version) = match eab.node_id.as_deref() {
        Some(returned) if returned == v2_id => (v2_id, NodeIdVersion::V2),
        Some(returned) if returned == v1_id => (v1_id, NodeIdVersion::V1),
        Some(_) => return Err(AcmeError("coordinator returned unexpected nodeId".into()).into()),
        None => match req.preferred_version {
            NodeIdVersion::V2 => (v2_id, NodeIdVersion::V2),
            NodeIdVersion::V1 => (v1_id, NodeIdVersion::V1),
        },
    };
    let domains = vec![format!("*.{node_id}.{domain}")];
    let mut state = setup_account_and_order(&req, &eab, &domain, &domains).await?;

    let order_ctx = OrderCtx {
        client: req.client,
        base_url,
        node_secret: req.node_secret,
        node_id_version: effective_version,
        poll_interval: req.poll_interval,
        max_polls: req.max_polls,
        enforce_https: req.enforce_https,
    };
    let mut published = false;
    let flow_res = authorize_and_fetch_cert(&mut state, &domains, &order_ctx, &mut published).await;

    if published {
        cleanup_coordinator_challenges(req.client, base_url, req.node_secret, effective_version)
            .await;
    }

    let cert_pem = flow_res?;
    Ok(IssuedCertificate {
        node_id,
        domain,
        cert_pem,
        key_pem: state.cert_key_pair.serialize_pem(),
        account_key_pem: state.account_key_pair.serialize_pem(),
        public_ip: eab.public_ip,
    })
}

async fn setup_account_and_order(
    req: &CertObtainReq<'_>,
    eab: &ParsedEab,
    domain: &str,
    domains: &[String],
) -> Result<AccountAndOrder, AcmeError> {
    let account_key_pair = match req.existing_account_key_pem {
        Some(pem) if !pem.trim().is_empty() => {
            KeyPair::from_pem(pem).map_err(|e| AcmeError(format!("parse account key PEM: {e}")))?
        }
        _ => KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .map_err(|e| AcmeError(format!("generate P-256 account key: {e}")))?,
    };
    let account_signing = SigningKey::from_pkcs8_der(&account_key_pair.serialize_der())
        .map_err(|e| AcmeError(format!("load account signing key: {e}")))?;
    let account_jwk = export_ec_public_jwk(&account_signing)?;
    let cert_key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(|e| AcmeError(format!("generate P-256 cert key: {e}")))?;

    let directory = fetch_acme_directory(req.client, &eab.directory_url).await?;
    validate_acme_url(&directory.new_nonce, req.enforce_https)?;
    validate_acme_url(&directory.new_account, req.enforce_https)?;
    validate_acme_url(&directory.new_order, req.enforce_https)?;
    let mut session = AcmeJwsSession::new(
        req.client.clone(),
        directory.new_nonce,
        account_signing,
        req.enforce_https,
    );

    let mut account_payload = serde_json::json!({
        "termsOfServiceAgreed": true,
        "contact": [default_acme_contact(domain)],
    });
    if let (Some(kid), Some(hmac_key)) = (eab.kid.as_deref(), eab.hmac_key.as_deref()) {
        account_payload["externalAccountBinding"] =
            build_external_account_binding(kid, hmac_key, &directory.new_account, &account_jwk)?;
    }
    let account_res = session
        .post_json(
            &directory.new_account,
            Some(&account_payload),
            AuthMode::Jwk(&account_jwk),
        )
        .await?;
    let account_url = account_res
        .location
        .ok_or_else(|| AcmeError("ACME newAccount response missing Location header".into()))?;
    validate_acme_url(&account_url, req.enforce_https)?;

    let identifiers: Vec<_> = domains
        .iter()
        .map(|d| serde_json::json!({ "type": "dns", "value": d }))
        .collect();
    let order_payload = serde_json::json!({ "identifiers": identifiers });
    let order_res = session
        .post_json(
            &directory.new_order,
            Some(&order_payload),
            AuthMode::Kid(&account_url),
        )
        .await?;
    let order_url = order_res.location.clone();
    if let Some(ref url) = order_url {
        validate_acme_url(url, req.enforce_https)?;
    }
    let order: AcmeOrder = serde_json::from_value(order_res.body)
        .map_err(|e| AcmeError(format!("invalid ACME newOrder payload: {e}")))?;
    if order.finalize.is_empty() {
        return Err(AcmeError("ACME newOrder missing finalize URL".into()));
    }
    validate_acme_url(&order.finalize, req.enforce_https)?;

    Ok(AccountAndOrder {
        session,
        account_url,
        account_jwk,
        account_key_pair,
        cert_key_pair,
        order_url,
        order,
    })
}

async fn authorize_and_fetch_cert(
    state: &mut AccountAndOrder,
    domains: &[String],
    ctx: &OrderCtx<'_>,
    published: &mut bool,
) -> Result<String, AcmeError> {
    let ch_ctx = ChallengeCtx {
        account_url: &state.account_url,
        account_jwk: &state.account_jwk,
        order: ctx,
    };
    for authz_url in &state.order.authorizations {
        validate_acme_url(authz_url, ctx.enforce_https)?;
        if fulfill_dns_authorization(&mut state.session, authz_url, &ch_ctx).await? {
            *published = true;
        }
    }

    let csr_b64 = build_csr_base64url(domains, &state.cert_key_pair)?;
    let finalize_res = state
        .session
        .post_json(
            &state.order.finalize,
            Some(&serde_json::json!({ "csr": csr_b64 })),
            AuthMode::Kid(&state.account_url),
        )
        .await?;
    let initial_order: Option<AcmeOrder> = serde_json::from_value(finalize_res.body).ok();
    let order_poll_url = state.order_url.as_deref().unwrap_or(&state.order.finalize);
    let finalized =
        wait_for_valid_order(&mut state.session, initial_order, order_poll_url, &ch_ctx).await?;

    let cert_url = finalized
        .certificate
        .ok_or_else(|| AcmeError("valid ACME order missing certificate URL".into()))?;
    validate_acme_url(&cert_url, ctx.enforce_https)?;
    state
        .session
        .post_for_text(&cert_url, &state.account_url)
        .await
}

const RETRY_AFTER_MIN: Duration = Duration::from_secs(60);
const RETRY_AFTER_MAX: Duration = Duration::from_secs(60 * 60);

/// `Retry-After` in seconds, bounded to 1 min … 1 h; an HTTP date or junk is ignored (the
/// loop's own backoff applies).
fn retry_after_of(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let secs: u64 = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(secs).clamp(RETRY_AFTER_MIN, RETRY_AFTER_MAX))
}

async fn request_coordinator_eab(
    client: &reqwest::Client,
    base_url: &str,
    node_secret: &str,
    preferred_version: NodeIdVersion,
) -> Result<ParsedEab, AcmeFailure> {
    let mut payload = serde_json::json!({ "nodeSecret": node_secret });
    if preferred_version == NodeIdVersion::V2 {
        payload["nodeIdVersion"] = serde_json::json!(2);
    }
    let res = client
        .post(format!("{base_url}/acme/eab"))
        .json(&payload)
        .send()
        .await
        .map_err(|e| AcmeError(format!("coordinator /acme/eab: {e}")))?;
    if !res.status().is_success() {
        let busy = matches!(
            res.status(),
            reqwest::StatusCode::TOO_MANY_REQUESTS | reqwest::StatusCode::SERVICE_UNAVAILABLE
        );
        return Err(AcmeFailure {
            error: AcmeError(format!("coordinator /acme/eab failed ({})", res.status())),
            retry_after: busy.then(|| retry_after_of(res.headers())).flatten(),
        });
    }
    let bytes = super::read_acme_bytes_bounded(res).await?;
    let parsed: EabResponse = serde_json::from_slice(&bytes)
        .map_err(|e| AcmeError(format!("invalid /acme/eab payload: {e}")))?;
    Ok(ParsedEab {
        node_id: parsed.node_id,
        domain: parsed.domain,
        directory_url: parsed.directory_url,
        kid: parsed.kid,
        hmac_key: parsed.hmac_key,
        public_ip: parsed
            .public_ip
            .as_deref()
            .and_then(|s| s.trim().parse::<IpAddr>().ok()),
    })
}

async fn fetch_acme_directory(
    client: &reqwest::Client,
    directory_url: &str,
) -> Result<AcmeDirectory, AcmeError> {
    let res = client
        .get(directory_url)
        .send()
        .await
        .map_err(|e| AcmeError(format!("ACME directory: {e}")))?;
    if !res.status().is_success() {
        return Err(AcmeError(format!("ACME directory HTTP {}", res.status())));
    }
    let bytes = super::read_acme_bytes_bounded(res).await?;
    serde_json::from_slice(&bytes)
        .map_err(|e| AcmeError(format!("invalid ACME directory JSON: {e}")))
}
