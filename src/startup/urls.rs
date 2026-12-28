//! Direct-TLS candidate URLs, the pair announce and the LAN beacon, kept current when TLS
//! details (first certificate, public IP) arrive after the server is already serving.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;

use crate::acme::TlsInfo;
use crate::beacon::{
    announce_pair_ready_once, build_lan_candidate_urls, build_public_direct_url,
    detect_lan_ipv4_addresses, is_private_or_loopback_ip, order_candidate_urls,
    probe_wan_tcp_reachable, start_lan_beacon, DirectUrlOpts, LanBeaconHandle,
};
use crate::db::BitlumenDb;
use crate::AppState;

/// First wait after a failed pair announce; doubles up to `PAIR_RETRY_MAX`.
const PAIR_RETRY_FIRST: Duration = Duration::from_secs(30);
const PAIR_RETRY_MAX: Duration = Duration::from_secs(10 * 60);

/// Candidate URLs from what is known now, and the URLs the pair relay should get.
pub(super) struct ResolvedUrls {
    pub(super) candidates: Vec<String>,
    pub(super) pair_target: Option<String>,
    pub(super) pair_urls: Vec<String>,
    /// No public URL is expected to turn up any more (see `resolve_candidate_urls`).
    pub(super) pair_settled: bool,
}

pub(super) async fn resolve_candidate_urls(state: &AppState, tls: &TlsInfo) -> ResolvedUrls {
    let cfg = &state.cfg;
    let has_tls = state.resolver.has_cert();
    let effective_public_ip = cfg.public_ip.or(tls.public_ip);
    let url_opts = DirectUrlOpts {
        port: state.local_port,
        has_tls,
        node_id: tls.node_id.as_deref(),
        direct_domain: tls.direct_domain.as_deref(),
    };
    let lan_ips = detect_lan_ipv4_addresses();
    let lan_urls = build_lan_candidate_urls(&lan_ips, url_opts);
    let public_url = build_public_direct_url(effective_public_ip, url_opts);
    let wan_reachable = match (effective_public_ip, has_tls) {
        (Some(ip), true) if !is_private_or_loopback_ip(ip) => {
            probe_wan_tcp_reachable(ip, state.local_port).await
        }
        _ => false,
    };
    let pair_target = pair_target(public_url.as_deref());
    let mut pair_urls = Vec::new();
    if let Some(ref primary) = pair_target {
        pair_urls.push(primary.clone());
        for url in &lan_urls {
            if url.starts_with("https://") && url != primary && !pair_urls.contains(url) {
                pair_urls.push(url.clone());
            }
        }
    }
    let candidates = {
        let mut list = order_candidate_urls(public_url, &lan_urls, wan_reachable);
        let settings = state.db.cached_settings();
        if settings.network_mode.trim() == "custom" {
            let custom = settings.custom_url.trim().trim_end_matches('/');
            if custom.starts_with("https://") && !list.iter().any(|u| u == custom) {
                list.insert(0, custom.to_string());
            }
        }
        list
    };
    ResolvedUrls {
        candidates,
        pair_target,
        pair_urls,
        // Past the first ACME attempt, a public URL still missing will not come by itself.
        pair_settled: cfg.public_ip.is_some() || tls.attempted,
    }
}

/// The direct URL to announce: only the public `https://` one. A LAN URL never goes to the
/// relay, which keeps the first URL it gets for this pair URL.
fn pair_target(public_url: Option<&str>) -> Option<String> {
    public_url
        .filter(|u| u.starts_with("https://"))
        .map(str::to_string)
}

/// The LAN beacon and the pair announce, both kept current when TLS details arrive after
/// startup.
pub(crate) struct Announcements {
    friendly_name: String,
    /// `None` once stopped: a late refresh then starts nothing.
    beacon: Mutex<Option<LanBeaconHandle>>,
    pair_target: watch::Sender<Vec<String>>,
    /// The pair relay is configured and nothing is announced yet, logged once.
    pair_waiting_logged: std::sync::atomic::AtomicBool,
    pair_configured: bool,
    stop_tx: watch::Sender<bool>,
}

