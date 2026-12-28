use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex};

use bytes::Bytes;

pub const KEEP_SEGMENTS_AHEAD: i64 = 20;
pub const MAX_SESSION_BUFFER_BYTES: usize = 96 * 1024 * 1024;
pub const PACE_AHEAD_BYTE_CAP: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
pub enum ArtifactTarget {
    Init,
    Segment(usize),
}

#[derive(Clone, Copy)]
pub struct WindowBounds {
    pub playhead: i64,
    pub keep_behind: i64,
}

#[derive(Clone, Default)]
pub struct SegmentStore {
    inner: Arc<StdMutex<SegmentStoreInner>>,
}

#[derive(Default)]
struct SegmentStoreInner {
    init_mp4: Option<Bytes>,
    segments: BTreeMap<usize, Bytes>,
    total_seg_bytes: usize,
}

impl SegmentStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn has_init(&self) -> bool {
        self.lock_inner().init_mp4.is_some()
    }

    pub fn get_init(&self) -> Option<Bytes> {
        self.lock_inner().init_mp4.clone()
    }

    pub fn set_init_if_empty(&self, data: Bytes) {
        if data.is_empty() {
            return;
        }
        let mut guard = self.lock_inner();
        if guard.init_mp4.is_none() {
            guard.init_mp4 = Some(data);
        }
    }

    pub fn has_segment(&self, seg_idx: usize) -> bool {
        self.lock_inner().segments.contains_key(&seg_idx)
    }

    pub fn get_segment(&self, seg_idx: usize) -> Option<Bytes> {
        self.lock_inner().segments.get(&seg_idx).cloned()
    }

    pub fn get_artifact(&self, target: ArtifactTarget) -> Option<Bytes> {
        match target {
            ArtifactTarget::Init => self.get_init(),
            ArtifactTarget::Segment(idx) => self.get_segment(idx),
        }
    }

    pub fn segment_bytes(&self) -> usize {
        self.lock_inner().total_seg_bytes
    }

    pub fn put_segment(&self, seg_idx: usize, data: Bytes, win: WindowBounds) {
        if data.is_empty() {
            return;
        }
        let mut guard = self.lock_inner();
        let added = data.len();
        if let Some(prev) = guard.segments.insert(seg_idx, data) {
            guard.total_seg_bytes = guard.total_seg_bytes.saturating_sub(prev.len());
        }
        guard.total_seg_bytes = guard.total_seg_bytes.saturating_add(added);
        prune_inner_window(&mut guard, win, KEEP_SEGMENTS_AHEAD, Some(seg_idx));
        enforce_byte_budget(&mut guard, win.playhead, seg_idx);
    }

    pub fn prune_window(&self, playhead: i64, keep_behind: i64, keep_ahead: i64) {
        let mut guard = self.lock_inner();
        let win = WindowBounds {
            playhead,
            keep_behind,
        };
        prune_inner_window(&mut guard, win, keep_ahead, None);
    }

    pub fn clear(&self) {
        let mut guard = self.lock_inner();
        guard.init_mp4 = None;
        guard.segments.clear();
        guard.total_seg_bytes = 0;
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, SegmentStoreInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn prune_inner_window(
    inner: &mut SegmentStoreInner,
    win: WindowBounds,
    keep_ahead: i64,
    pin_idx: Option<usize>,
) {
    let min_keep = win.playhead.saturating_sub(win.keep_behind.max(0));
    let max_keep = win.playhead.saturating_add(keep_ahead.max(0));
    let stale: Vec<usize> = inner
        .segments
        .keys()
        .copied()
        .filter(|&idx| {
            if pin_idx == Some(idx) {
                return false;
            }
            let pos = idx as i64;
            pos < min_keep || pos > max_keep
        })
        .collect();
    for idx in stale {
        if let Some(removed) = inner.segments.remove(&idx) {
            inner.total_seg_bytes = inner.total_seg_bytes.saturating_sub(removed.len());
        }
    }
}

fn enforce_byte_budget(inner: &mut SegmentStoreInner, playhead: i64, pin_idx: usize) {
    while inner.segments.len() > 2 && inner.total_seg_bytes > MAX_SESSION_BUFFER_BYTES {
        let behind_victim = inner
            .segments
            .keys()
            .next()
            .copied()
            .filter(|&k| k != pin_idx && (k as i64) < playhead);
        let victim = behind_victim.or_else(|| {
            inner
                .segments
                .keys()
                .next_back()
                .copied()
                .filter(|&k| k != pin_idx && (k as i64) > playhead)
        });
        let Some(idx) = victim else {
            break;
        };
        if let Some(removed) = inner.segments.remove(&idx) {
            inner.total_seg_bytes = inner.total_seg_bytes.saturating_sub(removed.len());
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn sliding_window_prunes_outside_behind_and_ahead_keeping_init() {
        let store = SegmentStore::new();
        store.set_init_if_empty(Bytes::from_static(b"init-header"));
        store.set_init_if_empty(Bytes::from_static(b"ignored-overwrite"));
        assert_eq!(store.get_init().as_deref(), Some(b"init-header".as_slice()));

        for i in 0..=10 {
            store.put_segment(
                i,
                Bytes::from(vec![b'x'; 128]),
                WindowBounds {
                    playhead: 5,
                    keep_behind: 10,
                },
            );
        }
        assert_eq!(store.segment_bytes(), 11 * 128);

        store.prune_window(5, 2, 2);
        assert!(store.has_init());
        for i in 0..=2 {
            assert!(!store.has_segment(i));
        }
        for i in 3..=7 {
            assert!(store.has_segment(i));
        }
        for i in 8..=10 {
            assert!(!store.has_segment(i));
        }
        assert_eq!(store.segment_bytes(), 5 * 128);

        store.clear();
        assert!(!store.has_init());
        assert_eq!(store.segment_bytes(), 0);
    }

    #[test]
    fn byte_budget_evicts_played_behind_segments_before_unread_ahead_segments() {
        let store = SegmentStore::new();
        let chunk_len = 25 * 1024 * 1024;
        for seg in [2usize, 3, 4, 5, 6] {
            store.put_segment(
                seg,
                Bytes::from(vec![0u8; chunk_len]),
                WindowBounds {
                    playhead: 4,
                    keep_behind: 8,
                },
            );
        }
        assert!(store.segment_bytes() <= MAX_SESSION_BUFFER_BYTES);
        assert!(!store.has_segment(2));
        assert!(!store.has_segment(3));
        assert!(store.has_segment(4));
        assert!(store.has_segment(5));
        assert!(store.has_segment(6));
    }
}
