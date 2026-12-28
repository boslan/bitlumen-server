use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::io::BufReader;
use tokio::process::{Child, ChildStdout};
use tokio::sync::Mutex;

use crate::fmp4::{
    build_empty_fmp4_fragment, parse_moof_track_timing, parse_track_meta,
    patch_moof_sequence_number, read_next_mp4_box,
};
use crate::keyframes::SegmentPlan;

use super::session::{RemuxSession, StreamKind, WorkerStatus};
use super::store::{WindowBounds, PACE_AHEAD_BYTE_CAP};
use super::worker::kill_worker_process;

const MAX_SEGMENT_BUF_BYTES: usize = 96 * 1024 * 1024;
const FINAL_SEG_OVERRUN_SEC: f64 = 2.0;
const CHILD_EXIT_WAIT: Duration = Duration::from_secs(30);

pub(super) struct SlicerCtx {
    pub(super) session: Arc<RemuxSession>,
    pub(super) child_arc: Arc<Mutex<Option<Child>>>,
    pub(super) start_seg: usize,
    pub(super) generation: u64,
    pub(super) status: Arc<StdMutex<WorkerStatus>>,
}

struct SlicerState {
    ctx: SlicerCtx,
    init_buf: Vec<u8>,
    init_written: bool,
    track_handler: [u8; 4],
    track_id: u32,
    timescale: u32,
    seg_start: f64,
    pending_moof: Option<Vec<u8>>,
    committed_any: bool,
    warmup_frag: Option<Vec<u8>>,
    cur_seg: Option<usize>,
    cur_buf: Vec<u8>,
    last_committed_seg: Option<usize>,
    last_pts_sec: f64,
    overran_plan: bool,
}

impl SlicerState {
    fn new(ctx: SlicerCtx) -> Self {
        let seg_start = ctx
            .session
            .plan
            .segments
            .get(ctx.start_seg)
            .map_or(0.0, |s| s.start_sec);
        let is_audio = ctx.session.input.stream_kind == StreamKind::AudioOnly;
        Self {
            ctx,
            init_buf: Vec::new(),
            init_written: false,
            track_handler: if is_audio { *b"soun" } else { *b"vide" },
            track_id: 1,
            timescale: if is_audio { 48_000 } else { 16_000 },
            seg_start,
            pending_moof: None,
            committed_any: false,
            warmup_frag: None,
            cur_seg: None,
            cur_buf: Vec::new(),
            last_committed_seg: None,
            last_pts_sec: seg_start,
            overran_plan: false,
        }
    }

    async fn wait_pace(&self, target_seg: usize) -> bool {
        let (sess, gen, start) = (&self.ctx.session, self.ctx.generation, self.ctx.start_seg);
        wait_pace_window(sess, gen, start, target_seg).await
    }

    fn is_superseded(&self) -> bool {
        self.ctx.session.active_generation.load(Ordering::Acquire) != self.ctx.generation
            || self.ctx.session.shutdown.load(Ordering::Acquire)
    }

    fn commit_segment(&mut self, seg_idx: usize, buf: Vec<u8>) {
        let playhead = self.ctx.session.playhead_seg.load(Ordering::Acquire);
        self.ctx.session.store.put_segment(
            seg_idx,
            Bytes::from(buf),
            WindowBounds {
                playhead,
                keep_behind: self.ctx.session.keep_segments_behind,
            },
        );
        update_cursor_seg(&self.ctx.status, seg_idx);
        self.ctx.session.notify_progress();
    }

    fn write_empty_gap(&mut self, from_idx: usize, to_idx: usize) {
        for empty_idx in from_idx..to_idx {
            let seq_e = self.ctx.session.frag_seq.fetch_add(1, Ordering::Relaxed);
            let empty_bytes = build_empty_fmp4_fragment(seq_e);
            self.commit_segment(empty_idx, empty_bytes);
            self.last_committed_seg = Some(empty_idx);
        }
    }

    fn handle_moov(&mut self, box_bytes: &[u8]) {
        if let Some((tid, ts)) = parse_track_meta(box_bytes, &self.track_handler) {
            self.track_id = tid;
            if ts > 0 {
                self.timescale = ts;
            }
        }
        if self.init_written {
            return;
        }
        self.init_buf.extend_from_slice(box_bytes);
        let init_bytes = Bytes::from(std::mem::take(&mut self.init_buf));
        self.ctx.session.store.set_init_if_empty(init_bytes);
        self.init_written = true;
        self.ctx.session.notify_progress();
    }

