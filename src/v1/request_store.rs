#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use source_protocol::otp::generate_token_bytes;
use tokio::sync::watch;

use crate::decoder::MediaDecoder;
use crate::ffi::Engine;

use super::now_ms;

const IDLE_EVICT_AFTER: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActiveTaskInfo {
    pub(crate) hash: String,
    pub(crate) active_jobs: usize,
    pub(crate) idle_sec: u64,
}

#[derive(Debug, Clone)]
pub(super) struct ActiveJob {
    pub(super) id: String,
    pub(super) source_id: String,
    pub(super) hash: String,
    pub(super) file_spec: String,
    pub(super) phase: &'static str,
    pub(super) step: Option<String>,
    pub(super) error: Option<String>,
    pub(super) updated_ms: i64,
}

struct TaskState {
    last_active: Instant,
    active_jobs: HashSet<String>,
}

pub(crate) struct RequestStore {
    jobs: Mutex<HashMap<String, ActiveJob>>,
    by_source: Mutex<HashMap<String, String>>,
    tasks: Mutex<HashMap<String, TaskState>>,
    version_tx: watch::Sender<u64>,
}

impl RequestStore {
    pub(crate) fn new() -> Self {
        let (version_tx, _rx) = watch::channel(0u64);
        Self {
            jobs: Mutex::new(HashMap::new()),
            by_source: Mutex::new(HashMap::new()),
            tasks: Mutex::new(HashMap::new()),
            version_tx,
        }
    }

    pub(crate) fn subscribe_events(&self) -> watch::Receiver<u64> {
        self.version_tx.subscribe()
    }

    pub(crate) fn bump(&self) {
        self.version_tx.send_modify(|seq| {
            *seq = seq.wrapping_add(1);
        });
    }

    pub(crate) fn note_task_activity(&self, hash: &str) {
        let clean = hash.to_ascii_lowercase();
        if let Ok(mut map) = self.tasks.lock() {
            let entry = map.entry(clean).or_insert_with(|| TaskState {
                last_active: Instant::now(),
                active_jobs: HashSet::new(),
            });
            entry.last_active = Instant::now();
        }
    }

    pub(crate) fn list_tasks(&self) -> Vec<ActiveTaskInfo> {
        let Ok(map) = self.tasks.lock() else {
            return Vec::new();
        };
        map.iter()
            .map(|(hash, st)| ActiveTaskInfo {
                hash: hash.clone(),
                active_jobs: st.active_jobs.len(),
                idle_sec: st.last_active.elapsed().as_secs(),
            })
            .collect()
    }

    pub(crate) fn is_source_playable(&self, source_id: &str) -> bool {
        let Ok(by_src) = self.by_source.lock() else {
            return false;
        };
        let Some(job_id) = by_src.get(source_id) else {
            return false;
        };
        self.jobs
            .lock()
            .ok()
            .and_then(|m| m.get(job_id).map(|j| j.phase == "done"))
            .unwrap_or(false)
    }

    pub(super) fn job_for_source(&self, source_id: &str) -> Option<ActiveJob> {
        let job_id = self.by_source.lock().ok()?.get(source_id)?.clone();
        self.jobs.lock().ok()?.get(&job_id).cloned()
    }

    pub(super) fn set_job_phase(&self, job_id: &str, phase: &'static str, step: Option<String>) {
        if let Ok(mut map) = self.jobs.lock() {
            if let Some(job) = map.get_mut(job_id) {
                job.phase = phase;
                job.step = step;
                job.updated_ms = now_ms();
                if phase == "failed" {
                    job.error = job.step.clone();
                }
            }
        }
        self.note_job_touch(job_id);
        self.bump();
    }

    fn note_job_touch(&self, job_id: &str) {
        let hash = self
            .jobs
            .lock()
            .ok()
            .and_then(|m| m.get(job_id).map(|j| j.hash.clone()));
        if let Some(h) = hash {
            self.note_task_activity(&h);
        }
    }

