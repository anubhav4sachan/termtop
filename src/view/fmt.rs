//! Number formatting shared by the panels, `--once` and the clock.

/// `512B`, `1.5K`, `12M`, `3.4G`: binary units, one decimal under 10, none above.
pub fn bytes(n: u64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    // 1023.9 would print as "1024"; carry it into the next unit instead
    if i < U.len() - 1 && v >= 1023.5 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 || v >= 9.95 {
        format!("{v:.0}{}", U[i])
    } else {
        format!("{v:.1}{}", U[i])
    }
}

pub fn kb(n_kb: u64) -> String {
    bytes(n_kb.saturating_mul(1024))
}

/// `1.2M/s`; `n/a` for an unknown rate (never `0B/s`).
pub fn rate(bps: Option<f64>) -> String {
    match bps {
        Some(v) if v.is_finite() && v >= 0.0 => format!("{}/s", bytes(v as u64)),
        _ => "n/a".into(),
    }
}

/// `5m`, `18h`, `2d3h`: for the header.
pub fn uptime_short(s: u64) -> String {
    let (d, h, m) = (s / 86_400, s % 86_400 / 3600, s % 3600 / 60);
    match (d, h) {
        (0, 0) => format!("{m}m"),
        (0, _) => format!("{h}h"),
        _ => format!("{d}d{h}h"),
    }
}

/// A battery time as `45m` or `9h20m`; past two days it is `>48h` (the estimate is noise).
pub fn eta(s: u64) -> String {
    if s > 48 * 3600 {
        return ">48h".into();
    }
    match (s / 3600, s % 3600 / 60) {
        (0, m) => format!("{m}m"),
        (h, m) => format!("{h}h{m:02}m"),
    }
}

/// The bash script's wording: `23 hrs 45 mins`, `1 day 3 hrs 5 mins`, `1 min`.
pub fn uptime_long(s: u64) -> String {
    let (d, h, m) = (s / 86_400, s % 86_400 / 3600, s % 3600 / 60);
    let plural = |n: u64, one: &'static str, many: &'static str| if n == 1 { one } else { many };
    let mut out = String::new();
    if d > 0 {
        out += &format!("{d} {} ", plural(d, "day", "days"));
    }
    if h > 0 || d > 0 {
        out += &format!("{h} {} ", plural(h, "hr", "hrs"));
    }
    out + &format!("{m} {}", plural(m, "min", "mins"))
}

/// `HH:MM` for a unix time at `offset_s` east of UTC.
pub fn clock(unix_s: i64, offset_s: i64) -> String {
    let t = (unix_s + offset_s).rem_euclid(86_400);
    format!("{:02}:{:02}", t / 3600, t % 3600 / 60)
}

/// `+0530` / `-0800` (what `date +%z` prints) to seconds east of UTC.
pub fn parse_utc_offset(s: &str) -> Option<i64> {
    let s = s.trim();
    let sign = match s.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let d = &s[1..];
    if d.len() != 4 || !d.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (h, m): (i64, i64) = (d[..2].parse().ok()?, d[2..].parse().ok()?);
    (h <= 14 && m < 60).then_some(sign * (h * 3600 + m * 60))
}

/// UTC offset to use for the clock. The C library's answer is trusted unless it is 0 and there
/// is no `/etc/localtime`: a static musl binary on Android has no zone database, so it says 0
/// whether `TZ` is unset or names a zone. Then `date +%z` is asked, once.
pub fn resolve_utc_offset(
    libc_offset: i64,
    localtime_exists: bool,
    date_z: impl FnOnce() -> Option<String>,
) -> i64 {
    if libc_offset != 0 || localtime_exists {
        return libc_offset;
    }
    date_z().and_then(|s| parse_utc_offset(&s)).unwrap_or(0)
}

