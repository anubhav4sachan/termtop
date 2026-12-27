//! A panic must restore the terminal exactly once and exit 2, whatever thread it is on.
//! Test-only `unsafe` (openpty/termios on a scratch pty); production unsafe stays in the listed files.
#![allow(unsafe_code)]

mod common;
use common::{count, lflag, openpty, RESTORE_SEQ};
use std::io::Read;
use std::process::{Command, Stdio};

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
    let mut child = Command::new(bin())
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
    let o = Command::new(bin())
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
    let o = Command::new(bin())
        .args(["--json", "--selftest-panic-thread"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(o.stdout.is_empty());
}

/// The binary under test; `TERMTOP_TEST_BIN` points a cross-compiled test at a copy elsewhere.
fn bin() -> String {
    std::env::var("TERMTOP_TEST_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_termtop").into())
}