    async fn handle_mdat(&mut self, mut box_bytes: Vec<u8>) -> bool {
        let Some(mut moof_bytes) = self.pending_moof.take() else {
            return true;
        };
        let timing = parse_moof_track_timing(&moof_bytes, self.track_id);
        let timescale = f64::from(self.timescale.max(1));
        if let Some(t) = timing {
            let raw_sec = (t.tfdt_ticks as f64) / timescale;
            self.last_pts_sec = (raw_sec - self.ctx.session.input.start_time_sec).max(0.0);
        }
        let seq = self.ctx.session.frag_seq.fetch_add(1, Ordering::Relaxed);
        patch_moof_sequence_number(&mut moof_bytes, seq);

        let mut frag = Vec::with_capacity(moof_bytes.len() + box_bytes.len());
        frag.extend_from_slice(&moof_bytes);
        frag.append(&mut box_bytes);

        let pts_sec = self.last_pts_sec;
        let end_pts_sec = timing
            .filter(|t| t.duration_ticks > 0)
            .map(|t| pts_sec + (t.duration_ticks as f64) / timescale);
        let (lead_tol, lag_tol) = if self.ctx.session.input.stream_kind == StreamKind::AudioOnly {
            (0.15, 0.20)
        } else {
            (0.20, 0.35)
        };
        if self.ctx.start_seg > 0 && !self.committed_any && pts_sec < self.seg_start - lead_tol {
            self.warmup_frag = Some(frag);
            return true;
        }
        if let Some(w_frag) = self.warmup_frag.take() {
            if pts_sec > self.seg_start + lag_tol {
                self.cur_seg = Some(self.ctx.start_seg);
                self.cur_buf.extend_from_slice(&w_frag);
            }
        }

        let target_seg = self
            .ctx
            .session
            .plan
            .segment_for_pts(pts_sec)
            .max(self.ctx.start_seg)
            .min(self.ctx.session.plan.segments.len().saturating_sub(1));

        if !self.append_fragment_to_segment(target_seg, &frag).await {
            return false;
        }
        self.flush_if_segment_completed(end_pts_sec).await
    }

    async fn append_fragment_to_segment(&mut self, target_seg: usize, frag: &[u8]) -> bool {
        match self.cur_seg {
            None => {
                self.write_empty_gap(self.ctx.start_seg, target_seg);
                self.cur_seg = Some(target_seg);
            }
            Some(cs) if target_seg <= cs => {}
            Some(cs) => {
                let buf = std::mem::take(&mut self.cur_buf);
                let empty_from = if !buf.is_empty() {
                    self.commit_segment(cs, buf);
                    self.last_committed_seg = Some(cs);
                    cs + 1
                } else if self.last_committed_seg != Some(cs) {
                    cs
                } else {
                    cs + 1
                };
                self.write_empty_gap(empty_from, target_seg);
                self.cur_seg = Some(target_seg);
                if !self.wait_pace(target_seg).await {
                    return false;
                }
            }
        }
        self.cur_buf.extend_from_slice(frag);
        self.committed_any = true;
        true
    }

    async fn flush_if_segment_completed(&mut self, end_pts_sec: Option<f64>) -> bool {
        let Some(cs) = self.cur_seg else {
            return true;
        };
        if self.cur_buf.is_empty() {
            return true;
        };
        let plan = &self.ctx.session.plan;
        let overrun = is_final_segment_overrun(plan, cs, end_pts_sec, self.cur_buf.len());
        let time_done = end_pts_sec.is_some_and(|p| should_flush_completed_segment(plan, cs, p));
        if self.cur_buf.len() >= MAX_SEGMENT_BUF_BYTES && !overrun && !time_done {
            return false;
        }
        let step_done = overrun || time_done;
        if !step_done {
            return true;
        }
        let buf = std::mem::take(&mut self.cur_buf);
        self.commit_segment(cs, buf);
        self.last_committed_seg = Some(cs);
        if overrun {
            self.cur_seg = None;
            self.overran_plan = true;
            return false;
        }
        let next_cs = cs + 1;
        self.cur_seg = Some(next_cs);
        self.wait_pace(next_cs).await
    }

