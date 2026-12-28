use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::http::StatusCode;
use tokio::process::Command;
use tokio::sync::watch;

use crate::db::BitlumenDb;
use crate::decoder::ffprobe::{read_ffprobe_json, MediaProbeResult};
use crate::decoder::ffprobe_codecs::{is_linear_stream_container, supports_linear_quick_probe};
use crate::http_torrents::{HttpError, TorrentManager};
use crate::internal_stream::{InternalStreamEndpoint, FFPROBE_TTL_SEC};
use crate::types::FileIndex;

const FFPROBE_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_MEM_PROBES: usize = 256;
const MAX_FFPROBE_STDOUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_FFPROBE_STDERR_BYTES: usize = 64 * 1024;

type ProbeResultSender = watch::Sender<Option<Result<MediaProbeResult, (StatusCode, String)>>>;
type ProbeResultReceiver = watch::Receiver<Option<Result<MediaProbeResult, (StatusCode, String)>>>;

struct FfprobeWindow<'a> {
    stream_url: &'a str,
    probesize: &'a str,
    analyzeduration: &'a str,
    linear: bool,
    fps_zero: bool,
}

struct InflightProbeGuard {
    key: String,
    inflight: Arc<StdMutex<HashMap<String, ProbeResultReceiver>>>,
    tx: ProbeResultSender,
    completed: bool,
}

impl InflightProbeGuard {
    fn complete(mut self, res: Result<MediaProbeResult, (StatusCode, String)>) {
        let _ = self.tx.send(Some(res));
        self.completed = true;
    }
}

impl Drop for InflightProbeGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.inflight.lock() {
            map.remove(&self.key);
        }
        if !self.completed {
            let _ = self.tx.send(Some(Err((
                StatusCode::BAD_GATEWAY,
                "Stream probe aborted".to_string(),
            ))));
        }
    }
}

pub(crate) struct ProberBins {
    pub(crate) ffprobe_bin: PathBuf,
    pub(crate) ffmpeg_dir: Option<PathBuf>,
}

#[derive(Clone)]
pub(crate) struct StreamProber {
    db: BitlumenDb,
    torrents: TorrentManager,
    internal: InternalStreamEndpoint,
    ffprobe_bin: PathBuf,
    ffmpeg_dir: Option<PathBuf>,
    inflight: Arc<StdMutex<HashMap<String, ProbeResultReceiver>>>,
    mem_cache: Arc<StdMutex<HashMap<String, MediaProbeResult>>>,
}

