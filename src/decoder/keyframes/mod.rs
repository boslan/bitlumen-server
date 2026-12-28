use std::time::Duration;

pub(crate) use platform_media::keyframes::{
    build_uniform_plan, try_build_stream_segment_plan, try_build_stream_segment_plan_with_timeout,
    ByteSource, DurationTooLong, SegmentPlan, KEYFRAME_INDEX_TIMEOUT, MAX_PLAN_JSON_BYTES,
};

use crate::ffi::{CancelFlag, CancelOnDrop, StreamHandle, StreamOpenOpts};
use crate::http_torrents::TorrentManager;
use crate::types::FileIndex;

const MAX_MOOV_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) struct EngineByteSource {
    handle: StreamHandle,
    cancel: CancelOnDrop,
}

impl EngineByteSource {
    pub(crate) async fn open(
        torrents: &TorrentManager,
        hash: &str,
        file_index: FileIndex,
    ) -> Option<Self> {
        Self::open_with_timeout(torrents, hash, file_index, KEYFRAME_INDEX_TIMEOUT).await
    }

    pub(crate) async fn open_with_timeout(
        torrents: &TorrentManager,
        hash: &str,
        file_index: FileIndex,
        timeout: Duration,
    ) -> Option<Self> {
        let clean = torrents.ensure_in_engine(hash).await.ok()?;
        let cancel_flag = CancelFlag::new();
        let wait_ms = i64::try_from(timeout.as_millis()).unwrap_or(1500).max(1);
        let handle = torrents
            .engine
            .open_stream(StreamOpenOpts {
                link_or_hash: &clean,
                file_index: file_index.as_i64(),
                first_offset: 0,
                is_range: true,
                wait_ms,
                cancel: Some(cancel_flag.clone()),
            })
            .await
            .ok()?;
        Some(Self {
            handle,
            cancel: CancelOnDrop::new(cancel_flag),
        })
    }
}

impl ByteSource for EngineByteSource {
    fn total_size(&self) -> Option<u64> {
        let sz = self.handle.file_size();
        (sz > 0).then_some(sz as u64)
    }

    async fn read_range(&self, start: u64, end_inclusive: u64) -> Option<Vec<u8>> {
        if end_inclusive < start {
            return None;
        }
        let wanted_u64 = end_inclusive - start + 1;
        if wanted_u64 > MAX_MOOV_BYTES {
            return None;
        }
        let mut wanted = usize::try_from(wanted_u64).ok()?;
        let file_size = self.handle.file_size();
        if file_size > 0 {
            let sz = file_size as u64;
            if start >= sz {
                return Some(Vec::new());
            }
            wanted = wanted.min(usize::try_from(sz - start).unwrap_or(wanted));
        }
        let mut out = Vec::with_capacity(wanted);
        let mut cur = i64::try_from(start).ok()?;
        while out.len() < wanted {
            let remaining = wanted - out.len();
            let chunk = self
                .handle
                .read_at(cur, remaining, self.cancel.flag().clone())
                .await
                .ok()?;
            if chunk.is_empty() {
                break;
            }
            cur = cur.checked_add(i64::try_from(chunk.len()).ok()?)?;
            out.extend_from_slice(&chunk);
        }
        Some(out)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use platform_media::keyframes::{build_plan_from_keyframes, MAX_MEDIA_DURATION_SEC};

    #[test]
    fn rejects_sparse_broken_keyframe_index_and_falls_back_uniform() {
        let sparse = vec![0.0, 35.0];
        assert!(build_plan_from_keyframes(&sparse, 45.0).is_none());

        let uniform = build_uniform_plan(10.5).unwrap();
        assert!(!uniform.indexed);
        assert_eq!(uniform.segments.len(), 4);
    }

    #[tokio::test]
    async fn forged_huge_duration_is_refused() {
        let err = build_uniform_plan(1.0e12).unwrap_err();
        assert!(err.to_string().contains("48 h"));
        assert!(build_uniform_plan(MAX_MEDIA_DURATION_SEC)
            .unwrap()
            .within_caps());
    }
}
