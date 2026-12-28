use std::os::raw::c_char;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use tokio::sync::{Mutex, Semaphore};

use super::sys::{
    bl_engine_close_stream, bl_engine_open_stream, bl_engine_read_stream, bl_string_free, check_rc,
    join_err, take_owned_string, to_cstr, BlStatus, BlStream, FfiError,
};
use super::{CallGuard, EngineInner};

#[derive(Clone, Default)]
pub(crate) struct CancelFlag(Arc<AtomicU8>);

impl CancelFlag {
    pub(crate) fn new() -> Self {
        Self(Arc::new(AtomicU8::new(0)))
    }

    pub(crate) fn cancel(&self) {
        self.0.store(1, Ordering::Relaxed);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed) != 0
    }

    pub(super) fn as_ptr(&self) -> *const u8 {
        self.0.as_ptr() as *const u8
    }
}

/// Drops client cancellation state when an Axum stream body or wait future is dropped.
pub(crate) struct CancelOnDrop(CancelFlag);

impl CancelOnDrop {
    pub(crate) fn new(flag: CancelFlag) -> Self {
        Self(flag)
    }

    pub(crate) fn flag(&self) -> &CancelFlag {
        &self.0
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Parameters for opening a torrent file stream in C++.
#[derive(Clone)]
pub(crate) struct StreamOpenOpts<'a> {
    pub(crate) link_or_hash: &'a str,
    pub(crate) file_index: i64,
    pub(crate) first_offset: i64,
    pub(crate) is_range: bool,
    pub(crate) wait_ms: i64,
    pub(crate) cancel: Option<CancelFlag>,
}

struct StreamInner {
    ptr: NonNull<BlStream>,
    file_size: i64,
    file_path: String,
    read_mu: Arc<Mutex<()>>,
    sem: Arc<Semaphore>,
    engine: Arc<EngineInner>,
}

// SAFETY: `BlStream` wraps a thread-safe `std::shared_ptr<Reader>`; `engine` keeps `EngineInner`
// alive and counts this stream in `open_streams`, so the engine stops only after it closes.
unsafe impl Send for StreamInner {}
// SAFETY: Concurrent stream reads synchronize through C++ reader locking and `StreamInner` refcounting.
unsafe impl Sync for StreamInner {}

impl Drop for StreamInner {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was returned by `bl_engine_open_stream` and closes once on final Arc drop.
        unsafe { bl_engine_close_stream(self.ptr.as_ptr()) };
        self.engine.open_streams.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub(crate) struct StreamHandle {
    inner: Arc<StreamInner>,
}

impl StreamHandle {
    pub(crate) fn file_size(&self) -> i64 {
        self.inner.file_size
    }

    pub(crate) fn file_path(&self) -> &str {
        &self.inner.file_path
    }

    pub(crate) async fn read_at(
        &self,
        offset: i64,
        len: usize,
        cancel: CancelFlag,
    ) -> Result<Vec<u8>, FfiError> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let len = len.min(1 << 20);
        let read_guard = self.inner.read_mu.clone().lock_owned().await;
        let permit = self
            .inner
            .sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| FfiError {
                code: BlStatus::Internal,
                message: "FFI semaphore closed".to_string(),
            })?;
        let call = CallGuard::enter(&self.inner.engine)?;
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            // The lock, permit, and call guard end with the C read, not with a caller dropped first.
            let _read_guard = read_guard;
            let _permit = permit;
            let _call = call;
            let mut buf = vec![0u8; len];
            let mut out_read: usize = 0;
            let mut out_err: *mut c_char = ptr::null_mut();
            // SAFETY: `inner.ptr`, `buf`, and `cancel` stay alive for the entire blocking read.
            let rc = unsafe {
                bl_engine_read_stream(
                    inner.ptr.as_ptr(),
                    offset,
                    buf.as_mut_ptr(),
                    buf.len(),
                    cancel.as_ptr(),
                    &mut out_read,
                    &mut out_err,
                )
            };
            check_rc(rc, out_err)?;
            buf.truncate(out_read.min(buf.len()));
            Ok(buf)
        })
        .await
        .map_err(|e| join_err(&e))?
    }
}

pub(super) async fn open_stream_on_engine(
    engine: &Arc<EngineInner>,
    sem: &Arc<Semaphore>,
    opts: StreamOpenOpts<'_>,
) -> Result<StreamHandle, FfiError> {
    let c_link = to_cstr(opts.link_or_hash, "link_or_hash")?;
    let permit = sem.clone().acquire_owned().await.map_err(|_| FfiError {
        code: BlStatus::Internal,
        message: "FFI semaphore closed".to_string(),
    })?;
    let call = CallGuard::enter(engine)?;
    let sem = sem.clone();
    let file_index = opts.file_index;
    let first_offset = opts.first_offset;
    let is_range = i32::from(opts.is_range);
    let wait_ms = opts.wait_ms;
    let cancel = opts.cancel;
    // The owning `StreamHandle` is built on the blocking thread: when the caller is dropped
    // before this task ends, the handle is dropped with the task's output and the stream closes.
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let engine = call.engine().clone();
        let mut out_stream: *mut BlStream = ptr::null_mut();
        let mut out_size: i64 = 0;
        let mut out_path: *mut c_char = ptr::null_mut();
        let mut out_err: *mut c_char = ptr::null_mut();
        let cancel_ptr = cancel.as_ref().map_or(ptr::null(), CancelFlag::as_ptr);
        // SAFETY: `call` (moved into this closure) keeps the engine alive and counted; `c_link` and
        // `cancel` are owned by the closure and outlive the call.
        let rc = unsafe {
            bl_engine_open_stream(
                engine.ptr.as_ptr(),
                c_link.as_ptr(),
                file_index,
                first_offset,
                is_range,
                wait_ms,
                cancel_ptr,
                &mut out_stream,
                &mut out_size,
                &mut out_path,
                &mut out_err,
            )
        };
        if let Err(e) = check_rc(rc, out_err) {
            if !out_path.is_null() {
                // SAFETY: Allocated by C++ FFI via malloc.
                unsafe { bl_string_free(out_path) };
            }
            return Err(e);
        }
        let ptr = NonNull::new(out_stream);
        let file_path = take_owned_string(out_path).unwrap_or_default();
        let ptr = ptr.ok_or_else(|| FfiError {
            code: BlStatus::Internal,
            message: "bl_engine_open_stream returned null stream".to_string(),
        })?;
        engine.open_streams.fetch_add(1, Ordering::SeqCst);
        Ok(StreamHandle {
            inner: Arc::new(StreamInner {
                ptr,
                file_size: out_size,
                file_path,
                read_mu: Arc::new(Mutex::new(())),
                sem,
                engine,
            }),
        })
    })
    .await
    .map_err(|e| join_err(&e))?
}
