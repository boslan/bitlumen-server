//! Android JNI bridge for `org.bitlumen.server.EngineBridge`.

use std::path::PathBuf;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jint, jstring};
use jni::JNIEnv;
use serde::Deserialize;
use tokio::sync::{mpsc as tokio_mpsc, oneshot};

use crate::config::{AppConfig, BITLUMEN_VERSION, DEFAULT_PORT};
use crate::ffi::trim_memory_global;
use crate::server_slot::{ServerSlot, StartRefused, StartTicket, StoppingThreads};
use crate::{start_server, ServerStatusSnapshot};

const START_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `nativeStart` waits for a previous server that is still stopping.
const PREVIOUS_STOP_WAIT: Duration = Duration::from_secs(20);
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);

const ERR_INVALID_JNI_STR: jint = -1;
const ERR_INVALID_CONFIG_JSON: jint = -2;
const ERR_APP_CONFIG: jint = -3;
const ERR_THREAD_SPAWN: jint = -4;
const ERR_START_TIMEOUT: jint = -5;
const ERR_SERVER_START: jint = -6;
/// The previous server is still stopping; starting now would run two engines on one data dir.
const ERR_STILL_STOPPING: jint = -7;
/// Another `nativeStart` is still running.
const ERR_START_IN_PROGRESS: jint = -8;
/// `nativeStop` came while this start was running; the started server was stopped again.
const ERR_STOPPED_DURING_START: jint = -9;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartConfigJson {
    data_dir: String,
    native_lib_dir: String,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    pass: Option<String>,
}

struct AndroidEngineRuntime {
    port: u16,
    regulator: Option<crate::ram::RamRegulatorHandle>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    status_tx: tokio_mpsc::UnboundedSender<oneshot::Sender<ServerStatusSnapshot>>,
    thread: Option<JoinHandle<()>>,
}

static RUNTIME: ServerSlot<AndroidEngineRuntime> = ServerSlot::new();
static STOPPING: StoppingThreads = StoppingThreads::new();

fn stopped_snapshot() -> ServerStatusSnapshot {
    ServerStatusSnapshot {
        running: false,
        port: 0,
        version: BITLUMEN_VERSION,
        lan_url: None,
        direct_tls_url: None,
        active_streams: 0,
        mem_used_bytes: 0,
        mem_cap_bytes: 0,
        pass_protected: false,
    }
}

fn build_android_config(cfg: &StartConfigJson) -> Result<AppConfig, jint> {
    let mut app_cfg = AppConfig::from_env().map_err(|_| ERR_APP_CONFIG)?;
    if !cfg.data_dir.trim().is_empty() {
        let dir = PathBuf::from(cfg.data_dir.trim());
        app_cfg.data_dir = dir.clone();
        app_cfg.db_path = dir.join("bitlumen.sqlite");
    }
    if !cfg.native_lib_dir.trim().is_empty() {
        app_cfg.ffmpeg_dir = Some(PathBuf::from(cfg.native_lib_dir.trim()));
    }
    app_cfg.port = cfg.port.filter(|&p| p > 0).unwrap_or(DEFAULT_PORT);
    app_cfg.auth_password = cfg
        .pass
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    app_cfg.is_android = true;
    Ok(app_cfg)
}

fn run_tokio_server(
    cfg: AppConfig,
    startup_tx: mpsc::Sender<Result<(u16, crate::ram::RamRegulatorHandle), String>>,
    mut shutdown_rx: oneshot::Receiver<()>,
    mut status_rx: tokio_mpsc::UnboundedReceiver<oneshot::Sender<ServerStatusSnapshot>>,
) {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("bitlumen-rt")
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let _ = startup_tx.send(Err(format!("tokio runtime: {err}")));
            return;
        }
    };

    rt.block_on(async move {
        let server = match start_server(&cfg).await {
            Ok(srv) => {
                let _ = startup_tx.send(Ok((srv.port, srv.ram_regulator())));
                srv
            }
            Err(err) => {
                let _ = startup_tx.send(Err(err.to_string()));
                return;
            }
        };

        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                maybe_reply = status_rx.recv() => {
                    match maybe_reply {
                        Some(reply) => {
                            let snap = server.status_snapshot().await;
                            let _ = reply.send(snap);
                        }
                        None => break,
                    }
                }
            }
        }

        server.shutdown().await;
    });
}

/// Waits up to `timeout` for the server thread; one still running is parked in `STOPPING`
/// so the next `nativeStart` waits for it instead of starting a second engine beside it.
fn join_or_park(handle: JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if handle.is_finished() {
        let _ = handle.join();
    } else {
        STOPPING.park(handle);
    }
}

/// Asks the server thread to stop and parks it in `STOPPING`. Called under the slot lock,
/// before the slot reads Idle, so a start on another thread always finds the old thread.
fn request_stop(mut rt: AndroidEngineRuntime) {
    if let Some(tx) = rt.shutdown_tx.take() {
        let _ = tx.send(());
    }
    if let Some(handle) = rt.thread.take() {
        STOPPING.park(handle);
    }
}

