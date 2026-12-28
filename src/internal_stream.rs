#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use ring::rand::{SecureRandom, SystemRandom};
use source_protocol::sign::{sign_url, verify_url_status, SignedUrl, UrlAuth};
use tokio::sync::watch;

use crate::auth::normalize_info_hash;
use crate::ffi::Engine;
use crate::http_stream::serve_torrent_file_range;
use crate::http_torrents::{HttpError, TorrentManager};
use crate::ram::RamRegulatorHandle;
use crate::types::FileIndex;
use crate::ServerError;

pub(crate) const FFPROBE_TTL_SEC: i64 = 60;
pub(crate) const FFMPEG_TTL_SEC: i64 = 6 * 3600;

#[derive(Clone)]
pub(crate) struct InternalStreamEndpoint {
    port: u16,
    secret: Arc<[u8; 32]>,
}

impl InternalStreamEndpoint {
    pub(crate) fn new(port: u16) -> Result<Self, ServerError> {
        let mut secret = [0u8; 32];
        SystemRandom::new()
            .fill(&mut secret)
            .map_err(|_| ServerError("internal stream random key failed".to_string()))?;
        Ok(Self {
            port,
            secret: Arc::new(secret),
        })
    }

    pub(crate) fn sign_url(&self, hash: &str, file_index: FileIndex, ttl_sec: i64) -> String {
        let clean = hash.to_ascii_lowercase();
        let exp = now_sec().saturating_add(ttl_sec.max(1));
        let scope = format!("internal:{clean}:{file_index}");
        let sig = sign_url(self.secret.as_ref(), &scope, exp);
        format!(
            "http://127.0.0.1:{}/internal/stream/{clean}/{file_index}?exp={exp}&sig={sig}",
            self.port
        )
    }

    fn verify(&self, hash: &str, file_index: FileIndex, auth: (i64, &str)) -> UrlAuth {
        let (exp, sig) = auth;
        let scope = format!("internal:{}:{file_index}", hash.to_ascii_lowercase());
        verify_url_status(
            self.secret.as_ref(),
            SignedUrl {
                id: &scope,
                exp,
                sig,
            },
            now_ms(),
        )
    }
}

#[derive(Clone)]
struct InternalState {
    endpoint: InternalStreamEndpoint,
    engine: Engine,
    torrents: TorrentManager,
    ram: RamRegulatorHandle,
}

fn parse_sig_query(query: &str) -> (Option<i64>, Option<String>) {
    let mut exp: Option<i64> = None;
    let mut sig: Option<String> = None;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k == "exp" {
            exp = v.parse::<i64>().ok();
        } else if k == "sig" {
            sig = Some(v.into_owned());
        }
    }
    (exp, sig)
}

async fn handle_internal_stream(
    State(st): State<InternalState>,
    Path((hash_raw, idx)): Path<(String, i64)>,
    req: Request,
) -> Result<Response, HttpError> {
    let hash = normalize_info_hash(&hash_raw)
        .ok_or_else(|| HttpError::not_found("Invalid torrent hash"))?;
    let file_index =
        FileIndex::from_i64(idx).ok_or_else(|| HttpError::not_found("Invalid file index"))?;
    let (exp, sig) = parse_sig_query(req.uri().query().unwrap_or(""));
    let (Some(exp), Some(sig)) = (exp, sig.as_deref()) else {
        return Err(HttpError::new(StatusCode::FORBIDDEN, "missing signature"));
    };
    match st.endpoint.verify(&hash, file_index, (exp, sig)) {
        UrlAuth::Valid => {}
        UrlAuth::Expired => return Err(HttpError::new(StatusCode::GONE, "link expired")),
        UrlAuth::Invalid => return Err(HttpError::new(StatusCode::FORBIDDEN, "invalid signature")),
    }
    if req.method() == axum::http::Method::GET {
        st.ram.notify_stream_opened();
    }
    st.engine.get(&hash, 0, None).await?;
    serve_torrent_file_range(
        &st.engine,
        &st.torrents,
        req.method(),
        (req.headers(), &hash, file_index),
    )
    .await
}

fn build_internal_router(state: InternalState) -> Router {
    Router::new()
        .route("/internal/stream/{hash}/{idx}", any(handle_internal_stream))
        .with_state(state)
}

