use super::{ByteSource, MAX_MOOV_BYTES};

const MAX_MP4_TOP_BOXES: usize = 64;

pub(super) fn looks_like_mp4(head: &[u8]) -> bool {
    let Some((_, kind, _)) = read_mp4_box_header(head, 0) else {
        return false;
    };
    matches!(
        &kind,
        b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip"
    )
}

pub(super) async fn parse_mp4_keyframes_from_source<S: ByteSource + ?Sized>(
    source: &S,
    head: &[u8],
) -> Option<(Vec<f64>, Option<f64>)> {
    let mut offset = 0u64;
    for _ in 0..MAX_MP4_TOP_BOXES {
        let head_pos = usize::try_from(offset)
            .ok()
            .filter(|&pos| pos.checked_add(16).is_some_and(|end| end <= head.len()));
        let (hdr_len, kind, box_size) = if let Some(pos) = head_pos {
            read_mp4_box_header(head, pos)?
        } else {
            let hdr_buf = source.read_range(offset, offset.checked_add(15)?).await?;
            read_mp4_box_header(&hdr_buf, 0)?
        };
        if box_size < hdr_len as u64 {
            return None;
        }
        let body_len = box_size - hdr_len as u64;
        if &kind == b"moov" {
            if body_len == 0 || body_len > MAX_MOOV_BYTES {
                return None;
            }
            let body_start = offset.checked_add(hdr_len as u64)?;
            let body_end_excl = body_start.checked_add(body_len)?;
            if body_end_excl <= head.len() as u64 {
                let in_head = head
                    .get(usize::try_from(body_start).ok()?..usize::try_from(body_end_excl).ok()?)?;
                return parse_mp4_moov(in_head);
            }
            let moov_body = source.read_range(body_start, body_end_excl - 1).await?;
            return parse_mp4_moov(&moov_body);
        }
        offset = offset.checked_add(box_size)?;
    }
    None
}

fn read_mp4_box_header(buf: &[u8], pos: usize) -> Option<(usize, [u8; 4], u64)> {
    let hdr = buf.get(pos..pos.checked_add(8)?)?;
    let sz32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
    if sz32 == 1 {
        let ext = buf.get(pos.checked_add(8)?..pos.checked_add(16)?)?;
        let sz64 = u64::from_be_bytes([
            ext[0], ext[1], ext[2], ext[3], ext[4], ext[5], ext[6], ext[7],
        ]);
        return (sz64 >= 16).then_some((16, kind, sz64));
    }
    if sz32 < 8 {
        return None;
    }
    Some((8, kind, u64::from(sz32)))
}

fn iter_mp4_children(buf: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let Some((hdr, kind, box_size)) = read_mp4_box_header(buf, pos) else {
            break;
        };
        let Ok(sz) = usize::try_from(box_size) else {
            break;
        };
        let Some(end) = pos.checked_add(sz) else {
            break;
        };
        let Some(body) = pos.checked_add(hdr).and_then(|start| buf.get(start..end)) else {
            break;
        };
        out.push((kind, body));
        pos = end;
    }
    out
}

fn find_mp4_child<'a>(buf: &'a [u8], wanted: &[u8; 4]) -> Option<&'a [u8]> {
    iter_mp4_children(buf)
        .into_iter()
        .find(|(k, _)| k == wanted)
        .map(|(_, body)| body)
}

fn parse_mp4_moov(moov_body: &[u8]) -> Option<(Vec<f64>, Option<f64>)> {
    let duration_sec = find_mp4_child(moov_body, b"mvhd").and_then(parse_mp4_mvhd_duration);

    for (kind, trak_body) in iter_mp4_children(moov_body) {
        if &kind != b"trak" {
            continue;
        }
        let Some(mdia) = find_mp4_child(trak_body, b"mdia") else {
            continue;
        };
        let Some(hdlr) = find_mp4_child(mdia, b"hdlr") else {
            continue;
        };
        if hdlr.get(8..12) != Some(b"vide".as_slice()) {
            continue;
        }
        let Some(timescale) = find_mp4_child(mdia, b"mdhd")
            .and_then(parse_mp4_mdhd_timescale)
            .filter(|&ts| ts > 0)
        else {
            continue;
        };
        let Some(stbl) = find_mp4_child(mdia, b"minf").and_then(|m| find_mp4_child(m, b"stbl"))
        else {
            continue;
        };
        let Some(stts_body) = find_mp4_child(stbl, b"stts") else {
            continue;
        };
        let Some(stss_body) = find_mp4_child(stbl, b"stss") else {
            return Some((Vec::new(), duration_sec));
        };
        let keyframes = compute_mp4_sync_times(stts_body, stss_body, timescale)?;
        return Some((keyframes, duration_sec));
    }
    None
}