fn start_engine_inner(raw_json: &str) -> jint {
    let parsed: StartConfigJson = match serde_json::from_str(raw_json) {
        Ok(v) => v,
        Err(_) => return ERR_INVALID_CONFIG_JSON,
    };
    let ticket = match RUNTIME.begin_start(|rt| rt.port) {
        Ok(ticket) => ticket,
        Err(StartRefused::Running(port)) => return jint::from(port),
        Err(StartRefused::Starting) => return ERR_START_IN_PROGRESS,
    };
    match spawn_runtime(&parsed, &ticket) {
        Ok(rt) => {
            let port = rt.port;
            if RUNTIME.finish_start(&ticket, rt, request_stop) {
                jint::from(port)
            } else {
                let _ = STOPPING.wait_all(STOP_TIMEOUT);
                ERR_STOPPED_DURING_START
            }
        }
        Err(code) => {
            RUNTIME.abort_start(ticket);
            code
        }
    }
}

/// Waits for a previous server still stopping, then starts one and waits for its port.
fn spawn_runtime(
    parsed: &StartConfigJson,
    ticket: &StartTicket,
) -> Result<AndroidEngineRuntime, jint> {
    if !STOPPING.wait_all(PREVIOUS_STOP_WAIT) {
        return Err(ERR_STILL_STOPPING);
    }
    if ticket.is_cancelled() {
        return Err(ERR_STOPPED_DURING_START);
    }

    let app_cfg = build_android_config(parsed)?;

    let (startup_tx, startup_rx) =
        mpsc::channel::<Result<(u16, crate::ram::RamRegulatorHandle), String>>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let (status_tx, status_rx) = tokio_mpsc::unbounded_channel();

    let thread = std::thread::Builder::new()
        .name("bitlumen-main".to_string())
        .spawn(move || run_tokio_server(app_cfg, startup_tx, shutdown_rx, status_rx))
        .map_err(|_| ERR_THREAD_SPAWN)?;

    match startup_rx.recv_timeout(START_TIMEOUT) {
        Ok(Ok((port, regulator))) => Ok(AndroidEngineRuntime {
            port,
            regulator: Some(regulator),
            shutdown_tx: Some(shutdown_tx),
            status_tx,
            thread: Some(thread),
        }),
        Ok(Err(_)) => {
            join_or_park(thread, STOP_TIMEOUT);
            Err(ERR_SERVER_START)
        }
        Err(_) => {
            let _ = shutdown_tx.send(());
            join_or_park(thread, STOP_TIMEOUT);
            Err(ERR_START_TIMEOUT)
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_org_bitlumen_server_EngineBridge_nativeStart(
    mut env: JNIEnv<'_>,
    _cls: JClass<'_>,
    config_json: JString<'_>,
) -> jint {
    let raw_json: String = match env.get_string(&config_json) {
        Ok(s) => s.into(),
        Err(_) => return ERR_INVALID_JNI_STR,
    };
    start_engine_inner(&raw_json)
}

#[no_mangle]
pub extern "system" fn Java_org_bitlumen_server_EngineBridge_nativeStop(
    _env: JNIEnv<'_>,
    _cls: JClass<'_>,
) {
    // A start still running is cancelled instead and stops what it started.
    if RUNTIME.stop_with(request_stop) {
        let _ = STOPPING.wait_all(STOP_TIMEOUT);
    }
}

#[no_mangle]
pub extern "system" fn Java_org_bitlumen_server_EngineBridge_nativeTrimMemory(
    _env: JNIEnv<'_>,
    _cls: JClass<'_>,
    aggressive: jboolean,
) {
    let reg = RUNTIME.with_running(|rt| rt.regulator.clone()).flatten();
    if let Some(regulator) = reg {
        regulator.on_trim_memory(if aggressive != 0 { 15 } else { 5 });
    } else {
        let _ = trim_memory_global(aggressive != 0);
    }
}

#[no_mangle]
pub extern "system" fn Java_org_bitlumen_server_EngineBridge_nativeStatusJson(
    env: JNIEnv<'_>,
    _cls: JClass<'_>,
) -> jstring {
    let status_tx = RUNTIME.with_running(|rt| rt.status_tx.clone());

    let snapshot = match status_tx {
        Some(tx) => {
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx.send(reply_tx).is_ok() {
                let deadline = Instant::now() + STATUS_TIMEOUT;
                let mut rx = reply_rx;
                loop {
                    match rx.try_recv() {
                        Ok(snap) => break snap,
                        Err(oneshot::error::TryRecvError::Closed) => break stopped_snapshot(),
                        Err(oneshot::error::TryRecvError::Empty) => {
                            if Instant::now() >= deadline {
                                break stopped_snapshot();
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                }
            } else {
                stopped_snapshot()
            }
        }
        None => stopped_snapshot(),
    };

    let json = serde_json::to_string(&snapshot)
        .unwrap_or_else(|_| r#"{"running":false,"port":0}"#.to_string());
    match env.new_string(json) {
        Ok(jstr) => jstr.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}
