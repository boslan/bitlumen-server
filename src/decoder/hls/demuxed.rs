use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderValue, Method, Response, StatusCode};
use platform_media::hls::{
    build_demuxed_master_playlist, install_session_grouped, parse_segment_number,
    retire_sibling_audio_sessions, reuse_live_session, InstallSessionOpts, MasterAudioRendition,
    RemuxInputSpec, RemuxSession, RemuxSessionOpts, StreamKind, KEEP_SEGMENTS_AHEAD,
    TARGET_PACE_AHEAD_SEC,
};
use serde_json::json;

use crate::decoder::ffprobe::MediaProbeResult;
use crate::decoder::ffprobe_codecs::{is_headered_container, is_linear_stream_container};
use crate::http_torrents::HttpError;
use crate::internal_stream::FFMPEG_TTL_SEC;
use crate::types::{AudioOrdinal, FileIndex};

use super::playlist::{master_attrs_from_probe, serve_bytes, text_response};
use super::{HlsManager, SessionKey, PROBE_WAIT_CAP};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrackKind {
    VideoOnly,
    AudioOnly(AudioOrdinal),
}

impl TrackKind {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        if raw == "v0" {
            return Some(Self::VideoOnly);
        }
        let ord = raw.strip_prefix('a')?.parse::<i64>().ok()?;
        AudioOrdinal::from_i64(ord).map(Self::AudioOnly)
    }

    fn tag(self) -> String {
        match self {
            Self::VideoOnly => "v0".to_string(),
            Self::AudioOnly(ord) => format!("a{ord}"),
        }
    }

    fn stream_kind(self) -> StreamKind {
        match self {
            Self::VideoOnly => StreamKind::VideoOnly,
            Self::AudioOnly(_) => StreamKind::AudioOnly,
        }
    }

    fn audio_ordinal(self) -> AudioOrdinal {
        match self {
            Self::VideoOnly => AudioOrdinal::FIRST,
            Self::AudioOnly(ord) => ord,
        }
    }
}

pub(crate) struct DemuxedReq<'a> {
    pub(crate) method: &'a Method,
    pub(crate) hash: &'a str,
    pub(crate) file_index: FileIndex,
    pub(crate) track: TrackKind,
    pub(crate) resource: &'a str,
    pub(crate) sid: Option<&'a str>,
    pub(crate) version: Option<u64>,
    pub(crate) extra_query: &'a str,
}

pub(crate) struct DemuxedMasterReq<'a> {
    pub(crate) method: &'a Method,
    pub(crate) hash: &'a str,
    pub(crate) file_index: FileIndex,
    pub(crate) sid: Option<&'a str>,
    pub(crate) probe_wait: Option<Duration>,
    pub(crate) extra_query: &'a str,
}

fn package_gone_response() -> Response<Body> {
    let mut resp = Response::builder()
        .status(StatusCode::GONE)
        .header("content-type", "application/json; charset=utf-8")
        .header(CACHE_CONTROL, "no-store")
        .body(Body::from(json!({ "error": "package_gone" }).to_string()))
        .unwrap_or_else(|_| Response::new(Body::empty()));
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

struct SessionTarget<'a> {
    storage_key: &'a str,
    group_key: &'a str,
    key: SessionKey<'a>,
    track: TrackKind,
}

impl HlsManager {
    pub(crate) fn current_generation(&self, hash: &str, _file_index: FileIndex) -> u64 {
        let key = hash.to_ascii_lowercase();
        self.generations
            .lock()
            .ok()
            .and_then(|g| g.get(&key).copied())
            .unwrap_or(1)
    }

    pub(super) fn bump_generations_for_hash(&self, hash: &str) {
        let key = hash.to_ascii_lowercase();
        if let Ok(mut guard) = self.generations.lock() {
            let entry = guard.entry(key).or_insert(1);
            *entry = entry.saturating_add(1);
        }
    }

