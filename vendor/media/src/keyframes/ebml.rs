pub(super) fn next_ebml_sized_elem(buf: &[u8], pos: usize) -> Option<(u32, &[u8], usize)> {
    let (id, hdr, size_opt) = read_ebml_elem(buf, pos)?;
    let sz = usize::try_from(size_opt?).ok()?;
    let body_start = pos.checked_add(hdr)?;
    let body_end = body_start.checked_add(sz)?;
    Some((id, buf.get(body_start..body_end)?, body_end))
}

pub(super) fn ebml_slice_end(buf: &[u8], body_start: usize, size_opt: Option<u64>) -> usize {
    let Some(sz) = size_opt.and_then(|s| usize::try_from(s).ok()) else {
        return buf.len();
    };
    body_start.saturating_add(sz).min(buf.len())
}

pub(super) fn read_ebml_elem(buf: &[u8], pos: usize) -> Option<(u32, usize, Option<u64>)> {
    let (id, id_len) = read_ebml_id(buf, pos)?;
    let (size_opt, size_len) = read_ebml_size(buf, pos.checked_add(id_len)?)?;
    Some((id, id_len + size_len, size_opt))
}

fn read_ebml_id(buf: &[u8], pos: usize) -> Option<(u32, usize)> {
    let b0 = *buf.get(pos)?;
    if b0 == 0 {
        return None;
    }
    let lz = b0.leading_zeros() as usize;
    if lz > 3 {
        return None;
    }
    let len = lz + 1;
    let slice = buf.get(pos..pos.checked_add(len)?)?;
    let mut id = 0u32;
    for &b in slice {
        id = (id << 8) | u32::from(b);
    }
    Some((id, len))
}

fn read_ebml_size(buf: &[u8], pos: usize) -> Option<(Option<u64>, usize)> {
    let b0 = *buf.get(pos)?;
    if b0 == 0 {
        return None;
    }
    let lz = b0.leading_zeros() as usize;
    if lz > 7 {
        return None;
    }
    let len = lz + 1;
    let slice = buf.get(pos..pos.checked_add(len)?)?;
    let mask = if lz == 7 { 0 } else { (1u8 << (7 - lz)) - 1 };
    let mut val = u64::from(b0 & mask);
    for &b in &slice[1..] {
        val = (val << 8) | u64::from(b);
    }
    let all_ones = (1u64 << (7 * len)) - 1;
    Some((if val == all_ones { None } else { Some(val) }, len))
}

pub(super) fn read_ebml_uint(slice: &[u8]) -> Option<u64> {
    if slice.len() > 8 {
        return None;
    }
    Some(slice.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b)))
}

pub(super) fn read_ebml_float(slice: &[u8]) -> Option<f64> {
    match slice.len() {
        4 => Some(f64::from(f32::from_be_bytes(slice.try_into().ok()?))),
        8 => Some(f64::from_be_bytes(slice.try_into().ok()?)),
        _ => None,
    }
}