    pub(super) fn register_job(&self, source_id: &str, hash: &str, file_spec: &str) -> ActiveJob {
        if let Some(existing) = self.job_for_source(source_id) {
            if existing.phase != "failed" {
                self.note_task_activity(hash);
                return existing;
            }
        }
        let id = format!("req_{}", generate_token_bytes::<12>());
        let job = ActiveJob {
            id: id.clone(),
            source_id: source_id.to_string(),
            hash: hash.to_ascii_lowercase(),
            file_spec: file_spec.to_string(),
            phase: "queued",
            step: Some("queued".to_string()),
            error: None,
            updated_ms: now_ms(),
        };
        if let Ok(mut map) = self.jobs.lock() {
            map.insert(id.clone(), job.clone());
        }
        if let Ok(mut by_src) = self.by_source.lock() {
            by_src.insert(source_id.to_string(), id.clone());
        }
        if let Ok(mut tasks) = self.tasks.lock() {
            let task = tasks.entry(job.hash.clone()).or_insert_with(|| TaskState {
                last_active: Instant::now(),
                active_jobs: HashSet::new(),
            });
            task.last_active = Instant::now();
            task.active_jobs.insert(id);
        }
        self.bump();
        job
    }

    pub(super) fn remove_job(&self, job_id: &str) -> Option<(String, bool)> {
        let removed = self.jobs.lock().ok()?.remove(job_id)?;
        if let Ok(mut by_src) = self.by_source.lock() {
            if by_src.get(&removed.source_id).map(String::as_str) == Some(job_id) {
                by_src.remove(&removed.source_id);
            }
        }
        let mut can_evict = false;
        if let Ok(mut tasks) = self.tasks.lock() {
            if let Some(task) = tasks.get_mut(&removed.hash) {
                task.active_jobs.remove(job_id);
                can_evict = task.active_jobs.is_empty();
            }
        }
        self.bump();
        Some((removed.hash, can_evict))
    }

    pub(crate) async fn evict_task(
        &self,
        engine: &Engine,
        decoder: &MediaDecoder,
        hash: &str,
    ) -> bool {
        let clean = hash.to_ascii_lowercase();
        let existed = self
            .tasks
            .lock()
            .ok()
            .and_then(|mut t| t.remove(&clean))
            .is_some();
        if let Ok(mut jobs) = self.jobs.lock() {
            let victim_ids: Vec<String> = jobs
                .iter()
                .filter(|(_, j)| j.hash == clean)
                .map(|(k, _)| k.clone())
                .collect();
            if let Ok(mut by_src) = self.by_source.lock() {
                for id in &victim_ids {
                    if let Some(j) = jobs.remove(id) {
                        if by_src.get(&j.source_id).map(String::as_str) == Some(id.as_str()) {
                            by_src.remove(&j.source_id);
                        }
                    }
                }
            }
        }
        let in_engine = engine.get(&clean, 0, None).await.is_ok();
        if !existed && !in_engine {
            return false;
        }
        decoder.evict_torrent(&clean).await;
        if in_engine {
            let _ = engine.remove(&clean).await;
        }
        self.bump();
        true
    }

    pub(crate) async fn sweep_idle_tasks(&self, engine: &Engine, decoder: &MediaDecoder) {
        let candidates: Vec<String> = self
            .tasks
            .lock()
            .ok()
            .map(|map| {
                map.iter()
                    .filter(|(_, st)| {
                        st.active_jobs.is_empty() && st.last_active.elapsed() >= IDLE_EVICT_AFTER
                    })
                    .map(|(h, _)| h.clone())
                    .collect()
            })
            .unwrap_or_default();
        for hash in candidates {
            let active_readers = engine
                .get(&hash, 0, None)
                .await
                .map_or(0, |s| s.active_readers);
            if active_readers > 0 {
                self.note_task_activity(&hash);
                continue;
            }
            let _ = self.evict_task(engine, decoder, &hash).await;
        }
    }
}

pub(crate) fn new_request_store() -> Arc<RequestStore> {
    Arc::new(RequestStore::new())
}
