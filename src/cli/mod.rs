#![forbid(unsafe_code)]

mod env;

use std::io::Read;
use std::path::Path;

use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{params, Connection, OpenFlags};

use crate::config::{AppConfig, ConfigError, BITLUMEN_VERSION};
use crate::db::settings::read_settings_from_conn;
use crate::db::BitlumenSettings;
use crate::ui::resolve_effective_network;

pub use self::env::CliTarget;
use self::env::{resolve_target, ResolvedTarget};

const PASS_ALPHABET: &[u8; 57] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
const GENERATED_PASS_LEN: usize = 20;
const STDIN_MAX_BYTES: u64 = 1024;
const MAX_PASSWORD_LEN: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetMode {
    Generate,
    Stdin,
    Clear,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    Version,
    Run { cfg: Box<AppConfig>, headless: bool },
    Info(CliTarget),
    ResetPassword { target: CliTarget, mode: ResetMode },
}

pub fn parse_cli_args<I, S>(args: I) -> Result<CliAction, ConfigError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let items: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let rest = items.get(1..).unwrap_or(&[]);
    match rest.first().map(String::as_str) {
        Some("info") => Ok(CliAction::Info(parse_target_flags(&rest[1..])?)),
        Some("reset-password") => parse_reset_args(&rest[1..]),
        _ => parse_run_args(rest),
    }
}

fn parse_run_args(rest: &[String]) -> Result<CliAction, ConfigError> {
    let mut headless = false;
    for arg in rest {
        match arg.as_str() {
            "--version" | "-V" | "-v" => return Ok(CliAction::Version),
            "--headless" | "--console" => headless = true,
            other => return Err(ConfigError(format!("unknown CLI flag: {other}"))),
        }
    }
    Ok(CliAction::Run {
        cfg: Box::new(AppConfig::from_env()?),
        headless,
    })
}

fn parse_flag_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, ConfigError> {
    let Some(val) = args.get(*idx + 1) else {
        return Err(ConfigError(format!("{flag} requires a value")));
    };
    *idx += 1;
    Ok(val.clone())
}

fn parse_target_flags(args: &[String]) -> Result<CliTarget, ConfigError> {
    let mut target = CliTarget::default();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "--data-dir" => {
                target.data_dir = Some(parse_flag_value(args, &mut i, "--data-dir")?.into());
            }
            "--env" => {
                target.env_file = Some(parse_flag_value(args, &mut i, "--env")?.into());
            }
            other => return Err(ConfigError(format!("unknown flag for info: {other}"))),
        }
        i += 1;
    }
    Ok(target)
}

fn parse_reset_args(args: &[String]) -> Result<CliAction, ConfigError> {
    let mut target = CliTarget::default();
    let mut mode: Option<ResetMode> = None;
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "--data-dir" => {
                target.data_dir = Some(parse_flag_value(args, &mut i, "--data-dir")?.into());
            }
            "--env" => {
                target.env_file = Some(parse_flag_value(args, &mut i, "--env")?.into());
            }
            "--stdin" => {
                if mode == Some(ResetMode::Clear) {
                    return Err(ConfigError(
                        "cannot combine --stdin and --clear".to_string(),
                    ));
                }
                mode = Some(ResetMode::Stdin);
            }
            "--clear" => {
                if mode == Some(ResetMode::Stdin) {
                    return Err(ConfigError(
                        "cannot combine --stdin and --clear".to_string(),
                    ));
                }
                mode = Some(ResetMode::Clear);
            }
            other if other.starts_with('-') => {
                return Err(ConfigError(format!(
                    "unknown flag for reset-password: {other}"
                )));
            }
            _ => {
                return Err(ConfigError(
                    "pass the password via --stdin, or omit flags to generate one; never pass secrets as CLI arguments"
                        .to_string(),
                ));
            }
        }
        i += 1;
    }
    Ok(CliAction::ResetPassword {
        target,
        mode: mode.unwrap_or(ResetMode::Generate),
    })
}

pub fn run_info(target: &CliTarget) -> Result<(), String> {
    let resolved = resolve_target(target).map_err(|e| e.to_string())?;
    ensure_db_exists(&resolved.db_path)?;
    #[cfg(unix)]
    crate::sys_unix::drop_privileges_to_path_owner(&resolved.db_path)?;

    let conn = open_sqlite_readonly(&resolved.db_path)?;
    let settings = read_settings_from_conn(&conn).map_err(|e| e.to_string())?;
    let output = format_info_output(&resolved, &settings);
    print!("{output}");
    Ok(())
}

