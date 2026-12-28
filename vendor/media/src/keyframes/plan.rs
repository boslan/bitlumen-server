use std::cmp::Ordering as CmpOrdering;
use std::fmt;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

pub const OPENING_SEG_SEC: f64 = 1.0;
pub const TARGET_SEG_SEC: f64 = 4.0;
const MIN_TAIL_SEG_SEC: f64 = 0.8;
const MAX_INDEXED_GAP_SEC: f64 = 25.0;

/// Longest media a segment plan is built for.
pub const MAX_MEDIA_DURATION_SEC: f64 = 48.0 * 3600.0;
/// Segments `MAX_MEDIA_DURATION_SEC` yields at `TARGET_SEG_SEC`, plus opening and tail.
pub const MAX_PLAN_SEGMENTS: usize = 48 * 3600 / 4 + 2;
/// Largest stored plan JSON worth parsing.
pub const MAX_PLAN_JSON_BYTES: usize = MAX_PLAN_SEGMENTS * 128 + 1024;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DurationTooLong(pub f64);

impl fmt::Display for DurationTooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "media duration {:.0} s is above the {:.0} h limit",
            self.0,
            MAX_MEDIA_DURATION_SEC / 3600.0
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentSpan {
    pub index: usize,
    pub start_sec: f64,
    pub duration_sec: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentPlan {
    pub total_duration_sec: f64,
    pub target_duration_sec: u64,
    pub indexed: bool,
    pub segments: Vec<SegmentSpan>,
}

impl SegmentPlan {
    pub fn within_caps(&self) -> bool {
        self.total_duration_sec.is_finite()
            && self.total_duration_sec <= MAX_MEDIA_DURATION_SEC
            && self.segments.len() <= MAX_PLAN_SEGMENTS
    }

    pub fn segment_for_pts(&self, pts_sec: f64) -> usize {
        if self.segments.is_empty() {
            return 0;
        }
        let needle = if pts_sec.is_finite() {
            pts_sec + 0.15
        } else {
            0.15
        };
        let pos = self.segments.partition_point(|seg| seg.start_sec <= needle);
        pos.saturating_sub(1).min(self.segments.len() - 1)
    }

    pub fn segment_for_time(&self, sec: f64) -> usize {
        if self.segments.is_empty() {
            return 0;
        }
        let target = if sec.is_finite() { sec.max(0.0) } else { 0.0 };
        let pos = self
            .segments
            .partition_point(|seg| seg.start_sec <= target + 0.001);
        pos.saturating_sub(1).min(self.segments.len() - 1)
    }

    pub fn render_vod_playlist(&self, query_suffix: &str) -> String {
        let mut out = String::with_capacity(256 + self.segments.len() * 64);
        let _ = writeln!(out, "#EXTM3U");
        let _ = writeln!(out, "#EXT-X-VERSION:7");
        let _ = writeln!(
            out,
            "#EXT-X-TARGETDURATION:{}",
            self.target_duration_sec.max(1)
        );
        let _ = writeln!(out, "#EXT-X-MEDIA-SEQUENCE:0");
        let _ = writeln!(out, "#EXT-X-PLAYLIST-TYPE:VOD");
        let _ = writeln!(out, "#EXT-X-INDEPENDENT-SEGMENTS");
        if query_suffix.is_empty() {
            let _ = writeln!(out, "#EXT-X-MAP:URI=\"init.mp4\"");
        } else {
            let _ = writeln!(out, "#EXT-X-MAP:URI=\"init.mp4?{query_suffix}\"");
        }
        for seg in &self.segments {
            let _ = writeln!(out, "#EXTINF:{:.6},", seg.duration_sec.max(0.001));
            if query_suffix.is_empty() {
                let _ = writeln!(out, "seg-{:05}.m4s", seg.index);
            } else {
                let _ = writeln!(out, "seg-{:05}.m4s?{query_suffix}", seg.index);
            }
        }
        let _ = writeln!(out, "#EXT-X-ENDLIST");
        out
    }
}

pub fn build_plan_from_keyframes(
    keyframes_sec: &[f64],
    total_duration_sec: f64,
) -> Option<SegmentPlan> {
    if !total_duration_sec.is_finite()
        || total_duration_sec <= 0.5
        || total_duration_sec > MAX_MEDIA_DURATION_SEC
        || keyframes_sec.is_empty()
    {
        return None;
    }

    let mut clean: Vec<f64> = keyframes_sec
        .iter()
        .copied()
        .filter(|&t| t.is_finite() && t > 0.05 && t < total_duration_sec - MIN_TAIL_SEG_SEC)
        .collect();
    clean.sort_by(|a, b| a.partial_cmp(b).unwrap_or(CmpOrdering::Equal));
    clean.dedup_by(|a, b| (*a - *b).abs() < 0.01);

    let mut segments = Vec::new();
    let mut cur = 0.0_f64;

    for t in clean {
        let min_step = if segments.is_empty() {
            OPENING_SEG_SEC
        } else {
            TARGET_SEG_SEC
        };
        if t - cur >= min_step && total_duration_sec - t >= MIN_TAIL_SEG_SEC {
            segments.push(SegmentSpan {
                index: segments.len(),
                start_sec: cur,
                duration_sec: t - cur,
            });
            cur = t;
        }
    }

    if total_duration_sec - cur > 0.01 || segments.is_empty() {
        segments.push(SegmentSpan {
            index: segments.len(),
            start_sec: cur,
            duration_sec: (total_duration_sec - cur).max(0.05),
        });
    }

    if segments.len() > MAX_PLAN_SEGMENTS {
        return None;
    }
    if total_duration_sec > 30.0
        && segments
            .iter()
            .any(|seg| seg.duration_sec > MAX_INDEXED_GAP_SEC)
    {
        return None;
    }

    let max_dur = segments
        .iter()
        .map(|seg| seg.duration_sec)
        .fold(1.0_f64, f64::max);
    let target_duration_sec = max_dur.ceil().max(1.0) as u64;

    Some(SegmentPlan {
        total_duration_sec,
        target_duration_sec,
        indexed: true,
        segments,
    })
}

/// A plan of `TARGET_SEG_SEC` segments for media without a usable keyframe index.
pub fn build_uniform_plan(total_duration_sec: f64) -> Result<SegmentPlan, DurationTooLong> {
    if total_duration_sec.is_finite() && total_duration_sec > MAX_MEDIA_DURATION_SEC {
        return Err(DurationTooLong(total_duration_sec));
    }
    Ok(uniform_plan_within_cap(total_duration_sec))
}

pub(crate) fn uniform_plan_within_cap(total_duration_sec: f64) -> SegmentPlan {
    let total = if total_duration_sec.is_finite() && total_duration_sec > 0.0 {
        total_duration_sec.max(1.0)
    } else {
        1.0
    };

    let mut segments = Vec::new();
    let mut cur = 0.0_f64;

    if cur + OPENING_SEG_SEC + MIN_TAIL_SEG_SEC <= total {
        segments.push(SegmentSpan {
            index: 0,
            start_sec: 0.0,
            duration_sec: OPENING_SEG_SEC,
        });
        cur = OPENING_SEG_SEC;
    }

    while cur + TARGET_SEG_SEC + MIN_TAIL_SEG_SEC <= total {
        segments.push(SegmentSpan {
            index: segments.len(),
            start_sec: cur,
            duration_sec: TARGET_SEG_SEC,
        });
        cur += TARGET_SEG_SEC;
    }

    if total - cur > 0.01 || segments.is_empty() {
        segments.push(SegmentSpan {
            index: segments.len(),
            start_sec: cur,
            duration_sec: (total - cur).max(0.05),
        });
    }

    let max_dur = segments
        .iter()
        .map(|seg| seg.duration_sec)
        .fold(1.0_f64, f64::max);
    let target_duration_sec = max_dur.ceil().max(1.0) as u64;

    SegmentPlan {
        total_duration_sec: total,
        target_duration_sec,
        indexed: false,
        segments,
    }
}
