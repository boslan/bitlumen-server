#![deny(clippy::significant_drop_in_scrutinee)]

mod drive;
mod playlist;
mod reaper;
mod registry;
mod session;
mod slicer;
mod store;
mod worker;

use http::StatusCode;

pub use drive::{ensure_init_ready, ensure_segment_ready, FfmpegBins, SegmentReadyReq};
pub use playlist::{
    build_demuxed_master_playlist, build_master_playlist, estimate_bandwidth, parse_segment_number,
    MasterAudioRendition, MasterStreamAttrs, DEFAULT_BANDWIDTH,
};
pub use reaper::{spawn_reaper_loop, ReaperCfg};
pub use registry::{
    insert_bounded_plan, install_session, install_session_grouped, kill_session,
    retire_sibling_audio_sessions, reuse_live_session, InstallSessionOpts,
};
pub use session::{
    wait_until_artifact_ready, ArtifactWait, Fmp4Worker, HlsConfig, RemuxInputSpec, RemuxSession,
    RemuxSessionOpts, SessionStartReceiver, SessionStartSender, StartingSessionGuard, StreamKind,
    WorkerStatus, MAX_ACTIVE_HLS_SESSIONS, TARGET_PACE_AHEAD_SEC,
};
pub use store::{
    ArtifactTarget, SegmentStore, WindowBounds, KEEP_SEGMENTS_AHEAD, MAX_SESSION_BUFFER_BYTES,
    PACE_AHEAD_BYTE_CAP,
};
pub use worker::{build_ffmpeg_remux_args, kill_worker_process, spawn_fmp4_worker, SpawnWorkerReq};

#[derive(Debug, Clone)]
pub struct HlsError {
    pub status: StatusCode,
    pub message: String,
}

impl HlsError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}
