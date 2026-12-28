mod controls;
mod stream;
mod sys;

use std::os::raw::c_char;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;

pub(crate) use controls::payload_bytes;
pub(crate) use stream::{CancelFlag, CancelOnDrop, StreamHandle, StreamOpenOpts};
pub(crate) use sys::TrimMode;
pub(crate) use sys::{
    BlStatus, EngineConfig, EngineHealth, EngineLimitsPatch, EngineTorrentStatus, FfiError,
};

#[cfg(target_os = "android")]
use sys::bl_engine_trim_memory;
use sys::{
    bl_engine_add, bl_engine_begin_stop, bl_engine_get, bl_engine_health, bl_engine_list,
    bl_engine_remove, bl_engine_start, bl_engine_stop, bl_engine_upload, check_rc, join_err,
    null_char_ptr, parse_owned_typed, to_cstr, BlEngine,
};

const MAX_CONTROL_FFI_OPS: usize = 16;
const MAX_STREAM_FFI_OPS: usize = 32;

struct EngineInner {
    ptr: NonNull<BlEngine>,
    stopped: AtomicBool,
    /// Set by `Engine::shutdown`: new calls are refused (see `CallGuard::enter`).
    stopping: AtomicBool,
    /// FFI calls between `CallGuard::enter` and the end of their C call.
    in_flight: AtomicUsize,
    /// Streams not yet closed; `shutdown` waits for zero, since `~Reader` touches the
    /// torrent handle that `bl_engine_stop` tears down.
    open_streams: AtomicUsize,
    control_sem: Arc<Semaphore>,
    stream_sem: Arc<Semaphore>,
}

impl EngineInner {
    fn new(ptr: NonNull<BlEngine>) -> Self {
        Self {
            ptr,
            stopped: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            open_streams: AtomicUsize::new(0),
            control_sem: Arc::new(Semaphore::new(MAX_CONTROL_FFI_OPS)),
            stream_sem: Arc::new(Semaphore::new(MAX_STREAM_FFI_OPS)),
        }
    }

    fn drained(&self) -> bool {
        self.in_flight.load(Ordering::SeqCst) == 0 && self.open_streams.load(Ordering::SeqCst) == 0
    }

    /// Stops and frees the C++ engine the first time it is called.
    ///
    /// Callers guarantee no FFI call or open stream remains: `Engine::shutdown` has set
    /// `stopping` and seen `drained()`, and `Drop` runs once the last `Arc` is gone, which every
    /// `CallGuard` and every `StreamInner` owns a clone of.
    fn stop_once(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        // SAFETY: `self.ptr` was returned by `bl_engine_start`, `stopped` makes this the only
        // stop, and no call uses the pointer concurrently (see above).
        unsafe { bl_engine_stop(self.ptr.as_ptr()) };
    }
}

// SAFETY: `engine_ffi.cpp` delegates to EngineRuntime/Registry which protect state internally with mutexes.
unsafe impl Send for EngineInner {}
// SAFETY: Concurrent access through shared `Arc<EngineInner>` relies on C++ internal locking.
unsafe impl Sync for EngineInner {}

/// One FFI call in flight: counted in `in_flight` and owning the engine until it drops.
struct CallGuard(Arc<EngineInner>);

impl CallGuard {
    /// Registers a call, or refuses it once `shutdown` has begun.
    ///
    /// `in_flight` is raised before `stopping` is read, and `shutdown` sets `stopping` before
    /// it reads `in_flight` (all `SeqCst`), so either the call is refused or `shutdown` waits
    /// for it.
    fn enter(engine: &Arc<EngineInner>) -> Result<Self, FfiError> {
        engine.in_flight.fetch_add(1, Ordering::SeqCst);
        let guard = Self(engine.clone());
        if engine.stopping.load(Ordering::SeqCst) {
            return Err(FfiError {
                code: BlStatus::Cancelled,
                message: "engine is stopping".to_string(),
            });
        }
        Ok(guard)
    }

