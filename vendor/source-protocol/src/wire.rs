use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: &str = "1.2.0";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthResponse {
    pub service: String,
    pub version: String,
    pub contract: String,
    pub reach: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetches: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seeks: Option<bool>,
    /// HLS addresses take `sid` (one playback per value) and keep it on every child address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sid: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancels: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tombstones: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notices: Option<bool>,
    #[serde(rename = "mediaOrigins", skip_serializing_if = "Option::is_none")]
    pub media_origins: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceTokenResponse {
    pub token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceClaimResponse {
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeUser {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeAccess {
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeResponse {
    pub user: MeUser,
    pub access: MeAccess,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SourceChapter {
    pub start_sec: i64,
    pub end_sec: i64,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubtitleItem {
    pub id: String,
    pub lang: String,
    pub label: String,
    pub url: String,
    pub format: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SourceItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chapters: Option<Vec<SourceChapter>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_bps: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dynamic_range: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voices: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle_langs: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitles: Option<Vec<SubtitleItem>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seeders: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peers: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tracker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mirrors: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub growing: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seeks: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ordered_master: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storyboard_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable_ingest: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub single_rendition: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct JobStatsWire {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_bps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_bps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peers: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seeders: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta_sec: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct JobWire {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<JobStatsWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digital: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ResolveResponse {
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_seasons: Option<Vec<u32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<SourceItem>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitles: Option<Vec<SubtitleItem>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<JobWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_sec: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProgressResponse {
    pub job: Option<JobWire>,
    pub playable: bool,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LibraryItem {
    #[serde(rename = "type")]
    pub kind: String,
    pub tmdb_id: u64,
    pub added_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LibraryResponse {
    pub items: Vec<LibraryItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorBody {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digital: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl ErrorBody {
    pub fn code(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            ..Self::default()
        }
    }

    pub fn bad_field(field: impl Into<String>) -> Self {
        Self {
            error: "bad_request".to_string(),
            field: Some(field.into()),
            ..Self::default()
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn with_interval(mut self, interval: u64) -> Self {
        self.interval = Some(interval);
        self
    }

    pub fn with_retry_after(mut self, retry_after: u64) -> Self {
        self.retry_after = Some(retry_after);
        self
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn wire_json_matches_protocol_casing() {
        let item = LibraryItem {
            kind: "movie".to_string(),
            tmdb_id: 27205,
            added_at: "2026-10-07T09:00:00Z".to_string(),
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["type"], "movie");
        assert_eq!(json["tmdbId"], 27205);
        assert_eq!(json["addedAt"], "2026-10-07T09:00:00Z");

        let ch = SourceChapter {
            start_sec: 10,
            end_sec: 90,
            kind: "intro".to_string(),
            title: None,
        };
        let ch_json = serde_json::to_value(&ch).unwrap();
        assert_eq!(ch_json["startSec"], 10);
        assert_eq!(ch_json["endSec"], 90);
        assert!(ch_json.get("title").is_none());

        let src = SourceItem {
            id: Some("1".to_string()),
            url: Some("https://example.invalid/hls/master.m3u8".to_string()),
            protocol: Some("hls".to_string()),
            quality: Some(1080),
            label: Some("1080p".to_string()),
            size: Some(1024),
            duration_sec: Some(120.0),
            container: Some("mkv".to_string()),
            video_codec: Some("hevc".to_string()),
            audio: Some("EAC3 · ru · 5.1".to_string()),
            expires_at: Some("2026-10-07T09:00:00Z".to_string()),
            seeders: Some(42),
            peers: Some(5),
            tracker: Some("archive".to_string()),
            dynamic_range: Some("HDR10".to_string()),
            voices: Some(vec!["Dub (RHS)".to_string(), "Original".to_string()]),
            subtitle_langs: Some(vec!["ru".to_string(), "en".to_string()]),
            variable_ingest: Some(true),
            single_rendition: Some(true),
            ..SourceItem::default()
        };
        let src_json = serde_json::to_value(&src).unwrap();
        assert_eq!(src_json["videoCodec"], "hevc");
        assert_eq!(src_json["seeders"], 42);
        assert_eq!(src_json["peers"], 5);
        assert_eq!(src_json["tracker"], "archive");
        assert_eq!(src_json["dynamicRange"], "HDR10");
        assert_eq!(src_json["variableIngest"], true);
        assert_eq!(src_json["singleRendition"], true);
        assert_eq!(
            src_json["voices"],
            serde_json::json!(["Dub (RHS)", "Original"])
        );
        assert_eq!(src_json["subtitleLangs"], serde_json::json!(["ru", "en"]));
        assert!(src_json.get("meta").is_none());
    }

    #[test]
    fn wire_v12_pending_error_and_health_fields() {
        let pending_src = SourceItem {
            id: Some("abc:1".to_string()),
            pending: Some(true),
            variable_ingest: Some(true),
            ..SourceItem::default()
        };
        let pending_json = serde_json::to_value(&pending_src).unwrap();
        assert_eq!(pending_json["pending"], true);
        assert!(pending_json.get("url").is_none());

        let err = ErrorBody::code("authorization_pending").with_interval(2);
        let err_json = serde_json::to_value(&err).unwrap();
        assert_eq!(err_json["error"], "authorization_pending");
        assert_eq!(err_json["interval"], 2);
        assert!(err_json.get("detail").is_none());

        let bare_health = HealthResponse {
            service: "home".to_string(),
            version: "0.1.0".to_string(),
            contract: PROTOCOL_VERSION.to_string(),
            reach: "home".to_string(),
            fetches: None,
            seeks: None,
            sid: None,
            cancels: Some(true),
            tombstones: Some(true),
            notices: None,
            media_origins: None,
            label: None,
            kind: Some("library".to_string()),
            library: Some(true),
            diagnostics: Some(true),
            note: None,
            icon: None,
        };
        let health_json = serde_json::to_value(&bare_health).unwrap();
        assert_eq!(health_json["kind"], "library");
        assert_eq!(health_json["library"], true);
        assert_eq!(health_json["diagnostics"], true);
        assert_eq!(health_json["cancels"], true);
        assert_eq!(health_json["tombstones"], true);
        assert!(health_json.get("label").is_none());
        assert!(health_json.get("note").is_none());
        assert!(health_json.get("icon").is_none());

        let tok_without_sync = serde_json::to_value(DeviceTokenResponse {
            token: "dev-tok".to_string(),
            sync_token: None,
        })
        .unwrap();
        assert_eq!(tok_without_sync["token"], "dev-tok");
        assert!(tok_without_sync.get("sync_token").is_none());

        let claim_resp = serde_json::to_value(DeviceClaimResponse {
            token: "claimed-tok".to_string(),
        })
        .unwrap();
        assert_eq!(claim_resp["token"], "claimed-tok");
    }
}
