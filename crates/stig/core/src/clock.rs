//! The one clock mascc reads for "now" (spec/gaps.md U2): `MASCC_NOW=<epoch ms>` fixes it; otherwise the wall clock.
//! Measured durations (a store lock's wait, the hook's budget) use the real clocks, not this.

use std::time::{SystemTime, UNIX_EPOCH};

/// `MASCC_NOW` as epoch ms, or None when unset or not a non-negative safe integer.
pub fn fixed_now() -> Option<i64> {
    let v = std::env::var("MASCC_NOW").ok()?;
    let t = v.trim();
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: i64 = t.parse().ok()?;
    (n <= 9_007_199_254_740_991).then_some(n)
}

/// The wall clock, in epoch ms.
pub fn wall_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// "Now", in epoch ms: MASCC_NOW when set, else the wall clock.
pub fn now_ms() -> i64 {
    fixed_now().unwrap_or_else(wall_ms)
}

/// `new Date(ms).toISOString()`: UTC `YYYY-MM-DDTHH:MM:SS.mmmZ` (years 0 to 9999; empty outside them).
pub fn iso(ms: i64) -> String {
    let (days, rem) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    if !(0..=9999).contains(&y) {
        return String::new();
    }
    let (h, mi, s, milli) = (rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{milli:03}Z")
}

/// Test only (spec/hooks.md §7, `MASCC_TEST_NEWS_DELAY_MS`): how long, in ms, what an agent learns about other works is
/// held back. Digits only; unset, empty, anything else or 0: no delay (0). It emulates agents in separate sandboxes,
/// where news of a peer arrives late; the landing check never reads it.
pub fn news_delay_ms() -> i64 {
    let Ok(v) = std::env::var("MASCC_TEST_NEWS_DELAY_MS") else { return 0 };
    let t = v.trim();
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    t.parse::<i64>().unwrap_or(0).min(9_007_199_254_740_991)
}

#[cfg(test)]
mod iso_tests {
    #[test]
    fn as_to_iso_string() {
        assert_eq!(super::iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(super::iso(1_763_683_200_123), "2025-11-21T00:00:00.123Z");
        assert_eq!(super::iso(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(super::iso(-1), "1969-12-31T23:59:59.999Z");
        assert_eq!(super::iso(253_402_300_799_999), "9999-12-31T23:59:59.999Z");
    }
}
