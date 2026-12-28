pub mod ca_bundle;
pub mod cli;
pub mod config;
pub(crate) mod db;
pub(crate) mod decoder;
pub(crate) mod ffi;
pub(crate) mod http_torrents;
pub(crate) mod net_guard;
pub(crate) mod search;
pub mod startup;
pub(crate) mod tls;

#[cfg(target_os = "android")]
pub mod android_jni;
#[cfg(unix)]
pub(crate) mod sys_unix;
#[cfg(windows)]
pub mod windows_tray;

pub(crate) mod acme;
pub(crate) mod auth;
pub(crate) mod beacon;
pub(crate) mod error;
pub(crate) mod http_stream;
pub(crate) mod internal_stream;
pub(crate) mod mux;
pub(crate) mod ram;
pub(crate) mod router;
pub(crate) mod server_slot;
pub(crate) mod types;
pub(crate) mod ui;
pub(crate) mod v1;

use std::sync::Arc;

use crate::acme::TlsManagerHandle;
use crate::db::BitlumenDb;
use crate::ffi::Engine;
use crate::mux::MuxHandle;

pub use startup::start_server;

/// How long `RunningServer::shutdown` waits for in-flight engine calls before giving up.
/// Kept under Android's 5 s `STOP_TIMEOUT`, so an active stream does not park the stop.
const ENGINE_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Debug)]
pub struct ServerError(pub String);

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ServerError {}

#[cfg(test)]
mod whitebox_tests;

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) cfg: config::AppConfig,
    pub(crate) db: BitlumenDb,
    pub(crate) engine: Engine,
    pub(crate) resolver: Arc<tls::DynamicCertResolver>,
    pub(crate) torrents: http_torrents::TorrentManager,
    pub(crate) search: search::SearchService,
    pub(crate) decoder: decoder::MediaDecoder,
    pub(crate) net: net_guard::NetGuard,
    pub(crate) local_port: u16,
    pub(crate) candidate_urls: Arc<std::sync::RwLock<Vec<String>>>,
    pub(crate) tls_info: tokio::sync::watch::Receiver<acme::TlsInfo>,
    pub(crate) owner_sessions: Arc<auth::OwnerSessions>,
    pub(crate) shutdown_rx: tokio::sync::watch::Receiver<bool>,
    pub(crate) v1: Arc<v1::V1State>,
    pub(crate) ram: ram::RamRegulatorHandle,
    #[allow(dead_code)]
    pub(crate) internal_stream: internal_stream::InternalStreamEndpoint,
}

#[derive(Clone)]
pub(crate) struct SearchRouteState {
    pub(crate) cfg: config::AppConfig,
    pub(crate) db: BitlumenDb,
    pub(crate) search: search::SearchService,
}

