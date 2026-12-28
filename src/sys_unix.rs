use std::net::Ipv4Addr;
use std::ptr;

struct IfAddrsGuard(*mut libc::ifaddrs);

impl Drop for IfAddrsGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was populated by `libc::getifaddrs` and is freed once on drop.
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
}

pub(crate) fn drop_privileges_to_path_owner(path: &std::path::Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    // SAFETY: `geteuid` has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    let meta = std::fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    let uid = meta.uid();
    let gid = meta.gid();
    if uid == 0 {
        return Ok(());
    }
    // Untyped literal `0` infers to `size_t` on Linux/Android and `c_int` on macOS.
    // SAFETY: clearing supplementary groups with count 0 and null pointer is valid POSIX/BSD.
    if unsafe { libc::setgroups(0, ptr::null()) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EPERM) {
            return Err(format!("setgroups failed before opening database: {err}"));
        }
    }
    // SAFETY: `gid` and `uid` were read from the existing database file owner while running as root.
    if unsafe { libc::setgid(gid) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!(
            "refusing to open database as root: setgid({gid}) failed: {err}"
        ));
    }
    // SAFETY: dropping effective/real UID from root to database owner UID prevents root-owned WAL/SHM files.
    if unsafe { libc::setuid(uid) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!(
            "refusing to open database as root: setuid({uid}) failed: {err}"
        ));
    }
    Ok(())
}

pub(crate) fn unix_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` points to 256 writable bytes for the POSIX `gethostname` buffer.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let nul_pos = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = std::str::from_utf8(&buf[..nul_pos]).ok()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

pub(crate) fn unix_lan_ipv4_addrs() -> Vec<Ipv4Addr> {
    let mut head: *mut libc::ifaddrs = ptr::null_mut();
    // SAFETY: `head` receives a freshly allocated linked list from POSIX `getifaddrs`.
    if unsafe { libc::getifaddrs(&mut head) } != 0 || head.is_null() {
        return Vec::new();
    }
    let _guard = IfAddrsGuard(head);
    let mut out = Vec::new();
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` is a non-null node in the linked list owned by `_guard`.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        let flags = ifa.ifa_flags as libc::c_int;
        if (flags & libc::IFF_UP) == 0 || (flags & libc::IFF_LOOPBACK) != 0 {
            continue;
        }
        if ifa.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: `ifa.ifa_addr` is non-null and points to a `sockaddr` header.
        let family = i32::from(unsafe { (*ifa.ifa_addr).sa_family });
        if family != libc::AF_INET {
            continue;
        }
        // SAFETY: `sa_family == AF_INET` guarantees `ifa_addr` points to a `sockaddr_in`.
        let sin = unsafe { &*ifa.ifa_addr.cast::<libc::sockaddr_in>() };
        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
        if crate::net_guard::ip::is_private_lan_v4(ip) && !out.contains(&ip) {
            out.push(ip);
        }
    }
    out
}

#[cfg(target_os = "macos")]
pub(crate) fn macos_host_ram_mb() -> Option<u64> {
    let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
    let mut bytes: u64 = 0;
    let mut len = size_of::<u64>();
    // SAFETY: `mib` has length 2 and `bytes`/`len` point to valid initialized stack storage.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&raw mut bytes).cast(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && bytes > 0).then_some(bytes / (1024 * 1024))
}

#[cfg(target_os = "macos")]
pub(crate) fn macos_system_memory_mb() -> Option<(u64, u64)> {
    use std::sync::OnceLock;

    let total_mb = macos_host_ram_mb()?;
    static HOST_PORT: OnceLock<libc::mach_port_t> = OnceLock::new();
    // SAFETY: `mach_host_self` returns a send right for the current Mach host port, cached once.
    let host = *HOST_PORT.get_or_init(|| unsafe { libc::mach_host_self() });

    // SAFETY: `vm_statistics64` is plain integer counters; zeroed is valid.
    let mut vm_stat: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `vm_stat` is properly sized and `count` matches `HOST_VM_INFO64_COUNT`.
    let rc = unsafe {
        libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&raw mut vm_stat).cast::<libc::integer_t>(),
            &raw mut count,
        )
    };
    if rc != libc::KERN_SUCCESS {
        return None;
    }
    // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return None;
    }
    // `free_count` and `inactive_count` are disjoint sets in Mach `vm_statistics64`.
    let avail_pages =
        u64::from(vm_stat.free_count).saturating_add(u64::from(vm_stat.inactive_count));
    let avail_mb = avail_pages.saturating_mul(page_size as u64) / (1024 * 1024);
    Some((total_mb, avail_mb.min(total_mb)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_lan_ipv4_query_never_includes_loopback_or_cgnat() {
        for ip in unix_lan_ipv4_addrs() {
            assert!(!ip.is_loopback());
            assert!(crate::net_guard::ip::is_private_lan_v4(ip));
        }
        if let Some(host) = unix_hostname() {
            assert!(!host.is_empty());
        }
    }
}
