#![forbid(unsafe_code)]

use crate::search::{extract_magnet_dn, SearchReleaseHit};

use super::disc_copy::is_disc_copy;
use super::episode_parse::{collect_se_markers, parse_uint_prefix};
use super::match_kept::{title_matches, ResolveParams};

const MAX_SEASON: u32 = 99;

fn prev_char(s: &str, byte_idx: usize) -> Option<char> {
    s.get(..byte_idx).and_then(|head| head.chars().next_back())
}

fn is_word_edge(s: &str) -> bool {
    s.chars().next().is_none_or(|c| !c.is_alphanumeric())
}

fn push_range(out: &mut Vec<(u32, u32)>, a: u32, b: u32) {
    if !(1..=MAX_SEASON).contains(&a) || !(1..=MAX_SEASON).contains(&b) {
        return;
    }
    let pair = if a <= b { (a, b) } else { (b, a) };
    if !out.contains(&pair) {
        out.push(pair);
    }
}

fn parse_season_num(s: &str) -> Option<(u32, usize)> {
    let (n, len) = parse_uint_prefix(s, 2)?;
    (1..=MAX_SEASON).contains(&n).then_some((n, len))
}

fn strip_range_connector(tail: &str) -> Option<&str> {
    let trimmed = tail.trim_start_matches(' ');
    let rest = if let Some(r) = trimmed
        .strip_prefix('-')
        .or_else(|| trimmed.strip_prefix('–'))
    {
        r
    } else {
        trimmed
            .strip_prefix("to")
            .or_else(|| trimmed.strip_prefix("по"))
            .filter(|r| is_word_edge(r))?
    };
    Some(rest.trim_start_matches(' '))
}

fn parse_range_end_after_num(tail: &str) -> Option<u32> {
    let rest = strip_range_connector(tail)?;
    let rest = rest
        .strip_prefix('s')
        .filter(|r| r.as_bytes().first().is_some_and(u8::is_ascii_digit))
        .unwrap_or(rest);
    let (end, len) = parse_season_num(rest)?;
    let after = rest.get(len..).unwrap_or("");
    let valid_end = is_word_edge(after)
        || (after.starts_with('e') && after.as_bytes().get(1).is_some_and(u8::is_ascii_digit));
    valid_end.then_some(end)
}

fn preceded_by_s_dash(before: &str) -> bool {
    let trimmed = before.trim_end_matches(' ');
    let Some(lhs) = trimmed
        .strip_suffix('-')
        .or_else(|| trimmed.strip_suffix('–'))
        .map(|s| s.trim_end_matches(' '))
    else {
        return false;
    };
    let digits_start = lhs
        .char_indices()
        .rev()
        .take_while(|&(_, c)| c.is_ascii_digit())
        .last()
        .map(|(i, _)| i);
    let Some(ds) = digits_start else {
        return false;
    };
    let digit_len = lhs.len() - ds;
    if !(1..=2).contains(&digit_len) || ds == 0 {
        return false;
    }
    lhs.get(..ds).is_some_and(|head| {
        head.ends_with('s') && prev_char(head, head.len() - 1).is_none_or(|c| !c.is_alphanumeric())
    })
}

fn try_s_prefix_season(lower: &str, idx: usize) -> Option<(u32, u32)> {
    if prev_char(lower, idx).is_some_and(char::is_alphanumeric)
        || lower.get(..idx).is_some_and(preceded_by_s_dash)
    {
        return None;
    }
    let after_s = lower.get(idx + 1..)?;
    let (from, len) = parse_season_num(after_s)?;
    let tail = after_s.get(len..).unwrap_or("");
    if let Some(to) = parse_range_end_after_num(tail) {
        return Some((from, to));
    }
    let is_se = tail.starts_with('e') && tail.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
    (is_word_edge(tail) || is_se).then_some((from, from))
}

fn strip_season_word(slice: &str) -> Option<&str> {
    const WORDS: &[&str] = &["seasons", "season", "сезоны", "сезонов", "сезона", "сезон"];
    WORDS.iter().find_map(|&w| {
        let rest = slice.strip_prefix(w)?;
        is_word_edge(rest).then_some(rest)
    })
}

