use std::io;

use tokio::io::{AsyncRead, AsyncReadExt};

pub const MAX_MP4_BOX_BYTES: usize = 96 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoofTiming {
    pub tfdt_ticks: u64,
    pub duration_ticks: u64,
}

pub async fn read_next_mp4_box<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<([u8; 4], Vec<u8>)>> {
    let mut hdr8 = [0u8; 8];
    match reader.read_exact(&mut hdr8).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }

    let sz32 = u32::from_be_bytes([hdr8[0], hdr8[1], hdr8[2], hdr8[3]]) as u64;
    let kind = [hdr8[4], hdr8[5], hdr8[6], hdr8[7]];

    if sz32 == 1 {
        let mut ext = [0u8; 8];
        reader.read_exact(&mut ext).await?;
        let sz64 = u64::from_be_bytes(ext);
        if sz64 < 16 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid 64-bit MP4 box size",
            ));
        }
        let len = usize::try_from(sz64)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "MP4 box size overflow"))?;
        if len > MAX_MP4_BOX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MP4 box exceeds max size",
            ));
        }
        let mut box_bytes = vec![0u8; len];
        box_bytes[..8].copy_from_slice(&hdr8);
        box_bytes[8..16].copy_from_slice(&ext);
        reader.read_exact(&mut box_bytes[16..]).await?;
        return Ok(Some((kind, box_bytes)));
    }

    if sz32 == 0 {
        let mut rest = Vec::new();
        reader
            .take((MAX_MP4_BOX_BYTES - 8 + 1) as u64)
            .read_to_end(&mut rest)
            .await?;
        if 8 + rest.len() > MAX_MP4_BOX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MP4 box exceeds max size",
            ));
        }
        let mut box_bytes = Vec::with_capacity(8 + rest.len());
        box_bytes.extend_from_slice(&hdr8);
        box_bytes.extend_from_slice(&rest);
        return Ok(Some((kind, box_bytes)));
    }

    if sz32 < 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid 32-bit MP4 box size",
        ));
    }
    let total_len = sz32 as usize;
    if total_len > MAX_MP4_BOX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MP4 box exceeds max size",
        ));
    }
    let mut box_bytes = vec![0u8; total_len];
    box_bytes[..8].copy_from_slice(&hdr8);
    reader.read_exact(&mut box_bytes[8..]).await?;
    Ok(Some((kind, box_bytes)))
}

pub fn mp4_box_children(container_body: &[u8]) -> Vec<([u8; 4], usize, usize)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= container_body.len() {
        let sz32 = u32::from_be_bytes([
            container_body[pos],
            container_body[pos + 1],
            container_body[pos + 2],
            container_body[pos + 3],
        ]) as u64;
        let kind = [
            container_body[pos + 4],
            container_body[pos + 5],
            container_body[pos + 6],
            container_body[pos + 7],
        ];
        let (hdr, total) = if sz32 == 1 {
            if pos + 16 > container_body.len() {
                break;
            }
            let sz64 = u64::from_be_bytes([
                container_body[pos + 8],
                container_body[pos + 9],
                container_body[pos + 10],
                container_body[pos + 11],
                container_body[pos + 12],
                container_body[pos + 13],
                container_body[pos + 14],
                container_body[pos + 15],
            ]);
            if sz64 < 16 {
                break;
            }
            let Ok(t) = usize::try_from(sz64) else {
                break;
            };
            (16usize, t)
        } else if sz32 < 8 {
            break;
        } else {
            (8usize, sz32 as usize)
        };
        let Some(end) = pos.checked_add(total) else {
            break;
        };
        if end > container_body.len() {
            break;
        }
        out.push((kind, pos + hdr, end));
        pos = end;
    }
    out
}

