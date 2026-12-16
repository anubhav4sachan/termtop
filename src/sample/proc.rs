//! Own-UID process sampler from `/proc/<pid>/{stat,io,cmdline}` (reused buffers, bounded reads).

use super::read::{read_bounded_max, read_into, Kept};
use crate::view::text::clean;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// At most this many processes are returned per tick.
pub const MAX_PROCS: usize = 1024;
/// Directory entries examined per tick; unreadable pids (other users) must not crowd out ours.
const MAX_ENTRIES: usize = 65_536;
/// Shorter than this, 10 ms tick quantisation makes rates meaningless (1 tick/1 ms = 1000%).
const MIN_WINDOW_S: f64 = 0.05;
/// Processes whose files stay open between samples (2 fds each; the soft limit is 1024).
const MAX_KEPT: usize = 128;
/// How often the root directory is listed again for new processes.
const RESCAN: Duration = Duration::from_secs(3);
const STAT_MAX: u64 = 4096;
const IO_MAX: u64 = 4096;
const CMDLINE_MAX: u64 = 4096;
const NAME_MAX: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    /// `comm`, already `clean()`ed so what is filtered or confirmed equals what is rendered.
    pub name: String,
    pub state: char,
    pub cpu_pct: Option<f32>,
    pub rss_kb: u64,
    pub threads: u32,
    pub start_ticks: u64,
    /// Storage I/O (`read_bytes`/`write_bytes`), `None` when unreadable (never 0).
    pub io_read_bps: Option<f64>,
    pub io_write_bps: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StatFields {
    pub name: String,
    pub state: char,
    pub ppid: u32,
    pub utime: u64,
    pub stime: u64,
    pub threads: u32,
    pub start_ticks: u64,
    pub rss_pages: u64,
}

/// Parses `/proc/<pid>/stat`. `comm` may contain spaces and `)`, so it is the text between the
/// first `(` and the *last* `)`; the numeric fields follow it.
pub fn parse_stat(s: &str) -> Option<StatFields> {
    let open = s.find('(')?;
    let close = s.rfind(')')?;
    if close < open {
        return None;
    }
    let mut name = &s[open + 1..close];
    if name.len() > NAME_MAX {
        let mut end = NAME_MAX;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name = &name[..end];
    }
    let f: Vec<&str> = s[close + 1..].split_ascii_whitespace().take(22).collect();
    if f.len() < 22 {
        return None;
    }
    // Indices are stat(5) field number minus 3 (pid and comm come first).
    Some(StatFields {
        name: name.to_string(),
        // a letter in practice; anything else is shown as `?` rather than reaching the screen
        state: f[0]
            .chars()
            .next()
            .filter(char::is_ascii_alphabetic)
            .unwrap_or('?'),
        ppid: f[1].parse().ok()?,
        utime: f[11].parse().ok()?,
        stime: f[12].parse().ok()?,
        threads: f[17].parse().ok()?,
        start_ticks: f[19].parse().ok()?,
        rss_pages: f[21].parse().ok()?,
    })
}

/// `(read_bytes, write_bytes)` from `/proc/<pid>/io`: storage I/O, not `rchar`/`wchar`.
/// Each counter is independent: one missing or unparsable never hides the other.
fn parse_io(s: &str) -> (Option<u64>, Option<u64>) {
    let (mut r, mut w) = (None, None);
    for line in s.lines() {
        match line.split_once(':') {
            Some(("read_bytes", v)) => r = v.trim().parse().ok(),
            Some(("write_bytes", v)) => w = v.trim().parse().ok(),
            _ => {}
        }
    }
    (r, w)
}

/// The command line of `pid` (NULs become spaces), at most 4 KiB; empty if unreadable.
/// Untrusted text, so it is `clean()`ed here (after NUL→space, which would otherwise drop the NULs).
pub fn read_cmdline(root: &Path, pid: u32) -> String {
    let raw = read_bounded_max(&root.join(pid.to_string()).join("cmdline"), CMDLINE_MAX)
        .unwrap_or_default();
    clean(&raw.replace('\0', " ")).trim_end().to_string()
}

struct Prev {
    start_ticks: u64,
    cpu_ticks: u64,
    io: (Option<u64>, Option<u64>),
}