fn has_preceding_season_num(before: &str) -> bool {
    let mut s = before.trim_end_matches([' ', '.', '_', '-']);
    for suffix in ["st", "nd", "rd", "th", "-й", "-ой", "-ий", "-ый"] {
        if let Some(head) = s.strip_suffix(suffix) {
            s = head;
            break;
        }
    }
    s.chars().next_back().is_some_and(|c| c.is_ascii_digit())
}

fn starts_with_episode_word(s: &str) -> bool {
    const EP_WORDS: &[&str] = &[
        "серии",
        "серий",
        "серия",
        "эпизоды",
        "эпизодов",
        "эпизод",
        "episodes",
        "episode",
        "ep",
    ];
    let trimmed = s.trim_start_matches([' ', '.', '_', '-', ':', '/']);
    EP_WORDS
        .iter()
        .any(|&w| trimmed.strip_prefix(w).is_some_and(is_word_edge))
}

fn parse_word_range_end(tail: &str) -> Option<(u32, &str)> {
    let rest = strip_range_connector(tail)?;
    let (end, len) = parse_season_num(rest)?;
    let after = rest.get(len..).unwrap_or("");
    is_word_edge(after).then_some((end, after))
}

fn try_word_season(lower: &str, idx: usize) -> Option<(u32, u32)> {
    if prev_char(lower, idx).is_some_and(char::is_alphanumeric)
        || lower.get(..idx).is_some_and(has_preceding_season_num)
    {
        return None;
    }
    let rest = strip_season_word(lower.get(idx..)?)?;
    let trimmed = rest.trim_start_matches([' ', '.', '_', '-', ':', '№']);
    let (from, len) = parse_season_num(trimmed)?;
    let tail = trimmed.get(len..).unwrap_or("");
    if !is_word_edge(tail) {
        return None;
    }
    let (to, after_range) = parse_word_range_end(tail).unwrap_or((from, tail));
    if starts_with_episode_word(after_range) {
        return None;
    }
    Some((from, to))
}

fn strip_ordinal_suffix(s: &str) -> &str {
    for suffix in ["st", "nd", "rd", "th", "-й", "-ой", "-ий", "-ый"] {
        if let Some(rest) = s.strip_prefix(suffix) {
            return rest;
        }
    }
    s
}

fn try_suffix_season(lower: &str, idx: usize) -> Option<(u32, u32)> {
    if prev_char(lower, idx).is_some_and(|c| c.is_alphanumeric() || c == '-' || c == '–') {
        return None;
    }
    let slice = lower.get(idx..)?;
    let (from, len) = parse_season_num(slice)?;
    let mut after = slice.get(len..).unwrap_or("");
    let mut to = from;
    if let Some(rest) = after
        .trim_start_matches(' ')
        .strip_prefix('-')
        .or_else(|| after.trim_start_matches(' ').strip_prefix('–'))
    {
        let r_trim = rest.trim_start_matches(' ');
        if let Some((end, end_len)) = parse_season_num(r_trim) {
            to = end;
            after = r_trim.get(end_len..).unwrap_or("");
        }
    }
    after = strip_ordinal_suffix(after);
    if !after
        .chars()
        .next()
        .is_some_and(|c| matches!(c, ' ' | '.' | '_' | '-'))
    {
        return None;
    }
    let after_sep = after.trim_start_matches([' ', '.', '_', '-']);
    strip_season_word(after_sep)?;
    Some((from, to))
}

fn try_tv_dash_season(lower: &str, idx: usize) -> Option<(u32, u32)> {
    if prev_char(lower, idx).is_some_and(char::is_alphanumeric) {
        return None;
    }
    let slice = lower.get(idx..)?;
    let rest = slice
        .strip_prefix("tv")
        .or_else(|| slice.strip_prefix("тв"))?;
    let rest = rest.trim_start_matches(' ').strip_prefix('-')?;
    let (n, len) = parse_season_num(rest.trim_start_matches(' '))?;
    let after = rest.trim_start_matches(' ').get(len..).unwrap_or("");
    is_word_edge(after).then_some((n, n))
}

