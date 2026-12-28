use std::collections::HashMap;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SeiHdrInfo {
    pub(crate) has_mastering_display_info: bool,
    pub(crate) has_content_light_level: bool,
}

impl SeiHdrInfo {
    pub(crate) fn is_complete(&self) -> bool {
        self.has_mastering_display_info && self.has_content_light_level
    }
}

pub(crate) fn is_ts_or_m2ts_path(path: &str) -> bool {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let ext = base
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(ext.as_str(), "m2ts" | "mts" | "ts")
}

pub(crate) fn scan_ts_hevc_hdr10(bytes: &[u8]) -> SeiHdrInfo {
    let Some((stride, ts_offset, first_sync)) = detect_ts_layout(bytes) else {
        return scan_annexb_hevc_sei(bytes);
    };

    let mut pmt_pid: Option<u16> = None;
    let mut hevc_pid: Option<u16> = None;
    let mut hevc_es = Vec::new();
    let mut fallback_es: HashMap<u16, Vec<u8>> = HashMap::new();
    let mut out = SeiHdrInfo::default();

    let mut pos = first_sync;
    while pos + stride <= bytes.len() {
        let pkt = &bytes[pos + ts_offset..pos + ts_offset + 188];
        pos += stride;
        if pkt[0] != 0x47 {
            continue;
        }
        let pusi = (pkt[1] & 0x40) != 0;
        let pid = (((pkt[1] & 0x1f) as u16) << 8) | (pkt[2] as u16);
        let afc = (pkt[3] >> 4) & 0x03;
        if (afc & 0x01) == 0 {
            continue;
        }
        let mut off = 4usize;
        if (afc & 0x02) != 0 {
            let afl = pkt[4] as usize;
            off = 5 + afl;
        }
        if off >= 188 {
            continue;
        }
        let payload = &pkt[off..188];

        if pid == 0x0000 && pmt_pid.is_none() {
            if let Some(found) = parse_pat_pmt_pid(payload, pusi) {
                pmt_pid = Some(found);
            }
            continue;
        }

        if Some(pid) == pmt_pid && hevc_pid.is_none() {
            if let Some(found) = parse_pmt_hevc_pid(payload, pusi) {
                hevc_pid = Some(found);
                if let Some(existing) = fallback_es.remove(&found) {
                    hevc_es.extend_from_slice(&existing);
                }
                fallback_es.clear();
            }
            continue;
        }

        if Some(pid) == hevc_pid {
            append_pes_payload(payload, pusi, &mut hevc_es);
            if hevc_es.len() >= 128 * 1024 {
                merge_sei(&mut out, scan_annexb_hevc_sei(&hevc_es));
                if out.is_complete() {
                    return out;
                }
                let keep_from = hevc_es.len().saturating_sub(4);
                hevc_es.drain(..keep_from);
            }
        } else if hevc_pid.is_none() && fallback_es.len() < 8 {
            let is_video_pes = pusi
                && payload.len() >= 9
                && payload[0] == 0x00
                && payload[1] == 0x00
                && payload[2] == 0x01
                && (payload[3] & 0xF0) == 0xE0;
            if is_video_pes || fallback_es.contains_key(&pid) {
                let buf = fallback_es.entry(pid).or_default();
                if buf.len() < 512 * 1024 {
                    append_pes_payload(payload, pusi, buf);
                }
            }
        }
    }

    if !hevc_es.is_empty() {
        merge_sei(&mut out, scan_annexb_hevc_sei(&hevc_es));
    } else if hevc_pid.is_none() {
        for buf in fallback_es.values() {
            merge_sei(&mut out, scan_annexb_hevc_sei(buf));
            if out.is_complete() {
                break;
            }
        }
    }

    out
}

fn merge_sei(dst: &mut SeiHdrInfo, src: SeiHdrInfo) {
    dst.has_mastering_display_info |= src.has_mastering_display_info;
    dst.has_content_light_level |= src.has_content_light_level;
}

