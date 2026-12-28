#![forbid(unsafe_code)]

pub(crate) mod ffprobe;
pub(crate) mod ffprobe_codecs;
pub(crate) mod hls;
pub(crate) mod keyframes;
pub(crate) mod probe;
mod probe_sei;
pub(crate) mod sei_hdr;

use std::path::{Path, PathBuf};

pub(crate) use platform_media::{
    configure_tokio_media_cmd, resolve_media_binary_with, MediaTargetOs,
};

use crate::db::BitlumenDb;
use crate::http_torrents::TorrentManager;
use crate::internal_stream::InternalStreamEndpoint;

use self::hls::{HlsConfig, HlsManager, HlsRuntimeOpts};
use self::probe::StreamProber;

#[cfg(test)]
pub(crate) fn resolve_media_binary(name: &str) -> PathBuf {
    resolve_media_binary_in(None, name)
}

pub(crate) fn resolve_media_binary_in(override_dir: Option<&Path>, name: &str) -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let env_dir = override_dir.map(Path::to_path_buf).or_else(|| {
        std::env::var("BITLUMEN_FFMPEG_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    });
    resolve_media_binary_with(
        exe_dir.as_deref(),
        env_dir.as_deref(),
        name,
        MediaTargetOs::current(),
    )
}

/// Parameters required to initialize [`MediaDecoder`] with explicit binary paths.
pub(crate) struct MediaDecoderOpts {
    pub(crate) temp_root_dir: PathBuf,
    pub(crate) ffprobe_bin: PathBuf,
    pub(crate) ffmpeg_bin: PathBuf,
    pub(crate) ffmpeg_dir: Option<PathBuf>,
    pub(crate) hls_cfg: HlsConfig,
}

#[derive(Clone)]
pub(crate) struct MediaDecoder {
    pub(crate) prober: StreamProber,
    pub(crate) hls: HlsManager,
}

impl MediaDecoder {
    pub(crate) fn with_ffmpeg_dir(
        db: BitlumenDb,
        torrents: TorrentManager,
        internal: InternalStreamEndpoint,
        dirs: (PathBuf, Option<&Path>),
    ) -> Self {
        let (temp_root_dir, ffmpeg_dir) = dirs;
        Self::with_binaries(
            db,
            torrents,
            internal,
            MediaDecoderOpts {
                temp_root_dir,
                ffprobe_bin: resolve_media_binary_in(ffmpeg_dir, "ffprobe"),
                ffmpeg_bin: resolve_media_binary_in(ffmpeg_dir, "ffmpeg"),
                ffmpeg_dir: ffmpeg_dir.map(Path::to_path_buf),
                hls_cfg: HlsConfig::default(),
            },
        )
    }

    pub(crate) fn with_binaries(
        db: BitlumenDb,
        torrents: TorrentManager,
        internal: InternalStreamEndpoint,
        opts: MediaDecoderOpts,
    ) -> Self {
        let prober = StreamProber::new(
            db.clone(),
            torrents.clone(),
            internal.clone(),
            probe::ProberBins {
                ffprobe_bin: opts.ffprobe_bin,
                ffmpeg_dir: opts.ffmpeg_dir.clone(),
            },
        );
        let hls = HlsManager::with_db(
            db,
            torrents,
            prober.clone(),
            HlsRuntimeOpts {
                internal,
                temp_root_dir: opts.temp_root_dir,
                ffmpeg_bin: opts.ffmpeg_bin,
                ffmpeg_dir: opts.ffmpeg_dir,
                cfg: opts.hls_cfg,
            },
        );
        Self { prober, hls }
    }

    pub(crate) fn stop(&self) {
        self.hls.stop();
    }

    pub(crate) async fn shutdown_async(&self) {
        self.hls.shutdown_async().await;
    }

    pub(crate) async fn evict_torrent(&self, hash: &str) {
        self.hls.evict_hash(hash).await;
    }

    pub(crate) fn ffmpeg_bin(&self) -> &Path {
        self.hls.ffmpeg_bin()
    }

    pub(crate) fn ffmpeg_dir(&self) -> Option<&Path> {
        self.hls.ffmpeg_dir()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use platform_media::build_android_ld_library_path;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn media_binary_lookup_handles_android_and_windows_paths() {
        let dir = std::env::temp_dir().join(format!(
            "bl-media-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let exe_dir = dir.join("exe");
        let env_dir = dir.join("env");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&env_dir).unwrap();

        let android_so = env_dir.join("libffmpeg.so");
        std::fs::write(&android_so, b"").unwrap();
        assert_eq!(
            resolve_media_binary_with(
                Some(&exe_dir),
                Some(&env_dir),
                "ffmpeg",
                MediaTargetOs::Android
            ),
            android_so
        );

        let win_exe = exe_dir.join("ffmpeg.exe");
        std::fs::write(&win_exe, b"").unwrap();
        assert_eq!(
            resolve_media_binary_with(
                Some(&exe_dir),
                Some(&env_dir),
                "ffmpeg",
                MediaTargetOs::Windows
            ),
            win_exe
        );
        assert_eq!(
            resolve_media_binary_with(None, None, "ffprobe", MediaTargetOs::Windows),
            PathBuf::from("ffprobe.exe")
        );
        assert_eq!(
            build_android_ld_library_path(Path::new("/app/lib"), None),
            "/app/lib"
        );
        assert_eq!(
            build_android_ld_library_path(Path::new("/app/lib"), Some("/system/lib64")),
            "/app/lib:/system/lib64"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