pub fn mp4_box_header_len(box_bytes: &[u8]) -> Option<usize> {
    if box_bytes.len() < 8 {
        return None;
    }
    let sz32 = u32::from_be_bytes(box_bytes[..4].try_into().ok()?);
    if sz32 == 1 {
        (box_bytes.len() >= 16).then_some(16)
    } else {
        Some(8)
    }
}

fn parse_u32_v0_v1(sub: &[u8]) -> Option<u32> {
    match sub.first().copied()? {
        0 => sub.get(12..16).and_then(read_u32_be),
        1 => sub.get(20..24).and_then(read_u32_be),
        _ => None,
    }
}

pub fn parse_track_meta(moov_box: &[u8], handler_type: &[u8; 4]) -> Option<(u32, u32)> {
    let hdr = mp4_box_header_len(moov_box)?;
    let moov_body = &moov_box[hdr..];
    let default_timescale = if handler_type == b"soun" {
        48_000
    } else {
        16_000
    };
    for (kind, t_start, t_end) in mp4_box_children(moov_body) {
        if &kind != b"trak" {
            continue;
        }
        let trak_body = &moov_body[t_start..t_end];
        let mut track_id: Option<u32> = None;
        let mut matches_handler = false;
        let mut timescale: Option<u32> = None;

        for (tk, s, e) in mp4_box_children(trak_body) {
            let sub = &trak_body[s..e];
            if &tk == b"tkhd" {
                track_id = parse_u32_v0_v1(sub);
            } else if &tk == b"mdia" {
                for (mk, ms, me) in mp4_box_children(sub) {
                    let msub = &sub[ms..me];
                    if &mk == b"hdlr" && msub.get(8..12) == Some(handler_type.as_slice()) {
                        matches_handler = true;
                    } else if &mk == b"mdhd" {
                        timescale = parse_u32_v0_v1(msub);
                    }
                }
            }
        }
        if matches_handler {
            return Some((
                track_id.unwrap_or(1),
                timescale.unwrap_or(default_timescale),
            ));
        }
    }
    None
}

pub fn parse_video_track_meta(moov_box: &[u8]) -> Option<(u32, u32)> {
    parse_track_meta(moov_box, b"vide")
}

fn read_u32_be(slice: &[u8]) -> Option<u32> {
    slice.try_into().ok().map(u32::from_be_bytes)
}

fn parse_tfhd(sub: &[u8]) -> (Option<u32>, Option<u32>) {
    if sub.len() < 8 {
        return (None, None);
    }
    let flags = (u32::from(sub[1]) << 16) | (u32::from(sub[2]) << 8) | u32::from(sub[3]);
    let tid = read_u32_be(&sub[4..8]);
    let mut pos = 8usize;
    if flags & 0x000001 != 0 {
        pos = pos.saturating_add(8);
    }
    if flags & 0x000002 != 0 {
        pos = pos.saturating_add(4);
    }
    let default_sample_duration = if flags & 0x000008 != 0 {
        sub.get(pos..pos + 4).and_then(read_u32_be)
    } else {
        None
    };
    (tid, default_sample_duration)
}

fn parse_trun_duration(sub: &[u8], default_sample_duration: u32) -> u64 {
    if sub.len() < 8 {
        return 0;
    }
    let flags = (u32::from(sub[1]) << 16) | (u32::from(sub[2]) << 8) | u32::from(sub[3]);
    let sample_count = read_u32_be(&sub[4..8]).unwrap_or(0).min(100_000) as usize;
    let mut pos = 8usize;
    if flags & 0x000001 != 0 {
        pos = pos.saturating_add(4);
    }
    if flags & 0x000004 != 0 {
        pos = pos.saturating_add(4);
    }
    if pos > sub.len() || sample_count == 0 {
        return 0;
    }

    let has_dur = (flags & 0x000100) != 0;
    let has_size = (flags & 0x000200) != 0;
    let has_flags = (flags & 0x000400) != 0;
    let has_cts = (flags & 0x000800) != 0;
    let stride = 4
        * (usize::from(has_dur)
            + usize::from(has_size)
            + usize::from(has_flags)
            + usize::from(has_cts));

    if !has_dur {
        let count = (sub.len() - pos)
            .checked_div(stride)
            .map_or(sample_count, |avail| sample_count.min(avail));
        return u64::from(default_sample_duration).saturating_mul(count as u64);
    }

    let avail = (sub.len() - pos) / stride;
    let actual = sample_count.min(avail);
    let mut total = 0u64;
    for i in 0..actual {
        let off = pos + i * stride;
        if let Some(d) = sub.get(off..off + 4).and_then(read_u32_be) {
            total = total.saturating_add(u64::from(d));
        }
    }
    total
}

