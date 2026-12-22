//! The real binary under a pty: quitting, signals, closed stdout, resize, pause and resume.
//! Test-only `unsafe` (ioctl/kill on a scratch pty); production unsafe stays in the listed files.
#![allow(unsafe_code)]

mod common;
use common::{count, lflag, openpty, KillOnDrop, RESTORE_SEQ};
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// A termtop child on a pty; killed on drop so a failing test leaks nothing.
struct Tui {
    child: Child,
    master: OwnedFd,
    out: Arc<Mutex<Vec<u8>>>,
    cooked: libc::tcflag_t,
}

impl Drop for Tui {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn set_winsize(fd: &OwnedFd, cols: u16, rows: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ reads one winsize.
    assert_eq!(
        unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) },
        0
    );
}

impl Tui {
    fn start(args: &[&str], envs: &[(&str, &str)]) -> Tui {
        let (master, slave) = openpty();
        set_winsize(&master, 80, 24);
        let cooked = lflag(&master);
        let mut cmd = Command::new(bin());
        cmd.args(args)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::piped());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let child = cmd.spawn().unwrap();
        drop(slave);
        Tui::attach(child, master, cooked)
    }

    /// Collects what an already spawned child writes to the pty.
    fn attach(child: Child, master: OwnedFd, cooked: libc::tcflag_t) -> Tui {
        let out = Arc::new(Mutex::new(Vec::new()));
        let (sink, mut m) = (
            out.clone(),
            std::fs::File::from(master.try_clone().unwrap()),
        );
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            while let Ok(n @ 1..) = m.read(&mut b) {
                sink.lock().unwrap().extend_from_slice(&b[..n]);
            }
        });
        Tui {
            child,
            master,
            out,
            cooked,
        }
    }

    fn send(&self, b: &[u8]) {
        let r = unsafe { libc::write(self.master.as_raw_fd(), b.as_ptr().cast(), b.len()) };
        assert_eq!(r, b.len() as isize);
    }

    fn signal(&self, sig: i32) {
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, sig) }, 0);
    }

    fn screen(&self) -> Vec<u8> {
        self.out.lock().unwrap().clone()
    }

    fn headers(&self) -> Vec<Hdr> {
        headers(&self.screen())
    }

    fn wait_for(&self, what: &str, pred: impl Fn(&Tui) -> bool) {
        let t = Instant::now();
        while !pred(self) {
            assert!(
                t.elapsed() < Duration::from_secs(8),
                "timed out waiting for {what}: {:?}",
                String::from_utf8_lossy(&self.screen())
            );
            sleep(Duration::from_millis(20));
        }
    }

    /// Exit status and stderr; fails if the child does not exit.
    fn exit(&mut self) -> (Option<i32>, String) {
        let t = Instant::now();
        let status = loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                break s;
            }
            assert!(t.elapsed() < Duration::from_secs(8), "child did not exit");
            sleep(Duration::from_millis(20));
        };
        let mut err = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        // let the reader thread drain what the child wrote before it exited
        sleep(Duration::from_millis(100));
        (status.code(), err)
    }

    fn assert_restored(&self) {
        let out = self.screen();
        assert_eq!(count(&out, RESTORE_SEQ), 1, "{out:?}");
        assert!(out.ends_with(RESTORE_SEQ), "{out:?}");
        assert_eq!(lflag(&self.master), self.cooked, "termios restored");
    }
}

/// What the placeholder frame's first line reports.
#[derive(Debug, Clone, PartialEq)]
struct Hdr {
    size: String,
    tick: u64,
    cpu: u64,
    paused: bool,
}

fn headers(buf: &[u8]) -> Vec<Hdr> {
    let s = String::from_utf8_lossy(buf);
    s.split("termtop ")
        .skip(1)
        .filter_map(|rest| {
            let mut t = rest.split_whitespace();
            let size = t
                .next()
                .filter(|s| s.contains('x') && s.as_bytes()[0].is_ascii_digit())?;
            let mut num = |key: &str| -> Option<u64> {
                let v = t.next()?.strip_prefix(key)?.strip_prefix('=')?;
                v.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .ok()
            };
            let tick = num("tick")?;
            let _procs = num("procs")?;
            let cpu = num("cpu")?;
            let paused = num("paused")? == 1;
            Some(Hdr {
                size: size.into(),
                tick,
                cpu,
                paused,
            })
        })
        .collect()
}

