use std::path::PathBuf;

use serde::Serialize;
use serde_json::{Map, Value};
use url::Url;

use crate::config::{AppConfig, DEFAULT_COORDINATOR_URL};
use crate::db::BitlumenSettings;

pub(crate) struct EffectiveNetworkConfig {
    pub(crate) mode: String,
    pub(crate) coordinator_url: Option<String>,
    pub(crate) direct_domain: String,
    pub(crate) custom_url: String,
    pub(crate) https_via: String,
    pub(crate) tls_cert_file: Option<PathBuf>,
    pub(crate) tls_key_file: Option<PathBuf>,
    pub(crate) port: u16,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NetworkStatusDto {
    pub(crate) mode: String,
    pub(crate) coordinator_url: String,
    pub(crate) direct_domain: String,
    pub(crate) custom_url: String,
    pub(crate) https_via: String,
    pub(crate) tls_cert_file: String,
    pub(crate) tls_key_file: String,
    pub(crate) running_port: u16,
    pub(crate) configured_port: u16,
    pub(crate) restart_required: bool,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct NetworkConfigPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    network_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coordinator_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    direct_domain: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    custom_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    https_via: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tls_cert_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tls_key_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listen_port: Option<u16>,
}

fn non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

pub(crate) fn resolve_effective_network(
    cfg: &AppConfig,
    settings: &BitlumenSettings,
) -> EffectiveNetworkConfig {
    let explicit = settings.network_mode.trim();
    let mode = if matches!(explicit, "coordinator" | "custom" | "ip") {
        explicit
    } else if cfg.tls_cert_file.is_some() && cfg.coordinator_url.is_none() {
        "custom"
    } else if cfg.coordinator_url.is_none() {
        "ip"
    } else {
        "coordinator"
    };

    let coordinator_url = if mode == "coordinator" {
        non_empty(&settings.coordinator_url)
            .or_else(|| cfg.coordinator_url.clone())
            .or_else(|| (explicit == "coordinator").then(|| DEFAULT_COORDINATOR_URL.to_string()))
    } else {
        None
    };

    let direct_domain = non_empty(&settings.direct_domain)
        .map(|d| d.trim_end_matches('.').to_ascii_lowercase())
        .unwrap_or_else(|| cfg.direct_domain.clone());

    let via_raw = settings.https_via.trim();
    let https_via = if via_raw == "certs" || (via_raw.is_empty() && cfg.tls_cert_file.is_some()) {
        "certs"
    } else {
        "proxy"
    };

    let (tls_cert_file, tls_key_file) = if mode == "custom" && https_via == "certs" {
        (
            non_empty(&settings.tls_cert_file)
                .map(PathBuf::from)
                .or_else(|| cfg.tls_cert_file.clone()),
            non_empty(&settings.tls_key_file)
                .map(PathBuf::from)
                .or_else(|| cfg.tls_key_file.clone()),
        )
    } else {
        (None, None)
    };

    let port = if settings.listen_port > 0 {
        settings.listen_port
    } else {
        cfg.port
    };

    EffectiveNetworkConfig {
        mode: mode.to_string(),
        coordinator_url,
        direct_domain,
        custom_url: settings.custom_url.trim().trim_end_matches('/').to_string(),
        https_via: https_via.to_string(),
        tls_cert_file,
        tls_key_file,
        port,
    }
}

pub(crate) fn build_network_status(
    cfg: &AppConfig,
    settings: &BitlumenSettings,
    running_port: u16,
) -> NetworkStatusDto {
    let eff = resolve_effective_network(cfg, settings);
    let port_differs = running_port > 0 && eff.port > 0 && eff.port != running_port;
    let tls_differs = eff.coordinator_url != cfg.coordinator_url
        || eff.direct_domain != cfg.direct_domain
        || eff.tls_cert_file != cfg.tls_cert_file
        || eff.tls_key_file != cfg.tls_key_file;

    NetworkStatusDto {
        mode: eff.mode,
        coordinator_url: eff
            .coordinator_url
            .unwrap_or_else(|| DEFAULT_COORDINATOR_URL.to_string()),
        direct_domain: eff.direct_domain,
        custom_url: eff.custom_url,
        https_via: eff.https_via,
        tls_cert_file: eff
            .tls_cert_file
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        tls_key_file: eff
            .tls_key_file
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        running_port,
        configured_port: if eff.port > 0 { eff.port } else { running_port },
        restart_required: port_differs || tls_differs,
    }
}

pub(super) fn parse_network_patch(obj: &Map<String, Value>) -> Result<NetworkConfigPatch, String> {
    let mut patch = NetworkConfigPatch::default();
    if let Some(v) = read_str(obj, "networkMode")? {
        let m = v.trim();
        if !matches!(m, "" | "coordinator" | "custom" | "ip") {
            return Err("networkMode must be coordinator, custom, or ip".to_string());
        }
        patch.network_mode = Some(m.to_string());
    }
    if let Some(v) = read_str(obj, "coordinatorUrl")? {
        patch.coordinator_url = Some(validate_https_url(v, "coordinatorUrl")?);
    }
    if let Some(v) = read_str(obj, "customUrl")? {
        patch.custom_url = Some(validate_https_url(v, "customUrl")?);
    }
    if let Some(v) = read_str(obj, "directDomain")? {
        patch.direct_domain = Some(validate_domain(v)?);
    }
    if let Some(v) = read_str(obj, "httpsVia")? {
        let via = v.trim();
        if !matches!(via, "" | "proxy" | "certs") {
            return Err("httpsVia must be proxy or certs".to_string());
        }
        patch.https_via = Some(via.to_string());
    }
    if let Some(v) = read_str(obj, "tlsCertFile")? {
        patch.tls_cert_file = Some(validate_path(v, "tlsCertFile")?);
    }
    if let Some(v) = read_str(obj, "tlsKeyFile")? {
        patch.tls_key_file = Some(validate_path(v, "tlsKeyFile")?);
    }
    if let Some(val) = obj.get("listenPort") {
        let port = val
            .as_i64()
            .filter(|&n| (0..=65535).contains(&n))
            .ok_or_else(|| "listenPort must be between 0 and 65535".to_string())?;
        patch.listen_port = Some(port as u16);
    }
    Ok(patch)
}

fn read_str<'a>(obj: &'a Map<String, Value>, field: &str) -> Result<Option<&'a str>, String> {
    match obj.get(field) {
        None => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| format!("{field} must be a string")),
    }
}

