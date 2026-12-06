//! Bounded reads of small procfs/sysfs files, shared by the samplers.

use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Longest file we will read (global rule: every read is bounded).
const MAX_READ: u64 = 64 * 1024;

/// Reads at most 64 KiB of `path` as lossy UTF-8; `None` if it cannot be opened or read.
pub fn read_bounded(path: &Path) -> Option<String> {
    read_bounded_max(path, MAX_READ)
}

/// Like [`read_bounded`] with a caller-chosen cap (e.g. 4 KiB for `cmdline`).
pub fn read_bounded_max(path: &Path, max: u64) -> Option<String> {
    let mut buf = Vec::new();
    File::open(path)
        .ok()?
        .take(max)
        .read_to_end(&mut buf)
        .ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Reads at most `max` bytes of `path` into `buf` (cleared first, capacity reused) so a
/// per-tick sampler does not allocate per file. `false` if it cannot be opened or read.
pub fn read_into(path: &Path, max: u64, buf: &mut Vec<u8>) -> bool {
    buf.clear();
    File::open(path)
        .and_then(|f| f.take(max).read_to_end(buf))
        .is_ok()
}

/// Parses the whole (trimmed) file as a `u64`.
pub fn read_u64(path: &Path) -> Option<u64> {
    read_bounded(path)?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("termtop-read-{}-{name}", std::process::id()))
    }

    #[test]
    fn missing_file_is_none() {
        assert!(read_bounded(std::path::Path::new("/nonexistent/termtop")).is_none());
        assert!(read_u64(std::path::Path::new("/nonexistent/termtop")).is_none());
    }

    #[test]
    fn read_is_capped_at_64_kib() {
        let p = tmp("big");
        fs::write(&p, vec![b'a'; 200_000]).unwrap();
        let s = read_bounded(&p).unwrap();
        fs::remove_file(&p).unwrap();
        assert_eq!(s.len(), 65_536);
    }

    #[test]
    fn read_bounded_max_uses_the_given_cap() {
        let p = tmp("cap4k");
        fs::write(&p, vec![b'a'; 10_000]).unwrap();
        let s = read_bounded_max(&p, 4096).unwrap();
        fs::remove_file(&p).unwrap();
        assert_eq!(s.len(), 4096);
    }

    #[test]
    fn read_into_caps_and_reuses_the_buffer() {
        let p = tmp("into");
        fs::write(&p, vec![b'a'; 10_000]).unwrap();
        let mut buf = Vec::with_capacity(8192);
        assert!(read_into(&p, 4096, &mut buf));
        assert_eq!(buf.len(), 4096);
        let cap = buf.capacity();
        fs::write(&p, "hi").unwrap();
        assert!(read_into(&p, 4096, &mut buf));
        assert_eq!(buf, b"hi");
        assert_eq!(buf.capacity(), cap);
        fs::remove_file(&p).unwrap();
        assert!(!read_into(&p, 4096, &mut buf));
        assert!(buf.is_empty());
    }

    #[test]
    fn read_u64_trims_whitespace_and_rejects_garbage() {
        let p = tmp("num");
        fs::write(&p, "  1287000\n").unwrap();
        assert_eq!(read_u64(&p), Some(1_287_000));
        fs::write(&p, "not a number\n").unwrap();
        assert_eq!(read_u64(&p), None);
        fs::remove_file(&p).unwrap();
    }
}
