#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::config::{probe_ca_bundle, SYSTEM_CA_CANDIDATES};

const EMBEDDED_CACERT_PEM: &str = include_str!("../certs/cacert.pem");

/// Resolves or writes the fallback CA bundle inside `data_dir` without mutating process env.
pub fn ensure_ssl_cert_file(data_dir: &Path) -> io::Result<PathBuf> {
    let existing = env::var("SSL_CERT_FILE").ok();
    ensure_ssl_cert_file_with(data_dir, existing.as_deref(), SYSTEM_CA_CANDIDATES)
}

/// Initializes `SSL_CERT_FILE` before spawning multi-threaded runtimes or worker threads.
pub fn init_process_ssl_cert_env(data_dir: &Path) -> io::Result<PathBuf> {
    let existing = env::var("SSL_CERT_FILE").ok();
    let path = ensure_ssl_cert_file_with(data_dir, existing.as_deref(), SYSTEM_CA_CANDIDATES)?;
    if existing.as_deref().map(str::trim).map(Path::new) != Some(path.as_path()) {
        env::set_var("SSL_CERT_FILE", &path);
    }
    Ok(path)
}

pub(crate) fn ensure_ssl_cert_file_with(
    data_dir: &Path,
    existing_env: Option<&str>,
    system_candidates: &[&str],
) -> io::Result<PathBuf> {
    if let Some(raw) = existing_env {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    if let Some(found) = probe_ca_bundle(system_candidates) {
        return Ok(found);
    }

    fs::create_dir_all(data_dir)?;
    let dest = data_dir.join("ca-bundle.pem");
    let needs_write = match fs::metadata(&dest) {
        Ok(meta) => meta.len() != EMBEDDED_CACERT_PEM.len() as u64,
        Err(_) => true,
    };
    if needs_write {
        let tmp = data_dir.join("ca-bundle.pem.tmp");
        fs::write(&tmp, EMBEDDED_CACERT_PEM.as_bytes())?;
        fs::rename(&tmp, &dest)?;
    }
    Ok(dest)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn fallback_writes_ca_bundle_atomically() {
        let dir = env::temp_dir().join(format!(
            "bitlumen-ca-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);

        let path = ensure_ssl_cert_file_with(&dir, None, &[]).unwrap();
        assert_eq!(path, dir.join("ca-bundle.pem"));
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("-----BEGIN CERTIFICATE-----"));
        assert!(!dir.join("ca-bundle.pem.tmp").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
