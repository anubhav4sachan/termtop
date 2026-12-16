//! The single place stdout is written. `print!` panics on EPIPE; this does not.

use std::io::{self, Write};
use std::sync::Mutex;

#[derive(Debug)]
pub enum WriteError {
    /// The reader went away (closed pipe, hung-up SSH): stop quietly.
    Closed,
    Io(io::Error),
}

/// Serialises stdout writes. Held only around `write_all` + `flush`, never across formatting.
static STDOUT: Mutex<()> = Mutex::new(());

fn is_closed(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
    ) || e.raw_os_error() == Some(libc::EIO) // the pty went away
}

/// Writes all of `b` and flushes. A reader that went away is `Closed` (exit quietly, status 0);
/// any other error is returned for the caller to report.
pub fn write_all(w: &mut impl Write, b: &[u8]) -> Result<(), WriteError> {
    let _g = STDOUT.lock().unwrap_or_else(|e| e.into_inner());
    w.write_all(b).and_then(|()| w.flush()).map_err(|e| {
        if is_closed(&e) {
            WriteError::Closed
        } else {
            WriteError::Io(e)
        }
    })
}

/// Runs `f` (the panic hook's terminal restore) without ever waiting for the stdout lock:
/// if another thread holds it, `f` runs anyway, because the process exits right after.
pub fn with_stdout_try_lock<R>(f: impl FnOnce() -> R) -> R {
    let _g = STDOUT.try_lock();
    f()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    struct Fail(io::Error);
    impl Write for Fail {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from_raw_os_error(
                self.0.raw_os_error().unwrap_or(0),
            ))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn broken_pipe_is_closed_not_panic() {
        let (rd, mut wr) = std::io::pipe().unwrap();
        drop(rd);
        assert!(matches!(
            write_all(&mut wr, b"hello"),
            Err(WriteError::Closed)
        ));
    }

    #[test]
    fn eio_and_connection_reset_are_closed_too() {
        let eio = Fail(io::Error::from_raw_os_error(libc::EIO));
        assert!(matches!(
            write_all(&mut { eio }, b"x"),
            Err(WriteError::Closed)
        ));
        let reset = Fail(io::Error::from_raw_os_error(libc::ECONNRESET));
        assert!(matches!(
            write_all(&mut { reset }, b"x"),
            Err(WriteError::Closed)
        ));
    }

    #[test]
    fn other_errors_propagate() {
        let enospc = Fail(io::Error::from_raw_os_error(libc::ENOSPC));
        match write_all(&mut { enospc }, b"x") {
            Err(WriteError::Io(e)) => assert_eq!(e.raw_os_error(), Some(libc::ENOSPC)),
            other => panic!("expected Io(ENOSPC), got {other:?}"),
        }
    }

    #[test]
    fn write_all_writes_and_flushes() {
        let mut v = Vec::new();
        write_all(&mut v, b"abc").unwrap();
        assert_eq!(v, b"abc");
    }

    #[test]
    fn restore_does_not_deadlock_when_stdout_lock_held() {
        // Another thread sits inside write_all (so it holds the stdout lock).
        struct Blocker(mpsc::Sender<()>, mpsc::Receiver<()>);
        impl Write for Blocker {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0.send(()).unwrap();
                let _ = self.1.recv_timeout(Duration::from_secs(5));
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (in_tx, in_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel();
        let holder = std::thread::spawn(move || {
            write_all(&mut Blocker(in_tx, go_rx), b"x").unwrap();
        });
        in_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("holder is inside write_all");
        let t = Instant::now();
        assert!(with_stdout_try_lock(|| true));
        assert!(
            t.elapsed() < Duration::from_millis(200),
            "took {:?}",
            t.elapsed()
        );
        go_tx.send(()).unwrap();
        holder.join().unwrap();
    }
}
