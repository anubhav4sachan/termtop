//! The event loop: one thread polls stdin and the signal pipe, samples on a timer and redraws.
//! Everything that decides something lives in `controls`, `kill` and the samplers; this file
//! only moves bytes; `collect` fills the state and `view::panels` draws it.

use crate::cli::Config;
use crate::collect::{netlink_links, Collector, LinkSource};
use crate::controls::Effect;
use crate::gpu::{self, GpuOpen};
use crate::input::{parse_keys, Key, KeyState};
use crate::kill::send_kill;
use crate::net::sensors::SensorCfg;
use crate::out::{self, WriteError};
use crate::snapshot::Sources;
use crate::sys;
use crate::view::panels::frame;
use crate::view::state::State;
use std::io;
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// How long a lone ESC waits to see whether it starts an arrow key.
const ESC_WAIT_MS: i32 = 50;
/// Exit status of a quiet signal exit is this plus the signal number.
const SIGNAL_EXIT_BASE: i32 = 128;
const ENTER: &[u8] = b"\x1b[?1049h\x1b[?25l";

pub struct App {
    proc_root: PathBuf,
    col: Collector,
    st: State,
    interval: Duration,
    me: u32,
    buf: Vec<u8>,
    /// The terminal changed size: wipe it once before the next frame.
    clear: bool,
}

pub fn sensor_cfg(cfg: &Config) -> SensorCfg {
    SensorCfg::from_config(cfg)
}

impl App {
    pub fn new(
        cfg: &Config,
        src: Sources,
        sc: SensorCfg,
        links: LinkSource,
        gpu_open: GpuOpen,
    ) -> App {
        let proc_root = src.proc_root.clone();
        let (col, st) = Collector::new(cfg, src, sc, links, gpu_open);
        App {
            proc_root,
            col,
            st,
            interval: cfg.interval,
            me: std::process::id(),
            buf: Vec::new(),
            clear: true,
        }
    }

    /// Samples everything. Nothing is read while paused.
    pub fn on_tick(&mut self, now: Instant) {
        if self.st.ui.paused {
            return;
        }
        self.col.tick(now, &mut self.st);
    }

    /// Applies one key; `Some(code)` means exit now.
    fn on_key(&mut self, key: Key, now: Instant) -> Option<i32> {
        match self
            .st
            .ui
            .handle(key, &self.st.procs, self.me, &self.proc_root)
        {
            Effect::None => {}
            Effect::Quit => return Some(0),
            Effect::Paused(true) => self.col.set_paused(true),
            Effect::Paused(false) => {
                // `set_paused(false)` takes fresh baselines: a pause is not a rate window
                self.col.set_paused(false);
                self.on_tick(now);
            }
            Effect::Kill { target, sig } => {
                let name = if sig == libc::SIGKILL {
                    "SIGKILL"
                } else {
                    "SIGTERM"
                };
                self.st.ui.status = match send_kill(&self.proc_root, &target, sig) {
                    Ok(()) => format!("sent {name} to {} ({})", target.pid, target.name),
                    Err(e) => e,
                };
                self.on_tick(now);
            }
        }
        None
    }

    /// The bytes of the next frame for a `cols`×`rows` terminal, in `self.buf`.
    fn compose(&mut self, cols: u16, rows: u16) {
        (self.st.cols, self.st.rows) = (cols, rows);
        self.buf.clear();
        if std::mem::take(&mut self.clear) {
            self.buf.extend_from_slice(b"\x1b[2J");
        }
        frame(&self.st, cols, rows, &mut self.buf);
    }

    fn draw(&mut self) -> Result<(), WriteError> {
        let (cols, rows) = sys::win_size();
        self.compose(cols, rows);
        out::write_all(&mut io::stdout(), &self.buf)
    }

    /// Runs until the user quits, stdin or stdout goes away, or a terminating signal arrives.
    fn run_loop(&mut self, sig_fd: RawFd) -> i32 {
        let mut keys = KeyState::default();
        let mut next_tick = Instant::now();
        let mut buf = [0u8; 256];
        let mut dirty = true;
        loop {
            let now = Instant::now();
            let tick_wait = if self.st.ui.paused {
                -1
            } else {
                next_tick
                    .saturating_duration_since(now)
                    .as_millis()
                    .min(i32::MAX as u128) as i32
            };
            let wait = match (keys.has_pending(), tick_wait) {
                (true, -1) => ESC_WAIT_MS,
                (true, t) => t.min(ESC_WAIT_MS),
                (false, t) => t,
            };
            let ready = match sys::wait_readable(&[libc::STDIN_FILENO, sig_fd], wait) {
                Ok(r) => r,
                Err(e) => return fail("poll", &e),
            };
            let mut pressed = Vec::new();
            if ready[1] {
                match drain_signals(sig_fd) {
                    Signals::Exit(code) => return code,
                    Signals::Resize => {
                        dirty = true;
                        self.clear = true;
                    }
                    Signals::None => {}
                }
            }
            if ready[0] {
                match sys::read_fd(libc::STDIN_FILENO, &mut buf) {
                    Ok(0) => return 0,
                    Ok(n) => pressed = parse_keys(&buf[..n], &mut keys),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => return 0,
                    Err(e) => return fail("read", &e),
                }
            } else if keys.has_pending() && !ready[1] && wait == ESC_WAIT_MS {
                pressed = parse_keys(&[], &mut keys);
            }
            let was_paused = self.st.ui.paused;
            for k in pressed {
                dirty = true;
                if let Some(code) = self.on_key(k, Instant::now()) {
                    return code;
                }
            }
            if was_paused && !self.st.ui.paused {
                next_tick = Instant::now() + self.interval; // `on_key` just took the baseline
            }
            let now = Instant::now();
            if now >= next_tick {
                self.on_tick(now);
                next_tick = now + self.interval;
                dirty = true;
            }
            if dirty {
                dirty = false;
                match self.draw() {
                    Ok(()) => {}
                    Err(WriteError::Closed) => return 0,
                    Err(WriteError::Io(e)) => return fail("write", &e),
                }
            }
        }
    }
}

