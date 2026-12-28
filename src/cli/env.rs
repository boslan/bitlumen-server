#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::config::{
    default_data_dir_from_lookup, resolve_coordinator_url, ConfigError, DEFAULT_DIRECT_DOMAIN,
    DEFAULT_PORT,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliTarget {
    pub data_dir: Option<PathBuf>,
    pub env_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedTarget {
    pub(crate) env_source: Option<PathBuf>,
    pub(crate) data_dir: PathBuf,
    pub(crate) db_path: PathBuf,
    pub(crate) env_pass: Option<String>,
    pub(crate) port: u16,
    pub(crate) direct_domain: String,
    pub(crate) coordinator_url: Option<String>,
}

pub(crate) fn parse_env_file(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line = trimmed
            .strip_prefix("export")
            .filter(|rest| rest.starts_with(char::is_whitespace))
            .map(str::trim_start)
            .unwrap_or(trimmed);
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() {
            continue;
        }
        out.insert(key.to_string(), unquote_env_value(raw_val.trim()));
    }
    out
}

fn unquote_env_value(raw: &str) -> String {
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some(next) if matches!(next, '"' | '\\' | '`' | '$') => out.push(next),
                    Some(next) => {
                        out.push('\\');
                        out.push(next);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return inner.to_string();
    }
    raw.to_string()
}

fn read_env_candidate(
    path: &Path,
    required: bool,
) -> Result<Option<HashMap<String, String>>, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(parse_env_file(&text))),
        Err(err) if err.kind() == ErrorKind::NotFound && !required => Ok(None),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => Err(ConfigError(format!(
            "permission denied reading {}; try running with sudo",
            path.display()
        ))),
        Err(err) => Err(ConfigError(format!("read {}: {err}", path.display()))),
    }
}

fn auto_env_candidates() -> Vec<PathBuf> {
    let mut list = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);
        if let Some(parent) = resolved.parent().and_then(Path::parent) {
            list.push(parent.join(".env"));
        }
    }
    #[cfg(target_os = "linux")]
    {
        let fallback = PathBuf::from("/opt/bitlumen/.env");
        if !list.contains(&fallback) {
            list.push(fallback);
        }
    }
    list
}

pub(crate) fn load_env_for_target(
    target: &CliTarget,
) -> Result<(Option<PathBuf>, HashMap<String, String>), ConfigError> {
    if let Some(path) = target.env_file.as_deref() {
        let map = read_env_candidate(path, true)?.unwrap_or_default();
        return Ok((Some(path.to_path_buf()), map));
    }
    for cand in auto_env_candidates() {
        if let Some(map) = read_env_candidate(&cand, false)? {
            return Ok((Some(cand), map));
        }
    }
    Ok((None, HashMap::new()))
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.and_then(|s| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    })
}

pub(crate) fn resolve_target_with<F>(
    target: &CliTarget,
    env_source: Option<PathBuf>,
    file_env: &HashMap<String, String>,
    shell_get: F,
) -> ResolvedTarget
where
    F: Fn(&str) -> Option<String>,
{
    let lookup = |k: &str| {
        if target.env_file.is_some() {
            non_empty(file_env.get(k).cloned()).or_else(|| non_empty(shell_get(k)))
        } else {
            non_empty(shell_get(k)).or_else(|| non_empty(file_env.get(k).cloned()))
        }
    };
    let explicit_data_dir = target.data_dir.clone();
    let data_dir = explicit_data_dir
        .clone()
        .or_else(|| lookup("DATA_DIR").map(PathBuf::from))
        .or_else(|| lookup("BITLUMEN_DATA_DIR").map(PathBuf::from))
        .unwrap_or_else(|| default_data_dir_from_lookup(&lookup));
    let db_path = if explicit_data_dir.is_some() {
        data_dir.join("bitlumen.sqlite")
    } else {
        lookup("DB_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("bitlumen.sqlite"))
    };
    let port = lookup("PORT")
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(DEFAULT_PORT);
    let direct_domain = lookup("DIRECT_TLS_DOMAIN")
        .map(|d| d.trim_end_matches('.').to_ascii_lowercase())
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| DEFAULT_DIRECT_DOMAIN.to_string());
    let coordinator_url = resolve_coordinator_url(lookup("DIRECT_TLS_COORDINATOR_URL").as_deref());
    let env_pass = lookup("BITLUMEN_PASS");
    ResolvedTarget {
        env_source,
        data_dir,
        db_path,
        env_pass,
        port,
        direct_domain,
        coordinator_url,
    }
}

