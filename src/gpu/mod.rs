//! Mali (kbase) GPU info and hardware counters, unprivileged. Only a whitelisted driver
//! (`r32p1`) ever gets past the version handshake; every raw call goes through
//! [`raw::RawGpu`] so this module is safe code and testable against a mock.

pub mod props;
pub mod raw;
pub mod sampler;
pub mod util;

pub use props::{parse_props, GpuInfo};
// Re-exports for the app (wired in Task 11).
#[allow(unused_imports)]
pub use sampler::{gpu_pids, spawn_sampler, GpuHandle};

use raw::{Libc, MappedBuf, RawGpu};
use std::io;
use std::os::fd::RawFd;

/// `_IOC(dir, type, nr, size)` with dir: 1 = write, 2 = read, 3 = both.
pub const fn ioc(dir: u32, ty: u32, nr: u32, size: u32) -> u64 {
    ((dir << 30) | (size << 16) | (ty << 8) | nr) as u64
}

pub const VERSION_CHECK: u64 = ioc(3, 0x80, 0, 4);
pub const SET_FLAGS: u64 = ioc(1, 0x80, 1, 4);
pub const GET_GPUPROPS: u64 = ioc(1, 0x80, 3, 16);
pub const GET_DDK_VERSION: u64 = ioc(1, 0x80, 13, 16);
pub const HWCNT_READER_SETUP: u64 = ioc(1, 0x80, 8, 20);
pub const READER_GET_HWVER: u64 = ioc(2, 0xBE, 0, 4);
pub const READER_GET_BUFFER_SIZE: u64 = ioc(2, 0xBE, 1, 4);
pub const READER_DUMP: u64 = ioc(0, 0xBE, 0x10, 0);
pub const READER_GET_BUFFER: u64 = ioc(2, 0xBE, 0x20, 16);
pub const READER_PUT_BUFFER: u64 = ioc(1, 0xBE, 0x21, 16);

const MALI_NODE: &str = "/dev/mali0";
/// Only this kernel-interface major is spoken to.
const UK_MAJOR: u16 = 11;
/// Only this counter-reader hardware version is read.
const HWCNT_HWVER: u32 = 5;
const READER_BUFFERS: u32 = 4;
const MAX_DDK_CHARS: usize = 64;
const MAX_PROPS_BYTES: i32 = 64 * 1024;
const BLOCK_BYTES: usize = 256;
const MAX_BUFFER_BYTES: usize = 1 << 20;
const DEFAULT_POLL_MS: i32 = 500;

/// Whether the counter layout and ioctl set are known for this driver build.
pub fn driver_whitelisted(ddk: &str) -> bool {
    ddk.starts_with("K:r32p1")
}

pub enum GpuOpen {
    /// No usable `/dev/mali0` (not a Mali phone, or not permitted): show `n/a`.
    Absent,
    /// The node opened but we will not talk to it; carries the driver string or the reason.
    Unsupported(String),
    Ready(Gpu),
}

