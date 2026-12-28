mod ebml;
mod file_source;
mod mkv;
mod mp4;
mod plan;

use std::future::Future;
use std::time::Duration;

pub use file_source::FileByteSource;
use plan::uniform_plan_within_cap;
pub use plan::{
    build_plan_from_keyframes, build_uniform_plan, DurationTooLong, SegmentPlan, SegmentSpan,
    MAX_MEDIA_DURATION_SEC, MAX_PLAN_JSON_BYTES, MAX_PLAN_SEGMENTS, OPENING_SEG_SEC,
    TARGET_SEG_SEC,
};

pub const KEYFRAME_INDEX_TIMEOUT: Duration = Duration::from_millis(1500);
pub(super) const HEAD_PEEK_BYTES: u64 = 128 * 1024;
pub(super) const MAX_MOOV_BYTES: u64 = 16 * 1024 * 1024;

pub trait ByteSource: Send + Sync {
    fn total_size(&self) -> Option<u64>;
    fn read_range(
        &self,
        start: u64,
        end_inclusive: u64,
    ) -> impl Future<Output = Option<Vec<u8>>> + Send;
}

pub async fn try_build_stream_segment_plan_with_timeout<S: ByteSource + ?Sized>(
    source: &S,
    duration_sec: Option<f64>,
    timeout: Duration,
) -> Option<Result<SegmentPlan, DurationTooLong>> {
    let fallback_dur = duration_sec.filter(|&d| d.is_finite() && d > 0.0);
    let inspected = tokio::time::timeout(timeout, inspect_container_keyframes(source))
        .await
        .ok()
        .flatten();

    let container_dur = inspected
        .as_ref()
        .and_then(|(_, dur)| *dur)
        .filter(|&d| d.is_finite() && d > 0.0);
    let total = fallback_dur.or(container_dur)?;
    if total > MAX_MEDIA_DURATION_SEC {
        return Some(Err(DurationTooLong(total)));
    }

    if let Some((keyframes, _)) = inspected {
        if let Some(plan) = build_plan_from_keyframes(&keyframes, total) {
            return Some(Ok(plan));
        }
    }

    Some(build_uniform_plan(total))
}

pub async fn try_build_stream_segment_plan<S: ByteSource + ?Sized>(
    source: &S,
    duration_sec: Option<f64>,
) -> Option<Result<SegmentPlan, DurationTooLong>> {
    try_build_stream_segment_plan_with_timeout(source, duration_sec, KEYFRAME_INDEX_TIMEOUT).await
}

pub async fn build_stream_segment_plan<S: ByteSource + ?Sized>(
    source: &S,
    duration_sec: Option<f64>,
) -> SegmentPlan {
    try_build_stream_segment_plan(source, duration_sec)
        .await
        .and_then(Result::ok)
        .unwrap_or_else(|| uniform_plan_within_cap(1.0))
}

