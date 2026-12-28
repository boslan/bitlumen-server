use std::net::IpAddr;
use std::time::Duration;

use serde::Deserialize;

use super::crypto::{dns01_txt_digest, AcmeJwsSession, AuthMode, EcPublicJwk};
use super::url::{validate_acme_url, NodeIdVersion};
use super::AcmeError;

#[derive(Debug, Deserialize)]
pub(super) struct AcmeOrder {
    pub(super) status: String,
    #[serde(default)]
    pub(super) authorizations: Vec<String>,
    #[serde(default)]
    pub(super) finalize: String,
    pub(super) certificate: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AcmeChallenge {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct AcmeAuthorization {
    status: String,
    #[serde(default)]
    challenges: Vec<AcmeChallenge>,
}

pub(super) struct OrderCtx<'a> {
    pub(super) client: &'a reqwest::Client,
    pub(super) base_url: &'a str,
    pub(super) node_secret: &'a str,
    pub(super) node_id_version: NodeIdVersion,
    pub(super) poll_interval: Duration,
    pub(super) max_polls: usize,
    pub(super) enforce_https: bool,
}

pub(super) struct ChallengeCtx<'a> {
    pub(super) account_url: &'a str,
    pub(super) account_jwk: &'a EcPublicJwk,
    pub(super) order: &'a OrderCtx<'a>,
}

pub(super) async fn fulfill_dns_authorization(
    session: &mut AcmeJwsSession,
    authz_url: &str,
    ctx: &ChallengeCtx<'_>,
) -> Result<bool, AcmeError> {
    validate_acme_url(authz_url, ctx.order.enforce_https)?;
    let authz_res = session
        .post_json(authz_url, None, AuthMode::Kid(ctx.account_url))
        .await?;
    let authz: AcmeAuthorization = serde_json::from_value(authz_res.body)
        .map_err(|e| AcmeError(format!("invalid ACME authorization: {e}")))?;
    if authz.status == "valid" {
        return Ok(false);
    }

    let dns_challenge = authz
        .challenges
        .into_iter()
        .find(|c| {
            c.kind == "dns-01"
                && !c.url.is_empty()
                && c.token.as_deref().is_some_and(|t| !t.is_empty())
        })
        .ok_or_else(|| AcmeError("ACME authorization offers no dns-01 challenge".into()))?;
    validate_acme_url(&dns_challenge.url, ctx.order.enforce_https)?;

    let dns_token = dns_challenge.token.as_deref().unwrap_or_default();
    let txt = dns01_txt_digest(dns_token, ctx.account_jwk);
    let mut pub_payload = serde_json::json!({ "nodeSecret": ctx.order.node_secret, "txt": txt });
    if ctx.order.node_id_version == NodeIdVersion::V2 {
        pub_payload["nodeIdVersion"] = serde_json::json!(2);
    }
    let pub_res = ctx
        .order
        .client
        .post(format!("{}/acme/challenge", ctx.order.base_url))
        .json(&pub_payload)
        .send()
        .await
        .map_err(|e| AcmeError(format!("coordinator challenge publish: {e}")))?;
    if !pub_res.status().is_success() {
        return Err(AcmeError(format!(
            "coordinator challenge publish failed ({})",
            pub_res.status()
        )));
    }

    session
        .post_json(
            &dns_challenge.url,
            Some(&serde_json::json!({})),
            AuthMode::Kid(ctx.account_url),
        )
        .await?;

    for _ in 0..ctx.order.max_polls {
        tokio::time::sleep(ctx.order.poll_interval).await;
        let poll = session
            .post_json(authz_url, None, AuthMode::Kid(ctx.account_url))
            .await?;
        let state: AcmeAuthorization = serde_json::from_value(poll.body)
            .map_err(|e| AcmeError(format!("invalid ACME authorization poll: {e}")))?;
        if state.status == "valid" {
            return Ok(true);
        }
        if state.status == "invalid" {
            let detail = state
                .challenges
                .iter()
                .find_map(|c| c.error.as_ref())
                .map(|e| format!(": {e}"))
                .unwrap_or_default();
            return Err(AcmeError(format!(
                "ACME DNS-01 authorization marked invalid{detail}"
            )));
        }
    }
    Err(AcmeError(
        "timed out waiting for ACME DNS-01 authorization".into(),
    ))
}

pub(super) async fn wait_for_valid_order(
    session: &mut AcmeJwsSession,
    initial_order: Option<AcmeOrder>,
    order_url: &str,
    ctx: &ChallengeCtx<'_>,
) -> Result<AcmeOrder, AcmeError> {
    if let Some(order) = initial_order {
        if order.status == "valid" && order.certificate.is_some() {
            return Ok(order);
        }
    }
    for _ in 0..ctx.order.max_polls {
        tokio::time::sleep(ctx.order.poll_interval).await;
        let poll = session
            .post_json(order_url, None, AuthMode::Kid(ctx.account_url))
            .await?;
        let state: AcmeOrder = serde_json::from_value(poll.body)
            .map_err(|e| AcmeError(format!("invalid ACME order poll: {e}")))?;
        if state.status == "valid" && state.certificate.is_some() {
            return Ok(state);
        }
        if state.status == "invalid" {
            return Err(AcmeError("ACME order marked invalid".into()));
        }
    }
    Err(AcmeError(
        "timed out waiting for ACME certificate issuance".into(),
    ))
}

pub(super) async fn cleanup_coordinator_challenges(
    client: &reqwest::Client,
    base_url: &str,
    node_secret: &str,
    node_id_version: NodeIdVersion,
) {
    // Challenge records expire automatically in 5 minutes if cleanup fails.
    let mut payload = serde_json::json!({ "nodeSecret": node_secret });
    if node_id_version == NodeIdVersion::V2 {
        payload["nodeIdVersion"] = serde_json::json!(2);
    }
    let _ = client
        .delete(format!("{base_url}/acme/challenge"))
        .json(&payload)
        .send()
        .await;
}

pub(super) async fn fetch_public_ip_best_effort(
    client: &reqwest::Client,
    coordinator_url: &str,
    enforce_https: bool,
) -> Option<IpAddr> {
    let base = coordinator_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let ip_url = format!("{base}/ip");
    if validate_acme_url(&ip_url, enforce_https).is_err() {
        return None;
    }
    let res = tokio::time::timeout(Duration::from_secs(4), client.get(ip_url).send())
        .await
        .ok()?
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let bytes = super::read_acme_bytes_bounded(res).await.ok()?;
    let body: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    body.get("ip")
        .and_then(|v| v.as_str())
        .and_then(|s| s.trim().parse::<IpAddr>().ok())
}