fn has_sync_run(data: &[u8], offset: usize, packet_size: usize, sync_offset: usize) -> bool {
    let base = offset + sync_offset;
    data.get(base) == Some(&0x47)
        && data.get(base + packet_size) == Some(&0x47)
        && data.get(base + packet_size * 2) == Some(&0x47)
}

fn detect_ts_layout(bytes: &[u8]) -> Option<(usize, usize, usize)> {
    if bytes.len() >= 384 + 192 {
        for off in 0..192 {
            if has_sync_run(bytes, off, 192, 4) {
                return Some((192, 4, off));
            }
            if has_sync_run(bytes, off, 188, 0) {
                return Some((188, 0, off));
            }
        }
    }
    if bytes.len() >= 384 && bytes.get(4) == Some(&0x47) && bytes.get(196) == Some(&0x47) {
        return Some((192, 4, 0));
    }
    if bytes.len() >= 376 && bytes[0] == 0x47 && bytes[188] == 0x47 {
        return Some((188, 0, 0));
    }
    None
}

fn parse_pat_pmt_pid(payload: &[u8], pusi: bool) -> Option<u16> {
    if !pusi || payload.is_empty() {
        return None;
    }
    let ptr = payload[0] as usize;
    let sec = payload.get(1 + ptr..)?;
    if sec.len() < 12 || sec[0] != 0x00 {
        return None;
    }
    let section_len = (((sec[1] & 0x0f) as usize) << 8) | (sec[2] as usize);
    let end = (3 + section_len).min(sec.len()).saturating_sub(4);
    let mut i = 8usize;
    while i + 4 <= end {
        let prog_num = ((sec[i] as u16) << 8) | (sec[i + 1] as u16);
        let pid = (((sec[i + 2] & 0x1f) as u16) << 8) | (sec[i + 3] as u16);
        if prog_num != 0 && pid != 0 {
            return Some(pid);
        }
        i += 4;
    }
    None
}

fn parse_pmt_hevc_pid(payload: &[u8], pusi: bool) -> Option<u16> {
    if !pusi || payload.is_empty() {
        return None;
    }
    let ptr = payload[0] as usize;
    let sec = payload.get(1 + ptr..)?;
    if sec.len() < 16 || sec[0] != 0x02 {
        return None;
    }
    let section_len = (((sec[1] & 0x0f) as usize) << 8) | (sec[2] as usize);
    let end = (3 + section_len).min(sec.len()).saturating_sub(4);
    let prog_info_len = (((sec[10] & 0x0f) as usize) << 8) | (sec[11] as usize);
    let mut i = 12 + prog_info_len;
    while i + 5 <= end {
        let stream_type = sec[i];
        let elem_pid = (((sec[i + 1] & 0x1f) as u16) << 8) | (sec[i + 2] as u16);
        let es_info_len = (((sec[i + 3] & 0x0f) as usize) << 8) | (sec[i + 4] as usize);
        if stream_type == 0x24 && elem_pid != 0 {
            return Some(elem_pid);
        }
        i += 5 + es_info_len;
    }
    None
}

fn append_pes_payload(payload: &[u8], pusi: bool, out: &mut Vec<u8>) {
    if pusi && payload.len() >= 9 && payload[0] == 0x00 && payload[1] == 0x00 && payload[2] == 0x01
    {
        let pes_hdr_len = payload[8] as usize;
        let es_start = 9 + pes_hdr_len;
        if es_start < payload.len() {
            out.extend_from_slice(&payload[es_start..]);
        }
    } else if !pusi {
        out.extend_from_slice(payload);
    }
}

