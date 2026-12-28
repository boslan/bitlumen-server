use std::time::{Duration, Instant};

use tokio::sync::{watch, OwnedSemaphorePermit};

use crate::auth::normalize_info_hash;
use crate::ffi::{CancelFlag, CancelOnDrop, Engine, StreamOpenOpts};
use crate::http_stream::content_type_for_path;
use crate::types::TorrentFileStat;

use super::TorrentManager;

const PREWARM_HOLD: Duration = Duration::from_secs(15);
const PREWARM_READ_TIMEOUT: Duration = Duration::from_secs(12);
const PREWARM_RETENTION: Duration = Duration::from_secs(30);
pub(super) const AUTO_PREWARM_DEDUP: Duration = Duration::from_secs(10);

pub(super) struct PrewarmEntry {
    pub(super) started_at: Instant,
    pub(super) stop_tx: watch::Sender<bool>,
}

pub(crate) fn pick_main_video_file_id(files: &[TorrentFileStat]) -> Option<i64> {
    let pick = |cand: &[&TorrentFileStat]| {
        cand.iter()
            .copied()
            .max_by(|a, b| a.length.cmp(&b.length).then_with(|| b.id.cmp(&a.id)))
            .map(|f| f.id)
    };
    let videos: Vec<&TorrentFileStat> = files
        .iter()
        .filter(|f| content_type_for_path(&f.path).starts_with("video/"))
        .collect();
    if !videos.is_empty() {
        return pick(&videos);
    }
    let all: Vec<&TorrentFileStat> = files.iter().collect();
    pick(&all)
}

async fn wait_until_stopped(stop_rx: &mut watch::Receiver<bool>) {
    while !*stop_rx.borrow_and_update() {
        if stop_rx.changed().await.is_err() {
            break;
        }
    }
}

struct PrewarmTask {
    engine: Engine,
    hash: String,
    file_index: i64,
    stop_rx: watch::Receiver<bool>,
    _permit: OwnedSemaphorePermit,
}

async fn run_prewarm_task(mut task: PrewarmTask) {
    if let Ok(st) = task.engine.get(&task.hash, 0, None).await {
        if st.active_readers > 0 {
            return;
        }
    }

    let started = Instant::now();
    let open_cancel = CancelFlag::new();
    let _open_guard = CancelOnDrop::new(open_cancel.clone());

    // Setting is_range = true triggers engine's native once-per-torrent head + tail prefetch.
    let stream = tokio::select! {
        res = task.engine.open_stream(StreamOpenOpts {
            link_or_hash: &task.hash,
            file_index: task.file_index,
            first_offset: 0,
            is_range: true,
            wait_ms: 5_000,
            cancel: Some(open_cancel.clone()),
        }) => res.ok(),
        () = wait_until_stopped(&mut task.stop_rx) => {
            open_cancel.cancel();
            return;
        }
    };
    let Some(stream) = stream else {
        return;
    };

    // Reader::open() only protects pieces; read_at(0, 1) triggers Reader::raise_window().
    let read_cancel = CancelFlag::new();
    let _read_guard = CancelOnDrop::new(read_cancel.clone());
    tokio::select! {
        _ = tokio::time::timeout(
            PREWARM_READ_TIMEOUT,
            stream.read_at(0, 1, read_cancel.clone()),
        ) => {
            read_cancel.cancel();
        }
        () = wait_until_stopped(&mut task.stop_rx) => {
            read_cancel.cancel();
            return;
        }
    }

    if let Some(remaining) = PREWARM_HOLD.checked_sub(started.elapsed()) {
        tokio::select! {
            () = tokio::time::sleep(remaining) => {}
            () = wait_until_stopped(&mut task.stop_rx) => {}
        }
    }
}

impl TorrentManager {
    /// Asks every running prewarm to drop its stream, so a server shutdown is not held by them.
    pub(crate) fn stop_prewarms(&self) {
        if let Ok(state) = self.prewarm_state.lock() {
            for entry in state.values() {
                let _ = entry.stop_tx.send(true);
            }
        }
    }

    pub(crate) fn spawn_file_prewarm(
        &self,
        raw_hash: &str,
        file_index: i64,
        dedup_window: Duration,
    ) {
        let Some(clean) = normalize_info_hash(raw_hash) else {
            return;
        };
        let key = format!("{clean}:{file_index}");
        let (permit, stop_rx) = {
            let Ok(mut state) = self.prewarm_state.lock() else {
                return;
            };
            state.retain(|_, e| e.started_at.elapsed() < PREWARM_RETENTION);
            if state
                .get(&key)
                .is_some_and(|e| e.started_at.elapsed() < dedup_window)
            {
                return;
            }
            let Ok(permit) = self.prewarm_sem.clone().try_acquire_owned() else {
                return;
            };
            let (stop_tx, stop_rx) = watch::channel(false);
            if let Some(prev) = state.insert(
                key,
                PrewarmEntry {
                    started_at: Instant::now(),
                    stop_tx,
                },
            ) {
                let _ = prev.stop_tx.send(true);
            }
            (permit, stop_rx)
        };

        let engine = self.engine.clone();
        tokio::spawn(async move {
            run_prewarm_task(PrewarmTask {
                engine,
                hash: clean,
                file_index,
                stop_rx,
                _permit: permit,
            })
            .await;
        });
    }

    pub(super) fn spawn_main_video_prewarm(&self, hash: &str, files: &[TorrentFileStat]) {
        if let Some(file_index) = pick_main_video_file_id(files) {
            self.spawn_file_prewarm(hash, file_index, AUTO_PREWARM_DEDUP);
        }
    }

    pub(crate) fn clear_prewarm(&self, raw_hash: &str) {
        let Some(clean) = normalize_info_hash(raw_hash) else {
            return;
        };
        let prefix = format!("{clean}:");
        let Ok(mut state) = self.prewarm_state.lock() else {
            return;
        };
        let keys: Vec<String> = state
            .keys()
            .filter(|k| k.as_str() == clean || k.starts_with(&prefix))
            .cloned()
            .collect();
        for key in keys {
            if let Some(entry) = state.remove(&key) {
                let _ = entry.stop_tx.send(true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(id: i64, path: &str, length: i64) -> TorrentFileStat {
        TorrentFileStat {
            id,
            path: path.to_string(),
            length,
        }
    }

    #[test]
    fn picks_largest_video_over_larger_non_video_and_handles_fallbacks() {
        assert_eq!(pick_main_video_file_id(&[]), None);

        let mixed = vec![
            stat(0, "Archive.iso", 10_000_000),
            stat(1, "Sample/sample.mkv", 25_000),
            stat(2, "Movie.2024.mkv", 5_000_000),
            stat(3, "Readme.txt", 1_000),
        ];
        assert_eq!(pick_main_video_file_id(&mixed), Some(2));

        let non_video = vec![
            stat(4, "small.bin", 100),
            stat(5, "large.bin", 500),
            stat(6, "tie.bin", 500),
        ];
        assert_eq!(pick_main_video_file_id(&non_video), Some(5));
    }
}