pub(super) fn extract_season_ranges(text: &str) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for m in collect_se_markers(text) {
        push_range(&mut out, m.season, m.season);
    }
    let lower = text.to_lowercase();
    for (idx, ch) in lower.char_indices() {
        if ch == 's' {
            if let Some((a, b)) = try_s_prefix_season(&lower, idx) {
                push_range(&mut out, a, b);
            }
            if let Some((a, b)) = try_word_season(&lower, idx) {
                push_range(&mut out, a, b);
            }
        } else if ch == 'с' {
            if let Some((a, b)) = try_word_season(&lower, idx) {
                push_range(&mut out, a, b);
            }
        } else if ch == 't' || ch == 'т' {
            if let Some((a, b)) = try_tv_dash_season(&lower, idx) {
                push_range(&mut out, a, b);
            }
        } else if ch.is_ascii_digit() {
            if let Some((a, b)) = try_suffix_season(&lower, idx) {
                push_range(&mut out, a, b);
            }
        }
    }
    out
}

fn has_series_marker(text: &str) -> bool {
    if !collect_se_markers(text).is_empty() {
        return true;
    }
    let lower = text.to_lowercase();
    const MARKERS: &[&str] = &[
        "серии",
        "серий",
        "серия",
        "эпизод",
        "episodes",
        "episode",
        "complete series",
        "all seasons",
        "все сезоны",
    ];
    MARKERS.iter().any(|m| {
        lower.match_indices(m).any(|(pos, _)| {
            prev_char(&lower, pos).is_none_or(|c| !c.is_alphanumeric())
                && is_word_edge(lower.get(pos + m.len()..).unwrap_or(""))
        })
    })
}

fn years_in_title(text: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for (idx, ch) in text.char_indices() {
        if !ch.is_ascii_digit() || prev_char(text, idx).is_some_and(char::is_alphanumeric) {
            continue;
        }
        let Some(slice) = text.get(idx..idx + 4) else {
            continue;
        };
        if !slice.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let after = text.get(idx + 4..).unwrap_or("");
        if after.chars().next().is_some_and(char::is_alphanumeric) {
            continue;
        }
        if let Ok(year) = slice.parse::<u32>() {
            if (1900..=2100).contains(&year) {
                out.push(year);
            }
        }
    }
    out
}

fn title_and_year_match(
    hit: &SearchReleaseHit,
    magnet_dn: Option<&str>,
    params: &ResolveParams,
) -> bool {
    if params.titles.is_empty() {
        return true;
    }
    let year_for_title = if params.media_type == "movie" {
        params.year
    } else {
        None
    };
    let name_ok = title_matches(&hit.title, &params.titles, year_for_title)
        || magnet_dn.is_some_and(|dn| title_matches(dn, &params.titles, year_for_title));
    if !name_ok {
        return false;
    }
    if params.media_type == "tv" {
        if let Some(first_year) = params.year {
            let mut years = years_in_title(&hit.title);
            if years.is_empty() {
                if let Some(dn) = magnet_dn {
                    years = years_in_title(dn);
                }
            }
            if !years.is_empty() && years.iter().all(|&y| y < first_year.saturating_sub(1)) {
                return false;
            }
        }
    }
    true
}