    fn engine(&self) -> &Arc<EngineInner> {
        &self.0
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        self.stop_once();
    }
}

#[derive(Clone)]
pub(crate) struct Engine {
    inner: Arc<EngineInner>,
}

impl Engine {
    pub(crate) async fn start(config: EngineConfig) -> Result<Self, FfiError> {
        let json = serde_json::to_string(&config).map_err(|e| FfiError {
            code: BlStatus::Invalid,
            message: format!("serialize config: {e}"),
        })?;
        Self::start_raw_json(Some(json)).await
    }

    pub(crate) async fn start_raw_json(config_json: Option<String>) -> Result<Self, FfiError> {
        let c_cfg = match config_json {
            Some(s) => Some(to_cstr(&s, "config_json")?),
            None => None,
        };
        // The owning `EngineInner` is built on the blocking thread, so an engine started for a
        // caller that was dropped meanwhile is stopped with the task's output instead of leaking.
        let inner = tokio::task::spawn_blocking(move || {
            let mut out: *mut BlEngine = ptr::null_mut();
            let mut err: *mut c_char = ptr::null_mut();
            let cfg_ptr = c_cfg.as_ref().map_or(null_char_ptr(), |c| c.as_ptr());
            // SAFETY: Pointers are valid C strings / stack out-pointers for the call duration.
            let rc = unsafe { bl_engine_start(cfg_ptr, &mut out, &mut err) };
            check_rc(rc, err)?;
            let ptr = NonNull::new(out).ok_or_else(|| FfiError {
                code: BlStatus::Internal,
                message: "bl_engine_start returned null handle".to_string(),
            })?;
            Ok::<Arc<EngineInner>, FfiError>(Arc::new(EngineInner::new(ptr)))
        })
        .await
        .map_err(|e| join_err(&e))??;

        Ok(Self { inner })
    }

    pub(crate) fn open_streams(&self) -> usize {
        self.inner.open_streams.load(Ordering::Acquire)
    }

    pub(crate) async fn add(
        &self,
        link: &str,
        title: &str,
    ) -> Result<EngineTorrentStatus, FfiError> {
        let c_link = to_cstr(link, "link")?;
        let c_title = to_cstr(title, "title")?;
        self.run_blocking(move |engine_ptr| {
            let mut out_json: *mut c_char = ptr::null_mut();
            let mut out_err: *mut c_char = ptr::null_mut();
            // SAFETY: `run_blocking` moves a `CallGuard` into this closure, keeping `engine_ptr` alive;
            // `c_link` and `c_title` are owned by the closure.
            let rc = unsafe {
                bl_engine_add(
                    engine_ptr.as_ptr(),
                    c_link.as_ptr(),
                    c_title.as_ptr(),
                    &mut out_json,
                    &mut out_err,
                )
            };
            check_rc(rc, out_err)?;
            parse_owned_typed(out_json)
        })
        .await
    }

    pub(crate) async fn upload(
        &self,
        torrent_bytes: &[u8],
        title: &str,
    ) -> Result<EngineTorrentStatus, FfiError> {
        let bytes = torrent_bytes.to_vec();
        let c_title = to_cstr(title, "title")?;
        self.run_blocking(move |engine_ptr| {
            let mut out_json: *mut c_char = ptr::null_mut();
            let mut out_err: *mut c_char = ptr::null_mut();
            // SAFETY: `run_blocking` moves a `CallGuard` into this closure, keeping `engine_ptr` alive;
            // `bytes` and `c_title` are owned by the closure.
            let rc = unsafe {
                bl_engine_upload(
                    engine_ptr.as_ptr(),
                    bytes.as_ptr(),
                    bytes.len(),
                    c_title.as_ptr(),
                    &mut out_json,
                    &mut out_err,
                )
            };
            check_rc(rc, out_err)?;
            parse_owned_typed(out_json)
        })
        .await
    }

