use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};

use http::StatusCode;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::configure_tokio_media_cmd;

use super::session::{Fmp4Worker, RemuxInputSpec, RemuxSession, StreamKind, WorkerStatus};
use super::slicer::{run_fmp4_slicer_loop, SlicerCtx};
use super::HlsError;

pub struct SpawnWorkerReq<'a> {
    pub ffmpeg_bin: &'a Path,
    pub ffmpeg_dir: Option<&'a Path>,
    pub session: &'a Arc<RemuxSession>,
    pub start_seg: usize,
    pub generation: u64,
}

fn push_audio_codec_args(args: &mut Vec<String>, copy_audio: bool) {
    if copy_audio {
        args.extend(["-c:a".into(), "copy".into()]);
    } else {
        args.extend([
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            "192k".into(),
            "-ac".into(),
            "2".into(),
        ]);
    }
}

fn push_stream_map_and_mux_args(args: &mut Vec<String>, input: &RemuxInputSpec) {
    match input.stream_kind {
        StreamKind::AudioOnly => {
            args.extend([
                "-vn".into(),
                "-map".into(),
                format!("0:a:{}", input.audio_ordinal),
            ]);
            push_audio_codec_args(args, input.copy_audio);
        }
        StreamKind::VideoOnly => {
            args.extend(["-map".into(), "0:V:0".into(), "-c:v".into(), "copy".into()]);
            if input.is_hevc {
                args.extend(["-tag:v".into(), "hvc1".into()]);
            }
            args.push("-an".into());
        }
        StreamKind::Muxed => {
            // Uppercase V skips attached cover-art pictures (mjpeg/png).
            args.extend(["-map".into(), "0:V:0".into()]);
            if input.has_audio {
                args.extend(["-map".into(), format!("0:a:{}?", input.audio_ordinal)]);
            }
            args.extend(["-c:v".into(), "copy".into()]);
            if input.is_hevc {
                args.extend(["-tag:v".into(), "hvc1".into()]);
            }
            if !input.has_audio {
                args.push("-an".into());
            } else {
                push_audio_codec_args(args, input.copy_audio);
            }
        }
    }
    args.extend([
        "-sn".into(),
        "-dn".into(),
        "-map_chapters".into(),
        "-1".into(),
        "-map_metadata".into(),
        "-1".into(),
        "-f".into(),
        "mp4".into(),
    ]);
    if input.stream_kind == StreamKind::AudioOnly {
        // Omit +frag_keyframe on audio-only streams because every AAC frame is a keyframe.
        // 200 ms fragments keep segment boundary overhang strictly below hls.js maxBufferHole (0.5 s).
        args.extend([
            "-movflags".into(),
            "+empty_moov+default_base_moof+frag_discont".into(),
            "-frag_duration".into(),
            "200000".into(),
            "pipe:1".into(),
        ]);
    } else {
        args.extend([
            "-movflags".into(),
            "+frag_keyframe+empty_moov+default_base_moof+frag_discont".into(),
            "pipe:1".into(),
        ]);
    }
}

pub fn build_ffmpeg_remux_args(session: &RemuxSession, start_seg: usize) -> Vec<String> {
    let target_start_sec = session
        .plan
        .segments
        .get(start_seg)
        .map_or(0.0, |s| s.start_sec);
    let input = &session.input;
    let (probesize, analyzeduration) =
        if (start_seg == 0 || input.headered_container) && input.has_cached_probe {
            ("1000000", "500000")
        } else {
            ("4000000", "1500000")
        };

    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-probesize".into(),
        probesize.into(),
        "-analyzeduration".into(),
        analyzeduration.into(),
    ];
    if start_seg > 0 {
        args.push("-ss".into());
        args.push(format!(
            "{:.3}",
            (input.start_time_sec + target_start_sec - 0.05).max(0.0)
        ));
    }
    args.push("-copyts".into());
    if start_seg == 0 && input.linear_container {
        args.push("-seekable".into());
        args.push("0".into());
    }
    args.extend([
        "-i".into(),
        input.source.clone(),
        "-avoid_negative_ts".into(),
        "make_non_negative".into(),
    ]);
    push_stream_map_and_mux_args(&mut args, input);
    args
}

fn spawn_stderr_drain(
    mut err_pipe: tokio::process::ChildStderr,
    status: Arc<StdMutex<WorkerStatus>>,
) {
    tokio::spawn(async move {
        let mut buf = [0u8; 1024];
        loop {
            match err_pipe.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let text = String::from_utf8_lossy(&buf[..n]);
                    if let Ok(mut guard) = status.lock() {
                        guard.stderr_tail.push_str(&text);
                        if guard.stderr_tail.len() > 1024 {
                            let drain_len = guard.stderr_tail.len() - 1024;
                            let boundary = guard
                                .stderr_tail
                                .char_indices()
                                .map(|(i, _)| i)
                                .find(|&i| i >= drain_len)
                                .unwrap_or(guard.stderr_tail.len());
                            guard.stderr_tail.drain(..boundary);
                        }
                    }
                }
            }
        }
    });
}

