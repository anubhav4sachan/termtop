//! The dedicated GPU sampling thread and the `/proc/<pid>/fd` scan for GPU clients.

use super::{Gpu, GpuInfo, GpuSample};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const MALI_NODE: &str = "/dev/mali0";
const MAX_PIDS_SCANNED: usize = 8192;
const MAX_FDS_PER_PID: usize = 2048;

struct Ctl {
    visible: bool,
    stop: bool,
}

struct Shared {
    ctl: Mutex<Ctl>,
    wake: Condvar,
    latest: Mutex<Option<GpuSample>>,
    error: Mutex<Option<String>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Owner of the sampler thread. Dropping it stops the thread.
pub struct GpuHandle {
    shared: Arc<Shared>,
    join: Option<JoinHandle<()>>,
    info: GpuInfo,
}

/// Longest sleep between samples. The 32-bit `GPU_ACTIVE` counter wraps at about 4.3 s and
/// `derive` rejects intervals over 4 s, so a slow UI `--interval` must not slow the GPU thread.
const MAX_INTERVAL: Duration = Duration::from_secs(2);

/// Starts the thread. It owns `gpu`, never touches the UI or sensors threads, and samples
/// every `interval` while visible (the default). Errors disable sampling and are reported
/// by [`GpuHandle::error`].
pub fn spawn_sampler(gpu: Gpu, interval: Duration) -> GpuHandle {
    let shared = Arc::new(Shared {
        ctl: Mutex::new(Ctl {
            visible: true,
            stop: false,
        }),
        wake: Condvar::new(),
        latest: Mutex::new(None),
        error: Mutex::new(None),
    });
    let info = gpu.info().clone();
    let s = Arc::clone(&shared);
    let join = std::thread::Builder::new()
        .name("gpu".into())
        .stack_size(128 * 1024)
        .spawn(move || run(gpu, &s, interval.min(MAX_INTERVAL)))
        .ok();
    GpuHandle { shared, join, info }
}

fn run(mut gpu: Gpu, s: &Shared, interval: Duration) {
    let mut running = false;
    loop {
        let (visible, stop) = {
            let c = lock(&s.ctl);
            (c.visible, c.stop)
        };
        if stop {
            break;
        }
        if visible && lock(&s.error).is_none() {
            if !running {
                match gpu.start_counters() {
                    Ok(()) => running = true,
                    Err(e) => *lock(&s.error) = Some(e.to_string()),
                }
            }
            if running {
                match gpu.sample() {
                    Ok(sample) => *lock(&s.latest) = Some(sample),
                    Err(e) => {
                        *lock(&s.error) = Some(e.to_string());
                        gpu.stop_counters();
                        running = false;
                        *lock(&s.latest) = None;
                    }
                }
            }
        } else {
            // hidden (or failed): release the reader so no stale delta survives a re-show
            if running {
                gpu.stop_counters();
                running = false;
            }
            *lock(&s.latest) = None;
        }
        if wait_for_change(s, interval, visible) {
            break;
        }
    }
    gpu.stop_counters();
}

/// Sleeps up to `interval`, or less if `stop` or `visible` changes from `was_visible` (a change
/// made while a sample was in flight must not be slept through). `true` means stop.
fn wait_for_change(s: &Shared, interval: Duration, was_visible: bool) -> bool {
    let (c, _) = s
        .wake
        .wait_timeout_while(lock(&s.ctl), interval, |c| {
            !c.stop && c.visible == was_visible
        })
        .unwrap_or_else(|e| e.into_inner());
    c.stop
}

impl GpuHandle {
    pub fn info(&self) -> &GpuInfo {
        &self.info
    }

    pub fn latest(&self) -> Option<GpuSample> {
        lock(&self.shared.latest).clone()
    }

    /// Why sampling stopped, if it did.
    pub fn error(&self) -> Option<String> {
        lock(&self.shared.error).clone()
    }