fn last(t: &Tui) -> Option<Hdr> {
    t.headers().pop()
}

#[test]
fn q_exits_and_restores_terminal() {
    let mut t = Tui::start(&["--selftest-status", "--interval", "100ms"], &[]);
    t.wait_for("first frame", |t| last(t).is_some_and(|h| h.tick >= 1));
    assert!(t.screen().starts_with(b"\x1b[?1049h"));
    t.send(b"q");
    let (code, err) = t.exit();
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(err, "");
    t.assert_restored();
}

#[test]
fn hangup_interrupt_and_terminate_exit_quietly_and_restore() {
    for sig in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM, libc::SIGQUIT] {
        let mut t = Tui::start(&["--selftest-status", "--interval", "100ms"], &[]);
        t.wait_for("first frame", |t| last(t).is_some());
        t.signal(sig);
        let (code, err) = t.exit();
        assert_eq!(code, Some(128 + sig), "signal {sig}: {err}");
        assert_eq!(err, "", "signal {sig} is not an error");
        t.assert_restored();
    }
}

#[test]
fn closed_stdout_exits_without_panic_text() {
    let (master, slave) = openpty();
    let mut child = KillOnDrop(
        Command::new(bin())
            .args(["--interval", "100ms"])
            .stdin(Stdio::from(slave))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // read the first frame, then hang up on the reader like a dropped `| head`
    let mut so = child.stdout.take().unwrap();
    let mut first = [0u8; 64];
    assert!(so.read(&mut first).unwrap() > 0);
    drop(so);
    let t = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            t.elapsed() < Duration::from_secs(8),
            "child kept running after stdout closed"
        );
        sleep(Duration::from_millis(20));
    };
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!(status.code(), Some(0), "{err}");
    assert!(
        !err.contains("panic") && !err.contains("internal error") && !err.contains("Broken pipe"),
        "{err}"
    );
    drop(master);
}

#[test]
fn a_hung_up_terminal_exits_quietly() {
    let (master, slave) = openpty();
    let mut child = KillOnDrop(
        Command::new(bin())
            .args(["--interval", "100ms"])
            .stdin(Stdio::from(slave))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    sleep(Duration::from_millis(300));
    drop(master); // the SSH session died: the child's next read fails with EIO
    let t = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            t.elapsed() < Duration::from_secs(8),
            "child outlived its terminal"
        );
        sleep(Duration::from_millis(20));
    };
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!((status.code(), err.as_str()), (Some(0), ""));
}

#[test]
fn resize_triggers_redraw() {
    // a long interval: only the resize can cause the second frame
    let t = Tui::start(&["--selftest-status", "--interval", "60s"], &[]);
    t.wait_for("first frame", |t| last(t).is_some());
    assert_eq!(last(&t).unwrap().size, "80x24");
    let before = t.screen().len();
    set_winsize(&t.master, 100, 30);
    t.signal(libc::SIGWINCH);
    t.wait_for("redraw at the new size", |t| {
        last(t).is_some_and(|h| h.size == "100x30")
    });
    assert_eq!(
        count(&t.screen()[before..], b"\x1b[2J"),
        1,
        "a resize wipes the old frame exactly once"
    );
}

#[test]
fn pause_stops_sampling_but_keeps_input() {
    let mut t = Tui::start(&["--selftest-status", "--interval", "100ms"], &[]);
    t.wait_for("a few ticks", |t| last(t).is_some_and(|h| h.tick >= 3));
    t.send(b" ");
    t.wait_for("paused frame", |t| last(t).is_some_and(|h| h.paused));
    let frozen = last(&t).unwrap().tick;
    sleep(Duration::from_millis(600));
    assert_eq!(last(&t).unwrap().tick, frozen, "no sampling while paused");
    // typing still works, including a lone Esc after its timeout
    t.send(b"/x");
    t.wait_for("filter prompt", |t| {
        String::from_utf8_lossy(&t.screen()).contains("filter: x_")
    });
    t.send(b"\x1b");
    t.wait_for("filter cleared", |t| {
        let screen = String::from_utf8_lossy(&t.screen()).into_owned();
        screen
            .rsplit("filter: x_")
            .next()
            .is_some_and(|tail| tail.contains("q quit"))
    });
    assert_eq!(last(&t).unwrap().tick, frozen, "still paused");
    t.send(b"q");
    assert_eq!(t.exit().0, Some(0));
}