pub(crate) fn resolve_target(target: &CliTarget) -> Result<ResolvedTarget, ConfigError> {
    let (env_source, file_env) = load_env_for_target(target)?;
    Ok(resolve_target_with(target, env_source, &file_env, |k| {
        std::env::var(k).ok()
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parse_env_file_matches_install_sh_quoting_and_export() {
        let text = r#"
# comment
  export PORT = "8090"
BITLUMEN_PASS="p\"a\\ss \$x \`y\` 'q' "
SINGLE='raw $val \n'
EMPTY=""
PLAIN=hello
"#;
        let parsed = parse_env_file(text);
        assert_eq!(parsed.get("PORT").map(String::as_str), Some("8090"));
        assert_eq!(
            parsed.get("BITLUMEN_PASS").map(String::as_str),
            Some("p\"a\\ss $x `y` 'q' ")
        );
        assert_eq!(
            parsed.get("SINGLE").map(String::as_str),
            Some("raw $val \\n")
        );
        assert_eq!(parsed.get("EMPTY").map(String::as_str), Some(""));
        assert_eq!(parsed.get("PLAIN").map(String::as_str), Some("hello"));
    }

    #[test]
    fn resolve_target_precedence_and_explicit_data_dir() {
        let file_env = HashMap::from([
            ("DATA_DIR".to_string(), "/var/lib/bitlumen".to_string()),
            ("DB_PATH".to_string(), "/custom/from-env.sqlite".to_string()),
            ("BITLUMEN_PASS".to_string(), "env-pw".to_string()),
            ("PORT".to_string(), "443".to_string()),
        ]);
        let resolved = resolve_target_with(&CliTarget::default(), None, &file_env, |k| {
            (k == "PORT").then(|| "8443".to_string())
        });
        assert_eq!(resolved.data_dir, PathBuf::from("/var/lib/bitlumen"));
        assert_eq!(resolved.db_path, PathBuf::from("/custom/from-env.sqlite"));
        assert_eq!(resolved.port, 8443);
        assert_eq!(resolved.env_pass.as_deref(), Some("env-pw"));

        let override_target = CliTarget {
            data_dir: Some(PathBuf::from("/tmp/other")),
            env_file: None,
        };
        let resolved2 = resolve_target_with(&override_target, None, &file_env, |_| None);
        assert_eq!(resolved2.data_dir, PathBuf::from("/tmp/other"));
        assert_eq!(
            resolved2.db_path,
            PathBuf::from("/tmp/other/bitlumen.sqlite")
        );

        // Explicit --env beats shell env vars, while explicit --data-dir still beats --env.
        let explicit_env = CliTarget {
            data_dir: Some(PathBuf::from("/tmp/cli-data")),
            env_file: Some(PathBuf::from("/srv/other/.env")),
        };
        let resolved3 = resolve_target_with(
            &explicit_env,
            Some(PathBuf::from("/srv/other/.env")),
            &file_env,
            |k| match k {
                "PORT" => Some("9999".to_string()),
                "BITLUMEN_PASS" => Some("shell-pw".to_string()),
                "DATA_DIR" => Some("/shell/data".to_string()),
                _ => None,
            },
        );
        assert_eq!(resolved3.data_dir, PathBuf::from("/tmp/cli-data"));
        assert_eq!(resolved3.port, 443);
        assert_eq!(resolved3.env_pass.as_deref(), Some("env-pw"));
    }
}
