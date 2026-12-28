#![forbid(unsafe_code)]

use crate::types::TorrentFileStat;

use super::episode_parse::{
    collect_se_markers, folder_season, has_word_number_pair, matches_dashed_episode,
    matches_leading_episode,
};

const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "avi", "mov", "webm", "ts", "m2ts", "m4v", "wmv",
];
const JUNK_WORDS: &[&str] = &[
    "sample",
    "trailer",
    "teaser",
    "extra",
    "extras",
    "featurette",
    "featurettes",
    "promo",
    "трейлер",
    "тизер",
    "анонс",
    "промо",
];
const EP_WORDS: &[&str] = &[
    "серия",
    "серии",
    "выпуск",
    "выпуска",
    "эпизоды",
    "эпизода",
    "эпизод",
    "эп",
    "episode",
    "ep",
];
const EP_PREFIXES: &[&str] = &[
    "серия",
    "серии",
    "выпуск",
    "выпуска",
    "эпизоды",
    "эпизода",
    "эпизод",
    "эп",
    "episode",
    "ep",
    "e",
];

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(super) struct EpisodeQuery {
    pub(super) season: Option<u32>,
    pub(super) episode: Option<u32>,
    pub(super) absolute_episode: Option<u32>,
    pub(super) episode_titles: Vec<String>,
}

pub(super) fn format_episode_spec(
    season: Option<u32>,
    episode: Option<u32>,
    absolute_episode: Option<u32>,
) -> String {
    match (season, episode, absolute_episode) {
        (Some(s), Some(e), Some(abs)) => format!("s{s}e{e}a{abs}"),
        (Some(s), Some(e), None) => format!("s{s}e{e}"),
        _ => "auto".to_string(),
    }
}

pub(super) fn parse_episode_spec(spec: &str) -> EpisodeQuery {
    let lower = spec.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix('s') else {
        return EpisodeQuery::default();
    };
    let Some((s_part, e_rest)) = rest.split_once('e') else {
        return EpisodeQuery::default();
    };
    let (e_part, abs_part) = e_rest.split_once('a').map_or((e_rest, ""), |(e, a)| (e, a));
    EpisodeQuery {
        season: s_part.parse::<u32>().ok().filter(|&n| n > 0),
        episode: e_part.parse::<u32>().ok().filter(|&n| n > 0),
        absolute_episode: abs_part.parse::<u32>().ok().filter(|&n| n > 0),
        episode_titles: Vec::new(),
    }
}

pub(super) fn ext_of(path: &str) -> String {
    base_name(path)
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default()
}

pub(super) fn is_video_file(path: &str) -> bool {
    VIDEO_EXTS.contains(&ext_of(path).as_str())
}

fn base_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn stem_of(name: &str) -> &str {
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name)
}

fn is_junk_basename(name: &str) -> bool {
    let lower = stem_of(name).to_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let has_tag = tokens.iter().any(|t| {
        JUNK_WORDS.contains(t)
            || t.strip_prefix("tsr")
                .is_some_and(|r| r.bytes().all(|b| b.is_ascii_digit()))
            || t.strip_prefix("tlr")
                .is_some_and(|r| r.bytes().all(|b| b.is_ascii_digit()))
    });
    has_tag
        || tokens.windows(2).any(|w| w == ["tv", "spot"])
        || tokens.windows(3).any(|w| w == ["behind", "the", "scenes"])
}

fn tail_two_segments(path: &str) -> String {
    let parts: Vec<&str> = path.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    match parts.len() {
        0 => String::new(),
        1 => parts[0].to_string(),
        n => format!("{}/{}", parts[n - 2], parts[n - 1]),
    }
}

fn matches_exact_se(path: &str, season: u32, episode: u32) -> bool {
    let tail = tail_two_segments(path);
    if collect_se_markers(&tail)
        .iter()
        .any(|m| m.end_episode.is_none() && m.season == season && m.episode == episode)
    {
        return true;
    }
    let lower = tail.to_lowercase();
    has_word_number_pair(&lower, &["сезон", "season"], season, true)
        && has_word_number_pair(&lower, EP_WORDS, episode, true)
}