#[test]
fn resume_resets_cpu_baseline_and_kicks_sensors() {
    // a fake battery tool that counts its runs; the sensor interval is far longer than the test
    // removed again when the test ends, also when it panics
    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = std::env::temp_dir().join(format!("termtop-pty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir); // a stale run with the same pid must not leak in
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = Dir(dir.clone());
    let runs: PathBuf = dir.join("runs");
    let tool = dir.join("termux-battery-status");
    std::fs::write(&tool, format!("#!/bin/sh\necho x >> {}\n", runs.display())).unwrap();
    std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin", dir.display());
    let n_runs = || std::fs::read_to_string(&runs).map_or(0, |s| s.lines().count());

    let mut t = Tui::start(
        &[
            "--selftest-status",
            "--interval",
            "100ms",
            "--sensor-interval",
            "300s",
        ],
        &[("PATH", &path)],
    );
    t.wait_for("rates after two samples", |t| {
        last(t).is_some_and(|h| h.cpu > 0)
    });
    let t0 = Instant::now();
    while n_runs() < 1 {
        assert!(t0.elapsed() < Duration::from_secs(8), "sensor never ran");
        sleep(Duration::from_millis(20));
    }
    t.send(b" ");
    t.wait_for("paused frame", |t| last(t).is_some_and(|h| h.paused));
    let (before, frozen) = (n_runs(), last(&t).unwrap().tick);
    sleep(Duration::from_millis(300));
    assert_eq!(n_runs(), before, "no sensor polls while paused");
    let seen = t.headers().len();
    t.send(b" ");
    // the first frame after resuming has a fresh baseline: no rates
    t.wait_for("resumed frame", |t| {
        t.headers().iter().skip(seen).any(|h| !h.paused)
    });
    let first = t
        .headers()
        .into_iter()
        .skip(seen)
        .find(|h| !h.paused)
        .unwrap();
    assert_eq!(
        first.tick,
        frozen + 1,
        "one sample on resume, not two: {first:?}"
    );
    assert_eq!(
        first.cpu, 0,
        "resume must start a new cpu baseline: {first:?}"
    );
    t.wait_for("rates back", |t| {
        last(t).is_some_and(|h| !h.paused && h.cpu > 0)
    });
    // and the sensors were kicked at once, not after the 300 s interval
    let t1 = Instant::now();
    while n_runs() <= before {
        assert!(
            t1.elapsed() < Duration::from_secs(3),
            "no sensor poll after resume"
        );
        sleep(Duration::from_millis(20));
    }
    t.send(b"q");
    assert_eq!(t.exit().0, Some(0));
}

/// The binary under test; `TERMTOP_TEST_BIN` points a cross-compiled test at a copy elsewhere.
fn bin() -> String {
    std::env::var("TERMTOP_TEST_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_termtop").into())
}

/// A hung sensor command must not outlive the TUI: it runs outside the terminal's process
/// group, so nothing else would stop it.
#[test]
fn quitting_kills_a_hung_sensor_command() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("termtop-hung-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pidfile = dir.join("pid");
    let script = dir.join("termux-battery-status");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nwait\n",
            pidfile.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
    let mut t = Tui::start(&["--selftest-status"], &[("PATH", &path)]);
    let mut pid = String::new();
    let start = Instant::now();
    while pid.trim().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(8), "sensor never ran");
        sleep(Duration::from_millis(20));
        pid = std::fs::read_to_string(&pidfile).unwrap_or_default();
    }
    t.send(b"q");
    assert_eq!(t.exit().0, Some(0));
    let stat = format!("/proc/{}/stat", pid.trim());
    let gone = || std::fs::read_to_string(&stat).map_or(true, |s| s.contains(") Z "));
    let start = Instant::now();
    while !gone() && start.elapsed() < Duration::from_secs(2) {
        sleep(Duration::from_millis(20));
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(gone(), "sleep {} outlived termtop", pid.trim());
}

