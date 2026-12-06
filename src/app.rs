//! The event loop: one thread polls stdin and the signal pipe, samples on a timer and redraws.
//! Everything that decides something lives in `controls`, `kill` and the samplers; this file
//! only moves bytes. The frame is a placeholder until the panels arrive (Task 12).

use crate::cli::Config;
use crate::controls::{Effect, Mode, Ui};
use crate::input::{parse_keys, Key, KeyState};
use crate::kill::send_kill;
use crate::net::sensors::{SensorCfg, Sensors, Shared};
use crate::out::{self, WriteError};
use crate::sample::proc::{Proc, ProcSampler};
use crate::sys;
use crate::view::text::{clean, trunc};
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a lone ESC waits to see whether it starts an arrow key.
const ESC_WAIT_MS: i32 = 50;
/// Exit status of a quiet signal exit is this plus the signal number.
const SIGNAL_EXIT_BASE: i32 = 128;
const ENTER: &[u8] = b"\x1b[?1049h\x1b[?25l";

pub struct App {
    proc_root: PathBuf,
    procs: ProcSampler,
    list: Vec<Proc>,
    ui: Ui,
    sensors: Sensors,
    _shared: Arc<Shared>,
    interval: Duration,
    ticks: u64,
    me: u32,
}

/// The default sensors: the `termux-*` tools from PATH, `ip`, netlink and the loopback probes.
pub fn sensor_cfg(cfg: &Config) -> SensorCfg {
    let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect();
    SensorCfg {
        interval: cfg.sensor_interval,
        cmd_timeout: Duration::from_secs(5),
        probe_interval: Duration::from_secs(5),
        probe_timeout: Duration::from_secs(2),
        battery_cmd: argv(&["termux-battery-status"]),
        wifi_cmd: argv(&["termux-wifi-connectioninfo"]),
        addr_cmd: argv(&["ip", "-o", "addr"]),
        use_netlink: true,
        ping: cfg.ping,
        svcs: cfg.svcs.clone(),
    }
}

impl App {
    pub fn new(cfg: &Config, proc_root: &Path, procs: ProcSampler, sc: SensorCfg) -> App {
        let (sensors, shared) = Sensors::spawn(sc);
        App {
            proc_root: proc_root.to_path_buf(),
            procs,
            list: Vec::new(),
            ui: Ui::new(),
            sensors,
            _shared: shared,
            interval: cfg.interval,
            ticks: 0,
            me: std::process::id(),
        }
    }

    /// Samples the process list. Nothing is read while paused.
    pub fn on_tick(&mut self, now: Instant) {
        if self.ui.paused {
            return;
        }
        self.list = self.procs.sample(now);
        self.ui.table.update(&self.list);
        self.ticks += 1;
    }

    /// Applies one key; `Some(code)` means exit now.
    fn on_key(&mut self, key: Key, now: Instant) -> Option<i32> {
        match self.ui.handle(key, &self.list, self.me, &self.proc_root) {
            Effect::None => {}
            Effect::Quit => return Some(0),
            Effect::Paused(true) => self.sensors.set_paused(true),
            Effect::Paused(false) => {
                // Rates over the pause would be averages of nothing: start a fresh baseline.
                self.procs.reset();
                self.sensors.set_paused(false);
                self.on_tick(now);
            }
            Effect::Kill { target, sig } => {
                let name = if sig == libc::SIGKILL {
                    "SIGKILL"
                } else {
                    "SIGTERM"
                };
                self.ui.status = match send_kill(&self.proc_root, &target, sig) {
                    Ok(()) => format!("sent {name} to {} ({})", target.pid, target.name),
                    Err(e) => e,
                };
                self.on_tick(now);
            }
        }
        None
    }

    fn frame(&self, cols: u16, rows: u16) -> Vec<u8> {
        let known = self.list.iter().filter(|p| p.cpu_pct.is_some()).count();
        let mut lines = vec![
            format!(
                "termtop {cols}x{rows} tick={} procs={} cpu={known} paused={}",
                self.ticks,
                self.list.len(),
                u8::from(self.ui.paused)
            ),
            match &self.ui.mode {
                Mode::Filter => format!("filter: {}_", self.ui.table.filter()),
                Mode::Kill(k) if k.need_name => {
                    format!("type '{}' to confirm: {}_", k.target.name, k.typed)
                }
                Mode::Kill(k) => format!("kill {} ({})? [y/N]", k.target.name, k.target.pid),
                Mode::Normal if !self.ui.status.is_empty() => self.ui.status.clone(),
                Mode::Normal => {
                    "q quit  space pause  c m p i sort  t tree  / filter  k K kill".into()
                }
            },
        ];
        let room = usize::from(rows).saturating_sub(lines.len());
        for r in self.ui.table.rows(&self.list).iter().take(room) {
            let p = &self.list[r.idx];
            let cpu = p.cpu_pct.map_or("-".to_string(), |c| format!("{c:.1}"));
            let mark = if Some(p.pid) == self.ui.table.selected() {
                '>'
            } else {
                ' '
            };
            let indent = " ".repeat(usize::from(r.depth));
            lines.push(format!(
                "{mark}{:>7} {indent}{} {cpu}% {}M",
                p.pid,
                p.name,
                p.rss_kb / 1024
            ));
        }
        lines.truncate(usize::from(rows));
        let mut out = String::new();
        for (i, l) in lines.iter().enumerate() {
            let l = trunc(&clean(l), usize::from(cols));
            out.push_str(&format!("\x1b[{};1H{l}\x1b[K", i + 1));
        }
        // Clear what is below, but never address a row past the screen: it would clamp onto
        // the last line drawn and erase it.
        if lines.len() < usize::from(rows) {
            out.push_str(&format!("\x1b[{};1H\x1b[J", lines.len() + 1));
        }
        out.into_bytes()
    }

