#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SystemMemMb {
    pub(crate) total_mb: u64,
    pub(crate) available_mb: u64,
}

#[cfg(any(target_os = "linux", target_os = "android", test))]
pub(crate) fn parse_meminfo_mb(raw: &str) -> Option<SystemMemMb> {
    let mut total_kb: Option<u64> = None;
    let mut avail_kb: Option<u64> = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok());
        }
        if total_kb.is_some() && avail_kb.is_some() {
            break;
        }
    }
    let total_mb = total_kb? / 1024;
    if total_mb == 0 {
        return None;
    }
    let available_mb = avail_kb.map_or(0, |kb| kb / 1024).min(total_mb);
    Some(SystemMemMb {
        total_mb,
        available_mb,
    })
}

#[cfg(any(target_os = "linux", test))]
fn parse_stat_value(stat_raw: &str, key: &str) -> u64 {
    for line in stat_raw.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some(key) {
            return parts
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    0
}

#[cfg(any(target_os = "linux", test))]
fn parse_limit_bytes(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "max" {
        return None;
    }
    trimmed.parse::<u64>().ok().filter(|&v| v > 0)
}

#[cfg(any(target_os = "linux", test))]
fn clamp_with_cgroup(
    host: SystemMemMb,
    limit_bytes: u64,
    current_bytes: u64,
    inactive_file_bytes: u64,
) -> SystemMemMb {
    const MIB: u64 = 1024 * 1024;
    let limit_mb = limit_bytes / MIB;
    if limit_mb == 0 || limit_mb >= host.total_mb {
        return host;
    }
    let working_bytes = current_bytes.saturating_sub(inactive_file_bytes);
    let cgroup_avail_mb = limit_bytes.saturating_sub(working_bytes) / MIB;
    SystemMemMb {
        total_mb: limit_mb,
        available_mb: host.available_mb.min(cgroup_avail_mb),
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy)]
pub(crate) struct CgroupV2Raw<'a> {
    pub(crate) max_raw: Option<&'a str>,
    pub(crate) high_raw: Option<&'a str>,
    pub(crate) current_raw: &'a str,
    pub(crate) stat_raw: &'a str,
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_cgroup_v2_mb(host: SystemMemMb, raw: CgroupV2Raw<'_>) -> SystemMemMb {
    let limit = match (
        raw.max_raw.and_then(parse_limit_bytes),
        raw.high_raw.and_then(parse_limit_bytes),
    ) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return host,
    };
    let Some(current) = raw.current_raw.trim().parse::<u64>().ok() else {
        return host;
    };
    let inactive_file = parse_stat_value(raw.stat_raw, "inactive_file");
    clamp_with_cgroup(host, limit, current, inactive_file)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_cgroup_v1_mb(
    host: SystemMemMb,
    limit_raw: &str,
    usage_raw: &str,
    stat_raw: &str,
) -> SystemMemMb {
    let Some(limit) = parse_limit_bytes(limit_raw) else {
        return host;
    };
    let Some(usage) = usage_raw.trim().parse::<u64>().ok() else {
        return host;
    };
    let inactive_file = parse_stat_value(stat_raw, "total_inactive_file");
    clamp_with_cgroup(host, limit, usage, inactive_file)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn read_system_memory_mb() -> Option<SystemMemMb> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let host = parse_meminfo_mb(&meminfo)?;
    #[cfg(target_os = "android")]
    {
        Some(host)
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(current) = std::fs::read_to_string("/sys/fs/cgroup/memory.current") {
            let max_raw = std::fs::read_to_string("/sys/fs/cgroup/memory.max").ok();
            let high_raw = std::fs::read_to_string("/sys/fs/cgroup/memory.high").ok();
            let stat_raw =
                std::fs::read_to_string("/sys/fs/cgroup/memory.stat").unwrap_or_default();
            return Some(parse_cgroup_v2_mb(
                host,
                CgroupV2Raw {
                    max_raw: max_raw.as_deref(),
                    high_raw: high_raw.as_deref(),
                    current_raw: &current,
                    stat_raw: &stat_raw,
                },
            ));
        }
        if let (Ok(limit), Ok(usage)) = (
            std::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes"),
            std::fs::read_to_string("/sys/fs/cgroup/memory/memory.usage_in_bytes"),
        ) {
            let stat_raw =
                std::fs::read_to_string("/sys/fs/cgroup/memory/memory.stat").unwrap_or_default();
            return Some(parse_cgroup_v1_mb(host, &limit, &usage, &stat_raw));
        }
        Some(host)
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn read_system_memory_mb() -> Option<SystemMemMb> {
    let (total_mb, available_mb) = crate::sys_unix::macos_system_memory_mb()?;
    Some(SystemMemMb {
        total_mb,
        available_mb,
    })
}

#[cfg(target_os = "windows")]
pub(crate) fn read_system_memory_mb() -> Option<SystemMemMb> {
    let (total_mb, available_mb) = crate::windows_tray::host_system_memory_mb()?;
    Some(SystemMemMb {
        total_mb,
        available_mb,
    })
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "windows"
)))]
pub(crate) fn read_system_memory_mb() -> Option<SystemMemMb> {
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_meminfo_and_clamps_available() {
        let raw =
            "MemTotal:       8192000 kB\nMemFree:        1024000 kB\nMemAvailable:   4096000 kB\n";
        let mem = parse_meminfo_mb(raw).unwrap();
        assert_eq!(mem.total_mb, 8000);
        assert_eq!(mem.available_mb, 4000);
        assert!(parse_meminfo_mb("unrelated").is_none());
    }

    #[test]
    fn parses_cgroup_v2_with_high_and_inactive_file() {
        let host = SystemMemMb {
            total_mb: 16384,
            available_mb: 12000,
        };
        let mib: u64 = 1024 * 1024;
        // memory.high (1024 MiB) tighter than memory.max (2048 MiB); working = 600 - 200 = 400 MiB -> avail 624 MiB.
        let mem = parse_cgroup_v2_mb(
            host,
            CgroupV2Raw {
                max_raw: Some(&(2048 * mib).to_string()),
                high_raw: Some(&(1024 * mib).to_string()),
                current_raw: &(600 * mib).to_string(),
                stat_raw: &format!("anon 100\ninactive_file {}\n", 200 * mib),
            },
        );
        assert_eq!(mem.total_mb, 1024);
        assert_eq!(mem.available_mb, 624);

        // "max" ignores cgroup limit and keeps host.
        assert_eq!(
            parse_cgroup_v2_mb(
                host,
                CgroupV2Raw {
                    max_raw: Some("max"),
                    high_raw: Some("max"),
                    current_raw: "100",
                    stat_raw: "",
                },
            ),
            host
        );
    }

    #[test]
    fn parses_cgroup_v1_and_ignores_huge_limit() {
        let host = SystemMemMb {
            total_mb: 4096,
            available_mb: 3000,
        };
        let mib: u64 = 1024 * 1024;
        let mem = parse_cgroup_v1_mb(
            host,
            &(1024 * mib).to_string(),
            &(768 * mib).to_string(),
            &format!("total_inactive_file {}\n", 256 * mib),
        );
        assert_eq!(mem.total_mb, 1024);
        assert_eq!(mem.available_mb, 512);

        // Kernel sentinel > host total leaves host unchanged.
        assert_eq!(
            parse_cgroup_v1_mb(host, "9223372036854771712", "1024", ""),
            host
        );
    }
}
