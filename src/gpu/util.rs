//! Utilization and effective clock from one counter dump.
//!
//! Calibrated on motonas (Mali-G57 MC3, r32p1) with a `clpeak` OpenCL run, see spec §11:
//! block 0 (job manager) word 6 is `GPU_ACTIVE`, the cycles the GPU was busy during the
//! interval since the previous dump. It is a per-interval delta (not cumulative), reads 0
//! while the GPU is power-gated, and reaches about 940 M cycles per second when saturated.
//! There is no free-running cycle counter and no readable clock, so the load is expressed
//! against the highest clock seen: `util = active-cycles-per-second / peak`.

pub const GPU_ACTIVE_BLOCK: usize = 0;
pub const GPU_ACTIVE_WORD: usize = 6;

/// Shorter intervals are noise; longer ones can overflow the 32-bit counter (about 4.3 s
/// at 1 GHz), so neither gives a number.
const MIN_DT_NS: u64 = 100_000_000;
const MAX_DT_NS: u64 = 4_000_000_000;

/// Clock at which a fully busy GPU was measured, in MHz; 0 means "not known, learn it".
/// Mali-G57 (0x9093) on motonas: 43 busy seconds, median 938, maximum 943.
pub fn reference_mhz(product_id: u32) -> f32 {
    if product_id == 0x9093 {
        940.0
    } else {
        0.0
    }
}

/// `(eff_mhz, util_pct)` for a dump taken `dt_ns` after the previous one. `peak_mhz` is the
/// running reference clock and only ever rises. `None` for both when no honest number
/// exists; an idle (power-gated) GPU is a real 0, not unknown.
pub fn derive(blocks: &[[u32; 64]], dt_ns: u64, peak_mhz: &mut f32) -> (Option<f32>, Option<f32>) {
    if !(MIN_DT_NS..=MAX_DT_NS).contains(&dt_ns) {
        return (None, None);
    }
    let Some(jm) = blocks.get(GPU_ACTIVE_BLOCK) else {
        return (None, None);
    };
    let active = f64::from(jm[GPU_ACTIVE_WORD]);
    let eff = (active / (dt_ns as f64 / 1e9) / 1e6) as f32;
    if eff > *peak_mhz {
        *peak_mhz = eff;
    }
    let util = if *peak_mhz > 0.0 {
        (eff / *peak_mhz * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    (Some(eff), Some(util))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUMPS: &str = include_str!("../../tests/fixtures/gpu_dumps.txt");

    /// `(ts_ns, 20 blocks)` of dump `index` from the captured clpeak run.
    fn dump(index: u32) -> (u64, Vec<[u32; 64]>) {
        let mut found = false;
        let (mut ts, mut blocks) = (0u64, vec![[0u32; 64]; 20]);
        for line in DUMPS.lines().filter(|l| !l.starts_with('#')) {
            if let Some(rest) = line.strip_prefix("S ") {
                let (i, t) = rest.split_once(" ts=").unwrap();
                found = i.parse::<u32>().unwrap() == index;
                if found {
                    ts = t.parse().unwrap();
                }
            } else if found {
                let (b, words) = line.split_once(' ').unwrap();
                let b: usize = b[1..].parse().unwrap();
                for kv in words.split_whitespace() {
                    let (w, v) = kv.split_once('=').unwrap();
                    blocks[b][w.parse::<usize>().unwrap()] = v.parse().unwrap();
                }
            }
        }
        assert!(ts > 0, "dump {index} not in fixture");
        (ts, blocks)
    }

    fn at(index: u32, peak: &mut f32) -> (Option<f32>, Option<f32>) {
        let (t0, _) = dump(index - 1);
        let (t1, b1) = dump(index);
        derive(&b1, t1 - t0, peak)
    }

    fn close(v: Option<f32>, want: f32, tol: f32) -> bool {
        v.is_some_and(|v| (v - want).abs() <= tol)
    }

    #[test]
    fn util_from_known_blocks() {
        let mut peak = reference_mhz(0x9093);
        assert_eq!(
            peak, 940.0,
            "Mali-G57 saturates at about 940 MHz on the test phone"
        );
        // 18: the GPU powered up late in the interval (87 M active cycles in 1.001 s)
        let (eff, util) = at(18, &mut peak);
        assert!(
            close(eff, 87.2, 0.3) && close(util, 9.3, 0.1),
            "{eff:?} {util:?}"
        );
        // 19: a saturated second (914.6 M active cycles)
        let (eff, util) = at(19, &mut peak);
        assert!(
            close(eff, 913.7, 0.5) && close(util, 97.2, 0.1),
            "{eff:?} {util:?}"
        );
        // 24: a pause between kernels (720.7 M)
        let (eff, util) = at(24, &mut peak);
        assert!(
            close(eff, 720.0, 0.5) && close(util, 76.6, 0.1),
            "{eff:?} {util:?}"
        );
        // 61: the load has ended; the GPU is power-gated and every counter reads zero
        let (eff, util) = at(61, &mut peak);
        assert_eq!((eff, util), (Some(0.0), Some(0.0)));
        assert_eq!(peak, 940.0, "none of that raised the reference clock");
    }

    #[test]
    fn a_faster_reading_raises_the_reference_and_caps_at_100() {
        let mut peak = reference_mhz(0x9093);
        // 31: 964.9 M cycles in 1.023 s = 943.1 MHz, above the 940 MHz seed
        let (eff, util) = at(31, &mut peak);
        assert!(close(eff, 943.1, 0.5), "{eff:?}");
        assert_eq!(util, Some(100.0));
        assert!((peak - 943.1).abs() < 0.5);
    }

    #[test]
    fn unknown_gpu_learns_its_peak_clock() {
        assert_eq!(reference_mhz(0x1234), 0.0);
        let mut peak = 0.0;
        let one_s = 1_000_000_000;
        let mut blocks = vec![[0u32; 64]; 20];
        blocks[GPU_ACTIVE_BLOCK][GPU_ACTIVE_WORD] = 600_000_000;
        assert_eq!(
            derive(&blocks, one_s, &mut peak).1,
            Some(100.0),
            "first busy sample defines the peak"
        );
        blocks[GPU_ACTIVE_BLOCK][GPU_ACTIVE_WORD] = 300_000_000;
        assert!(close(derive(&blocks, one_s, &mut peak).1, 50.0, 0.01));
        // idle with nothing learned yet is 0%, not unknown
        let mut fresh = 0.0;
        assert_eq!(
            derive(&vec![[0u32; 64]; 20], one_s, &mut fresh),
            (Some(0.0), Some(0.0))
        );
    }

    #[test]
    fn unusable_intervals_give_no_number() {
        let mut peak = 940.0;
        let blocks = vec![[0u32; 64]; 20];
        assert_eq!(
            derive(&blocks, 50_000_000, &mut peak),
            (None, None),
            "under 100 ms"
        );
        assert_eq!(
            derive(&blocks, 5_000_000_000, &mut peak),
            (None, None),
            "32-bit counter may have wrapped"
        );
        assert_eq!(derive(&blocks, 0, &mut peak), (None, None));
        assert_eq!(
            derive(&[], 1_000_000_000, &mut peak),
            (None, None),
            "no job-manager block"
        );
    }
}
