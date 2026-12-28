#![forbid(unsafe_code)]

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::watch;

mod trackers;
mod urls;

use crate::acme::{start_tls_manager, TlsManagerCfg};
use crate::beacon::detect_lan_ipv4_addresses;
use crate::config::{install_ring_crypto_provider, AppConfig};
use crate::db::{BitlumenDb, BitlumenSettings};
use crate::decoder::MediaDecoder;
use crate::ffi::{Engine, EngineConfig};
use crate::http_torrents::{engine_startup_limits, TorrentManager};
use crate::mux::{bind_tcp_listener, spawn_mux_on_listener};
use crate::net_guard::NetGuard;
use crate::router::build_router;
use crate::search::SearchService;
use crate::tls::DynamicCertResolver;
use crate::{AppState, RunningServer, ServerError};

use trackers::ensure_trackers_file;
pub(crate) use urls::Announcements;
use urls::{resolve_candidate_urls, spawn_url_refresh, write_urls_json};

fn resolve_peer_listen(host: &str) -> String {
    resolve_peer_listen_with_override(host, std::env::var("ENGINE_PEER_LISTEN").ok().as_deref())
}

fn resolve_peer_listen_with_override(host: &str, env_override: Option<&str>) -> String {
    if let Some(raw) = env_override {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if host == "0.0.0.0" {
        return "0.0.0.0".to_string();
    }
    if host == "::" {
        if UdpSocket::bind("[::]:0").is_ok() {
            return "[::]".to_string();
        }
        return "0.0.0.0".to_string();
    }
    host.to_string()
}

fn format_bind_addr(host: &str, port: u16) -> String {
    let trimmed = host.trim();
    if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("[{trimmed}]:{port}")
    } else {
        format!("{trimmed}:{port}")
    }
}

fn should_enable_upnp(host: &str) -> bool {
    if let Ok(raw) = std::env::var("BITLUMEN_UPNP") {
        let t = raw.trim().to_ascii_lowercase();
        if matches!(t.as_str(), "1" | "true" | "yes") {
            return true;
        }
        if matches!(t.as_str(), "0" | "false" | "no") {
            return false;
        }
    }
    if host == "127.0.0.1" || host == "::1" {
        return false;
    }
    if Path::new("/.dockerenv").exists()
        || Path::new("/run/.containerenv").exists()
        || std::env::var_os("container").is_some()
    {
        return false;
    }
    detect_lan_ipv4_addresses()
        .into_iter()
        .any(|ip| matches!(ip, IpAddr::V4(v4) if v4.is_private() && !v4.is_loopback()))
}

async fn start_engine_with_settings(
    cfg: &AppConfig,
    settings: &BitlumenSettings,
    policy: crate::ram::RamPolicy,
) -> Result<Engine, ServerError> {
    let startup_limits = engine_startup_limits(cfg.is_android, settings);
    let upnp = should_enable_upnp(&cfg.host);
    Engine::start(EngineConfig {
        data: Some(cfg.data_dir.to_string_lossy().into_owned()),
        trackers_file: ensure_trackers_file(&cfg.data_dir, settings.retrackers_mode),
        mem_total_mb: Some(policy.base_mb),
        mem_per_torrent_mb: Some(policy.base_mb),
        readahead_mb: Some(policy.readahead_for(policy.base_mb)),
        peer_listen: Some(resolve_peer_listen(&cfg.host)),
        peer_port: Some(cfg.engine_peer_port),
        upload_kbit: Some(startup_limits.upload_kbit),
        download_kbit: Some(startup_limits.download_kbit),
        conns_per_torrent: Some(startup_limits.conns_per_torrent),
        connections: Some(startup_limits.connections),
        dials_per_sec: Some(cfg.engine_dials_per_sec),
        tick_ms: Some(cfg.engine_tick_ms),
        deadline_mb: Some(cfg.engine_deadline_mb),
        idle_min: Some(startup_limits.idle_min),
        enable_upnp: Some(upnp),
        enable_natpmp: Some(upnp),
        soft_keep_head: Some(true),
        recv_buf_kb: policy.recv_buf_kb(),
        send_buf_kb: policy.send_buf_kb(),
        persist_records: Some(false),
        disable_idle_drop: Some(true),
        restore_records: Some(false),
        ..Default::default()
    })
    .await
    .map_err(|e| ServerError(e.to_string()))
}

struct ServerEndpoint {
    resolver: Arc<DynamicCertResolver>,
    tls_info: watch::Receiver<crate::acme::TlsInfo>,
    local_port: u16,
    shutdown_rx: watch::Receiver<bool>,
    v1_stream_secret: Vec<u8>,
    torrents: TorrentManager,
    net: NetGuard,
    ram: crate::ram::RamRegulatorHandle,
    internal: crate::internal_stream::InternalStreamEndpoint,
}