impl GpuOpen {
    #[cfg(test)]
    pub fn describe(&self) -> String {
        match self {
            GpuOpen::Absent => "absent".into(),
            GpuOpen::Unsupported(w) => format!("unsupported: {w}"),
            GpuOpen::Ready(g) => format!("ready: {}", g.info.name),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GpuSample {
    pub ts_ns: u64,
    pub util_pct: Option<f32>,
    pub eff_mhz: Option<f32>,
    /// The highest effective clock seen (a calibrated seed until then): what `util_pct` is
    /// measured against, since the real maximum clock is not readable.
    pub peak_mhz: f32,
    /// The raw counter dump: 64-word blocks (job manager, tiler, L2, then shader cores).
    pub raw_blocks: Vec<[u32; 64]>,
}

struct Reader {
    fd: RawFd,
    map: Option<MappedBuf>,
    buf_size: usize,
}

struct Prev {
    ts_ns: u64,
}

pub struct Gpu {
    raw: Box<dyn RawGpu>,
    dev: RawFd,
    info: GpuInfo,
    reader: Option<Reader>,
    prev: Option<Prev>,
    /// Highest active-cycles-per-second seen (or the known saturation clock), in MHz.
    peak_mhz: f32,
    poll_ms: i32,
}

pub fn open() -> GpuOpen {
    open_at(Box::new(Libc::new()), MALI_NODE)
}

fn os(errno: i32) -> io::Error {
    io::Error::from_raw_os_error(errno)
}

/// Printable ASCII only, bounded: the string comes from the kernel and ends up on a terminal.
fn sanitize(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    bytes[..end]
        .iter()
        .take(MAX_DDK_CHARS)
        .map(|&b| if b.is_ascii_graphic() { b as char } else { '?' })
        .collect()
}

/// The proven handshake: open, `VERSION_CHECK` (major 11), `SET_FLAGS`, `GET_DDK_VERSION`
/// (whitelist), then `GET_GPUPROPS` (size query, then fetch). A driver that fails any
/// step, or is not whitelisted, is released immediately and never asked for counters.
pub fn open_at(raw: Box<dyn RawGpu>, path: &str) -> GpuOpen {
    let Ok(dev) = raw.open(path) else {
        return GpuOpen::Absent;
    };
    let refuse = |raw: &dyn RawGpu, why: String| {
        raw.close(dev);
        GpuOpen::Unsupported(why)
    };

    let mut v = [0u8; 4];
    if let Err(e) = raw.ioctl(dev, VERSION_CHECK, &mut v) {
        return refuse(&*raw, format!("errno {e}"));
    }
    let (major, minor) = (
        u16::from_le_bytes([v[0], v[1]]),
        u16::from_le_bytes([v[2], v[3]]),
    );
    if major != UK_MAJOR {
        return refuse(&*raw, format!("kbase UK {major}.{minor}"));
    }
    if let Err(e) = raw.ioctl(dev, SET_FLAGS, &mut [0u8; 4]) {
        return refuse(&*raw, format!("errno {e}"));
    }
    let mut name = [0u8; 256];
    let n = match raw.ioctl_with_buf(dev, GET_DDK_VERSION, &mut [0u8; 16], &mut name) {
        Ok(n) => (n.max(0) as usize).min(name.len()),
        Err(e) => return refuse(&*raw, format!("errno {e}")),
    };
    let ddk = sanitize(&name[..n]);
    if !driver_whitelisted(&ddk) {
        return refuse(&*raw, ddk);
    }

    let size = match raw.ioctl_with_buf(dev, GET_GPUPROPS, &mut [0u8; 16], &mut []) {
        Ok(n) if (1..=MAX_PROPS_BYTES).contains(&n) => n as usize,
        Ok(_) => return refuse(&*raw, format!("{ddk}: bad props size")),
        Err(e) => return refuse(&*raw, format!("errno {e}")),
    };
    let mut props = vec![0u8; size];
    let got = match raw.ioctl_with_buf(dev, GET_GPUPROPS, &mut [0u8; 16], &mut props) {
        Ok(n) => (n.max(0) as usize).min(size),
        Err(e) => return refuse(&*raw, format!("errno {e}")),
    };
    let info = props::gpu_info(&parse_props(&props[..got]), &ddk);
    let peak_mhz = util::reference_mhz(info.product_id);
    GpuOpen::Ready(Gpu {
        raw,
        dev,
        info,
        reader: None,
        prev: None,
        peak_mhz,
        poll_ms: DEFAULT_POLL_MS,
    })
}

impl Gpu {
    pub fn info(&self) -> &GpuInfo {
        &self.info
    }

    #[cfg(test)]
    pub(crate) fn set_poll_timeout_ms(&mut self, ms: i32) {
        self.poll_ms = ms;
    }

    /// Whether the next sample has an earlier one to diff against.
    #[cfg(test)]
    fn has_baseline(&self) -> bool {
        self.prev.is_some()
    }

    /// Opens a counter reader: `HWCNT_READER_SETUP`, then (on the reader fd) `GET_HWVER`
    /// must be 5, `GET_BUFFER_SIZE`, then a read-only `mmap` of four buffers.
    pub fn start_counters(&mut self) -> io::Result<()> {
        if self.reader.is_some() {
            return Ok(());
        }
        self.prev = None;
        let mut setup = [0u8; 20];
        setup[0..4].copy_from_slice(&READER_BUFFERS.to_le_bytes());
        setup[4..].fill(0xff); // enable every counter in every block
        let fd = self
            .raw
            .ioctl(self.dev, HWCNT_READER_SETUP, &mut setup)
            .map_err(os)?;

        let fail = |this: &Gpu, e: io::Error| {
            this.raw.close(fd);
            e
        };
        let mut word = [0u8; 4];
        if let Err(e) = self.raw.ioctl(fd, READER_GET_HWVER, &mut word) {
            return Err(fail(self, os(e)));
        }
        let hwver = u32::from_le_bytes(word);
        if hwver != HWCNT_HWVER {
            return Err(fail(
                self,
                io::Error::new(io::ErrorKind::Unsupported, format!("hwcnt version {hwver}")),
            ));
        }
        if let Err(e) = self.raw.ioctl(fd, READER_GET_BUFFER_SIZE, &mut word) {
            return Err(fail(self, os(e)));
        }
        let size = u32::from_le_bytes(word) as usize;
        if size == 0 || size > MAX_BUFFER_BYTES || !size.is_multiple_of(BLOCK_BYTES) {
            return Err(fail(
                self,
                io::Error::new(io::ErrorKind::InvalidData, format!("buffer size {size}")),
            ));
        }
        let map = match self.raw.mmap_ro(fd, size * READER_BUFFERS as usize) {
            Ok(m) => m,
            Err(e) => return Err(fail(self, e)),
        };
        self.reader = Some(Reader {
            fd,
            map: Some(map),
            buf_size: size,
        });
        Ok(())
    }

    /// Teardown order is `munmap`, close reader, close device (the last on drop). Also
    /// discards the previous sample so a later re-show starts from scratch.
    pub fn stop_counters(&mut self) {
        self.prev = None;
        if let Some(mut r) = self.reader.take() {
            if let Some(m) = r.map.take() {
                self.raw.munmap(m);
            }
            self.raw.close(r.fd);
        }
    }

    /// One counter dump: `DUMP`, `poll(POLLIN)` with a short timeout, `GET_BUFFER`, copy
    /// the blocks out, and always `PUT_BUFFER` back.
    pub fn sample(&mut self) -> io::Result<GpuSample> {
        let r = self
            .reader
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "counters not started"))?;
        let (fd, size) = (r.fd, r.buf_size);
        self.raw.ioctl(fd, READER_DUMP, &mut []).map_err(os)?;
        if !self.raw.poll_in(fd, self.poll_ms)? {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "GPU counter dump timed out",
            ));
        }
        let mut md = [0u8; 16];
        self.raw.ioctl(fd, READER_GET_BUFFER, &mut md).map_err(os)?;
        let ts_ns = u64::from_le_bytes(md[0..8].try_into().unwrap_or_default());
        let idx = u32::from_le_bytes(md[12..16].try_into().unwrap_or_default());

