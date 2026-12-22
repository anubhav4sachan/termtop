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
const ESC_WAIT: Duration = Duration::from_millis(50);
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
    /// Set when a key resumed sampling; the loop restarts the tick clock and clears it.
    resumed: bool,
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
            resumed: false,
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
        let effect = self
            .st
            .ui
            .handle(key, &self.st.procs, self.me, &self.proc_root);
        // sort, tree and filter keys change the visible rows: keep the cursor on one of them
        // now, not at the next tick (there is none while paused)
        self.st.ui.table.update(&self.st.procs);
        self.col.refresh_cmdline(&mut self.st);
        // `n` counts presses, not positions: keep it inside the interfaces visible now, so one
        // that shows up later does not turn old presses into a focus jump
        let shown = self.st.visible_ifaces().len();
        if shown > 0 {
            self.st.ui.iface_sel %= shown;
        }
        match effect {
            Effect::None => {}
            Effect::Quit => return Some(0),
            Effect::Paused(true) => self.col.set_paused(true),
            Effect::Paused(false) => {
                // `set_paused(false)` takes fresh baselines: a pause is not a rate window
                self.col.set_paused(false);
                self.resumed = true;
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
                    // the list catches up at the next tick: a sample now would be a few ms long
                    Err(e) => e,
                };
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

    /// Takes the terminal back after a stop: raw mode, alternate screen, full repaint.
    fn resume_screen(&mut self) -> io::Result<()> {
        sys::rearm_terminal()?;
        io::Write::write_all(&mut io::stdout(), ENTER)?;
        self.clear = true;
        Ok(())
    }

    /// Runs until the user quits, stdin or stdout goes away, or a terminating signal arrives.
    fn run_loop(&mut self, sig_fd: RawFd) -> Result<i32, Failure> {
        let mut keys = KeyState::default();
        let mut pending_since: Option<Instant> = None;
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
            let wait = poll_wait(tick_wait, esc_left(pending_since, now));
            let ready = match sys::wait_readable(&[libc::STDIN_FILENO, sig_fd], wait) {
                Ok(r) => r,
                Err(e) => return Err(("poll", e)),
            };
            let mut pressed = Vec::new();
            if ready[1] {
                match drain_signals(sig_fd) {
                    Signals::Exit(code) => return Ok(code),
                    Signals::Resize => {
                        dirty = true;
                        self.clear = true;
                    }
                    Signals::Suspend => {
                        sys::suspend();
                        // also here: a discarded stop sends no SIGCONT
                        if let Err(e) = self.resume_screen() {
                            return Err(("resume", e));
                        }
                        dirty = true;
                    }
                    Signals::Continued => {
                        if let Err(e) = self.resume_screen() {
                            return Err(("resume", e));
                        }
                        dirty = true;
                    }
                    Signals::None => {}
                }
            }
            if ready[0] {
                match sys::read_fd(libc::STDIN_FILENO, &mut buf) {
                    Ok(0) => return Ok(0),
                    Ok(n) => pressed = parse_keys(&buf[..n], &mut keys),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => return Ok(0),
                    Err(e) => return Err(("read", e)),
                }
            } else if esc_left(pending_since, Instant::now()) == Some(Duration::ZERO) {
                // the grace really ran out (an interrupted poll returns early and is not it)
                pressed = parse_keys(&[], &mut keys);
            }
            if !keys.has_pending() {
                pending_since = None;
            } else if pending_since.is_none() || ready[0] {
                pending_since = Some(Instant::now()); // the grace restarts with each new byte
            }
            for k in pressed {
                dirty = true;
                if let Some(code) = self.on_key(k, Instant::now()) {
                    return Ok(code);
                }
            }
            if std::mem::take(&mut self.resumed) {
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
                    Err(WriteError::Closed) => return Ok(0),
                    Err(WriteError::Io(e)) => return Err(("write", e)),
                }
            }
        }
    }
}