pub(crate) fn scan_annexb_hevc_sei(es: &[u8]) -> SeiHdrInfo {
    let mut out = SeiHdrInfo::default();
    let mut i = 0usize;
    let mut nal_start: Option<usize> = None;

    while i + 2 < es.len() {
        let sc_len =
            if i + 3 < es.len() && es[i] == 0 && es[i + 1] == 0 && es[i + 2] == 0 && es[i + 3] == 1
            {
                4
            } else if es[i] == 0 && es[i + 1] == 0 && es[i + 2] == 1 {
                3
            } else {
                i += 1;
                continue;
            };

        if let Some(start) = nal_start {
            inspect_hevc_nal(&es[start..i], &mut out);
            if out.is_complete() {
                return out;
            }
        }
        nal_start = Some(i + sc_len);
        i += sc_len;
    }

    if let Some(start) = nal_start {
        if start < es.len() {
            inspect_hevc_nal(&es[start..], &mut out);
        }
    }
    out
}

fn inspect_hevc_nal(nal: &[u8], out: &mut SeiHdrInfo) {
    if nal.len() < 3 {
        return;
    }
    let nal_unit_type = (nal[0] >> 1) & 0x3f;
    // HEVC PREFIX_SEI_NUT = 39.
    if nal_unit_type != 39 {
        return;
    }
    let rbsp = strip_emulation_prevention(&nal[2..]);
    parse_sei_messages(&rbsp, out);
}