    async fn finalize(mut self, read_failed: bool) {
        if self.is_superseded() || self.overran_plan {
            kill_worker_process(&self.ctx.child_arc).await;
            if self.overran_plan {
                if let Ok(mut s) = self.ctx.status.lock() {
                    s.succeeded = true;
                }
            }
            self.mark_exited();
            return;
        }

        if read_failed {
            kill_worker_process(&self.ctx.child_arc).await;
        }
        if let Some(w_frag) = self.warmup_frag.take() {
            if self.cur_seg.is_none() && !w_frag.is_empty() {
                self.cur_seg = Some(self.ctx.start_seg);
                self.cur_buf.extend_from_slice(&w_frag);
            }
        }
        if let Some(cs) = self.cur_seg.take() {
            if !self.cur_buf.is_empty() {
                let buf = std::mem::take(&mut self.cur_buf);
                self.commit_segment(cs, buf);
                self.last_committed_seg = Some(cs);
            }
        }

        let child_opt = self.ctx.child_arc.lock().await.take();
        let wait_ok = match child_opt {
            Some(mut c) => match tokio::time::timeout(CHILD_EXIT_WAIT, c.wait()).await {
                Ok(res) => res.is_ok_and(|s| s.success()),
                Err(_) => {
                    let _ = c.kill().await;
                    false
                }
            },
            None => false,
        };
        if wait_ok {
            if let Ok(mut s) = self.ctx.status.lock() {
                s.succeeded = true;
            }
            self.pad_trailing_empty_segments();
        }
        self.mark_exited();
    }

    fn pad_trailing_empty_segments(&mut self) {
        let total_segs = self.ctx.session.plan.segments.len();
        let fill_from = match self.last_committed_seg {
            Some(last) if last + 1 < total_segs && (total_segs - 1 - last) <= 2 => Some(last + 1),
            None if self.ctx.start_seg < total_segs && (total_segs - self.ctx.start_seg) <= 2 => {
                Some(self.ctx.start_seg)
            }
            _ => None,
        };
        let Some(from_idx) = fill_from else {
            return;
        };
        for tail_idx in from_idx..total_segs {
            let seq_e = self.ctx.session.frag_seq.fetch_add(1, Ordering::Relaxed);
            let empty_bytes = build_empty_fmp4_fragment(seq_e);
            self.commit_segment(tail_idx, empty_bytes);
        }
    }

    fn mark_exited(&self) {
        if let Ok(mut s) = self.ctx.status.lock() {
            s.exited = true;
        }
        self.ctx.session.notify_progress();
    }
}

pub(super) async fn run_fmp4_slicer_loop(ctx: SlicerCtx, stdout: ChildStdout) {
    let mut reader = BufReader::with_capacity(256 * 1024, stdout);
    let mut state = SlicerState::new(ctx);
    let mut read_failed = false;

    while !state.is_superseded() {
        let (kind, box_bytes) = match read_next_mp4_box(&mut reader).await {
            Ok(Some(next)) => next,
            Ok(None) => break,
            Err(_) => {
                read_failed = true;
                break;
            }
        };
        match &kind {
            b"ftyp" if !state.init_written => state.init_buf.extend_from_slice(&box_bytes),
            b"moov" => state.handle_moov(&box_bytes),
            b"moof" => state.pending_moof = Some(box_bytes),
            b"mdat" if !state.handle_mdat(box_bytes).await => break,
            _ => {}
        }
    }
    drop(reader);
    state.finalize(read_failed).await;
}

fn update_cursor_seg(status: &Arc<StdMutex<WorkerStatus>>, seg_idx: usize) {
    if let Ok(mut s) = status.lock() {
        s.cursor_seg = seg_idx as i64;
    }
}

fn should_flush_completed_segment(plan: &SegmentPlan, cur_seg: usize, end_pts_sec: f64) -> bool {
    plan.segments
        .get(cur_seg + 1)
        .is_some_and(|next_seg| end_pts_sec >= next_seg.start_sec - 0.04)
}