impl Announcements {
    pub(super) fn start(
        state: &AppState,
        friendly_name: String,
        resolved: &ResolvedUrls,
    ) -> Arc<Self> {
        let beacon = start_lan_beacon(
            state.cfg.beacon_urls.clone(),
            friendly_name.clone(),
            resolved.candidates.clone(),
        );
        let (pair_target, target_rx) = watch::channel(Vec::new());
        let (stop_tx, stop_rx) = watch::channel(false);
        if let Some(pair_url) = state.cfg.pair_url.clone() {
            tokio::spawn(run_pair_announcer(PairAnnouncer {
                client: reqwest::Client::new(),
                db: state.db.clone(),
                pair_url,
                retry_first: PAIR_RETRY_FIRST,
                target_rx,
                stop_rx,
            }));
        }
        let this = Arc::new(Self {
            friendly_name,
            beacon: Mutex::new(Some(beacon)),
            pair_target,
            pair_waiting_logged: std::sync::atomic::AtomicBool::new(false),
            pair_configured: state.cfg.pair_url.is_some(),
            stop_tx,
        });
        this.offer_pair_target(resolved.pair_urls.clone(), resolved.pair_settled);
        this
    }

    fn update(&self, beacon_urls: &[String], resolved: ResolvedUrls) {
        let _ = &resolved.pair_target;
        self.offer_pair_target(resolved.pair_urls, resolved.pair_settled);
        let mut current = self.beacon.lock().unwrap_or_else(|e| e.into_inner());
        let Some(old) = current.take() else {
            return;
        };
        old.stop();
        *current = Some(start_lan_beacon(
            beacon_urls.to_vec(),
            self.friendly_name.clone(),
            resolved.candidates,
        ));
    }

    /// A known target is never taken back; a better list replaces it before the announce.
    fn offer_pair_target(&self, urls: Vec<String>, settled: bool) {
        if urls.is_empty() {
            let waiting = settled && self.pair_configured && self.pair_target.borrow().is_empty();
            if waiting
                && !self
                    .pair_waiting_logged
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                eprintln!(
                    "[bitlumen:pair] not announced: no public https URL (public IP unknown or \
                     no certificate yet); a LAN URL is never sent to the pair relay"
                );
            }
            return;
        }
        self.pair_target.send_if_modified(|current| {
            let changed = *current != urls;
            *current = urls;
            changed
        });
    }

    pub(crate) fn stop(&self) {
        let _ = self.stop_tx.send(true);
        let mut current = self.beacon.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = current.take() {
            handle.stop();
        }
    }
}

struct PairAnnouncer {
    client: reqwest::Client,
    db: BitlumenDb,
    pair_url: String,
    retry_first: Duration,
    target_rx: watch::Receiver<Vec<String>>,
    stop_rx: watch::Receiver<bool>,
}

/// The HTTP status of a relay answer that a retry cannot change: a 4xx other than 429
/// (404: the pair expired; 409: already taken, also when an earlier POST landed but its answer
/// was lost). Network errors, 5xx and 429 are retried.
///
/// `announce_pair_ready_once` reports a refusal as "pair relay rejected announcement (<status>)".
fn permanent_refusal(err: &str) -> Option<u16> {
    let inside = err
        .strip_prefix("pair relay rejected announcement (")?
        .split(|c: char| !c.is_ascii_digit())
        .next()?;
    let status: u16 = inside.parse().ok()?;
    ((400..500).contains(&status) && status != 429).then_some(status)
}

/// The one task that announces to the pair relay: it waits for a target, posts it, retries a
/// failed post with backoff, and ends after the relay took it (or the db says it already did).
async fn run_pair_announcer(mut task: PairAnnouncer) {
    let mut retry = task.retry_first;
    loop {
        let targets = tokio::select! {
            res = task.target_rx.wait_for(|v| !v.is_empty()) => match res {
                Ok(target) => target.clone(),
                Err(_) => return,
            },
            _ = task.stop_rx.wait_for(|stop| *stop) => return,
        };
        match announce_pair_ready_once(&task.client, &task.db, &task.pair_url, &targets).await {
            Ok(_) => return,
            Err(err) => {
                if let Some(status) = permanent_refusal(&err) {
                    // Same key as `announce_pair_ready_once`, so no later start posts again.
                    let key = format!("pair_announced:{}", task.pair_url.trim());
                    let primary = targets.first().map(String::as_str).unwrap_or("");
                    let _ = task
                        .db
                        .set_kv(&key, &format!("refused {status}: {primary}"));
                    eprintln!("[bitlumen:pair] {err}; the relay will not take it, not retried");
                    return;
                }
                eprintln!("[bitlumen:pair] {err}; retry in {retry:?}");
            }
        }
        tokio::select! {
            () = tokio::time::sleep(retry) => {}
            _ = task.stop_rx.wait_for(|stop| *stop) => return,
        }
        retry = (retry * 2).min(PAIR_RETRY_MAX);
    }
}

