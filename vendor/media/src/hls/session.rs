use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::StatusCode;
use tokio::process::Child;
use tokio::sync::{watch, Mutex};

use crate::keyframes::SegmentPlan;

use super::store::{ArtifactTarget, SegmentStore};
use super::HlsError;

pub const MAX_ACTIVE_HLS_SESSIONS: usize = 8;
pub const TARGET_PACE_AHEAD_SEC: f64 = 48.0;
pub(super) const MAX_CACHED_PLANS: usize = 256;

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(180);
const DEFAULT_REAPER_INTERVAL: Duration = Duration::from_secs(15);
const DEFAULT_FIRST_SEGMENT_WAIT: Duration = Duration::from_secs(15);
const DEFAULT_SEGMENT_WAIT: Duration = Duration::from_secs(25);
const DEFAULT_KEEP_SEGMENTS_BEHIND: i64 = 8;

#[derive(Debug, Clone)]
pub struct HlsConfig {
    pub idle_timeout: Duration,
    pub reaper_interval: Duration,
    pub first_segment_wait: Duration,
    pub segment_wait: Duration,
    pub keep_segments_behind: i64,
}

impl Default for HlsConfig {
    fn default() -> Self {
        Self {
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            reaper_interval: DEFAULT_REAPER_INTERVAL,
            first_segment_wait: DEFAULT_FIRST_SEGMENT_WAIT,
            segment_wait: DEFAULT_SEGMENT_WAIT,
            keep_segments_behind: DEFAULT_KEEP_SEGMENTS_BEHIND,
        }
    }
}

pub struct WorkerStatus {
    pub cursor_seg: i64,
    pub exited: bool,
    pub succeeded: bool,
    pub stderr_tail: String,
}

impl WorkerStatus {
    pub fn new(start_seg: usize) -> Self {
        Self {
            cursor_seg: (start_seg as i64) - 1,
            exited: false,
            succeeded: false,
            stderr_tail: String::new(),
        }
    }
}

pub struct Fmp4Worker {
    pub generation: u64,
    pub start_seg: usize,
    pub status: Arc<StdMutex<WorkerStatus>>,
    pub child: Arc<Mutex<Option<Child>>>,
}

impl Fmp4Worker {
    pub fn snapshot(&self) -> (i64, bool, bool) {
        self.status
            .lock()
            .map(|s| (s.cursor_seg, s.exited, s.succeeded))
            .unwrap_or((-1, true, false))
    }

    pub fn stderr_summary(&self) -> String {
        self.status
            .lock()
            .map(|s| s.stderr_tail.trim().to_string())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamKind {
    #[default]
    Muxed,
    VideoOnly,
    AudioOnly,
}

#[derive(Debug, Clone)]
pub struct RemuxInputSpec {
    pub id: String,
    pub source: String,
    pub stream_kind: StreamKind,
    pub audio_ordinal: i32,
    pub has_audio: bool,
    pub is_hevc: bool,
    pub copy_audio: bool,
    pub linear_container: bool,
    pub headered_container: bool,
    pub has_cached_probe: bool,
    pub start_time_sec: f64,
}

pub struct RemuxSessionOpts {
    pub input: RemuxInputSpec,
    pub group_key: Option<String>,
    pub pace_ahead_segs: i64,
    pub keep_segments_behind: i64,
    pub plan: Arc<SegmentPlan>,
    pub initial_seg: usize,
    pub initial_generation: u64,
    pub on_drop: Option<Arc<dyn Fn() + Send + Sync>>,
}

pub struct RemuxSession {
    pub input: RemuxInputSpec,
    pub group_key: Option<String>,
    pub pace_ahead_segs: i64,
    pub keep_segments_behind: i64,
    pub store: SegmentStore,
    pub plan: Arc<SegmentPlan>,
    pub last_access: StdMutex<Instant>,
    pub playhead_seg: Arc<AtomicI64>,
    pub frag_seq: Arc<AtomicU32>,
    pub notify_tx: watch::Sender<u64>,
    pub worker_mu: Arc<Mutex<Option<Fmp4Worker>>>,
    pub active_generation: Arc<AtomicU64>,
    pub shutdown: Arc<AtomicBool>,
    on_drop: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Drop for RemuxSession {
    fn drop(&mut self) {
        if let Some(cb) = &self.on_drop {
            cb();
        }
    }
}

impl RemuxSession {
    pub fn new(opts: RemuxSessionOpts) -> Arc<Self> {
        let (notify_tx, _) = watch::channel(0u64);
        Arc::new(Self {
            input: opts.input,
            group_key: opts.group_key,
            pace_ahead_segs: opts.pace_ahead_segs,
            keep_segments_behind: opts.keep_segments_behind,
            store: SegmentStore::new(),
            plan: opts.plan,
            last_access: StdMutex::new(Instant::now()),
            playhead_seg: Arc::new(AtomicI64::new(opts.initial_seg as i64)),
            frag_seq: Arc::new(AtomicU32::new(1)),
            notify_tx,
            worker_mu: Arc::new(Mutex::new(None)),
            active_generation: Arc::new(AtomicU64::new(opts.initial_generation)),
            shutdown: Arc::new(AtomicBool::new(false)),
            on_drop: opts.on_drop,
        })
    }

    pub fn touch(&self) {
        if let Ok(mut guard) = self.last_access.lock() {
            *guard = Instant::now();
        }
    }

    pub fn idle_elapsed(&self) -> Duration {
        self.last_access
            .lock()
            .map(|t| t.elapsed())
            .unwrap_or(Duration::ZERO)
    }

    pub fn notify_progress(&self) {
        self.notify_tx.send_modify(|n| *n = n.wrapping_add(1));
    }

    pub async fn is_early_worker_failure(&self) -> bool {
        if self.store.has_init() {
            return false;
        }
        let guard = self.worker_mu.lock().await;
        guard.as_ref().is_some_and(|w| {
            let (_, exited, succeeded) = w.snapshot();
            exited && !succeeded
        })
    }
}

pub type SessionStartSender =
    watch::Sender<Option<Result<Arc<RemuxSession>, (StatusCode, String)>>>;
pub type SessionStartReceiver =
    watch::Receiver<Option<Result<Arc<RemuxSession>, (StatusCode, String)>>>;

pub struct StartingSessionGuard {
    pub key: String,
    pub starting: Arc<StdMutex<HashMap<String, SessionStartReceiver>>>,
    pub tx: SessionStartSender,
    pub completed: bool,
}

impl StartingSessionGuard {
    pub fn complete(mut self, res: Result<Arc<RemuxSession>, (StatusCode, String)>) {
        let _ = self.tx.send(Some(res));
        self.completed = true;
    }
}

impl Drop for StartingSessionGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.starting.lock() {
            map.remove(&self.key);
        }
        if !self.completed {
            let _ = self.tx.send(Some(Err((
                StatusCode::BAD_GATEWAY,
                "HLS session startup aborted".to_string(),
            ))));
        }
    }
}

pub struct ArtifactWait<'a> {
    pub session: &'a Arc<RemuxSession>,
    pub target: ArtifactTarget,
    pub target_gen: Option<u64>,
    pub fail_prefix: &'a str,
    pub wait_timeout: Duration,
}

