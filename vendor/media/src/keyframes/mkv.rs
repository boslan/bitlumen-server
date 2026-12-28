use std::time::Duration;

use super::ebml::{
    ebml_slice_end, next_ebml_sized_elem, read_ebml_elem, read_ebml_float, read_ebml_uint,
};
use super::{ByteSource, HEAD_PEEK_BYTES};

const TAIL_PEEK_BYTES: u64 = 1024 * 1024;
const MAX_CUES_BYTES: u64 = 4 * 1024 * 1024;
const REMOTE_HEAD_TIMEOUT: Duration = Duration::from_millis(400);
const REMOTE_CUES_TIMEOUT: Duration = Duration::from_millis(900);

const MKV_ID_EBML: u32 = 0x1A45_DFA3;
const MKV_ID_SEGMENT: u32 = 0x1853_8067;
const MKV_ID_SEEK_HEAD: u32 = 0x114D_9B74;
const MKV_ID_SEEK: u32 = 0x4DBB;
const MKV_ID_SEEK_ID: u32 = 0x53AB;
const MKV_ID_SEEK_POSITION: u32 = 0x53AC;
const MKV_ID_INFO: u32 = 0x1549_A966;
const MKV_ID_TIMECODE_SCALE: u32 = 0x002A_D7B1;
const MKV_ID_DURATION: u32 = 0x4489;
const MKV_ID_TRACKS: u32 = 0x1654_AE6B;
const MKV_ID_TRACK_ENTRY: u32 = 0xAE;
const MKV_ID_TRACK_NUMBER: u32 = 0xD7;
const MKV_ID_TRACK_TYPE: u32 = 0x83;
const MKV_ID_CLUSTER: u32 = 0x1F43_B675;
const MKV_ID_CUES: u32 = 0x1C53_BB6B;
const MKV_ID_CUE_POINT: u32 = 0xBB;
const MKV_ID_CUE_TIME: u32 = 0xB3;
const MKV_ID_CUE_TRACK_POSITIONS: u32 = 0xB7;
const MKV_ID_CUE_TRACK: u32 = 0xF7;

#[derive(Default)]
struct MkvHeadSummary {
    segment_data_offset: Option<u64>,
    cues_pos: Option<u64>,
    info_pos: Option<u64>,
    tracks_pos: Option<u64>,
    secondary_seek_heads: Vec<u64>,
    timecode_scale: Option<u64>,
    duration_raw: Option<f64>,
    video_track_num: Option<u64>,
    inline_cues_raw: Option<Vec<(u64, Vec<u64>)>>,
}

pub(super) async fn parse_mkv_cues_from_source<S: ByteSource + ?Sized>(
    source: &S,
    head: &[u8],
    total_size: Option<u64>,
) -> Option<(Vec<f64>, Option<f64>)> {
    let mut summary = scan_mkv_head(head);
    let seg_off = summary.segment_data_offset?;
    resolve_remote_head_sections(source, seg_off, &mut summary).await;

    let scale_f64 = summary.timecode_scale.unwrap_or(1_000_000) as f64;
    let duration_sec = summary
        .duration_raw
        .filter(|&d| d.is_finite() && d > 0.0)
        .map(|d| d * scale_f64 / 1e9);

    let raw_cues = if let Some(inline) = summary.inline_cues_raw.take() {
        Some(inline)
    } else if let Some(cues_rel) = summary.cues_pos {
        match seg_off.checked_add(cues_rel) {
            Some(abs) => tokio::time::timeout(REMOTE_CUES_TIMEOUT, fetch_mkv_cues_at(source, abs))
                .await
                .ok()
                .flatten(),
            None => None,
        }
    } else if let Some(total) = total_size.filter(|&sz| sz > HEAD_PEEK_BYTES) {
        let start = total.saturating_sub(TAIL_PEEK_BYTES);
        tokio::time::timeout(REMOTE_CUES_TIMEOUT, source.read_range(start, total - 1))
            .await
            .ok()
            .flatten()
            .and_then(|tail| find_mkv_cues_in_tail(&tail))
    } else {
        None
    };

    let Some(raw_cues) = raw_cues else {
        return duration_sec.map(|_| (Vec::new(), duration_sec));
    };

    let video_track = summary.video_track_num;
    let mut times_sec = Vec::with_capacity(raw_cues.len());
    for (cue_time, tracks) in raw_cues {
        if let Some(vt) = video_track {
            if !tracks.is_empty() && !tracks.contains(&vt) {
                continue;
            }
        }
        times_sec.push((cue_time as f64) * scale_f64 / 1e9);
    }

    Some((times_sec, duration_sec))
}

