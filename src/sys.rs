//! Thin safe wrappers over the libc calls termtop needs. One of the two files
//! (with `gpu/raw.rs`, added later) allowed to contain `unsafe`.
#![allow(unsafe_code)]

use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock};

/// Set only by `RawMode::enter()` (stdin). Tests and `enter_fd` never touch it.
static RAW_ENTERED: AtomicBool = AtomicBool::new(false);
/// stdin termios saved by `RawMode::enter()`, used by `restore_terminal()`.
static SAVED_STDIN: Mutex<Option<libc::termios>> = Mutex::new(None);
/// Write end of the signal self-pipe; -1 until `install_signals()` runs.
static SIG_WRITE_FD: AtomicI32 = AtomicI32::new(-1);
static SIG_READ_FD: OnceLock<RawFd> = OnceLock::new();

/// Show cursor, leave the alternate screen, reset attributes.
const RESTORE_SEQ: &[u8] = b"\x1b[?25h\x1b[?1049l\x1b[0m";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SysInfo {
    pub uptime_s: u64,
    pub load: [f64; 3],
    pub procs: u32,
}

pub fn sysinfo() -> Option<SysInfo> {
    // SAFETY: zeroed sysinfo is a valid out-parameter; the kernel fills it.
    let mut si: libc::sysinfo = unsafe { std::mem::zeroed() };
    // SAFETY: `si` is a valid, writable sysinfo for the call.
    if unsafe { libc::sysinfo(&mut si) } != 0 {
        return None;
    }
    let l = |i: usize| si.loads[i] as f64 / 65536.0; // SI_LOAD_SHIFT = 16
    Some(SysInfo {
        uptime_s: si.uptime.max(0) as u64,
        load: [l(0), l(1), l(2)],
        procs: u32::from(si.procs),
    })
}

/// Total, used and available-to-unprivileged bytes of the filesystem at `path`; `None` on any
/// failure.
pub fn statvfs(path: &str) -> Option<Disk> {
    let c = CString::new(path).ok()?;
    // SAFETY: zeroed statvfs is a valid out-parameter; `c` is a live NUL-terminated string.
    let mut sv: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is NUL-terminated and `sv` is writable for the call.
    if unsafe { libc::statvfs(c.as_ptr(), &mut sv) } != 0 {
        return None;
    }
    Some(statvfs_bytes(
        sv.f_frsize as u64,
        sv.f_bsize as u64,
        sv.f_blocks as u64,
        sv.f_bfree as u64,
        sv.f_bavail as u64,
    ))
}

/// Block counts to bytes. Some virtual/FUSE filesystems report `f_frsize == 0`, so fall
/// back to `f_bsize`; multiplication saturates rather than wrapping.
fn statvfs_bytes(frsize: u64, bsize: u64, blocks: u64, bfree: u64, bavail: u64) -> Disk {
    let unit = if frsize == 0 { bsize } else { frsize };
    Disk {
        total: blocks.saturating_mul(unit),
        // like df: reserved blocks are neither used nor available
        used: blocks.saturating_sub(bfree).saturating_mul(unit),
        avail: bavail.saturating_mul(unit),
    }
}

/// A filesystem in bytes. `avail` is what an unprivileged user can still write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Disk {
    pub total: u64,
    pub used: u64,
    pub avail: u64,
}

/// Terminal size `(cols, rows)` of stdout; `(80, 24)` when it is not a terminal.
pub fn win_size() -> (u16, u16) {
    win_size_of(libc::STDOUT_FILENO)
}

fn win_size_of(fd: RawFd) -> (u16, u16) {
    // SAFETY: zeroed winsize is a valid out-parameter for TIOCGWINSZ.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ writes one winsize into `ws`; a bad fd is only an error.
    let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ as _, &mut ws) } == 0;
    if ok && ws.ws_col > 0 && ws.ws_row > 0 {
        (ws.ws_col, ws.ws_row)
    } else {
        (80, 24)
    }
}

/// Puts a terminal into raw-ish mode (no echo, no line buffering, no flow control)
/// and restores it on drop. Signals (ISIG) stay enabled so Ctrl-C still reaches us.
pub struct RawMode {
    fd: RawFd,
    saved: libc::termios,
    global: bool,
}

impl RawMode {
    /// Raw mode on stdin; arms `restore_terminal()` for the panic hook and signal exits.
    pub fn enter() -> io::Result<RawMode> {
        let m = Self::enter_inner(libc::STDIN_FILENO, true)?;
        *SAVED_STDIN.lock().unwrap_or_else(|e| e.into_inner()) = Some(m.saved);
        RAW_ENTERED.store(true, Ordering::SeqCst);
        Ok(m)
    }