impl axum::extract::FromRef<Arc<AppState>> for SearchRouteState {
    fn from_ref(st: &Arc<AppState>) -> Self {
        Self {
            cfg: st.cfg.clone(),
            db: st.db.clone(),
            search: st.search.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct OwnerUiState {
    pub(crate) cfg: config::AppConfig,
    pub(crate) db: BitlumenDb,
    pub(crate) engine: Engine,
    pub(crate) decoder: decoder::MediaDecoder,
    pub(crate) resolver: Arc<tls::DynamicCertResolver>,
    pub(crate) search: search::SearchService,
    pub(crate) candidate_urls: Arc<std::sync::RwLock<Vec<String>>>,
    pub(crate) tls_info: tokio::sync::watch::Receiver<acme::TlsInfo>,
    pub(crate) owner_sessions: Arc<auth::OwnerSessions>,
    pub(crate) shutdown_rx: tokio::sync::watch::Receiver<bool>,
    pub(crate) v1: Arc<v1::V1State>,
    pub(crate) ram: ram::RamRegulatorHandle,
    pub(crate) local_port: u16,
}

impl axum::extract::FromRef<Arc<AppState>> for OwnerUiState {
    fn from_ref(st: &Arc<AppState>) -> Self {
        Self {
            cfg: st.cfg.clone(),
            db: st.db.clone(),
            engine: st.engine.clone(),
            decoder: st.decoder.clone(),
            resolver: st.resolver.clone(),
            search: st.search.clone(),
            candidate_urls: st.candidate_urls.clone(),
            tls_info: st.tls_info.clone(),
            owner_sessions: st.owner_sessions.clone(),
            shutdown_rx: st.shutdown_rx.clone(),
            v1: st.v1.clone(),
            ram: st.ram.clone(),
            local_port: st.local_port,
        }
    }
}

pub struct RunningServer {
    pub port: u16,
    pub(crate) engine: Engine,
    pub(crate) mux: MuxHandle,
    pub(crate) tls_manager: TlsManagerHandle,
    pub(crate) announcements: Arc<startup::Announcements>,
    pub candidate_urls: Vec<String>,
    pub(crate) state: Arc<AppState>,
    maintenance_stop: tokio::sync::watch::Sender<bool>,
    maintenance_task: Option<tokio::task::JoinHandle<()>>,
    ram_task: Option<tokio::task::JoinHandle<()>>,
    internal_stream_task: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerStatusSnapshot {
    pub running: bool,
    pub port: u16,
    pub version: &'static str,
    pub lan_url: Option<String>,
    pub direct_tls_url: Option<String>,
    pub active_streams: u64,
    pub mem_used_bytes: u64,
    pub mem_cap_bytes: u64,
    pub pass_protected: bool,
}

impl RunningServer {
    pub fn has_tls(&self) -> bool {
        self.mux.has_tls()
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn ram_regulator(&self) -> ram::RamRegulatorHandle {
        self.state.ram.clone()
    }

    pub async fn status_snapshot(&self) -> ServerStatusSnapshot {
        let health = self.engine.health().await.ok();
        let active_streams = health.as_ref().map_or(0, |h| h.readers);
        let mem_used_bytes = health.as_ref().map_or(0, |h| h.payload_bytes);
        let urls = self
            .state
            .candidate_urls
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| self.candidate_urls.clone());
        let lan_url = urls.iter().find(|u| u.starts_with("http://")).cloned();
        let direct_tls_url = urls.iter().find(|u| u.starts_with("https://")).cloned();
        let pass_protected = !self
            .state
            .db
            .cached_settings()
            .effective_password(self.state.cfg.auth_password.as_deref())
            .is_empty();
        ServerStatusSnapshot {
            running: true,
            port: self.port,
            version: config::BITLUMEN_VERSION,
            lan_url,
            direct_tls_url,
            active_streams,
            mem_used_bytes,
            mem_cap_bytes: self.state.ram.effective_budget_mb() * 1024 * 1024,
            pass_protected,
        }
    }

    pub async fn shutdown(mut self) {
        self.state.v1.close_device_waits();
        let _ = self.maintenance_stop.send(true);
        if let Some(handle) = self.maintenance_task.take() {
            handle.abort();
            let _ = handle.await;
        }
        if let Some(handle) = self.ram_task.take() {
            handle.abort();
            let _ = handle.await;
        }
        if let Some(handle) = self.internal_stream_task.take() {
            let _ = handle.await;
        }
        self.announcements.stop();
        self.tls_manager.stop();
        self.state.torrents.stop_prewarms();
        self.state.decoder.shutdown_async().await;
        self.mux.shutdown();
        // R4.2: the engine stops here, on a blocking thread, once in-flight calls have drained,
        // not on whichever thread happens to drop the last `Arc`.
        if !self.engine.shutdown(ENGINE_DRAIN_TIMEOUT).await {
            eprintln!(
                "[bitlumen] engine calls still running after {ENGINE_DRAIN_TIMEOUT:?}; \
                 the engine stops when the last one returns"
            );
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.state.v1.close_device_waits();
        let _ = self.maintenance_stop.send(true);
        if let Some(handle) = self.maintenance_task.take() {
            handle.abort();
        }
        if let Some(handle) = self.ram_task.take() {
            handle.abort();
        }
        if let Some(handle) = self.internal_stream_task.take() {
            handle.abort();
        }
        self.announcements.stop();
        self.tls_manager.stop();
        self.state.torrents.stop_prewarms();
        self.state.decoder.stop();
        self.mux.shutdown();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    use crate::config::{AppConfig, BITLUMEN_VERSION};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn server_boots_and_serves_v1_health() {
        let dir = std::env::temp_dir().join(format!(
            "bitlumen-srv-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let probe_sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let peer_port = probe_sock.local_addr().unwrap().port();
        drop(probe_sock);

        let cfg = AppConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            data_dir: dir.clone(),
            db_path: dir.join("bitlumen.sqlite"),
            engine_mem_total_mb: 256,
            engine_peer_port: peer_port,
            coordinator_url: None,
            ..AppConfig::default()
        };

        let srv = start_server(&cfg).await.expect("start_server");
        let client = reqwest::Client::new();

        let health: serde_json::Value = client
            .get(format!("http://127.0.0.1:{}/api/v1/health", srv.port))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["contract"], "1.2.0");
        assert_eq!(health["version"], BITLUMEN_VERSION);

        let echo = client
            .get(format!("http://127.0.0.1:{}/echo", srv.port))
            .send()
            .await
            .unwrap();
        assert_eq!(echo.status(), axum::http::StatusCode::NOT_FOUND);

        let engine = srv.engine.clone();
        srv.shutdown().await;
        engine
            .list()
            .await
            .expect_err("shutdown stops the engine even while clones remain");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
