use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::{is_http_or_https, InfoHash};

use super::hit_meta::{extract_magnet_xl, parse_jacred_info};
use super::torznab_xml::parse_torznab_xml;

const QUERY_ESCAPE: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'&')
    .add(b'+')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchKind {
    #[cfg_attr(not(test), allow(dead_code))]
    Any,
    Movie,
    Tv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IndexerFlavour {
    JackettV2,
    ProwlarrV1,
    TorznabXml,
}

pub(super) struct FlavourQuery<'a> {
    pub(super) flavour: IndexerFlavour,
    pub(super) base: &'a str,
    pub(super) query: &'a str,
    pub(super) api_key: Option<&'a str>,
    pub(super) kind: SearchKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SearchReleaseHit {
    pub(crate) title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) magnet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) hash: Option<String>,
    pub(crate) size_bytes: u64,
    pub(crate) seeders: u64,
    pub(crate) peers: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tracker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) quality: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dynamic_range: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) voices: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) categories: Vec<u32>,
}

/// Normalize a user-pasted Jackett, Prowlarr, or Torznab base/feed URL into a canonical root URL.
pub(super) fn normalize_indexer_base(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let with_scheme = if is_http_or_https(trimmed) {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };

    let Ok(mut parsed) = url::Url::parse(&with_scheme) else {
        return with_scheme.trim_end_matches('/').to_string();
    };
    parsed.set_query(None);
    parsed.set_fragment(None);

    let mut path = parsed.path().trim_end_matches('/').to_string();
    let lower = path.to_ascii_lowercase();
    for marker in [
        "/api/v2.0/indexers",
        "/api/v2.0",
        "/api/v1/search",
        "/api/v1/indexer",
        "/api/v1",
        "/torznab/api",
        "/api/torznab",
    ] {
        if let Some(pos) = lower.find(marker) {
            path.truncate(pos);
            break;
        }
    }
    let path_lower = path.to_ascii_lowercase();
    if path_lower.ends_with("/api") {
        path.truncate(path.len() - 4);
    } else if path_lower.ends_with("/torznab") {
        path.truncate(path.len() - 8);
    }
    let clean_path = path.trim_end_matches('/');
    if clean_path.is_empty() {
        parsed.set_path("");
    } else {
        parsed.set_path(clean_path);
    }
    parsed.to_string().trim_end_matches('/').to_string()
}

pub(super) fn probe_order_for_url(raw_url: &str, hint_kind: Option<&str>) -> Vec<IndexerFlavour> {
    let kind = hint_kind.unwrap_or("").trim().to_ascii_lowercase();
    match kind.as_str() {
        "prowlarr" => vec![
            IndexerFlavour::ProwlarrV1,
            IndexerFlavour::JackettV2,
            IndexerFlavour::TorznabXml,
        ],
        "torznab" => vec![
            IndexerFlavour::TorznabXml,
            IndexerFlavour::JackettV2,
            IndexerFlavour::ProwlarrV1,
        ],
        "jackett" => vec![
            IndexerFlavour::JackettV2,
            IndexerFlavour::TorznabXml,
            IndexerFlavour::ProwlarrV1,
        ],
        _ => {
            let lower = raw_url.to_ascii_lowercase();
            if lower.contains("prowlarr") || lower.contains("/api/v1") {
                vec![
                    IndexerFlavour::ProwlarrV1,
                    IndexerFlavour::JackettV2,
                    IndexerFlavour::TorznabXml,
                ]
            } else if lower.contains("torznab") || lower.ends_with("/api") {
                vec![
                    IndexerFlavour::TorznabXml,
                    IndexerFlavour::JackettV2,
                    IndexerFlavour::ProwlarrV1,
                ]
            } else {
                vec![
                    IndexerFlavour::JackettV2,
                    IndexerFlavour::ProwlarrV1,
                    IndexerFlavour::TorznabXml,
                ]
            }
        }
    }
}

fn category_id(kind: SearchKind) -> Option<&'static str> {
    match kind {
        SearchKind::Any => None,
        SearchKind::Movie => Some("2000"),
        SearchKind::Tv => Some("5000"),
    }
}