    #[cfg(test)]
    /// Raw mode on an arbitrary terminal fd. Never touches the process-wide restore state.
    pub fn enter_fd(fd: RawFd) -> io::Result<RawMode> {
        Self::enter_inner(fd, false)
    }

    fn enter_inner(fd: RawFd, global: bool) -> io::Result<RawMode> {
        // SAFETY: zeroed termios is a valid out-parameter; tcgetattr fills it.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: tcgetattr writes one termios into `saved`; a bad fd is only an error.
        if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        apply_raw(fd, saved)?;
        Ok(RawMode { fd, saved, global })
    }
}

fn apply_raw(fd: RawFd, mut raw: libc::termios) -> io::Result<()> {
    raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN);
    raw.c_iflag &= !(libc::IXON | libc::ICRNL);
    raw.c_cc[libc::VMIN] = 1;
    raw.c_cc[libc::VTIME] = 0;
    // SAFETY: `raw` is a termios obtained from tcgetattr with flags changed.
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Raw mode on stdin again after a stop (the shell put the terminal back to normal meanwhile)
/// and re-arms `restore_terminal()`. A no-op before `RawMode::enter()`.
pub fn rearm_terminal() -> io::Result<()> {
    let saved = *SAVED_STDIN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = saved {
        apply_raw(libc::STDIN_FILENO, t)?;
        RAW_ENTERED.store(true, Ordering::SeqCst);
    }
    Ok(())
}

/// Ctrl-Z: restores the terminal and stops this process; returns once it is continued. Where
/// the kernel discards the stop (no job control to continue us) it returns at once.
pub fn suspend() {
    restore_terminal();
    // SAFETY: SIG_DFL is a valid disposition and raise takes a plain signal number.
    unsafe {
        libc::signal(libc::SIGTSTP, libc::SIG_DFL);
        libc::raise(libc::SIGTSTP);
    }
    handle(libc::SIGTSTP);
}

/// Routes `sig` to the self-pipe.
fn handle(sig: libc::c_int) {
    // SAFETY: zeroed sigaction + a handler that only calls async-signal-safe functions.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(sig, &sa, std::ptr::null_mut());
    }
}

/// Whether whoever started us ignores `sig` (a shell without job control ignores SIGTSTP).
fn ignored(sig: libc::c_int) -> bool {
    // SAFETY: a null new action only reads the current one into `old`.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(sig, std::ptr::null(), &mut old) == 0 && old.sa_sigaction == libc::SIG_IGN
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if self.global {
            restore_terminal();
        } else {
            // SAFETY: `saved` is the termios captured from this fd.
            unsafe { libc::tcsetattr(self.fd, libc::TCSADRAIN, &self.saved) };
        }
    }
}

/// Restores the terminal armed by `RawMode::enter()`. Once-only and a no-op otherwise,
/// so it is safe to call from the panic hook, signal exits and `Drop`.
pub fn restore_terminal() {
    restore_to(libc::STDOUT_FILENO);
}

/// Held for the whole of a restore so a second caller (e.g. another panicking thread) waits for
/// the first to finish its syscalls instead of exiting the process mid-restore.
static RESTORE_LOCK: Mutex<()> = Mutex::new(());

/// Returns whether it restored anything. The `RAW_ENTERED` swap makes it once-only.
fn restore_to(out_fd: RawFd) -> bool {
    let _once = RESTORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !RAW_ENTERED.swap(false, Ordering::SeqCst) {
        return false;
    }
    // SAFETY: plain write of a static buffer; failure is ignored (best effort).
    unsafe { libc::write(out_fd, RESTORE_SEQ.as_ptr().cast(), RESTORE_SEQ.len()) };
    // try_lock: never block in a panic hook if another thread died holding the lock.
    if let Ok(guard) = SAVED_STDIN.try_lock() {
        if let Some(t) = guard.as_ref() {
            // SAFETY: `t` is the termios saved from stdin by `RawMode::enter()`.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, t) };
        }
    }
    true
}

extern "C" fn on_signal(sig: libc::c_int) {
    let fd = SIG_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe; errno is saved and restored around it.
        unsafe {
            let saved = *libc::__errno_location();
            let b = sig as u8;
            libc::write(fd, (&b as *const u8).cast(), 1); // O_NONBLOCK: a full pipe drops the byte
            *libc::__errno_location() = saved;
        }
    }
}