/// The name for the header: `--name`, else the host name, else (when that is only the
/// `localhost` Android reports) the device model from `model` (`getprop ro.product.model`).
/// `model` is only called when it is needed; blank output counts as none.
pub fn resolve_host(
    name: Option<&str>,
    hostname: String,
    model: impl FnOnce() -> Option<String>,
) -> String {
    if let Some(n) = name {
        return n.to_string();
    }
    if !hostname.is_empty() && hostname != "localhost" {
        return hostname;
    }
    model()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "localhost".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eta_is_hours_and_minutes_capped_at_two_days() {
        for (s, want) in [
            (0, "0m"),
            (59, "0m"),
            (45 * 60, "45m"),
            (3600, "1h00m"),
            (9 * 3600 + 20 * 60 + 59, "9h20m"),
            (48 * 3600, "48h00m"),
            (48 * 3600 + 60, ">48h"),
            (u64::MAX, ">48h"),
        ] {
            assert_eq!(eta(s), want, "{s}");
        }
    }

    #[test]
    fn host_prefers_name_then_a_real_hostname_then_the_device_model() {
        let never = || -> Option<String> { panic!("must not fork") };
        let model = || Some("  motorola edge 20 fusion\n".to_string());
        assert_eq!(resolve_host(Some("nas"), "x".into(), never), "nas");
        assert_eq!(resolve_host(None, "myphone".into(), never), "myphone");
        assert_eq!(
            resolve_host(None, "localhost".into(), model),
            "motorola edge 20 fusion"
        );
        assert_eq!(
            resolve_host(None, String::new(), model),
            "motorola edge 20 fusion"
        );
        assert_eq!(resolve_host(Some("nas"), "localhost".into(), never), "nas");
        assert_eq!(resolve_host(None, "localhost".into(), || None), "localhost");
        assert_eq!(
            resolve_host(None, "localhost".into(), || Some(" \n".into())),
            "localhost"
        );
    }

    #[test]
    fn bytes_units_and_rounding() {
        for (n, s) in [
            (0, "0B"),
            (512, "512B"),
            (1536, "1.5K"),
            (10 * 1024, "10K"),
            (1023 * 1024, "1023K"),
            (1024 * 1024 - 1, "1.0M"),
            (5_872_025_600, "5.5G"),
            (u64::MAX, "16777216T"),
        ] {
            assert_eq!(bytes(n), s, "{n}");
        }
    }

    #[test]
    fn rate_is_na_for_unknown_never_zero() {
        assert_eq!(rate(None), "n/a");
        assert_eq!(rate(Some(f64::NAN)), "n/a");
        assert_eq!(rate(Some(-1.0)), "n/a");
        assert_eq!(rate(Some(0.0)), "0B/s");
        assert_eq!(rate(Some(1_258_291.0)), "1.2M/s");
    }

    #[test]
    fn uptime_wording_matches_the_bash_script() {
        assert_eq!(uptime_long(23 * 3600 + 45 * 60), "23 hrs 45 mins");
        assert_eq!(
            uptime_long(86_400 + 3 * 3600 + 5 * 60),
            "1 day 3 hrs 5 mins"
        );
        assert_eq!(uptime_long(2 * 86_400 + 60), "2 days 0 hrs 1 min");
        assert_eq!(uptime_long(60), "1 min");
        assert_eq!(uptime_long(0), "0 mins");
        assert_eq!(uptime_short(300), "5m");
        assert_eq!(uptime_short(18 * 3600 + 59), "18h");
        assert_eq!(uptime_short(2 * 86_400 + 3 * 3600), "2d3h");
    }

    #[test]
    fn clock_applies_the_offset_and_wraps() {
        assert_eq!(clock(0, 0), "00:00");
        assert_eq!(clock(3600 * 23 + 60 * 59, 0), "23:59");
        assert_eq!(clock(0, 19_800), "05:30");
        assert_eq!(clock(0, -3600), "23:00");
        assert_eq!(clock(-1, 0), "23:59");
    }

    #[test]
    fn utc_offset_accepts_up_to_plus_1459_and_no_further() {
        assert_eq!(parse_utc_offset("+1400"), Some(50_400)); // Kiritimati
        assert_eq!(parse_utc_offset("+1459"), Some(14 * 3600 + 59 * 60));
        assert_eq!(parse_utc_offset("+1500"), None);
        assert_eq!(parse_utc_offset("-1400"), Some(-50_400));
        assert_eq!(parse_utc_offset("-1500"), None);
    }

    #[test]
    fn bytes_round_to_one_decimal_below_9_95_and_none_from_there() {
        assert_eq!(bytes(10_188), "9.9K"); // 9.949K
        assert_eq!(bytes(10_189), "10K"); // 9.950K would otherwise print as "10.0K"
    }

    #[test]
    fn a_tz_name_the_library_cannot_load_still_asks_date() {
        // Termux with TZ=Asia/Kolkata: static musl reads no Android zone database and says 0
        assert_eq!(
            resolve_utc_offset(0, false, || Some("+0530".into())),
            19_800
        );
    }

    #[test]
    fn utc_offset_parsing() {
        assert_eq!(parse_utc_offset("+0530\n"), Some(19_800));
        assert_eq!(parse_utc_offset("-0800"), Some(-28_800));
        assert_eq!(parse_utc_offset("+0000"), Some(0));
        for bad in [
            "",
            "0530",
            "+05",
            "+05:30",
            "+9900",
            "+0560",
            "x",
            "+0530; rm",
        ] {
            assert_eq!(parse_utc_offset(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn date_is_only_run_when_nothing_says_the_zone_is_utc() {
        let boom = || -> Option<String> { panic!("must not fork date") };
        assert_eq!(resolve_utc_offset(19_800, false, boom), 19_800);
        assert_eq!(
            resolve_utc_offset(0, true, boom),
            0,
            "/etc/localtime exists"
        );
        assert_eq!(
            resolve_utc_offset(0, false, || Some("+0530".into())),
            19_800
        );
        assert_eq!(resolve_utc_offset(0, false, || None), 0);
        assert_eq!(resolve_utc_offset(0, false, || Some("garbage".into())), 0);
    }

    #[test]
    fn a_short_utc_offset_is_rejected() {
        assert_eq!(parse_utc_offset("+053"), None);
        assert_eq!(parse_utc_offset("+05a0"), None);
    }
}