fn build_torrent_manager(
    cfg: &AppConfig,
    db: &BitlumenDb,
    engine: &Engine,
    net: &NetGuard,
) -> TorrentManager {
    let origins_cfg = cfg.clone();
    let origins_db = db.clone();
    TorrentManager::new(engine.clone(), db.clone(), net.clone()).with_local_origins(Arc::new(
        move || {
            let settings = origins_db.cached_settings();
            let sources = crate::search::resolve_all_sources(&origins_cfg, &settings);
            crate::search::allowed_local_origins(&sources)
        },
    ))
}

fn build_app_state(
    cfg: AppConfig,
    db: BitlumenDb,
    engine: Engine,
    endpoint: ServerEndpoint,
) -> Arc<AppState> {
    let search = SearchService::new();
    let temp_root = cfg.data_dir.join("tmp").join("hls");
    let decoder = MediaDecoder::with_ffmpeg_dir(
        db.clone(),
        endpoint.torrents.clone(),
        endpoint.internal.clone(),
        (temp_root, cfg.ffmpeg_dir.as_deref()),
    );
    Arc::new(AppState {
        cfg,
        db,
        engine,
        resolver: endpoint.resolver,
        torrents: endpoint.torrents,
        search,
        decoder,
        net: endpoint.net,
        local_port: endpoint.local_port,
        candidate_urls: Arc::new(RwLock::new(Vec::new())),
        tls_info: endpoint.tls_info,
        owner_sessions: Arc::new(crate::auth::OwnerSessions::new()),
        shutdown_rx: endpoint.shutdown_rx,
        v1: Arc::new(crate::v1::V1State::new(endpoint.v1_stream_secret)),
        ram: endpoint.ram,
        internal_stream: endpoint.internal,
    })
}

fn spawn_maintenance_loop(
    state: Arc<AppState>,
    mut stop_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(15));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume immediate first tick so first maintenance runs at +15 s.
        ticker.tick().await;
        let mut ticks: u64 = 0;
        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    crate::ui::local_auth::sync_settings_and_sessions(
                        &state.db,
                        &state.owner_sessions,
                        state.cfg.auth_password.as_deref(),
                    ).await;
                    state.torrents.run_maintenance_tick().await;
                    state.v1.requests.sweep_idle_tasks(&state.engine, &state.decoder).await;
                    ticks = ticks.wrapping_add(1);
                    if ticks.is_multiple_of(20) {
                        let now_ms = crate::v1::now_ms();
                        let now_sec = now_ms / 1000;
                        let _ = state.db.run_blocking(move |db| db.run_periodic_gc(now_sec, now_ms)).await;
                    }
                }
            }
        }
    })
}

async fn init_db_blocking(
    cfg: &AppConfig,
) -> Result<(BitlumenDb, BitlumenSettings, Vec<u8>), ServerError> {
    tokio::fs::create_dir_all(&cfg.data_dir)
        .await
        .map_err(|e| ServerError(format!("create DATA_DIR: {e}")))?;
    let data_dir = cfg.data_dir.clone();
    let db_path = cfg.db_path.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(err) = crate::ca_bundle::ensure_ssl_cert_file(&data_dir) {
            eprintln!("[bitlumen] ca-bundle warning: {err}");
        }
        let db = BitlumenDb::open(&db_path).map_err(|e| ServerError(e.to_string()))?;
        let settings = db.get_settings().map_err(|e| ServerError(e.to_string()))?;
        let v1_stream_secret = db
            .ensure_v1_stream_secret()
            .map_err(|e| ServerError(e.to_string()))?;
        Ok((db, settings, v1_stream_secret))
    })
    .await
    .map_err(|e| ServerError(format!("startup db init join error: {e}")))?
}