fn fail(what: &str, e: &io::Error) -> i32 {
    // The terminal is restored by the caller before this reaches the user.
    let _ = io::Write::write_all(
        &mut io::stderr(),
        format!("termtop: {what}: {e}\n").as_bytes(),
    );
    1
}

enum Signals {
    None,
    Resize,
    Exit(i32),
}

/// Empties the self-pipe. A terminating signal wins over a resize.
fn drain_signals(fd: RawFd) -> Signals {
    let mut out = Signals::None;
    let mut b = [0u8; 32];
    while let Ok(n @ 1..) = sys::read_fd(fd, &mut b) {
        for &s in &b[..n] {
            match i32::from(s) {
                libc::SIGWINCH => {
                    if matches!(out, Signals::None) {
                        out = Signals::Resize;
                    }
                }
                sig => return Signals::Exit(SIGNAL_EXIT_BASE + sig),
            }
        }
    }
    out
}

/// The terminal UI. Returns the process exit status.
pub fn run(cfg: &Config) -> i32 {
    let sig_fd = sys::install_signals();
    let raw = match sys::RawMode::enter() {
        Ok(r) => r,
        Err(e) => return fail("needs a terminal on stdin", &e),
    };
    let code = match out::write_all(&mut io::stdout(), ENTER) {
        Ok(()) => {
            let mut app = App::new(
                cfg,
                Sources::real(),
                sensor_cfg(cfg),
                netlink_links(),
                gpu::open(),
            );
            let code = app.run_loop(sig_fd);
            app.col.stop();
            code
        }
        Err(WriteError::Closed) => 0,
        Err(WriteError::Io(e)) => fail("write", &e),
    };
    drop(raw); // restores the terminal
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
    }

    fn app() -> App {
        let cfg = Config::default();
        let mut sc = sensor_cfg(&cfg);
        for c in [&mut sc.battery_cmd, &mut sc.wifi_cmd, &mut sc.addr_cmd] {
            *c = vec!["/nonexistent/sensor".into()];
        }
        sc.use_netlink = false;
        sc.svcs.clear();
        let src = Sources {
            cpu_root: fixtures().join("cpu"),
            proc_stat: None,
            proc_root: fixtures().join("proc"),
            meminfo: fixtures().join("meminfo"),
        };
        App::new(&cfg, src, sc, Box::new(Vec::new), GpuOpen::Absent)
    }

    fn known(a: &App) -> usize {
        a.st.procs.iter().filter(|p| p.cpu_pct.is_some()).count()
    }

    #[test]
    fn tick_is_skipped_while_paused() {
        let mut a = app();
        let t = Instant::now();
        a.on_tick(t);
        assert_eq!((a.st.ticks, a.st.procs.len()), (1, 2));
        a.on_key(Key::Char(' '), t);
        a.on_tick(t + Duration::from_secs(1));
        assert_eq!(a.st.ticks, 1, "no sample while paused");
        a.col.stop();
    }

    #[test]
    fn resume_starts_a_fresh_cpu_baseline() {
        let mut a = app();
        let t = Instant::now();
        a.on_tick(t);
        a.on_tick(t + Duration::from_secs(1));
        assert_eq!(known(&a), 2, "two samples give rates");
        assert!(a.col.cpu_has_baseline());
        a.on_key(Key::Char(' '), t + Duration::from_secs(2));
        a.on_key(Key::Char(' '), t + Duration::from_secs(60));
        assert_eq!(
            known(&a),
            0,
            "the first sample after a pause has no process rates"
        );
        a.on_tick(t + Duration::from_secs(61));
        assert_eq!(known(&a), 2, "key-resume already took the new baseline");
        // the collector itself, without the key's immediate tick
        assert!(a.col.cpu_has_baseline());
        a.col.set_paused(true);
        a.col.set_paused(false);
        assert!(!a.col.cpu_has_baseline(), "the CPU sampler starts over too");
        a.col.stop();
    }

    #[test]
    fn q_quits_other_keys_do_not() {
        let mut a = app();
        let t = Instant::now();
        assert_eq!(a.on_key(Key::Char('t'), t), None);
        assert_eq!(a.on_key(Key::Char('q'), t), Some(0));
        a.col.stop();
    }

    #[test]
    fn the_tick_fills_the_state_the_panels_read() {
        let mut a = app();
        a.on_tick(Instant::now());
        assert_eq!(a.st.mem.total_kb, 5_745_172);
        assert_eq!(a.st.cpu.as_ref().unwrap().cores.len(), 3);
        assert!(a.st.uptime_s.is_some());
        assert!(!a.st.host.is_empty());
        assert!(a.st.ui.table.selected().is_some());
        a.col.stop();
    }

    #[test]
    fn a_resize_wipes_the_screen_once_and_no_more() {
        let mut a = app();
        a.on_tick(Instant::now());
        a.compose(80, 24);
        assert!(a.buf.starts_with(b"\x1b[2J"), "first frame wipes");
        a.compose(80, 24);
        assert!(!a.buf.starts_with(b"\x1b[2J"), "later frames do not");
        a.clear = true;
        a.compose(100, 30);
        assert!(a.buf.starts_with(b"\x1b[2J"));
        assert_eq!(
            (a.st.cols, a.st.rows),
            (100, 30),
            "panels see the real size"
        );
        a.col.stop();
    }
}