pub(super) fn build_flavour_search_url(req: &FlavourQuery<'_>) -> String {
    let base = normalize_indexer_base(req.base);
    let q_enc = utf8_percent_encode(req.query.trim(), QUERY_ESCAPE).to_string();
    let key = req.api_key.map(str::trim).filter(|s| !s.is_empty());
    let cat = category_id(req.kind);

    match req.flavour {
        IndexerFlavour::JackettV2 => {
            // Manual jac.red and key-less Jackett v2 deployments accept `apikey=null`.
            let k_val = match key {
                Some(k) => utf8_percent_encode(k, QUERY_ESCAPE).to_string(),
                None => "null".to_string(),
            };
            let mut url =
                format!("{base}/api/v2.0/indexers/all/results?apikey={k_val}&Query={q_enc}");
            if let Some(c) = cat {
                url.push_str("&Category[]=");
                url.push_str(c);
            }
            url
        }
        IndexerFlavour::ProwlarrV1 => {
            let mut url = format!("{base}/api/v1/search?query={q_enc}&type=search");
            if let Some(c) = cat {
                url.push_str("&categories=");
                url.push_str(c);
            }
            if let Some(k) = key {
                url.push_str("&apikey=");
                url.push_str(&utf8_percent_encode(k, QUERY_ESCAPE).to_string());
            }
            url
        }
        IndexerFlavour::TorznabXml => {
            let trimmed = req.base.trim().trim_end_matches('/');
            let feed = if trimmed.to_ascii_lowercase().ends_with("/api")
                || trimmed.to_ascii_lowercase().contains("/torznab/api")
            {
                trimmed.to_string()
            } else {
                format!("{base}/api")
            };
            let mut url = format!("{feed}?t=search&q={q_enc}");
            if let Some(c) = cat {
                url.push_str("&cat=");
                url.push_str(c);
            }
            if let Some(k) = key {
                url.push_str("&apikey=");
                url.push_str(&utf8_percent_encode(k, QUERY_ESCAPE).to_string());
            }
            url
        }
    }
}

pub(super) fn parse_flavour_response(
    flavour: IndexerFlavour,
    body: &[u8],
) -> Option<Vec<SearchReleaseHit>> {
    match flavour {
        IndexerFlavour::JackettV2 => parse_jackett_v2_json(body),
        IndexerFlavour::ProwlarrV1 => parse_prowlarr_v1_json(body),
        IndexerFlavour::TorznabXml => parse_torznab_xml(body),
    }
}

pub(super) fn extract_infohash(input: &str) -> Option<String> {
    InfoHash::extract_lenient(input).map(|h| h.as_hex())
}

fn value_str<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(Value::String(s)) = obj.get(*key) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn value_u64(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> u64 {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v.as_u64() {
                return n;
            }
            if let Some(f) = v.as_f64() {
                if f.is_finite() && f >= 0.0 {
                    return f as u64;
                }
            }
            if let Some(s) = v.as_str() {
                if let Ok(n) = s.trim().parse::<u64>() {
                    return n;
                }
            }
        }
    }
    0
}

fn push_category(out: &mut Vec<u32>, val: &Value) {
    let parsed = val
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<u32>().ok()))
        .or_else(|| {
            val.as_object()
                .and_then(|o| o.get("id").or_else(|| o.get("ID")))
                .and_then(|v| {
                    v.as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u32>().ok()))
                })
        });
    if let Some(cat) = parsed.filter(|&c| c > 0 && !out.contains(&c)) {
        out.push(cat);
    }
}