fn spans_se(name: &str, season: u32, episode: u32) -> bool {
    collect_se_markers(name).iter().any(|m| {
        m.season == season
            && m.end_episode
                .is_some_and(|end| m.episode <= episode && episode <= end)
    })
}

fn norm_words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

fn matches_episode_title(name: &str, titles: &[String]) -> bool {
    let hay = norm_words(stem_of(name));
    !hay.is_empty()
        && titles.iter().any(|title| {
            let key: Vec<String> = norm_words(title).into_iter().take(4).collect();
            key.iter().map(String::len).sum::<usize>() >= 3
                && hay.windows(key.len()).any(|w| w == key.as_slice())
        })
}

fn unique_match<'a>(
    files: &[&'a TorrentFileStat],
    pred: impl Fn(&str) -> bool,
) -> Option<&'a TorrentFileStat> {
    let mut hit: Option<&TorrentFileStat> = None;
    for &f in files {
        if pred(&stem_of(base_name(&f.path)).to_lowercase()) {
            if hit.is_some() {
                return None;
            }
            hit = Some(f);
        }
    }
    hit
}

fn pick_by_number<'a>(files: &[&'a TorrentFileStat], episode: u32) -> Option<&'a TorrentFileStat> {
    let eligible: Vec<&TorrentFileStat> = files
        .iter()
        .copied()
        .filter(|f| collect_se_markers(base_name(&f.path)).is_empty())
        .collect();
    unique_match(&eligible, |lower| {
        has_word_number_pair(lower, EP_PREFIXES, episode, false)
            || has_word_number_pair(lower, EP_WORDS, episode, true)
    })
    .or_else(|| unique_match(&eligible, |lower| matches_leading_episode(lower, episode)))
    .or_else(|| unique_match(&eligible, |lower| matches_dashed_episode(lower, episode)))
}

fn pick_from_multi<'a>(
    videos: &[&'a TorrentFileStat],
    season: u32,
    episode: u32,
    query: &EpisodeQuery,
) -> Option<&'a TorrentFileStat> {
    let has_season_folders = videos.iter().any(|f| folder_season(&f.path).is_some());
    let scoped: Vec<&TorrentFileStat> = if has_season_folders {
        videos
            .iter()
            .copied()
            .filter(|f| folder_season(&f.path) == Some(season))
            .collect()
    } else {
        videos.to_vec()
    };
    if scoped.is_empty() {
        return None;
    }
    if let Some(best) = scoped
        .iter()
        .copied()
        .filter(|f| matches_exact_se(&f.path, season, episode))
        .max_by_key(|f| f.length)
    {
        return Some(best);
    }
    let spanning: Vec<&TorrentFileStat> = scoped
        .iter()
        .copied()
        .filter(|f| spans_se(base_name(&f.path), season, episode))
        .collect();
    if spanning.len() == 1 {
        return Some(spanning[0]);
    }
    if !query.episode_titles.is_empty() {
        let titled: Vec<&TorrentFileStat> = scoped
            .iter()
            .copied()
            .filter(|f| matches_episode_title(base_name(&f.path), &query.episode_titles))
            .collect();
        if titled.len() == 1 {
            return Some(titled[0]);
        }
    }
    let has_other_season = !has_season_folders
        && videos.iter().any(|f| {
            collect_se_markers(&f.path)
                .iter()
                .any(|m| m.season != season)
        });
    if !has_other_season {
        if let Some(picked) = pick_by_number(&scoped, episode) {
            return Some(picked);
        }
    }
    if !has_season_folders {
        if let Some(abs) = query.absolute_episode {
            return pick_by_number(videos, abs);
        }
    }
    None
}