async fn resolve_remote_head_sections<S: ByteSource + ?Sized>(
    source: &S,
    seg_off: u64,
    summary: &mut MkvHeadSummary,
) {
    if summary.timecode_scale.is_none() || summary.duration_raw.is_none() {
        if let Some(abs) = summary.info_pos.and_then(|p| seg_off.checked_add(p)) {
            if let Ok(Some(buf)) = tokio::time::timeout(
                REMOTE_HEAD_TIMEOUT,
                source.read_range(abs, abs.saturating_add(16 * 1024 - 1)),
            )
            .await
            {
                if let Some(body) = read_ebml_body(&buf, MKV_ID_INFO) {
                    let (scale, dur) = parse_mkv_info(body);
                    summary.timecode_scale = summary.timecode_scale.or(scale);
                    summary.duration_raw = summary.duration_raw.or(dur);
                }
            }
        }
    }

    if summary.video_track_num.is_none() {
        if let Some(abs) = summary.tracks_pos.and_then(|p| seg_off.checked_add(p)) {
            if let Ok(Some(buf)) = tokio::time::timeout(
                REMOTE_HEAD_TIMEOUT,
                source.read_range(abs, abs.saturating_add(64 * 1024 - 1)),
            )
            .await
            {
                if let Some(body) = read_ebml_body(&buf, MKV_ID_TRACKS) {
                    summary.video_track_num = parse_mkv_video_track(body);
                }
            }
        }
    }

    if summary.cues_pos.is_none() && summary.inline_cues_raw.is_none() {
        let secondary = summary.secondary_seek_heads.clone();
        for pos in secondary.into_iter().take(4) {
            if let Some(abs) = seg_off.checked_add(pos) {
                if let Ok(Some(buf)) = tokio::time::timeout(
                    REMOTE_HEAD_TIMEOUT,
                    source.read_range(abs, abs.saturating_add(16 * 1024 - 1)),
                )
                .await
                {
                    if let Some(body) = read_ebml_body(&buf, MKV_ID_SEEK_HEAD) {
                        parse_mkv_seek_head(body, summary);
                    }
                }
            }
        }
    }
}

/// The body of the element at the start of `buf` when its id is `want`, cut to what `buf` holds.
fn read_ebml_body(buf: &[u8], want: u32) -> Option<&[u8]> {
    let (id, hdr, size_opt) = read_ebml_elem(buf, 0)?;
    if id != want {
        return None;
    }
    buf.get(hdr..ebml_slice_end(buf, hdr, size_opt))
}

async fn fetch_mkv_cues_at<S: ByteSource + ?Sized>(
    source: &S,
    abs_offset: u64,
) -> Option<Vec<(u64, Vec<u64>)>> {
    let hdr_buf = source
        .read_range(abs_offset, abs_offset.checked_add(15)?)
        .await?;
    let (id, hdr_len, size_opt) = read_ebml_elem(&hdr_buf, 0)?;
    if id != MKV_ID_CUES {
        return None;
    }
    let body_len = size_opt?.min(MAX_CUES_BYTES);
    if body_len == 0 {
        return None;
    }
    let body_start = abs_offset.checked_add(hdr_len as u64)?;
    let body_end = body_start.checked_add(body_len - 1)?;
    let body = source.read_range(body_start, body_end).await?;
    Some(parse_mkv_cues_body(&body))
}

fn find_mkv_cues_in_tail(tail: &[u8]) -> Option<Vec<(u64, Vec<u64>)>> {
    let marker = [0x1C, 0x53, 0xBB, 0x6B];
    for (idx, win) in tail.windows(4).enumerate() {
        if win != marker {
            continue;
        }
        let Some((id, hdr, Some(body_len))) = read_ebml_elem(tail, idx) else {
            continue;
        };
        if id != MKV_ID_CUES || body_len == 0 || body_len > MAX_CUES_BYTES {
            continue;
        }
        let Ok(body_len_usize) = usize::try_from(body_len) else {
            continue;
        };
        let Some(body_end) = idx
            .checked_add(hdr)
            .and_then(|s| s.checked_add(body_len_usize))
        else {
            continue;
        };
        let Some(body) = idx
            .checked_add(hdr)
            .and_then(|start| tail.get(start..body_end))
        else {
            continue;
        };
        let parsed = parse_mkv_cues_body(body);
        if !parsed.is_empty() {
            return Some(parsed);
        }
    }
    None
}