pub fn parse_moof_track_timing(moof_box: &[u8], video_track_id: u32) -> Option<MoofTiming> {
    let hdr = mp4_box_header_len(moof_box)?;
    let moof_body = &moof_box[hdr..];
    let mut fallback: Option<MoofTiming> = None;

    for (kind, s, e) in mp4_box_children(moof_body) {
        if &kind != b"traf" {
            continue;
        }
        let traf = &moof_body[s..e];
        let mut tid: Option<u32> = None;
        let mut default_dur = 0u32;
        let mut tfdt: Option<u64> = None;

        for (tk, ts, te) in mp4_box_children(traf) {
            let sub = &traf[ts..te];
            if &tk == b"tfhd" {
                let (parsed_tid, parsed_default_dur) = parse_tfhd(sub);
                tid = parsed_tid;
                if let Some(d) = parsed_default_dur {
                    default_dur = d;
                }
            } else if &tk == b"tfdt" {
                let Some(&ver) = sub.first() else {
                    continue;
                };
                tfdt = if ver == 1 {
                    sub.get(4..12)
                        .and_then(|b| b.try_into().ok())
                        .map(u64::from_be_bytes)
                } else {
                    sub.get(4..8)
                        .and_then(|b| b.try_into().ok())
                        .map(|b| u64::from(u32::from_be_bytes(b)))
                };
            }
        }

        let Some(tfdt_ticks) = tfdt else {
            continue;
        };

        let mut duration_ticks = 0u64;
        for (tk, ts, te) in mp4_box_children(traf) {
            if &tk == b"trun" {
                duration_ticks =
                    duration_ticks.saturating_add(parse_trun_duration(&traf[ts..te], default_dur));
            }
        }

        let timing = MoofTiming {
            tfdt_ticks,
            duration_ticks,
        };
        if tid == Some(video_track_id) {
            return Some(timing);
        }
        if fallback.is_none() {
            fallback = Some(timing);
        }
    }
    fallback
}

pub fn parse_moof_track_tfdt(moof_box: &[u8], video_track_id: u32) -> Option<u64> {
    parse_moof_track_timing(moof_box, video_track_id).map(|t| t.tfdt_ticks)
}

pub fn patch_moof_sequence_number(moof_box: &mut [u8], seq_num: u32) {
    let Some(hdr) = mp4_box_header_len(moof_box) else {
        return;
    };
    let children = mp4_box_children(&moof_box[hdr..]);
    for (kind, s, e) in children {
        if &kind == b"mfhd" && e - s >= 8 {
            let abs = hdr + s;
            moof_box[abs + 4..abs + 8].copy_from_slice(&seq_num.to_be_bytes());
            return;
        }
    }
}

