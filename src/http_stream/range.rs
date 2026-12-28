#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ByteRange {
    pub(super) start: u64,
    pub(super) end_inclusive: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ParsedRange {
    None,
    Single(ByteRange),
    Invalid,
    NoOverlap,
}

pub(super) fn parse_single_byte_range(header: Option<&str>, total_size: u64) -> ParsedRange {
    let Some(raw) = header.map(str::trim).filter(|s| !s.is_empty()) else {
        return ParsedRange::None;
    };
    let Some(spec) = raw
        .strip_prefix("bytes=")
        .or_else(|| raw.strip_prefix("BYTES="))
    else {
        return ParsedRange::Invalid;
    };
    // Multi-range requests fall back to full 200 per single-range policy.
    if spec.contains(',') {
        return ParsedRange::None;
    }
    let spec = spec.trim();
    let Some((first_raw, last_raw)) = spec.split_once('-') else {
        return ParsedRange::Invalid;
    };
    let first = first_raw.trim();
    let last = last_raw.trim();

    if first.is_empty() {
        let Ok(suffix) = last.parse::<u64>() else {
            return ParsedRange::Invalid;
        };
        if total_size == 0 || suffix == 0 {
            return ParsedRange::NoOverlap;
        }
        let take = suffix.min(total_size);
        return ParsedRange::Single(ByteRange {
            start: total_size - take,
            end_inclusive: total_size - 1,
        });
    }

    let Ok(start) = first.parse::<u64>() else {
        return ParsedRange::Invalid;
    };
    if start >= total_size {
        return ParsedRange::NoOverlap;
    }

    let end_inclusive = if last.is_empty() {
        total_size - 1
    } else {
        let Ok(end) = last.parse::<u64>() else {
            return ParsedRange::Invalid;
        };
        if end < start {
            return ParsedRange::Invalid;
        }
        end.min(total_size - 1)
    };

    ParsedRange::Single(ByteRange {
        start,
        end_inclusive,
    })
}

pub(super) fn hint_first_offset(header: Option<&str>) -> (i64, bool) {
    let Some(raw) = header.map(str::trim).filter(|s| !s.is_empty()) else {
        return (0, false);
    };
    let Some(spec) = raw
        .strip_prefix("bytes=")
        .or_else(|| raw.strip_prefix("BYTES="))
    else {
        return (0, true);
    };
    if spec.contains(',') {
        return (0, true);
    }
    let Some((first_raw, last_raw)) = spec.trim().split_once('-') else {
        return (0, true);
    };
    let first = first_raw.trim();
    if first.is_empty() {
        let Ok(suffix) = last_raw.trim().parse::<u64>() else {
            return (0, true);
        };
        if suffix == 0 {
            return (0, true);
        }
        return (-(suffix.min(i64::MAX as u64) as i64), true);
    }
    let Ok(start) = first.parse::<u64>() else {
        return (0, true);
    };
    (start.min(i64::MAX as u64) as i64, true)
}

pub(crate) fn content_type_for_path(path: &str) -> &'static str {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let ext = base
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mkv" => "video/x-matroska",
        "mp4" | "m4v" => "video/mp4",
        "avi" => "video/x-msvideo",
        "ts" | "m2ts" => "video/mp2t",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "ogg" => "audio/ogg",
        "srt" => "text/plain; charset=utf-8",
        "vtt" => "text/vtt; charset=utf-8",
        "avif" => "image/avif",
        "css" => "text/css; charset=utf-8",
        "gif" => "image/gif",
        "jpeg" | "jpg" => "image/jpeg",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "webp" => "image/webp",
        // Active web/script formats inside untrusted torrents must download inertly instead of executing inline.
        "htm" | "html" | "js" | "mjs" | "svg" | "wasm" | "xml" => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn byte_range_parser_handles_open_closed_suffix_and_invalid_ranges() {
        assert_eq!(parse_single_byte_range(None, 100), ParsedRange::None);
        assert_eq!(
            parse_single_byte_range(Some("bytes=0-9"), 100),
            ParsedRange::Single(ByteRange {
                start: 0,
                end_inclusive: 9
            })
        );
        assert_eq!(
            parse_single_byte_range(Some("bytes=90-999"), 100),
            ParsedRange::Single(ByteRange {
                start: 90,
                end_inclusive: 99
            })
        );
        assert_eq!(
            parse_single_byte_range(Some("bytes=50-"), 100),
            ParsedRange::Single(ByteRange {
                start: 50,
                end_inclusive: 99
            })
        );
        assert_eq!(
            parse_single_byte_range(Some("bytes=-16"), 100),
            ParsedRange::Single(ByteRange {
                start: 84,
                end_inclusive: 99
            })
        );
        assert_eq!(
            parse_single_byte_range(Some("bytes=100-110"), 100),
            ParsedRange::NoOverlap
        );
        assert_eq!(
            parse_single_byte_range(Some("bytes=20-10"), 100),
            ParsedRange::Invalid
        );
        assert_eq!(
            parse_single_byte_range(Some("items=0-5"), 100),
            ParsedRange::Invalid
        );
    }

    #[test]
    fn content_type_maps_media_extensions() {
        assert_eq!(content_type_for_path("Movie.mkv"), "video/x-matroska");
        assert_eq!(content_type_for_path("Movie.mp4"), "video/mp4");
        assert_eq!(content_type_for_path("BDMV/00000.m2ts"), "video/mp2t");
        assert_eq!(
            content_type_for_path("unknown.bin"),
            "application/octet-stream"
        );
    }

    #[test]
    fn hint_first_offset_extracts_positive_and_suffix_offsets() {
        assert_eq!(hint_first_offset(None), (0, false));
        assert_eq!(hint_first_offset(Some("bytes=0-1023")), (0, true));
        assert_eq!(hint_first_offset(Some("bytes=4096-")), (4096, true));
        assert_eq!(hint_first_offset(Some("bytes=-65536")), (-65536, true));
        assert_eq!(hint_first_offset(Some("bytes=bad")), (0, true));
    }
}
