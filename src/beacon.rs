#![forbid(unsafe_code)]

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::sync::watch;

use crate::acme::direct_hostname;
use crate::config::BITLUMEN_VERSION;
use crate::db::BitlumenDb;

const DEFAULT_BEACON_INTERVAL: Duration = Duration::from_secs(5 * 60);
const BEACON_HTTP_TIMEOUT: Duration = Duration::from_secs(8);
const WAN_PROBE_TIMEOUT: Duration = Duration::from_millis(800);

pub(crate) fn is_private_or_loopback_ip(ip: IpAddr) -> bool {
    crate::net_guard::ip::is_local_client_ip(ip, None)
}

pub(crate) fn detect_lan_ipv4_addresses() -> Vec<IpAddr> {
    let mut ips = Vec::new();
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("192.0.2.1:80").is_ok() {
            if let Ok(IpAddr::V4(v4)) = sock.local_addr().map(|a| a.ip()) {
                if crate::net_guard::ip::is_private_lan_v4(v4) {
                    ips.push(IpAddr::V4(v4));
                }
            }
        }
    }
    #[cfg(unix)]
    for v4 in crate::sys_unix::unix_lan_ipv4_addrs() {
        let addr = IpAddr::V4(v4);
        if !ips.contains(&addr) {
            ips.push(addr);
        }
    }
    ips
}

#[derive(Clone, Copy)]
pub(crate) struct DirectUrlOpts<'a> {
    pub(crate) port: u16,
    pub(crate) has_tls: bool,
    pub(crate) node_id: Option<&'a str>,
    pub(crate) direct_domain: Option<&'a str>,
}

pub(crate) fn build_lan_candidate_urls(ips: &[IpAddr], opts: DirectUrlOpts<'_>) -> Vec<String> {
    let mut urls = Vec::new();
    let https_suffix = if opts.port == 443 {
        String::new()
    } else {
        format!(":{}", opts.port)
    };
    let http_suffix = if opts.port == 80 {
        String::new()
    } else {
        format!(":{}", opts.port)
    };

    if opts.has_tls {
        if let (Some(nid), Some(dom)) = (opts.node_id, opts.direct_domain) {
            for &ip in ips {
                if let Some(host) = direct_hostname(ip, nid, dom) {
                    urls.push(format!("https://{host}{https_suffix}"));
                }
            }
        }
    }

    for &ip in ips {
        match ip {
            IpAddr::V4(v4) => urls.push(format!("http://{v4}{http_suffix}")),
            IpAddr::V6(v6) => urls.push(format!("http://[{v6}]{http_suffix}")),
        }
    }
    urls
}

pub(crate) fn build_public_direct_url(
    public_ip: Option<IpAddr>,
    opts: DirectUrlOpts<'_>,
) -> Option<String> {
    if !opts.has_tls {
        return None;
    }
    let ip = public_ip?;
    if is_private_or_loopback_ip(ip) {
        return None;
    }
    let host = direct_hostname(ip, opts.node_id?, opts.direct_domain?)?;
    let suffix = if opts.port == 443 {
        String::new()
    } else {
        format!(":{}", opts.port)
    };
    Some(format!("https://{host}{suffix}"))
}

pub(crate) async fn probe_wan_tcp_reachable(ip: IpAddr, port: u16) -> bool {
    let addr = SocketAddr::new(ip, port);
    tokio::time::timeout(WAN_PROBE_TIMEOUT, TcpStream::connect(addr))
        .await
        .map(|res| res.is_ok())
        .unwrap_or(false)
}

pub(crate) fn order_candidate_urls(
    public_url: Option<String>,
    lan_urls: &[String],
    wan_reachable: bool,
) -> Vec<String> {
    let Some(pub_url) = public_url else {
        return lan_urls.to_vec();
    };
    let rest: Vec<String> = lan_urls
        .iter()
        .filter(|u| *u != &pub_url)
        .cloned()
        .collect();
    if wan_reachable || rest.is_empty() {
        let mut out = Vec::with_capacity(1 + rest.len());
        out.push(pub_url);
        out.extend(rest);
        out
    } else {
        let mut out = rest;
        out.push(pub_url);
        out
    }
}