fn validate_https_url(raw: &str, field: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let parsed = Url::parse(trimmed).map_err(|_| format!("invalid {field}"))?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err(format!("{field} must use https://"));
    }
    Ok(trimmed.to_string())
}

fn validate_domain(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 253
        || !trimmed.contains('.')
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    {
        return Err("invalid directDomain".to_string());
    }
    Ok(trimmed)
}

fn validate_path(raw: &str, field: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.chars().any(char::is_control) {
        return Err(format!("invalid {field}"));
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolve_effective_network_handles_all_modes_and_restart_flag() {
        let cfg = AppConfig::default();
        let settings = BitlumenSettings::default();
        let status_default = build_network_status(&cfg, &settings, 8090);
        assert_eq!(status_default.mode, "coordinator");
        assert_eq!(status_default.running_port, 8090);
        assert_eq!(status_default.configured_port, 8090);
        assert!(!status_default.restart_required);

        let changed = BitlumenSettings {
            listen_port: 443,
            ..Default::default()
        };
        let status_port = build_network_status(&cfg, &changed, 8090);
        assert_eq!(status_port.configured_port, 443);
        assert!(status_port.restart_required);

        let custom = BitlumenSettings {
            network_mode: "custom".to_string(),
            custom_url: "https://tv.example.com/".to_string(),
            ..Default::default()
        };
        let eff = resolve_effective_network(&cfg, &custom);
        assert_eq!(eff.mode, "custom");
        assert_eq!(eff.coordinator_url, None);
        assert_eq!(eff.custom_url, "https://tv.example.com");
    }

    #[test]
    fn parse_network_patch_validates_fields() {
        let bad_url = json!({ "customUrl": "http://insecure.example" });
        assert!(parse_network_patch(bad_url.as_object().unwrap()).is_err());

        let bad_port = json!({ "listenPort": 70000 });
        assert!(parse_network_patch(bad_port.as_object().unwrap()).is_err());

        let good = json!({
            "networkMode": "coordinator",
            "coordinatorUrl": "https://coord.example/",
            "directDomain": "D.Example.ORG.",
            "listenPort": 443
        });
        let patch = parse_network_patch(good.as_object().unwrap()).unwrap();
        assert_eq!(patch.network_mode.as_deref(), Some("coordinator"));
        assert_eq!(
            patch.coordinator_url.as_deref(),
            Some("https://coord.example")
        );
        assert_eq!(patch.direct_domain.as_deref(), Some("d.example.org"));
        assert_eq!(patch.listen_port, Some(443));
    }
}
