use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use tokio::sync::Mutex;

use super::session::{RemuxSession, StreamKind, MAX_ACTIVE_HLS_SESSIONS, MAX_CACHED_PLANS};
use super::worker::kill_worker_process;

pub fn insert_bounded_plan<V>(plans_guard: &mut HashMap<String, V>, key: String, plan: V) {
    if !plans_guard.contains_key(&key) && plans_guard.len() >= MAX_CACHED_PLANS {
        if let Some(victim) = plans_guard.keys().next().cloned() {
            plans_guard.remove(&victim);
        }
    }
    plans_guard.insert(key, plan);
}

pub struct InstallSessionOpts {
    pub key: String,
    pub group_key: Option<String>,
}

pub async fn install_session(
    sessions: &Arc<Mutex<HashMap<String, Arc<RemuxSession>>>>,
    key: String,
    session: Arc<RemuxSession>,
) -> Arc<RemuxSession> {
    install_session_grouped(
        sessions,
        InstallSessionOpts {
            key,
            group_key: None,
        },
        session,
    )
    .await
}

pub async fn install_session_grouped(
    sessions: &Arc<Mutex<HashMap<String, Arc<RemuxSession>>>>,
    opts: InstallSessionOpts,
    session: Arc<RemuxSession>,
) -> Arc<RemuxSession> {
    let key = opts.key;
    let group_key = opts.group_key;
    let (serving, evicted) = {
        let mut map = sessions.lock().await;
        let mut victims = Vec::new();
        match map.get(&key) {
            Some(cur) if !cur.shutdown.load(Ordering::Acquire) => {
                let cur = cur.clone();
                victims.push(session);
                (cur, victims)
            }
            _ => {
                while map.len() >= MAX_ACTIVE_HLS_SESSIONS && !map.contains_key(&key) {
                    let victim_key = map
                        .iter()
                        .filter(|(_, s)| group_key.is_none() || s.group_key != group_key)
                        .max_by_key(|(_, s)| s.idle_elapsed())
                        .or_else(|| map.iter().max_by_key(|(_, s)| s.idle_elapsed()))
                        .map(|(k, _)| k.clone());
                    let Some(oldest_key) = victim_key else {
                        break;
                    };
                    if let Some(sess) = map.remove(&oldest_key) {
                        victims.push(sess);
                    }
                }
                if let Some(replaced) = map.insert(key, session.clone()) {
                    victims.push(replaced);
                }
                (session, victims)
            }
        }
    };
    for victim in evicted {
        kill_session(&victim).await;
    }
    serving
}

pub async fn retire_sibling_audio_sessions(
    sessions: &Mutex<HashMap<String, Arc<RemuxSession>>>,
    group_key: &str,
    keep_key: &str,
) {
    let victims: Vec<Arc<RemuxSession>> = {
        let mut map = sessions.lock().await;
        let keys: Vec<String> = map
            .iter()
            .filter(|(k, s)| {
                k.as_str() != keep_key
                    && s.group_key.as_deref() == Some(group_key)
                    && s.input.stream_kind == StreamKind::AudioOnly
            })
            .map(|(k, _)| k.clone())
            .collect();
        keys.into_iter().filter_map(|k| map.remove(&k)).collect()
    };
    for victim in victims {
        kill_session(&victim).await;
    }
}

pub async fn reuse_live_session(
    sessions: &Mutex<HashMap<String, Arc<RemuxSession>>>,
    key: &str,
) -> Option<Arc<RemuxSession>> {
    let existing = {
        let map = sessions.lock().await;
        map.get(key).cloned()
    }?;
    if !existing.shutdown.load(Ordering::Acquire) && !existing.is_early_worker_failure().await {
        existing.touch();
        return Some(existing);
    }
    let replacement = {
        let mut map = sessions.lock().await;
        match map.get(key) {
            Some(cur) if Arc::ptr_eq(cur, &existing) => {
                map.remove(key);
                None
            }
            Some(cur) if !cur.shutdown.load(Ordering::Acquire) => Some(cur.clone()),
            _ => None,
        }
    };
    kill_session(&existing).await;
    replacement.inspect(|live| live.touch())
}