        let mut bytes = vec![0u8; size];
        let copied = match (&r.map, idx < READER_BUFFERS) {
            (Some(map), true) => self.raw.read_mapped(map, idx as usize * size, &mut bytes),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad buffer index",
            )),
        };
        let returned = self.raw.ioctl(fd, READER_PUT_BUFFER, &mut md).map_err(os);
        copied?;
        returned?;

        let raw_blocks: Vec<[u32; 64]> = bytes
            .as_chunks::<BLOCK_BYTES>()
            .0
            .iter()
            .map(|c| {
                let mut b = [0u32; 64];
                for (w, q) in b.iter_mut().zip(c.as_chunks::<4>().0) {
                    *w = u32::from_le_bytes(*q);
                }
                b
            })
            .collect();
        let (eff_mhz, util_pct) = match &self.prev {
            Some(p) => util::derive(
                &raw_blocks,
                ts_ns.saturating_sub(p.ts_ns),
                &mut self.peak_mhz,
            ),
            None => (None, None),
        };
        self.prev = Some(Prev { ts_ns });
        Ok(GpuSample {
            ts_ns,
            util_pct,
            eff_mhz,
            peak_mhz: self.peak_mhz,
            raw_blocks,
        })
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        self.stop_counters();
        self.raw.close(self.dev);
    }
}

#[cfg(test)]
pub(crate) mod mock;

#[cfg(test)]
mod tests {
    use super::mock::{calls, Mock, DEV_FD};
    use super::raw::RawGpu;
    use super::*;
    use std::io;

    fn ready(m: Mock) -> (Gpu, mock::Log) {
        let log = m.log.clone();
        match open_at(Box::new(m), "/dev/mali0") {
            GpuOpen::Ready(g) => (g, log),
            other => panic!("expected Ready, got {:?}", other.describe()),
        }
    }

    #[test]
    fn ioc_numbers_match_spike() {
        assert_eq!(VERSION_CHECK, ioc(3, 0x80, 0, 4));
        assert_eq!(SET_FLAGS, ioc(1, 0x80, 1, 4));
        assert_eq!(GET_GPUPROPS, ioc(1, 0x80, 3, 16));
        assert_eq!(GET_DDK_VERSION, ioc(1, 0x80, 13, 16));
        assert_eq!(HWCNT_READER_SETUP, ioc(1, 0x80, 8, 20));
        assert_eq!(READER_GET_HWVER, ioc(2, 0xBE, 0, 4));
        assert_eq!(READER_GET_BUFFER_SIZE, ioc(2, 0xBE, 1, 4));
        assert_eq!(READER_DUMP, ioc(0, 0xBE, 0x10, 0));
        assert_eq!(READER_GET_BUFFER, ioc(2, 0xBE, 0x20, 16));
        assert_eq!(READER_PUT_BUFFER, ioc(1, 0xBE, 0x21, 16));
        // the first one, spelled out, so the helper itself is checked against the kernel macro
        assert_eq!(VERSION_CHECK, 0xC004_8000);
    }