pub fn run_reset_password(target: &CliTarget, mode: ResetMode) -> Result<(), String> {
    let resolved = resolve_target(target).map_err(|e| e.to_string())?;
    ensure_db_exists(&resolved.db_path)?;
    // Read stdin while still root/owner before privilege drop.
    let next_password = match mode {
        ResetMode::Generate => generate_password()?,
        ResetMode::Stdin => read_password_from_stdin()?,
        ResetMode::Clear => String::new(),
    };
    #[cfg(unix)]
    crate::sys_unix::drop_privileges_to_path_owner(&resolved.db_path)?;

    apply_password_reset(&resolved.db_path, &next_password)?;
    match mode {
        ResetMode::Generate => {
            println!("New owner password: {next_password}");
            println!("A running bitlumen server applies this on the next login (active sessions are cleared).");
        }
        ResetMode::Stdin => {
            println!("Owner password updated.");
            println!("A running bitlumen server applies this on the next login (active sessions are cleared).");
        }
        ResetMode::Clear => {
            println!("Owner password cleared (LAN-only passwordless mode).");
            println!(
                "Warning: remote access to the Owner UI is blocked until a password is set again."
            );
        }
    }
    Ok(())
}

fn ensure_db_exists(db_path: &Path) -> Result<(), String> {
    if db_path.is_file() {
        return Ok(());
    }
    Err(format!(
        "database not found at {} (use --data-dir or --env to point to your installation)",
        db_path.display()
    ))
}

fn open_sqlite_readonly(db_path: &Path) -> Result<Connection, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags).map_err(|e| {
        format!(
            "open {} read-only: {e} (try running with sudo)",
            db_path.display()
        )
    })?;
    let _ = conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA query_only = ON;");
    Ok(conn)
}

fn apply_password_reset(db_path: &Path, new_password: &str) -> Result<(), String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags).map_err(|e| {
        format!(
            "open {} read-write: {e} (try running with sudo)",
            db_path.display()
        )
    })?;
    conn.execute_batch("PRAGMA busy_timeout = 5000; BEGIN IMMEDIATE;")
        .map_err(|e| format!("begin transaction: {e}"))?;
    let result = (|| -> Result<(), String> {
        let mut settings = read_settings_from_conn(&conn).map_err(|e| e.to_string())?;
        settings.auth_password = new_password.to_string();
        settings.auth_password_overridden = true;
        settings.auth_password_rev = settings.auth_password_rev.saturating_add(1);
        let serialized =
            serde_json::to_string(&settings).map_err(|e| format!("serialize settings: {e}"))?;
        conn.execute(
            "INSERT INTO settings (key, value_json) VALUES ('main', ?1)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![serialized],
        )
        .map_err(|e| format!("write settings: {e}"))?;
        conn.execute_batch("COMMIT;")
            .map_err(|e| format!("commit settings: {e}"))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = conn.execute_batch("ROLLBACK;");
    }
    result
}

fn generate_password() -> Result<String, String> {
    let rng = SystemRandom::new();
    let mut out = String::with_capacity(GENERATED_PASS_LEN);
    let mut buf = [0u8; 32];
    while out.len() < GENERATED_PASS_LEN {
        rng.fill(&mut buf)
            .map_err(|_| "system RNG failed while generating password".to_string())?;
        for &b in &buf {
            // 228 is the largest multiple of 57 (alphabet len) <= 256.
            if b < 228 {
                let idx = usize::from(b) % PASS_ALPHABET.len();
                out.push(char::from(PASS_ALPHABET[idx]));
                if out.len() == GENERATED_PASS_LEN {
                    break;
                }
            }
        }
    }
    Ok(out)
}

fn read_password_from_stdin() -> Result<String, String> {
    let mut raw = Vec::new();
    std::io::stdin()
        .take(STDIN_MAX_BYTES)
        .read_to_end(&mut raw)
        .map_err(|e| format!("read password from stdin: {e}"))?;
    let text = String::from_utf8(raw).map_err(|_| "password must be valid UTF-8".to_string())?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("password on stdin is empty (use --clear for LAN passwordless mode)".into());
    }
    if trimmed.len() > MAX_PASSWORD_LEN {
        return Err(format!("password exceeds {MAX_PASSWORD_LEN} bytes"));
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("password contains invalid control characters".into());
    }
    Ok(trimmed.to_string())
}

