//! The only `unsafe` code in the GPU path: raw ioctl / mmap / poll behind the `RawGpu`
//! trait. Everything else in `gpu/` is safe code that talks to this trait, so it can be
//! tested against a mock and the risky surface is reviewable in one file.
//!
//! Soundness rules enforced here, not left to callers:
//! - an ioctl argument slice must be exactly the size encoded in the request number;
//! - user-buffer pointers for the two "buffer in struct" ioctls are written *here*, with a
//!   length that cannot exceed the buffer, so no address ever exists in safe code;
//! - a mapping is addressed by an opaque, non-`Clone` handle and every copy out of it is
//!   bounds-checked against the mapping length.
#![allow(unsafe_code)]

use libc::c_void;
use std::collections::HashMap;
use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

const EINVAL: i32 = 22;

/// Argument size encoded in an ioctl request number (`_IOC_SIZE`).
pub fn ioc_size(req: u64) -> usize {
    ((req >> 16) & 0x3fff) as usize
}

/// Handle to a read-only mapping. Deliberately neither `Copy` nor `Clone`: `munmap`
/// consumes it, so a use after unmap does not compile.
#[derive(Debug)]
pub struct MappedBuf {
    id: u64,
    len: usize,
}

impl MappedBuf {
    #[cfg(test)]
    /// For `RawGpu` backends only.
    pub fn new(id: u64, len: usize) -> MappedBuf {
        MappedBuf { id, len }
    }
    #[cfg(test)]
    pub fn id(&self) -> u64 {
        self.id
    }
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.len
    }
}

pub trait RawGpu: Send {
    /// `open(path, O_RDWR | O_CLOEXEC)`.
    fn open(&self, path: &str) -> io::Result<RawFd>;
    /// Plain-struct ioctl. `arg.len()` must equal the size encoded in `req`; `Err` is errno.
    fn ioctl(&self, fd: RawFd, req: u64, arg: &mut [u8]) -> Result<i32, i32>;
    /// ioctl whose struct starts with `{ u64 buffer; u32 size; .. }` (GET_DDK_VERSION,
    /// GET_GPUPROPS). The backend fills `buffer`/`size` from `buf`; an empty `buf` is a
    /// size query.
    fn ioctl_with_buf(
        &self,
        fd: RawFd,
        req: u64,
        arg: &mut [u8],
        buf: &mut [u8],
    ) -> Result<i32, i32>;
    fn mmap_ro(&self, fd: RawFd, len: usize) -> io::Result<MappedBuf>;
    /// Bounds-checked copy out of a mapping.
    fn read_mapped(&self, map: &MappedBuf, offset: usize, dst: &mut [u8]) -> io::Result<()>;
    fn munmap(&self, map: MappedBuf);
    /// `Ok(true)` when readable, `Ok(false)` on timeout.
    fn poll_in(&self, fd: RawFd, timeout_ms: i32) -> io::Result<bool>;
    fn close(&self, fd: RawFd);
}

struct MapPtr(*mut c_void);
// SAFETY: the pointer is only dereferenced while the `maps` mutex is held, and the mapping
// stays valid until `munmap` removes it from the table.
unsafe impl Send for MapPtr {}

/// The real backend.
pub struct Libc {
    maps: Mutex<HashMap<u64, (MapPtr, usize)>>,
    next_id: AtomicU64,
}

impl Libc {
    pub fn new() -> Libc {
        Libc {
            maps: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }
    }
}

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(-1)
}

/// # Safety
/// `arg` must be null or point to at least `ioc_size(req)` valid bytes.
unsafe fn sys_ioctl(fd: RawFd, req: u64, arg: *mut c_void) -> Result<i32, i32> {
    // SAFETY: forwarded from the caller's contract.
    let r = unsafe { libc::ioctl(fd, req as _, arg) };
    if r < 0 {
        Err(errno())
    } else {
        Ok(r)
    }
}

fn arg_ptr(arg: &mut [u8]) -> *mut c_void {
    if arg.is_empty() {
        std::ptr::null_mut()
    } else {
        arg.as_mut_ptr().cast()
    }
}