pub struct ProcSampler {
    root: PathBuf,
    clk_tck: f64,
    page_kb: u64,
    prev: HashMap<u32, Prev>,
    /// Entries for this tick, swapped with `prev` so neither map is reallocated each time.
    next: HashMap<u32, Prev>,
    prev_at: Option<Instant>,
    buf: Vec<u8>,
    /// `stat` and `io` of up to [`MAX_KEPT`] processes, held open between samples.
    kept: HashMap<u32, (Kept, Kept)>,
    /// The process list as of the last scan of the root directory. Listing `/proc` walks every
    /// process on the system (6 ms cold on the phone) to find the handful that are ours, so it
    /// is redone every [`RESCAN`], and a pid that stops answering leaves the list at once.
    pids: Vec<u32>,
    scanned_at: Option<Instant>,
}

impl ProcSampler {
    pub fn new(root: &Path) -> Self {
        Self::with_units(root, crate::sys::clk_tck(), crate::sys::page_kb())
    }

    /// Explicit units, for tests and unusual kernels.
    pub fn with_units(root: &Path, clk_tck: u64, page_kb: u64) -> Self {
        ProcSampler {
            root: root.to_path_buf(),
            clk_tck: clk_tck.max(1) as f64,
            page_kb,
            prev: HashMap::new(),
            next: HashMap::new(),
            prev_at: None,
            buf: Vec::with_capacity(1024),
            kept: HashMap::new(),
            pids: Vec::new(),
            scanned_at: None,
        }
    }

    #[cfg(test)]
    fn kept_pids(&self) -> usize {
        self.kept.len()
    }

    /// Forget the previous ticks (after a pause), so the next sample has no rates.
    pub fn reset(&mut self) {
        self.prev.clear();
        self.prev_at = None;
        self.scanned_at = None;
    }

    pub fn sample(&mut self, now: Instant) -> Vec<Proc> {
        let elapsed = self
            .prev_at
            .map(|p| now.saturating_duration_since(p).as_secs_f64());
        // Too soon after the baseline: report no rates and keep the baseline, so the next
        // sample's delta spans a usable window instead of one quantised tick.
        let too_soon = elapsed.is_some_and(|w| w < MIN_WINDOW_S);
        let wall = elapsed.filter(|_| !too_soon);
        if !too_soon {
            self.prev_at = Some(now);
        }
        if self
            .scanned_at
            .is_none_or(|t| now.saturating_duration_since(t) >= RESCAN)
        {
            self.scanned_at = Some(now);
            self.pids = std::fs::read_dir(&self.root)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.parse().ok())
                .take(MAX_ENTRIES)
                .collect();
            self.pids.sort_unstable();
        }
        let pids = std::mem::take(&mut self.pids);
        let mut alive = Vec::with_capacity(pids.len());

        self.next.clear();
        let mut out = Vec::with_capacity(pids.len().min(MAX_PROCS));
        for &pid in &pids {
            if out.len() >= MAX_PROCS {
                alive.push(pid); // not looked at this time, still listed
                continue;
            }
            let dir = self.root.join(pid.to_string());
            let keep = self.kept.contains_key(&pid) || self.kept.len() < MAX_KEPT;
            let stat_ok = if keep {
                let (k, _) = self
                    .kept
                    .entry(pid)
                    .or_insert_with(|| (Kept::new(&dir.join("stat")), Kept::new(&dir.join("io"))));
                k.read(STAT_MAX, &mut self.buf)
            } else {
                read_into(&dir.join("stat"), STAT_MAX, &mut self.buf)
            };
            let st = stat_ok
                .then(|| parse_stat(&String::from_utf8_lossy(&self.buf)))
                .flatten();
            let Some(st) = st else {
                self.kept.remove(&pid); // not ours or already gone: do not hold a slot
                continue; // and off the list until the next rescan
            };
            alive.push(pid);
            let io_ok = match self.kept.get_mut(&pid) {
                Some((_, k)) => k.read(IO_MAX, &mut self.buf),
                None => read_into(&dir.join("io"), IO_MAX, &mut self.buf),
            };
            let io = if io_ok {
                parse_io(&String::from_utf8_lossy(&self.buf))
            } else {
                (None, None)
            };
            let cpu_ticks = st.utime.saturating_add(st.stime);
            // A pid whose start time changed is a different process: no delta.
            let prev = self
                .prev
                .get(&pid)
                .filter(|p| p.start_ticks == st.start_ticks);
            let cpu_pct = wall.zip(prev).and_then(|(w, p)| {
                let d = cpu_ticks.checked_sub(p.cpu_ticks)?;
                Some((d as f64 / self.clk_tck / w * 100.0) as f32)
            });
            let rate = |now: Option<u64>, was: Option<u64>| -> Option<f64> {
                let d = now?.checked_sub(was?)?;
                Some(d as f64 / wall?)
            };
            let was = prev.map_or((None, None), |p| p.io);
            out.push(Proc {
                pid,
                ppid: st.ppid,
                name: clean(&st.name),
                state: st.state,
                cpu_pct,
                rss_kb: st.rss_pages.saturating_mul(self.page_kb),
                threads: st.threads,
                start_ticks: st.start_ticks,
                io_read_bps: rate(io.0, was.0),
                io_write_bps: rate(io.1, was.1),
            });
            self.next.insert(
                pid,
                Prev {
                    start_ticks: st.start_ticks,
                    cpu_ticks,
                    io,
                },
            );
        }
        self.kept.retain(|pid, _| alive.binary_search(pid).is_ok());
        self.pids = alive;
        if !too_soon {
            std::mem::swap(&mut self.prev, &mut self.next);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proc")
    }

