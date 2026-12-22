//! Runs a fixed command with a deadline and a bounded stdout. Never a shell, never input-built.

use crate::sys::kill_group;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

/// Longest stdout we keep (global rule: every read is bounded).
pub const MAX_OUTPUT: usize = 64 * 1024;

/// Process groups of the commands running right now, for [`kill_running`].
static RUNNING: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Kills every command still running. Each one has its own process group, so a hang-up of the
/// terminal no longer reaches it: call this on the way out.
pub fn kill_running() {
    for &pgid in RUNNING.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        kill_group(pgid);
    }
}

/// Keeps a command's group in [`RUNNING`] until it is dropped.
struct Running(u32);

impl Running {
    fn new(pgid: u32) -> Running {
        RUNNING.lock().unwrap_or_else(|e| e.into_inner()).push(pgid);
        Running(pgid)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|&p| p != self.0);
    }
}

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
        // its own group: a wrapper script's children are killed with it
        .process_group(0)
        .spawn()
        .ok()?;
    let _running = Running::new(child.id());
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
                if got.is_none() {
                    kill_group(child.id()); // something it started still holds the pipe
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
    kill_group(child.id()); // the leader is not reaped yet, so the id is still ours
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

    /// Runs `script` in `sh` after it has started a long `sleep` and written that pid to a
    /// file; returns what `run_cmd` returned and the pid of the sleep.
    fn run_with_grandchild(name: &str, tail: &str) -> (Option<Vec<u8>>, u32) {
        let f = std::env::temp_dir().join(format!("termtop-cmd-{}-{name}", std::process::id()));
        let script = format!("sleep 30 & echo $! > '{}'; {tail}", f.display());
        let out = run_cmd(&["sh", "-c", &script], Duration::from_millis(400));
        let pid = std::fs::read_to_string(&f).unwrap().trim().parse().unwrap();
        let _ = std::fs::remove_file(&f);
        (out, pid)
    }

    /// Gone, or a zombie waiting for init: either way it holds nothing.
    fn dies(pid: u32) -> bool {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(2) {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(s) if !s.contains(") Z ") => std::thread::sleep(Duration::from_millis(10)),
                _ => return true,
            }
        }
        false
    }

    #[test]
    fn a_timeout_kills_the_grandchild_too_not_only_the_wrapper() {
        // termux-battery-status is a shell script that runs `termux-api` without exec
        let (out, pid) = run_with_grandchild("timeout", "wait");
        assert!(out.is_none());
        assert!(dies(pid), "pid {pid} outlived the deadline");
    }

    #[test]
    fn a_wrapper_that_exits_but_leaves_the_pipe_open_has_its_group_killed() {
        let (out, pid) = run_with_grandchild("leftover", "true");
        assert!(out.is_none());
        assert!(dies(pid), "pid {pid} still holds the pipe");
    }
}
