use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use bytes::Bytes;
use platform_media::hls::{
    ensure_init_ready, ensure_segment_ready, insert_bounded_plan, install_session, RemuxInputSpec,
    RemuxSession, RemuxSessionOpts, SegmentReadyReq, StreamKind, TARGET_PACE_AHEAD_SEC,
};

use crate::decoder::ffprobe_codecs::{is_headered_container, is_linear_stream_container};
use crate::decoder::keyframes::{
    build_uniform_plan, try_build_stream_segment_plan, try_build_stream_segment_plan_with_timeout,
    DurationTooLong, EngineByteSource, SegmentPlan, MAX_PLAN_JSON_BYTES,
};
use crate::http_torrents::HttpError;
use crate::internal_stream::FFMPEG_TTL_SEC;

use super::{error_from_hls, HlsManager, SessionKey, PROBE_WAIT_CAP};

const FAST_INDEX_TIMEOUT: Duration = Duration::from_millis(350);
const FULL_INDEX_TIMEOUT: Duration = Duration::from_millis(1500);

fn plan_refused(err: DurationTooLong) -> HttpError {
    HttpError::new(StatusCode::UNPROCESSABLE_ENTITY, err.to_string())
}

impl HlsManager {
    pub(super) async fn spawn_session(
        &self,
        storage_key: &str,
        key: SessionKey<'_>,
        start_sec: i64,
    ) -> Result<Arc<RemuxSession>, HttpError> {
        self.torrents.ensure_in_engine(key.hash).await?;
        let probe = self
            .prober
            .probe_within(key.hash, key.file_index, PROBE_WAIT_CAP)
            .await?;
        if let Some(codec) = probe.unsupported_hls_video_codec() {
            return Err(HttpError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                format!("HLS fMP4 remux does not support video codec: {codec}"),
            ));
        }
        let is_hevc = probe.has_hevc_video();
        let copy_audio = probe.can_copy_aac_audio(key.audio_ordinal);
        let start_time_sec = probe.start_time_sec();
        let file_path = self
            .torrents
            .file_path_for_index(key.hash, key.file_index.as_i64())
            .await;
        let linear_container = file_path.as_deref().is_some_and(is_linear_stream_container);
        let headered_container = file_path.as_deref().is_some_and(is_headered_container);
        let probe_duration_sec = probe
            .duration_ns
            .filter(|&ns| ns > 0)
            .map(|ns| (ns as f64) / 1e9);

        let plan = self
            .load_or_build_plan(key, start_sec, probe_duration_sec)
            .await?;
        let avg_seg_sec = (plan.total_duration_sec / (plan.segments.len().max(1) as f64)).max(1.0);
        let pace_ahead_segs = ((TARGET_PACE_AHEAD_SEC / avg_seg_sec).round() as i64).clamp(6, 16);

        let initial_seg = if start_sec > 0 {
            plan.segment_for_time(start_sec as f64)
        } else {
            0
        };
        let initial_gen = u64::from(start_sec > 0);
        let input_url = self
            .internal
            .sign_url(key.hash, key.file_index, FFMPEG_TTL_SEC);
        let session = RemuxSession::new(RemuxSessionOpts {
            input: RemuxInputSpec {
                id: key.hash.to_string(),
                source: input_url,
                stream_kind: StreamKind::Muxed,
                audio_ordinal: key.audio_ordinal.as_usize() as i32,
                has_audio: true,
                is_hevc,
                copy_audio,
                linear_container,
                headered_container,
                has_cached_probe: true,
                start_time_sec,
            },
            group_key: None,
            pace_ahead_segs,
            keep_segments_behind: self.cfg.keep_segments_behind,
            plan,
            initial_seg,
            initial_generation: initial_gen,
            on_drop: None,
        });

        if start_sec > 0 {
            self.torrents.clear_prewarm(key.hash);
            ensure_segment_ready(
                SegmentReadyReq {
                    session: &session,
                    bins: self.bins(),
                    cfg: &self.cfg,
                    seg_num: initial_seg,
                },
                None,
            )
            .await
            .map_err(error_from_hls)?;
        }

        if !session.plan.indexed && start_sec == 0 && probe_duration_sec.is_some() {
            self.spawn_background_keyframe_index(&session, key.file_index, probe_duration_sec);
        }