pub(crate) async fn announce_pair_ready_once(
    client: &reqwest::Client,
    db: &BitlumenDb,
    pair_url: &str,
    direct_urls: &[String],
) -> Result<bool, String> {
    let endpoint = pair_url.trim();
    let Some(primary_url) = direct_urls.first().map(String::as_str) else {
        return Ok(false);
    };
    if endpoint.is_empty() || primary_url.is_empty() {
        return Ok(false);
    }
    let kv_key = format!("pair_announced:{endpoint}");
    if db.get_kv(&kv_key).ok().flatten().is_some() {
        return Ok(false);
    }

    let res = client
        .post(endpoint)
        .timeout(BEACON_HTTP_TIMEOUT)
        .json(&serde_json::json!({
            "url": primary_url,
            "urls": direct_urls,
            "version": BITLUMEN_VERSION,
        }))
        .send()
        .await
        .map_err(|e| format!("pair relay request failed: {}", e.without_url()))?;

    if !res.status().is_success() {
        return Err(format!(
            "pair relay rejected announcement ({})",
            res.status()
        ));
    }
    let _ = db.set_kv(&kv_key, primary_url);
    Ok(true)
}

pub(crate) struct LanBeaconHandle {
    shutdown_tx: watch::Sender<bool>,
}

impl LanBeaconHandle {
    pub(crate) fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

pub(crate) fn start_lan_beacon(
    beacon_urls: Vec<String>,
    friendly_name: String,
    candidate_urls: Vec<String>,
) -> LanBeaconHandle {
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let clean_endpoints: Vec<String> = beacon_urls
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    if clean_endpoints.is_empty() || candidate_urls.is_empty() {
        return LanBeaconHandle { shutdown_tx };
    }

    tokio::spawn(async move {
        let Ok(client) = reqwest::Client::builder()
            .timeout(BEACON_HTTP_TIMEOUT)
            .build()
        else {
            return;
        };
        let payload = serde_json::json!({
            "kind": "torrserver",
            "name": if friendly_name.is_empty() || friendly_name.eq_ignore_ascii_case("bitlumen") { "bitlumen" } else { friendly_name.as_str() },
            "version": BITLUMEN_VERSION,
            "urls": candidate_urls,
        });

        let mut interval = tokio::time::interval(DEFAULT_BEACON_INTERVAL);
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    for endpoint in &clean_endpoints {
                        if let Err(err) = client.post(endpoint).json(&payload).send().await {
                            let clean_err = err.without_url();
                            eprintln!("[bitlumen:beacon] announcement failed: {clean_err}");
                        }
                    }
                }
            }
        }
    });

    LanBeaconHandle { shutdown_tx }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn candidate_url_ordering_respects_wan_reachability() {
        let node_id = "0123456789abcdef01234567";
        let lan_ips = vec!["192.168.1.50".parse().unwrap()];
        let opts = DirectUrlOpts {
            port: 8090,
            has_tls: true,
            node_id: Some(node_id),
            direct_domain: Some("d.bitlumen.org"),
        };
        let lan_urls = build_lan_candidate_urls(&lan_ips, opts);
        let pub_url = build_public_direct_url(Some("203.0.113.10".parse().unwrap()), opts).unwrap();

        let reachable = order_candidate_urls(Some(pub_url.clone()), &lan_urls, true);
        assert_eq!(reachable[0], pub_url);

        let unreachable = order_candidate_urls(Some(pub_url.clone()), &lan_urls, false);
        assert_eq!(
            unreachable[0],
            format!("https://192-168-1-50.{node_id}.d.bitlumen.org:8090")
        );
        assert_eq!(unreachable.last().unwrap(), &pub_url);
    }

    #[tokio::test]
    async fn pair_announce_posts_once_per_pair_url() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let app = Router::new().route(
            "/pair/tok123",
            post(move |Json(_body): Json<serde_json::Value>| {
                let h = hits_clone.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({ "ok": true }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = BitlumenDb::open_in_memory().unwrap();
        let client = reqwest::Client::new();
        let pair_url = format!("http://{addr}/pair/tok123");
        let direct_urls =
            vec!["https://203-0-113-10.0123456789abcdef01234567.d.bitlumen.org:8090".to_string()];

        assert!(
            announce_pair_ready_once(&client, &db, &pair_url, &direct_urls)
                .await
                .unwrap()
        );
        assert!(
            !announce_pair_ready_once(&client, &db, &pair_url, &direct_urls)
                .await
                .unwrap()
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        task.abort();
    }
}
