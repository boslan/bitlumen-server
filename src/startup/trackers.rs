#![forbid(unsafe_code)]

use std::path::Path;

const DEFAULT_PUBLIC_TRACKERS: &[&str] = &[
    "udp://opentor.net:6969",
    "udp://opentor.org:2710",
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://tracker.dler.com:6969/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://tracker.bitsearch.to:1337/announce",
    "udp://explodie.org:6969/announce",
    "udp://public.popcorn-tracker.org:6969/announce",
];

fn ensure_trackers_file_with_override(
    data_dir: &Path,
    retrackers_mode: i64,
    env_override: Option<&str>,
) -> Option<String> {
    if env_override.is_some_and(|v| !v.trim().is_empty()) {
        return None;
    }
    let path = data_dir.join("trackers.txt");
    let body = if retrackers_mode == 0 {
        "# bitlumen trackers disabled\n".to_string()
    } else {
        let mut buf = String::from("# bitlumen default trackers\n");
        for url in DEFAULT_PUBLIC_TRACKERS {
            buf.push_str(url);
            buf.push('\n');
        }
        buf
    };
    let should_write = match std::fs::read_to_string(&path) {
        Ok(existing) => existing.starts_with("# bitlumen ") && existing != body,
        Err(_) => true,
    };
    if should_write {
        if std::fs::create_dir_all(data_dir).is_err() {
            return None;
        }
        let _ = std::fs::write(&path, body);
    }
    path.exists().then(|| path.to_string_lossy().into_owned())
}

pub(super) fn ensure_trackers_file(data_dir: &Path, retrackers_mode: i64) -> Option<String> {
    ensure_trackers_file_with_override(
        data_dir,
        retrackers_mode,
        std::env::var("ENGINE_TRACKERS_FILE").ok().as_deref(),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::ensure_trackers_file_with_override;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("bl-{tag}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn trackers_file_seeds_when_missing_and_preserves_existing() {
        let dir = temp_dir("trackers-seed");
        assert_eq!(
            ensure_trackers_file_with_override(&dir, 1, Some("/custom.txt")),
            None
        );
        let seeded = ensure_trackers_file_with_override(&dir, 1, None).unwrap();
        let path = PathBuf::from(&seeded);
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("udp://opentor.net:6969"));

        std::fs::write(&path, "# operator custom\nhttp://custom.example/announce\n").unwrap();
        let preserved = ensure_trackers_file_with_override(&dir, 0, None).unwrap();
        assert_eq!(preserved, seeded);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# operator custom\nhttp://custom.example/announce\n"
        );
        let _ = std::fs::remove_dir_all(&dir);

        let dir_off = temp_dir("trackers-off");
        let disabled = ensure_trackers_file_with_override(&dir_off, 0, None).unwrap();
        assert!(std::fs::read_to_string(&disabled)
            .unwrap()
            .contains("disabled"));
        let re_enabled = ensure_trackers_file_with_override(&dir_off, 1, None).unwrap();
        let enabled_content = std::fs::read_to_string(&re_enabled).unwrap();
        assert!(enabled_content.contains("udp://opentor.net:6969"));
        assert!(!enabled_content.contains("t-ru.org"));
        assert!(!enabled_content.contains("retracker.local"));
        let _ = std::fs::remove_dir_all(&dir_off);
    }
}
