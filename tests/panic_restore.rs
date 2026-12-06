//! A panic must restore the terminal exactly once and exit 2, whatever thread it is on.
//! Test-only `unsafe` (openpty/termios on a scratch pty); production unsafe stays in the listed files.
#![allow(unsafe_code)]

use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Command, Stdio};

const RESTORE_SEQ: &[u8] = b"\x1b[?25h\x1b[?1049l\x1b[0m";

fn openpty() -> (OwnedFd, OwnedFd) {
    let (mut m, mut s) = (0, 0);
    // SAFETY: openpty fills two descriptors we immediately own.
    let r = unsafe {
        libc::openpty(
            &mut m,
            &mut s,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(r, 0);
    unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) }
}

fn count(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len()).filter(|w| *w == needle).count()
}

fn lflag(fd: &OwnedFd) -> libc::tcflag_t {
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(fd.as_raw_fd(), &mut t) }, 0);
    t.c_lflag
}

#[test]
fn panic_in_tui_restores_once() {
    restores_once_under_pty("--selftest-panic");
}

#[test]
fn panic_on_a_background_thread_restores_the_pty_once() {
    restores_once_under_pty("--selftest-panic-thread");
}

fn restores_once_under_pty(flag: &str) {
    let (master, slave) = openpty();
    let cooked = lflag(&master);
    let mut child = Command::new(env!("CARGO_BIN_EXE_termtop"))
        .arg(flag)
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(slave);
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    let status = child.wait().unwrap();
    let mut out = Vec::new();
    let mut f = std::fs::File::from(master.try_clone().unwrap());
    let mut buf = [0u8; 4096];
    while let Ok(n) = f.read(&mut buf) {
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    assert_eq!(status.code(), Some(2));
    assert!(
        out.starts_with(b"\x1b[?1049h"),
        "child entered the alt screen: {out:?}"
    );
    assert_eq!(count(&out, RESTORE_SEQ), 1, "{out:?}");
    assert!(out.ends_with(RESTORE_SEQ), "{out:?}");
    assert!(err.contains("selftest panic"), "{err}");
    assert_eq!(lflag(&master), cooked, "termios restored");
}

#[test]
fn panic_in_json_mode_writes_nothing_to_stdout() {
    let o = Command::new(env!("CARGO_BIN_EXE_termtop"))
        .args(["--json", "--selftest-panic"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(o.stdout.is_empty(), "{:?}", o.stdout);
    assert!(!o.stderr.is_empty());
}

#[test]
fn panic_on_a_background_thread_also_exits_2() {
    let o = Command::new(env!("CARGO_BIN_EXE_termtop"))
        .args(["--json", "--selftest-panic-thread"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(o.stdout.is_empty());
}