pub fn build_empty_fmp4_fragment(seq_num: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    // moof (24 B) = 8 B header + 16 B mfhd
    out.extend_from_slice(&24u32.to_be_bytes());
    out.extend_from_slice(b"moof");
    // mfhd (16 B) = 8 B header + 4 B version/flags + 4 B seq_num
    out.extend_from_slice(&16u32.to_be_bytes());
    out.extend_from_slice(b"mfhd");
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&seq_num.to_be_bytes());
    // mdat (8 B empty)
    out.extend_from_slice(&8u32.to_be_bytes());
    out.extend_from_slice(b"mdat");
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn box_wrap(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let len = (8 + body.len()) as u32;
        let mut out = len.to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn parse_moof_track_timing_sums_explicit_trun_sample_durations() {
        let mut tfhd = vec![0u8; 8];
        tfhd[4..8].copy_from_slice(&1u32.to_be_bytes());

        let mut tfdt = vec![1u8, 0, 0, 0];
        tfdt.extend_from_slice(&16_000u64.to_be_bytes());

        let mut trun = vec![0u8, 0x00, 0x03, 0x00];
        trun.extend_from_slice(&3u32.to_be_bytes());
        for (dur, sz) in [(667u32, 100u32), (667, 120), (666, 90)] {
            trun.extend_from_slice(&dur.to_be_bytes());
            trun.extend_from_slice(&sz.to_be_bytes());
        }

        let mut traf_body = box_wrap(b"tfhd", &tfhd);
        traf_body.extend_from_slice(&box_wrap(b"tfdt", &tfdt));
        traf_body.extend_from_slice(&box_wrap(b"trun", &trun));
        let moof = box_wrap(b"moof", &box_wrap(b"traf", &traf_body));

        assert_eq!(
            parse_moof_track_timing(&moof, 1),
            Some(MoofTiming {
                tfdt_ticks: 16_000,
                duration_ticks: 2_000,
            })
        );
    }

    #[test]
    fn parse_moof_track_timing_uses_tfhd_default_sample_duration_when_trun_omits_durations() {
        let mut tfhd = vec![0u8, 0x00, 0x00, 0x09];
        tfhd.extend_from_slice(&2u32.to_be_bytes());
        tfhd.extend_from_slice(&0u64.to_be_bytes());
        tfhd.extend_from_slice(&500u32.to_be_bytes());

        let mut tfdt = vec![0u8; 8];
        tfdt[4..8].copy_from_slice(&4_000u32.to_be_bytes());

        let mut trun = vec![0u8, 0x00, 0x02, 0x01];
        trun.extend_from_slice(&4u32.to_be_bytes());
        trun.extend_from_slice(&0u32.to_be_bytes());
        for sz in [10u32, 20, 30, 40] {
            trun.extend_from_slice(&sz.to_be_bytes());
        }

        let mut traf_body = box_wrap(b"tfhd", &tfhd);
        traf_body.extend_from_slice(&box_wrap(b"tfdt", &tfdt));
        traf_body.extend_from_slice(&box_wrap(b"trun", &trun));
        let moof = box_wrap(b"moof", &box_wrap(b"traf", &traf_body));

        assert_eq!(
            parse_moof_track_timing(&moof, 2),
            Some(MoofTiming {
                tfdt_ticks: 4_000,
                duration_ticks: 2_000,
            })
        );
    }

    #[test]
    fn parse_track_meta_extracts_audio_track_id_and_timescale() {
        let mut tkhd = vec![0u8; 16];
        tkhd[12..16].copy_from_slice(&3u32.to_be_bytes());
        let mut hdlr = vec![0u8; 12];
        hdlr[8..12].copy_from_slice(b"soun");
        let mut mdhd = vec![0u8; 16];
        mdhd[12..16].copy_from_slice(&48_000u32.to_be_bytes());
        let mut mdia = box_wrap(b"hdlr", &hdlr);
        mdia.extend_from_slice(&box_wrap(b"mdhd", &mdhd));
        let mut trak = box_wrap(b"tkhd", &tkhd);
        trak.extend_from_slice(&box_wrap(b"mdia", &mdia));
        let moov = box_wrap(b"moov", &box_wrap(b"trak", &trak));

        assert_eq!(parse_track_meta(&moov, b"soun"), Some((3, 48_000)));
        assert_eq!(parse_track_meta(&moov, b"vide"), None);
    }
}