fn parse_mp4_mvhd_duration(body: &[u8]) -> Option<f64> {
    match *body.first()? {
        0 => {
            let ts = u32::from_be_bytes(body.get(12..16)?.try_into().ok()?);
            let dur = u32::from_be_bytes(body.get(16..20)?.try_into().ok()?);
            (ts != 0 && dur != 0).then(|| f64::from(dur) / f64::from(ts))
        }
        1 => {
            let ts = u32::from_be_bytes(body.get(20..24)?.try_into().ok()?);
            let dur = u64::from_be_bytes(body.get(24..32)?.try_into().ok()?);
            (ts != 0 && dur != 0).then(|| (dur as f64) / f64::from(ts))
        }
        _ => None,
    }
}

fn parse_mp4_mdhd_timescale(body: &[u8]) -> Option<u32> {
    match *body.first()? {
        0 => Some(u32::from_be_bytes(body.get(12..16)?.try_into().ok()?)),
        1 => Some(u32::from_be_bytes(body.get(20..24)?.try_into().ok()?)),
        _ => None,
    }
}

fn table_fits(entries_len: usize, count: usize, entry_len: usize) -> bool {
    count <= entries_len / entry_len
}

fn compute_mp4_sync_times(stts: &[u8], stss: &[u8], timescale: u32) -> Option<Vec<f64>> {
    let stts_count = usize::try_from(u32::from_be_bytes(stts.get(4..8)?.try_into().ok()?)).ok()?;
    let stts_entries = stts.get(8..)?;
    if !table_fits(stts_entries.len(), stts_count, 8) {
        return None;
    }
    let stss_count = usize::try_from(u32::from_be_bytes(stss.get(4..8)?.try_into().ok()?)).ok()?;
    let stss_entries = stss.get(8..)?;
    if !table_fits(stss_entries.len(), stss_count, 4) {
        return None;
    }

    let mut sync_samples = Vec::with_capacity(stss_count);
    for entry in stss_entries.as_chunks::<4>().0.iter().take(stss_count) {
        let sample_num = u32::from_be_bytes(*entry);
        if sample_num >= 1 {
            sync_samples.push(sample_num);
        }
    }
    sync_samples.sort_unstable();
    sync_samples.dedup();
    if sync_samples.is_empty() {
        return None;
    }

    let mut times = Vec::with_capacity(sync_samples.len());
    let (mut cur_sample, mut cur_ticks, mut k) = (1u64, 0u64, 0usize);
    let ts_f64 = f64::from(timescale);

    for &[c0, c1, c2, c3, d0, d1, d2, d3] in stts_entries.as_chunks::<8>().0.iter().take(stts_count)
    {
        if k >= sync_samples.len() {
            break;
        }
        let count = u64::from(u32::from_be_bytes([c0, c1, c2, c3]));
        let delta = u64::from(u32::from_be_bytes([d0, d1, d2, d3]));
        let end_excl = cur_sample.saturating_add(count);

        while k < sync_samples.len() {
            let target = u64::from(sync_samples[k]);
            if target >= end_excl {
                break;
            }
            if target >= cur_sample {
                let ticks = cur_ticks.saturating_add((target - cur_sample).saturating_mul(delta));
                times.push((ticks as f64) / ts_f64);
            }
            k += 1;
        }

        cur_ticks = cur_ticks.saturating_add(count.saturating_mul(delta));
        cur_sample = end_excl;
    }

    Some(times)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let len = (8 + body.len()) as u32;
        let mut out = len.to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn parses_synthetic_mp4_moov_stss_sync_times() {
        let mut mvhd_body = vec![0u8; 100];
        mvhd_body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd_body[16..20].copy_from_slice(&8500u32.to_be_bytes());
        let mut mdhd_body = vec![0u8; 24];
        mdhd_body[12..16].copy_from_slice(&24000u32.to_be_bytes());
        let mut hdlr_body = vec![0u8; 24];
        hdlr_body[8..12].copy_from_slice(b"vide");
        let mut stts_body = vec![0u8; 16];
        stts_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        stts_body[8..12].copy_from_slice(&204u32.to_be_bytes());
        stts_body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        let mut stss_body = vec![0u8; 20];
        stss_body[4..8].copy_from_slice(&3u32.to_be_bytes());
        stss_body[8..12].copy_from_slice(&1u32.to_be_bytes());
        stss_body[12..16].copy_from_slice(&49u32.to_be_bytes());
        stss_body[16..20].copy_from_slice(&145u32.to_be_bytes());

        let mut stbl_body = mp4_box(b"stts", &stts_body);
        stbl_body.extend_from_slice(&mp4_box(b"stss", &stss_body));
        let minf = mp4_box(b"minf", &mp4_box(b"stbl", &stbl_body));
        let mut mdia_body = mp4_box(b"mdhd", &mdhd_body);
        mdia_body.extend_from_slice(&mp4_box(b"hdlr", &hdlr_body));
        mdia_body.extend_from_slice(&minf);
        let mut moov_body = mp4_box(b"mvhd", &mvhd_body);
        moov_body.extend_from_slice(&mp4_box(b"trak", &mp4_box(b"mdia", &mdia_body)));
        let (kfs, dur) = parse_mp4_moov(&moov_body).unwrap();
        assert_eq!(dur, Some(8.5));
        assert_eq!(kfs, vec![0.0, 2.0, 6.0]);
    }
}