/// Installs handlers for SIGWINCH/SIGTERM/SIGHUP/SIGINT/SIGQUIT/SIGTSTP/SIGCONT that write the signal number as
/// one byte to a non-blocking self-pipe, and returns the pipe's read end. Idempotent.
pub fn install_signals() -> RawFd {
    *SIG_READ_FD.get_or_init(|| {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: `fds` has room for the two descriptors pipe2 writes.
        let r = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        assert_eq!(r, 0, "pipe2 failed: {}", io::Error::last_os_error());
        SIG_WRITE_FD.store(fds[1], Ordering::SeqCst);
        for sig in [
            libc::SIGWINCH,
            libc::SIGTERM,
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGCONT,
        ] {
            handle(sig);
        }
        if !ignored(libc::SIGTSTP) {
            handle(libc::SIGTSTP);
        }
        fds[0]
    })
}

/// Sends `sig` to `pid`. Refuses `pid <= 0` so a bug can never signal a process group
/// or every process the user owns.
pub fn kill(pid: i32, sig: i32) -> io::Result<()> {
    if pid <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to signal pid <= 0",
        ));
    }
    // SAFETY: kill(2) takes plain integers.
    if unsafe { libc::kill(pid, sig) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// SIGKILLs every process in the group `pgid` (a command we started as its own group leader).
/// Refuses `pgid <= 1`, which would mean our own group or everything.
pub fn kill_group(pgid: u32) {
    if let Some(p) = i32::try_from(pgid).ok().filter(|&p| p > 1) {
        // SAFETY: kill(2) takes plain integers.
        unsafe { libc::kill(-p, libc::SIGKILL) };
    }
}

/// Waits up to `timeout_ms` (-1 = forever) for any of `fds` to become readable (or hang up).
/// Returns one flag per fd. An interrupting signal returns all `false`, so callers just loop.
pub fn wait_readable(fds: &[RawFd], timeout_ms: i32) -> io::Result<Vec<bool>> {
    let mut p: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // SAFETY: `p` is a valid array of `p.len()` pollfd structs for the duration of the call.
    let n = unsafe { libc::poll(p.as_mut_ptr(), p.len() as libc::nfds_t, timeout_ms) };
    if n < 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::Interrupted {
            Ok(vec![false; fds.len()])
        } else {
            Err(e)
        };
    }
    // POLLHUP/POLLERR count as readable: the next read reports EOF or the error
    let ready = libc::POLLIN | libc::POLLHUP | libc::POLLERR;
    Ok(p.iter().map(|x| x.revents & ready != 0).collect())
}

/// `read(2)` into `buf`; `Ok(0)` is end of file.
pub fn read_fd(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `buf` is valid for writes of `buf.len()` bytes.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// Clock ticks per second (`_SC_CLK_TCK`), the unit of `/proc/<pid>/stat` times; 100 if unknown.
pub fn clk_tck() -> u64 {
    // SAFETY: sysconf takes an integer name and returns a plain value.
    match unsafe { libc::sysconf(libc::_SC_CLK_TCK) } {
        n if n > 0 => n as u64,
        _ => 100,
    }
}

/// Memory page size in kB (`_SC_PAGESIZE`), the unit of `/proc/<pid>/stat` rss; 4 if unknown.
pub fn page_kb() -> u64 {
    // SAFETY: as above.
    match unsafe { libc::sysconf(libc::_SC_PAGESIZE) } {
        n if n >= 1024 => n as u64 / 1024,
        _ => 4,
    }
}

extern "C" {
    /// POSIX `tzset(3)`; the `libc` crate has no binding for it.
    fn tzset();
}

/// The kernel's host name, or `localhost` when it cannot be read. Untrusted: `clean()` it.
pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most `buf.len()` bytes into `buf`.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    match ok.then(|| String::from_utf8_lossy(&buf[..end]).into_owned()) {
        Some(h) if !h.is_empty() => h,
        _ => "localhost".into(),
    }
}

