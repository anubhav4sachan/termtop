//! The non-interactive modes of the real binary: `--json`, `--once`, `--version`, bad flags.

mod common;
use common::KillOnDrop;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn termtop() -> Command {
    let mut c = Command::new(bin());
    // no termux tools on a dev machine or CI: those fields are null, which is also the point
    c.stdin(Stdio::null());
    c
}

#[test]
fn json_stdout_contains_no_escape_bytes() {
    let o = termtop()
        .args(["--json", "--name", "ho\x1b[2Jst"])
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(!o.stdout.contains(&0x1b), "ESC in stdout");
    let s = String::from_utf8(o.stdout).unwrap();
    assert!(s.starts_with("{\"time\":") && s.ends_with("}\n"), "{s}");
    assert_eq!(s.matches('\n').count(), 1, "exactly one line");
    assert!(s.contains("\"host\":\"ho[2Jst\""), "{s}");
    assert!(s.contains("\"cpu\":{\"method\":"), "{s}");
    for secret in ["cmdline", "ssid", "bssid"] {
        assert!(!s.contains(secret), "{secret} leaked");
    }
    assert_eq!(o.stderr, b"");
}

#[test]
fn json_to_closed_pipe_exits_quietly() {
    let mut child = KillOnDrop(
        termtop()
            .arg("--json")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    drop(child.stdout.take()); // the reader hangs up before the snapshot is ready
    let t = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(t.elapsed() < Duration::from_secs(15), "did not exit");
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!(status.code(), Some(0), "{err}");
    assert_eq!(err, "", "a closed pipe is not an error");
}

#[test]
fn once_prints_the_five_lines_fast() {
    let t = Instant::now();
    let o = termtop()
        .args(["--once", "--name", "motonas", "--disk", "/"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0));
    assert!(
        t.elapsed() < Duration::from_secs(3),
        "the login path must be quick: {:?}",
        t.elapsed()
    );
    let s = String::from_utf8(o.stdout).unwrap();
    assert!(
        s.starts_with("\n--- motonas Status ---\n") && s.ends_with("\n\n"),
        "{s:?}"
    );
    for label in [
        "Power   : ",
        "CPU Load: ",
        "Memory  : ",
        "Storage : ",
        "Uptime  : ",
    ] {
        assert_eq!(
            s.lines().filter(|l| l.starts_with(label)).count(),
            1,
            "{label}\n{s}"
        );
    }
    assert!(!s.contains('\x1b'));
}

#[test]
fn version_help_and_bad_flags() {
    let v = termtop().arg("--version").output().unwrap();
    assert_eq!(v.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&v.stdout),
        format!("termtop {}\n", env!("CARGO_PKG_VERSION"))
    );

    let h = termtop().arg("--help").output().unwrap();
    let help = String::from_utf8_lossy(&h.stdout);
    assert!(h.status.success() && help.contains("--once") && !help.contains("selftest"));

    for bad in [
        &["--bogus"][..],
        &["--interval", "0"],
        &["--once", "--json"],
        &["--wifi-details"],
        &["--ping", "example.com:80"],
    ] {
        let o = termtop().args(bad).output().unwrap();
        assert_eq!(o.status.code(), Some(1), "{bad:?}");
        assert!(
            o.stdout.is_empty() && !o.stderr.is_empty(),
            "{bad:?}: usage errors go to stderr"
        );
    }
}

#[test]
fn the_interactive_ui_refuses_without_a_terminal() {
    let o = termtop().output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("terminal"),
        "{:?}",
        o.stderr
    );
    assert!(o.stdout.is_empty(), "nothing is drawn to a pipe");
}

/// The binary under test; `TERMTOP_TEST_BIN` points a cross-compiled test at a copy elsewhere.
fn bin() -> String {
    std::env::var("TERMTOP_TEST_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_termtop").into())
}