    fn build_track_query(req_version: u64, sid: Option<&str>, extra_query: &str) -> String {
        let mut q = format!("v={req_version}");
        if let Some(s) = sid.filter(|v| !v.is_empty()) {
            q.push_str("&sid=");
            q.push_str(s);
        }
        if !extra_query.is_empty() {
            q.push('&');
            q.push_str(extra_query);
        }
        q
    }

    fn audio_renditions(
        probe: &MediaProbeResult,
        query: &str,
    ) -> Vec<(String, Option<String>, String, bool)> {
        let audio_tracks: Vec<_> = probe.tracks.iter().filter(|t| t.kind == "audio").collect();
        let has_explicit_default = audio_tracks.iter().any(|t| t.is_default == Some(true));
        audio_tracks
            .into_iter()
            .enumerate()
            .map(|(i, t)| {
                let name = t
                    .title
                    .clone()
                    .or_else(|| t.language.clone())
                    .unwrap_or_else(|| format!("Audio {}", i + 1));
                let lang = t.language.clone();
                let uri = format!("a{}/stream.m3u8?{query}", t.index);
                let is_default = if has_explicit_default {
                    t.is_default == Some(true)
                } else {
                    i == 0
                };
                (name, lang, uri, is_default)
            })
            .collect()
    }