/// Current UTC offset in seconds east of UTC, as the C library sees the local zone.
/// A static musl build on Android may report 0 when it cannot find the zone database.
pub fn local_utc_offset_s() -> i64 {
    // SAFETY: tzset/time(NULL) take no pointers; localtime_r fills our zeroed tm. tzset is
    // called explicitly because glibc's localtime_r is not required to (musl's does).
    unsafe {
        tzset();
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return 0;
        }
        tm.tm_gmtoff as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::os::fd::RawFd;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    fn pipe() -> (RawFd, RawFd) {
        let mut fds = [0 as RawFd; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], fds[1])
    }

    #[test]
    fn hostname_is_never_empty() {
        assert!(!hostname().is_empty());
    }

    #[test]
    fn wait_readable_times_out_then_sees_data_then_eof() {
        let (r, w) = pipe();
        let t = Instant::now();
        assert_eq!(wait_readable(&[r], 60).unwrap(), vec![false]);
        assert!(t.elapsed() >= Duration::from_millis(50));
        assert_eq!(unsafe { libc::write(w, b"hi".as_ptr().cast(), 2) }, 2);
        assert_eq!(wait_readable(&[r], 1000).unwrap(), vec![true]);
        let mut buf = [0u8; 8];
        assert_eq!(read_fd(r, &mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"hi");
        unsafe { libc::close(w) };
        assert_eq!(
            wait_readable(&[r], 1000).unwrap(),
            vec![true],
            "hang-up is readable"
        );
        assert_eq!(read_fd(r, &mut buf).unwrap(), 0, "EOF");
        unsafe { libc::close(r) };
    }

    #[test]
    fn wait_readable_reports_which_fd_and_bad_fd_is_an_error_or_flag() {
        let (r1, w1) = pipe();
        let (r2, w2) = pipe();
        unsafe { libc::write(w2, b"x".as_ptr().cast(), 1) };
        assert_eq!(wait_readable(&[r1, r2], 1000).unwrap(), vec![false, true]);
        assert_eq!(wait_readable(&[], 10).unwrap(), Vec::<bool>::new());
        for fd in [r1, w1, r2, w2] {
            unsafe { libc::close(fd) };
        }
        assert!(read_fd(-1, &mut [0u8; 1]).is_err());
    }

    #[test]
    fn clk_tck_and_page_size_are_sane() {
        assert!(matches!(clk_tck(), 100 | 250 | 300 | 1000));
        assert!(page_kb().is_power_of_two() && page_kb() >= 4);
    }

    /// The signal self-pipe is process-wide, so tests that raise signals must not overlap.
    static SIG_LOCK: Mutex<()> = Mutex::new(());

    fn drain(fd: RawFd) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
        out
    }

    fn openpty() -> (RawFd, RawFd) {
        let (mut master, mut slave) = (0, 0);
        let r = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(r, 0, "openpty failed");
        (master, slave)
    }

    fn termios_of(fd: RawFd) -> libc::termios {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(fd, &mut t) }, 0);
        t
    }

    #[test]
    fn sysinfo_reports_nonzero_uptime() {
        let s = sysinfo().expect("sysinfo");
        assert!(s.uptime_s > 0);
        assert!(s.procs > 0);
        assert!(s.load.iter().all(|l| l.is_finite() && *l >= 0.0));
    }

    #[test]
    fn statvfs_root_total_gt_free() {
        let d = statvfs("/").expect("statvfs /");
        assert!(d.total >= d.avail && d.total >= d.used, "{d:?}");
        // `/` is a tiny read-only image on Android with nothing free; the temp dir has room
        let t = statvfs(std::env::temp_dir().to_str().unwrap()).expect("statvfs tmp");
        assert!(t.avail > 0, "{t:?}");
    }

    #[test]
    fn statvfs_bad_path_is_none() {
        assert!(statvfs("/nonexistent/termtop-test").is_none());
        assert!(statvfs("/bad\0path").is_none());
    }

    #[test]
    fn statvfs_bytes_saturate_instead_of_overflowing() {
        let d = statvfs_bytes(4096, 512, u64::MAX, 0, u64::MAX);
        assert_eq!((d.total, d.used, d.avail), (u64::MAX, u64::MAX, u64::MAX));
    }

    #[test]
    fn used_is_blocks_minus_free_so_reserved_blocks_are_not_used() {
        // 100 blocks, 30 free, only 25 of them available to us: df says used = 70, avail = 25
        let d = statvfs_bytes(4096, 0, 100, 30, 25);
        assert_eq!((d.total, d.used, d.avail), (409_600, 286_720, 102_400));
    }

    #[test]
    fn statvfs_bytes_zero_frsize_falls_back_to_bsize() {
        assert_eq!(
            statvfs_bytes(0, 4096, 10, 5, 5),
            Disk {
                total: 40960,
                used: 20480,
                avail: 20480
            }
        );
    }

    #[test]
    fn statvfs_bytes_both_units_zero_is_zero() {
        assert_eq!(
            statvfs_bytes(0, 0, 10, 5, 5),
            Disk {
                total: 0,
                used: 0,
                avail: 0
            }
        );
    }

    #[test]
    fn restore_terminal_noop_without_raw() {
        let mut fds = [0 as RawFd; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        assert!(!RAW_ENTERED.load(Ordering::SeqCst));
        assert!(!restore_to(fds[1]));
        assert!(!restore_to(fds[1]));
        unsafe { libc::close(fds[1]) };
        assert!(
            drain(fds[0]).is_empty(),
            "restore wrote bytes without raw mode"
        );
        unsafe { libc::close(fds[0]) };
    }

    #[test]
    fn enter_fd_does_not_arm_global_restore() {
        let (master, slave) = openpty();
        let guard = RawMode::enter_fd(slave).expect("enter_fd");
        assert!(!RAW_ENTERED.load(Ordering::SeqCst));
        drop(guard);
        assert!(!RAW_ENTERED.load(Ordering::SeqCst));
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
    }

    #[test]
    fn raw_mode_clears_echo_and_icanon_then_restores_on_drop() {
        let (master, slave) = openpty();
        let before = termios_of(slave);
        assert_ne!(
            before.c_lflag & libc::ICANON,
            0,
            "fresh pty should be canonical"
        );
        let guard = RawMode::enter_fd(slave).expect("enter_fd");
        let inside = termios_of(slave);
        assert_eq!(inside.c_lflag & (libc::ECHO | libc::ICANON), 0);
        drop(guard);
        let after = termios_of(slave);
        assert_eq!(after.c_lflag, before.c_lflag);
        assert_eq!(after.c_iflag, before.c_iflag);
        assert_eq!(after.c_oflag, before.c_oflag);
        assert_eq!(after.c_cc, before.c_cc);
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
    }

    #[test]
    fn sigwinch_writes_one_byte_to_selfpipe() {
        let _g = SIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let fd = install_signals();
        drain(fd);
        unsafe { libc::raise(libc::SIGWINCH) };
        assert_eq!(drain(fd), vec![libc::SIGWINCH as u8]);
    }

    #[test]
    fn selfpipe_flood_never_blocks() {
        let _g = SIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let fd = install_signals();
        drain(fd);
        let start = Instant::now();
        for _ in 0..100_000 {
            unsafe { libc::raise(libc::SIGWINCH) };
        }
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "handler blocked on a full pipe"
        );
        let got = drain(fd);
        assert!(!got.is_empty());
        assert!(got.iter().all(|b| *b == libc::SIGWINCH as u8));
    }

    #[test]
    fn second_restore_waits_for_the_first_to_finish() {
        let holder = std::thread::spawn(|| {
            let _g = RESTORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            std::thread::sleep(Duration::from_millis(300)); // "mid-restore"
        });
        std::thread::sleep(Duration::from_millis(50));
        let t = Instant::now();
        restore_terminal(); // not armed: returns false, but must still wait its turn
        assert!(
            t.elapsed() >= Duration::from_millis(150),
            "returned in {:?}",
            t.elapsed()
        );
        holder.join().unwrap();
    }

    #[test]
    fn kill_unknown_pid_is_err() {
        let e = kill(i32::MAX, 0).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ESRCH));
    }

    #[test]
    fn kill_nonpositive_pid_is_refused() {
        for pid in [0, -1, i32::MIN] {
            let e = kill(pid, 0).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "pid {pid}");
        }
    }

    #[test]
    fn kill_signal_zero_on_self_is_ok() {
        assert!(kill(std::process::id() as i32, 0).is_ok());
    }

    #[test]
    fn win_size_of_non_tty_is_default() {
        let mut fds = [0 as RawFd; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        assert_eq!(win_size_of(fds[1]), (80, 24));
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn win_size_of_pty_reports_set_size() {
        let (master, slave) = openpty();
        let ws = libc::winsize {
            ws_row: 40,
            ws_col: 132,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(
            unsafe { libc::ioctl(master, libc::TIOCSWINSZ as _, &ws) },
            0
        );
        assert_eq!(win_size_of(slave), (132, 40));
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
    }

    #[test]
    fn local_utc_offset_is_within_real_zones() {
        let off = local_utc_offset_s();
        assert!((-12 * 3600..=14 * 3600).contains(&off), "offset {off}");
    }
}