    pub(crate) async fn get(
        &self,
        hash: &str,
        wait_ms: i64,
        cancel: Option<CancelFlag>,
    ) -> Result<EngineTorrentStatus, FfiError> {
        let c_hash = to_cstr(hash, "hash")?;
        self.run_blocking(move |engine_ptr| {
            let mut out_json: *mut c_char = ptr::null_mut();
            let mut out_err: *mut c_char = ptr::null_mut();
            let cancel_ptr = cancel.as_ref().map_or(ptr::null(), CancelFlag::as_ptr);
            // SAFETY: `run_blocking` moves a `CallGuard` into this closure, keeping `engine_ptr` alive;
            // the `cancel` Arc keeps the atomic byte alive across the call.
            let rc = unsafe {
                bl_engine_get(
                    engine_ptr.as_ptr(),
                    c_hash.as_ptr(),
                    wait_ms,
                    cancel_ptr,
                    &mut out_json,
                    &mut out_err,
                )
            };
            check_rc(rc, out_err)?;
            parse_owned_typed(out_json)
        })
        .await
    }

    pub(crate) async fn list(&self) -> Result<Vec<EngineTorrentStatus>, FfiError> {
        self.run_blocking(move |engine_ptr| {
            let mut out_json: *mut c_char = ptr::null_mut();
            let mut out_err: *mut c_char = ptr::null_mut();
            // SAFETY: `run_blocking` moves a `CallGuard` into this closure, keeping `engine_ptr` alive.
            let rc = unsafe { bl_engine_list(engine_ptr.as_ptr(), &mut out_json, &mut out_err) };
            check_rc(rc, out_err)?;
            parse_owned_typed(out_json)
        })
        .await
    }

    pub(crate) async fn remove(&self, hash: &str) -> Result<(), FfiError> {
        let c_hash = to_cstr(hash, "hash")?;
        self.run_blocking(move |engine_ptr| {
            let mut out_err: *mut c_char = ptr::null_mut();
            // SAFETY: `run_blocking` moves a `CallGuard` into this closure, keeping `engine_ptr` alive;
            // the C strings are owned by the closure.
            let rc =
                unsafe { bl_engine_remove(engine_ptr.as_ptr(), c_hash.as_ptr(), &mut out_err) };
            check_rc(rc, out_err)
        })
        .await
    }

    pub(crate) async fn health(&self) -> Result<EngineHealth, FfiError> {
        self.run_blocking(move |engine_ptr| {
            let mut out_json: *mut c_char = ptr::null_mut();
            let mut out_err: *mut c_char = ptr::null_mut();
            // SAFETY: `run_blocking` moves a `CallGuard` into this closure, keeping `engine_ptr` alive.
            let rc = unsafe { bl_engine_health(engine_ptr.as_ptr(), &mut out_json, &mut out_err) };
            check_rc(rc, out_err)?;
            parse_owned_typed(out_json)
        })
        .await
    }

    pub(crate) async fn open_stream(
        &self,
        opts: StreamOpenOpts<'_>,
    ) -> Result<StreamHandle, FfiError> {
        stream::open_stream_on_engine(&self.inner, &self.inner.stream_sem, opts).await
    }