fn is_final_segment_overrun(
    plan: &SegmentPlan,
    cur_seg: usize,
    end_pts_sec: Option<f64>,
    buf_len: usize,
) -> bool {
    if cur_seg + 1 < plan.segments.len() {
        return false;
    }
    if buf_len >= MAX_SEGMENT_BUF_BYTES {
        return true;
    }
    let (Some(seg), Some(end_pts)) = (plan.segments.get(cur_seg), end_pts_sec) else {
        return false;
    };
    end_pts >= seg.start_sec + seg.duration_sec.max(1.0) + FINAL_SEG_OVERRUN_SEC
}

async fn wait_pace_window(
    session: &Arc<RemuxSession>,
    generation: u64,
    start_seg: usize,
    target_seg: usize,
) -> bool {
    loop {
        if session.active_generation.load(Ordering::Acquire) != generation
            || session.shutdown.load(Ordering::Acquire)
        {
            return false;
        }
        let playhead = session
            .playhead_seg
            .load(Ordering::Acquire)
            .max(start_seg as i64);
        let ahead = (target_seg as i64) - playhead;
        let within_count = ahead < session.pace_ahead_segs;
        let within_bytes = ahead <= 2 || session.store.segment_bytes() < PACE_AHEAD_BYTE_CAP;
        if within_count && within_bytes {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::fmp4::{parse_moof_track_tfdt, patch_moof_sequence_number};
    use crate::keyframes::SegmentSpan;

    #[cfg(unix)]
    use super::super::session::tests::dummy_session;

    fn box_wrap(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let len = (8 + body.len()) as u32;
        let mut out = len.to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn slicer_kills_ffmpeg_that_keeps_writing_after_a_bad_box() {
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg("printf '\\000\\000\\000\\004mdat'; exec cat /dev/zero")
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let child_arc = Arc::new(Mutex::new(Some(child)));
        let status = Arc::new(StdMutex::new(WorkerStatus::new(0)));
        let ctx = SlicerCtx {
            session: dummy_session(None),
            child_arc: child_arc.clone(),
            start_seg: 0,
            generation: 1,
            status: status.clone(),
        };
        tokio::time::timeout(Duration::from_secs(10), run_fmp4_slicer_loop(ctx, stdout))
            .await
            .expect("slicer must kill a worker it can no longer read");
        let (exited, succeeded) = {
            let s = status.lock().unwrap();
            (s.exited, s.succeeded)
        };
        assert!(exited);
        assert!(!succeeded);
        assert!(child_arc.lock().await.is_none());
    }

    #[test]
    fn parses_moof_tfdt_and_patches_mfhd_sequence() {
        let mut mfhd = vec![0u8; 8];
        mfhd[4..8].copy_from_slice(&1u32.to_be_bytes());
        let mut tfhd = vec![0u8; 8];
        tfhd[4..8].copy_from_slice(&1u32.to_be_bytes());
        let mut tfdt = vec![1u8, 0, 0, 0];
        tfdt.extend_from_slice(&32_000u64.to_be_bytes());
        let mut traf_body = box_wrap(b"tfhd", &tfhd);
        traf_body.extend_from_slice(&box_wrap(b"tfdt", &tfdt));
        let mut moof_body = box_wrap(b"mfhd", &mfhd);
        moof_body.extend_from_slice(&box_wrap(b"traf", &traf_body));
        let mut moof = box_wrap(b"moof", &moof_body);

        assert_eq!(parse_moof_track_tfdt(&moof, 1), Some(32_000));
        patch_moof_sequence_number(&mut moof, 42);
        assert_eq!(
            u32::from_be_bytes([moof[20], moof[21], moof[22], moof[23]]),
            42
        );
    }

    #[test]
    fn immediate_segment_flush_respects_boundary_tolerance() {
        let plan = SegmentPlan {
            total_duration_sec: 10.0,
            target_duration_sec: 4,
            indexed: true,
            segments: vec![
                SegmentSpan {
                    index: 0,
                    start_sec: 0.0,
                    duration_sec: 2.0,
                },
                SegmentSpan {
                    index: 1,
                    start_sec: 2.0,
                    duration_sec: 4.0,
                },
            ],
        };
        assert!(!should_flush_completed_segment(&plan, 0, 1.90));
        assert!(should_flush_completed_segment(&plan, 0, 1.96));
    }
}