pub async fn wait_until_artifact_ready(req: ArtifactWait<'_>) -> Result<Bytes, HlsError> {
    let mut rx = req.session.notify_tx.subscribe();
    let deadline = tokio::time::Instant::now() + req.wait_timeout;

    loop {
        if let Some(bytes) = req.session.store.get_artifact(req.target) {
            return Ok(bytes);
        }
        if req.session.shutdown.load(Ordering::Acquire) {
            return Err(HlsError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "HLS session stopped",
            ));
        }
        if let Some(expected_gen) = req.target_gen {
            if req.session.active_generation.load(Ordering::Acquire) != expected_gen {
                if let Some(bytes) = req.session.store.get_artifact(req.target) {
                    return Ok(bytes);
                }
                return Err(HlsError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "HLS request superseded by seek",
                ));
            }
        }
        match check_worker_exited(req.session, req.target, req.target_gen, req.fail_prefix).await {
            WorkerExitOutcome::Ready(bytes) => return Ok(bytes),
            WorkerExitOutcome::Failed(err) => return Err(err),
            WorkerExitOutcome::Running => {}
        }

        let now = tokio::time::Instant::now();
        if now >= deadline {
            let guard = req.session.worker_mu.lock().await;
            let detail = guard
                .as_ref()
                .map_or_else(String::new, Fmp4Worker::stderr_summary);
            let suffix = if detail.is_empty() {
                "timeout"
            } else {
                detail.as_str()
            };
            return Err(HlsError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("{}: still buffering ({suffix})", req.fail_prefix),
            ));
        }
        let _ = tokio::time::timeout(deadline - now, rx.changed()).await;
    }
}

enum WorkerExitOutcome {
    Ready(Bytes),
    Running,
    Failed(HlsError),
}

async fn check_worker_exited(
    session: &Arc<RemuxSession>,
    target: ArtifactTarget,
    target_gen: Option<u64>,
    fail_prefix: &str,
) -> WorkerExitOutcome {
    let guard = session.worker_mu.lock().await;
    let Some(w) = guard.as_ref() else {
        return WorkerExitOutcome::Running;
    };
    let matches_gen = target_gen.is_none_or(|g| w.generation == g);
    if !matches_gen || !w.snapshot().1 {
        return WorkerExitOutcome::Running;
    }
    if let Some(bytes) = session.store.get_artifact(target) {
        return WorkerExitOutcome::Ready(bytes);
    }
    let detail = w.stderr_summary();
    let msg = if detail.is_empty() {
        fail_prefix.to_string()
    } else {
        format!("{fail_prefix}: {detail}")
    };
    WorkerExitOutcome::Failed(HlsError::new(StatusCode::BAD_GATEWAY, msg))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(super) mod tests {
    use super::*;
    use crate::keyframes::build_uniform_plan;

    pub(in crate::hls) fn dummy_session(worker: Option<Fmp4Worker>) -> Arc<RemuxSession> {
        let sess = RemuxSession::new(RemuxSessionOpts {
            input: RemuxInputSpec {
                id: "test-media".to_string(),
                source: "/tmp/sample.mkv".to_string(),
                stream_kind: StreamKind::Muxed,
                audio_ordinal: 0,
                has_audio: true,
                is_hevc: false,
                copy_audio: false,
                linear_container: true,
                headered_container: true,
                has_cached_probe: true,
                start_time_sec: 0.0,
            },
            group_key: None,
            pace_ahead_segs: 12,
            keep_segments_behind: 8,
            plan: Arc::new(build_uniform_plan(60.0).unwrap()),
            initial_seg: 0,
            initial_generation: 1,
            on_drop: None,
        });
        if let Some(w) = worker {
            *sess.worker_mu.try_lock().unwrap() = Some(w);
        }
        sess
    }
}