fn parse_categories(entry: &serde_json::Map<String, Value>, keys: &[&str]) -> Vec<u32> {
    let mut out = Vec::new();
    for key in keys {
        let Some(val) = entry.get(*key) else {
            continue;
        };
        match val {
            Value::Array(items) => {
                for item in items {
                    push_category(&mut out, item);
                }
            }
            _ => push_category(&mut out, val),
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}

fn parse_jackett_v2_json(body: &[u8]) -> Option<Vec<SearchReleaseHit>> {
    let val: Value = serde_json::from_slice(body).ok()?;
    let results = val
        .as_object()?
        .get("Results")
        .or_else(|| val.as_object()?.get("results"))?
        .as_array()?;
    let mut hits = Vec::with_capacity(results.len());
    for item in results {
        let Some(entry) = item.as_object() else {
            continue;
        };
        let Some(title) = value_str(entry, &["Title", "title"]).map(str::to_string) else {
            continue;
        };
        let magnet = value_str(entry, &["MagnetUri", "magnetUri", "magnet"]).map(str::to_string);
        let link = value_str(entry, &["Link", "link"]).map(str::to_string);
        let raw_hash = value_str(entry, &["InfoHash", "infoHash", "hash"]);
        let hash = raw_hash
            .and_then(extract_infohash)
            .or_else(|| magnet.as_deref().and_then(extract_infohash))
            .or_else(|| link.as_deref().and_then(extract_infohash));
        if magnet.is_none() && link.is_none() && hash.is_none() {
            continue;
        }
        let info = parse_jacred_info(entry);
        let raw_size = value_u64(entry, &["Size", "size"]);
        let size_bytes = if raw_size > 0 {
            raw_size
        } else {
            info.size_bytes
                .or_else(|| magnet.as_deref().and_then(extract_magnet_xl))
                .unwrap_or(0)
        };
        hits.push(SearchReleaseHit {
            title,
            magnet,
            link,
            hash,
            size_bytes,
            seeders: value_u64(entry, &["Seeders", "seeders"]),
            peers: value_u64(entry, &["Peers", "peers", "Leechers", "leechers"]),
            tracker: value_str(entry, &["Tracker", "tracker", "TrackerId"]).map(str::to_string),
            quality: info.quality,
            dynamic_range: info.dynamic_range,
            voices: info.voices,
            categories: parse_categories(entry, &["Category", "category", "categories"]),
        });
    }
    Some(hits)
}

fn parse_prowlarr_v1_json(body: &[u8]) -> Option<Vec<SearchReleaseHit>> {
    let val: Value = serde_json::from_slice(body).ok()?;
    let arr = val.as_array()?;
    let mut hits = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(entry) = item.as_object() else {
            continue;
        };
        let Some(title) = value_str(entry, &["title", "Title"]).map(str::to_string) else {
            continue;
        };
        let magnet = value_str(entry, &["magnetUrl", "MagnetUrl", "magnet"]).map(str::to_string);
        let link = value_str(entry, &["downloadUrl", "DownloadUrl"])
            .or_else(|| value_str(entry, &["guid"]).filter(|g| g.starts_with("magnet:")))
            .map(str::to_string);
        let raw_hash = value_str(entry, &["infoHash", "InfoHash", "hash"]);
        let hash = raw_hash
            .and_then(extract_infohash)
            .or_else(|| magnet.as_deref().and_then(extract_infohash))
            .or_else(|| link.as_deref().and_then(extract_infohash));
        if magnet.is_none() && link.is_none() && hash.is_none() {
            continue;
        }
        let raw_size = value_u64(entry, &["size", "Size"]);
        let size_bytes = if raw_size > 0 {
            raw_size
        } else {
            magnet.as_deref().and_then(extract_magnet_xl).unwrap_or(0)
        };
        hits.push(SearchReleaseHit {
            title,
            magnet,
            link,
            hash,
            size_bytes,
            seeders: value_u64(entry, &["seeders", "Seeders"]),
            peers: value_u64(entry, &["leechers", "Leechers", "peers", "Peers"]),
            tracker: value_str(entry, &["indexer", "Indexer", "tracker"]).map(str::to_string),
            quality: None,
            dynamic_range: None,
            voices: None,
            categories: parse_categories(entry, &["categories", "Categories", "category"]),
        });
    }
    Some(hits)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_pasted_jackett_prowlarr_and_torznab_urls() {
        assert_eq!(
            normalize_indexer_base(
                "http://127.0.0.1:9117/api/v2.0/indexers/all/results/torznab/api?t=caps"
            ),
            "http://127.0.0.1:9117"
        );
        assert_eq!(
            normalize_indexer_base(
                "https://search.example.com/jackett/api/v2.0/indexers/rutor/results"
            ),
            "https://search.example.com/jackett"
        );
        assert_eq!(
            normalize_indexer_base("prowlarr.local:9696/api/v1/search?query=dune"),
            "http://prowlarr.local:9696"
        );
        assert_eq!(
            normalize_indexer_base("https://torz.example.com/torznab/api/"),
            "https://torz.example.com"
        );
    }

    #[test]
    fn jackett_v2_uses_apikey_null_when_empty() {
        let url = build_flavour_search_url(&FlavourQuery {
            flavour: IndexerFlavour::JackettV2,
            base: "https://jac.red/",
            query: "Dune 2021",
            api_key: None,
            kind: SearchKind::Any,
        });
        assert!(url.contains("apikey=null"), "expected apikey=null in {url}");
        assert!(url.starts_with("https://jac.red/api/v2.0/indexers/all/results?"));

        let with_key = build_flavour_search_url(&FlavourQuery {
            flavour: IndexerFlavour::JackettV2,
            base: "http://127.0.0.1:9117",
            query: "Dune",
            api_key: Some("secret-k"),
            kind: SearchKind::Any,
        });
        assert!(with_key.contains("apikey=secret-k"));
    }

    #[test]
    fn appends_category_filter_for_movie_and_tv_across_flavours() {
        let j_tv = build_flavour_search_url(&FlavourQuery {
            flavour: IndexerFlavour::JackettV2,
            base: "https://jac.red/",
            query: "Nature",
            api_key: None,
            kind: SearchKind::Tv,
        });
        assert!(j_tv.contains("Category[]=5000"), "{j_tv}");

        let j_movie = build_flavour_search_url(&FlavourQuery {
            flavour: IndexerFlavour::JackettV2,
            base: "https://jac.red/",
            query: "Nature",
            api_key: None,
            kind: SearchKind::Movie,
        });
        assert!(j_movie.contains("Category[]=2000"), "{j_movie}");

        let p_tv = build_flavour_search_url(&FlavourQuery {
            flavour: IndexerFlavour::ProwlarrV1,
            base: "http://prowlarr.local:9696",
            query: "Nature",
            api_key: Some("k"),
            kind: SearchKind::Tv,
        });
        assert!(p_tv.contains("categories=5000"), "{p_tv}");

        let t_movie = build_flavour_search_url(&FlavourQuery {
            flavour: IndexerFlavour::TorznabXml,
            base: "https://torz.example.com",
            query: "Nature",
            api_key: Some("k"),
            kind: SearchKind::Movie,
        });
        assert!(t_movie.contains("cat=2000"), "{t_movie}");
    }

    #[test]
    fn parses_jackett_and_prowlarr_json_hits() {
        let jackett = br#"{"Results":[{"Title":"Dune 4K","MagnetUri":"magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567","Size":5000,"Seeders":42,"Peers":10,"Tracker":"RuTracker","Category":[2000,2045]}]}"#;
        let j_hits = parse_flavour_response(IndexerFlavour::JackettV2, jackett).unwrap();
        assert_eq!(j_hits.len(), 1);
        assert_eq!(
            j_hits[0].hash.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(j_hits[0].seeders, 42);
        assert_eq!(j_hits[0].categories, vec![2000, 2045]);

        let prowlarr = br#"[{"title":"Dune HDR","infoHash":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","downloadUrl":"https://p/dl/1","size":7000,"seeders":99,"leechers":4,"indexer":"NNM","categories":[{"id":5000}]}] "#;
        let p_hits = parse_flavour_response(IndexerFlavour::ProwlarrV1, prowlarr).unwrap();
        assert_eq!(p_hits.len(), 1);
        assert_eq!(
            p_hits[0].hash.as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(p_hits[0].peers, 4);
        assert_eq!(p_hits[0].categories, vec![5000]);
    }

    #[test]
    fn never_emits_html_details_or_infourl_as_download_link() {
        let jackett = br#"{"Results":[{"Title":"HTML only","Details":"https://tracker.test/t/1","Seeders":5}]}"#;
        let j_hits = parse_flavour_response(IndexerFlavour::JackettV2, jackett).unwrap();
        assert!(j_hits.is_empty());

        let prowlarr = br#"[{"title":"HTML only","guid":"https://tracker.test/t/2","infoUrl":"https://tracker.test/t/2","seeders":5}]"#;
        let p_hits = parse_flavour_response(IndexerFlavour::ProwlarrV1, prowlarr).unwrap();
        assert!(p_hits.is_empty());
    }

    #[test]
    fn parses_jacred_info_quality_dr_voices_and_size_fallbacks() {
        let jacred = r#"{"Results":[{"Title":"Увидеть всё (2026) (ПМ) [WEB-DL]","MagnetUri":"magnet:?xt=urn:btih:4539935AD2C87E4C8201776F1B0902EE26BD26A9&xl=2936815616","Size":0,"Seeders":1,"Peers":1,"Tracker":"ultradox","info":{"quality":480,"videotype":"sdr","voices":["MVO"],"sizeName":"2.74 GB"}}]}"#.as_bytes();
        let hits = parse_flavour_response(IndexerFlavour::JackettV2, jacred).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].quality, Some(480));
        assert_eq!(hits[0].dynamic_range.as_deref(), Some("SDR"));
        assert_eq!(hits[0].voices.as_deref(), Some(&["MVO".to_string()][..]));
        assert_eq!(hits[0].size_bytes, 2_942_052_598);
    }
}
