use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::StatusCode;

use super::session::{wait_until_artifact_ready, ArtifactWait, HlsConfig, RemuxSession};
use super::store::ArtifactTarget;
use super::worker::{kill_worker_process, spawn_fmp4_worker, SpawnWorkerReq};
use super::HlsError;

const WORKER_REUSE_AHEAD_SEGS: i64 = 6;
const INIT_COALESCE_WAIT: Duration = Duration::from_millis(80);

pub struct FfmpegBins<'a> {
    pub ffmpeg_bin: &'a Path,
    pub ffmpeg_dir: Option<&'a Path>,
}

pub struct SegmentReadyReq<'a> {
    pub session: &'a Arc<RemuxSession>,
    pub bins: FfmpegBins<'a>,
    pub cfg: &'a HlsConfig,
    pub seg_num: usize,
}

pub async fn ensure_init_ready(
    session: &Arc<RemuxSession>,
    bins: FfmpegBins<'_>,
    cfg: &HlsConfig,
) -> Result<Bytes, HlsError> {
    if let Some(bytes) = session.store.get_init() {
        return Ok(bytes);
    }
    if session.active_generation.load(Ordering::Acquire) == 0 {
        let mut rx = session.notify_tx.subscribe();
        let deadline = tokio::time::Instant::now() + INIT_COALESCE_WAIT;
        while session.active_generation.load(Ordering::Acquire) == 0
            && !session.shutdown.load(Ordering::Acquire)
        {
            let Some(rem) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
                break;
            };
            if rem.is_zero() || tokio::time::timeout(rem, rx.changed()).await.is_err() {
                break;
            }
        }
        if session
            .active_generation
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let start_seg = session.playhead_seg.load(Ordering::Acquire).max(0) as usize;
            if let Err(err) = spawn_and_install_worker(session, &bins, start_seg, 1).await {
                let _ = session.active_generation.compare_exchange(
                    1,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                return Err(err);
            }
            session.notify_progress();
        }
    }
    wait_until_artifact_ready(ArtifactWait {
        session,
        target: ArtifactTarget::Init,
        target_gen: None,
        fail_prefix: "HLS remux failed before init segment",
        wait_timeout: cfg.first_segment_wait,
    })
    .await
}

pub async fn ensure_segment_ready(
    req: SegmentReadyReq<'_>,
    on_seek: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<Bytes, HlsError> {
    req.session
        .playhead_seg
        .store(req.seg_num as i64, Ordering::Release);
    if let Some(bytes) = req.session.store.get_segment(req.seg_num) {
        return Ok(bytes);
    }

    let target_gen =
        ensure_worker_for_segment(req.session, &req.bins, req.seg_num, on_seek).await?;
    wait_until_artifact_ready(ArtifactWait {
        session: req.session,
        target: ArtifactTarget::Segment(req.seg_num),
        target_gen: Some(target_gen),
        fail_prefix: &format!("HLS remux failed to produce seg-{:05}.m4s", req.seg_num),
        wait_timeout: req.cfg.segment_wait,
    })
    .await
}

async fn spawn_and_install_worker(
    session: &Arc<RemuxSession>,
    bins: &FfmpegBins<'_>,
    start_seg: usize,
    target_gen: u64,
) -> Result<bool, HlsError> {
    let fresh = spawn_fmp4_worker(SpawnWorkerReq {
        ffmpeg_bin: bins.ffmpeg_bin,
        ffmpeg_dir: bins.ffmpeg_dir,
        session,
        start_seg,
        generation: target_gen,
    })
    .await?;
    let mut guard = session.worker_mu.lock().await;
    if session.active_generation.load(Ordering::Acquire) == target_gen
        && !session.shutdown.load(Ordering::Acquire)
    {
        *guard = Some(fresh);
        Ok(true)
    } else {
        drop(guard);
        kill_worker_process(&fresh.child).await;
        Ok(false)
    }
}

async fn ensure_worker_for_segment(
    session: &Arc<RemuxSession>,
    bins: &FfmpegBins<'_>,
    seg_num: usize,
    on_seek: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<u64, HlsError> {
    let (target_gen, old_worker) = {
        let mut guard = session.worker_mu.lock().await;
        if session.store.has_segment(seg_num) {
            return Ok(session.active_generation.load(Ordering::Acquire));
        }
        let reuse_gen = guard.as_ref().and_then(|w| {
            let (cur, exited, _) = w.snapshot();
            let pos = cur.max((w.start_seg as i64) - 1);
            let in_range =
                (seg_num as i64) > pos && (seg_num as i64) <= pos + WORKER_REUSE_AHEAD_SEGS;
            (!exited && in_range).then_some(w.generation)
        });
        if let Some(gen) = reuse_gen {
            return Ok(gen);
        }
        let next_gen = session.active_generation.fetch_add(1, Ordering::AcqRel) + 1;
        (next_gen, guard.take())
    };

    if let Some(old) = old_worker {
        kill_worker_process(&old.child).await;
    }
    if seg_num > 0 {
        if let Some(cb) = on_seek {
            cb();
        }
    }
    session.notify_progress();
    if session.active_generation.load(Ordering::Acquire) != target_gen
        || session.shutdown.load(Ordering::Acquire)
    {
        return Err(HlsError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "HLS request superseded by seek",
        ));
    }

    if spawn_and_install_worker(session, bins, seg_num, target_gen).await? {
        Ok(target_gen)
    } else {
        Err(HlsError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "HLS request superseded by seek",
        ))
    }
}