/// Time left of the ESC grace; `None` when no sequence is pending.
fn esc_left(pending_since: Option<Instant>, now: Instant) -> Option<Duration> {
    pending_since.map(|t| ESC_WAIT.saturating_sub(now.saturating_duration_since(t)))
}

/// Milliseconds `poll` may block: until the tick (-1 = none, paused) or the end of the ESC
/// grace, whichever comes first.
fn poll_wait(tick_wait: i32, esc_left: Option<Duration>) -> i32 {
    let Some(left) = esc_left else {
        return tick_wait;
    };
    let ms = left.as_micros().div_ceil(1000) as i32;
    if tick_wait < 0 {
        ms
    } else {
        tick_wait.min(ms)
    }
}

/// What ended the UI: the step that failed and why.
type Failure = (&'static str, io::Error);

/// Restores the terminal, then reports: written first, a message would land on the alternate
/// screen and vanish with it.
fn finish(result: Result<i32, Failure>, restore: impl FnOnce(), err: &mut impl io::Write) -> i32 {
    restore();
    result.unwrap_or_else(|(what, e)| {
        let _ = err.write_all(format!("termtop: {what}: {e}\n").as_bytes());
        1
    })
}

enum Signals {
    None,
    Resize,
    Continued,
    Suspend,
    Exit(i32),
}

/// Empties the self-pipe. A terminating signal wins over a stop, a stop over a continue or a
/// resize (both of which repaint).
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
                libc::SIGCONT => {
                    if matches!(out, Signals::None | Signals::Resize) {
                        out = Signals::Continued;
                    }
                }
                libc::SIGTSTP => out = Signals::Suspend,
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
        Err(e) => {
            let failure = Err(("needs a terminal on stdin", e));
            return finish(failure, || (), &mut io::stderr());
        }
    };
    let result = match out::write_all(&mut io::stdout(), ENTER) {
        Ok(()) => {
            let mut app = App::new(
                cfg,
                Sources::real(),
                sensor_cfg(cfg),
                netlink_links(),
                gpu::open(),
            );
            let result = app.run_loop(sig_fd);
            app.col.stop();
            crate::net::cmd::kill_running();
            result
        }
        Err(WriteError::Closed) => Ok(0),
        Err(WriteError::Io(e)) => Err(("write", e)),
    };
    finish(result, || drop(raw), &mut io::stderr())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::process::ExitStatusExt;

    fn fixtures() -> PathBuf {
        crate::testutil::manifest_dir().join("tests/fixtures")
    }

    fn app() -> App {
        app_on(fixtures().join("proc"))
    }

    fn app_on(proc_root: PathBuf) -> App {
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
            proc_root,
            meminfo: fixtures().join("meminfo"),
        };
        App::new(&cfg, src, sc, Box::new(Vec::new), GpuOpen::Absent)
    }

    /// A real `sleep` child of the test plus a scratch `/proc` that lists only it, so the
    /// kill path runs end to end against a process nothing else owns. Both are cleaned up
    /// (the child is killed, the directory removed) even when the test panics.
    struct Victim {
        child: std::process::Child,
        root: PathBuf,
    }

    impl Victim {
        fn new(name: &str) -> Victim {
            let child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let root =
                std::env::temp_dir().join(format!("termtop-app-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let v = Victim { child, root };
            v.write_stat(777);
            v
        }
        fn pid(&self) -> u32 {
            self.child.id()
        }
        /// How the child ended; `None` if it is still running after 2 s.
        fn exit(&mut self) -> Option<std::process::ExitStatus> {
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(2) {
                if let Some(s) = self.child.try_wait().unwrap() {
                    return Some(s);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            None
        }
        fn write_stat(&self, start: u64) {
            let d = self.root.join(self.pid().to_string());
            fs::create_dir_all(&d).unwrap();
            let line = format!(
                "{} (sleep) S 1 1 0 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 {start} 1000000 250 0\n",
                self.pid()
            );
            fs::write(d.join("stat"), line).unwrap();
        }
    }

    impl Drop for Victim {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn k_then_y_signals_the_selected_process_and_says_so() {
        let mut v = Victim::new("kill-ok");
        let mut a = app_on(v.root.clone());
        let t = Instant::now();
        a.on_tick(t);
        assert_eq!(a.st.procs.len(), 1);
        a.on_key(Key::Char('k'), t);
        a.on_key(Key::Char('y'), t);
        assert_eq!(
            a.st.ui.status,
            format!("sent SIGTERM to {} (sleep)", v.pid())
        );
        let status = v.exit().expect("the child is still running");
        assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
        a.col.stop();
    }

    #[test]
    fn capital_k_sends_sigkill() {
        let mut v = Victim::new("kill-9");
        let mut a = app_on(v.root.clone());
        let t = Instant::now();
        a.on_tick(t);
        a.on_key(Key::Char('K'), t);
        a.on_key(Key::Char('y'), t);
        assert!(
            a.st.ui.status.starts_with("sent SIGKILL to"),
            "{}",
            a.st.ui.status
        );
        let status = v.exit().expect("the child is still running");
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{status:?}");
        a.col.stop();
    }

    #[test]
    fn a_reused_pid_is_reported_and_nothing_is_signalled() {
        let mut v = Victim::new("kill-reused");
        let mut a = app_on(v.root.clone());
        let t = Instant::now();
        a.on_tick(t);
        a.on_key(Key::Char('k'), t);
        v.write_stat(778); // another process now owns this pid
        a.on_key(Key::Char('y'), t);
        assert!(
            a.st.ui.status.contains("reused") && a.st.ui.status.contains("nothing signalled"),
            "{}",
            a.st.ui.status
        );
        assert!(
            v.child.try_wait().unwrap().is_none(),
            "the victim was signalled anyway"
        );
        a.col.stop();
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

    fn type_keys(a: &mut App, t: Instant, keys: &str) {
        for c in keys.chars() {
            a.on_key(Key::Char(c), t);
        }
    }

    #[test]
    fn filtering_moves_the_cursor_without_waiting_for_a_tick() {
        // paused: no tick will come, so the keys alone must keep cursor and rows in step
        let mut a = app();
        let t = Instant::now();
        a.on_tick(t);
        a.on_key(Key::Char(' '), t);
        let hidden = a.st.ui.table.selected().unwrap();
        let (keep, text) = if hidden == 5320 {
            (6001, "a b")
        } else {
            (5320, "termux")
        };
        type_keys(&mut a, t, &format!("/{text}"));
        assert_eq!(
            a.st.ui.table.selected(),
            Some(keep),
            "cursor is on a visible row"
        );
        a.col.stop();
    }

    #[test]
    fn the_detail_cmdline_follows_the_cursor_between_ticks() {
        let mut a = app();
        let t = Instant::now();
        a.on_tick(t);
        a.on_key(Key::Char(' '), t); // paused: no tick will refresh anything
        let first = a.st.ui.table.selected().unwrap();
        let cmd = |pid| if pid == 5320 { "com.termux" } else { "a" };
        assert!(a.st.cmdline.as_deref().unwrap().starts_with(cmd(first)));
        a.on_key(Key::Down, t);
        let second = a.st.ui.table.selected().unwrap();
        assert_ne!(first, second, "the cursor moved");
        assert!(
            a.st.cmdline.as_deref().unwrap().starts_with(cmd(second)),
            "cmdline {:?} belongs to pid {second}",
            a.st.cmdline
        );
        a.col.stop();
    }

    #[test]
    fn n_never_stores_a_position_past_the_visible_interfaces() {
        // one visible interface: pressing n must not bank a step that a second interface,
        // appearing later, would turn into a focus jump
        let mut a = app();
        let t = Instant::now();
        a.st.ifaces = crate::view::state::demo::state().ifaces;
        assert_eq!(a.st.visible_ifaces().len(), 1);
        a.on_key(Key::Char('n'), t);
        a.on_key(Key::Char('n'), t);
        a.st.all_ifaces = true; // a second one becomes visible
        assert_eq!(a.st.ui.iface_sel, 0, "focus stays on the first");
        a.col.stop();
    }

    #[test]
    fn kill_never_targets_a_process_the_filter_hides() {
        let mut a = app();
        let t = Instant::now();
        a.on_tick(t);
        a.on_key(Key::Char(' '), t);
        type_keys(&mut a, t, "/zzz");
        a.on_key(Key::Enter, t);
        assert_eq!(a.st.ui.table.selected(), None);
        a.on_key(Key::Char('k'), t);
        assert!(
            !matches!(a.st.ui.mode, crate::controls::Mode::Kill(_)),
            "no prompt for a hidden process"
        );
        a.col.stop();
    }

    #[test]
    fn esc_grace_is_measured_from_when_the_byte_arrived() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        assert_eq!(esc_left(None, t0), None);
        assert_eq!(esc_left(Some(t0), t0), Some(ESC_WAIT));
        assert_eq!(esc_left(Some(t0), t0 + ms(20)), Some(ms(30)));
        assert_eq!(esc_left(Some(t0), t0 + ms(80)), Some(Duration::ZERO), "due");
    }

    #[test]
    fn poll_waits_for_the_tick_or_the_esc_grace_whichever_is_first() {
        let ms = Duration::from_millis;
        assert_eq!(poll_wait(-1, None), -1, "paused, nothing pending: block");
        assert_eq!(poll_wait(700, None), 700);
        assert_eq!(poll_wait(-1, Some(ms(30))), 30);
        assert_eq!(poll_wait(10, Some(ms(30))), 10, "tick first");
        assert_eq!(poll_wait(700, Some(ms(30))), 30, "grace first");
        assert_eq!(poll_wait(700, Some(Duration::ZERO)), 0, "already due");
        assert_eq!(
            poll_wait(-1, Some(Duration::from_micros(1500))),
            2,
            "rounds up"
        );
    }

    #[test]
    fn a_pause_and_resume_in_one_read_still_restarts_the_tick_clock() {
        let mut a = app();
        let t = Instant::now();
        a.on_tick(t);
        a.on_key(Key::Char(' '), t);
        a.on_key(Key::Char(' '), t);
        assert!(
            std::mem::take(&mut a.resumed),
            "the loop must push next_tick forward"
        );
        assert!(!std::mem::take(&mut a.resumed), "once");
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

    #[test]
    fn a_kill_takes_no_extra_sample() {
        // a sample a few ms after a tick would put a spike into the graphs
        let mut v = Victim::new("kill-no-tick");
        let mut a = app_on(v.root.clone());
        let t = Instant::now();
        a.on_tick(t);
        a.on_key(Key::Char('k'), t);
        a.on_key(Key::Char('y'), t);
        assert!(v.exit().is_some(), "the child is still running");
        assert_eq!(a.st.ticks, 1);
        a.col.stop();
    }

    #[test]
    fn an_exit_error_is_printed_after_the_screen_is_restored() {
        // written earlier it lands on the alternate screen and vanishes with it
        struct Err<'a>(&'a std::cell::Cell<bool>, Vec<u8>);
        impl io::Write for Err<'_> {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                assert!(self.0.get(), "printed before the restore");
                self.1.extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let restored = std::cell::Cell::new(false);
        let mut err = Err(&restored, Vec::new());
        let failure = Result::Err(("read", io::Error::other("boom")));
        assert_eq!(finish(failure, || restored.set(true), &mut err), 1);
        assert_eq!(err.1, b"termtop: read: boom\n");
    }
}
