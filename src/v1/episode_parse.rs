#![forbid(unsafe_code)]

#[derive(Clone, Copy)]
pub(super) struct SeMatch {
    pub(super) season: u32,
    pub(super) episode: u32,
    pub(super) end_episode: Option<u32>,
}

pub(super) fn parse_uint_prefix(s: &str, max_digits: usize) -> Option<(u32, usize)> {
    let len = s
        .bytes()
        .take(max_digits)
        .take_while(u8::is_ascii_digit)
        .count();
    if len == 0 || s.as_bytes().get(len).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    s.get(..len)?.parse::<u32>().ok().map(|n| (n, len))
}

fn prev_char(s: &str, byte_idx: usize) -> Option<char> {
    s.get(..byte_idx).and_then(|head| head.chars().next_back())
}

fn is_sep_or_end(s: &str) -> bool {
    s.chars().next().is_none_or(|c| !c.is_alphanumeric())
}

fn is_range_continuation(after: &str) -> bool {
    let mut rest = after;
    if let Some(c) = rest
        .chars()
        .next()
        .filter(|&c| matches!(c, ' ' | '.' | '_'))
    {
        rest = rest.get(c.len_utf8()..).unwrap_or("");
    }
    let Some(dash) = rest.chars().next().filter(|&c| c == '-' || c == '–') else {
        return false;
    };
    let mut tail = rest
        .get(dash.len_utf8()..)
        .unwrap_or("")
        .trim_start_matches([' ', '.', '_', '-']);
    if tail.starts_with(['e', 'E']) {
        tail = tail.get(1..).unwrap_or("");
    }
    tail.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

fn parse_range_end(tail: &str) -> Option<u32> {
    let mut rest = tail;
    if let Some(c) = rest
        .chars()
        .next()
        .filter(|&c| matches!(c, ' ' | '.' | '_'))
    {
        rest = rest.get(c.len_utf8()..).unwrap_or("");
    }
    let dash = rest.chars().next().filter(|&c| c == '-' || c == '–')?;
    rest = rest
        .get(dash.len_utf8()..)?
        .trim_start_matches([' ', '.', '_', '-']);
    if rest.starts_with('e') {
        rest = rest.get(1..)?;
    }
    Some(parse_uint_prefix(rest, 4)?.0)
}

fn try_parse_s_e_at(lower: &str, idx: usize) -> Option<SeMatch> {
    if prev_char(lower, idx).is_some_and(char::is_alphanumeric) {
        return None;
    }
    let (season, s_len) = parse_uint_prefix(lower.get(idx + 1..)?, 3)?;
    let mut pos = idx + 1 + s_len;
    if lower
        .as_bytes()
        .get(pos)
        .is_some_and(|&b| matches!(b, b' ' | b'.' | b'_' | b'-'))
    {
        pos += 1;
    }
    if lower.as_bytes().get(pos) != Some(&b'e') {
        return None;
    }
    pos += 1;
    let (episode, e_len) = parse_uint_prefix(lower.get(pos..)?, 4)?;
    let tail = lower.get(pos + e_len..).unwrap_or("");
    if tail.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    Some(SeMatch {
        season,
        episode,
        end_episode: parse_range_end(tail),
    })
}

fn try_parse_x_at(lower: &str, idx: usize) -> Option<SeMatch> {
    let before = lower.get(..idx)?;
    let digit_start = before
        .char_indices()
        .rev()
        .take_while(|&(_, c)| c.is_ascii_digit())
        .last()?
        .0;
    let digits = before.get(digit_start..)?;
    if digits.len() > 3 || prev_char(lower, digit_start).is_some_and(char::is_alphanumeric) {
        return None;
    }
    let season = digits.parse::<u32>().ok()?;
    let (episode, e_len) = parse_uint_prefix(lower.get(idx + 1..)?, 4)?;
    let tail = lower.get(idx + 1 + e_len..).unwrap_or("");
    if tail.chars().next().is_some_and(char::is_alphanumeric) || is_range_continuation(tail) {
        return None;
    }
    Some(SeMatch {
        season,
        episode,
        end_episode: None,
    })
}

pub(super) fn collect_se_markers(text: &str) -> Vec<SeMatch> {
    let lower = text.to_lowercase();
    let mut out = Vec::new();
    for (idx, ch) in lower.char_indices() {
        if let Some(m) = match ch {
            's' => try_parse_s_e_at(&lower, idx),
            'x' => try_parse_x_at(&lower, idx),
            _ => None,
        } {
            out.push(m);
        }
    }
    out
}

fn word_num_at(lower: &str, pos: usize, words: &[&str], max_digits: usize) -> Option<(u32, bool)> {
    let slice = lower.get(pos..)?;
    if !prev_char(lower, pos).is_none_or(|c| !c.is_alphanumeric()) {
        return None;
    }
    let after = words.iter().find_map(|&w| {
        let rest = slice.strip_prefix(w)?;
        if !is_sep_or_end(rest)
            || (w == "s" && rest.chars().next().is_some_and(char::is_alphabetic))
        {
            return None;
        }
        Some(rest)
    })?;
    let trimmed = after.trim_start_matches([' ', '.', '_', '-', ':', '№']);
    let (n, len) = parse_uint_prefix(trimmed, max_digits)?;
    let tail = trimmed.get(len..).unwrap_or("");
    (!is_range_continuation(tail) && is_sep_or_end(tail)).then_some((n, tail.starts_with('e')))
}

fn num_word_at(lower: &str, pos: usize, words: &[&str], max_digits: usize) -> Option<u32> {
    let slice = lower.get(pos..)?;
    if !slice.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    if prev_char(lower, pos).is_some_and(|c| c.is_alphanumeric() || c == '-' || c == '–') {
        return None;
    }
    let (n, len) = parse_uint_prefix(slice, max_digits)?;
    let trimmed = slice.get(len..)?.trim_start_matches([' ', '.', '_', '-']);
    words
        .iter()
        .any(|&w| trimmed.strip_prefix(w).is_some_and(is_sep_or_end))
        .then_some(n)
}

pub(super) fn has_word_number_pair(
    lower: &str,
    words: &[&str],
    target: u32,
    allow_suffix: bool,
) -> bool {
    lower.char_indices().any(|(pos, _)| {
        word_num_at(lower, pos, words, 4).is_some_and(|(n, _)| n == target)
            || (allow_suffix && num_word_at(lower, pos, words, 4) == Some(target))
    })
}

fn parse_single_season_segment(seg: &str) -> Option<u32> {
    let lower = seg.trim().to_lowercase();
    if lower.is_empty() || lower.contains("сезоны") || lower.contains("seasons") {
        return None;
    }
    for (pos, _) in lower.char_indices() {
        if let Some((n, starts_e)) = word_num_at(&lower, pos, &["season", "сезон", "s"], 2) {
            if n > 0 && !starts_e {
                return Some(n);
            }
        }
        if let Some(n) = num_word_at(&lower, pos, &["season", "сезон"], 2) {
            if n > 0 {
                return Some(n);
            }
        }
    }
    None
}

pub(super) fn folder_season(path: &str) -> Option<u32> {
    let mut parts: Vec<&str> = path.split(['/', '\\']).collect();
    parts.pop();
    parts
        .into_iter()
        .rev()
        .find_map(parse_single_season_segment)
}

pub(super) fn matches_leading_episode(stem_lower: &str, episode: u32) -> bool {
    let trimmed = stem_lower.trim_start_matches([' ', '.', '_', '-']);
    let Some((n, len)) = parse_uint_prefix(trimmed, 4) else {
        return false;
    };
    let tail = trimmed.get(len..).unwrap_or("");
    n == episode
        && !is_range_continuation(tail)
        && tail
            .chars()
            .next()
            .is_none_or(|c| matches!(c, ' ' | '.' | '_' | '-' | '–' | '(' | '['))
}

pub(super) fn matches_dashed_episode(stem_lower: &str, episode: u32) -> bool {
    stem_lower.char_indices().any(|(pos, ch)| {
        if !matches!(ch, '-' | '–' | '—' | '_' | '[' | '#' | ' ')
            || prev_char(stem_lower, pos).is_some_and(|c| c.is_ascii_digit() || c == 'x')
        {
            return false;
        }
        let after = stem_lower
            .get(pos + ch.len_utf8()..)
            .unwrap_or("")
            .trim_start();
        parse_uint_prefix(after, 4).is_some_and(|(n, len)| {
            let tail = after.get(len..).unwrap_or("");
            n == episode
                && !tail
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit() || c == 'p' || c == 'i')
                && !is_range_continuation(tail)
        })
    })
}
