//! Memory, swap and storage from `/proc/meminfo` and `statvfs`.

use super::read::read_bounded;
use crate::sys;
use crate::sys::Disk;
use std::path::Path;

/// kB values from `/proc/meminfo`. All zero means "unavailable" (callers show `n/a`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MemInfo {
    pub total_kb: u64,
    pub avail_kb: u64,
    pub swap_total_kb: u64,
    pub swap_free_kb: u64,
}

impl MemInfo {
    pub fn used_kb(&self) -> u64 {
        self.total_kb.saturating_sub(self.avail_kb)
    }
    pub fn swap_used_kb(&self) -> u64 {
        self.swap_total_kb.saturating_sub(self.swap_free_kb)
    }
}

/// Parses `/proc/meminfo` text. Unparsable or missing lines count as 0; when the kernel
/// has no `MemAvailable` it is estimated as free + buffers + cached.
pub fn parse_meminfo(s: &str) -> MemInfo {
    let (mut m, mut avail, mut free, mut buffers, mut cached) =
        (MemInfo::default(), None, 0, 0, 0u64);
    for line in s.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(v) = rest
            .split_whitespace()
            .next()
            .and_then(|t| t.parse::<u64>().ok())
        else {
            continue;
        };
        match key {
            "MemTotal" => m.total_kb = v,
            "MemAvailable" => avail = Some(v),
            "MemFree" => free = v,
            "Buffers" => buffers = v,
            "Cached" => cached = v,
            "SwapTotal" => m.swap_total_kb = v,
            "SwapFree" => m.swap_free_kb = v,
            _ => {}
        }
    }
    m.avail_kb = avail.unwrap_or_else(|| free.saturating_add(buffers).saturating_add(cached));
    m
}

pub fn read_meminfo(path: &Path) -> Option<MemInfo> {
    read_bounded(path).map(|s| parse_meminfo(&s))
}

/// Total, used and available bytes of the filesystem holding `path`, falling back to `/`;
/// with the path that was actually measured, so the fallback is never shown under `path`.
pub fn disk_usage(path: &str) -> Option<(Disk, &str)> {
    match sys::statvfs(path) {
        Some(d) => Some((d, path)),
        None => sys::statvfs("/").map(|d| (d, "/")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: &str = include_str!("../../tests/fixtures/meminfo");

    #[test]
    fn parse_meminfo_real_fixture() {
        let m = parse_meminfo(REAL);
        assert_eq!(m.total_kb, 5_745_172);
        assert_eq!(m.avail_kb, 4_013_024);
        assert_eq!(m.swap_total_kb, 4_308_872);
        assert_eq!(m.swap_free_kb, 3_601_032);
        assert_eq!(m.used_kb(), 5_745_172 - 4_013_024);
        assert_eq!(m.swap_used_kb(), 4_308_872 - 3_601_032);
    }

    #[test]
    fn used_saturates_when_avail_exceeds_total() {
        let m = MemInfo {
            total_kb: 100,
            avail_kb: 200,
            swap_total_kb: 10,
            swap_free_kb: 50,
        };
        assert_eq!(m.used_kb(), 0);
        assert_eq!(m.swap_used_kb(), 0);
    }

    #[test]
    fn missing_memavailable_falls_back_to_free_buffers_cached() {
        let m =
            parse_meminfo("MemTotal: 1000 kB\nMemFree: 100 kB\nBuffers: 20 kB\nCached: 30 kB\n");
        assert_eq!(m.avail_kb, 150);
    }

    #[test]
    fn garbage_gives_zeroed_info_not_panic() {
        for s in [
            "",
            "garbage",
            "MemTotal: abc kB",
            "MemTotal:",
            ":::",
            "MemTotal: -5 kB",
        ] {
            let m = parse_meminfo(s);
            assert_eq!(m.total_kb, 0, "{s:?}");
            assert_eq!(m.used_kb(), 0);
        }
    }

    #[test]
    fn huge_values_do_not_overflow() {
        let m = parse_meminfo("MemTotal: 18446744073709551615 kB\nMemAvailable: 1 kB\n");
        assert_eq!(m.used_kb(), u64::MAX - 1);
    }

    #[test]
    fn disk_usage_falls_back_to_root() {
        let (d, at) = disk_usage("/definitely/not/a/path").expect("root fallback");
        assert_eq!(at, "/");
        assert!(d.total >= d.avail && d.total > 0);
        assert_eq!(d.total, disk_usage("/").unwrap().0.total);
    }

    #[test]
    fn read_meminfo_from_file_bounded() {
        let m =
            read_meminfo(std::path::Path::new("/proc/meminfo")).expect("host has /proc/meminfo");
        assert!(m.total_kb > 0);
        assert!(read_meminfo(std::path::Path::new("/nonexistent/meminfo")).is_none());
    }
}