/// Ctrl-Z (SIGTSTP) hands the shell a normal terminal; `fg` (SIGCONT) brings the screen back.
#[test]
fn suspend_restores_the_terminal_and_resume_takes_it_back() {
    use std::os::unix::process::CommandExt;
    let (master, slave) = openpty();
    set_winsize(&master, 80, 24);
    let cooked = lflag(&master);
    // its own group under a parent in the same session: not orphaned, so the kernel stops it
    let child = Command::new(bin())
        .args(["--selftest-status", "--interval", "100ms"])
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    drop(slave);
    let mut t = Tui::attach(child, master, cooked);
    t.wait_for("first frame", |t| last(t).is_some());
    let pid = t.child.id() as i32;
    t.signal(libc::SIGTSTP);
    let start = Instant::now();
    let mut status = 0;
    // SAFETY: waitpid writes one int; WNOHANG so a child that never stops cannot hang us.
    while unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED | libc::WNOHANG) } == 0 {
        assert!(start.elapsed() < Duration::from_secs(8), "never stopped");
        sleep(Duration::from_millis(20));
    }
    assert!(libc::WIFSTOPPED(status), "{status:#x}");
    sleep(Duration::from_millis(100));
    t.assert_restored();
    let before = t.screen().len();
    t.signal(libc::SIGCONT);
    t.wait_for("the screen to come back", |t| {
        let new = t.screen()[before..].to_vec();
        count(&new, b"\x1b[?1049h") >= 1 && !headers(&new).is_empty()
    });
    assert_ne!(lflag(&t.master), cooked, "raw again");
    t.send(b"q");
    assert_eq!(t.exit().0, Some(0));
}

/// SECURITY.md: writes no files, opens no listening sockets.
#[test]
fn a_running_tui_writes_no_file_and_listens_on_nothing() {
    let dir = std::env::temp_dir().join(format!("termtop-quiet-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let home = dir.to_str().unwrap();
    let mut t = Tui::start(
        &["--selftest-status", "--interval", "100ms"],
        &[
            ("HOME", home),
            ("TMPDIR", home),
            ("XDG_CONFIG_HOME", home),
            ("XDG_CACHE_HOME", home),
        ],
    );
    t.wait_for("a few frames", |t| last(t).is_some_and(|h| h.tick >= 5));
    let proc_dir = format!("/proc/{}", t.child.id());
    let mut sockets = Vec::new();
    for fd in std::fs::read_dir(format!("{proc_dir}/fd"))
        .unwrap()
        .flatten()
    {
        let Ok(target) = std::fs::read_link(fd.path()) else {
            continue; // closed since it was listed
        };
        let target = target.to_string_lossy().into_owned();
        if let Some(inode) = target.strip_prefix("socket:[") {
            sockets.push(inode.trim_end_matches(']').to_string());
        } else if target.starts_with('/') && !target.starts_with("/dev/") {
            let info = format!("{proc_dir}/fdinfo/{}", fd.file_name().to_string_lossy());
            let flags = std::fs::read_to_string(info).unwrap_or_default();
            let writable = flags
                .lines()
                .find_map(|l| l.strip_prefix("flags:"))
                .and_then(|v| u32::from_str_radix(v.trim(), 8).ok())
                .is_some_and(|f| f & 3 != 0);
            assert!(!writable, "open for writing: {target}");
        }
    }
    // Android hides /proc/net from apps: nothing to check there
    for table in ["tcp", "tcp6"] {
        let text = std::fs::read_to_string(format!("/proc/net/{table}")).unwrap_or_default();
        for row in text.lines().skip(1) {
            let col: Vec<&str> = row.split_whitespace().collect();
            let listening = col.get(3) == Some(&"0A");
            let ours = col.get(9).is_some_and(|i| sockets.iter().any(|s| s == i));
            assert!(!(listening && ours), "listening: {row}");
        }
    }
    t.send(b"q");
    assert_eq!(t.exit().0, Some(0));
    let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(left.is_empty(), "{left:?}");
}