impl RawGpu for Libc {
    fn open(&self, path: &str) -> io::Result<RawFd> {
        let c = std::ffi::CString::new(path)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: `c` is a valid NUL-terminated string for the duration of the call.
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(fd)
        }
    }

    fn ioctl(&self, fd: RawFd, req: u64, arg: &mut [u8]) -> Result<i32, i32> {
        if arg.len() != ioc_size(req) {
            return Err(EINVAL);
        }
        // SAFETY: the slice length equals the size the request encodes.
        unsafe { sys_ioctl(fd, req, arg_ptr(arg)) }
    }

    fn ioctl_with_buf(
        &self,
        fd: RawFd,
        req: u64,
        arg: &mut [u8],
        buf: &mut [u8],
    ) -> Result<i32, i32> {
        if arg.len() != ioc_size(req) || arg.len() < 12 || u32::try_from(buf.len()).is_err() {
            return Err(EINVAL);
        }
        let ptr = if buf.is_empty() {
            0
        } else {
            buf.as_mut_ptr() as u64
        };
        arg[0..8].copy_from_slice(&ptr.to_ne_bytes());
        arg[8..12].copy_from_slice(&(buf.len() as u32).to_ne_bytes());
        // SAFETY: `arg` has the encoded size, and the kernel may write at most `size` (=
        // `buf.len()`) bytes through the pointer we just stored, which `buf` outlives.
        unsafe { sys_ioctl(fd, req, arg_ptr(arg)) }
    }

    fn mmap_ro(&self, fd: RawFd, len: usize) -> io::Result<MappedBuf> {
        if len == 0 {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        // SAFETY: a fresh read-only shared mapping; the result is checked below.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.maps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, (MapPtr(p), len));
        Ok(MappedBuf { id, len })
    }

    fn read_mapped(&self, map: &MappedBuf, offset: usize, dst: &mut [u8]) -> io::Result<()> {
        let maps = self.maps.lock().unwrap_or_else(|e| e.into_inner());
        let &(MapPtr(p), len) = maps
            .get(&map.id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unknown mapping"))?;
        let end = offset
            .checked_add(dst.len())
            .filter(|&e| e <= len.min(map.len));
        let Some(_) = end else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "read past end of mapping",
            ));
        };
        // SAFETY: `offset + dst.len() <= len`, the mapping is live (it is in the table, and
        // the lock is held), and `dst` is a distinct writable buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(p.cast::<u8>().add(offset), dst.as_mut_ptr(), dst.len())
        };
        Ok(())
    }

    fn munmap(&self, map: MappedBuf) {
        let entry = self
            .maps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&map.id);
        if let Some((MapPtr(p), len)) = entry {
            // SAFETY: `p`/`len` came from a successful mmap and were removed from the table,
            // so nothing can use them afterwards.
            unsafe { libc::munmap(p, len) };
        }
    }

    fn poll_in(&self, fd: RawFd, timeout_ms: i32) -> io::Result<bool> {
        let mut p = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, count 1.
        let r = unsafe { libc::poll(&mut p, 1, timeout_ms) };
        match r {
            n if n > 0 => Ok(p.revents & libc::POLLIN != 0),
            0 => Ok(false),
            _ if errno() == libc::EINTR => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn close(&self, fd: RawFd) {
        // SAFETY: closing a descriptor we own; errors are not actionable here.
        unsafe { libc::close(fd) };
    }
}

impl Drop for Libc {
    fn drop(&mut self) {
        let maps = self.maps.get_mut().unwrap_or_else(|e| e.into_inner());
        for (_, (MapPtr(p), len)) in maps.drain() {
            // SAFETY: a mapping that was never unmapped; nothing else can use it now.
            unsafe { libc::munmap(p, len) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::AsRawFd;

    fn temp_map_file(bytes: &[u8]) -> (std::fs::File, std::path::PathBuf) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "termtop-gpu-raw-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&p)
            .unwrap();
        f.write_all(bytes).unwrap();
        (f, p)
    }

    #[test]
    fn temp_map_files_never_share_a_path() {
        // two tests mapping same-sized files in parallel must not truncate each other's file
        let (_f1, p1) = temp_map_file(&[0u8; 8]);
        let (_f2, p2) = temp_map_file(&[0u8; 8]);
        assert_ne!(p1, p2);
        std::fs::remove_file(p1).unwrap();
        std::fs::remove_file(p2).unwrap();
    }

    #[test]
    fn read_mapped_out_of_range_is_err_not_ub() {
        let (f, p) = temp_map_file(&[7u8; 4096]);
        let raw = Libc::new();
        let map = raw.mmap_ro(f.as_raw_fd(), 4096).unwrap();
        let mut d = [0u8; 16];
        assert!(raw.read_mapped(&map, 0, &mut d).is_ok());
        assert_eq!(d, [7u8; 16]);
        assert!(
            raw.read_mapped(&map, 4096 - 16, &mut d).is_ok(),
            "last 16 bytes"
        );
        assert!(raw.read_mapped(&map, 4096 - 15, &mut d).is_err());
        assert!(raw.read_mapped(&map, 4096, &mut d).is_err());
        assert!(
            raw.read_mapped(&map, usize::MAX - 3, &mut d).is_err(),
            "offset + len overflows"
        );
        raw.munmap(map);
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn munmap_consumes_the_handle_and_forgets_it() {
        let (f, p) = temp_map_file(&[1u8; 4096]);
        let raw = Libc::new();
        let map = raw.mmap_ro(f.as_raw_fd(), 4096).unwrap();
        let stale = MappedBuf::new(map.id(), 4096); // a forged copy of the handle
        raw.munmap(map);
        let mut d = [0u8; 4];
        assert!(
            raw.read_mapped(&stale, 0, &mut d).is_err(),
            "unmapped id must not be dereferenced"
        );
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn ioctl_arg_must_match_the_size_encoded_in_the_request() {
        let raw = Libc::new();
        // 20-byte request with a 4-byte argument: refused before any syscall
        let req = (1u64 << 30) | (20 << 16) | (0x80 << 8) | 8;
        assert_eq!(raw.ioctl(-1, req, &mut [0u8; 4]), Err(22));
        assert_eq!(
            raw.ioctl_with_buf(-1, req, &mut [0u8; 4], &mut [0u8; 8]),
            Err(22)
        );
        // with the right size the call reaches the kernel and fails there (EBADF), not EINVAL
        assert_eq!(raw.ioctl(-1, req, &mut [0u8; 20]), Err(9));
    }

    #[test]
    fn open_missing_node_is_err() {
        assert!(Libc::new().open("/nonexistent/mali0").is_err());
    }

    #[test]
    fn poll_times_out_on_a_silent_fd() {
        let (_a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let t = std::time::Instant::now();
        assert!(!Libc::new().poll_in(b.as_raw_fd(), 50).unwrap());
        assert!(t.elapsed() >= std::time::Duration::from_millis(40));
    }
}
