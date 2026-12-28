#![forbid(unsafe_code)]

pub(crate) mod ip;

use std::io;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use reqwest::header::{ACCEPT, LOCATION, USER_AGENT};
use reqwest::redirect::Policy;
use url::{Host, Url};

use crate::types::{is_http_or_https, starts_with_ignore_ascii_case};

use self::ip::validate_url_hop;
pub(crate) use self::ip::{validate_external_https_url, SafeDnsResolver};

pub(crate) const MAX_TORRENT_DOWNLOAD_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_INDEXER_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_REDIRECT_HOPS: usize = 6;
const TORRENT_FETCH_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct OriginKey {
    pub(crate) scheme: String,
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl OriginKey {
    pub(crate) fn from_url(url: &Url) -> Option<Self> {
        let scheme = url.scheme().to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return None;
        }
        let host = normalized_host(url)?;
        let port = url.port_or_known_default()?;
        Some(Self { scheme, host, port })
    }

    pub(crate) fn parse_str(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let with_scheme = if is_http_or_https(trimmed) {
            trimmed.to_string()
        } else {
            format!("http://{trimmed}")
        };
        let url = Url::parse(&with_scheme).ok()?;
        Self::from_url(&url)
    }
}

fn normalized_host(url: &Url) -> Option<String> {
    match url.host()? {
        Host::Domain(d) => Some(d.trim_end_matches('.').to_ascii_lowercase()),
        Host::Ipv4(v4) => Some(v4.to_string()),
        Host::Ipv6(v6) => Some(v6.to_string()),
    }
}

#[derive(Debug)]
pub(crate) enum NetGuardError {
    Blocked(String),
    TooLarge(String),
    HttpStatus(u16, String),
    Request(String),
}

