#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeSpec {
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeOutcome {
    Full,
    Partial(RangeSpec),
    Unsatisfiable,
}

/// Parses a single HTTP `Range: bytes=...` header using Protocol v1 semantics:
/// multi-range, non-`bytes` units, or inverted bounds fall back to `Full`.
pub fn parse_range(header: Option<&str>, size: u64) -> RangeOutcome {
    let Some(raw) = header.map(str::trim).filter(|s| !s.is_empty()) else {
        return RangeOutcome::Full;
    };
    let Some(eq_idx) = raw.find('=') else {
        return RangeOutcome::Full;
    };
    let Some((unit, spec)) = raw
        .split_at(eq_idx)
        .0
        .trim()
        .eq_ignore_ascii_case("bytes")
        .then(|| {
            let rest = raw.get(eq_idx + 1..).unwrap_or("").trim();
            ("bytes", rest)
        })
    else {
        return RangeOutcome::Full;
    };
    let _ = unit;

    let Some(dash_idx) = spec.find('-') else {
        return RangeOutcome::Full;
    };
    let left = spec.get(..dash_idx).unwrap_or("");
    let right = spec.get(dash_idx + 1..).unwrap_or("");
    if right.contains('-') || right.contains(',') || left.contains(',') {
        return RangeOutcome::Full;
    }

    let start_opt = parse_digits(left);
    let end_opt = parse_digits(right);

    match (start_opt, end_opt) {
        (DigitParse::Invalid, _) | (_, DigitParse::Invalid) => RangeOutcome::Full,
        (DigitParse::Empty, DigitParse::Empty) => RangeOutcome::Full,
        (DigitParse::Empty, DigitParse::Num(suffix)) => {
            if size == 0 || suffix == 0 {
                RangeOutcome::Unsatisfiable
            } else {
                RangeOutcome::Partial(RangeSpec {
                    start: size.saturating_sub(suffix),
                    end: size - 1,
                })
            }
        }
        (DigitParse::Num(start), DigitParse::Empty) => {
            if size == 0 || start >= size {
                RangeOutcome::Unsatisfiable
            } else {
                RangeOutcome::Partial(RangeSpec {
                    start,
                    end: size - 1,
                })
            }
        }
        (DigitParse::Num(start), DigitParse::Num(end_req)) => {
            if end_req < start {
                return RangeOutcome::Full;
            }
            if size == 0 || start >= size {
                return RangeOutcome::Unsatisfiable;
            }
            RangeOutcome::Partial(RangeSpec {
                start,
                end: end_req.min(size - 1),
            })
        }
    }
}

enum DigitParse {
    Empty,
    Num(u64),
    Invalid,
}

fn parse_digits(s: &str) -> DigitParse {
    if s.is_empty() {
        return DigitParse::Empty;
    }
    if s.len() > 15 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return DigitParse::Invalid;
    }
    match s.parse::<u64>() {
        Ok(v) => DigitParse::Num(v),
        Err(_) => DigitParse::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_parsing_matches_protocol_rules() {
        assert_eq!(parse_range(None, 1000), RangeOutcome::Full);
        assert_eq!(
            parse_range(Some("bytes=0-99"), 1000),
            RangeOutcome::Partial(RangeSpec { start: 0, end: 99 })
        );
        assert_eq!(
            parse_range(Some("bytes=500-"), 1000),
            RangeOutcome::Partial(RangeSpec {
                start: 500,
                end: 999
            })
        );
        assert_eq!(
            parse_range(Some("bytes=500-5000"), 1000),
            RangeOutcome::Partial(RangeSpec {
                start: 500,
                end: 999
            })
        );
        assert_eq!(
            parse_range(Some("bytes=-100"), 1000),
            RangeOutcome::Partial(RangeSpec {
                start: 900,
                end: 999
            })
        );
        assert_eq!(
            parse_range(Some("bytes=-5000"), 1000),
            RangeOutcome::Partial(RangeSpec { start: 0, end: 999 })
        );
        assert_eq!(
            parse_range(Some("bytes=-0"), 1000),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_range(Some("bytes=1000-"), 1000),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_range(Some("bytes=0-0"), 0),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_range(Some("bytes=0-10, 20-30"), 1000),
            RangeOutcome::Full
        );
        assert_eq!(parse_range(Some("items=0-10"), 1000), RangeOutcome::Full);
        assert_eq!(parse_range(Some("bytes=50-10"), 1000), RangeOutcome::Full);
    }
}
