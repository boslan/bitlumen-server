use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{watch, Mutex};

use super::registry::kill_session;
use super::session::RemuxSession;

pub struct ReaperCfg {
    pub sessions: Arc<Mutex<HashMap<String, Arc<RemuxSession>>>>,
    pub cleanup_dir: Option<PathBuf>,
    pub idle_timeout: Duration,
    pub interval: Duration,
    pub shutdown_rx: watch::Receiver<bool>,
}

pub fn spawn_reaper_loop(mut cfg: ReaperCfg) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Some(dir) = cfg.cleanup_dir.as_ref() {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
        let mut ticker = tokio::time::interval(cfg.interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cfg.shutdown_rx.changed() => {
                    if *cfg.shutdown_rx.borrow() { break; }
                }
                _ = ticker.tick() => {
                    let expired = drain_expired_sessions(&cfg.sessions, cfg.idle_timeout).await;
                    for sess in expired { kill_session(&sess).await; }
                }
            }
        }
        let all: Vec<_> = cfg.sessions.lock().await.drain().map(|(_, s)| s).collect();
        for sess in all {
            kill_session(&sess).await;
        }
    })
}

async fn drain_expired_sessions(
    sessions: &Arc<Mutex<HashMap<String, Arc<RemuxSession>>>>,
    idle_timeout: Duration,
) -> Vec<Arc<RemuxSession>> {
    let mut expired = Vec::new();
    let mut map = sessions.lock().await;
    map.retain(|_, sess| {
        if sess.idle_elapsed() > idle_timeout {
            expired.push(sess.clone());
            false
        } else {
            true
        }
    });
    expired
}
