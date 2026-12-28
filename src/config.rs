#![forbid(unsafe_code)]

use std::env;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Once;

pub const BITLUMEN_VERSION: &str = concat!("bitlumen ", env!("CARGO_PKG_VERSION"));
pub const DEFAULT_COORDINATOR_URL: &str = "https://acme.bitlumen.org";
pub const DEFAULT_DIRECT_DOMAIN: &str = "d.bitlumen.org";
pub const DEFAULT_PORT: u16 = 8090;
pub const DEFAULT_PEER_PORT: u16 = 6882;
#[cfg(target_os = "android")]
pub const MIN_ENGINE_MEM_MB: u64 = 64;
#[cfg(not(target_os = "android"))]
pub const MIN_ENGINE_MEM_MB: u64 = 256;
#[cfg(target_os = "android")]
pub const MAX_ENGINE_MEM_MB: u64 = 192;
#[cfg(not(target_os = "android"))]
pub const MAX_ENGINE_MEM_MB: u64 = 1024;
#[cfg(target_os = "android")]
pub const FALLBACK_ENGINE_MEM_MB: u64 = 128;
#[cfg(not(target_os = "android"))]
pub const FALLBACK_ENGINE_MEM_MB: u64 = 512;

pub const SYSTEM_CA_CANDIDATES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
];

static INIT_CRYPTO: Once = Once::new();

