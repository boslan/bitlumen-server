#![forbid(unsafe_code)]

const HELD_BACK_SOLD_PHRASES: &[&str] = &[
    "blu ray",
    "bluray",
    "bd rip",
    "bdrip",
    "bd remux",
    "bdremux",
    "remux",
    "web dl",
    "webdl",
    "web dl rip",
    "webdlrip",
    "web dlrip",
];

const HELD_BACK_CAM_PHRASES: &[&str] = &[
    "cam",
    "camrip",
    "camhd",
    "hdcam",
    "hqcam",
    "hd cam",
    "ts",
    "tsrip",
    "ts rip",
    "hdts",
    "hd ts",
    "telesync",
    "telesynch",
    "tc",
    "tcrip",
    "tc rip",
    "hdtc",
    "hd tc",
    "telecine",
    "hdrip",
    "hc",
    "korsub",
    "hardsub",
    "dcp",
    "dcprip",
    "dcp rip",
    "scr",
    "screener",
    "dvdscr",
    "r5",
    "workprint",
    "trailer",
    "sample",
    "линия",
    "чистый звук",
    "чистыи звук",
    "телесинк",
    "тс рип",
    "тсрип",
    "кам рип",
    "камрип",
];

const HELD_BACK_CAM_PREFIXES: &[&str] = &["upscal", "апскейл", "экранк", "камрип", "тсрип"];

fn normalize_release(text: &str) -> String {
    let mut out = String::new();
    let mut in_space = true;
    for ch in text.chars() {
        let lower = if ch == 'ё' || ch == 'Ё' { 'е' } else { ch };
        if lower.is_alphanumeric() {
            out.extend(lower.to_lowercase());
            in_space = false;
        } else if !in_space {
            out.push(' ');
            in_space = true;
        }
    }
    out.trim().to_string()
}

fn strip_title_names(norm: &str, names: &[String]) -> String {
    let mut owned: Vec<String> = names
        .iter()
        .map(|n| normalize_release(n))
        .filter(|n| !n.is_empty())
        .collect();
    owned.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    owned.dedup();
    let mut padded = format!(" {norm} ");
    for name in owned {
        let needle = format!(" {name} ");
        while padded.contains(&needle) {
            padded = padded.replace(&needle, " ");
        }
    }
    padded.trim().to_string()
}

fn contains_phrase(norm: &str, phrases: &[&str]) -> bool {
    let padded = format!(" {norm} ");
    phrases
        .iter()
        .any(|phrase| padded.contains(&format!(" {phrase} ")))
}

fn has_sold_marker(norm: &str) -> bool {
    contains_phrase(norm, HELD_BACK_SOLD_PHRASES)
}

fn has_cam_marker(norm: &str, names: &[String]) -> bool {
    let stripped = strip_title_names(norm, names);
    if contains_phrase(&stripped, HELD_BACK_CAM_PHRASES) {
        return true;
    }
    stripped
        .split(' ')
        .any(|tok| HELD_BACK_CAM_PREFIXES.iter().any(|p| tok.starts_with(p)))
}

pub(super) fn is_disc_copy(hit_title: &str, magnet_dn: Option<&str>, names: &[String]) -> bool {
    let title_norm = normalize_release(hit_title);
    let dn_norm = magnet_dn.map(normalize_release);
    if has_cam_marker(&title_norm, names)
        || dn_norm
            .as_deref()
            .is_some_and(|dn| has_cam_marker(dn, names))
    {
        return false;
    }
    has_sold_marker(&title_norm) || dn_norm.as_deref().is_some_and(has_sold_marker)
}