pub(super) fn hit_matches_resolve(hit: &SearchReleaseHit, params: &ResolveParams) -> bool {
    let has_movie = hit.categories.iter().any(|&c| (2000..3000).contains(&c));
    let has_tv = hit.categories.iter().any(|&c| (5000..6000).contains(&c));
    if !hit.categories.is_empty() {
        if params.media_type == "tv" && has_movie && !has_tv {
            return false;
        }
        if params.media_type == "movie" && has_tv && !has_movie {
            return false;
        }
    }

    let magnet_dn = hit.magnet.as_deref().and_then(extract_magnet_dn);
    if !title_and_year_match(hit, magnet_dn.as_deref(), params) {
        return false;
    }
    if params.held_back
        && params.media_type == "movie"
        && !is_disc_copy(&hit.title, magnet_dn.as_deref(), &params.titles)
    {
        return false;
    }

    let mut ranges = extract_season_ranges(&hit.title);
    if ranges.is_empty() {
        if let Some(dn) = magnet_dn.as_deref() {
            ranges = extract_season_ranges(dn);
        }
    }

    if params.media_type == "tv" {
        if !ranges.is_empty() {
            return params
                .season
                .is_none_or(|want| ranges.iter().any(|&(a, b)| a <= want && want <= b));
        }
        return has_tv
            || has_series_marker(&hit.title)
            || magnet_dn.as_deref().is_some_and(has_series_marker);
    }

    !(!has_movie
        && !ranges.is_empty()
        && params
            .titles
            .iter()
            .all(|t| extract_season_ranges(t).is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1::match_kept::parse_resolve_params;
    use axum::http::Uri;

    fn hit(title: &str, categories: Vec<u32>) -> SearchReleaseHit {
        SearchReleaseHit {
            title: title.to_string(),
            magnet: None,
            link: None,
            hash: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            size_bytes: 1_000_000_000,
            seeders: 5,
            peers: 1,
            tracker: Some("RuTor".to_string()),
            quality: Some(1080),
            dynamic_range: None,
            voices: None,
            categories,
        }
    }

    fn tv_params(season: u32, episode: u32) -> ResolveParams {
        let uri: Uri = format!(
            "/api/v1/resolve?tmdb_id=14951&type=tv&season={season}&episode={episode}&title=%D0%9F%D1%80%D0%B8%D1%80%D0%BE%D0%B4%D0%B0&original_title=Nature&year=1982"
        )
        .parse()
        .expect("valid test uri");
        parse_resolve_params(&uri)
    }

    fn movie_params() -> ResolveParams {
        let uri: Uri = "/api/v1/resolve?tmdb_id=999&type=movie&title=Nature&year=2011"
            .parse()
            .expect("valid test uri");
        parse_resolve_params(&uri)
    }

    #[test]
    fn rejects_movie_and_wrong_show_hits_for_nature_1982_across_seasons() {
        let movie_categorized = hit("Натура / Nature (2011) DVDRip | НТВ+", vec![2000]);
        let movie_uncategorized = hit("Природа / Nature (2012) BDRip 720p | D", vec![]);
        let anime_s2 = hit(
            "Ария: Природа / Aria the Natural / Aria 2 [S02 + Special] (2006) BDRip 1080p",
            vec![5000],
        );

        for season in [1, 2, 25, 45] {
            let p = tv_params(season, 1);
            assert!(
                !hit_matches_resolve(&movie_categorized, &p),
                "movie cat=2000 must not match S{season}"
            );
            assert!(
                !hit_matches_resolve(&movie_uncategorized, &p),
                "bare movie without season/tv markers must not match S{season}"
            );
            if season != 2 {
                assert!(
                    !hit_matches_resolve(&anime_s2, &p),
                    "S02 release must not match S{season}"
                );
            }
        }
        // Even for S02, a different show with extra words? Notice clean_words("Nature") matches "природа" in "Ария: Природа",
        // which is why category + season filters are needed, and wrong-title hits without Nature/Природа fail:
        let unrelated = hit("Planet Earth [S02] (2016) BDRip", vec![5000]);
        assert!(!hit_matches_resolve(&unrelated, &tv_params(2, 1)));
    }

    #[test]
    fn accepts_matching_tv_seasons_and_rejects_non_matching_seasons() {
        let s45 = hit("Nature - S45E01 - Wildlife (2026) WEB-DL 1080p", vec![5000]);
        assert!(hit_matches_resolve(&s45, &tv_params(45, 1)));
        assert!(!hit_matches_resolve(&s45, &tv_params(44, 1)));
        assert!(!hit_matches_resolve(&s45, &tv_params(1, 1)));

        let pack = hit("Nature Seasons 40-45 (2021-2026) WEB-DL 1080p", vec![]);
        assert!(hit_matches_resolve(&pack, &tv_params(40, 1)));
        assert!(hit_matches_resolve(&pack, &tv_params(44, 1)));
        assert!(hit_matches_resolve(&pack, &tv_params(45, 1)));
        assert!(!hit_matches_resolve(&pack, &tv_params(39, 1)));

        let ru_season = hit(
            "Природа / Nature (2 сезон: 1-13 серии из 13) [1983, Документальный] HDTVRip",
            vec![],
        );
        assert!(hit_matches_resolve(&ru_season, &tv_params(2, 1)));
        assert!(!hit_matches_resolve(&ru_season, &tv_params(1, 1)));

        let multi_s = hit("Nature [S01-S03] (1982-1985) DVDRip", vec![5000]);
        assert!(hit_matches_resolve(&multi_s, &tv_params(2, 1)));
        assert!(!hit_matches_resolve(&multi_s, &tv_params(4, 1)));

        let old_homonym = hit("Nature (1960) S01E01", vec![5000]);
        assert!(!hit_matches_resolve(&old_homonym, &tv_params(1, 1)));
    }

    #[test]
    fn movie_queries_reject_tv_category_and_season_packs() {
        let p = movie_params();
        let tv_hit = hit("Nature S01E01 (2011) WEB-DL", vec![5000]);
        let pack_uncat = hit("Nature Seasons 1-2 (2011) BDRip", vec![]);
        let valid_movie = hit("Натура / Nature (2011) DVDRip", vec![2000]);
        let valid_movie_uncat = hit("Натура / Nature (2011) DVDRip", vec![]);

        assert!(!hit_matches_resolve(&tv_hit, &p));
        assert!(!hit_matches_resolve(&pack_uncat, &p));
        assert!(hit_matches_resolve(&valid_movie, &p));
        assert!(hit_matches_resolve(&valid_movie_uncat, &p));
    }

    #[test]
    fn extract_season_ranges_parses_common_tracker_formats() {
        assert_eq!(extract_season_ranges("Show S01E05"), vec![(1, 1)]);
        assert_eq!(extract_season_ranges("Show S01-S03"), vec![(1, 3)]);
        assert_eq!(extract_season_ranges("Show S1-5E1-48"), vec![(1, 5)]);
        assert_eq!(extract_season_ranges("Show 2x04"), vec![(2, 2)]);
        assert_eq!(extract_season_ranges("Show Seasons 1 to 4"), vec![(1, 4)]);
        assert_eq!(extract_season_ranges("Show 3rd Season"), vec![(3, 3)]);
        assert_eq!(extract_season_ranges("Шоу (1-3 сезоны)"), vec![(1, 3)]);
        assert_eq!(extract_season_ranges("Шоу (ТВ-2)"), vec![(2, 2)]);
    }

    fn held_back_params(title: &str, orig: &str, year: u32) -> ResolveParams {
        let q = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("tmdb_id", "1381071")
            .append_pair("type", "movie")
            .append_pair("title", title)
            .append_pair("original_title", orig)
            .append_pair("year", &year.to_string())
            .append_pair("held_back", "1")
            .finish();
        let uri: Uri = format!("/api/v1/resolve?{q}")
            .parse()
            .expect("valid test uri");
        parse_resolve_params(&uri)
    }

    #[test]
    fn held_back_movies_accept_disc_or_digital_and_reject_cams_and_unmarked() {
        let p = held_back_params("Годзилла: Минус ноль", "Godzilla Minus Zero", 2026);
        assert!(p.held_back);

        for bad in [
            "Годзилла: Минус ноль / Godzilla Minus Zero (2026) TeleSynch 480p [AVC]",
            "Годзилла: Минус ноль / Godzilla Minus Zero (2026) TSRip [H.264]",
            "Godzilla Minus Zero (2026) HDTS 1080p",
            "Godzilla Minus Zero (2026) CAMRip 720p",
            "Godzilla Minus Zero (2026) HDRip 1080p",
            "Godzilla Minus Zero (2026) WEB-DL 1080p Чистый звук",
            "Godzilla Minus Zero (2026) WEB-DL 1080p Upscale",
            "Godzilla Minus Zero (2026) 1080p",
        ] {
            assert!(
                !hit_matches_resolve(&hit(bad, vec![2000]), &p),
                "expected reject for held_back: {bad}"
            );
        }

        for good in [
            "Godzilla Minus Zero (2026) WEB-DL 1080p",
            "Godzilla Minus Zero (2026) BDRip 1080p",
            "Godzilla Minus Zero (2026) BluRay 2160p",
            "Godzilla Minus Zero (2026) BD Remux 2160p",
        ] {
            assert!(
                hit_matches_resolve(&hit(good, vec![2000]), &p),
                "expected accept for held_back: {good}"
            );
        }

        let mut dn_cam = hit("Godzilla Minus Zero (2026) WEB-DL 1080p", vec![2000]);
        dn_cam.magnet = Some(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Godzilla.Minus.Zero.2026.HDTS.1080p"
                .to_string(),
        );
        assert!(
            !hit_matches_resolve(&dn_cam, &p),
            "cam marker in magnet dn must reject"
        );

        let cam_title = held_back_params("Линия", "Cam", 2026);
        assert!(hit_matches_resolve(
            &hit("Линия / Cam (2026) WEB-DL 1080p", vec![2000]),
            &cam_title
        ));
    }
}