fn strip_emulation_prevention(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if i + 2 < raw.len() && raw[i] == 0x00 && raw[i + 1] == 0x00 && raw[i + 2] == 0x03 {
            out.push(0x00);
            out.push(0x00);
            i += 3;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    out
}

fn parse_sei_messages(rbsp: &[u8], out: &mut SeiHdrInfo) {
    let mut pos = 0usize;
    while pos < rbsp.len() {
        if rbsp[pos] == 0x80 && rbsp[pos + 1..].iter().all(|&b| b == 0) {
            break;
        }
        let Some(payload_type) = read_ff_sum(rbsp, &mut pos) else {
            break;
        };
        let Some(payload_size) = read_ff_sum(rbsp, &mut pos) else {
            break;
        };
        if pos.saturating_add(payload_size) > rbsp.len() {
            break;
        }
        match payload_type {
            137 if payload_size >= 24 => out.has_mastering_display_info = true,
            144 if payload_size >= 4 => out.has_content_light_level = true,
            _ => {}
        }
        pos += payload_size;
        if out.is_complete() {
            break;
        }
    }
}

fn read_ff_sum(data: &[u8], pos: &mut usize) -> Option<usize> {
    let mut total = 0usize;
    loop {
        let &b = data.get(*pos)?;
        *pos += 1;
        total = total.saturating_add(b as usize);
        if b != 0xff {
            return Some(total);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn build_hevc_prefix_sei_nal() -> Vec<u8> {
        let mut nal = Vec::new();
        // Start code + HEVC PREFIX_SEI_NUT (39 << 1 = 0x4e, nuh_temporal_id_plus1 = 1)
        nal.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x4e, 0x01]);
        // payloadType = 137 (mastering_display_colour_volume), payloadSize = 24
        nal.push(137);
        nal.push(24);
        // Include an emulation-prevention sequence (00 00 03 00) to verify RBSP unescaping.
        nal.extend_from_slice(&[0x33, 0xC2, 0x86, 0xC4, 0x1D, 0x4C, 0x0B, 0xB8]);
        nal.extend_from_slice(&[0x84, 0xD0, 0x3E, 0x80, 0x3D, 0x13, 0x40, 0x42]);
        nal.extend_from_slice(&[0x00, 0x98, 0x96, 0x80, 0x00, 0x00, 0x03, 0x00, 0x01]);
        // payloadType = 144 (content_light_level_info), payloadSize = 4 (MaxCLL=1000, MaxFALL=400)
        nal.push(144);
        nal.push(4);
        nal.extend_from_slice(&[0x03, 0xE8, 0x01, 0x90]);
        // RBSP trailing bits
        nal.push(0x80);
        nal
    }

    fn ts_packet(pid: u16, pusi: bool, payload: &[u8]) -> [u8; 188] {
        let mut pkt = [0xffu8; 188];
        pkt[0] = 0x47;
        pkt[1] = (if pusi { 0x40 } else { 0x00 }) | (((pid >> 8) as u8) & 0x1f);
        pkt[2] = (pid & 0xff) as u8;
        pkt[3] = 0x10;
        let take = payload.len().min(184);
        pkt[4..4 + take].copy_from_slice(&payload[..take]);
        pkt
    }

    fn build_pat_section(pmt_pid: u16) -> Vec<u8> {
        let mut sec = vec![
            0x00, // pointer_field
            0x00, // table_id = PAT
            0xB0,
            13, // section_length = 13 (5 header + 4 entry + 4 crc)
            0x00,
            0x01,
            0xC1,
            0x00,
            0x00,
            0x00,
            0x01, // program_number = 1
            0xE0 | (((pmt_pid >> 8) as u8) & 0x1f),
            (pmt_pid & 0xff) as u8,
        ];
        sec.extend_from_slice(&[0, 0, 0, 0]); // CRC placeholder
        sec
    }

    fn build_pmt_section(hevc_pid: u16) -> Vec<u8> {
        let mut sec = vec![
            0x00, // pointer_field
            0x02, // table_id = PMT
            0xB0,
            18, // section_length = 18 (9 header + 5 stream + 4 crc)
            0x00,
            0x01,
            0xC1,
            0x00,
            0x00,
            0xE0 | (((hevc_pid >> 8) as u8) & 0x1f),
            (hevc_pid & 0xff) as u8,
            0xF0,
            0x00, // program_info_length = 0
            0x24, // stream_type = HEVC
            0xE0 | (((hevc_pid >> 8) as u8) & 0x1f),
            (hevc_pid & 0xff) as u8,
            0xF0,
            0x00, // ES_info_length = 0
        ];
        sec.extend_from_slice(&[0, 0, 0, 0]);
        sec
    }

    fn build_pes_video(es: &[u8]) -> Vec<u8> {
        let mut pes = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x00, 0x00];
        pes.extend_from_slice(es);
        pes
    }

    #[test]
    fn extracts_hevc_hdr10_sei_from_188_byte_ts_and_192_byte_bdav_m2ts() {
        let sei_nal = build_hevc_prefix_sei_nal();
        let pes = build_pes_video(&sei_nal);
        let pat = ts_packet(0x0000, true, &build_pat_section(0x0100));
        let pmt = ts_packet(0x0100, true, &build_pmt_section(0x1011));
        let vid = ts_packet(0x1011, true, &pes);

        // 188-byte TS
        let mut ts_buf = Vec::new();
        ts_buf.extend_from_slice(&pat);
        ts_buf.extend_from_slice(&pmt);
        ts_buf.extend_from_slice(&vid);
        let ts_info = scan_ts_hevc_hdr10(&ts_buf);
        assert!(ts_info.has_mastering_display_info);
        assert!(ts_info.has_content_light_level);

        // 192-byte BDAV M2TS (4-byte arrival timestamp + 188-byte TS packet)
        let mut m2ts_buf = Vec::new();
        for pkt in [pat, pmt, vid] {
            m2ts_buf.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            m2ts_buf.extend_from_slice(&pkt);
        }
        let m2ts_info = scan_ts_hevc_hdr10(&m2ts_buf);
        assert!(m2ts_info.has_mastering_display_info);
        assert!(m2ts_info.has_content_light_level);
    }

    #[test]
    fn non_hdr_annexb_returns_false_for_both_flags() {
        let vps_only = [0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01];
        let info = scan_ts_hevc_hdr10(&vps_only);
        assert!(!info.has_mastering_display_info);
        assert!(!info.has_content_light_level);
    }
}
