use std::path::{Path, PathBuf};

use tokio::io::{AsyncRead, AsyncReadExt};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MediaTargetOs {
    Unix,
    Android,
    Windows,
}

impl MediaTargetOs {
    pub const fn current() -> Self {
        if cfg!(target_os = "android") {
            Self::Android
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }
}

/// Resolves a media tool binary (`ffmpeg` / `ffprobe`).
///
/// If `configured` is non-empty and differs from `default_name`, it is returned verbatim.
/// Otherwise searches beside `current_exe()`, then `env_dir_var` directory, then `PATH`.
pub fn resolve_tool_binary(
    configured: &str,
    default_name: &str,
    env_dir_var: Option<&str>,
) -> PathBuf {
    let trimmed = configured.trim();
    if !trimmed.is_empty() && trimmed != default_name {
        return PathBuf::from(trimmed);
    }
    let env_dir = env_dir_var
        .and_then(|var| std::env::var(var).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    resolve_media_binary_in(env_dir.as_deref(), default_name)
}

pub fn resolve_media_binary_in(override_dir: Option<&Path>, name: &str) -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    resolve_media_binary_with(
        exe_dir.as_deref(),
        override_dir,
        name,
        MediaTargetOs::current(),
    )
}

pub fn resolve_media_binary_with(
    exe_dir: Option<&Path>,
    env_dir: Option<&Path>,
    name: &str,
    os: MediaTargetOs,
) -> PathBuf {
    if os == MediaTargetOs::Android {
        let so_name = format!("lib{name}.so");
        if let Some(dir) = env_dir {
            let candidate = dir.join(&so_name);
            if candidate.is_file() {
                return candidate;
            }
        }
        if let Some(dir) = exe_dir {
            for file in [&so_name, name] {
                let candidate = dir.join(file);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
        return PathBuf::from(name);
    }

    let bin_name = if os == MediaTargetOs::Windows {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    if let Some(dir) = exe_dir {
        let candidate = dir.join(&bin_name);
        if candidate.is_file() {
            return candidate;
        }
    }
    if let Some(dir) = env_dir {
        let candidate = dir.join(&bin_name);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(bin_name)
}

pub fn build_android_ld_library_path(lib_dir: &Path, existing: Option<&str>) -> String {
    let dir_str = lib_dir.to_string_lossy();
    match existing.map(str::trim).filter(|s| !s.is_empty()) {
        Some(prev) => format!("{dir_str}:{prev}"),
        None => dir_str.into_owned(),
    }
}

pub fn configure_tokio_media_cmd(cmd: &mut tokio::process::Command, lib_dir: Option<&Path>) {
    #[cfg(windows)]
    {
        let _ = lib_dir;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(target_os = "android")]
    {
        if let Some(dir) = lib_dir {
            let existing = std::env::var("LD_LIBRARY_PATH").ok();
            cmd.env(
                "LD_LIBRARY_PATH",
                build_android_ld_library_path(dir, existing.as_deref()),
            );
        }
    }
    #[cfg(not(any(windows, target_os = "android")))]
    let _ = (cmd, lib_dir);
}

pub async fn read_stream_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
) -> std::io::Result<Vec<u8>> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn binary_lookup_handles_unix_windows_and_android() {
        let dir = std::env::temp_dir().join(format!(
            "pm-media-test-{}-{}",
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

        let unix_bin = exe_dir.join("ffprobe");
        std::fs::write(&unix_bin, b"").unwrap();
        assert_eq!(
            resolve_media_binary_with(
                Some(&exe_dir),
                Some(&env_dir),
                "ffprobe",
                MediaTargetOs::Unix
            ),
            unix_bin
        );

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
            resolve_tool_binary("/custom/ffprobe", "ffprobe", None),
            PathBuf::from("/custom/ffprobe")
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

    #[tokio::test]
    async fn read_stream_capped_enforces_limit() {
        let data = [b'a'; 100];
        let got = read_stream_capped(&data[..], 32).await.unwrap();
        assert_eq!(got.len(), 32);
    }
}