pub async fn spawn_fmp4_worker(req: SpawnWorkerReq<'_>) -> Result<Fmp4Worker, HlsError> {
    let args = build_ffmpeg_remux_args(req.session, req.start_seg);
    let mut cmd = Command::new(req.ffmpeg_bin);
    configure_tokio_media_cmd(&mut cmd, req.ffmpeg_dir);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| HlsError::new(StatusCode::BAD_GATEWAY, format!("spawn ffmpeg: {e}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HlsError::new(StatusCode::BAD_GATEWAY, "ffmpeg stdout pipe missing"))?;
    let stderr = child.stderr.take();

    let status = Arc::new(StdMutex::new(WorkerStatus::new(req.start_seg)));
    if let Some(err_pipe) = stderr {
        spawn_stderr_drain(err_pipe, status.clone());
    }

    let child_arc = Arc::new(Mutex::new(Some(child)));
    let worker = Fmp4Worker {
        generation: req.generation,
        start_seg: req.start_seg,
        status: status.clone(),
        child: child_arc.clone(),
    };

    let ctx = SlicerCtx {
        session: req.session.clone(),
        child_arc,
        start_seg: req.start_seg,
        generation: req.generation,
        status,
    };
    tokio::spawn(async move {
        run_fmp4_slicer_loop(ctx, stdout).await;
    });

    Ok(worker)
}

pub async fn kill_worker_process(child_arc: &Arc<Mutex<Option<Child>>>) {
    let child_opt = child_arc.lock().await.take();
    if let Some(mut child) = child_opt {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::hls::session::{RemuxInputSpec, RemuxSessionOpts};
    use crate::keyframes::build_uniform_plan;

    fn test_session(headered: bool, stream_kind: StreamKind) -> Arc<RemuxSession> {
        RemuxSession::new(RemuxSessionOpts {
            input: RemuxInputSpec {
                id: "be1124e00ae88647583bdcddd50ff7c62b0c4d52".to_string(),
                source: "http://127.0.0.1:8090/stream/video?link=be1124e&index=1&play".to_string(),
                stream_kind,
                audio_ordinal: 1,
                has_audio: true,
                is_hevc: false,
                copy_audio: false,
                linear_container: !headered,
                headered_container: headered,
                has_cached_probe: true,
                start_time_sec: 0.0,
            },
            group_key: None,
            pace_ahead_segs: 16,
            keep_segments_behind: 8,
            plan: Arc::new(build_uniform_plan(1800.0).unwrap()),
            initial_seg: 0,
            initial_generation: 1,
            on_drop: None,
        })
    }

    fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.windows(2)
            .find(|w| w[0] == flag)
            .map(|w| w[1].as_str())
    }

    #[test]
    fn remux_args_exclude_attached_pics_and_use_fast_probe_on_headered_seek() {
        let headered_sess = test_session(true, StreamKind::Muxed);
        let args = build_ffmpeg_remux_args(&headered_sess, 378);
        assert!(args.windows(2).any(|w| w == ["-map", "0:V:0"]));
        assert!(!args.iter().any(|a| a == "0:v:0"));
        assert_eq!(flag_value(&args, "-probesize"), Some("1000000"));
        assert_eq!(flag_value(&args, "-analyzeduration"), Some("500000"));
        assert_eq!(flag_value(&args, "-map_chapters"), Some("-1"));
        assert_eq!(flag_value(&args, "-map_metadata"), Some("-1"));
        assert!(flag_value(&args, "-ss").is_some());

        let linear_sess = test_session(false, StreamKind::Muxed);
        let args_linear = build_ffmpeg_remux_args(&linear_sess, 378);
        assert_eq!(flag_value(&args_linear, "-probesize"), Some("4000000"));
        assert_eq!(
            flag_value(&args_linear, "-analyzeduration"),
            Some("1500000")
        );

        let vid_args = build_ffmpeg_remux_args(&test_session(true, StreamKind::VideoOnly), 0);
        assert!(vid_args.iter().any(|a| a == "-an"));
        assert!(flag_value(&vid_args, "-movflags").is_some_and(|v| v.contains("+frag_keyframe")));

        let aud_args = build_ffmpeg_remux_args(&test_session(true, StreamKind::AudioOnly), 0);
        assert!(aud_args.iter().any(|a| a == "-vn"));
        assert!(aud_args.windows(2).any(|w| w == ["-map", "0:a:1"]));
        assert_eq!(flag_value(&aud_args, "-frag_duration"), Some("200000"));
        assert!(flag_value(&aud_args, "-movflags").is_some_and(|v| !v.contains("+frag_keyframe")));
    }
}
