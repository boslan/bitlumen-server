use crate::decoder::ffprobe::MediaProbeResult;
use crate::decoder::sei_hdr::{is_ts_or_m2ts_path, scan_ts_hevc_hdr10};
use crate::ffi::{CancelFlag, StreamOpenOpts};
use crate::http_torrents::TorrentManager;
use crate::types::FileIndex;

const SEI_PEEK_LIMIT_BYTES: usize = 2 * 1024 * 1024;
const SEI_PEEK_CHUNK_BYTES: usize = 512 * 1024;

pub(super) struct SeiProbeTarget<'a> {
    pub(super) hash: &'a str,
    pub(super) file_index: FileIndex,
    pub(super) file_path: Option<&'a str>,
}

pub(super) async fn enrich_ts_hdr10_sei(
    torrents: &TorrentManager,
    target: SeiProbeTarget<'_>,
    result: &mut MediaProbeResult,
) {
    if !target.file_path.is_none_or(is_ts_or_m2ts_path) {
        return;
    }
    let needs_sei = result.tracks.iter().any(|t| {
        t.kind == "video"
            && t.caps_name == "video/x-h265"
            && (t.has_mastering_display_info != Some(true)
                || t.has_content_light_level != Some(true))
    });
    if !needs_sei {
        return;
    }

    let cancel = CancelFlag::new();
    let Ok(stream) = torrents
        .engine
        .open_stream(StreamOpenOpts {
            link_or_hash: target.hash,
            file_index: target.file_index.as_i64(),
            first_offset: 0,
            is_range: false,
            wait_ms: 10_000,
            cancel: Some(cancel.clone()),
        })
        .await
    else {
        return;
    };
    if !is_ts_or_m2ts_path(stream.file_path()) {
        return;
    }

    let mut peek = Vec::new();
    let mut offset = 0i64;
    while peek.len() < SEI_PEEK_LIMIT_BYTES {
        let Ok(chunk) = stream
            .read_at(offset, SEI_PEEK_CHUNK_BYTES, cancel.clone())
            .await
        else {
            break;
        };
        if chunk.is_empty() {
            break;
        }
        offset += chunk.len() as i64;
        peek.extend_from_slice(&chunk);
        if scan_ts_hevc_hdr10(&peek).is_complete() {
            break;
        }
    }
    cancel.cancel();

    let sei = scan_ts_hevc_hdr10(&peek);
    for track in &mut result.tracks {
        if track.kind == "video" && track.caps_name == "video/x-h265" {
            if sei.has_mastering_display_info {
                track.has_mastering_display_info = Some(true);
            }
            if sei.has_content_light_level {
                track.has_content_light_level = Some(true);
            }
        }
    }
}
