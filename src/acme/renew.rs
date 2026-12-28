//! The background ACME loop: issue at once, renew every 12 h, back off after failures.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use tokio::sync::watch;

use crate::tls::{DynamicCertResolver, TlsMaterial};

use super::url::now_epoch_secs;
use super::{
    ensure_certificate, read_text_if_present, write_atomic, AcmeOptions, IssuedCertificate, TlsInfo,
};

const RENEW_CHECK_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
/// First wait after a failed attempt, doubling up to `RETRY_MAX`: at most 4 attempts in the
/// first hour, under Let's Encrypt's 5 failed validations per hostname per hour.
const RETRY_FIRST: Duration = Duration::from_secs(5 * 60);
const RETRY_MAX: Duration = Duration::from_secs(60 * 60);
/// Each wait is spread by up to ±20 % so nodes that failed together do not retry together.
const JITTER: f64 = 0.2;
/// Failures in a row and the next attempt time, so a restart does not reset the backoff.
const RETRY_STATE_FILE: &str = "acme-retry";

/// Wait after `failures` failed attempts in a row: 5, 10, 20, 40 minutes, then an hour.
pub(super) fn retry_delay(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    RETRY_FIRST.saturating_mul(1 << doublings).min(RETRY_MAX)
}

/// `base` spread by `unit` (−1 … 1) times `JITTER`.
pub(super) fn jittered(base: Duration, unit: f64) -> Duration {
    base.mul_f64(1.0 + JITTER * unit.clamp(-1.0, 1.0))
}

/// The wait after a failure: the coordinator's own wait (429/503) replaces the backoff step and
/// is only ever lengthened by the jitter, never cut below what it asked for.
pub(super) fn next_wait(retry_after: Option<Duration>, failures: u32, unit: f64) -> Duration {
    match retry_after {
        Some(asked) => jittered(asked, unit.abs()),
        None => jittered(retry_delay(failures), unit),
    }
}

/// What is left of a saved backoff, at most one maximum step: a garbage or far-future time, or
/// a clock that ran ahead when it was saved, must not hold renewal off until the certificate
/// expires.
pub(super) fn saved_wait(state: RetryState, now_epoch: i64) -> Duration {
    let left = state.next_attempt_epoch.saturating_sub(now_epoch);
    Duration::from_secs(u64::try_from(left).unwrap_or(0)).min(RETRY_MAX)
}

fn random_unit() -> f64 {
    let mut raw = [0u8; 4];
    if SystemRandom::new().fill(&mut raw).is_err() {
        return 0.0;
    }
    f64::from(u32::from_le_bytes(raw)) / f64::from(u32::MAX) * 2.0 - 1.0
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct RetryState {
    pub(super) failures: u32,
    pub(super) next_attempt_epoch: i64,
}

/// The saved backoff; a missing or unreadable file is no backoff.
pub(super) async fn load_retry_state(tls_dir: &Path) -> RetryState {
    let text = read_text_if_present(&tls_dir.join(RETRY_STATE_FILE))
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let mut parts = text.split_whitespace().map(str::parse::<i64>);
    match (parts.next(), parts.next()) {
        (Some(Ok(failures)), Some(Ok(next_attempt_epoch))) => RetryState {
            failures: u32::try_from(failures).unwrap_or(0),
            next_attempt_epoch,
        },
        _ => RetryState::default(),
    }
}

async fn save_retry_state(tls_dir: &Path, state: RetryState) {
    let path = tls_dir.join(RETRY_STATE_FILE);
    let res = if state.failures == 0 {
        match tokio::fs::remove_file(&path).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        }
    } else {
        let body = format!("{} {}\n", state.failures, state.next_attempt_epoch);
        write_atomic(&path, &body, 0o600)
            .await
            .map_err(|e| e.to_string())
    };
    if let Err(err) = res {
        eprintln!("[bitlumen:tls] cannot save ACME retry state: {err}");
    }
}

/// Resolves once a stop is asked for or the handle is gone.
async fn stop_asked(shutdown_rx: &mut watch::Receiver<bool>) {
    let _ = shutdown_rx.wait_for(|stop| *stop).await;
}

/// Issues or renews the certificate now (or when a saved backoff ends), then every
/// `RENEW_CHECK_INTERVAL`; a failure retries after `retry_delay` with jitter. Each certificate
/// is hot-swapped into `resolver`, and a change in what the URLs are built from is published
/// on `info_tx`.
pub(super) fn spawn_renewal_loop(
    opts: AcmeOptions,
    resolver: Arc<DynamicCertResolver>,
    info_tx: watch::Sender<TlsInfo>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut retry = load_retry_state(&opts.tls_dir).await;
        let mut wait = saved_wait(retry, now_epoch_secs());
        if !wait.is_zero() {
            eprintln!(
                "[bitlumen:tls] {} failed ACME attempts before this start; next in {wait:?}",
                retry.failures
            );
        }
        loop {
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = stop_asked(&mut shutdown_rx) => break,
            }
            let attempt = tokio::select! {
                res = ensure_certificate(&opts) => res,
                () = stop_asked(&mut shutdown_rx) => break,
            };
            wait = match attempt {
                Ok(issued) => {
                    retry = RetryState::default();
                    save_retry_state(&opts.tls_dir, retry).await;
                    apply_issued(&resolver, &info_tx, issued);
                    RENEW_CHECK_INTERVAL
                }
                Err(err) => {
                    info_tx.send_if_modified(|info| !std::mem::replace(&mut info.attempted, true));
                    retry.failures = retry.failures.saturating_add(1);
                    let next = next_wait(err.retry_after, retry.failures, random_unit());
                    retry.next_attempt_epoch = now_epoch_secs()
                        .saturating_add(i64::try_from(next.as_secs()).unwrap_or(i64::MAX));
                    save_retry_state(&opts.tls_dir, retry).await;
                    eprintln!("[bitlumen:tls] ACME attempt failed, retry in {next:?}: {err}");
                    next
                }
            };
        }
    });
}

fn apply_issued(
    resolver: &DynamicCertResolver,
    info_tx: &watch::Sender<TlsInfo>,
    issued: IssuedCertificate,
) {
    let loaded = resolver.update(Some(&TlsMaterial {
        cert_pem: issued.cert_pem,
        key_pem: issued.key_pem,
    }));
    if let Err(e) = &loaded {
        eprintln!("[bitlumen:tls] failed to load certificate: {e}");
    }
    info_tx.send_if_modified(|info| {
        let next = TlsInfo {
            node_id: Some(issued.node_id),
            direct_domain: Some(issued.domain),
            public_ip: issued.public_ip.or(info.public_ip),
            has_cert: info.has_cert || loaded.is_ok(),
            attempted: true,
        };
        let changed = *info != next;
        *info = next;
        changed
    });
}