/// Recomputes candidate URLs, the pair target and the beacon each time the TLS manager
/// publishes new details (first certificate, public IP, first attempt). Ends with the
/// manager's loop.
pub(super) fn write_urls_json(data_dir: &Path, urls: &[String]) {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    let Ok(payload) = serde_json::to_vec_pretty(&serde_json::json!({
        "urls": urls,
        "updatedAt": now_ms,
    })) else {
        return;
    };
    let tmp = data_dir.join(".urls.json.tmp");
    let dst = data_dir.join("urls.json");
    if std::fs::create_dir_all(data_dir).is_err() {
        return;
    }
    if std::fs::write(&tmp, payload).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o640));
    }
    if std::fs::rename(&tmp, &dst).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub(super) fn spawn_url_refresh(
    state: Arc<AppState>,
    mut updates: watch::Receiver<TlsInfo>,
    announcements: Arc<Announcements>,
) {
    tokio::spawn(async move {
        while updates.changed().await.is_ok() {
            let tls = updates.borrow_and_update().clone();
            let resolved = resolve_candidate_urls(&state, &tls).await;
            if let Ok(mut guard) = state.candidate_urls.write() {
                *guard = resolved.candidates.clone();
            }
            let dir = state.cfg.data_dir.clone();
            let urls = resolved.candidates.clone();
            let _ = tokio::task::spawn_blocking(move || write_urls_json(&dir, &urls)).await;
            announcements.update(&state.cfg.beacon_urls, resolved);
        }
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::Router;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn only_the_public_https_url_is_announced() {
        let public = "https://203-0-113-10.abc.d.bitlumen.org:8090";
        assert_eq!(pair_target(Some(public)).as_deref(), Some(public));
        assert_eq!(pair_target(Some("http://203.0.113.10:8090")), None);
        assert_eq!(pair_target(None), None, "never a LAN URL instead");
    }

    #[test]
    fn only_a_4xx_other_than_429_ends_the_announce() {
        let refused =
            |s: &str| permanent_refusal(&format!("pair relay rejected announcement ({s})"));
        assert_eq!(refused("404 Not Found"), Some(404));
        assert_eq!(refused("409 Conflict"), Some(409));
        assert_eq!(refused("429 Too Many Requests"), None);
        assert_eq!(refused("503 Service Unavailable"), None);
        assert_eq!(
            permanent_refusal("pair relay request failed: timed out"),
            None
        );
    }

    /// Posts until the relay takes the URL or refuses it for good; returns the POSTs made and
    /// what the db recorded.
    async fn announce_against(first: StatusCode) -> (usize, Option<String>) {
        let posts = Arc::new(AtomicUsize::new(0));
        let counter = posts.clone();
        let app = Router::new().route(
            "/pair/t",
            post(move || {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        first
                    } else {
                        StatusCode::OK
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("bitlumen-pair-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = BitlumenDb::open(&dir.join("db.sqlite")).unwrap();

        let (target_tx, target_rx) = watch::channel(Vec::new());
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(run_pair_announcer(PairAnnouncer {
            client: reqwest::Client::new(),
            db: db.clone(),
            pair_url: format!("http://{addr}/pair/t"),
            retry_first: Duration::from_millis(50),
            target_rx,
            stop_rx,
        }));
        target_tx.send_replace(vec!["https://a.example:8090".to_string()]);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the announcer ends")
            .unwrap();
        let recorded = db
            .get_kv(&format!("pair_announced:http://{addr}/pair/t"))
            .unwrap();
        let _ = stop_tx.send(true);
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
        (posts.load(Ordering::SeqCst), recorded)
    }

    #[test]
    fn write_urls_json_is_atomic_valid_and_0640_on_unix() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("bl-urls-json-{}-{nanos}", std::process::id()));
        let urls = vec!["https://example.test:8090".to_string()];
        write_urls_json(&dir, &urls);
        let path = dir.join("urls.json");
        let parsed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed["urls"], serde_json::json!(urls));
        assert!(parsed["updatedAt"].as_i64().unwrap_or(0) > 0);
        assert!(!dir.join(".urls.json.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o640);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pair_announce_retries_only_what_a_retry_can_fix() {
        for busy in [
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            let (posts, recorded) = announce_against(busy).await;
            assert_eq!(posts, 2, "{busy}: one failure, one retry");
            assert_eq!(recorded.as_deref(), Some("https://a.example:8090"));
        }
        for gone in [StatusCode::NOT_FOUND, StatusCode::CONFLICT] {
            let (posts, recorded) = announce_against(gone).await;
            assert_eq!(posts, 1, "{gone}: not retried");
            assert_eq!(
                recorded,
                Some(format!("refused {}: https://a.example:8090", gone.as_u16()))
            );
        }
    }
}
