use serde_json::{Map, Value};

#[derive(Default)]
pub(super) struct JacredInfoMeta {
    pub(super) quality: Option<u32>,
    pub(super) dynamic_range: Option<String>,
    pub(super) voices: Option<Vec<String>>,
    pub(super) size_bytes: Option<u64>,
}

pub(super) fn parse_size_text(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let num_end = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == ','))
        .unwrap_or(trimmed.len());
    if num_end == 0 {
        return None;
    }
    let num_str = trimmed.get(..num_end)?.replace(',', ".");
    let val: f64 = num_str.parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    let unit = trimmed.get(num_end..)?.trim().to_lowercase();
    let mult: f64 = match unit.as_str() {
        "b" | "б" | "" => 1.0,
        "kb" | "kib" | "кб" => 1024.0,
        "mb" | "mib" | "мб" => 1024.0 * 1024.0,
        "gb" | "gib" | "гб" => 1024.0 * 1024.0 * 1024.0,
        "tb" | "tib" | "тб" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    let bytes = (val * mult).round();
    if !bytes.is_finite() || bytes <= 0.0 || bytes > (u64::MAX as f64) {
        return None;
    }
    Some(bytes as u64)
}

pub(super) fn extract_magnet_xl(magnet: &str) -> Option<u64> {
    let (_, query) = magnet.split_once('?')?;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k.eq_ignore_ascii_case("xl") {
            if let Ok(n) = v.trim().parse::<u64>() {
                if n > 0 {
                    return Some(n);
                }
            }
        }
    }
    None
}

pub(crate) fn extract_magnet_dn(magnet: &str) -> Option<String> {
    let (_, query) = magnet.split_once('?')?;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k.eq_ignore_ascii_case("dn") {
            let clean = v.trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }
    None
}

fn bucket_quality(raw: u64) -> Option<u32> {
    if !(360..=4320).contains(&raw) {
        return None;
    }
    let q = match raw {
        2000..=4320 => 2160,
        1400..=1999 => 1440,
        1000..=1399 => 1080,
        700..=999 => 720,
        400..=699 => 480,
        _ => raw as u32,
    };
    Some(q)
}

pub(super) fn parse_jacred_info(entry: &Map<String, Value>) -> JacredInfoMeta {
    let Some(info) = entry.get("info").and_then(Value::as_object) else {
        return JacredInfoMeta::default();
    };
    let quality = info
        .get("quality")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .and_then(bucket_quality);

    let dynamic_range = info
        .get("videotype")
        .and_then(Value::as_str)
        .and_then(|raw| match raw.trim().to_ascii_lowercase().as_str() {
            "dolby_vision" | "dolbyvision" | "dv" => Some("DV".to_string()),
            "hdr10+" | "hdr10" | "hdr" => Some("HDR10".to_string()),
            "hlg" => Some("HLG".to_string()),
            "sdr" => Some("SDR".to_string()),
            _ => None,
        });

    let voices = info
        .get("voices")
        .and_then(Value::as_array)
        .and_then(|arr| {
            let mut out = Vec::new();
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    let owned = s.to_string();
                    if !out.contains(&owned) {
                        out.push(owned);
                        if out.len() >= 16 {
                            break;
                        }
                    }
                }
            }
            (!out.is_empty()).then_some(out)
        });

    let size_bytes = info
        .get("sizeName")
        .and_then(Value::as_str)
        .and_then(parse_size_text);

    JacredInfoMeta {
        quality,
        dynamic_range,
        voices,
        size_bytes,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_size_text_and_magnet_params() {
        assert_eq!(parse_size_text("2.74 GB"), Some(2_942_052_598));
        assert_eq!(parse_size_text("850 MB"), Some(891_289_600));
        assert_eq!(parse_size_text("12,1 ГБ"), Some(12_992_276_070));
        assert_eq!(parse_size_text("0 GB"), None);
        assert_eq!(parse_size_text("bad"), None);

        let mag = "magnet:?xt=urn:btih:4539935AD2C87E4C8201776F1B0902EE26BD26A9&xl=2936815616&dn=You.Can.See.Everything.2026.1080p.WEB-DL.mkv";
        assert_eq!(extract_magnet_xl(mag), Some(2_936_815_616));
        assert_eq!(
            extract_magnet_dn(mag).as_deref(),
            Some("You.Can.See.Everything.2026.1080p.WEB-DL.mkv")
        );
    }

    #[test]
    fn parses_jacred_info_object() {
        let val = json!({
            "info": {
                "quality": 480,
                "videotype": "sdr",
                "voices": ["MVO", "Original"],
                "sizeName": "2.74 GB"
            }
        });
        let parsed = parse_jacred_info(val.as_object().unwrap());
        assert_eq!(parsed.quality, Some(480));
        assert_eq!(parsed.dynamic_range.as_deref(), Some("SDR"));
        assert_eq!(
            parsed.voices.as_deref(),
            Some(&["MVO".to_string(), "Original".to_string()][..])
        );
        assert_eq!(parsed.size_bytes, Some(2_942_052_598));
    }
}