impl StreamProber {
    pub(crate) fn new(
        db: BitlumenDb,
        torrents: TorrentManager,
        internal: InternalStreamEndpoint,
        bins: ProberBins,
    ) -> Self {
        Self {
            db,
            torrents,
            internal,
            ffprobe_bin: bins.ffprobe_bin,
            ffmpeg_dir: bins.ffmpeg_dir,
            inflight: Arc::new(StdMutex::new(HashMap::new())),
            mem_cache: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    fn get_mem_cached(&self, key: &str) -> Option<MediaProbeResult> {
        self.mem_cache.lock().ok()?.get(key).cloned()
    }

    fn put_mem_cached(&self, key: String, val: &MediaProbeResult) {
        if let Ok(mut guard) = self.mem_cache.lock() {
            if !guard.contains_key(&key) && guard.len() >= MAX_MEM_PROBES {
                if let Some(victim) = guard.keys().next().cloned() {
                    guard.remove(&victim);
                }
            }
            guard.insert(key, val.clone());
        }
    }

    pub(crate) async fn get_cached_async(
        &self,
        hash: &str,
        file_index: FileIndex,
    ) -> Option<MediaProbeResult> {
        let key = format!("{}:{file_index}", hash.to_ascii_lowercase());
        if let Some(hit) = self.get_mem_cached(&key) {
            return Some(hit);
        }
        let key_db = key.clone();
        let raw = self
            .db
            .run_blocking(move |db| db.get_probe_json(&key_db))
            .await
            .ok()
            .flatten()?;
        let parsed = serde_json::from_str::<MediaProbeResult>(&raw).ok()?;
        self.put_mem_cached(key, &parsed);
        Some(parsed)
    }

    pub(crate) async fn probe_within(
        &self,
        hash: &str,
        file_index: FileIndex,
        wait_cap: Duration,
    ) -> Result<MediaProbeResult, HttpError> {
        if let Some(cached) = self.get_cached_async(hash, file_index).await {
            return Ok(cached);
        }
        match tokio::time::timeout(wait_cap, self.probe(hash, file_index)).await {
            Ok(res) => res,
            Err(_) => Err(HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Media probe still warming up",
            )),
        }
    }

    pub(crate) async fn probe(
        &self,
        hash: &str,
        file_index: FileIndex,
    ) -> Result<MediaProbeResult, HttpError> {
        let clean_hash = hash.to_ascii_lowercase();
        let cache_key = format!("{clean_hash}:{file_index}");
        if let Some(cached) = self.get_cached_async(&clean_hash, file_index).await {
            return Ok(cached);
        }

        let mut rx = {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing_rx) = map.get(&cache_key) {
                existing_rx.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                map.insert(cache_key.clone(), rx.clone());
                let prober = self.clone();
                let key_clone = cache_key.clone();
                let hash_clone = clean_hash.clone();
                let guard = InflightProbeGuard {
                    key: cache_key.clone(),
                    inflight: self.inflight.clone(),
                    tx,
                    completed: false,
                };
                tokio::spawn(async move {
                    let res = prober
                        .run_probe_once(&hash_clone, file_index, &key_clone)
                        .await
                        .map_err(|e| (e.status, e.message));
                    guard.complete(res);
                });
                rx
            }
        };

        loop {
            if let Some(res) = rx.borrow().clone() {
                return res.map_err(|(status, msg)| HttpError::new(status, msg));
            }
            if rx.changed().await.is_err() {
                return Err(HttpError::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    "Stream probe failed",
                ));
            }
        }
    }

    fn build_ffprobe_command(&self, win: &FfprobeWindow<'_>) -> Command {
        let mut args = vec![
            "-v",
            "error",
            "-analyzeduration",
            win.analyzeduration,
            "-probesize",
            win.probesize,
            "-show_format",
            "-show_streams",
            "-of",
            "json",
        ];
        if win.linear {
            args.extend(["-seekable", "0"]);
        }
        if win.fps_zero {
            args.extend(["-fpsprobesize", "0"]);
        }
        args.extend(["-i", win.stream_url]);

        let mut cmd = Command::new(&self.ffprobe_bin);
        crate::decoder::configure_tokio_media_cmd(&mut cmd, self.ffmpeg_dir.as_deref());
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }

    async fn invoke_ffprobe(&self, win: &FfprobeWindow<'_>) -> Result<MediaProbeResult, HttpError> {
        let mut cmd = self.build_ffprobe_command(win);
        let mut child = cmd.spawn().map_err(|e| {
            HttpError::new(
                StatusCode::BAD_GATEWAY,
                format!("Failed to execute ffprobe: {e}"),
            )
        })?;
        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| HttpError::new(StatusCode::BAD_GATEWAY, "ffprobe stdout missing"))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| HttpError::new(StatusCode::BAD_GATEWAY, "ffprobe stderr missing"))?;

        let pipes_fut = async {
            tokio::try_join!(
                read_stream_capped(stdout_pipe, MAX_FFPROBE_STDOUT_BYTES),
                read_stream_capped(stderr_pipe, MAX_FFPROBE_STDERR_BYTES),
            )
        };
        let (stdout_bytes, stderr_bytes) =
            match tokio::time::timeout(FFPROBE_TIMEOUT, pipes_fut).await {
                Ok(Ok(pair)) => pair,
                Ok(Err(e)) => {
                    let _ = child.kill().await;
                    return Err(HttpError::new(
                        StatusCode::BAD_GATEWAY,
                        format!("Failed to read ffprobe output: {e}"),
                    ));
                }
                Err(_) => {
                    let _ = child.kill().await;
                    return Err(HttpError::new(
                        StatusCode::GATEWAY_TIMEOUT,
                        "Stream probe timed out",
                    ));
                }
            };
        let status = match tokio::time::timeout(FFPROBE_TIMEOUT, child.wait()).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                return Err(HttpError::new(
                    StatusCode::BAD_GATEWAY,
                    format!("Failed waiting for ffprobe: {e}"),
                ));
            }
            Err(_) => {
                let _ = child.kill().await;
                return Err(HttpError::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    "Stream probe timed out",
                ));
            }
        };

        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr_bytes);
            return Err(HttpError::new(
                StatusCode::BAD_GATEWAY,
                format!("ffprobe failed: {}", stderr.trim()),
            ));
        }

        let stdout_str = String::from_utf8_lossy(&stdout_bytes);
        read_ffprobe_json(&stdout_str)
            .ok_or_else(|| HttpError::new(StatusCode::BAD_GATEWAY, "Invalid ffprobe JSON output"))
    }

    async fn run_probe_once(
        &self,
        hash: &str,
        file_index: FileIndex,
        cache_key: &str,
    ) -> Result<MediaProbeResult, HttpError> {
        self.torrents.ensure_in_engine(hash).await?;
        let stream_url = self.internal.sign_url(hash, file_index, FFPROBE_TTL_SEC);
        let file_path = self
            .torrents
            .file_path_for_index(hash, file_index.as_i64())
            .await;
        let linear = file_path.as_deref().is_some_and(is_linear_stream_container);
        let quick_probe = file_path
            .as_deref()
            .is_some_and(supports_linear_quick_probe);

        let full_window = FfprobeWindow {
            stream_url: &stream_url,
            probesize: "4000000",
            analyzeduration: "1500000",
            linear,
            fps_zero: false,
        };
        let mut result = if quick_probe {
            match self
                .invoke_ffprobe(&FfprobeWindow {
                    stream_url: &stream_url,
                    probesize: "524288",
                    analyzeduration: "250000",
                    linear: true,
                    fps_zero: true,
                })
                .await
            {
                Ok(res) if res.is_complete_probe() => res,
                Err(err) if err.status == StatusCode::GATEWAY_TIMEOUT => return Err(err),
                _ => self.invoke_ffprobe(&full_window).await?,
            }
        } else {
            self.invoke_ffprobe(&full_window).await?
        };

        super::probe_sei::enrich_ts_hdr10_sei(
            &self.torrents,
            super::probe_sei::SeiProbeTarget {
                hash,
                file_index,
                file_path: file_path.as_deref(),
            },
            &mut result,
        )
        .await;

        if !result.tracks.is_empty() {
            self.put_mem_cached(cache_key.to_string(), &result);
            if let Ok(json) = serde_json::to_string(&result) {
                let key = cache_key.to_string();
                let _ = self
                    .db
                    .run_blocking(move |db| db.put_probe_json(&key, &json))
                    .await;
            }
        }
        Ok(result)
    }
}

async fn read_stream_capped<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let rem = cap.saturating_sub(buf.len());
        if rem > 0 {
            buf.extend_from_slice(&chunk[..n.min(rem)]);
        }
    }
    Ok(buf)
}
