//! Battery from `termux-battery-status` JSON: validation of Android's sentinel values,
//! power, and a smoothed time-to-empty / time-to-full estimate.

use crate::json::{scan_flat, JsonVal};

/// Weight of the newest current reading (samples arrive every ~10 s).
const EMA_ALPHA: f64 = 0.3;
/// Currents beyond 10 A are fuel-gauge garbage on a phone.
const MAX_CURRENT_UA: u32 = 10_000_000;
const MAX_STATUS_CHARS: usize = 32;

/// The fields we use, each validated; `None` when absent or implausible.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RawBattery {
    pub pct: Option<u8>,
    pub status: String,
    pub temp_c: Option<f32>,
    pub voltage_mv: Option<u32>,
    pub current_ua: Option<i32>,
    pub current_avg_ua: Option<i32>,
    pub charge_counter_uah: Option<i64>,
    /// Is a cable in? `Some(false)` for `UNPLUGGED`, `Some(true)` for `PLUGGED_*`.
    pub plugged: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Battery {
    pub pct: Option<u8>,
    pub status: String,
    pub temp_c: Option<f32>,
    pub voltage_mv: Option<u32>,
    /// Instantaneous current (sign as reported; direction is decided by `status`).
    pub current_ua: Option<i32>,
    pub watts: Option<f32>,
    /// Seconds to empty (discharging) or to full (charging); never capped here.
    pub eta_s: Option<u64>,
    pub charging: bool,
    /// Is a cable in? `status` can still say `DISCHARGING` on a weak charger.
    pub plugged: Option<bool>,
}

fn within<T: TryFrom<i64>>(v: f64, lo: f64, hi: f64) -> Option<T> {
    (v.is_finite() && v >= lo && v <= hi)
        .then(|| T::try_from(v.round() as i64).ok())
        .flatten()
}

/// Parses the command's stdout. Leading noise before the `{` is skipped.
/// `None` when nothing battery-like is present.
pub fn parse_battery(s: &str) -> Option<RawBattery> {
    let pairs = scan_flat(&s[s.find('{')?..]);
    let num = |k: &str| {
        pairs.iter().find_map(|(key, v)| match v {
            JsonVal::Num(n) if key == k => Some(*n),
            _ => None,
        })
    };
    let status = pairs.iter().find_map(|(k, v)| match v {
        JsonVal::Str(s) if k == "status" => {
            Some(s.chars().take(MAX_STATUS_CHARS).collect::<String>())
        }
        _ => None,
    });
    let plugged = pairs.iter().find_map(|(k, v)| match v {
        JsonVal::Str(s) if k == "plugged" => match s.as_str() {
            "UNPLUGGED" => Some(false),
            s if s.starts_with("PLUGGED_") => Some(true),
            _ => None,
        },
        _ => None,
    });
    const KNOWN: [&str; 7] = [
        "percentage",
        "status",
        "voltage",
        "temperature",
        "current",
        "current_average",
        "charge_counter",
    ];
    if !pairs.iter().any(|(k, _)| KNOWN.contains(&k.as_str())) {
        return None;
    }
    Some(RawBattery {
        pct: num("percentage").and_then(|v| within(v, 0.0, 100.0)),
        status: status.unwrap_or_else(|| "UNKNOWN".into()),
        temp_c: num("temperature").and_then(|v| (v.abs() <= 200.0).then_some(v as f32)),
        voltage_mv: num("voltage").and_then(|v| within(v, 1.0, 100_000.0)),
        current_ua: num("current").and_then(|v| within(v, i32::MIN as f64, i32::MAX as f64)),
        current_avg_ua: num("current_average")
            .and_then(|v| within(v, i32::MIN as f64, i32::MAX as f64)),
        charge_counter_uah: num("charge_counter").and_then(|v| within(v, -1e12, 1e12)),
        plugged,
    })
}

/// A usable current: not 0 ("no data"), not `i32::MIN` ("unsupported"), at most 10 A.
fn valid_current(c: &i32) -> bool {
    *c != 0 && *c != i32::MIN && c.unsigned_abs() <= MAX_CURRENT_UA
}

/// Below this a fuel gauge is reading noise, and `charge / 1 µA` is a multi-century ETA.
const MIN_ETA_UA: u32 = 1_000;

/// Smooths the discharge/charge current between polls.
#[derive(Default)]
pub struct EtaState {
    ema_ua: Option<f64>,
    status: Option<String>,
}