        Ok(install_session(&self.sessions, storage_key.to_string(), session).await)
    }

    pub(super) async fn head_vod_plan(
        &self,
        key: SessionKey<'_>,
        start_sec: i64,
    ) -> Result<Arc<SegmentPlan>, HttpError> {
        let _ = self.torrents.get_status(key.hash).await?;
        let cached_probe = self.prober.get_cached_async(key.hash, key.file_index).await;
        let probe_duration_sec = cached_probe
            .as_ref()
            .and_then(|p| p.duration_ns)
            .filter(|&ns| ns > 0)
            .map(|ns| (ns as f64) / 1e9);
        self.load_or_build_plan(key, start_sec, probe_duration_sec)
            .await
    }

    pub(super) async fn load_or_build_plan(
        &self,
        key: SessionKey<'_>,
        start_sec: i64,
        probe_duration_sec: Option<f64>,
    ) -> Result<Arc<SegmentPlan>, HttpError> {
        let plan_key = format!("{}:{}", key.hash, key.file_index);
        let cached = self
            .plans
            .lock()
            .await
            .get(&plan_key)
            .filter(|p| p.total_duration_sec > 1.0)
            .cloned();
        if let Some(p) = cached {
            return Ok(p);
        }
        let pk = plan_key.clone();
        if let Ok(Some(raw)) = self
            .db
            .run_blocking(move |d| d.load_keyframe_plan(&pk))
            .await
            .map(|row| row.filter(|raw| raw.len() <= MAX_PLAN_JSON_BYTES))
        {
            if let Ok(loaded) = serde_json::from_str::<SegmentPlan>(&raw) {
                if loaded.total_duration_sec > 1.0 && loaded.within_caps() {
                    let arc = Arc::new(loaded);
                    let mut guard = self.plans.lock().await;
                    insert_bounded_plan(&mut guard, plan_key, arc.clone());
                    return Ok(arc);
                }
            }
        }
        let idx_timeout = if probe_duration_sec.is_some() && start_sec == 0 {
            FAST_INDEX_TIMEOUT
        } else {
            FULL_INDEX_TIMEOUT
        };
        if let Some(src) = EngineByteSource::open_with_timeout(
            &self.torrents,
            key.hash,
            key.file_index,
            idx_timeout,
        )
        .await
        {
            if let Some(plan) =
                try_build_stream_segment_plan_with_timeout(&src, probe_duration_sec, idx_timeout)
                    .await
            {
                let built = Arc::new(plan.map_err(plan_refused)?);
                if built.indexed && built.total_duration_sec > 1.0 {
                    self.persist_indexed_plan(&plan_key, built.clone()).await;
                }
                return Ok(built);
            }
        }
        if let Some(dur) = probe_duration_sec.filter(|&d| d.is_finite() && d > 0.0) {
            return Ok(Arc::new(build_uniform_plan(dur).map_err(plan_refused)?));
        }
        Err(HttpError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "Timed out waiting for media metadata",
        ))
    }

    async fn persist_indexed_plan(&self, plan_key: &str, built: Arc<SegmentPlan>) {
        if let Ok(json) = serde_json::to_string(built.as_ref()) {
            let pk = plan_key.to_string();
            let _ = self
                .db
                .run_blocking(move |d| d.save_keyframe_plan(&pk, &json))
                .await;
        }
        let mut guard = self.plans.lock().await;
        insert_bounded_plan(&mut guard, plan_key.to_string(), built);
    }

    fn spawn_background_keyframe_index(
        &self,
        session: &Arc<RemuxSession>,
        file_index: crate::types::FileIndex,
        probe_duration_sec: Option<f64>,
    ) {
        let mgr = self.clone();
        let hash = session.input.id.clone();
        let shutdown = session.shutdown.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(12)).await;
            if shutdown.load(Ordering::Acquire) {
                return;
            }
            let Some(src) = EngineByteSource::open(&mgr.torrents, &hash, file_index).await else {
                return;
            };
            let Some(Ok(plan)) = try_build_stream_segment_plan(&src, probe_duration_sec).await
            else {
                return;
            };
            let built = Arc::new(plan);
            if shutdown.load(Ordering::Acquire) || !built.indexed || built.total_duration_sec <= 1.0
            {
                return;
            }
            mgr.persist_indexed_plan(&format!("{hash}:{file_index}"), built)
                .await;
        });
    }

    pub(super) async fn ensure_init_ready(
        &self,
        session: &Arc<RemuxSession>,
    ) -> Result<Bytes, HttpError> {
        ensure_init_ready(session, self.bins(), &self.cfg)
            .await
            .map_err(error_from_hls)
    }

    pub(super) async fn ensure_segment_ready(
        &self,
        session: &Arc<RemuxSession>,
        seg_num: usize,
    ) -> Result<Bytes, HttpError> {
        let torrents = self.torrents.clone();
        let hash = session.input.id.clone();
        let on_seek = move || torrents.clear_prewarm(&hash);
        ensure_segment_ready(
            SegmentReadyReq {
                session,
                bins: self.bins(),
                cfg: &self.cfg,
                seg_num,
            },
            Some(&on_seek),
        )
        .await
        .map_err(error_from_hls)
    }
}