    #[test]
    fn struct_sizes_match_encoded_sizes() {
        let sizes: Vec<usize> = [
            VERSION_CHECK,
            SET_FLAGS,
            GET_GPUPROPS,
            GET_DDK_VERSION,
            HWCNT_READER_SETUP,
            READER_GET_BUFFER,
        ]
        .iter()
        .map(|&r| raw::ioc_size(r))
        .collect();
        assert_eq!(sizes, vec![4, 4, 16, 16, 20, 16]);
        assert_eq!(raw::ioc_size(READER_DUMP), 0);
    }

    #[test]
    fn whitelist_accepts_r32p1_rejects_others() {
        assert!(driver_whitelisted("K:r32p1-00bet4(GPL)"));
        assert!(!driver_whitelisted("K:r40p0"));
        assert!(!driver_whitelisted(""));
        assert!(!driver_whitelisted("r32p1"));
        assert!(!driver_whitelisted(" K:r32p1"));
    }

    #[test]
    fn open_at_missing_node_is_absent() {
        let mut m = Mock::new();
        m.open_errno = Some(2);
        let log = m.log.clone();
        assert!(matches!(
            open_at(Box::new(m), "/dev/mali0"),
            GpuOpen::Absent
        ));
        assert_eq!(calls(&log), ["open"]);
    }

    #[test]
    fn abi_check_order() {
        let (mut g, log) = ready(Mock::new());
        g.start_counters().unwrap();
        assert_eq!(
            calls(&log),
            [
                "open",
                "VERSION_CHECK",
                "SET_FLAGS",
                "GET_DDK_VERSION",
                "GET_GPUPROPS",
                "GET_GPUPROPS",
                "HWCNT_READER_SETUP",
                "GET_HWVER",
                "GET_BUFFER_SIZE",
                "mmap"
            ]
        );
        assert_eq!(g.info().name, "Mali-G57");
        assert_eq!(g.info().shader_cores, 3);
    }

    #[test]
    fn abi_check_requires_uk_11() {
        for major in [10u16, 12] {
            let mut m = Mock::new();
            m.uk = (major, 0);
            let log = m.log.clone();
            let GpuOpen::Unsupported(why) = open_at(Box::new(m), "/dev/mali0") else {
                panic!()
            };
            assert!(why.contains(&major.to_string()), "{why}");
            assert_eq!(
                calls(&log),
                ["open", "VERSION_CHECK", "close:dev"],
                "nothing past the version check"
            );
        }
    }

    #[test]
    fn abi_check_requires_hwver_5() {
        let mut m = Mock::new();
        m.hwver = 4;
        let (mut g, log) = ready(m);
        assert!(g.start_counters().is_err());
        let c = calls(&log);
        assert_eq!(
            c[c.len() - 2..],
            ["GET_HWVER", "close:reader"],
            "reader closed at once: {c:?}"
        );
        assert!(!c.contains(&"mmap".to_string()));
        assert!(g.sample().is_err(), "no reader, no sample");
    }

    #[test]
    fn implausible_buffer_size_is_refused() {
        for size in [0u32, 100, 5121, 8 << 20] {
            let mut m = Mock::new();
            m.buf_size = size;
            let (mut g, log) = ready(m);
            assert!(g.start_counters().is_err(), "size {size}");
            assert!(!calls(&log).contains(&"mmap".to_string()), "size {size}");
            assert_eq!(calls(&log).last().unwrap(), "close:reader");
        }
    }

    #[test]
    fn unsupported_driver_calls_only_the_handshake() {
        let mut m = Mock::new();
        m.ddk = "K:r40p0".into();
        let log = m.log.clone();
        let GpuOpen::Unsupported(d) = open_at(Box::new(m), "/dev/mali0") else {
            panic!()
        };
        assert_eq!(d, "K:r40p0");
        assert_eq!(
            calls(&log),
            [
                "open",
                "VERSION_CHECK",
                "SET_FLAGS",
                "GET_DDK_VERSION",
                "close:dev"
            ]
        );
    }