impl std::fmt::Display for NetGuardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Blocked(m) => f.write_str(m),
            Self::TooLarge(m) => f.write_str(m),
            Self::HttpStatus(code, m) => write!(f, "HTTP {code}: {m}"),
            Self::Request(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for NetGuardError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FetchedTorrent {
    Magnet(String),
    Bytes(Vec<u8>),
}

#[derive(Clone)]
pub(crate) struct NetGuard {
    strict_client: reqwest::Client,
    local_indexer_client: reqwest::Client,
}

impl NetGuard {
    pub(crate) fn new() -> Result<Self, NetGuardError> {
        let strict_client = build_client(false)?;
        let local_indexer_client = build_client(true)?;
        Ok(Self {
            strict_client,
            local_indexer_client,
        })
    }

    #[cfg(test)]
    pub(crate) async fn fetch_torrent_or_magnet(
        &self,
        initial_url: &str,
    ) -> Result<FetchedTorrent, NetGuardError> {
        self.fetch_torrent_or_magnet_with_origins(initial_url, &[])
            .await
    }

    pub(crate) async fn fetch_torrent_or_magnet_with_origins(
        &self,
        initial_url: &str,
        allowed_local_origins: &[OriginKey],
    ) -> Result<FetchedTorrent, NetGuardError> {
        let mut current = Url::parse(initial_url.trim())
            .map_err(|e| NetGuardError::Blocked(format!("invalid URL: {e}")))?;

        let mut can_use_local = true;
        for hop in 0..=MAX_REDIRECT_HOPS {
            let allow_private =
                next_hop_allows_local(&mut can_use_local, &current, allowed_local_origins);
            validate_url_hop(&current, allow_private)?;
            let client = self.client_for(allow_private);
            let res = client
                .get(current.clone())
                .timeout(TORRENT_FETCH_TIMEOUT)
                .header(USER_AGENT, "BitLumen/0.1")
                .send()
                .await
                .map_err(|e| map_reqwest_err(&e))?;

            if res.status().is_redirection() {
                if hop == MAX_REDIRECT_HOPS {
                    return Err(NetGuardError::Request(
                        "too many redirects while fetching torrent URL".to_string(),
                    ));
                }
                let loc = redirect_location(&res)?;
                if starts_with_ignore_ascii_case(loc, "magnet:") {
                    return Ok(FetchedTorrent::Magnet(loc.to_string()));
                }
                current = current
                    .join(loc)
                    .map_err(|e| NetGuardError::Blocked(format!("invalid redirect URL: {e}")))?;
                continue;
            }

            if !res.status().is_success() {
                return Err(NetGuardError::HttpStatus(
                    res.status().as_u16(),
                    format!("torrent URL answered HTTP {}", res.status().as_u16()),
                ));
            }

            let bytes = read_capped_body(res, MAX_TORRENT_DOWNLOAD_BYTES).await?;
            if bytes.is_empty() {
                return Err(NetGuardError::Request(
                    "empty .torrent response".to_string(),
                ));
            }
            return Ok(FetchedTorrent::Bytes(bytes));
        }

        Err(NetGuardError::Request(
            "too many redirects while fetching torrent URL".to_string(),
        ))
    }

    pub(crate) async fn fetch_indexer_response(
        &self,
        initial_url: &str,
        timeout: Duration,
        allowed_local_origins: &[OriginKey],
    ) -> Result<(StatusCode, Vec<u8>), NetGuardError> {
        let mut current = Url::parse(initial_url.trim())
            .map_err(|e| NetGuardError::Blocked(format!("invalid indexer URL: {e}")))?;

        let mut can_use_local = true;
        for hop in 0..=MAX_REDIRECT_HOPS {
            let allow_private =
                next_hop_allows_local(&mut can_use_local, &current, allowed_local_origins);
            validate_url_hop(&current, allow_private)?;

            let res = self
                .client_for(allow_private)
                .get(current.clone())
                .timeout(timeout)
                .header(ACCEPT, "application/json, application/xml, text/xml, */*")
                .header(USER_AGENT, "BitLumen/0.1")
                .send()
                .await
                .map_err(|e| map_reqwest_err(&e))?;

            if res.status().is_redirection() {
                if hop == MAX_REDIRECT_HOPS {
                    return Err(NetGuardError::Request(
                        "too many redirects from indexer".to_string(),
                    ));
                }
                let loc = redirect_location(&res)?;
                current = current
                    .join(loc)
                    .map_err(|e| NetGuardError::Blocked(format!("invalid redirect URL: {e}")))?;
                continue;
            }

            let status = res.status();
            let bytes = read_capped_body(res, MAX_INDEXER_RESPONSE_BYTES).await?;
            return Ok((status, bytes));
        }

        Err(NetGuardError::Request(
            "too many redirects from indexer".to_string(),
        ))
    }

    fn client_for(&self, allow_private: bool) -> &reqwest::Client {
        if allow_private {
            &self.local_indexer_client
        } else {
            &self.strict_client
        }
    }
}

fn redirect_location(res: &reqwest::Response) -> Result<&str, NetGuardError> {
    res.headers()
        .get(LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| NetGuardError::Request("redirect missing Location header".to_string()))
}

fn next_hop_allows_local(
    can_use_local: &mut bool,
    current: &Url,
    allowed_local_origins: &[OriginKey],
) -> bool {
    if !*can_use_local {
        return false;
    }
    let allowed =
        OriginKey::from_url(current).is_some_and(|origin| allowed_local_origins.contains(&origin));
    if !allowed {
        // Once redirects leave an allowed local origin onto a public hop, never re-enable local access.
        *can_use_local = false;
    }
    allowed
}

fn build_client(allow_private_loopback: bool) -> Result<reqwest::Client, NetGuardError> {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .dns_resolver(Arc::new(SafeDnsResolver {
            allow_private_loopback,
        }))
        .build()
        .map_err(|e| NetGuardError::Request(format!("build HTTP client: {e}")))
}

pub(crate) async fn read_capped_body(
    mut res: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, NetGuardError> {
    if let Some(len) = res.content_length() {
        if len as usize > max_bytes {
            return Err(NetGuardError::TooLarge(format!(
                "response Content-Length {len} exceeds {max_bytes} byte limit"
            )));
        }
    }
    let mut out = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| map_reqwest_err(&e))? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(NetGuardError::TooLarge(format!(
                "response body exceeded {max_bytes} byte limit"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn map_reqwest_err(err: &reqwest::Error) -> NetGuardError {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(source) = cur {
        if let Some(io_err) = source.downcast_ref::<io::Error>() {
            if io_err.kind() == io::ErrorKind::PermissionDenied {
                return NetGuardError::Blocked(io_err.to_string());
            }
        }
        cur = source.source();
    }
    let msg = err.to_string();
    if msg.contains("SSRF blocked") {
        NetGuardError::Blocked(msg)
    } else {
        NetGuardError::Request(msg)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::ip::is_blocked_ip;
    use super::*;
    use axum::body::Body;
    use axum::http::header::LOCATION;
    use axum::http::StatusCode;
    use axum::response::Response;
    use axum::routing::get;
    use axum::Router;
    use std::net::IpAddr;
    use tokio::net::TcpListener;

    #[test]
    fn ip_filter_blocks_metadata_link_local_multicast_unspecified_and_rfc1918() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "169.254.1.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fd00:ec2::254",
            "fc00::1",
            "ff02::1",
            "::ffff:169.254.169.254",
            "::ffff:127.0.0.1",
            "198.18.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::127.0.0.1",
            "2002:7f00:1::1",
            "2001::1",
            "2001:db8::1",
            "100::1",
        ] {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(is_blocked_ip(parsed, false), "strict must block {ip}");
        }

        // Non-escalating redirect policy locks out local origins after any public hop.
        let allowed = vec![OriginKey::parse_str("http://127.0.0.1:9117").unwrap()];
        let mut can_local = true;
        let local_u = Url::parse("http://127.0.0.1:9117/feed").unwrap();
        let pub_u = Url::parse("https://cdn.example/redir").unwrap();
        assert!(next_hop_allows_local(&mut can_local, &local_u, &allowed));
        assert!(!next_hop_allows_local(&mut can_local, &pub_u, &allowed));
        assert!(!next_hop_allows_local(&mut can_local, &local_u, &allowed));

        // Owner-configured local indexer allows loopback/RFC1918, but NEVER metadata/link-local/multicast/unspecified.
        assert!(!is_blocked_ip("127.0.0.1".parse().unwrap(), true));
        assert!(!is_blocked_ip("192.168.1.10".parse().unwrap(), true));
        assert!(is_blocked_ip("169.254.169.254".parse().unwrap(), true));
        assert!(is_blocked_ip("fe80::1".parse().unwrap(), true));
        assert!(is_blocked_ip("fd00:ec2::254".parse().unwrap(), true));
        assert!(is_blocked_ip(
            "::ffff:169.254.169.254".parse().unwrap(),
            true
        ));

        // Public IP allowed.
        assert!(!is_blocked_ip("93.184.216.34".parse().unwrap(), false));
    }

    async fn spawn_ssrf_fixture_server() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new()
            .route("/ok", get(|| async { "[]" }))
            .route(
                "/redir-metadata",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header(LOCATION, "http://169.254.169.254/latest/meta-data/")
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/redir-other-port",
                get(move || async move {
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header(LOCATION, format!("http://127.0.0.1:{}/secret", port + 1))
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/too-big",
                get(|| async {
                    let big = vec![b'a'; MAX_INDEXER_RESPONSE_BYTES + 1024];
                    Body::from(big)
                }),
            )
            .route(
                "/dl.torrent",
                get(|| async { b"d4:infod4:name1:ae4:test1:xe".to_vec() }),
            )
            .route(
                "/redir-magnet",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header(
                            LOCATION,
                            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        )
                        .body(Body::empty())
                        .unwrap()
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        port
    }

    #[tokio::test]
    async fn blocks_loopback_and_metadata_redirects_and_allows_only_configured_indexer_origin() {
        let port = spawn_ssrf_fixture_server().await;

        let guard = NetGuard::new().unwrap();

        // `.torrent` fetch to loopback is blocked.
        let err = guard
            .fetch_torrent_or_magnet(&format!("http://127.0.0.1:{port}/ok"))
            .await
            .unwrap_err();
        assert!(matches!(err, NetGuardError::Blocked(_)));

        // Indexer fetch to unconfigured loopback is blocked.
        let err = guard
            .fetch_indexer_response(
                &format!("http://127.0.0.1:{port}/ok"),
                Duration::from_secs(2),
                &[],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, NetGuardError::Blocked(_)));

        // Configured local indexer origin succeeds.
        let allowed = vec![OriginKey::parse_str(&format!("http://127.0.0.1:{port}")).unwrap()];
        let (status, body) = guard
            .fetch_indexer_response(
                &format!("http://127.0.0.1:{port}/ok"),
                Duration::from_secs(2),
                &allowed,
            )
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"[]");

        // Redirect from allowed local indexer to cloud metadata IP is blocked.
        let err = guard
            .fetch_indexer_response(
                &format!("http://127.0.0.1:{port}/redir-metadata"),
                Duration::from_secs(2),
                &allowed,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, NetGuardError::Blocked(_)));

        // Redirect from allowed local indexer to another local port/origin is blocked.
        let err = guard
            .fetch_indexer_response(
                &format!("http://127.0.0.1:{port}/redir-other-port"),
                Duration::from_secs(2),
                &allowed,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, NetGuardError::Blocked(_)));

        // Streaming size cap rejects oversized body.
        let err = guard
            .fetch_indexer_response(
                &format!("http://127.0.0.1:{port}/too-big"),
                Duration::from_secs(2),
                &allowed,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, NetGuardError::TooLarge(_)));

        // Allowed local indexer origin can serve .torrent bytes and 302 magnet: redirects.
        let fetched_bytes = guard
            .fetch_torrent_or_magnet_with_origins(
                &format!("http://127.0.0.1:{port}/dl.torrent"),
                &allowed,
            )
            .await
            .unwrap();
        assert!(matches!(fetched_bytes, FetchedTorrent::Bytes(ref b) if !b.is_empty()));

        let fetched_magnet = guard
            .fetch_torrent_or_magnet_with_origins(
                &format!("http://127.0.0.1:{port}/redir-magnet"),
                &allowed,
            )
            .await
            .unwrap();
        assert!(
            matches!(fetched_magnet, FetchedTorrent::Magnet(ref m) if m.starts_with("magnet:?xt=urn:btih:"))
        );
    }
}