fn scan_mkv_head(head: &[u8]) -> MkvHeadSummary {
    let mut summary = MkvHeadSummary::default();
    let Some((MKV_ID_EBML, hdr, Some(ebml_u64))) = read_ebml_elem(head, 0) else {
        return summary;
    };
    let Some(mut pos) = usize::try_from(ebml_u64)
        .ok()
        .and_then(|l| hdr.checked_add(l))
    else {
        return summary;
    };

    while pos < head.len() {
        let Some((elem_id, elem_hdr, elem_size)) = read_ebml_elem(head, pos) else {
            break;
        };
        let Some(body_start) = pos.checked_add(elem_hdr) else {
            break;
        };
        if elem_id == MKV_ID_SEGMENT {
            summary.segment_data_offset = Some(body_start as u64);
            let seg_end = ebml_slice_end(head, body_start, elem_size);
            if let Some(seg) = head.get(body_start..seg_end) {
                scan_mkv_segment_head(seg, &mut summary);
            }
            break;
        }
        let Some(after) = elem_size
            .and_then(|s| usize::try_from(s).ok())
            .and_then(|sz| body_start.checked_add(sz))
        else {
            break;
        };
        pos = after;
    }
    summary
}

fn scan_mkv_segment_head(seg: &[u8], summary: &mut MkvHeadSummary) {
    let mut pos = 0usize;
    while let Some((id, body, body_end)) = next_ebml_sized_elem(seg, pos) {
        if id == MKV_ID_CLUSTER {
            break;
        }
        match id {
            MKV_ID_SEEK_HEAD => parse_mkv_seek_head(body, summary),
            MKV_ID_INFO => {
                let (scale, dur) = parse_mkv_info(body);
                summary.timecode_scale = summary.timecode_scale.or(scale);
                summary.duration_raw = summary.duration_raw.or(dur);
            }
            MKV_ID_TRACKS => {
                summary.video_track_num = summary
                    .video_track_num
                    .or_else(|| parse_mkv_video_track(body));
            }
            MKV_ID_CUES => {
                let cues = parse_mkv_cues_body(body);
                if !cues.is_empty() {
                    summary.inline_cues_raw = Some(cues);
                }
            }
            _ => {}
        }
        pos = body_end;
    }
}

fn parse_mkv_seek_head(body: &[u8], summary: &mut MkvHeadSummary) {
    let mut pos = 0usize;
    while let Some((id, entry, body_end)) = next_ebml_sized_elem(body, pos) {
        if id == MKV_ID_SEEK {
            let (mut seek_id, mut seek_pos) = (None, None);
            let mut p = 0usize;
            while let Some((sid, sbody, send)) = next_ebml_sized_elem(entry, p) {
                match sid {
                    MKV_ID_SEEK_ID => {
                        seek_id = read_ebml_uint(sbody).and_then(|v| u32::try_from(v).ok());
                    }
                    MKV_ID_SEEK_POSITION => seek_pos = read_ebml_uint(sbody),
                    _ => {}
                }
                p = send;
            }
            if let (Some(sid), Some(spos)) = (seek_id, seek_pos) {
                match sid {
                    MKV_ID_CUES if summary.cues_pos.is_none() => summary.cues_pos = Some(spos),
                    MKV_ID_INFO if summary.info_pos.is_none() => summary.info_pos = Some(spos),
                    MKV_ID_TRACKS if summary.tracks_pos.is_none() => {
                        summary.tracks_pos = Some(spos);
                    }
                    MKV_ID_SEEK_HEAD => summary.secondary_seek_heads.push(spos),
                    _ => {}
                }
            }
        }
        pos = body_end;
    }
}

fn parse_mkv_info(body: &[u8]) -> (Option<u64>, Option<f64>) {
    let (mut scale, mut duration_raw, mut pos) = (None, None, 0usize);
    while let Some((id, elem, body_end)) = next_ebml_sized_elem(body, pos) {
        match id {
            MKV_ID_TIMECODE_SCALE => scale = read_ebml_uint(elem),
            MKV_ID_DURATION => duration_raw = read_ebml_float(elem),
            _ => {}
        }
        pos = body_end;
    }
    (scale, duration_raw)
}

fn parse_mkv_video_track(body: &[u8]) -> Option<u64> {
    let mut pos = 0usize;
    while let Some((id, entry, body_end)) = next_ebml_sized_elem(body, pos) {
        if id == MKV_ID_TRACK_ENTRY {
            let (mut track_num, mut track_type, mut p) = (None, None, 0usize);
            while let Some((tid, tbody, tend)) = next_ebml_sized_elem(entry, p) {
                match tid {
                    MKV_ID_TRACK_NUMBER => track_num = read_ebml_uint(tbody),
                    MKV_ID_TRACK_TYPE => track_type = read_ebml_uint(tbody),
                    _ => {}
                }
                p = tend;
            }
            if track_type == Some(1) {
                if let Some(num) = track_num {
                    return Some(num);
                }
            }
        }
        pos = body_end;
    }
    None
}