    #[test]
    fn hostile_driver_string_is_sanitised() {
        let mut m = Mock::new();
        m.ddk = "K:r9\x1b[31m\u{7}evil".into();
        let GpuOpen::Unsupported(d) = open_at(Box::new(m), "/dev/mali0") else {
            panic!()
        };
        assert!(d.chars().all(|c| c.is_ascii_graphic()), "{d:?}");
    }

    #[test]
    fn sample_issues_dump_poll_get_put_and_returns_blocks() {
        let (mut g, log) = ready(Mock::new());
        g.start_counters().unwrap();
        log.lock().unwrap().clear();
        let s = g.sample().unwrap();
        assert_eq!(calls(&log), ["DUMP", "poll", "GET_BUFFER", "PUT_BUFFER"]);
        assert_eq!(s.raw_blocks.len(), 20);
        assert_eq!(s.ts_ns, 1_000_000_000);
    }

    #[test]
    fn buffer_is_returned_even_when_the_copy_fails() {
        let mut m = Mock::new();
        m.bad_index = true;
        let (mut g, log) = ready(m);
        g.start_counters().unwrap();
        log.lock().unwrap().clear();
        assert_eq!(g.sample().unwrap_err().kind(), io::ErrorKind::InvalidData);
        // without PUT_BUFFER the driver's four buffers would run out and the reader stall
        assert_eq!(calls(&log).last().unwrap(), "PUT_BUFFER");
    }

    #[test]
    fn sample_returns_err_on_poll_timeout_not_block() {
        let mut m = Mock::new();
        m.readable = false;
        let (mut g, log) = ready(m);
        g.set_poll_timeout_ms(200);
        g.start_counters().unwrap();
        let t = std::time::Instant::now();
        let e = g.sample().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(t.elapsed() < std::time::Duration::from_millis(500));
        assert!(
            !calls(&log).contains(&"GET_BUFFER".to_string()),
            "never fetch from a silent reader"
        );
    }

    #[test]
    fn reshow_clears_sample_baseline() {
        let (mut g, _log) = ready(Mock::new());
        g.start_counters().unwrap();
        assert!(!g.has_baseline());
        assert_eq!(
            g.sample().unwrap().util_pct,
            None,
            "first sample has nothing to diff against"
        );
        assert!(g.has_baseline());
        g.stop_counters();
        assert!(!g.has_baseline(), "hiding the panel discards the baseline");
        g.start_counters().unwrap();
        assert!(!g.has_baseline());
        assert_eq!(
            g.sample().unwrap().util_pct,
            None,
            "no stale delta against the pre-hide sample"
        );
        assert!(
            g.sample().unwrap().util_pct.is_some(),
            "the second sample is valid again"
        );
    }

    #[test]
    fn teardown_order_is_munmap_then_close_reader_then_close_device() {
        let (mut g, log) = ready(Mock::new());
        g.start_counters().unwrap();
        log.lock().unwrap().clear();
        drop(g);
        assert_eq!(calls(&log), ["munmap", "close:reader", "close:dev"]);
    }

    #[test]
    fn teardown_without_counters_closes_only_the_device() {
        let (g, log) = ready(Mock::new());
        log.lock().unwrap().clear();
        drop(g);
        assert_eq!(calls(&log), ["close:dev"]);
    }

    #[test]
    fn stop_counters_is_idempotent_and_start_is_repeatable() {
        let (mut g, log) = ready(Mock::new());
        g.start_counters().unwrap();
        g.start_counters().unwrap(); // already running: no second reader
        g.stop_counters();
        g.stop_counters();
        g.start_counters().unwrap();
        let c = calls(&log);
        assert_eq!(c.iter().filter(|s| *s == "HWCNT_READER_SETUP").count(), 2);
        assert_eq!(c.iter().filter(|s| *s == "munmap").count(), 1);
    }

    #[test]
    fn gpu_and_rawgpu_are_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Box<dyn RawGpu>>();
        assert_send::<Gpu>();
        assert_send::<sampler::GpuHandle>();
    }

    #[test]
    fn zero_dump_means_idle_not_unknown() {
        // a power-gated GPU reads all zeros: that is 0%, but only once there is an interval
        let (mut g, _l) = ready(Mock::new());
        g.start_counters().unwrap();
        assert_eq!(
            g.sample().unwrap().util_pct,
            None,
            "first dump has no interval"
        );
        let s = g.sample().unwrap();
        assert_eq!((s.util_pct, s.eff_mhz), (Some(0.0), Some(0.0)));
        assert!(s.raw_blocks.iter().all(|b| b.iter().all(|&w| w == 0)));
        let _ = DEV_FD;
    }
}