impl EtaState {
    /// Forget the average (call after a pause with skipped polls).
    pub fn reset(&mut self) {
        *self = EtaState::default();
    }

    pub fn update(&mut self, raw: &RawBattery) -> Battery {
        if self.status.as_deref() != Some(raw.status.as_str()) {
            self.ema_ua = None; // plugged/unplugged: do not blend old and new current
            self.status = Some(raw.status.clone());
        }
        let discharging = raw.status.eq_ignore_ascii_case("DISCHARGING");
        let charging = raw.status.eq_ignore_ascii_case("CHARGING");
        let instant = raw.current_ua.filter(valid_current);
        let average = raw.current_avg_ua.filter(valid_current);
        let display = instant.or(average);
        let watts = (discharging || charging)
            .then(|| Some(raw.voltage_mv? as f64 * f64::from(display?.unsigned_abs()) / 1e9))
            .flatten()
            .map(|w| w as f32);

        let mut eta_s = None;
        if let Some(c) = (discharging || charging)
            .then(|| {
                let usable = |c: Option<i32>| c.filter(|c| c.unsigned_abs() >= MIN_ETA_UA);
                usable(average).or(usable(instant))
            })
            .flatten()
        {
            let x = f64::from(c.unsigned_abs());
            let ema = match self.ema_ua {
                Some(e) => EMA_ALPHA * x + (1.0 - EMA_ALPHA) * e,
                None => x,
            };
            self.ema_ua = Some(ema);
            let counter = raw.charge_counter_uah.filter(|&c| c > 0).map(|c| c as f64);
            let remaining_uah = match (counter, raw.pct) {
                (Some(c), _) if discharging => Some(c),
                // capacity is only knowable from counter and percentage away from the extremes
                (Some(c), Some(p @ 5..=99)) => Some(c / (f64::from(p) / 100.0) - c),
                _ => None,
            };
            eta_s = remaining_uah
                .map(|r| r / ema * 3600.0)
                .filter(|s| s.is_finite() && *s >= 0.0)
                .map(|s| s.round() as u64);
        }
        Battery {
            pct: raw.pct,
            status: raw.status.clone(),
            temp_c: raw.temp_c,
            voltage_mv: raw.voltage_mv,
            current_ua: display,
            watts,
            eta_s,
            charging,
            plugged: raw.plugged,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: &str = include_str!("../../tests/fixtures/battery.json");

    fn raw(json: &str) -> RawBattery {
        parse_battery(json).unwrap_or_else(|| panic!("no battery in {json}"))
    }

    fn json(status: &str, pct: i64, counter: i64, current: i64, avg: i64) -> String {
        format!(
            r#"{{"status":"{status}","percentage":{pct},"voltage":4108,"temperature":25.0,"current":{current},"current_average":{avg},"charge_counter":{counter}}}"#
        )
    }

    fn eta(j: &str) -> Battery {
        EtaState::default().update(&raw(j))
    }

    #[test]
    fn parses_real_fixture() {
        let r = raw(REAL);
        assert_eq!(r.pct, Some(74));
        assert_eq!(r.status, "DISCHARGING");
        assert_eq!(r.temp_c, Some(23.6));
        assert_eq!(r.voltage_mv, Some(4082));
        assert_eq!(r.current_ua, Some(-55500));
        assert_eq!(r.current_avg_ua, Some(-13400));
        assert_eq!(r.charge_counter_uah, Some(3_648_940));
        let b = EtaState::default().update(&r);
        assert_eq!(b.pct, Some(74));
        assert!(!b.charging);
        assert!(b.eta_s.is_some_and(|s| s > 3600), "{b:?}");
    }

    #[test]
    fn watts_units() {
        let b = eta(&json("DISCHARGING", 50, 3_000_000, -54300, -54300));
        let w = b.watts.unwrap();
        assert!((w - 0.223).abs() < 0.001, "{w}");
        assert_eq!(b.current_ua, Some(-54300));
        assert_eq!(b.voltage_mv, Some(4108));
    }

    #[test]
    fn plugged_is_read_from_the_cable_field_and_reaches_the_battery() {
        let with = |p: &str| {
            let j = format!(r#"{{"status":"DISCHARGING","percentage":50,"plugged":"{p}"}}"#);
            (
                raw(&j).plugged,
                EtaState::default().update(&raw(&j)).plugged,
            )
        };
        assert_eq!(with("UNPLUGGED"), (Some(false), Some(false)));
        for p in ["PLUGGED_AC", "PLUGGED_USB", "PLUGGED_WIRELESS"] {
            assert_eq!(with(p), (Some(true), Some(true)), "{p}");
        }
        assert_eq!(
            with("WHATEVER"),
            (None, None),
            "unknown wording is no information"
        );
        assert_eq!(raw(r#"{"percentage":50}"#).plugged, None, "absent");
        assert_eq!(
            raw(REAL).plugged,
            Some(false),
            "the real phone fixture is unplugged"
        );
    }

    #[test]
    fn eta_discharging() {
        // 3_000_000 µAh at 50 mA is 60 h
        let b = eta(&json("DISCHARGING", 50, 3_000_000, -50_000, -50_000));
        assert_eq!(b.eta_s, Some(60 * 3600));
        assert!(!b.charging);
    }

    #[test]
    fn eta_charging_needs_pct_5_to_99() {
        // capacity = 2_000_000 / 0.5 = 4 Ah; 2 Ah left at 500 mA = 4 h
        let b = eta(&json("CHARGING", 50, 2_000_000, 500_000, 500_000));
        assert_eq!(b.eta_s, Some(4 * 3600));
        assert!(b.charging);
        for pct in [0, 4, 100] {
            let b = eta(&json("CHARGING", pct, 2_000_000, 500_000, 500_000));
            assert_eq!(b.eta_s, None, "pct {pct}");
            assert!(b.watts.is_some(), "power still known at pct {pct}");
        }
        assert!(eta(&json("CHARGING", 5, 200_000, 500_000, 500_000))
            .eta_s
            .is_some());
        assert!(eta(&json("CHARGING", 99, 3_960_000, 500_000, 500_000))
            .eta_s
            .is_some());
    }

    #[test]
    fn direction_comes_from_status_not_current_sign() {
        // some drivers report a positive current while discharging
        let b = eta(&json("DISCHARGING", 50, 3_000_000, 50_000, 50_000));
        assert_eq!(b.eta_s, Some(60 * 3600));
    }

    #[test]
    fn eta_none_when_full_or_not_charging() {
        for s in ["FULL", "NOT_CHARGING", "UNKNOWN", "weird"] {
            let b = eta(&json(s, 100, 4_000_000, -50_000, -50_000));
            assert_eq!((b.eta_s, b.watts), (None, None), "{s}");
            assert!(!b.charging);
        }
    }

    #[test]
    fn i32_min_current_is_invalid() {
        let b = eta(&json(
            "DISCHARGING",
            50,
            3_000_000,
            i32::MIN as i64,
            i32::MIN as i64,
        ));
        assert_eq!((b.eta_s, b.watts), (None, None));
        assert_eq!(b.current_ua, None);
    }

    #[test]
    fn zero_current_average_falls_back_to_current() {
        let b = eta(&json("DISCHARGING", 50, 3_000_000, -50_000, 0));
        assert_eq!(b.eta_s, Some(60 * 3600));
        let b = eta(&json(
            "DISCHARGING",
            50,
            3_000_000,
            -50_000,
            i32::MIN as i64,
        ));
        assert_eq!(b.eta_s, Some(60 * 3600));
    }

    #[test]
    fn current_average_preferred_for_eta_when_valid() {
        let b = eta(&json("DISCHARGING", 50, 3_000_000, -100_000, -50_000));
        assert_eq!(b.eta_s, Some(60 * 3600));
        assert_eq!(
            b.current_ua,
            Some(-100_000),
            "display current stays instantaneous"
        );
    }

    #[test]
    fn current_over_10a_invalid() {
        let b = eta(&json("DISCHARGING", 50, 3_000_000, -20_000_000, 0));
        assert_eq!((b.eta_s, b.watts), (None, None));
        let b = eta(&json("DISCHARGING", 50, 3_000_000, -10_000_000, 0));
        assert!(b.eta_s.is_some(), "exactly 10 A is still valid");
    }

    #[test]
    fn charge_counter_nonpositive_gives_no_eta() {
        for c in [0, -1, i32::MIN as i64] {
            let b = eta(&json("DISCHARGING", 50, c, -50_000, -50_000));
            assert_eq!(b.eta_s, None, "counter {c}");
            assert!(b.watts.is_some());
        }
    }

    #[test]
    fn ema_smooths_within_one_status() {
        let mut s = EtaState::default();
        s.update(&raw(&json(
            "DISCHARGING",
            50,
            3_000_000,
            -100_000,
            -100_000,
        )));
        let b = s.update(&raw(&json("DISCHARGING", 50, 3_000_000, -50_000, -50_000)));
        // ema = 0.3 * 50_000 + 0.7 * 100_000 = 85_000 µA
        let want = (3_000_000.0 / 85_000.0 * 3600.0) as u64;
        assert!(
            b.eta_s.unwrap().abs_diff(want) <= 1,
            "{:?} vs {want}",
            b.eta_s
        );
    }

    #[test]
    fn ema_resets_on_status_change() {
        let mut s = EtaState::default();
        s.update(&raw(&json(
            "DISCHARGING",
            50,
            2_000_000,
            -400_000,
            -400_000,
        )));
        s.update(&raw(&json(
            "DISCHARGING",
            50,
            2_000_000,
            -400_000,
            -400_000,
        )));
        // plugged in: the new estimate must not blend with the old 400 mA discharge
        let b = s.update(&raw(&json("CHARGING", 50, 2_000_000, 500_000, 500_000)));
        assert_eq!(b.eta_s, Some(4 * 3600));
    }

    #[test]
    fn explicit_reset_forgets_the_average() {
        let mut s = EtaState::default();
        s.update(&raw(&json(
            "DISCHARGING",
            50,
            3_000_000,
            -100_000,
            -100_000,
        )));
        s.reset();
        let b = s.update(&raw(&json("DISCHARGING", 50, 3_000_000, -50_000, -50_000)));
        assert_eq!(b.eta_s, Some(60 * 3600));
    }

    #[test]
    fn garbage_is_none() {
        for s in ["", "garbage", "[1,2]", "{}", r#"{"foo":1}"#, "\0\u{1}"] {
            assert!(parse_battery(s).is_none(), "{s:?}");
        }
    }

    #[test]
    fn missing_fields_give_partial_battery() {
        let b = EtaState::default().update(&raw(r#"{"percentage":60,"status":"DISCHARGING"}"#));
        assert_eq!(b.pct, Some(60));
        assert_eq!(b.status, "DISCHARGING");
        assert_eq!(
            (b.voltage_mv, b.current_ua, b.watts, b.eta_s, b.temp_c),
            (None, None, None, None, None)
        );
        let b = EtaState::default().update(&raw(r#"{"voltage":4000}"#));
        assert_eq!(b.pct, None);
        assert_eq!(b.status, "UNKNOWN");
    }

    #[test]
    fn leading_noise_line_is_skipped() {
        let noisy = format!("Unsupported argument type: --el api_server_starttime 7\n{REAL}");
        assert_eq!(raw(&noisy).pct, Some(74));
    }

    #[test]
    fn out_of_range_values_are_none_not_clamped() {
        let r = raw(r#"{"percentage":150,"temperature":1e9,"voltage":-5,"status":"FULL"}"#);
        assert_eq!((r.pct, r.temp_c, r.voltage_mv), (None, None, None));
        let r = raw(r#"{"percentage":-1,"voltage":0}"#);
        assert_eq!((r.pct, r.voltage_mv), (None, None));
    }

    #[test]
    fn sub_milliamp_noise_gives_no_eta_but_still_shows_power() {
        for ua in [1, -1, 999, -999] {
            let b = eta(&json("DISCHARGING", 50, 3_000_000, ua, ua));
            assert_eq!(b.eta_s, None, "{ua} uA");
            assert!(b.watts.is_some(), "{ua} uA");
        }
        let b = eta(&json("DISCHARGING", 50, 3_000_000, -1000, -1000));
        assert!(b.eta_s.is_some(), "1 mA is the floor");
        // noisy average falls back to a usable instantaneous current
        let b = eta(&json("DISCHARGING", 50, 3_000_000, -50_000, 3));
        assert_eq!(b.eta_s, Some(60 * 3600));
    }

    #[test]
    fn range_limits_are_inclusive() {
        let r =
            |pct: &str, temp: &str| raw(&format!(r#"{{"percentage":{pct},"temperature":{temp}}}"#));
        assert_eq!(
            (r("0", "200").pct, r("0", "200").temp_c),
            (Some(0), Some(200.0))
        );
        assert_eq!(
            (r("100", "-200").pct, r("100", "-200").temp_c),
            (Some(100), Some(-200.0))
        );
        assert_eq!(
            (r("101", "200.5").pct, r("101", "200.5").temp_c),
            (None, None)
        );
    }
}