fn parse_mkv_cues_body(body: &[u8]) -> Vec<(u64, Vec<u64>)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some((id, point, body_end)) = next_ebml_sized_elem(body, pos) {
        if id == MKV_ID_CUE_POINT {
            if let Some(cp) = parse_mkv_cue_point(point) {
                out.push(cp);
            }
        }
        pos = body_end;
    }
    out
}

fn parse_mkv_cue_point(point: &[u8]) -> Option<(u64, Vec<u64>)> {
    let (mut cue_time, mut tracks, mut p) = (None, Vec::new(), 0usize);
    while let Some((cid, cbody, cend)) = next_ebml_sized_elem(point, p) {
        match cid {
            MKV_ID_CUE_TIME => cue_time = read_ebml_uint(cbody),
            MKV_ID_CUE_TRACK_POSITIONS => {
                let mut tp = 0usize;
                while let Some((tpid, tpbody, tpend)) = next_ebml_sized_elem(cbody, tp) {
                    if tpid == MKV_ID_CUE_TRACK {
                        if let Some(track) = read_ebml_uint(tpbody) {
                            tracks.push(track);
                        }
                    }
                    tp = tpend;
                }
            }
            _ => {}
        }
        p = cend;
    }
    cue_time.map(|t| (t, tracks))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn ebml_vint_size(n: usize) -> Vec<u8> {
        if n < 0x7F {
            vec![(n as u8) | 0x80]
        } else {
            vec![((n >> 8) as u8) | 0x40, (n & 0xFF) as u8]
        }
    }

    fn ebml_elem(id_bytes: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = id_bytes.to_vec();
        out.extend_from_slice(&ebml_vint_size(body.len()));
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn parses_synthetic_mkv_head_tracks_and_cues() {
        let ebml_hdr = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_elem(&[0x42, 0x86], &[1]));
        let mut info_body = Vec::new();
        info_body.extend_from_slice(&ebml_elem(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]));
        info_body.extend_from_slice(&ebml_elem(&[0x44, 0x89], &8500.0f32.to_be_bytes()));
        let info = ebml_elem(&[0x15, 0x49, 0xA9, 0x66], &info_body);

        let mut video_entry = ebml_elem(&[0xD7], &[1]);
        video_entry.extend_from_slice(&ebml_elem(&[0x83], &[1]));
        let mut audio_entry = ebml_elem(&[0xD7], &[2]);
        audio_entry.extend_from_slice(&ebml_elem(&[0x83], &[2]));
        let mut tracks_body = ebml_elem(&[0xAE], &video_entry);
        tracks_body.extend_from_slice(&ebml_elem(&[0xAE], &audio_entry));
        let tracks = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &tracks_body);

        let mut cues_body = Vec::new();
        for ms in [0u16, 2000, 6000] {
            let mut cp = ebml_elem(&[0xB3], &ms.to_be_bytes());
            cp.extend_from_slice(&ebml_elem(&[0xB7], &ebml_elem(&[0xF7], &[1])));
            cues_body.extend_from_slice(&ebml_elem(&[0xBB], &cp));
        }
        let mut audio_cp = ebml_elem(&[0xB3], &1234u16.to_be_bytes());
        audio_cp.extend_from_slice(&ebml_elem(&[0xB7], &ebml_elem(&[0xF7], &[2])));
        cues_body.extend_from_slice(&ebml_elem(&[0xBB], &audio_cp));
        let cues = ebml_elem(&[0x1C, 0x53, 0xBB, 0x6B], &cues_body);

        let mut seg_body = info;
        seg_body.extend_from_slice(&tracks);
        seg_body.extend_from_slice(&cues);
        let mut file = ebml_hdr;
        file.extend_from_slice(&ebml_elem(&[0x18, 0x53, 0x80, 0x67], &seg_body));

        let summary = scan_mkv_head(&file);
        assert_eq!(summary.timecode_scale, Some(1_000_000));
        assert_eq!(summary.video_track_num, Some(1));
        assert_eq!(summary.duration_raw, Some(8500.0));
        let inline = summary.inline_cues_raw.unwrap();
        assert_eq!(inline.len(), 4);
        let video_times: Vec<f64> = inline
            .into_iter()
            .filter(|(_, ts)| ts.contains(&1))
            .map(|(ms, _)| (ms as f64) / 1000.0)
            .collect();
        assert_eq!(video_times, vec![0.0, 2.0, 6.0]);
    }
}