    /// Refuses new FFI calls, waits for in-flight calls and open streams to end, then stops
    /// the engine on a blocking thread.
    ///
    /// Holds no permit while it waits, so a stream holder can still read to its end. Returns
    /// `false` when a call or a stream is still alive after `drain_timeout` (the engine then
    /// stops when the last of them drops the last `Arc<EngineInner>`) or when shutdown was
    /// already asked for.
    pub(crate) async fn shutdown(&self, drain_timeout: Duration) -> bool {
        let inner = self.inner.clone();
        if inner.stopping.swap(true, Ordering::SeqCst) {
            return false;
        }
        // Wake blocked C++ waits before closing semaphores and draining in-flight calls.
        // SAFETY: `inner.ptr` stays valid until `stop_once` runs after `drained()` becomes true.
        unsafe { bl_engine_begin_stop(inner.ptr.as_ptr()) };
        inner.control_sem.close();
        inner.stream_sem.close();
        let drained = tokio::time::timeout(drain_timeout, async {
            while !inner.drained() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        if drained.is_err() {
            return false;
        }
        tokio::task::spawn_blocking(move || inner.stop_once())
            .await
            .is_ok()
    }

    /// Runs `f` on a blocking thread with the engine pointer.
    ///
    /// The closure owns a `CallGuard` (an `Arc<EngineInner>`, counted in `in_flight`) and the
    /// semaphore permit, so a caller dropped mid-call (client gone, `select!`, timeout) neither
    /// frees the engine under the C call nor releases the permit before the call ends.
    async fn run_blocking<F, R>(&self, f: F) -> Result<R, FfiError>
    where
        F: FnOnce(NonNull<BlEngine>) -> Result<R, FfiError> + Send + 'static,
        R: Send + 'static,
    {
        let permit = self
            .inner
            .control_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| FfiError {
                code: BlStatus::Internal,
                message: "FFI semaphore closed".to_string(),
            })?;
        let call = CallGuard::enter(&self.inner)?;
        tokio::task::spawn_blocking(move || {
            let result = f(call.engine().ptr);
            drop(permit);
            drop(call);
            result
        })
        .await
        .map_err(|e| join_err(&e))?
    }
}

#[cfg(target_os = "android")]
pub(crate) fn trim_memory_global(aggressive: bool) -> Result<(), String> {
    // SAFETY: `bl_engine_trim_memory` is thread-safe and returns 0 on success, -1 if no engine is running.
    let rc = unsafe { bl_engine_trim_memory(std::os::raw::c_int::from(aggressive)) };
    if rc == 0 {
        Ok(())
    } else {
        Err("engine not running".to_string())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn make_single_file_torrent(
        name: &str,
        length: usize,
        piece_length: usize,
    ) -> (Vec<u8>, String) {
        let mut pieces = Vec::new();
        let num_pieces = length.div_ceil(piece_length);
        for _ in 0..num_pieces {
            pieces.extend_from_slice(&[0x11u8; 20]);
        }
        let mut info = Vec::new();
        info.push(b'd');
        info.extend_from_slice(format!("6:lengthi{length}e").as_bytes());
        info.extend_from_slice(format!("4:name{}:{name}", name.len()).as_bytes());
        info.extend_from_slice(format!("12:piece lengthi{piece_length}e").as_bytes());
        info.extend_from_slice(format!("6:pieces{}:", pieces.len()).as_bytes());
        info.extend_from_slice(&pieces);
        info.push(b'e');

        let mut root = Vec::new();
        root.push(b'd');
        root.extend_from_slice(b"4:info");
        root.extend_from_slice(&info);
        root.push(b'e');

        // `bl_engine_upload` computes and returns the canonical lowercase infohash.
        let _ = Sha256::digest(&info);
        (root, name.to_string())
    }

    #[tokio::test]
    async fn engine_invalid_config_returns_structured_error() {
        let err = Engine::start_raw_json(Some("{bad json".to_string()))
            .await
            .err()
            .expect("invalid JSON must fail");
        assert_eq!(err.code, BlStatus::Invalid);
    }

    async fn start_test_engine() -> (std::path::PathBuf, Engine) {
        let temp_dir = std::env::temp_dir().join(format!(
            "bitlumen-ffi-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let probe_sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let free_port = probe_sock.local_addr().unwrap().port();
        drop(probe_sock);

        let engine = Engine::start(EngineConfig {
            data: Some(temp_dir.to_string_lossy().into_owned()),
            mem_total_mb: Some(256),
            peer_listen: Some("127.0.0.1".to_string()),
            peer_port: Some(free_port),
            dht: Some(false),
            utp: Some(false),
            utp_fallback: Some(false),
            restore_records: Some(false),
            ..Default::default()
        })
        .await
        .expect("engine start");
        (temp_dir, engine)
    }

    /// Polls `fut` once and drops it, as a client disconnect or a `select!` branch would.
    async fn poll_once_then_drop<F: std::future::Future>(fut: F) -> bool {
        let mut fut = std::pin::pin!(fut);
        std::future::poll_fn(|cx| std::task::Poll::Ready(fut.as_mut().poll(cx).is_ready())).await
    }

    async fn active_readers(engine: &Engine) -> u64 {
        let health = engine.health().await.expect("health");
        health.readers
    }

    #[tokio::test]
    async fn open_stream_dropped_mid_open_closes_its_reader() {
        let (temp_dir, engine) = start_test_engine().await;
        let (torrent_bytes, _) = make_single_file_torrent("drop.mkv", 512 * 1024, 256 * 1024);
        let hash = engine
            .upload(&torrent_bytes, "Drop")
            .await
            .expect("upload")
            .hash;
        let opts = || StreamOpenOpts {
            link_or_hash: &hash,
            file_index: 1,
            first_offset: 0,
            is_range: false,
            wait_ms: 1000,
            cancel: None,
        };

        let held = engine.open_stream(opts()).await.expect("open_stream");
        assert_eq!(active_readers(&engine).await, 1, "an open stream counts");
        drop(held);
        assert_eq!(active_readers(&engine).await, 0);

        let ready = poll_once_then_drop(engine.open_stream(opts())).await;
        assert!(!ready, "the open must still be on its blocking thread");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            active_readers(&engine).await,
            0,
            "a stream opened for a dropped caller must close"
        );

        drop(engine);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    const NO_METADATA_MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";

    #[tokio::test]
    async fn dropped_blocking_call_keeps_engine_alive_until_it_returns() {
        let (temp_dir, engine) = start_test_engine().await;
        let hash = engine
            .add(NO_METADATA_MAGNET, "Wait")
            .await
            .expect("add")
            .hash;
        let weak = Arc::downgrade(&engine.inner);

        let ready = poll_once_then_drop(engine.get(&hash, 1500, None)).await;
        assert!(!ready, "the metadata wait must still be running");
        drop(engine);
        assert!(
            weak.upgrade().is_some(),
            "the blocking call must own the engine while C++ waits"
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while weak.upgrade().is_some() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(weak.upgrade().is_none(), "the engine stops after the call");
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn shutdown_drains_in_flight_calls_then_refuses_new_ones() {
        let (temp_dir, engine) = start_test_engine().await;
        let hash = engine
            .add(NO_METADATA_MAGNET, "Wait")
            .await
            .expect("add")
            .hash;
        let waiting = engine.clone();
        let in_flight = tokio::spawn(async move { waiting.get(&hash, 1000, None).await });
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(engine.shutdown(Duration::from_secs(10)).await);
        tokio::time::timeout(Duration::from_secs(1), in_flight)
            .await
            .expect("shutdown waits for the call")
            .unwrap()
            .expect("the drained call completes");
        assert!(engine.inner.stopped.load(Ordering::Acquire));
        engine
            .list()
            .await
            .expect_err("a stopped engine refuses calls");
        assert!(!engine.shutdown(Duration::from_secs(1)).await);

        drop(engine);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn shutdown_waits_for_open_streams_to_close() {
        let (temp_dir, engine) = start_test_engine().await;
        let (torrent_bytes, _) = make_single_file_torrent("held.mkv", 512 * 1024, 256 * 1024);
        let hash = engine
            .upload(&torrent_bytes, "Held")
            .await
            .expect("upload")
            .hash;
        let open = || {
            engine.open_stream(StreamOpenOpts {
                link_or_hash: &hash,
                file_index: 1,
                first_offset: 0,
                is_range: false,
                wait_ms: 1000,
                cancel: None,
            })
        };
        let held = open().await.expect("open_stream");
        assert!(!engine.shutdown(Duration::from_millis(300)).await);
        assert!(
            !engine.inner.stopped.load(Ordering::Acquire),
            "an open stream defers the stop"
        );
        let weak = Arc::downgrade(&engine.inner);
        drop(engine);
        assert!(weak.upgrade().is_some(), "the stream owns the engine");
        drop(held);
        assert!(weak.upgrade().is_none(), "the last stream stops the engine");
        let _ = std::fs::remove_dir_all(&temp_dir);

        let (temp_dir, engine) = start_test_engine().await;
        let hash = engine
            .upload(&torrent_bytes, "Held")
            .await
            .expect("upload")
            .hash;
        let held = engine
            .open_stream(StreamOpenOpts {
                link_or_hash: &hash,
                file_index: 1,
                first_offset: 0,
                is_range: false,
                wait_ms: 1000,
                cancel: None,
            })
            .await
            .expect("open_stream");
        let closer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(held);
        });
        assert!(engine.shutdown(Duration::from_secs(5)).await);
        tokio::time::timeout(Duration::from_secs(1), closer)
            .await
            .expect("shutdown waits for the stream")
            .unwrap();
        assert!(engine.inner.stopped.load(Ordering::Acquire));
        drop(engine);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn shutdown_does_not_block_a_stream_holder_that_reads_before_closing() {
        let (temp_dir, engine) = start_test_engine().await;
        let (torrent_bytes, _) = make_single_file_torrent("read.mkv", 512 * 1024, 256 * 1024);
        let hash = engine
            .upload(&torrent_bytes, "Read")
            .await
            .expect("upload")
            .hash;
        let stream = engine
            .open_stream(StreamOpenOpts {
                link_or_hash: &hash,
                file_index: 1,
                first_offset: 0,
                is_range: false,
                wait_ms: 1000,
                cancel: None,
            })
            .await
            .expect("open_stream");
        // Like prewarm: the holder reads once more, then lets the stream go.
        let holder = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let cancelled = CancelFlag::new();
            cancelled.cancel();
            let _ = stream.read_at(0, 1, cancelled).await;
        });
        let stopper = engine.clone();
        let shutdown = tokio::spawn(async move { stopper.shutdown(Duration::from_secs(4)).await });
        // `bl_engine_stop` itself may take seconds; what must be quick is the drain.
        let t0 = std::time::Instant::now();
        while !(engine.inner.stopping.load(Ordering::SeqCst) && engine.inner.drained()) {
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "the holder kept the engine from draining"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        holder.await.unwrap();
        assert!(shutdown.await.unwrap(), "the drain finished in time");
        assert!(engine.inner.stopped.load(Ordering::Acquire));
        drop(engine);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn engine_lifecycle_upload_stream_and_cancel_on_drop() {
        let (temp_dir, engine) = start_test_engine().await;

        let health = engine.health().await.expect("health");
        assert!(health.ok);

        let (torrent_bytes, _) = make_single_file_torrent("sample.mkv", 512 * 1024, 256 * 1024);
        let uploaded = engine
            .upload(&torrent_bytes, "Sample Title")
            .await
            .expect("upload");
        let hash = uploaded.hash;
        assert_eq!(hash.len(), 40);

        let listed = engine.list().await.expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].hash, hash);

        let fetched = engine.get(&hash, 1000, None).await.expect("get");
        assert_eq!(fetched.hash, hash);

        let exported = engine.export_torrent(&hash).await.expect("export_torrent");
        assert!(!exported.is_empty());
        let peers = engine.export_peers(&hash).await.expect("export_peers");
        assert!(peers.is_empty());
        engine
            .connect_peers(
                &hash,
                &[crate::types::PeerEndpoint {
                    ip: "127.0.0.1".to_string(),
                    port: 6889,
                }],
            )
            .await
            .expect("connect_peers");
        engine
            .set_torrent_max_connections(&hash, 15)
            .await
            .expect("set_torrent_max_connections");
        engine
            .update_limits(&EngineLimitsPatch {
                mem_per_torrent_mb: Some(64),
                readahead_mb: Some(16),
                upload_kbit: Some(4000),
                conns_per_torrent: Some(50),
                connections: Some(200),
                idle_min: Some(5),
                ..Default::default()
            })
            .await
            .expect("update_limits");

        let stream = engine
            .open_stream(StreamOpenOpts {
                link_or_hash: &hash,
                file_index: 1,
                first_offset: 0,
                is_range: false,
                wait_ms: 1000,
                cancel: None,
            })
            .await
            .expect("open_stream");
        assert_eq!(stream.file_size(), 512 * 1024);
        assert_eq!(stream.file_path(), "sample.mkv");

        let guard = CancelOnDrop::new(CancelFlag::new());
        let cancel_clone = guard.flag().clone();
        let stream_clone = stream.clone();
        let reader_task =
            tokio::spawn(async move { stream_clone.read_at(0, 64 * 1024, cancel_clone).await });

        tokio::time::sleep(Duration::from_millis(120)).await;
        let t0 = std::time::Instant::now();
        drop(guard);

        let read_res = reader_task.await.unwrap();
        let elapsed = t0.elapsed();
        let read_err = read_res.expect_err("dead torrent read must cancel on drop");
        assert_eq!(read_err.code, BlStatus::Cancelled);
        assert!(elapsed < Duration::from_secs(2), "cancel took {elapsed:?}");

        drop(stream);
        engine.remove(&hash).await.expect("remove");
        assert!(engine.list().await.expect("list after remove").is_empty());
        drop(engine);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn payload_bytes_and_trim_modes_work() {
        let (temp_dir, engine) = start_test_engine().await;
        assert!(payload_bytes() >= 0);
        engine
            .trim_memory(TrimMode::HeapOnly)
            .await
            .expect("heap-only trim");
        engine
            .trim_memory(TrimMode::EvictToLimit)
            .await
            .expect("evict-to-limit trim");
        engine
            .update_limits(&EngineLimitsPatch {
                mem_total_mb: Some(32),
                mem_per_torrent_mb: Some(16),
                readahead_mb: Some(8),
                ..Default::default()
            })
            .await
            .expect("32/16/8 update_limits");
        drop(engine);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn ephemeral_engine_refuses_add_back_and_skips_records_dir() {
        let temp_dir = std::env::temp_dir().join(format!(
            "bitlumen-ffi-ephemeral-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let probe_sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let free_port = probe_sock.local_addr().unwrap().port();
        drop(probe_sock);

        let engine = Engine::start(EngineConfig {
            data: Some(temp_dir.to_string_lossy().into_owned()),
            mem_total_mb: Some(64),
            peer_listen: Some("127.0.0.1".to_string()),
            peer_port: Some(free_port),
            dht: Some(false),
            utp: Some(false),
            utp_fallback: Some(false),
            persist_records: Some(false),
            disable_idle_drop: Some(true),
            restore_records: Some(false),
            ..Default::default()
        })
        .await
        .expect("ephemeral engine start");

        let (torrent_bytes, _) = make_single_file_torrent("ephemeral.mkv", 512 * 1024, 256 * 1024);
        let hash = engine
            .upload(&torrent_bytes, "Ephemeral")
            .await
            .expect("upload")
            .hash;
        assert!(
            !temp_dir.join("torrents").exists(),
            "persist_records=false must not create torrents directory"
        );
        engine.remove(&hash).await.expect("remove");

        let err = engine
            .open_stream(StreamOpenOpts {
                link_or_hash: "0123456789abcdef0123456789abcdef01234567",
                file_index: 1,
                first_offset: 0,
                is_range: false,
                wait_ms: 100,
                cancel: None,
            })
            .await
            .err()
            .expect("unheld hash must fail in ephemeral mode");
        assert_eq!(err.code, BlStatus::NotFound);

        drop(engine);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