pub(super) fn pick_torrent_file<'a>(
    files: &'a [TorrentFileStat],
    query: &EpisodeQuery,
) -> Option<&'a TorrentFileStat> {
    let all_videos: Vec<&TorrentFileStat> = files
        .iter()
        .filter(|f| f.id > 0 && is_video_file(&f.path))
        .collect();
    let non_junk: Vec<&TorrentFileStat> = all_videos
        .iter()
        .copied()
        .filter(|f| !is_junk_basename(base_name(&f.path)))
        .collect();
    let videos = if non_junk.is_empty() {
        all_videos
    } else {
        non_junk
    };
    let (Some(season), Some(episode)) = (query.season, query.episode) else {
        return videos
            .into_iter()
            .max_by_key(|f| f.length)
            .or_else(|| files.iter().filter(|f| f.id > 0).max_by_key(|f| f.length));
    };
    if videos.is_empty() {
        return None;
    }
    if videos.len() == 1 {
        let lone = videos[0];
        let markers = collect_se_markers(&lone.path);
        let matches_lone = markers.is_empty()
            || markers.iter().any(|m| {
                m.season == season
                    && m.end_episode.map_or(m.episode == episode, |end| {
                        m.episode <= episode && episode <= end
                    })
            });
        return matches_lone.then_some(lone);
    }
    pick_from_multi(&videos, season, episode, query)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(id: i64, path: &str, length: i64) -> TorrentFileStat {
        TorrentFileStat {
            id,
            path: path.to_string(),
            length,
        }
    }

    fn q(season: u32, episode: u32) -> EpisodeQuery {
        EpisodeQuery {
            season: Some(season),
            episode: Some(episode),
            ..Default::default()
        }
    }

    #[test]
    fn picks_exact_episodes_in_kinozal_multi_season_pack_and_never_falls_back_to_largest() {
        let files = vec![
            stat(1, "Виза невесты (1-8 сезоны)/Сезон 1/01 серия.mkv", 1_000),
            stat(40, "Виза невесты (1-8 сезоны)/Сезон 4/Выпуск 01.mkv", 1_200),
            stat(41, "Виза невесты (1-8 сезоны)/Сезон 4/Выпуск 02.mkv", 1_200),
            stat(42, "Виза невесты (1-8 сезоны)/Сезон 4/Выпуск 03.mkv", 1_200),
            stat(
                51,
                "Виза невесты (1-8 сезоны)/Сезон 4/Выпуск 12 Финал и Reunion.mkv",
                5_000,
            ),
        ];
        assert_eq!(pick_torrent_file(&files, &q(4, 3)).map(|f| f.id), Some(42));
        assert_eq!(pick_torrent_file(&files, &q(4, 1)).map(|f| f.id), Some(40));
        assert_eq!(pick_torrent_file(&files, &q(4, 99)), None);

        let flat_kinozal = vec![
            stat(1, "01 сезон, 03 эп. (Kinozal-Reliz).mp4", 3_800),
            stat(41, "04 сезон, 01 эп. (Kinozal-Reliz).mp4", 3_766),
            stat(43, "04 сезон, 03 эп. (Kinozal-Reliz).mp4", 4_043),
            stat(51, "04 сезон, 10 эп. (Kinozal-Reliz).mp4", 5_968),
        ];
        assert_eq!(
            pick_torrent_file(&flat_kinozal, &q(4, 3)).map(|f| f.id),
            Some(43)
        );
        assert_eq!(
            pick_torrent_file(&flat_kinozal, &q(4, 1)).map(|f| f.id),
            Some(41)
        );
        assert_eq!(pick_torrent_file(&flat_kinozal, &q(4, 99)), None);

        let epizod_files = vec![
            stat(10, "4 сезон/Эпизод 01.mkv", 1_000),
            stat(11, "4 сезон/Эпизод 03.mkv", 1_000),
        ];
        assert_eq!(
            pick_torrent_file(&epizod_files, &q(4, 3)).map(|f| f.id),
            Some(11)
        );
    }

    #[test]
    fn picks_russian_season_folder_with_seriya_and_bare_numbers() {
        let files = vec![
            stat(10, "4 сезон/01 серия.mkv", 1_000),
            stat(11, "4 сезон/03 серия.mkv", 1_000),
            stat(12, "4 сезон/10 серия.mkv", 4_000),
        ];
        assert_eq!(pick_torrent_file(&files, &q(4, 1)).map(|f| f.id), Some(10));
        assert_eq!(pick_torrent_file(&files, &q(4, 3)).map(|f| f.id), Some(11));

        let bare = vec![
            stat(20, "Season 4/01. Intro.mkv", 1_000),
            stat(21, "Season 4/03. Third.mkv", 1_000),
            stat(22, "Season 4/10. Finale.mkv", 4_000),
        ];
        assert_eq!(pick_torrent_file(&bare, &q(4, 1)).map(|f| f.id), Some(20));
        assert_eq!(pick_torrent_file(&bare, &q(4, 3)).map(|f| f.id), Some(21));
    }

    #[test]
    fn handles_separated_se_formats_boundaries_and_spanning() {
        let files = vec![
            stat(1, "Show.S04.E01.mkv", 1_000),
            stat(2, "Show.S04_E03.mkv", 1_000),
            stat(3, "Show.S4E10.mkv", 3_000),
            stat(4, "Show.14x01.mkv", 3_000),
            stat(5, "Show.4x02.mkv", 1_000),
            stat(6, "Show.S04E05-06.mkv", 2_000),
            stat(7, "Show.S04E010.mkv", 4_000),
        ];
        assert_eq!(pick_torrent_file(&files, &q(4, 1)).map(|f| f.id), Some(1));
        assert_eq!(pick_torrent_file(&files, &q(4, 3)).map(|f| f.id), Some(2));
        assert_eq!(pick_torrent_file(&files, &q(4, 2)).map(|f| f.id), Some(5));
        assert_eq!(pick_torrent_file(&files, &q(4, 5)).map(|f| f.id), Some(6));
        assert_eq!(pick_torrent_file(&files, &q(4, 6)).map(|f| f.id), Some(6));
        assert_eq!(pick_torrent_file(&files, &q(4, 4)), None);
    }

    #[test]
    fn picks_by_absolute_episode_and_episode_title() {
        let abs_files = vec![
            stat(1, "90.Day.Fiance.Выпуск.047.mkv", 1_000),
            stat(2, "90.Day.Fiance.Выпуск.049.mkv", 1_000),
            stat(51, "90.Day.Fiance.Выпуск.139.mkv", 5_000),
        ];
        let q47 = EpisodeQuery {
            season: Some(4),
            episode: Some(1),
            absolute_episode: Some(47),
            episode_titles: Vec::new(),
        };
        let q49 = EpisodeQuery {
            season: Some(4),
            episode: Some(3),
            absolute_episode: Some(49),
            episode_titles: Vec::new(),
        };
        assert_eq!(pick_torrent_file(&abs_files, &q47).map(|f| f.id), Some(1));
        assert_eq!(pick_torrent_file(&abs_files, &q49).map(|f| f.id), Some(2));

        let titled_files = vec![
            stat(10, "Show.401.First.Steps.Home.mkv", 1_000),
            stat(11, "Show.403.Unexpected.Guest.Arrival.mkv", 5_000),
        ];
        let q_title = EpisodeQuery {
            season: Some(4),
            episode: Some(1),
            absolute_episode: None,
            episode_titles: vec!["First Steps Home".to_string()],
        };
        assert_eq!(
            pick_torrent_file(&titled_files, &q_title).map(|f| f.id),
            Some(10)
        );
    }

    #[test]
    fn lone_file_movie_and_spec_rules() {
        assert_eq!(
            pick_torrent_file(&[stat(1, "Show.S01E01.mkv", 1_000)], &q(4, 1)),
            None
        );
        assert_eq!(
            pick_torrent_file(&[stat(1, "Episode.mkv", 1_000)], &q(4, 1)).map(|f| f.id),
            Some(1)
        );

        let movie_files = vec![
            stat(1, "Trailer.mkv", 500),
            stat(2, "Movie.2024.1080p.mkv", 4_000),
            stat(3, "Featurette.mkv", 800),
        ];
        assert_eq!(
            pick_torrent_file(&movie_files, &EpisodeQuery::default()).map(|f| f.id),
            Some(2)
        );

        assert_eq!(
            parse_episode_spec("s4e3"),
            EpisodeQuery {
                season: Some(4),
                episode: Some(3),
                absolute_episode: None,
                episode_titles: Vec::new()
            }
        );
        assert_eq!(
            parse_episode_spec("s4e3a49"),
            EpisodeQuery {
                season: Some(4),
                episode: Some(3),
                absolute_episode: Some(49),
                episode_titles: Vec::new()
            }
        );
        assert_eq!(parse_episode_spec("auto"), EpisodeQuery::default());
    }
}