pub(crate) async fn spawn_internal_stream_listener(
    torrents: TorrentManager,
    engine: Engine,
    ram: RamRegulatorHandle,
    mut stop_rx: watch::Receiver<bool>,
) -> Result<(InternalStreamEndpoint, tokio::task::JoinHandle<()>), ServerError> {
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .map_err(|e| ServerError(format!("bind internal loopback: {e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| ServerError(format!("internal loopback local_addr: {e}")))?
        .port();
    let endpoint = InternalStreamEndpoint::new(port)?;
    let app = build_internal_router(InternalState {
        endpoint: endpoint.clone(),
        engine,
        torrents,
        ram,
    });
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stop_rx.wait_for(|stop| *stop).await;
            })
            .await;
    });
    Ok((endpoint, task))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn now_sec() -> i64 {
    now_ms() / 1000
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn internal_stream_signature_checks_scope_and_expiry() {
        let ep = InternalStreamEndpoint::new(12345).unwrap();
        let idx1 = FileIndex::new(1).unwrap();
        let idx2 = FileIndex::new(2).unwrap();
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let url = ep.sign_url(hash, idx1, 60);
        assert!(url.starts_with("http://127.0.0.1:12345/internal/stream/"));
        let parsed = url::Url::parse(&url).unwrap();
        let exp: i64 = parsed
            .query_pairs()
            .find(|(k, _)| k == "exp")
            .unwrap()
            .1
            .parse()
            .unwrap();
        let sig = parsed
            .query_pairs()
            .find(|(k, _)| k == "sig")
            .unwrap()
            .1
            .into_owned();
        assert_eq!(ep.verify(hash, idx1, (exp, &sig)), UrlAuth::Valid);
        assert_eq!(ep.verify(hash, idx2, (exp, &sig)), UrlAuth::Invalid);
        assert_eq!(
            ep.verify(
                "fedcba9876543210fedcba9876543210fedcba98",
                idx1,
                (exp, &sig)
            ),
            UrlAuth::Invalid
        );
        assert_eq!(ep.verify(hash, idx1, (exp, "tampered")), UrlAuth::Invalid);

        let expired_exp = now_sec() - 5;
        let expired_sig = sign_url(
            ep.secret.as_ref(),
            &format!("internal:{hash}:{idx1}"),
            expired_exp,
        );
        assert_eq!(
            ep.verify(hash, idx1, (expired_exp, &expired_sig)),
            UrlAuth::Expired
        );
    }

    #[tokio::test]
    async fn internal_listener_binds_strictly_loopback_and_shuts_down() {
        let dir = std::env::temp_dir().join(format!(
            "bl-internal-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::BitlumenDb::open(&dir.join("db.sqlite")).unwrap();
        let net = crate::net_guard::NetGuard::new().unwrap();
        let probe_sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let peer_port = probe_sock.local_addr().unwrap().port();
        drop(probe_sock);
        let engine = Engine::start(crate::ffi::EngineConfig {
            data: Some(dir.to_string_lossy().into_owned()),
            mem_total_mb: Some(64),
            mem_per_torrent_mb: Some(64),
            peer_listen: Some("127.0.0.1".to_string()),
            peer_port: Some(peer_port),
            persist_records: Some(false),
            disable_idle_drop: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
        let torrents = TorrentManager::new(engine.clone(), db.clone(), net);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (ram, ram_task) = crate::ram::spawn_ram_regulator(
            engine.clone(),
            crate::ram::RamPolicy::compute(false, Some(64), None),
            stop_rx.clone(),
        );
        let (ep, task) = spawn_internal_stream_listener(torrents, engine.clone(), ram, stop_rx)
            .await
            .unwrap();
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let idx = FileIndex::new(1).unwrap();
        let signed = ep.sign_url(hash, idx, 60);
        let client = reqwest::Client::new();
        let bad_sig = client
            .get(format!(
                "http://127.0.0.1:{}/internal/stream/{hash}/1?exp=9999999999&sig=bad",
                ep.port
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_sig.status(), StatusCode::FORBIDDEN);
        let expired = sign_url(
            ep.secret.as_ref(),
            &format!("internal:{hash}:1"),
            now_sec() - 1,
        );
        let gone = client
            .get(format!(
                "http://127.0.0.1:{}/internal/stream/{hash}/1?exp={}&sig={expired}",
                ep.port,
                now_sec() - 1
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(gone.status(), StatusCode::GONE);
        // Valid signature passes auth (returns 404 because hash is absent from engine).
        let valid = client.get(&signed).send().await.unwrap();
        assert_eq!(valid.status(), StatusCode::NOT_FOUND);

        let _ = stop_tx.send(true);
        let _ = task.await;
        let _ = ram_task.await;
        let _ = engine.shutdown(std::time::Duration::from_secs(2)).await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