    /// While hidden the thread releases the reader entirely.
    pub fn visible(&self, v: bool) {
        lock(&self.shared.ctl).visible = v;
        self.shared.wake.notify_all();
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        lock(&self.shared.ctl).stop = true;
        self.shared.wake.notify_all();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for GpuHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Which of `pids` (the process list we already have: own-UID only) hold the GPU node open, from
/// `<root>/<pid>/fd/*` links only (`maps` can be huge and is never read). Listing `/proc` itself
/// would make the kernel walk every process on the system, 6 ms on a sleeping core. Sorted.
pub fn gpu_pids(root: &Path, pids: impl IntoIterator<Item = u32>) -> Vec<u32> {
    let mut found: Vec<u32> = pids
        .into_iter()
        .take(MAX_PIDS_SCANNED)
        .filter(|pid| {
            let Ok(fds) = std::fs::read_dir(root.join(pid.to_string()).join("fd")) else {
                return false;
            };
            fds.flatten()
                .take(MAX_FDS_PER_PID)
                .any(|f| std::fs::read_link(f.path()).is_ok_and(|t| t == Path::new(MALI_NODE)))
        })
        .collect();
    found.sort_unstable();
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::mock::{calls, Mock};
    use crate::gpu::{open_at, GpuOpen};
    use std::time::{Duration, Instant};

    fn gpu(m: Mock) -> (Gpu, crate::gpu::mock::Log) {
        let log = m.log.clone();
        let GpuOpen::Ready(g) = open_at(Box::new(m), "/dev/mali0") else {
            panic!()
        };
        (g, log)
    }

    fn wait_for<T>(mut f: impl FnMut() -> Option<T>, within: Duration) -> Option<T> {
        let t = Instant::now();
        while t.elapsed() < within {
            if let Some(v) = f() {
                return Some(v);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn sampler_thread_publishes_latest_samples() {
        let (g, _l) = gpu(Mock::new());
        let h = spawn_sampler(g, Duration::from_millis(20));
        let first = wait_for(|| h.latest(), Duration::from_secs(2)).expect("a sample");
        let next = wait_for(
            || h.latest().filter(|s| s.ts_ns > first.ts_ns),
            Duration::from_secs(2),
        );
        assert!(next.is_some(), "samples keep coming");
        assert_eq!(h.info().name, "Mali-G57");
        h.stop();
    }

    #[test]
    fn long_ui_interval_is_clamped_so_utilisation_stays_valid() {
        // `--interval 10s` must not push every GPU interval past derive()'s 4 s wrap guard.
        let (g, _l) = gpu(Mock::new());
        let h = spawn_sampler(g, Duration::from_secs(10));
        let util = wait_for(
            || h.latest().filter(|s| s.util_pct.is_some()),
            Duration::from_millis(3500),
        );
        assert!(
            util.is_some(),
            "no valid utilisation within 3.5 s of a 10 s interval"
        );
        h.stop();
    }

    #[test]
    fn sampler_thread_not_blocked_by_slow_sensor() {
        let (g, _l) = gpu(Mock::new());
        let h = spawn_sampler(g, Duration::from_millis(30));
        // a "sensors" thread stuck in a slow termux-* call must not matter
        let slow = std::thread::spawn(|| std::thread::sleep(Duration::from_secs(3)));
        let t = Instant::now();
        let a = wait_for(|| h.latest(), Duration::from_secs(1))
            .unwrap()
            .ts_ns;
        let b = wait_for(
            || h.latest().filter(|s| s.ts_ns > a),
            Duration::from_secs(1),
        )
        .unwrap()
        .ts_ns;
        assert!(b > a);
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "updates arrived while the other thread slept"
        );
        h.stop();
        drop(slow); // detached: the point is that it never blocked us
    }

    #[test]
    fn hiding_the_panel_releases_the_reader_and_showing_it_reopens() {
        let (g, log) = gpu(Mock::new());
        let h = spawn_sampler(g, Duration::from_millis(10));
        wait_for(|| h.latest(), Duration::from_secs(2)).expect("sample");
        h.visible(false);
        assert!(wait_for(
            || calls(&log).contains(&"munmap".to_string()).then_some(()),
            Duration::from_secs(2)
        )
        .is_some());
        assert!(
            wait_for(
                || h.latest().is_none().then_some(()),
                Duration::from_secs(1)
            )
            .is_some(),
            "stale sample dropped"
        );
        h.visible(true);
        assert!(wait_for(|| h.latest(), Duration::from_secs(2)).is_some());
        let setups = calls(&log)
            .iter()
            .filter(|s| *s == "HWCNT_READER_SETUP")
            .count();
        assert_eq!(setups, 2);
        h.stop();
    }

    #[test]
    fn a_hide_that_landed_during_a_sample_is_not_slept_through() {
        let shared = Shared {
            ctl: Mutex::new(Ctl {
                visible: false, // hidden after the loop read `visible = true`
                stop: false,
            }),
            wake: Condvar::new(),
            latest: Mutex::new(None),
            error: Mutex::new(None),
        };
        let t = Instant::now();
        assert!(!wait_for_change(&shared, Duration::from_secs(5), true));
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
        let t = Instant::now(); // nothing changed: it does wait out the interval
        assert!(!wait_for_change(&shared, Duration::from_millis(60), false));
        assert!(t.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn stop_tears_down_in_order_and_joins() {
        let (g, log) = gpu(Mock::new());
        let h = spawn_sampler(g, Duration::from_millis(10));
        wait_for(|| h.latest(), Duration::from_secs(2)).expect("sample");
        h.stop();
        let c = calls(&log);
        assert_eq!(c[c.len() - 3..], ["munmap", "close:reader", "close:dev"]);
    }

    #[test]
    fn a_failing_reader_disables_sampling_and_reports_why() {
        let mut m = Mock::new();
        m.readable = false; // every sample times out
        let (mut g, _l) = gpu(m);
        g.set_poll_timeout_ms(5);
        let h = spawn_sampler(g, Duration::from_millis(10));
        let why = wait_for(|| h.error(), Duration::from_secs(2)).expect("error surfaced");
        assert!(why.contains("timed out") || why.contains("Timed"), "{why}");
        assert!(h.latest().is_none());
        h.stop();
    }

    #[test]
    fn gpu_pids_uses_fd_links_only() {
        let root = std::env::temp_dir().join(format!("termtop-gpupids-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mk = |pid: &str| {
            let fd = root.join(pid).join("fd");
            std::fs::create_dir_all(&fd).unwrap();
            fd
        };
        std::os::unix::fs::symlink("/dev/mali0", mk("4242").join("3")).unwrap();
        std::os::unix::fs::symlink("/dev/null", mk("4243").join("3")).unwrap();
        std::os::unix::fs::symlink("/dev/mali0", mk("77").join("9")).unwrap();
        std::os::unix::fs::symlink("/dev/mali0", mk("77").join("10")).unwrap(); // listed once
                                                                                // a maps file that mentions mali0 but no fd link: must be ignored
        std::fs::create_dir_all(root.join("4244")).unwrap();
        std::fs::write(root.join("4244/maps"), "7f00 r--p /dev/mali0\n").unwrap();
        std::fs::create_dir_all(root.join("self")).unwrap(); // not a pid
        let ours = [4242, 4243, 77, 4244, 9999]; // 9999 has no directory at all
        assert_eq!(gpu_pids(&root, ours), vec![77, 4242]);
        assert_eq!(
            gpu_pids(&root, [4243, 4244]),
            Vec::<u32>::new(),
            "only the pids asked about are looked at"
        );
        assert!(gpu_pids(&root.join("missing"), ours).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