    pub(crate) async fn serve_demuxed_master(
        &self,
        req: DemuxedMasterReq<'_>,
    ) -> Result<Response<Body>, HttpError> {
        let probe_opt = if *req.method == Method::HEAD {
            self.prober.get_cached_async(req.hash, req.file_index).await
        } else {
            self.torrents.ensure_in_engine(req.hash).await?;
            Some(
                self.prober
                    .probe_within(
                        req.hash,
                        req.file_index,
                        req.probe_wait.unwrap_or(PROBE_WAIT_CAP),
                    )
                    .await?,
            )
        };
        if let Some(codec) = probe_opt
            .as_ref()
            .and_then(|p| p.unsupported_hls_video_codec())
        {
            return Err(HttpError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                format!("HLS fMP4 remux does not support video codec: {codec}"),
            ));
        }
        let gen_val = self.current_generation(req.hash, req.file_index);
        let q = Self::build_track_query(gen_val, req.sid, req.extra_query);
        let attrs = probe_opt
            .as_ref()
            .map_or_else(Default::default, master_attrs_from_probe);
        let owned_audio = probe_opt
            .as_ref()
            .map(|p| Self::audio_renditions(p, &q))
            .unwrap_or_default();
        let renditions: Vec<MasterAudioRendition<'_>> = owned_audio
            .iter()
            .map(|(name, lang, uri, default)| MasterAudioRendition {
                name: name.as_str(),
                lang: lang.as_deref(),
                uri: uri.as_str(),
                default: *default,
            })
            .collect();
        let playlist =
            build_demuxed_master_playlist(&format!("v0/stream.m3u8?{q}"), attrs, &renditions);
        text_response(
            req.method,
            playlist,
            "application/vnd.apple.mpegurl; charset=utf-8",
            "no-cache",
        )
    }

    pub(crate) async fn handle_demuxed_resource(
        &self,
        req: DemuxedReq<'_>,
    ) -> Result<Response<Body>, HttpError> {
        let cur_gen = self.current_generation(req.hash, req.file_index);
        if let Some(want_v) = req.version {
            if want_v != cur_gen {
                return Ok(package_gone_response());
            }
        }
        let q = Self::build_track_query(cur_gen, req.sid, req.extra_query);
        let clean_hash = req.hash.to_ascii_lowercase();
        let group_key = format!("{clean_hash}:{}:{}", req.file_index, req.sid.unwrap_or(""));
        let storage_key = format!("{group_key}:{}", req.track.tag());
        let sess_key = SessionKey {
            hash: &clean_hash,
            file_index: req.file_index,
            audio_ordinal: req.track.audio_ordinal(),
            sid: req.sid,
        };

        let target = SessionTarget {
            storage_key: &storage_key,
            group_key: &group_key,
            key: sess_key,
            track: req.track,
        };
        if matches!(req.track, TrackKind::AudioOnly(_)) {
            retire_sibling_audio_sessions(&self.sessions, &group_key, &storage_key).await;
        }
        if req.resource == "stream.m3u8" {
            let session = self.start_demuxed_session(target).await?;
            session.touch();
            return text_response(
                req.method,
                session.plan.render_vod_playlist(&q),
                "application/vnd.apple.mpegurl; charset=utf-8",
                "no-cache",
            );
        }
        if req.resource == "init.mp4" {
            let session = self.start_demuxed_session(target).await?;
            let bytes = self.ensure_init_ready(&session).await?;
            session.touch();
            return serve_bytes(req.method, bytes, "video/mp4");
        }
        if let Some(seg_num) = parse_segment_number(req.resource) {
            let session = self.start_demuxed_session(target).await?;
            if seg_num < 0 || (seg_num as usize) >= session.plan.segments.len() {
                return Err(HttpError::not_found("Segment out of range"));
            }
            let bytes = self
                .ensure_segment_ready(&session, seg_num as usize)
                .await?;
            session.touch();
            session
                .store
                .prune_window(seg_num, self.cfg.keep_segments_behind, KEEP_SEGMENTS_AHEAD);
            return serve_bytes(req.method, bytes, "video/iso.segment");
        }
        Err(HttpError::not_found("Unknown HLS resource"))
    }

    async fn start_demuxed_session(
        &self,
        target: SessionTarget<'_>,
    ) -> Result<Arc<RemuxSession>, HttpError> {
        let SessionTarget {
            storage_key,
            group_key,
            key,
            track,
        } = target;
        if let Some(live) = reuse_live_session(&self.sessions, storage_key).await {
            return Ok(live);
        }
        self.torrents.ensure_in_engine(key.hash).await?;
        let probe = self
            .prober
            .probe_within(key.hash, key.file_index, PROBE_WAIT_CAP)
            .await?;
        let is_hevc = probe.has_hevc_video();
        let copy_audio =
            matches!(track, TrackKind::AudioOnly(ord) if probe.can_copy_aac_audio(ord));
        let start_time_sec = probe.start_time_sec();
        let file_path = self
            .torrents
            .file_path_for_index(key.hash, key.file_index.as_i64())
            .await;
        let probe_dur = probe
            .duration_ns
            .filter(|&ns| ns > 0)
            .map(|ns| (ns as f64) / 1e9);
        let plan = self.load_or_build_plan(key, 0, probe_dur).await?;
        let avg_seg = (plan.total_duration_sec / (plan.segments.len().max(1) as f64)).max(1.0);
        let pace_ahead_segs = ((TARGET_PACE_AHEAD_SEC / avg_seg).round() as i64).clamp(6, 16);
        let input_url = self
            .internal
            .sign_url(key.hash, key.file_index, FFMPEG_TTL_SEC);
        let session = RemuxSession::new(RemuxSessionOpts {
            input: RemuxInputSpec {
                id: key.hash.to_string(),
                source: input_url,
                stream_kind: track.stream_kind(),
                audio_ordinal: track.audio_ordinal().as_usize() as i32,
                has_audio: true,
                is_hevc,
                copy_audio,
                linear_container: file_path.as_deref().is_some_and(is_linear_stream_container),
                headered_container: file_path.as_deref().is_some_and(is_headered_container),
                has_cached_probe: true,
                start_time_sec,
            },
            group_key: Some(group_key.to_string()),
            pace_ahead_segs,
            keep_segments_behind: self.cfg.keep_segments_behind,
            plan,
            initial_seg: 0,
            initial_generation: 0,
            on_drop: None,
        });
        Ok(install_session_grouped(
            &self.sessions,
            InstallSessionOpts {
                key: storage_key.to_string(),
                group_key: Some(group_key.to_string()),
            },
            session,
        )
        .await)
    }
}