    /// A fresh scratch `/proc` for one test.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Scratch {
            let p =
                std::env::temp_dir().join(format!("termtop-proc-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Scratch(p)
        }
        fn proc(&self, pid: u32, utime: u64, io: Option<(u64, u64)>) {
            let d = self.0.join(pid.to_string());
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("stat"), stat_line(pid, "p", utime, 5)).unwrap();
            if let Some((r, w)) = io {
                fs::write(
                    d.join("io"),
                    format!("rchar: 1\nread_bytes: {r}\nwrite_bytes: {w}\n"),
                )
                .unwrap();
            }
        }
        /// A process exits: real procfs answers a handle held on it with an error, and
        /// emptying the files makes a kept handle on this fixture do the same.
        fn exit(&self, pid: u32) {
            let d = self.0.join(pid.to_string());
            for f in ["stat", "io"] {
                if d.join(f).exists() {
                    fs::write(d.join(f), "").unwrap();
                }
            }
            fs::remove_dir_all(&d).unwrap();
        }
        fn set_ticks(&self, pid: u32, utime: u64) {
            fs::write(
                self.0.join(pid.to_string()).join("stat"),
                stat_line(pid, "p", utime, 5),
            )
            .unwrap();
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn stat_line(pid: u32, comm: &str, utime: u64, start: u64) -> String {
        format!(
            "{pid} ({comm}) S 1 1 0 0 -1 0 0 0 0 0 {utime} 0 0 0 20 0 2 0 {start} 1000000 250 0\n"
        )
    }

    fn t0() -> Instant {
        Instant::now()
    }

    #[test]
    fn kept_handles_follow_the_process_list_and_are_capped() {
        let sc = Scratch::new("kept");
        for pid in 1..=5 {
            sc.proc(pid, 10, Some((0, 0)));
        }
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let t = t0();
        s.sample(t);
        assert_eq!(s.kept_pids(), 5);
        fs::create_dir_all(sc.0.join("99")).unwrap(); // listed, but its stat cannot be read
        s.sample(t + RESCAN);
        assert_eq!(s.kept_pids(), 5, "an unreadable pid holds no slot");
        fs::remove_dir_all(sc.0.join("99")).unwrap();
        sc.exit(3);
        s.sample(t + RESCAN * 2);
        assert_eq!(s.kept_pids(), 4, "a process that is gone loses its handles");
        for pid in 6..=(MAX_KEPT as u32 + 40) {
            sc.proc(pid, 10, None);
        }
        let all = s.sample(t + RESCAN * 3);
        assert!(all.len() > MAX_KEPT, "every process is still reported");
        assert_eq!(
            s.kept_pids(),
            MAX_KEPT,
            "but only so many fds are held open"
        );
    }

    #[test]
    fn a_process_that_vanishes_and_a_new_one_with_the_same_pid_get_no_delta() {
        let sc = Scratch::new("reuse-kept");
        sc.proc(7, 100, None);
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let t = t0();
        s.sample(t);
        // the pid goes away between samples and comes back as another process
        sc.exit(7);
        s.sample(t + Duration::from_secs(1));
        sc.proc(7, 5, None);
        let again = s.sample(t + RESCAN + Duration::from_secs(1));
        assert_eq!(again[0].pid, 7);
        assert_eq!(again[0].cpu_pct, None, "no rate across a vanished pid");
    }

    #[test]
    fn the_process_list_is_rescanned_every_few_seconds_not_every_tick() {
        // listing /proc walks every process on the system (6 ms cold on the phone) for the
        // handful that are ours; reading the ones we know costs a tenth of that
        let sc = Scratch::new("rescan");
        sc.proc(1, 10, None);
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let t = t0();
        assert_eq!(s.sample(t).len(), 1);
        sc.proc(2, 10, None); // new process
        let pids = |s: &mut ProcSampler, at: Duration| -> Vec<u32> {
            s.sample(t + at).iter().map(|p| p.pid).collect()
        };
        assert_eq!(
            pids(&mut s, Duration::from_secs(1)),
            vec![1],
            "not looked for yet"
        );
        assert_eq!(pids(&mut s, Duration::from_secs(2)), vec![1]);
        assert_eq!(
            pids(&mut s, RESCAN + Duration::from_millis(1)),
            vec![1, 2],
            "found at the rescan"
        );
        // an exit is noticed at once: its files stop answering
        sc.exit(1);
        sc.exit(2);
        sc.proc(3, 10, None);
        assert_eq!(
            pids(&mut s, RESCAN + Duration::from_secs(1)),
            Vec::<u32>::new(),
            "gone now, 3 unseen"
        );
    }

    #[test]
    fn a_real_process_that_exits_stops_being_reported_through_its_kept_handles() {
        // the fixtures cannot show this: only procfs answers a handle on a dead process
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut s = ProcSampler::new(Path::new("/proc"));
        let t = t0();
        assert!(s.sample(t).iter().any(|p| p.pid == pid), "running");
        child.kill().unwrap();
        child.wait().unwrap();
        // inside the rescan window: the cached list still has it, its files must not
        let after = s.sample(t + Duration::from_secs(1));
        assert!(!after.iter().any(|p| p.pid == pid), "gone");
    }

    #[test]
    fn reset_rescans_at_once() {
        let sc = Scratch::new("rescan-reset");
        sc.proc(1, 10, None);
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let t = t0();
        s.sample(t);
        sc.proc(2, 10, None);
        s.reset(); // after a pause the list may be long out of date
        assert_eq!(s.sample(t + Duration::from_secs(1)).len(), 2);
    }

    #[test]
    fn a_state_byte_that_is_not_a_letter_is_shown_as_a_question_mark() {
        let line =
            |st: &str| format!("7 (x) {st} 1 1 0 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 5 1000 10 0\n");
        for bad in ["\x1b", "\u{9b}", "\x7f", "3"] {
            assert_eq!(parse_stat(&line(bad)).unwrap().state, '?', "{bad:?}");
        }
        assert_eq!(parse_stat(&line("Z")).unwrap().state, 'Z');
    }

    #[test]
    fn a_long_name_is_cut_to_exactly_the_cap_on_a_character_boundary() {
        let exact = "a".repeat(NAME_MAX);
        assert_eq!(parse_stat(&stat_line(1, &exact, 0, 0)).unwrap().name, exact);
        let over = "a".repeat(NAME_MAX + 1);
        assert_eq!(parse_stat(&stat_line(1, &over, 0, 0)).unwrap().name, exact);
        // a 2-byte character straddling the cap is dropped whole, never split
        let split = format!("{}é", "a".repeat(NAME_MAX - 1));
        assert_eq!(
            parse_stat(&stat_line(1, &split, 0, 0)).unwrap().name,
            "a".repeat(NAME_MAX - 1)
        );
    }

    #[test]
    fn parse_stat_comm_with_spaces_and_parens() {
        let s = fs::read_to_string(fixtures().join("6001/stat")).unwrap();
        let f = parse_stat(&s).unwrap();
        assert_eq!(f.name, "a b) c");
        assert_eq!((f.state, f.ppid, f.utime, f.stime), ('S', 1, 250, 50));
        assert_eq!((f.threads, f.start_ticks, f.rss_pages), (3, 9000, 2500));
    }

    #[test]
    fn parse_stat_real_capture_and_garbage() {
        let s = fs::read_to_string(fixtures().join("5320/stat")).unwrap();
        let f = parse_stat(&s).unwrap();
        assert_eq!(
            (f.name.as_str(), f.ppid, f.threads, f.rss_pages),
            ("com.termux", 905, 15, 24394)
        );
        assert!(parse_stat("").is_none());
        assert!(parse_stat("1 (x) S 1 2 3").is_none()); // too few fields
        assert!(parse_stat(
            "no parens at all S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23"
        )
        .is_none());
    }

    #[test]
    fn cpu_pct_from_tick_delta() {
        let sc = Scratch::new("cpu");
        sc.proc(10, 100, None);
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let now = t0();
        s.sample(now);
        sc.set_ticks(10, 200);
        let p = s.sample(now + Duration::from_secs(1));
        assert_eq!(p[0].cpu_pct, Some(100.0));
    }

    #[test]
    fn first_sample_cpu_none() {
        let sc = Scratch::new("first");
        sc.proc(10, 100, Some((0, 0)));
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let p = s.sample(t0());
        assert_eq!(p.len(), 1);
        assert_eq!(
            (p[0].cpu_pct, p[0].io_read_bps, p[0].io_write_bps),
            (None, None, None)
        );
        assert_eq!((p[0].rss_kb, p[0].threads), (1000, 2)); // 250 pages * 4 kB
    }

    #[test]
    fn reset_clears_previous() {
        let sc = Scratch::new("reset");
        sc.proc(10, 100, None);
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let now = t0();
        s.sample(now);
        s.reset();
        sc.set_ticks(10, 200);
        assert_eq!(s.sample(now + Duration::from_secs(1))[0].cpu_pct, None);
    }

    #[test]
    fn vanished_pid_dropped() {
        let sc = Scratch::new("vanish");
        sc.proc(10, 100, None);
        sc.proc(11, 100, None);
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let now = t0();
        s.sample(now);
        sc.exit(11);
        assert_eq!(s.sample(now + Duration::from_secs(1)).len(), 1);
        // a new process reusing pid 11 must not inherit the old ticks
        sc.proc(11, 999_999, None);
        let p = s.sample(now + RESCAN + Duration::from_secs(2));
        assert_eq!(p.iter().find(|p| p.pid == 11).unwrap().cpu_pct, None);
    }

    #[test]
    fn pid_reuse_with_new_start_time_is_not_a_delta() {
        let sc = Scratch::new("reuse");
        sc.proc(10, 100, None);
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let now = t0();
        s.sample(now);
        fs::write(sc.0.join("10/stat"), stat_line(10, "new", 500, 77)).unwrap();
        assert_eq!(s.sample(now + Duration::from_secs(1))[0].cpu_pct, None);
    }

    #[test]
    fn process_count_capped_at_1024() {
        let sc = Scratch::new("cap");
        for pid in 1..=1100 {
            sc.proc(pid, 1, None);
        }
        fs::create_dir(sc.0.join("self")).unwrap();
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        assert_eq!(s.sample(t0()).len(), MAX_PROCS);
    }

    #[test]
    fn unreadable_pids_do_not_crowd_out_readable_ones() {
        // Other users' pids (no readable stat) come first in pid order and exceed the cap.
        let sc = Scratch::new("crowd");
        for pid in 1..=1500 {
            fs::create_dir_all(sc.0.join(pid.to_string())).unwrap();
        }
        for pid in 1501..=1505 {
            sc.proc(pid, 1, None);
        }
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let pids: Vec<u32> = s.sample(t0()).iter().map(|p| p.pid).collect();
        assert_eq!(pids, vec![1501, 1502, 1503, 1504, 1505]);
    }

    #[test]
    fn rapid_resample_keeps_the_baseline_until_a_usable_window() {
        let sc = Scratch::new("rapid");
        sc.proc(10, 100, Some((0, 0)));
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let now = t0();
        s.sample(now);
        sc.set_ticks(10, 101); // one 10 ms tick in 1 ms would read as 1000%
        let p = s.sample(now + Duration::from_millis(1));
        assert_eq!((p[0].cpu_pct, p[0].io_read_bps), (None, None));
        sc.set_ticks(10, 200);
        let p = s.sample(now + Duration::from_secs(1));
        assert_eq!(
            p[0].cpu_pct,
            Some(100.0),
            "delta is against the first sample"
        );
    }

    #[test]
    fn name_is_cleaned_so_filter_and_render_agree() {
        let sc = Scratch::new("name");
        fs::create_dir_all(sc.0.join("10")).unwrap();
        fs::write(sc.0.join("10/stat"), stat_line(10, "ev\x1b[2Jil", 1, 5)).unwrap();
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        assert_eq!(s.sample(t0())[0].name, "ev[2Jil");
    }

    #[test]
    fn io_read_and_write_are_independent() {
        let sc = Scratch::new("iosplit");
        sc.proc(10, 1, None);
        fs::write(sc.0.join("10/io"), "read_bytes: 100\n").unwrap();
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let now = t0();
        s.sample(now);
        fs::write(sc.0.join("10/io"), "read_bytes: 300\n").unwrap();
        let p = s.sample(now + Duration::from_secs(2));
        assert_eq!((p[0].io_read_bps, p[0].io_write_bps), (Some(100.0), None));
    }

    #[test]
    fn unreadable_pid_skipped_not_fatal() {
        let sc = Scratch::new("unreadable");
        sc.proc(10, 1, None);
        fs::create_dir_all(sc.0.join("11")).unwrap(); // no stat at all
        fs::create_dir_all(sc.0.join("12")).unwrap();
        fs::write(sc.0.join("12/stat"), "garbage\n").unwrap();
        fs::write(sc.0.join("13"), "a file, not a dir").unwrap();
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let p = s.sample(t0());
        assert_eq!(p.iter().map(|p| p.pid).collect::<Vec<_>>(), vec![10]);
    }

    #[test]
    fn io_eacces_is_none_not_zero() {
        use std::os::unix::fs::PermissionsExt;
        let sc = Scratch::new("eacces");
        sc.proc(10, 100, Some((100, 100)));
        let io = sc.0.join("10/io");
        fs::set_permissions(&io, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&io).is_ok() {
            return; // root ignores the mode bits: nothing to prove here (CI containers run as root)
        }
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let now = t0();
        s.sample(now);
        sc.set_ticks(10, 200);
        let p = s.sample(now + Duration::from_secs(1));
        assert_eq!((p[0].io_read_bps, p[0].io_write_bps), (None, None));
        assert_eq!(p[0].cpu_pct, Some(100.0)); // the rest of the row is unaffected
    }

    #[test]
    fn io_rate_uses_read_bytes_not_rchar_or_cancelled() {
        let sc = Scratch::new("io");
        sc.proc(10, 1, Some((1000, 2000)));
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let now = t0();
        s.sample(now);
        // rchar stays 1; cancelled_write_bytes jumps and must not count
        fs::write(
            sc.0.join("10/io"),
            "rchar: 1\nwchar: 1\ncancelled_write_bytes: 99999999\nread_bytes: 3000\nwrite_bytes: 2500\n",
        )
        .unwrap();
        let p = s.sample(now + Duration::from_secs(2));
        assert_eq!(p[0].io_read_bps, Some(1000.0));
        assert_eq!(p[0].io_write_bps, Some(250.0));
        // counters that go backwards give None, never a negative rate
        fs::write(sc.0.join("10/io"), "read_bytes: 1\nwrite_bytes: 1\n").unwrap();
        let p = s.sample(now + Duration::from_secs(3));
        assert_eq!((p[0].io_read_bps, p[0].io_write_bps), (None, None));
    }

    #[test]
    fn io_fixture_parses_the_right_lines() {
        let sc = Scratch::new("iofix");
        sc.proc(10, 1, None);
        fs::copy(fixtures().join("6001/io"), sc.0.join("10/io")).unwrap();
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let now = t0();
        s.sample(now);
        fs::write(sc.0.join("10/io"), "read_bytes: 4096\nwrite_bytes: 12288\n").unwrap();
        let p = s.sample(now + Duration::from_secs(1));
        assert_eq!(
            (p[0].io_read_bps, p[0].io_write_bps),
            (Some(0.0), Some(4096.0))
        );
    }

    #[test]
    fn zero_elapsed_gives_no_rates() {
        let sc = Scratch::new("zero");
        sc.proc(10, 100, Some((0, 0)));
        let mut s = ProcSampler::with_units(&sc.0, 100, 4);
        let now = t0();
        s.sample(now);
        sc.set_ticks(10, 200);
        let p = s.sample(now);
        assert_eq!((p[0].cpu_pct, p[0].io_read_bps), (None, None));
    }

    #[test]
    fn cmdline_nul_to_space_then_cleaned() {
        assert_eq!(read_cmdline(&fixtures(), 5320), "com.termux --flag value");
        // NULs become spaces first, then ESC/BEL are dropped (leaving inert text).
        assert_eq!(read_cmdline(&fixtures(), 6001), "a ]0;pwn b");
        assert_eq!(read_cmdline(&fixtures(), 424_242), ""); // missing
        let sc = Scratch::new("cmdcap");
        fs::create_dir_all(sc.0.join("7")).unwrap();
        fs::write(sc.0.join("7/cmdline"), vec![b'a'; 10_000]).unwrap();
        assert_eq!(read_cmdline(&sc.0, 7).len(), 4096);
    }
}