pub fn install_ring_crypto_provider() {
    INIT_CRYPTO.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub host: String,
    pub port: u16,
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub engine_mem_total_mb: u64,
    pub engine_mem_override_mb: Option<u64>,
    pub engine_peer_port: u16,
    pub engine_tick_ms: i64,
    pub engine_dials_per_sec: i64,
    pub engine_deadline_mb: u64,
    pub ffmpeg_dir: Option<PathBuf>,
    pub allowed_hosts: Vec<String>,
    pub is_android: bool,
    pub trust_proxy: bool,
    pub auth_password: Option<String>,
    pub tls_cert_file: Option<PathBuf>,
    pub tls_key_file: Option<PathBuf>,
    pub coordinator_url: Option<String>,
    pub direct_domain: String,
    pub public_ip: Option<IpAddr>,
    pub pair_url: Option<String>,
    pub beacon_urls: Vec<String>,
    pub indexer_url: Option<String>,
    pub indexer_key: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".to_string(),
            port: DEFAULT_PORT,
            data_dir: PathBuf::from("/data"),
            db_path: PathBuf::from("/data/bitlumen.sqlite"),
            engine_mem_total_mb: FALLBACK_ENGINE_MEM_MB,
            engine_mem_override_mb: None,
            engine_peer_port: DEFAULT_PEER_PORT,
            engine_tick_ms: 100,
            engine_dials_per_sec: 100,
            engine_deadline_mb: 16,
            ffmpeg_dir: None,
            allowed_hosts: Vec::new(),
            is_android: cfg!(target_os = "android"),
            trust_proxy: false,
            auth_password: None,
            tls_cert_file: None,
            tls_key_file: None,
            coordinator_url: Some(DEFAULT_COORDINATOR_URL.to_string()),
            direct_domain: DEFAULT_DIRECT_DOMAIN.to_string(),
            public_ip: None,
            pair_url: None,
            beacon_urls: Vec::new(),
            indexer_url: None,
            indexer_key: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

impl AppConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|k| env::var(k).ok())
    }

    pub fn from_lookup<F>(get: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let host = non_empty(get("HOST")).unwrap_or_else(|| "0.0.0.0".to_string());
        let port = match non_empty(get("PORT")) {
            Some(raw) => parse_port(&raw, "PORT")?,
            None => DEFAULT_PORT,
        };
        let data_dir = non_empty(get("DATA_DIR"))
            .or_else(|| non_empty(get("BITLUMEN_DATA_DIR")))
            .map(PathBuf::from)
            .unwrap_or_else(|| default_data_dir_from_lookup(&get));
        let db_path = match non_empty(get("DB_PATH")) {
            Some(p) => PathBuf::from(p),
            None => data_dir.join("bitlumen.sqlite"),
        };

        let storage = non_empty(get("ENGINE_STORAGE_MODE"))
            .or_else(|| non_empty(get("ENGINE_STORAGE")))
            .unwrap_or_else(|| "memory".to_string());
        if storage != "memory" {
            return Err(ConfigError(format!(
                "ENGINE_STORAGE_MODE={storage} is unsupported; only 'memory' is allowed"
            )));
        }

        let is_android = cfg!(target_os = "android");
        let engine_mem_override_mb =
            parse_mem_override_mb(non_empty(get("ENGINE_MEM_TOTAL_MB")), is_android)?;
        let engine_mem_total_mb =
            engine_mem_override_mb.unwrap_or_else(default_engine_mem_total_mb);

        let engine_peer_port = match non_empty(get("ENGINE_PEER_PORT")) {
            Some(raw) => parse_port(&raw, "ENGINE_PEER_PORT")?,
            None => DEFAULT_PEER_PORT,
        };
        let engine_tick_ms =
            parse_i64_range(get("ENGINE_TICK_MS"), "ENGINE_TICK_MS", 10..=5000, 100)?;
        let engine_dials_per_sec = parse_i64_range(
            get("ENGINE_DIALS_PER_SEC"),
            "ENGINE_DIALS_PER_SEC",
            1..=10000,
            100,
        )?;
        let engine_deadline_mb = parse_i64_range(
            get("ENGINE_DEADLINE_MB"),
            "ENGINE_DEADLINE_MB",
            1..=1024,
            16,
        )? as u64;
        let ffmpeg_dir = non_empty(get("BITLUMEN_FFMPEG_DIR")).map(PathBuf::from);
        let allowed_hosts = parse_comma_list(get("BITLUMEN_ALLOWED_HOSTS"), true);

        let trust_proxy = parse_bool_env(get("TRUST_PROXY"));

        let tls_cert_file = non_empty(get("BITLUMEN_TLS_CERT")).map(PathBuf::from);
        let tls_key_file = non_empty(get("BITLUMEN_TLS_KEY")).map(PathBuf::from);
        let coordinator_url = resolve_coordinator_url(get("DIRECT_TLS_COORDINATOR_URL").as_deref());
        let direct_domain = non_empty(get("DIRECT_TLS_DOMAIN"))
            .map(|d| d.trim_end_matches('.').to_lowercase())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| DEFAULT_DIRECT_DOMAIN.to_string());

        let public_ip = match non_empty(get("BITLUMEN_PUBLIC_IP")) {
            Some(raw) => Some(
                raw.parse::<IpAddr>()
                    .map_err(|_| ConfigError(format!("invalid BITLUMEN_PUBLIC_IP: {raw}")))?,
            ),
            None => None,
        };

        let beacon_urls = parse_comma_list(get("BITLUMEN_BEACON_URL"), false);

        Ok(Self {
            host,
            port,
            data_dir,
            db_path,
            engine_mem_total_mb,
            engine_mem_override_mb,
            engine_peer_port,
            engine_tick_ms,
            engine_dials_per_sec,
            engine_deadline_mb,
            ffmpeg_dir,
            allowed_hosts,
            is_android: cfg!(target_os = "android"),
            trust_proxy,
            auth_password: non_empty(get("BITLUMEN_PASS")),
            tls_cert_file,
            tls_key_file,
            coordinator_url,
            direct_domain,
            public_ip,
            pair_url: non_empty(get("BITLUMEN_PAIR_URL")),
            beacon_urls,
            indexer_url: non_empty(get("BITLUMEN_INDEXER_URL")),
            indexer_key: non_empty(get("BITLUMEN_INDEXER_KEY")),
        })
    }
}