    fn draw(&self) -> Result<(), WriteError> {
        let (cols, rows) = sys::win_size();
        out::write_all(&mut io::stdout(), &self.frame(cols, rows))
    }

    /// Runs until the user quits, stdin or stdout goes away, or a terminating signal arrives.
    fn run_loop(&mut self, sig_fd: RawFd) -> i32 {
        let mut keys = KeyState::default();
        let mut next_tick = Instant::now();
        let mut buf = [0u8; 256];
        let mut dirty = true;
        loop {
            let now = Instant::now();
            let tick_wait = if self.ui.paused {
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
                    Signals::Resize => dirty = true,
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
            let was_paused = self.ui.paused;
            for k in pressed {
                dirty = true;
                if let Some(code) = self.on_key(k, Instant::now()) {
                    return code;
                }
            }
            if was_paused && !self.ui.paused {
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
            let root = Path::new("/proc");
            let mut app = App::new(cfg, root, ProcSampler::new(root), sensor_cfg(cfg));
            let code = app.run_loop(sig_fd);
            app.sensors.stop();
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
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proc")
    }

    fn app() -> App {
        let cfg = Config::default();
        let mut sc = sensor_cfg(&cfg);
        for c in [&mut sc.battery_cmd, &mut sc.wifi_cmd, &mut sc.addr_cmd] {
            *c = vec!["/nonexistent/sensor".into()];
        }
        sc.use_netlink = false;
        sc.svcs.clear();
        App::new(
            &cfg,
            &fixtures(),
            ProcSampler::with_units(&fixtures(), 100, 4),
            sc,
        )
    }

    fn known(a: &App) -> usize {
        a.list.iter().filter(|p| p.cpu_pct.is_some()).count()
    }

    #[test]
    fn tick_is_skipped_while_paused() {
        let mut a = app();
        let t = Instant::now();
        a.on_tick(t);
        assert_eq!((a.ticks, a.list.len()), (1, 2));
        a.on_key(Key::Char(' '), t);
        a.on_tick(t + Duration::from_secs(1));
        assert_eq!(a.ticks, 1, "no sample while paused");
        a.sensors.stop();
    }

    #[test]
    fn resume_starts_a_fresh_cpu_baseline() {
        let mut a = app();
        let t = Instant::now();
        a.on_tick(t);
        a.on_tick(t + Duration::from_secs(1));
        assert_eq!(known(&a), 2, "two samples give rates");
        a.on_key(Key::Char(' '), t + Duration::from_secs(2));
        a.on_key(Key::Char(' '), t + Duration::from_secs(60));
        assert_eq!(known(&a), 0, "the first sample after a pause has no rates");
        a.on_tick(t + Duration::from_secs(61));
        assert_eq!(known(&a), 2);
        a.sensors.stop();
    }

    #[test]
    fn q_quits_other_keys_do_not() {
        let mut a = app();
        let t = Instant::now();
        assert_eq!(a.on_key(Key::Char('t'), t), None);
        assert_eq!(a.on_key(Key::Char('q'), t), Some(0));
        a.sensors.stop();
    }

    #[test]
    fn frame_never_exceeds_the_terminal_and_has_no_controls() {
        let mut a = app();
        a.on_tick(Instant::now());
        a.ui.status = "bad \x1b]0;pwn\x07 status".into();
        for (c, r) in [(80, 24), (20, 8), (40, 3), (5, 1)] {
            let f = String::from_utf8(a.frame(c, r)).unwrap();
            assert_eq!(
                f.matches("\x1b[").count(),
                f.matches('\x1b').count(),
                "only CSI: {f:?}"
            );
            assert!(!f.contains('\x07'));
            let rows_used: Vec<usize> = f
                .split("\x1b[")
                .filter_map(|s| s.split_once(";1H")?.0.parse().ok())
                .collect();
            assert!(
                rows_used.iter().all(|&y| (1..=usize::from(r)).contains(&y)),
                "{c}x{r}: {rows_used:?}"
            );
            assert!(!rows_used.is_empty(), "{c}x{r} draws something");
        }
        a.sensors.stop();
    }
}