async fn inspect_container_keyframes<S: ByteSource + ?Sized>(
    source: &S,
) -> Option<(Vec<f64>, Option<f64>)> {
    let head = source.read_range(0, HEAD_PEEK_BYTES - 1).await?;
    let total_size = source.total_size();
    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return mkv::parse_mkv_cues_from_source(source, &head, total_size).await;
    }
    if mp4::looks_like_mp4(&head) {
        return mp4::parse_mp4_keyframes_from_source(source, &head).await;
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    struct SliceByteSource<'a>(&'a [u8]);

    impl ByteSource for SliceByteSource<'_> {
        fn total_size(&self) -> Option<u64> {
            Some(self.0.len() as u64)
        }

        async fn read_range(&self, start: u64, end_inclusive: u64) -> Option<Vec<u8>> {
            if end_inclusive < start {
                return None;
            }
            let total = self.0.len() as u64;
            if start >= total {
                return Some(Vec::new());
            }
            let clamped_end = end_inclusive.min(total.saturating_sub(1));
            let s = usize::try_from(start).ok()?;
            let e = usize::try_from(clamped_end).ok()?;
            Some(self.0[s..=e].to_vec())
        }
    }

    fn ebml_vint_size(n: usize) -> Vec<u8> {
        if n < 0x7F {
            vec![(n as u8) | 0x80]
        } else {
            vec![((n >> 8) as u8) | 0x40, (n & 0xFF) as u8]
        }
    }

    fn ebml_elem(id_bytes: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = id_bytes.to_vec();
        out.extend_from_slice(&ebml_vint_size(body.len()));
        out.extend_from_slice(body);
        out
    }

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let len = (8 + body.len()) as u32;
        let mut out = len.to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn builds_keyframe_plan_and_vod_playlist() {
        let kfs = vec![0.0, 1.0, 2.0, 4.0, 6.2, 8.0, 10.5, 13.0];
        let plan = build_plan_from_keyframes(&kfs, 14.2).unwrap();
        assert!(plan.indexed);
        assert_eq!(plan.segments.len(), 4);
        assert_eq!(plan.segment_for_pts(0.98), 1);
        assert_eq!(plan.segment_for_pts(6.15), 2);
        assert_eq!(plan.segment_for_time(7.0), 2);
        assert_eq!(plan.segment_for_time(11.0), 3);

        let m3u8 = plan.render_vod_playlist("index=1&audio=0");
        assert!(m3u8.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
        assert!(m3u8.contains("#EXT-X-ENDLIST"));
        assert!(m3u8.contains("#EXT-X-MAP:URI=\"init.mp4?index=1&audio=0\""));
        assert!(m3u8.contains("seg-00000.m4s?index=1&audio=0"));
        assert!(m3u8.contains("seg-00003.m4s?index=1&audio=0"));
    }

    #[tokio::test]
    async fn build_stream_segment_plan_reads_mkv_and_mp4_from_slice_byte_source() {
        let ebml_hdr = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_elem(&[0x42, 0x86], &[1]));
        let mut info_body = Vec::new();
        info_body.extend_from_slice(&ebml_elem(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]));
        info_body.extend_from_slice(&ebml_elem(&[0x44, 0x89], &10_000.0f32.to_be_bytes()));
        let info = ebml_elem(&[0x15, 0x49, 0xA9, 0x66], &info_body);

        let mut video_entry = ebml_elem(&[0xD7], &[1]);
        video_entry.extend_from_slice(&ebml_elem(&[0x83], &[1]));
        let tracks = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &ebml_elem(&[0xAE], &video_entry));

        let mut cues_body = Vec::new();
        for ms in [0u16, 2000, 6000] {
            let mut cp = ebml_elem(&[0xB3], &ms.to_be_bytes());
            cp.extend_from_slice(&ebml_elem(&[0xB7], &ebml_elem(&[0xF7], &[1])));
            cues_body.extend_from_slice(&ebml_elem(&[0xBB], &cp));
        }
        let cues = ebml_elem(&[0x1C, 0x53, 0xBB, 0x6B], &cues_body);

        let mut seg_body = info;
        seg_body.extend_from_slice(&tracks);
        seg_body.extend_from_slice(&cues);
        let mut mkv = ebml_hdr;
        mkv.extend_from_slice(&ebml_elem(&[0x18, 0x53, 0x80, 0x67], &seg_body));

        let mkv_plan = build_stream_segment_plan(&SliceByteSource(&mkv), None).await;
        assert!(mkv_plan.indexed);
        assert_eq!(mkv_plan.segments.len(), 3);

        let mut mvhd_body = vec![0u8; 100];
        mvhd_body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd_body[16..20].copy_from_slice(&8500u32.to_be_bytes());
        let mut mdhd_body = vec![0u8; 24];
        mdhd_body[12..16].copy_from_slice(&24000u32.to_be_bytes());
        let mut hdlr_body = vec![0u8; 24];
        hdlr_body[8..12].copy_from_slice(b"vide");
        let mut stts_body = vec![0u8; 16];
        stts_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        stts_body[8..12].copy_from_slice(&204u32.to_be_bytes());
        stts_body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        let mut stss_body = vec![0u8; 20];
        stss_body[4..8].copy_from_slice(&3u32.to_be_bytes());
        stss_body[8..12].copy_from_slice(&1u32.to_be_bytes());
        stss_body[12..16].copy_from_slice(&49u32.to_be_bytes());
        stss_body[16..20].copy_from_slice(&145u32.to_be_bytes());
        let mut stbl_body = mp4_box(b"stts", &stts_body);
        stbl_body.extend_from_slice(&mp4_box(b"stss", &stss_body));
        let minf = mp4_box(b"minf", &mp4_box(b"stbl", &stbl_body));
        let mut mdia_body = mp4_box(b"mdhd", &mdhd_body);
        mdia_body.extend_from_slice(&mp4_box(b"hdlr", &hdlr_body));
        mdia_body.extend_from_slice(&minf);
        let mut moov_body = mp4_box(b"mvhd", &mvhd_body);
        moov_body.extend_from_slice(&mp4_box(b"trak", &mp4_box(b"mdia", &mdia_body)));

        let mut mp4 = mp4_box(b"ftyp", b"isom\0\0\x02\0isom");
        mp4.extend_from_slice(&mp4_box(b"mdat", &[0u8; 256]));
        mp4.extend_from_slice(&mp4_box(b"moov", &moov_body));

        let mp4_plan = build_stream_segment_plan(&SliceByteSource(&mp4), None).await;
        assert!(mp4_plan.indexed);
        assert_eq!(mp4_plan.segments.len(), 3);
    }
}