pub fn resolve_coordinator_url(raw: Option<&str>) -> Option<String> {
    let trimmed = raw.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return Some(DEFAULT_COORDINATOR_URL.to_string());
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "off" | "0" | "false" | "none" => None,
        _ => Some(trimmed.to_string()),
    }
}

pub fn probe_ca_bundle(candidates: &[&str]) -> Option<PathBuf> {
    for candidate in candidates {
        let p = Path::new(candidate);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    None
}

pub fn resolve_windows_data_dir(
    portable_env: Option<&str>,
    local_app_data: Option<&str>,
    exe_dir: Option<&Path>,
) -> PathBuf {
    let is_portable = portable_env.map(str::trim) == Some("1")
        || exe_dir.is_some_and(|dir| dir.join(".portable").is_file());
    if is_portable {
        return exe_dir.unwrap_or_else(|| Path::new(".")).join("data");
    }
    if let Some(local) = local_app_data.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(local).join("BitLumen");
    }
    exe_dir.unwrap_or_else(|| Path::new(".")).join("data")
}

/// On macOS, stores data under `~/Library/Application Support/BitLumen`.
pub fn resolve_macos_data_dir(home: Option<&str>) -> PathBuf {
    if let Some(dir) = home.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir)
            .join("Library")
            .join("Application Support")
            .join("BitLumen");
    }
    PathBuf::from("./data")
}

pub(crate) fn default_data_dir_from_lookup<F>(get: &F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    if cfg!(target_os = "windows") {
        let exe_dir = env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        return resolve_windows_data_dir(
            get("BITLUMEN_PORTABLE").as_deref(),
            get("LOCALAPPDATA").as_deref(),
            exe_dir.as_deref(),
        );
    }
    if cfg!(target_os = "macos") {
        return resolve_macos_data_dir(get("HOME").as_deref());
    }
    PathBuf::from("/data")
}

pub fn compute_engine_mem_budget_mb(total_host_mb: u64, is_android: bool) -> u64 {
    if is_android {
        (total_host_mb / 12).clamp(64, 192)
    } else {
        (total_host_mb / 4).clamp(256, 1024)
    }
}

pub fn detect_host_ram_mb() -> Option<u64> {
    #[cfg(windows)]
    {
        crate::windows_tray::host_ram_mb()
    }
    #[cfg(target_os = "macos")]
    {
        crate::sys_unix::macos_host_ram_mb()
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let content = std::fs::read_to_string("/proc/meminfo").ok()?;
        parse_meminfo_total_mb(&content)
    }
}

pub fn default_engine_mem_total_mb() -> u64 {
    detect_host_ram_mb()
        .map(|mb| compute_engine_mem_budget_mb(mb, cfg!(target_os = "android")))
        .unwrap_or(FALLBACK_ENGINE_MEM_MB)
}

fn parse_meminfo_total_mb(meminfo: &str) -> Option<u64> {
    for line in meminfo.lines() {
        let Some(rest) = line.strip_prefix("MemTotal:") else {
            continue;
        };
        let kb_str = rest.split_whitespace().next()?;
        let kb = kb_str.parse::<u64>().ok()?;
        return Some(kb / 1024);
    }
    None
}

pub fn compute_mem_total_mb_from_meminfo(meminfo: &str) -> Option<u64> {
    parse_meminfo_total_mb(meminfo)
        .map(|mb| compute_engine_mem_budget_mb(mb, cfg!(target_os = "android")))
}

fn parse_comma_list(raw: Option<String>, normalize_host: bool) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(|s| {
            let trimmed = s.trim();
            if normalize_host {
                trimmed.trim_end_matches('.').to_ascii_lowercase()
            } else {
                trimmed.to_string()
            }
        })
        .filter(|s| !s.is_empty())
        .collect()
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.and_then(|s| {
        let t = s.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    })
}

