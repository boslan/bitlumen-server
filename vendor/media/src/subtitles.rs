//! Shared sidecar subtitle encoding detection and WebVTT conversion.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use encoding_rs::{UTF_16BE, UTF_16LE, WINDOWS_1251};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::{configure_tokio_media_cmd, read_stream_capped};

pub const SIDECAR_MAX_BYTES: usize = 2 * 1024 * 1024;
const VTT_MAX_BYTES: usize = 3 * SIDECAR_MAX_BYTES;
const CONVERT_TIMEOUT: Duration = Duration::from_secs(15);
const STRAY_SHARE: f64 = 0.001;
const STRAY_MIN: f64 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarKind {
    Srt,
    Ass,
    Vtt,
}

impl SidecarKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Srt => "srt",
            Self::Ass => "ass",
            Self::Vtt => "vtt",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "srt" => Some(Self::Srt),
            "ass" => Some(Self::Ass),
            "vtt" => Some(Self::Vtt),
            _ => None,
        }
    }

    pub fn from_ext(name: &str) -> Option<Self> {
        let dot = name.rfind('.')?;
        let ext = name.get(dot..)?.to_ascii_lowercase();
        match ext.as_str() {
            ".srt" => Some(Self::Srt),
            ".ass" | ".ssa" => Some(Self::Ass),
            ".vtt" => Some(Self::Vtt),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Cp1251,
    Iso88591,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvertError {
    Permanent,
    Transient,
}

pub fn text_encoding_of(bytes: &[u8]) -> TextEncoding {
    if bytes.starts_with(&[0xff, 0xfe]) {
        return TextEncoding::Utf16Le;
    }
    if bytes.starts_with(&[0xfe, 0xff]) {
        return TextEncoding::Utf16Be;
    }
    let text = String::from_utf8_lossy(bytes);
    let stray = text.chars().filter(|&c| c == '\u{FFFD}').count();
    if stray == 0 {
        return TextEncoding::Utf8;
    }
    let has_non_ascii = text.chars().any(|c| (c as u32) >= 0x80 && c != '\u{FFFD}');
    let utf16_len = text.encode_utf16().count() as f64;
    if has_non_ascii && (stray as f64) <= (utf16_len * STRAY_SHARE).max(STRAY_MIN) {
        return TextEncoding::Utf8;
    }
    let mut ascii = 0usize;
    let mut upper = 0usize;
    for &b in bytes {
        if b.is_ascii_alphabetic() {
            ascii += 1;
        } else if b >= 0xc0 {
            upper += 1;
        }
    }
    if upper * 2 > ascii {
        TextEncoding::Cp1251
    } else {
        TextEncoding::Iso88591
    }
}

pub fn decode_to_utf8(bytes: &[u8]) -> Vec<u8> {
    match text_encoding_of(bytes) {
        TextEncoding::Utf8 => {
            let trimmed = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
            String::from_utf8_lossy(trimmed).into_owned().into_bytes()
        }
        TextEncoding::Utf16Le => {
            let sliced = bytes.strip_prefix(&[0xff, 0xfe]).unwrap_or(bytes);
            let (cow, _, _) = UTF_16LE.decode(sliced);
            cow.into_owned().into_bytes()
        }
        TextEncoding::Utf16Be => {
            let sliced = bytes.strip_prefix(&[0xfe, 0xff]).unwrap_or(bytes);
            let (cow, _, _) = UTF_16BE.decode(sliced);
            cow.into_owned().into_bytes()
        }
        TextEncoding::Cp1251 => {
            let (cow, _, _) = WINDOWS_1251.decode(bytes);
            cow.into_owned().into_bytes()
        }
        TextEncoding::Iso88591 => bytes
            .iter()
            .map(|&b| char::from(b))
            .collect::<String>()
            .into_bytes(),
    }
}

pub async fn convert_to_vtt(
    ffmpeg_bin: &Path,
    ffmpeg_dir: Option<&Path>,
    bytes: &[u8],
    kind: SidecarKind,
) -> Result<Vec<u8>, ConvertError> {
    let demuxer = match kind {
        SidecarKind::Srt => "srt",
        SidecarKind::Ass => "ass",
        SidecarKind::Vtt => "webvtt",
    };
    let input = decode_to_utf8(bytes);
    let mut cmd = Command::new(ffmpeg_bin);
    configure_tokio_media_cmd(&mut cmd, ffmpeg_dir);
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-sub_charenc",
        "UTF-8",
        "-f",
        demuxer,
        "-i",
        "pipe:0",
        "-map",
        "0:s:0",
        "-c:s",
        "webvtt",
        "-f",
        "webvtt",
        "pipe:1",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|_| ConvertError::Transient)?;
    let mut stdin = child.stdin.take().ok_or(ConvertError::Transient)?;
    let stdout = child.stdout.take().ok_or(ConvertError::Transient)?;
    let stderr = child.stderr.take().ok_or(ConvertError::Transient)?;

    let write_task = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
        let _ = stdin.shutdown().await;
    });

    let run_fut = async {
        tokio::join!(
            read_stream_capped(stdout, VTT_MAX_BYTES + 1),
            read_stream_capped(stderr, 2000),
            child.wait(),
        )
    };

    let Ok((out_res, err_res, status_res)) = tokio::time::timeout(CONVERT_TIMEOUT, run_fut).await
    else {
        let _ = child.kill().await;
        let _ = write_task.await;
        return Err(ConvertError::Transient);
    };
    let _ = write_task.await;

    let status = status_res.map_err(|_| ConvertError::Transient)?;
    let vtt = out_res.map_err(|_| ConvertError::Transient)?;
    let _err_bytes = err_res.unwrap_or_default();
    if status.success()
        && vtt.len() <= VTT_MAX_BYTES
        && vtt.starts_with(b"WEBVTT")
        && vtt.windows(3).any(|w| w == b"-->")
    {
        Ok(vtt)
    } else if !status.success() && status.code().is_none() {
        Err(ConvertError::Transient)
    } else {
        Err(ConvertError::Permanent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_detection_and_sidecar_ext() {
        let srt = "1\n00:00:01,000 --> 00:00:02,500\nПривет, как дела? Всё хорошо.\n";
        assert_eq!(text_encoding_of(srt.as_bytes()), TextEncoding::Utf8);
        assert_eq!(
            text_encoding_of(b"1\n00:00:01,000 --> 00:00:02,000\nCaf\xe9 au lait\n"),
            TextEncoding::Iso88591
        );
        let (cp, _, _) = WINDOWS_1251.encode(srt);
        assert_eq!(text_encoding_of(&cp), TextEncoding::Cp1251);
        assert_eq!(
            text_encoding_of(&[0xff, 0xfe, b'a', 0]),
            TextEncoding::Utf16Le
        );
        assert_eq!(
            text_encoding_of(&[0xfe, 0xff, 0, b'a']),
            TextEncoding::Utf16Be
        );
        assert_eq!(
            SidecarKind::from_ext("movie.ru.ssa"),
            Some(SidecarKind::Ass)
        );
        assert_eq!(SidecarKind::from_ext("movie.vtt"), Some(SidecarKind::Vtt));
    }
}
