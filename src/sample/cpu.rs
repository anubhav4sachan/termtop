//! Per-core CPU usage from cpuidle residency (no /proc/stat on unrooted Android).

use super::read::{read_bounded, read_u64, Kept};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Weight of the newest sample when smoothing consecutive valid cpuidle readings.
pub const CPU_EMA: f32 = 0.5;
/// How many consecutive ambiguous ticks may carry the previous value before the core
/// is reported as unknown (a pinned core and a sleeping core look identical).
const MAX_AMBIGUOUS_CARRY: u8 = 2;

#[derive(Debug, Clone, PartialEq)]
pub struct CoreStat {
    pub id: usize,
    pub online: bool,
    pub busy_pct: Option<f32>,
    pub cur_khz: Option<u32>,
    pub max_khz: Option<u32>,
    pub cluster: usize,
    /// Cumulative `(kHz, 10 ms ticks)` since boot; callers diff against a baseline.
    pub time_in_state: Vec<(u32, u64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CpuSnapshot {
    pub cores: Vec<CoreStat>,
    pub total_pct: Option<f32>,
    /// `"cpuidle"` (approximate) or `"proc_stat"` (exact).
    pub method: &'static str,
}

/// Busy percentage from idle residency over `wall_us`. `ambiguous` intervals (no counter
/// moved) return `prev_pct`; a counter that went backwards or zero wall time gives `None`.
pub fn busy_pct(
    prev_idle_us: u64,
    idle_us: u64,
    wall_us: u64,
    ambiguous: bool,
    prev_pct: Option<f32>,
) -> Option<f32> {
    if ambiguous {
        return prev_pct;
    }
    if idle_us < prev_idle_us || wall_us == 0 {
        return None;
    }
    let idle = (idle_us - prev_idle_us) as f64;
    Some(((1.0 - idle / wall_us as f64) * 100.0).clamp(0.0, 100.0) as f32)
}

#[derive(Default)]
struct CoreState {
    prev_idle_us: Option<u64>,
    prev_usage: u64,
    pct: Option<f32>,
    ambiguous_streak: u8,
    prev_jiffies: Option<(u64, u64)>, // (idle, total), proc_stat method
}

/// A core's per-tick files. The cpuidle states are listed once, when the core first has any.
struct CoreFiles {
    online: Kept,
    cur_freq: Kept,
    idle: Vec<(Kept, Kept)>, // (time, usage) of each state
}

pub struct CpuSampler {
    root: PathBuf,
    ids: Vec<usize>,
    state: Vec<CoreState>,
    /// `cpuinfo_max_freq` is static: read until first success (offline cores may lack it).
    max_khz: Vec<Option<u32>>,
    /// Per core, the files read every tick, opened once ([`Kept`]).
    files: Vec<CoreFiles>,
    /// Read `cpufreq/stats/time_in_state` too (nothing shows it yet, so off).
    time_in_state: bool,
    prev_at: Option<Instant>,
    proc_stat: Option<PathBuf>,
}

impl CpuSampler {
    /// `sys_root` is `/sys/devices/system/cpu`; `proc_stat` is used only if it is
    /// readable and non-empty (it is blocked for untrusted apps on Android).
    pub fn new(sys_root: &Path, proc_stat: Option<&Path>) -> CpuSampler {
        let mut ids: Vec<usize> = std::fs::read_dir(sys_root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                name.to_str()?.strip_prefix("cpu")?.parse().ok()
            })
            .collect();
        ids.sort_unstable();
        let proc_stat = proc_stat
            .filter(|p| read_bounded(p).is_some_and(|s| !s.trim().is_empty()))
            .map(Path::to_path_buf);
        let state = ids.iter().map(|_| CoreState::default()).collect();
        let max_khz = vec![None; ids.len()];
        let files = ids
            .iter()
            .map(|id| {
                let d = sys_root.join(format!("cpu{id}"));
                CoreFiles {
                    online: Kept::new(&d.join("online")),
                    cur_freq: Kept::new(&d.join("cpufreq/scaling_cur_freq")),
                    idle: Vec::new(),
                }
            })
            .collect();
        CpuSampler {
            root: sys_root.to_path_buf(),
            ids,
            max_khz,
            files,
            time_in_state: false,
            state,
            prev_at: None,
            proc_stat,
        }
    }

    /// Forget the previous reading (after a pause): the next sample has no percentages.
    pub fn reset(&mut self) {
        self.prev_at = None;
        for st in &mut self.state {
            *st = CoreState::default();
        }
    }

    /// Also read the per-frequency residency of every core on each sample.
    #[cfg(test)]
    pub fn with_time_in_state(mut self) -> CpuSampler {
        self.time_in_state = true;
        self
    }

    #[cfg(test)]
    pub fn has_baseline(&self) -> bool {
        self.prev_at.is_some()
    }

    pub fn sample(&mut self, now: Instant) -> CpuSnapshot {
        let wall_us = self
            .prev_at
            .map(|p| now.saturating_duration_since(p).as_micros() as u64);
        self.prev_at = Some(now);
        let jiffies = self.proc_stat.as_deref().map(read_jiffies);
        // MediaTek-only instantaneous per-core load; resolves ambiguous cpuidle ticks.
        let rel = read_bounded(&self.root.join("rq-stats/cpu_normalized_load"))
            .map(|s| parse_normalized_load(&s))
            .unwrap_or_default();

        let mut cores: Vec<CoreStat> = Vec::with_capacity(self.ids.len());
        for (i, &id) in self.ids.iter().enumerate() {
            let dir = self.root.join(format!("cpu{id}"));
            let files = &mut self.files[i];
            let online = files.online.read_u64() != Some(0);
            let freq = dir.join("cpufreq");
            let st = &mut self.state[i];
            let max_khz = &mut self.max_khz[i];
            if max_khz.is_none() {
                *max_khz = read_u64(&freq.join("cpuinfo_max_freq")).map(|v| v as u32);
            }
            let max_khz = *max_khz;
            let busy_pct = if !online {
                *st = CoreState::default();
                None
            } else if let Some(j) = &jiffies {
                step_proc_stat(st, j.get(&id).copied())
            } else {
                step_cpuidle(
                    st,
                    read_idle(&dir, &mut files.idle),
                    wall_us,
                    rel.get(&id).copied(),
                )
            };
            cores.push(CoreStat {
                id,
                online,
                busy_pct,
                cur_khz: files.cur_freq.read_u64().map(|v| v as u32),
                max_khz,
                cluster: 0,
                time_in_state: if self.time_in_state {
                    read_bounded(&freq.join("stats/time_in_state"))
                        .map(|s| parse_time_in_state(&s))
                        .unwrap_or_default()
                } else {
                    Vec::new()
                },
            });
        }
        assign_clusters(&mut cores);

        let live: Vec<f32> = cores
            .iter()
            .filter(|c| c.online)
            .filter_map(|c| c.busy_pct)
            .collect();
        let total_pct = (!live.is_empty()).then(|| live.iter().sum::<f32>() / live.len() as f32);
        let method = if jiffies.is_some() {
            "proc_stat"
        } else {
            "cpuidle"
        };
        CpuSnapshot {
            cores,
            total_pct,
            method,
        }
    }
}

/// One cpuidle tick for one core. `idle` is `(sum of state*/time µs, sum of state*/usage)`,
/// `None` when the core has no `cpuidle/` directory.
fn step_cpuidle(
    st: &mut CoreState,
    idle: Option<(u64, u64)>,
    wall_us: Option<u64>,
    rel_load: Option<f32>,
) -> Option<f32> {
    let Some((idle_us, usage)) = idle else {
        *st = CoreState::default();
        return rel_load;
    };
    let (Some(prev_idle), Some(wall)) = (st.prev_idle_us, wall_us) else {
        st.prev_idle_us = Some(idle_us);
        st.prev_usage = usage;
        return None; // first sample: nothing to diff against
    };
    let pct = if idle_us < prev_idle {
        st.ambiguous_streak = 0; // counter reset
        None
    } else if idle_us == prev_idle && usage == st.prev_usage {
        if rel_load.is_some() {
            // A pinned core and a sleeping core look identical in cpuidle; the kernel's
            // instantaneous load tells them apart (100 vs 0).
            st.ambiguous_streak = 0;
            rel_load
        } else {
            st.ambiguous_streak = st.ambiguous_streak.saturating_add(1);
            if st.ambiguous_streak > MAX_AMBIGUOUS_CARRY {
                None
            } else {
                busy_pct(prev_idle, idle_us, wall, true, st.pct)
            }
        }
    } else {
        st.ambiguous_streak = 0;
        match (busy_pct(prev_idle, idle_us, wall, false, None), st.pct) {
            (Some(raw), Some(old)) => Some(CPU_EMA * raw + (1.0 - CPU_EMA) * old),
            (raw, _) => raw,
        }
    };
    st.prev_idle_us = Some(idle_us);
    st.prev_usage = usage;
    st.pct = pct;
    pct
}

/// One /proc/stat tick: exact busy% from jiffy deltas (idle + iowait count as idle).
fn step_proc_stat(st: &mut CoreState, now: Option<(u64, u64)>) -> Option<f32> {
    let Some((idle, total)) = now else {
        *st = CoreState::default();
        return None;
    };
    let pct = st.prev_jiffies.and_then(|(pi, pt)| {
        let (d_total, d_idle) = (total.checked_sub(pt)?, idle.checked_sub(pi)?);
        (d_total > 0)
            .then(|| ((1.0 - d_idle as f64 / d_total as f64) * 100.0).clamp(0.0, 100.0) as f32)
    });
    st.prev_jiffies = Some((idle, total));
    st.pct = pct;
    pct
}

/// `(Σ state*/time µs, Σ state*/usage)` for one core, or `None` without a `cpuidle/` dir.
fn read_idle(cpu_dir: &Path, files: &mut Vec<(Kept, Kept)>) -> Option<(u64, u64)> {
    if files.is_empty() {
        for e in std::fs::read_dir(cpu_dir.join("cpuidle")).ok()?.flatten() {
            if e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("state"))
            {
                let d = e.path();
                files.push((Kept::new(&d.join("time")), Kept::new(&d.join("usage"))));
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    let (mut time, mut usage) = (0u64, 0u64);
    for (t, u) in files.iter_mut() {
        time = time.saturating_add(t.read_u64().unwrap_or(0));
        usage = usage.saturating_add(u.read_u64().unwrap_or(0));
    }
    Some((time, usage))
}

/// The load average a phone shows at rest: MediaTek kernels (recognised by their `rq-stats`
/// directory) idle at about 15 whatever the CPUs do, so that much is subtracted unless the user
/// chose a floor with `--load-floor`; other kernels need none.
pub fn load_floor(configured: Option<f64>, cpu_root: &Path) -> f64 {
    configured.unwrap_or_else(|| {
        if cpu_root.join("rq-stats/cpu_normalized_load").exists() {
            15.0
        } else {
            0.0
        }
    })
}

/// `cpuN` lines of /proc/stat as `id -> (idle jiffies, total jiffies)`.
fn read_jiffies(path: &Path) -> HashMap<usize, (u64, u64)> {
    let mut out = HashMap::new();
    for line in read_bounded(path).unwrap_or_default().lines() {
        let mut it = line.split_whitespace();
        let Some(id) = it
            .next()
            .and_then(|t| t.strip_prefix("cpu"))
            .and_then(|n| n.parse().ok())
        else {
            continue;
        };
        let f: Vec<u64> = it.take(8).filter_map(|v| v.parse().ok()).collect();
        if f.len() >= 5 {
            out.insert(
                id,
                (
                    f[3].saturating_add(f[4]),
                    f.iter().fold(0u64, |a, v| a.saturating_add(*v)),
                ),
            );
        }
    }
    out
}

/// `cpu(N): load(rel/abs) = R/A` lines of MediaTek's `rq-stats/cpu_normalized_load` as
/// `id -> R` (load relative to the current clock, 0-100). Other lines are ignored.
fn parse_normalized_load(s: &str) -> HashMap<usize, f32> {
    s.lines()
        .filter_map(|l| {
            let (id, tail) = l.strip_prefix("cpu(")?.split_once("): load(rel/abs) = ")?;
            let rel: f32 = tail.split('/').next()?.trim().parse().ok()?;
            Some((id.parse().ok()?, rel.clamp(0.0, 100.0)))
        })
        .collect()
}

pub(crate) fn parse_time_in_state(s: &str) -> Vec<(u32, u64)> {
    s.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
        .collect()
}

/// Cluster index = rank of the core's `cpuinfo_max_freq` among the distinct values.
fn assign_clusters(cores: &mut [CoreStat]) {
    let mut freqs: Vec<u32> = cores.iter().filter_map(|c| c.max_khz).collect();
    freqs.sort_unstable();
    freqs.dedup();
    for c in cores {
        c.cluster = c
            .max_khz
            .and_then(|f| freqs.iter().position(|x| *x == f))
            .unwrap_or(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// A scratch copy of tests/fixtures/cpu that a test can mutate between samples.
    struct Tree(PathBuf);

    impl Tree {
        fn from_fixture() -> Tree {
            let src = crate::testutil::manifest_dir().join("tests/fixtures/cpu");
            let dst = std::env::temp_dir().join(format!(
                "termtop-cpu-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            let t = Tree(dst); // owned first, so a failed copy still cleans up
            copy_dir(&src, &t.0);
            t
        }
        fn empty() -> Tree {
            let dst = std::env::temp_dir().join(format!(
                "termtop-cpu-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            fs::create_dir_all(&dst).unwrap();
            Tree(dst)
        }
        fn write(&self, rel: &str, content: &str) {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }
        /// Add `idle_us` to state3 `time` and `uses` to state3 `usage` of `cpu`.
        fn advance(&self, cpu: &str, idle_us: u64, uses: u64) {
            for (file, add) in [("time", idle_us), ("usage", uses)] {
                let p = self.0.join(format!("{cpu}/cpuidle/state3/{file}"));
                let v: u64 = fs::read_to_string(&p).unwrap().trim().parse().unwrap();
                fs::write(p, format!("{}\n", v + add)).unwrap();
            }
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn copy_dir(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for e in fs::read_dir(src).unwrap() {
            let e = e.unwrap();
            let to = dst.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                copy_dir(&e.path(), &to);
            } else {
                fs::copy(e.path(), to).unwrap();
            }
        }
    }

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    // ---- pure function -------------------------------------------------

    #[test]
    fn load_floor_follows_the_mediatek_marker_unless_given() {
        let mtk = Tree::empty();
        mtk.write(
            "rq-stats/cpu_normalized_load",
            "cpu(0): load(rel/abs) = 1/2\n",
        );
        let other = Tree::empty();
        assert_eq!(load_floor(None, &mtk.0), 15.0, "MediaTek idles at about 15");
        assert_eq!(load_floor(None, &other.0), 0.0);
        assert_eq!(load_floor(Some(3.0), &mtk.0), 3.0, "the flag wins");
        assert_eq!(
            load_floor(Some(0.0), &mtk.0),
            0.0,
            "an explicit zero turns it off"
        );
    }

    #[test]
    fn busy_pct_half_idle() {
        assert_eq!(busy_pct(0, 500_000, 1_000_000, false, None), Some(50.0));
    }

    #[test]
    fn busy_pct_clamps_to_0_100() {
        assert_eq!(busy_pct(0, 2_000_000, 1_000_000, false, None), Some(0.0));
    }

    #[test]
    fn busy_pct_ambiguous_carries_previous() {
        assert_eq!(busy_pct(5, 5, 1_000_000, true, Some(37.0)), Some(37.0));
        assert_eq!(busy_pct(5, 5, 1_000_000, true, None), None);
    }

    #[test]
    fn counter_reset_is_none() {
        assert_eq!(busy_pct(1_000, 500, 1_000_000, false, None), None);
    }

    #[test]
    fn zero_wall_time_is_none() {
        assert_eq!(busy_pct(0, 0, 0, false, None), None);
    }

    // ---- sampler -------------------------------------------------------

    #[test]
    fn first_sample_has_no_percentages() {
        let t = Tree::from_fixture();
        let mut s = CpuSampler::new(&t.0, None);
        let snap = s.sample(Instant::now());
        assert!(snap.cores.iter().all(|c| c.busy_pct.is_none()));
        assert_eq!(snap.total_pct, None);
    }

    #[test]
    fn reset_makes_the_next_sample_a_fresh_baseline() {
        let t = Tree::from_fixture();
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        s.sample(t0);
        t.advance("cpu0", 500_000, 1);
        assert!(s.sample(at(t0, 1)).cores[0].busy_pct.is_some());
        s.reset();
        t.advance("cpu0", 500_000, 1);
        let after = s.sample(at(t0, 90));
        assert!(
            after.cores.iter().all(|c| c.busy_pct.is_none()),
            "a pause is not a window"
        );
        assert_eq!(after.total_pct, None);
        t.advance("cpu0", 500_000, 1);
        assert!(
            s.sample(at(t0, 91)).cores[0].busy_pct.is_some(),
            "rates resume one tick later"
        );
    }

    #[test]
    fn idle_counters_give_busy_pct() {
        let t = Tree::from_fixture();
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        s.sample(t0);
        t.advance("cpu0", 500_000, 1);
        let snap = s.sample(at(t0, 1));
        let pct = snap.cores[0].busy_pct.unwrap();
        assert!((pct - 50.0).abs() < 0.01, "got {pct}");
    }

    #[test]
    fn ambiguous_for_3_ticks_becomes_unknown() {
        let t = Tree::from_fixture();
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        s.sample(t0);
        t.advance("cpu0", 500_000, 1);
        assert!(s.sample(at(t0, 1)).cores[0].busy_pct.is_some());
        // counters now frozen: 80%-busy -> deep sleep, or idle -> pinned
        let carried_1 = s.sample(at(t0, 2)).cores[0].busy_pct;
        let carried_2 = s.sample(at(t0, 3)).cores[0].busy_pct;
        let unknown = s.sample(at(t0, 4)).cores[0].busy_pct;
        assert!(
            carried_1.is_some() && carried_2.is_some(),
            "first two ambiguous ticks carry"
        );
        assert_eq!(carried_1, carried_2);
        assert_eq!(
            unknown, None,
            "third consecutive ambiguous tick must report unknown"
        );
    }

    #[test]
    fn fresh_counters_reset_the_ambiguous_streak() {
        let t = Tree::from_fixture();
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        s.sample(t0);
        t.advance("cpu0", 500_000, 1);
        s.sample(at(t0, 1));
        s.sample(at(t0, 2)); // ambiguous 1
        s.sample(at(t0, 3)); // ambiguous 2
        t.advance("cpu0", 250_000, 1);
        assert!(
            s.sample(at(t0, 4)).cores[0].busy_pct.is_some(),
            "fresh counters"
        );
        assert!(
            s.sample(at(t0, 5)).cores[0].busy_pct.is_some(),
            "streak restarted: carried, not None"
        );
    }

    #[test]
    fn ema_smooths_between_fresh_samples() {
        let t = Tree::from_fixture();
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        s.sample(t0);
        t.advance("cpu0", 500_000, 1); // 50% busy
        s.sample(at(t0, 1));
        t.advance("cpu0", 1_000_000, 1); // raw 0% busy
        let pct = s.sample(at(t0, 2)).cores[0].busy_pct.unwrap();
        assert!(
            pct > 0.0 && pct < 50.0,
            "EMA should land between old and new, got {pct}"
        );
    }

    #[test]
    fn missing_online_file_means_online() {
        let t = Tree::from_fixture();
        assert!(!t.0.join("cpu0/online").exists());
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        s.sample(t0);
        t.advance("cpu0", 500_000, 1);
        let snap = s.sample(at(t0, 1));
        assert!(snap.cores[0].online);
        assert!(snap.cores[0].busy_pct.is_some());
    }

    #[test]
    fn online_zero_is_offline() {
        let t = Tree::from_fixture();
        let snap = CpuSampler::new(&t.0, None).sample(Instant::now());
        assert!(!snap.cores[1].online);
    }

    #[test]
    fn online_core_without_cpuidle_dir_is_none() {
        let t = Tree::from_fixture();
        t.write("cpu1/online", "1\n");
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        s.sample(t0);
        t.advance("cpu0", 500_000, 1);
        let snap = s.sample(at(t0, 1));
        assert!(snap.cores[1].online);
        assert_eq!(snap.cores[1].busy_pct, None);
        assert!(snap.cores[0].busy_pct.is_some(), "other cores unaffected");
    }

    #[test]
    fn offline_core_has_no_panic_and_na() {
        let t = Tree::from_fixture();
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        s.sample(t0);
        t.advance("cpu0", 500_000, 1);
        t.advance("cpu2", 100_000, 1);
        let snap = s.sample(at(t0, 1));
        assert_eq!(snap.cores[1].busy_pct, None);
        assert!(!snap.cores[1].online);
        assert!(snap.cores[0].busy_pct.is_some());
    }

    #[test]
    fn clusters_group_by_max_freq() {
        let t = Tree::empty();
        for (i, f) in [
            1800000, 1800000, 1800000, 1800000, 1800000, 1800000, 2400000, 2400000,
        ]
        .iter()
        .enumerate()
        {
            t.write(
                &format!("cpu{i}/cpufreq/cpuinfo_max_freq"),
                &format!("{f}\n"),
            );
        }
        let snap = CpuSampler::new(&t.0, None).sample(Instant::now());
        let clusters: Vec<usize> = snap.cores.iter().map(|c| c.cluster).collect();
        assert_eq!(clusters, vec![0, 0, 0, 0, 0, 0, 1, 1]);
    }

    #[test]
    fn cores_are_numerically_ordered_even_past_cpu9() {
        let t = Tree::empty();
        for i in [0, 2, 10, 1] {
            t.write(&format!("cpu{i}/cpufreq/cpuinfo_max_freq"), "1000000\n");
        }
        t.write("cpufreq/policy0", "ignored\n"); // non-cpuN entries are skipped
        let snap = CpuSampler::new(&t.0, None).sample(Instant::now());
        let ids: Vec<usize> = snap.cores.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![0, 1, 2, 10]);
    }

    #[test]
    fn total_is_mean_of_online_cores() {
        let t = Tree::from_fixture();
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        s.sample(t0);
        t.advance("cpu0", 500_000, 1); // 50%
        t.advance("cpu2", 0, 1); // woke and never idled: 100%
        let snap = s.sample(at(t0, 1));
        let total = snap.total_pct.unwrap();
        assert!(
            (total - 75.0).abs() < 0.01,
            "offline cpu1 excluded, got {total}"
        );
    }

    #[test]
    fn frequency_fields_are_read() {
        let t = Tree::from_fixture();
        let snap = CpuSampler::new(&t.0, None).sample(Instant::now());
        let c0 = &snap.cores[0];
        assert_eq!(c0.cur_khz, Some(1_287_000));
        assert_eq!(c0.max_khz, Some(2_000_000));
        assert!(
            c0.time_in_state.is_empty(),
            "no panel shows it, so it is not read every tick"
        );
        let snap = CpuSampler::new(&t.0, None)
            .with_time_in_state()
            .sample(Instant::now());
        let c0 = &snap.cores[0];
        assert_eq!(c0.time_in_state.len(), 16);
        assert_eq!(c0.time_in_state[0], (2_000_000, 32_716));
    }

    #[test]
    fn max_khz_is_cached_after_first_successful_read() {
        let t = Tree::from_fixture();
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        assert_eq!(s.sample(t0).cores[0].max_khz, Some(2_000_000));
        std::fs::remove_file(t.0.join("cpu0/cpufreq/cpuinfo_max_freq")).unwrap();
        assert_eq!(s.sample(at(t0, 1)).cores[0].max_khz, Some(2_000_000));
    }

    #[test]
    fn max_khz_retried_until_core_exposes_it() {
        let t = Tree::empty();
        t.write("cpu0/online", "1\n");
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        assert_eq!(s.sample(t0).cores[0].max_khz, None);
        t.write("cpu0/cpufreq/cpuinfo_max_freq", "1800000\n");
        assert_eq!(s.sample(at(t0, 1)).cores[0].max_khz, Some(1_800_000));
    }

    #[test]
    fn time_in_state_ignores_garbage_lines() {
        assert_eq!(
            parse_time_in_state("1000 5\nbad line\n\n2000 x\n3000 7\n"),
            vec![(1000, 5), (3000, 7)]
        );
    }

    // ---- MediaTek rq-stats tie-break ------------------------------------

    /// Real capture from the Dimensity 800U test phone.
    const REAL_LOAD: &str = "cpu(0): load(rel/abs) = 15/7\ncpu(1): load(rel/abs) = 72/46\ncpu(2): load(rel/abs) = 100/100\ncpu(3): load(rel/abs) = 0/0\nhtask_threshold=920, total_htask#=1\ncluster0: current_htask#=0\n";

    #[test]
    fn parse_normalized_load_reads_rel_per_core() {
        let m = parse_normalized_load(REAL_LOAD);
        assert_eq!(m.len(), 4);
        assert_eq!(m[&0], 15.0);
        assert_eq!(m[&2], 100.0);
        assert_eq!(m[&3], 0.0);
    }

    #[test]
    fn parse_normalized_load_ignores_garbage() {
        let m = parse_normalized_load(
            "cpu(x): load(rel/abs) = 1/1\ncpu(1): nonsense\ncpu(2): load(rel/abs) = 250/9\n\n",
        );
        assert!(!m.contains_key(&1));
        assert_eq!(m[&2], 100.0, "values are clamped to 100");
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn ambiguous_tick_uses_normalized_load_for_pinned_core() {
        let t = Tree::from_fixture();
        t.write(
            "rq-stats/cpu_normalized_load",
            "cpu(0): load(rel/abs) = 100/100\n",
        );
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        s.sample(t0);
        for k in 1..=5 {
            // idle counters frozen: a pinned core never enters idle
            assert_eq!(
                s.sample(at(t0, k)).cores[0].busy_pct,
                Some(100.0),
                "tick {k}"
            );
        }
    }

    #[test]
    fn ambiguous_tick_uses_normalized_load_for_sleeping_core() {
        let t = Tree::from_fixture();
        t.write(
            "rq-stats/cpu_normalized_load",
            "cpu(0): load(rel/abs) = 0/0\n",
        );
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        s.sample(t0);
        t.advance("cpu0", 500_000, 1);
        s.sample(at(t0, 1)); // 50% so the carried value would be non-zero
        for k in 2..=6 {
            assert_eq!(s.sample(at(t0, k)).cores[0].busy_pct, Some(0.0), "tick {k}");
        }
    }

    #[test]
    fn normalized_load_does_not_override_moving_counters() {
        let t = Tree::from_fixture();
        t.write(
            "rq-stats/cpu_normalized_load",
            "cpu(0): load(rel/abs) = 100/100\n",
        );
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        s.sample(t0);
        t.advance("cpu0", 500_000, 1);
        let pct = s.sample(at(t0, 1)).cores[0].busy_pct.unwrap();
        assert!(
            (pct - 50.0).abs() < 0.01,
            "cpuidle wins when counters moved, got {pct}"
        );
    }

    #[test]
    fn core_without_cpuidle_uses_normalized_load() {
        let t = Tree::from_fixture();
        t.write("cpu1/online", "1\n");
        t.write(
            "rq-stats/cpu_normalized_load",
            "cpu(1): load(rel/abs) = 40/20\n",
        );
        let mut s = CpuSampler::new(&t.0, None);
        let t0 = Instant::now();
        s.sample(t0);
        assert_eq!(s.sample(at(t0, 1)).cores[1].busy_pct, Some(40.0));
    }

    // ---- /proc/stat method --------------------------------------------

    fn stat_fixture() -> PathBuf {
        crate::testutil::manifest_dir().join("tests/fixtures/proc_stat_sample")
    }

    #[test]
    fn proc_stat_method_when_readable() {
        let t = Tree::from_fixture();
        let stat = stat_fixture();
        let snap = CpuSampler::new(&t.0, Some(&stat)).sample(Instant::now());
        assert_eq!(snap.method, "proc_stat");
        let snap = CpuSampler::new(&t.0, None).sample(Instant::now());
        assert_eq!(snap.method, "cpuidle");
    }

    #[test]
    fn unreadable_or_empty_proc_stat_falls_back_to_cpuidle() {
        let t = Tree::from_fixture();
        let missing = t.0.join("no-such-stat");
        assert_eq!(
            CpuSampler::new(&t.0, Some(&missing))
                .sample(Instant::now())
                .method,
            "cpuidle"
        );
        t.write("empty-stat", "");
        let empty = t.0.join("empty-stat");
        assert_eq!(
            CpuSampler::new(&t.0, Some(&empty))
                .sample(Instant::now())
                .method,
            "cpuidle"
        );
    }

    #[test]
    fn proc_stat_computes_busy_from_jiffies() {
        let t = Tree::from_fixture();
        t.write(
            "stat",
            "cpu0 100 0 100 700 100 0 0 0 0 0\ncpu1 0 0 0 0 0 0 0 0 0 0\n",
        );
        let stat = t.0.join("stat");
        let mut s = CpuSampler::new(&t.0, Some(&stat));
        let t0 = Instant::now();
        s.sample(t0);
        // cpu0: +100 total jiffies of which +25 idle(+iowait) -> 75% busy
        t.write(
            "stat",
            "cpu0 150 0 125 720 105 0 0 0 0 0\ncpu1 0 0 0 0 0 0 0 0 0 0\n",
        );
        let snap = s.sample(at(t0, 1));
        let pct = snap.cores[0].busy_pct.unwrap();
        assert!((pct - 75.0).abs() < 0.01, "got {pct}");
    }
}