fn format_info_output(resolved: &ResolvedTarget, settings: &BitlumenSettings) -> String {
    let cfg = AppConfig {
        port: resolved.port,
        data_dir: resolved.data_dir.clone(),
        db_path: resolved.db_path.clone(),
        coordinator_url: resolved.coordinator_url.clone(),
        direct_domain: resolved.direct_domain.clone(),
        auth_password: resolved.env_pass.clone(),
        ..AppConfig::default()
    };
    let net = resolve_effective_network(&cfg, settings);
    let pw_status = if settings.auth_password_overridden {
        if settings.auth_password.trim().is_empty() {
            "not set (LAN only)"
        } else {
            "set (panel/cli)"
        }
    } else if resolved
        .env_pass
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        "set (.env)"
    } else if !settings.auth_password.trim().is_empty() {
        "set (panel/cli)"
    } else {
        "not set (LAN only)"
    };
    let mut lines = vec![
        format!("Version    : {BITLUMEN_VERSION}"),
        format!("Data dir   : {}", resolved.data_dir.display()),
        format!("Port       : {}", net.port),
        format!("Mode       : {}", net.mode),
        format!("Password   : {pw_status}"),
    ];
    if let Some(env_path) = resolved.env_source.as_deref() {
        lines.push(format!("Env file   : {}", env_path.display()));
    }
    let mut urls = read_urls_json(&resolved.data_dir.join("urls.json"));
    if net.mode == "custom" {
        let custom = net.custom_url.trim().trim_end_matches('/');
        if !custom.is_empty() && !urls.iter().any(|u| u == custom) {
            urls.insert(0, custom.to_string());
        }
    }
    if urls.is_empty() {
        lines.push("URLs       : (none recorded yet)".to_string());
    } else {
        lines.push(format!("URLs       : {}", urls.join(", ")));
    }
    let has_public_direct = !net.direct_domain.is_empty()
        && urls
            .iter()
            .any(|u| is_public_direct_url(u, &net.direct_domain));
    if net.mode == "coordinator" && !has_public_direct {
        if let Some(nid) = crate::acme::inspect_local_node_id_sync(
            &resolved.data_dir.join("tls"),
            &net.direct_domain,
        ) {
            let suffix = if net.port == 443 {
                String::new()
            } else {
                format!(":{}", net.port)
            };
            lines.push(format!(
                "Direct-TLS : https://<ip-base36>.{nid}.{}{suffix}",
                net.direct_domain
            ));
        }
    }
    lines.push(String::new());
    lines.join("\n")
}

fn is_public_direct_url(raw: &str, direct_domain: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let suffix = format!(".{direct_domain}");
    if !host.ends_with(&suffix) {
        return false;
    }
    let Some(leaf) = host.split('.').next() else {
        return false;
    };
    let ip = crate::acme::parse_base36_ipv4(leaf)
        .map(std::net::IpAddr::V4)
        .or_else(|| {
            leaf.replace('-', ".")
                .parse::<std::net::Ipv4Addr>()
                .ok()
                .map(std::net::IpAddr::V4)
        })
        .or_else(|| {
            leaf.replace('-', ":")
                .parse::<std::net::Ipv6Addr>()
                .ok()
                .map(std::net::IpAddr::V6)
        });
    ip.is_some_and(|addr| !crate::net_guard::ip::is_non_global_ip(addr))
}

fn read_urls_json(path: &Path) -> Vec<String> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Vec::new();
    };
    val.get("urls")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_info_reset_and_rejects_positional_password() {
        assert_eq!(
            parse_cli_args(["bitlumen", "--version"]).unwrap(),
            CliAction::Version
        );
        assert!(parse_cli_args(["bitlumen", "--bogus"]).is_err());
        assert_eq!(
            parse_cli_args(["bitlumen", "info", "--data-dir", "/var/lib/bl"]).unwrap(),
            CliAction::Info(CliTarget {
                data_dir: Some("/var/lib/bl".into()),
                env_file: None,
            })
        );
        assert_eq!(
            parse_cli_args(["bitlumen", "reset-password", "--stdin"]).unwrap(),
            CliAction::ResetPassword {
                target: CliTarget::default(),
                mode: ResetMode::Stdin,
            }
        );
        assert!(parse_cli_args(["bitlumen", "reset-password", "--stdin", "--clear"]).is_err());
        assert!(parse_cli_args(["bitlumen", "reset-password", "my-secret"]).is_err());
    }

    #[test]
    fn reset_password_updates_existing_db_and_info_never_leaks_plaintext() {
        let dir = std::env::temp_dir().join(format!(
            "bl-cli-test-{}-{}",
            std::process::id(),
            crate::v1::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("bitlumen.sqlite");
        let db = crate::db::BitlumenDb::open(&db_path).unwrap();
        drop(db);

        apply_password_reset(&db_path, "SuperSecretValue123!").unwrap();
        let conn = open_sqlite_readonly(&db_path).unwrap();
        let settings = read_settings_from_conn(&conn).unwrap();
        assert_eq!(settings.auth_password, "SuperSecretValue123!");
        assert!(settings.auth_password_overridden);

        let resolved = ResolvedTarget {
            env_source: None,
            data_dir: dir.clone(),
            db_path,
            env_pass: Some("OldEnvPass".to_string()),
            port: 8090,
            direct_domain: "d.bitlumen.org".to_string(),
            coordinator_url: Some("https://acme.bitlumen.org".to_string()),
        };
        let out = format_info_output(&resolved, &settings);
        assert!(out.contains("Password   : set (panel/cli)"));
        assert!(!out.contains("SuperSecretValue123!"));
        assert!(!out.contains("OldEnvPass"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn generate_password_uses_alphabet_and_exact_length() {
        let pw = generate_password().unwrap();
        assert_eq!(pw.len(), GENERATED_PASS_LEN);
        assert!(pw.bytes().all(|b| PASS_ALPHABET.contains(&b)));
    }
}
