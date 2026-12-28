use serde::Serialize;

use crate::db::BitlumenSettings;
use crate::ffi::EngineLimitsPatch;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RedactedCustomSourceDto {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) url: String,
    pub(crate) enabled: bool,
    pub(crate) origin: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RedactedSettingsDto {
    pub(crate) retrackers_mode: i64,
    pub(crate) torrent_disconnect_timeout: i64,
    pub(crate) friendly_name: String,
    pub(crate) download_rate_limit: i64,
    pub(crate) upload_rate_limit: i64,
    pub(crate) connections_limit: i64,
    pub(crate) jackett_url: String,
    pub(crate) prowlarr_url: String,
    pub(crate) custom_sources: Vec<RedactedCustomSourceDto>,
    pub(crate) disabled_source_ids: Vec<String>,
    pub(crate) network_mode: String,
    pub(crate) coordinator_url: String,
    pub(crate) direct_domain: String,
    pub(crate) custom_url: String,
    pub(crate) https_via: String,
    pub(crate) tls_cert_file: String,
    pub(crate) tls_key_file: String,
    pub(crate) listen_port: u16,
}

pub(crate) fn redact_settings_json(settings: &BitlumenSettings) -> RedactedSettingsDto {
    RedactedSettingsDto {
        retrackers_mode: settings.retrackers_mode,
        torrent_disconnect_timeout: settings.torrent_disconnect_timeout,
        friendly_name: settings.friendly_name.clone(),
        download_rate_limit: settings.download_rate_limit,
        upload_rate_limit: settings.upload_rate_limit,
        connections_limit: settings.connections_limit,
        jackett_url: settings.jackett_url.clone(),
        prowlarr_url: settings.prowlarr_url.clone(),
        custom_sources: settings
            .custom_sources
            .iter()
            .map(|s| RedactedCustomSourceDto {
                id: s.id.clone(),
                name: s.name.clone(),
                kind: s.kind.clone(),
                url: s.url.clone(),
                enabled: s.enabled,
                origin: s.origin.clone(),
            })
            .collect(),
        disabled_source_ids: settings.disabled_source_ids.clone(),
        network_mode: settings.network_mode.clone(),
        coordinator_url: settings.coordinator_url.clone(),
        direct_domain: settings.direct_domain.clone(),
        custom_url: settings.custom_url.clone(),
        https_via: settings.https_via.clone(),
        tls_cert_file: settings.tls_cert_file.clone(),
        tls_key_file: settings.tls_key_file.clone(),
        listen_port: settings.listen_port,
    }
}

pub(crate) struct EngineStartupLimits {
    pub(crate) upload_kbit: i64,
    pub(crate) download_kbit: i64,
    pub(crate) connections: i64,
    pub(crate) conns_per_torrent: i64,
    pub(crate) idle_min: i64,
}

fn engine_upload_kbit(upload_rate_limit_kbs: i64) -> i64 {
    if upload_rate_limit_kbs > 0 {
        upload_rate_limit_kbs.saturating_mul(8).min(100_000_000)
    } else {
        2000
    }
}

fn engine_download_kbit(download_rate_limit_kbs: i64) -> i64 {
    if download_rate_limit_kbs > 0 {
        download_rate_limit_kbs.saturating_mul(8).min(100_000_000)
    } else {
        0
    }
}

fn engine_idle_min(disconnect_timeout_sec: i64) -> i64 {
    if disconnect_timeout_sec <= 30 {
        5
    } else {
        ((disconnect_timeout_sec + 59) / 60).clamp(1, 1440)
    }
}

fn max_conns_per_torrent_cap(is_android: bool) -> i64 {
    if is_android {
        50
    } else {
        1000
    }
}

fn min_total_connections(is_android: bool) -> i64 {
    if is_android {
        120
    } else {
        200
    }
}

pub(crate) fn engine_startup_limits(
    is_android: bool,
    settings: &BitlumenSettings,
) -> EngineStartupLimits {
    let per_torrent = settings
        .connections_limit
        .clamp(1, max_conns_per_torrent_cap(is_android));
    EngineStartupLimits {
        upload_kbit: engine_upload_kbit(settings.upload_rate_limit),
        download_kbit: engine_download_kbit(settings.download_rate_limit),
        connections: (per_torrent * 4).max(min_total_connections(is_android)),
        conns_per_torrent: per_torrent,
        idle_min: engine_idle_min(settings.torrent_disconnect_timeout),
    }
}

pub(crate) fn engine_limits_from_settings(
    is_android: bool,
    settings: &BitlumenSettings,
) -> EngineLimitsPatch {
    let per_torrent = settings
        .connections_limit
        .clamp(1, max_conns_per_torrent_cap(is_android));
    // Memory budgets (`mem_total_mb`, `mem_per_torrent_mb`, `readahead_mb`) are owned solely by `RamRegulator`.
    EngineLimitsPatch {
        mem_total_mb: None,
        mem_per_torrent_mb: None,
        readahead_mb: None,
        upload_kbit: Some(engine_upload_kbit(settings.upload_rate_limit)),
        download_kbit: Some(engine_download_kbit(settings.download_rate_limit)),
        conns_per_torrent: Some(per_torrent),
        connections: Some((per_torrent * 4).max(min_total_connections(is_android))),
        idle_min: Some(engine_idle_min(settings.torrent_disconnect_timeout)),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn limits_clamp_rates_and_delegate_memory_to_ram_regulator() {
        let settings = BitlumenSettings {
            download_rate_limit: 500_000_000,
            upload_rate_limit: 500_000_000,
            connections_limit: 500,
            ..Default::default()
        };
        let startup = engine_startup_limits(false, &settings);
        assert_eq!(startup.download_kbit, 100_000_000);
        assert_eq!(startup.upload_kbit, 100_000_000);

        let patch = engine_limits_from_settings(false, &settings);
        assert_eq!(patch.mem_total_mb, None);
        assert_eq!(patch.mem_per_torrent_mb, None);
        assert_eq!(patch.readahead_mb, None);
        assert_eq!(patch.download_kbit, Some(100_000_000));
        assert_eq!(patch.upload_kbit, Some(100_000_000));

        let android_patch = engine_limits_from_settings(true, &settings);
        assert_eq!(android_patch.mem_total_mb, None);
        assert_eq!(android_patch.conns_per_torrent, Some(50));
        assert_eq!(android_patch.connections, Some(200));
    }
}