fn parse_bool_env(v: Option<String>) -> bool {
    matches!(
        non_empty(v).as_deref(),
        Some("1") | Some("true") | Some("TRUE")
    )
}

fn parse_mem_override_mb(
    raw: Option<String>,
    is_android: bool,
) -> Result<Option<u64>, ConfigError> {
    let Some(raw) = raw else { return Ok(None) };
    let max_override = if is_android { 512 } else { 4096 };
    raw.parse::<u64>()
        .ok()
        .filter(|&v| (32..=max_override).contains(&v))
        .map(Some)
        .ok_or_else(|| {
            ConfigError(format!(
                "invalid ENGINE_MEM_TOTAL_MB: {raw} (expected 32..={max_override})"
            ))
        })
}

fn parse_port(raw: &str, name: &str) -> Result<u16, ConfigError> {
    let parsed: u16 = raw
        .parse()
        .map_err(|_| ConfigError(format!("invalid {name}: {raw}")))?;
    if parsed == 0 {
        return Err(ConfigError(format!("{name} must be 1..=65535")));
    }
    Ok(parsed)
}

fn parse_i64_range(
    raw: Option<String>,
    name: &str,
    bounds: std::ops::RangeInclusive<i64>,
    default: i64,
) -> Result<i64, ConfigError> {
    match non_empty(raw) {
        Some(v) => v
            .parse::<i64>()
            .ok()
            .filter(|&n| bounds.contains(&n))
            .ok_or_else(|| ConfigError(format!("invalid {name}: {v}"))),
        None => Ok(default),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn meminfo_scales_proportionally_and_clamps() {
        // 512 MiB host -> 128 MiB -> clamped to 256 MiB
        assert_eq!(
            compute_mem_total_mb_from_meminfo("MemTotal:         524288 kB\n"),
            Some(256)
        );
        // 2 GiB host -> 512 MiB
        assert_eq!(
            compute_mem_total_mb_from_meminfo("MemTotal:        2097152 kB\n"),
            Some(512)
        );
        // 16 GiB host -> 4096 MiB -> clamped to 1024 MiB
        assert_eq!(
            compute_mem_total_mb_from_meminfo("MemTotal:       16777216 kB\n"),
            Some(1024)
        );
        assert_eq!(compute_mem_total_mb_from_meminfo("unrelated"), None);
    }

    #[test]
    fn coordinator_url_disable_values() {
        assert_eq!(
            resolve_coordinator_url(None).as_deref(),
            Some(DEFAULT_COORDINATOR_URL)
        );
        assert_eq!(resolve_coordinator_url(Some("off")), None);
        assert_eq!(resolve_coordinator_url(Some("0")), None);
        assert_eq!(resolve_coordinator_url(Some("FALSE")), None);
        assert_eq!(resolve_coordinator_url(Some("none")), None);
        assert_eq!(
            resolve_coordinator_url(Some("https://coord.example")),
            Some("https://coord.example".to_string())
        );
    }

    #[test]
    fn config_rejects_disk_storage_mode_and_parses_env() {
        let mut map = HashMap::new();
        map.insert("PORT", "9090");
        map.insert("ENGINE_MEM_TOTAL_MB", "384");
        map.insert("ENGINE_STORAGE_MODE", "memory");
        map.insert("BITLUMEN_BEACON_URL", "http://a:1, http://b:2");
        let cfg = AppConfig::from_lookup(|k| map.get(k).map(|v| (*v).to_string())).unwrap();
        assert_eq!(cfg.port, 9090);
        assert_eq!(cfg.engine_mem_total_mb, 384);
        assert_eq!(cfg.beacon_urls, vec!["http://a:1", "http://b:2"]);

        map.insert("ENGINE_STORAGE_MODE", "disk");
        assert!(AppConfig::from_lookup(|k| map.get(k).map(|v| (*v).to_string())).is_err());
    }

    #[test]
    fn data_dir_falls_back_to_bitlumen_data_dir() {
        let mut map = HashMap::new();
        map.insert("BITLUMEN_DATA_DIR", "/var/lib/bitlumen");
        let cfg = AppConfig::from_lookup(|k| map.get(k).map(|v| (*v).to_string())).unwrap();
        assert_eq!(cfg.data_dir, PathBuf::from("/var/lib/bitlumen"));

        map.insert("DATA_DIR", "/custom/data");
        let cfg2 = AppConfig::from_lookup(|k| map.get(k).map(|v| (*v).to_string())).unwrap();
        assert_eq!(cfg2.data_dir, PathBuf::from("/custom/data"));
    }

    #[test]
    fn ca_bundle_probe_picks_first_existing_file() {
        let dir = env::temp_dir().join(format!("bl-ca-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ca.crt");
        std::fs::write(&file, b"cert").unwrap();
        let missing = dir.join("missing.crt");
        let missing_s = missing.to_string_lossy().to_string();
        let file_s = file.to_string_lossy().to_string();
        assert_eq!(probe_ca_bundle(&[&missing_s, &file_s]), Some(file.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_latency_defaults_fill_missing_and_preserve_explicit() {
        let defaults = AppConfig::from_lookup(|_| None).unwrap();
        assert_eq!(defaults.engine_tick_ms, 100);
        assert_eq!(defaults.engine_dials_per_sec, 100);
        assert_eq!(defaults.engine_deadline_mb, 16);

        let overrides = HashMap::from([
            ("ENGINE_DIALS_PER_SEC", "250"),
            ("ENGINE_TICK_MS", "50"),
            ("ENGINE_DEADLINE_MB", "32"),
            ("BITLUMEN_ALLOWED_HOSTS", "Box.local, tv.lan."),
        ]);
        let cfg = AppConfig::from_lookup(|k| overrides.get(k).map(|v| (*v).to_string())).unwrap();
        assert_eq!(cfg.engine_tick_ms, 50);
        assert_eq!(cfg.engine_dials_per_sec, 250);
        assert_eq!(cfg.engine_deadline_mb, 32);
        assert_eq!(cfg.allowed_hosts, vec!["box.local", "tv.lan"]);
    }

    #[test]
    fn android_and_desktop_ram_scaling_profiles() {
        assert_eq!(compute_engine_mem_budget_mb(1536, true), 128);
        assert_eq!(compute_engine_mem_budget_mb(2048, true), 170);
        assert_eq!(compute_engine_mem_budget_mb(4096, true), 192);
        assert_eq!(compute_engine_mem_budget_mb(512, true), 64);
        assert_eq!(compute_engine_mem_budget_mb(4096, false), 1024);
    }

    #[test]
    fn windows_portable_data_dir_resolution() {
        let dir = env::temp_dir().join(format!("bl-port-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(
            resolve_windows_data_dir(None, Some("C:\\Users\\Bob\\AppData\\Local"), Some(&dir)),
            PathBuf::from("C:\\Users\\Bob\\AppData\\Local").join("BitLumen")
        );
        assert_eq!(
            resolve_windows_data_dir(
                Some("1"),
                Some("C:\\Users\\Bob\\AppData\\Local"),
                Some(&dir)
            ),
            dir.join("data")
        );

        std::fs::write(dir.join(".portable"), b"").unwrap();
        assert_eq!(
            resolve_windows_data_dir(None, Some("C:\\Users\\Bob\\AppData\\Local"), Some(&dir)),
            dir.join("data")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn macos_data_dir_resolution() {
        assert_eq!(
            resolve_macos_data_dir(Some("/Users/alice")),
            PathBuf::from("/Users/alice/Library/Application Support/BitLumen")
        );
        assert_eq!(resolve_macos_data_dir(Some("")), PathBuf::from("./data"));
        assert_eq!(resolve_macos_data_dir(None), PathBuf::from("./data"));
    }
}