pub async fn kill_session(session: &RemuxSession) {
    session.shutdown.store(true, Ordering::Release);
    session.active_generation.fetch_add(1, Ordering::AcqRel);
    let worker_opt = session.worker_mu.lock().await.take();
    if let Some(worker) = worker_opt {
        kill_worker_process(&worker.child).await;
        if let Ok(mut s) = worker.status.lock() {
            s.exited = true;
        }
    }
    session.store.clear();
    session.notify_progress();
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    use super::*;
    use crate::hls::session::tests::dummy_session;
    use crate::hls::session::{Fmp4Worker, RemuxInputSpec, RemuxSessionOpts, WorkerStatus};
    use crate::keyframes::build_uniform_plan;

    fn exited_worker(succeeded: bool) -> Fmp4Worker {
        let mut status = WorkerStatus::new(0);
        status.exited = true;
        status.succeeded = succeeded;
        Fmp4Worker {
            generation: 1,
            start_seg: 0,
            status: Arc::new(StdMutex::new(status)),
            child: Arc::new(Mutex::new(None)),
        }
    }

    #[tokio::test]
    async fn reuse_retires_early_failed_session_without_deadlocking_the_map() {
        let sessions: Mutex<HashMap<String, Arc<RemuxSession>>> = Mutex::new(HashMap::new());
        let dead = dummy_session(Some(exited_worker(false)));
        sessions.lock().await.insert("k".to_string(), dead.clone());

        let got = tokio::time::timeout(Duration::from_secs(5), reuse_live_session(&sessions, "k"))
            .await
            .expect("retiring an early-failed session must not deadlock");
        assert!(got.is_none());
        assert!(dead.shutdown.load(Ordering::Acquire));

        let live = dummy_session(None);
        sessions.lock().await.insert("k".to_string(), live.clone());
        let reused = reuse_live_session(&sessions, "k").await.unwrap();
        assert!(Arc::ptr_eq(&reused, &live));
    }

    #[tokio::test]
    async fn install_keeps_a_live_same_key_session_and_replaces_a_dead_one() {
        let sessions: Arc<Mutex<HashMap<String, Arc<RemuxSession>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let first = dummy_session(None);
        let racer = dummy_session(None);
        assert!(Arc::ptr_eq(
            &install_session(&sessions, "k".to_string(), first.clone()).await,
            &first
        ));
        let serving = install_session(&sessions, "k".to_string(), racer.clone()).await;
        assert!(Arc::ptr_eq(&serving, &first));
        assert!(racer.shutdown.load(Ordering::Acquire));

        first.shutdown.store(true, Ordering::Release);
        let fresh = dummy_session(None);
        let serving = install_session(&sessions, "k".to_string(), fresh.clone()).await;
        assert!(Arc::ptr_eq(&serving, &fresh));
    }

    #[tokio::test]
    async fn grouped_install_prefers_evicting_other_group_and_retires_sibling_audio() {
        let sessions: Arc<Mutex<HashMap<String, Arc<RemuxSession>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let make = |group: &str, kind: StreamKind| {
            let input = RemuxInputSpec {
                id: "m".into(),
                source: "/tmp/s.mkv".into(),
                stream_kind: kind,
                audio_ordinal: 0,
                has_audio: true,
                is_hevc: false,
                copy_audio: true,
                linear_container: false,
                headered_container: true,
                has_cached_probe: true,
                start_time_sec: 0.0,
            };
            RemuxSession::new(RemuxSessionOpts {
                input,
                group_key: Some(group.into()),
                pace_ahead_segs: 8,
                keep_segments_behind: 4,
                plan: Arc::new(build_uniform_plan(60.0).unwrap()),
                initial_seg: 0,
                initial_generation: 1,
                on_drop: None,
            })
        };
        let vid_a = make("sid-a", StreamKind::VideoOnly);
        let aud_a0 = make("sid-a", StreamKind::AudioOnly);
        let aud_a1 = make("sid-a", StreamKind::AudioOnly);
        install_session_grouped(
            &sessions,
            InstallSessionOpts {
                key: "a:v".into(),
                group_key: Some("sid-a".into()),
            },
            vid_a.clone(),
        )
        .await;
        install_session_grouped(
            &sessions,
            InstallSessionOpts {
                key: "a:a0".into(),
                group_key: Some("sid-a".into()),
            },
            aud_a0.clone(),
        )
        .await;
        install_session_grouped(
            &sessions,
            InstallSessionOpts {
                key: "a:a1".into(),
                group_key: Some("sid-a".into()),
            },
            aud_a1.clone(),
        )
        .await;
        retire_sibling_audio_sessions(&sessions, "sid-a", "a:a1").await;
        assert!(!vid_a.shutdown.load(Ordering::Acquire));
        assert!(aud_a0.shutdown.load(Ordering::Acquire));
        assert!(!aud_a1.shutdown.load(Ordering::Acquire));
    }
}
