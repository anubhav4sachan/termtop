//! Bounded reads of small procfs/sysfs files, shared by the samplers.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

/// Longest file we will read (global rule: every read is bounded).
const MAX_READ: u64 = 64 * 1024;

/// Reads at most 64 KiB of `path` as lossy UTF-8; `None` if it cannot be opened or read.
pub fn read_bounded(path: &Path) -> Option<String> {
    read_bounded_max(path, MAX_READ)
}

/// Like [`read_bounded`] with a caller-chosen cap (e.g. 4 KiB for `cmdline`).
pub fn read_bounded_max(path: &Path, max: u64) -> Option<String> {
    let mut buf = Vec::new();
    read_into(path, max, &mut buf).then(|| String::from_utf8_lossy(&buf).into_owned())
}

/// Reads at most `max` bytes of `path` into `buf` (cleared first, capacity reused) so a
/// per-tick sampler does not allocate per file. `false` if it cannot be opened or read.
pub fn read_into(path: &Path, max: u64, buf: &mut Vec<u8>) -> bool {
    buf.clear();
    let Ok(f) = File::open(path) else {
        return false;
    };
    fill(f, usize::try_from(max).unwrap_or(usize::MAX), buf).is_ok()
}

/// First read size: nearly every procfs/sysfs file fits, so it costs one syscall.
const CHUNK: usize = 8192;

/// `read` into `buf` up to `max` bytes. A short read ends it: procfs and sysfs return a whole
/// file per `read`, and asking again just to see EOF doubles the syscalls (and `read_to_end`
/// on a `Take` probes with tiny reads, several per file). Only meant for those files: a
/// multi-record `seq_file` (`/proc/cpuinfo`, `/proc/net/*`, `maps`) can return a short read at a
/// page boundary before EOF, so none of those may be read with this.
fn fill<R: Read>(mut r: R, max: usize, buf: &mut Vec<u8>) -> io::Result<()> {
    buf.clear();
    let mut cap = CHUNK.min(max);
    buf.resize(cap, 0);
    let mut len = 0;
    while len < cap {
        match r.read(&mut buf[len..cap]) {
            Ok(0) => break,
            Ok(n) => {
                len += n;
                if len < cap {
                    break; // short read: that was the whole file
                }
                if cap < max {
                    cap = cap.saturating_mul(2).min(max);
                    buf.resize(cap, 0);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                buf.clear();
                return Err(e);
            }
        }
    }
    buf.truncate(len);
    Ok(())
}

/// A procfs/sysfs file opened once and re-read from offset 0 with `pread`. Cold, 88 sysfs files
/// cost 7 ms through open+read+close and 1 ms this way, and sampling happens once a second on
/// a core that has gone back to sleep. Those files are generated per read and never replaced,
/// so a kept handle always sees the current value; a handle that stops working (a core that
/// went offline, a process that exited) is dropped and the path is opened again next time.
pub struct Kept {
    path: PathBuf,
    file: Option<File>,
}

impl Kept {
    pub fn new(path: &Path) -> Kept {
        Kept {
            path: path.to_path_buf(),
            file: None,
        }
    }

    /// Reads at most `max` bytes into `buf` (cleared first); `false` if the file cannot be read.
    pub fn read(&mut self, max: u64, buf: &mut Vec<u8>) -> bool {
        let max = usize::try_from(max).unwrap_or(usize::MAX);
        if let Some(f) = &self.file {
            if fill(At { f, off: 0 }, max, buf).is_ok() && !buf.is_empty() {
                return true;
            }
            self.file = None; // gone, or returned nothing: start over from the path
        }
        let Ok(f) = File::open(&self.path) else {
            buf.clear();
            return false;
        };
        let ok = fill(At { f: &f, off: 0 }, max, buf).is_ok();
        self.file = ok.then_some(f);
        ok
    }

    /// The whole (trimmed) file as a `u64`.
    pub fn read_u64(&mut self) -> Option<u64> {
        let mut buf = Vec::with_capacity(32);
        if !self.read(64, &mut buf) {
            return None;
        }
        std::str::from_utf8(&buf).ok()?.trim().parse().ok()
    }
}

/// `Read` over `pread`, so [`fill`] works unchanged and the file offset is never touched.
struct At<'a> {
    f: &'a File,
    off: u64,
}

impl Read for At<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.f.read_at(out, self.off)?;
        self.off += n as u64;
        Ok(n)
    }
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

    /// Counts `read` calls so a test can say "one syscall per small file".
    struct Counting<'a> {
        data: &'a [u8],
        reads: usize,
        max_chunk: usize,
    }
    impl std::io::Read for Counting<'_> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            self.reads += 1;
            let n = out.len().min(self.data.len()).min(self.max_chunk);
            out[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }
    fn fill_from(data: &[u8], max: usize, chunk: usize) -> (Vec<u8>, usize) {
        let mut c = Counting {
            data,
            reads: 0,
            max_chunk: chunk,
        };
        let mut buf = Vec::new();
        fill(&mut c, max, &mut buf).unwrap();
        (buf, c.reads)
    }

    #[test]
    fn a_small_file_costs_exactly_one_read() {
        // procfs/sysfs hand over the whole file per read; asking again for EOF is a wasted syscall
        let (buf, reads) = fill_from(b"12345\n", 64 * 1024, usize::MAX);
        assert_eq!((buf.as_slice(), reads), (&b"12345\n"[..], 1));
    }

    #[test]
    fn a_file_larger_than_the_first_chunk_is_read_completely() {
        let data = vec![b'x'; 20_000];
        let (buf, reads) = fill_from(&data, 64 * 1024, usize::MAX);
        assert_eq!(buf.len(), 20_000);
        assert!(reads <= 4, "{reads}");
    }

    #[test]
    fn fill_stops_at_the_cap_and_at_empty() {
        let data = vec![b'x'; 20_000];
        assert_eq!(fill_from(&data, 100, usize::MAX).0.len(), 100);
        assert_eq!(fill_from(&data, 4096, usize::MAX).0.len(), 4096);
        assert_eq!(fill_from(b"", 4096, usize::MAX).0.len(), 0);
    }

    #[test]
    fn kept_file_rereads_fresh_content_through_one_handle() {
        let p = tmp("kept");
        fs::write(&p, "100\n").unwrap();
        let mut k = Kept::new(&p);
        assert_eq!(k.read_u64(), Some(100));
        fs::write(&p, "250\n").unwrap(); // same inode, like a sysfs counter moving on
        assert_eq!(k.read_u64(), Some(250));
        fs::write(&p, "7\n").unwrap(); // shorter: nothing of the old content may remain
        assert_eq!(k.read_u64(), Some(7));
        fs::remove_file(&p).unwrap();
    }

    #[test]
    fn kept_file_opens_late_and_keeps_trying_while_it_cannot() {
        let p = tmp("late");
        let _ = fs::remove_file(&p);
        let mut k = Kept::new(&p);
        assert_eq!(k.read_u64(), None, "not there yet");
        assert_eq!(k.read_u64(), None);
        fs::write(&p, "5\n").unwrap();
        assert_eq!(k.read_u64(), Some(5), "an offline core coming back");
        fs::remove_file(&p).unwrap();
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
