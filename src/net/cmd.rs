//! Runs a fixed command with a deadline and a bounded stdout. Never a shell, never input-built.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Longest stdout we keep (global rule: every read is bounded).
pub const MAX_OUTPUT: usize = 64 * 1024;

/// Runs `argv` (program then arguments, no shell). Returns its stdout, at most 64 KiB, if it
/// exits 0 within `timeout`. `None` if the program is missing, fails, or is killed at the
/// deadline. Output past the cap kills the command and keeps what was read (its exit status is
/// then unknown; every caller expects a few KiB at most).
pub fn run_cmd(argv: &[&str], timeout: Duration) -> Option<Vec<u8>> {
    let (prog, args) = argv.split_first()?;
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    // A reader thread, so a command that fills the pipe or never closes it cannot hang us.
    let reader = std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(move || {
            let mut buf = Vec::new();
            let _ = (&mut stdout).take(MAX_OUTPUT as u64).read_to_end(&mut buf);
            let capped = buf.len() == MAX_OUTPUT;
            let _ = tx.send((buf, capped)); // dropping `stdout` here also closes the pipe
        });
    if reader.is_err() {
        reap(&mut child);
        return None;
    }
    let deadline = Instant::now() + timeout;
    let mut got: Option<(Vec<u8>, bool)> = None;
    loop {
        if got.is_none() {
            got = rx.try_recv().ok();
        }
        if matches!(got, Some((_, true))) {
            reap(&mut child);
            return got.map(|(b, _)| b);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if got.is_none() {
                    got = rx.recv_timeout(Duration::from_millis(200)).ok();
                }
                return match got {
                    Some((b, true)) => Some(b),
                    Some((b, false)) if status.success() => Some(b),
                    _ => None,
                };
            }
            Ok(None) if Instant::now() < deadline => {}
            _ => {
                reap(&mut child);
                return None;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn missing_binary_is_none() {
        assert!(run_cmd(&["/nonexistent/termtop-nope"], Duration::from_secs(1)).is_none());
        assert!(run_cmd(&[], Duration::from_secs(1)).is_none());
    }

    #[test]
    fn captures_stdout_and_ignores_stderr() {
        let out = run_cmd(
            &["sh", "-c", "echo hi; echo noise >&2"],
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(out, b"hi\n");
    }

    #[test]
    fn times_out_and_kills() {
        let t = Instant::now();
        assert!(run_cmd(&["sleep", "30"], Duration::from_millis(200)).is_none());
        assert!(
            t.elapsed() < Duration::from_secs(1),
            "took {:?}",
            t.elapsed()
        );
    }

    #[test]
    fn output_capped_at_64k() {
        let t = Instant::now();
        let out = run_cmd(
            &["head", "-c", "300000", "/dev/zero"],
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(out.len(), MAX_OUTPUT);
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn endless_output_is_cut_off_and_the_command_killed() {
        let t = Instant::now();
        let out = run_cmd(&["yes"], Duration::from_secs(10)).unwrap();
        assert_eq!(out.len(), MAX_OUTPUT);
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

    #[test]
    fn nonzero_exit_is_none() {
        assert!(run_cmd(
            &["sh", "-c", "echo partial; exit 3"],
            Duration::from_secs(5)
        )
        .is_none());
    }

    #[test]
    fn arguments_are_not_shell_interpreted() {
        let out = run_cmd(&["echo", "$(id) ; `id` | x"], Duration::from_secs(5)).unwrap();
        assert_eq!(out, b"$(id) ; `id` | x\n");
    }
}