pub async fn start_server(cfg: &AppConfig) -> Result<RunningServer, ServerError> {
    install_ring_crypto_provider();
    let (db, settings, v1_stream_secret) = init_db_blocking(cfg).await?;

    let effective = crate::ui::resolve_effective_network(cfg, &settings);
    let mut runtime_cfg = cfg.clone();
    runtime_cfg.coordinator_url = effective.coordinator_url;
    runtime_cfg.direct_domain = effective.direct_domain;
    runtime_cfg.tls_cert_file = effective.tls_cert_file;
    runtime_cfg.tls_key_file = effective.tls_key_file;
    if cfg.port > 0 && effective.port > 0 {
        runtime_cfg.port = effective.port;
    }

    let ram_policy = crate::ram::RamPolicy::compute(
        runtime_cfg.is_android,
        runtime_cfg.engine_mem_override_mb,
        crate::ram::metrics::read_system_memory_mb(),
    );
    let engine = start_engine_with_settings(&runtime_cfg, &settings, ram_policy).await?;
    let (bg_stop, bg_rx) = watch::channel(false);
    let (ram, ram_task) =
        crate::ram::spawn_ram_regulator(engine.clone(), ram_policy, bg_rx.clone());
    let net = NetGuard::new().map_err(|e| ServerError(format!("net_guard init: {e}")))?;
    let torrents = build_torrent_manager(&runtime_cfg, &db, &engine, &net);
    let (internal_stream, internal_stream_task) =
        crate::internal_stream::spawn_internal_stream_listener(
            torrents.clone(),
            engine.clone(),
            ram.clone(),
            bg_rx.clone(),
        )
        .await?;

    let resolver = Arc::new(DynamicCertResolver::default());
    let tls_dir = runtime_cfg.data_dir.join("tls");
    // Local only: issuance runs in the background, so the port binds before any ACME round trip.
    let tls_manager = start_tls_manager(TlsManagerCfg {
        tls_dir: &tls_dir,
        cert_file: runtime_cfg.tls_cert_file.as_deref(),
        key_file: runtime_cfg.tls_key_file.as_deref(),
        coordinator_url: runtime_cfg.coordinator_url.as_deref(),
        direct_domain: &runtime_cfg.direct_domain,
        resolver: resolver.clone(),
    })
    .await
    .map_err(|e| ServerError(e.to_string()))?;

    let bind_addr: SocketAddr = format_bind_addr(&runtime_cfg.host, runtime_cfg.port)
        .parse()
        .map_err(|e| {
            ServerError(format!(
                "invalid bind address {}:{}: {e}",
                runtime_cfg.host, runtime_cfg.port
            ))
        })?;
    let (listener, local_port) = bind_tcp_listener(bind_addr)
        .await
        .map_err(|e| ServerError(e.to_string()))?;

    let state = build_app_state(
        runtime_cfg.clone(),
        db.clone(),
        engine.clone(),
        ServerEndpoint {
            resolver: resolver.clone(),
            tls_info: tls_manager.updates(),
            local_port,
            shutdown_rx: bg_rx.clone(),
            v1_stream_secret,
            torrents,
            net,
            ram,
            internal: internal_stream,
        },
    );
    let router = build_router(state.clone());
    let mux = spawn_mux_on_listener(listener, local_port, router, resolver)
        .map_err(|e| ServerError(e.to_string()))?;

    let updates = tls_manager.updates();
    let resolved = resolve_candidate_urls(&state, &tls_manager.info()).await;
    let candidate_urls = resolved.candidates.clone();
    if let Ok(mut guard) = state.candidate_urls.write() {
        *guard = candidate_urls.clone();
    }
    let dir = runtime_cfg.data_dir.clone();
    let urls_for_file = candidate_urls.clone();
    let _ = tokio::task::spawn_blocking(move || write_urls_json(&dir, &urls_for_file)).await;

    let announcements = Announcements::start(&state, settings.friendly_name, &resolved);
    spawn_url_refresh(state.clone(), updates, announcements.clone());
    let maintenance_task = spawn_maintenance_loop(state.clone(), bg_rx);

    Ok(RunningServer {
        port: mux.port,
        engine,
        mux,
        tls_manager,
        announcements,
        candidate_urls,
        state,
        maintenance_stop: bg_stop,
        maintenance_task: Some(maintenance_task),
        ram_task: Some(ram_task),
        internal_stream_task: Some(internal_stream_task),
    })
}

pub fn run_until_ctrl_c(cfg: AppConfig) -> Result<(), ServerError> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| ServerError(format!("tokio runtime init failed: {e}")))?;

    rt.block_on(async move {
        let running = start_server(&cfg).await?;
        let primary_url = running
            .candidate_urls
            .first()
            .map(String::as_str)
            .unwrap_or("");
        let url_suffix = if primary_url.is_empty() {
            String::new()
        } else {
            format!(" url={primary_url}")
        };
        println!(
            "[{}] port=:{} tls={} data={}{}",
            crate::config::BITLUMEN_VERSION,
            running.port,
            running.has_tls(),
            cfg.data_dir.display(),
            url_suffix
        );
        wait_for_shutdown_signal().await;
        running.shutdown().await;
        Ok(())
    })
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(err) => {
                eprintln!("[bitlumen] SIGTERM handler unavailable: {err}");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::resolve_peer_listen_with_override;

    #[test]
    fn peer_listen_defaults_to_ipv4_unless_overridden() {
        assert_eq!(
            resolve_peer_listen_with_override("0.0.0.0", None),
            "0.0.0.0"
        );
        assert_eq!(
            resolve_peer_listen_with_override("0.0.0.0", Some("  ")),
            "0.0.0.0"
        );
        assert_eq!(
            resolve_peer_listen_with_override("0.0.0.0", Some(" 0.0.0.0,[::] ")),
            "0.0.0.0,[::]"
        );
        assert_eq!(
            resolve_peer_listen_with_override("127.0.0.1", None),
            "127.0.0.1"
        );
    }
}
