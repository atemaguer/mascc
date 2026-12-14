//! Shared helpers of the read-side commands: time and duration formatting, colours, table layout,
//! identities, and call/access summaries. Text that tests check is reproduced character for character.

use chrono::{Datelike, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};
use serde_json::Value;
use std::io::IsTerminal;
use std::path::Path;

/// How a finding or edge kind reads in text output.
pub fn kind_text(kind: &str) -> String {
    match kind {
        "ww" => "write-write conflict".into(),
        "wr" => "write-read dependency".into(),
        "rw" => "read-write anti-dependency".into(),
        "resting" => "read version".into(),
        k => k.into(),
    }
}

/// A user-facing usage error: the command prints `mascc <cmd>: <message>` and exits 1.
#[derive(Debug)]
pub struct UsageError(pub String);

/// Parse a positive integer option (src/format.ts parseCount).
pub fn parse_count(name: &str, v: Option<&str>, dflt: i64) -> Result<i64, UsageError> {
    let Some(v) = v else { return Ok(dflt) };
    match js_to_number(v) {
        Some(n) if n.fract() == 0.0 && n >= 1.0 => Ok(n as i64),
        _ => Err(UsageError(format!("--{name} must be a positive integer, got '{v}'"))),
    }
}

/// JavaScript's `Number(s)` for decimal strings (whitespace trimmed, "" is 0); None for NaN.
pub fn js_to_number(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return Some(0.0);
    }
    if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return i64::from_str_radix(h, 16).ok().map(|n| n as f64);
    }
    if t == "Infinity" || t == "+Infinity" {
        return Some(f64::INFINITY);
    }
    if t.chars().any(|c| c.is_ascii_alphabetic() && c != 'e' && c != 'E') {
        return None;
    }
    t.parse::<f64>().ok()
}

/// `30s`, `15m`, `2h`, `1d`, `1w` (relative to now) or an ISO date/time → epoch ms.
pub fn parse_since(s: &str, now: i64) -> Result<i64, UsageError> {
    let t = s.trim();
    let units: &[(&str, f64)] = &[("ms", 1.0), ("s", 1000.0), ("m", 60_000.0), ("h", 3_600_000.0), ("d", 86_400_000.0), ("w", 604_800_000.0)];
    for (u, mult) in units {
        if let Some(num) = t.strip_suffix(u) {
            let ok = !num.is_empty() && {
                let (a, b) = num.split_once('.').unwrap_or((num, ""));
                !a.is_empty() && a.bytes().all(|c| c.is_ascii_digit()) && (num.find('.').is_none() || (!b.is_empty() && b.bytes().all(|c| c.is_ascii_digit())))
            };
            if ok {
                let n: f64 = num.parse().unwrap_or(0.0);
                return Ok(now - (n * mult) as i64);
            }
        }
    }
    date_parse(s).ok_or_else(|| UsageError(format!("--since: expected e.g. 30s, 15m, 2h, 1d or an ISO date, got '{s}'")))
}

/// `Date.parse` for the ISO forms: a date alone is UTC, a date-time without an offset is local time.
pub fn date_parse(s: &str) -> Option<i64> {
    let t = s.trim();
    for f in ["%Y-%m-%d", "%Y-%m", "%Y"] {
        let candidate = match f {
            "%Y-%m" => format!("{t}-01"),
            "%Y" => format!("{t}-01-01"),
            _ => t.to_string(),
        };
        if (f == "%Y" && t.len() != 4) || (f == "%Y-%m" && t.len() != 7) {
            continue;
        }
        if let Ok(d) = NaiveDate::parse_from_str(&candidate, "%Y-%m-%d") {
            return Some(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?).timestamp_millis());
        }
    }
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(d.timestamp_millis());
    }
    let norm = t.replacen(' ', "T", 1);
    if let Some(z) = norm.strip_suffix('Z') {
        for f in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
            if let Ok(d) = NaiveDateTime::parse_from_str(z, f) {
                return Some(Utc.from_utc_datetime(&d).timestamp_millis());
            }
        }
    }
    for f in ["%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%dT%H:%M%:z"] {
        if let Ok(d) = chrono::DateTime::parse_from_str(&norm, f) {
            return Some(d.timestamp_millis());
        }
    }
    for f in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(d) = NaiveDateTime::parse_from_str(&norm, f) {
            return local_to_ms(&d);
        }
    }
    None
}

pub fn since_option(v: Option<&str>) -> Result<Option<i64>, UsageError> {
    v.map(|s| parse_since(s, mascc_stig_core::clock::now_ms())).transpose()
}

// ---- time ----

// Local time comes from the C library (localtime_r, mktime: TZ and the zone files, as node reads them), not from
// chrono's `Local`, which links CoreFoundation on macOS: that costs every process, the hook included, about 1 ms.

/// The local zone's offset from UTC at `secs` since the epoch.
fn local_offset(secs: i64) -> FixedOffset {
    let t = secs as libc::time_t;
    // SAFETY: localtime_r writes into the tm we own and returns it, or NULL.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
    FixedOffset::east_opt(if ok { tm.tm_gmtoff as i32 } else { 0 }).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap())
}

/// A local date-time as epoch ms (`new Date(y, m, d, h, mi, s, ms)`).
fn local_to_ms(d: &NaiveDateTime) -> Option<i64> {
    // SAFETY: mktime reads and normalizes the tm we own.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = d.year() - 1900;
    tm.tm_mon = d.month0() as i32;
    tm.tm_mday = d.day() as i32;
    tm.tm_hour = d.hour() as i32;
    tm.tm_min = d.minute() as i32;
    tm.tm_sec = d.second() as i32;
    tm.tm_isdst = -1;
    let t = unsafe { libc::mktime(&mut tm) };
    (t != -1).then(|| t as i64 * 1000 + (d.and_utc().timestamp_subsec_millis() as i64))
}

fn local(ms: i64) -> chrono::DateTime<FixedOffset> {
    let off = local_offset(ms.div_euclid(1000));
    match off.timestamp_millis_opt(ms) {
        LocalResult::Single(d) | LocalResult::Ambiguous(d, _) => d,
        LocalResult::None => off.timestamp_millis_opt(0).unwrap(),
    }
}

/// Local HH:MM:SS.mmm
pub fn fmt_clock(ms: i64) -> String {
    local(ms).format("%H:%M:%S%.3f").to_string()
}

/// Local YYYY-MM-DD
pub fn fmt_day(ms: i64) -> String {
    local(ms).format("%Y-%m-%d").to_string()
}

/// Local `YYYY-MM-DD HH:MM:SS`, or just `HH:MM:SS` when the day is today.
pub fn fmt_date_time(ms: Option<i64>, now: i64) -> String {
    let Some(ms) = ms else { return "-".into() };
    let clock = fmt_clock(ms)[..8].to_string();
    if fmt_day(ms) == fmt_day(now) {
        clock
    } else {
        format!("{} {clock}", fmt_day(ms))
    }
}

/// UTC `YYYY-MM-DDTHH:MM:SS.mmmZ` (Date.prototype.toISOString).
pub use mascc_stig_core::clock::iso;

/// `Number.prototype.toFixed`: the exact decimal value of the double, rounded half up.
pub fn to_fixed(x: f64, digits: usize) -> String {
    if !x.is_finite() {
        return mascc_stig_core::json::js_number(x);
    }
    let neg = x < 0.0;
    let exact = format!("{:.40}", x.abs());
    let (int, frac) = exact.split_once('.').unwrap_or((&exact, ""));
    let mut digits_vec: Vec<u8> = int.bytes().chain(frac.bytes().take(digits)).map(|b| b - b'0').collect();
    let next = frac.as_bytes().get(digits).map(|b| b - b'0').unwrap_or(0);
    if next >= 5 {
        let mut i = digits_vec.len();
        loop {
            if i == 0 {
                digits_vec.insert(0, 1);
                break;
            }
            i -= 1;
            if digits_vec[i] == 9 {
                digits_vec[i] = 0;
            } else {
                digits_vec[i] += 1;
                break;
            }
        }
    }
    let s: String = digits_vec.iter().map(|d| (d + b'0') as char).collect();
    let split = s.len() - digits;
    let body = if digits == 0 { s } else { format!("{}.{}", &s[..split], &s[split..]) };
    let zero = body.bytes().all(|b| b == b'0' || b == b'.');
    if neg && !zero {
        format!("-{body}")
    } else {
        body
    }
}

fn p2(n: i64) -> String {
    format!("{n:02}")
}

pub fn fmt_duration(ms: Option<f64>) -> String {
    let Some(ms) = ms.filter(|m| m.is_finite()) else { return String::new() };
    if ms < 1000.0 {
        return format!("{}ms", js_round(ms));
    }
    if ms < 60_000.0 {
        return format!("{}s", to_fixed(ms / 1000.0, 1));
    }
    if ms < 3_600_000.0 {
        return format!("{}m{}s", (ms / 60_000.0).floor() as i64, p2(((ms % 60_000.0) / 1000.0).floor() as i64));
    }
    format!("{}h{}m", (ms / 3_600_000.0).floor() as i64, p2(((ms % 3_600_000.0) / 60_000.0).floor() as i64))
}

/// Math.round: half up.
pub fn js_round(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

/// `5m ago`-style age.
pub fn fmt_age(ms: Option<i64>, now: i64) -> String {
    let Some(ms) = ms else { return "-".into() };
    let d = (now - ms).max(0);
    if d < 1000 {
        return "just now".into();
    }
    let s = fmt_duration(Some(d as f64));
    // .replace(/\.\d/, ''): the first decimal point and the digit after it
    let s = match s.find('.') {
        Some(i) if s[i + 1..].starts_with(|c: char| c.is_ascii_digit()) => format!("{}{}", &s[..i], &s[i + 2..]),
        _ => s,
    };
    format!("{s} ago")
}

pub fn fmt_bytes(n: i64) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{} KiB", to_fixed(n as f64 / 1024.0, 1))
    } else {
        format!("{} MiB", to_fixed(n as f64 / 1024.0 / 1024.0, 1))
    }
}

// ---- colours ----

#[derive(Clone, Copy)]
pub struct Colors {
    pub enabled: bool,
}

impl Colors {
    pub fn auto() -> Colors {
        Colors { enabled: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() }
    }
    fn wrap(&self, open: u8, close: u8, s: &str) -> String {
        if self.enabled && !s.is_empty() {
            format!("\x1b[{open}m{s}\x1b[{close}m")
        } else {
            s.to_string()
        }
    }
    pub fn bold(&self, s: &str) -> String {
        self.wrap(1, 22, s)
    }
    pub fn dim(&self, s: &str) -> String {
        self.wrap(2, 22, s)
    }
    pub fn red(&self, s: &str) -> String {
        self.wrap(31, 39, s)
    }
    pub fn green(&self, s: &str) -> String {
        self.wrap(32, 39, s)
    }
    pub fn yellow(&self, s: &str) -> String {
        self.wrap(33, 39, s)
    }
    pub fn blue(&self, s: &str) -> String {
        self.wrap(34, 39, s)
    }
    pub fn magenta(&self, s: &str) -> String {
        self.wrap(35, 39, s)
    }
    pub fn cyan(&self, s: &str) -> String {
        self.wrap(36, 39, s)
    }
}

/// Length in code points, ANSI colour codes left out.
pub fn visible_length(s: &str) -> usize {
    let mut n = 0;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            let mut probe = chars.clone();
            probe.next();
            let mut ok = false;
            let mut consumed = 1;
            for d in probe {
                consumed += 1;
                if d == 'm' {
                    ok = true;
                    break;
                }
                if !(d.is_ascii_digit() || d == ';') {
                    break;
                }
            }
            if ok {
                for _ in 0..consumed {
                    chars.next();
                }
                continue;
            }
        }
        n += 1;
    }
    n
}

pub fn pad(s: &str, width: usize, right: bool) -> String {
    let fill = " ".repeat(width.saturating_sub(visible_length(s)));
    if right {
        format!("{fill}{s}")
    } else {
        format!("{s}{fill}")
    }
}

/// `String.prototype.padEnd` / `padStart` by UTF-16 length (as JavaScript counts).
pub fn pad_end(s: &str, width: usize) -> String {
    let n = s.encode_utf16().count();
    format!("{s}{}", " ".repeat(width.saturating_sub(n)))
}
pub fn pad_start(s: &str, width: usize) -> String {
    let n = s.encode_utf16().count();
    format!("{}{s}", " ".repeat(width.saturating_sub(n)))
}
/// JavaScript string length (UTF-16 code units).
pub fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}
/// `s.slice(0, n)` in UTF-16 units (n within the string).
pub fn js_slice(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

#[derive(Default)]
pub struct TableOpts<'a> {
    pub header: Option<Vec<String>>,
    pub right_align: &'a [usize],
    pub indent: &'a str,
    pub gap: Option<&'a str>,
}

/// Column-aligned rows; the last column is never padded.
pub fn table(rows: &[Vec<String>], o: &TableOpts) -> String {
    let mut all: Vec<&Vec<String>> = vec![];
    if let Some(h) = &o.header {
        all.push(h);
    }
    all.extend(rows.iter());
    let n = all.iter().map(|r| r.len()).max().unwrap_or(0);
    let widths: Vec<usize> = (0..n).map(|i| all.iter().map(|r| r.get(i).map(|c| visible_length(c)).unwrap_or(0)).max().unwrap_or(0)).collect();
    let gap = o.gap.unwrap_or("  ");
    all.iter()
        .map(|r| {
            let cells: Vec<String> = r
                .iter()
                .enumerate()
                .map(|(i, cell)| if i == r.len() - 1 && !o.right_align.contains(&i) { cell.clone() } else { pad(cell, widths[i], o.right_align.contains(&i)) })
                .collect();
            format!("{}{}", o.indent, cells.join(gap)).trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One line, at most `max` code points (with "⏎" for newlines and "…" when cut).
pub fn truncate(s: &str, max: usize) -> String {
    let re = regex_lite_newlines(s);
    let chars: Vec<char> = re.chars().collect();
    if chars.len() > max {
        chars[..max - 1].iter().collect::<String>() + "…"
    } else {
        re
    }
}

/// `s.replace(/\s*\n\s*/g, ' ⏎ ')`
fn regex_lite_newlines(s: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            // find the run of whitespace; if it contains a newline, it is one separator
            let start = i;
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            let run: String = chars[start..i].iter().collect();
            if run.contains('\n') {
                // \s*\n\s* matches from the first whitespace before the first newline to the last after the last one,
                // but each newline group is matched separately only if non-whitespace separates them: one run, one match.
                out.push_str(" ⏎ ");
            } else {
                out.push_str(&run);
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

// ---- identities ----

/// `abcd1234` or `abcd1234/ef56gh` for subagents.
pub fn short_session(id: Option<&str>) -> String {
    let Some(id) = id.filter(|s| !s.is_empty()) else { return "-".into() };
    match id.find('/') {
        None => js_slice(id, 8),
        Some(slash) => {
            let head = js_slice(&id[..slash], 8);
            let tail = js_slice(&id[slash + 1..], 6);
            format!("{head}/{tail}")
        }
    }
}

/// Does a session id match a user-supplied prefix?
pub fn session_matches(id: Option<&str>, prefix: &str) -> bool {
    let Some(id) = id.filter(|s| !s.is_empty()) else { return false };
    if id.starts_with(prefix) || short_session(Some(id)).starts_with(prefix) {
        return true;
    }
    match (prefix.find('/'), id.find('/')) {
        (Some(ps), Some(is)) => id[..is].starts_with(&prefix[..ps]) && id[is + 1..].starts_with(&prefix[ps + 1..]),
        _ => false,
    }
}

pub fn basename(p: &str) -> String {
    Path::new(p).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string())
}

/// Workspace basename, plus `(branch)` when the branch name differs from it. An attached work: its agent and labels
/// (never its directory, which its host replaces at each attempt).
pub fn workspace_label(root: Option<&str>, branch: Option<&str>) -> String {
    match root {
        None => branch.map(|b| format!("?({b})")).unwrap_or_else(|| "-".into()),
        Some(r) => {
            if let Some(name) = mascc_stig_git::attached::display_at(r) {
                return name;
            }
            let base = basename(r);
            match branch {
                Some(b) if b != base => format!("{base}({b})"),
                _ => base,
            }
        }
    }
}

pub fn workspace_matches(root: Option<&str>, branch: Option<&str>, want: &str) -> bool {
    root.is_some_and(|r| basename(r) == want || r == want) || branch == Some(want)
}

pub fn status_mark(s: &str, c: &Colors) -> String {
    match s {
        "ok" => c.green("✓"),
        "failed" => c.red("✗"),
        "denied" => c.yellow("⊘"),
        "pending" => c.dim("…"),
        "abandoned" => c.dim("∅"),
        _ => c.dim("?"),
    }
}

pub fn mode_letter(m: &str) -> &'static str {
    match m {
        "read" => "R",
        "write" => "W",
        "predicate" => "P",
        "exec" => "X",
        "peek" => "K",
        _ => "?",
    }
}

/// JSON.parse of a stored column: Some(value), Some(Null) for NULL, None when it isn't JSON.
pub fn parse_json(s: Option<&str>) -> Option<Value> {
    match s {
        None => Some(Value::Null),
        Some(t) => serde_json::from_str(t).ok(),
    }
}

/// `L10-14`, `L10`, `+L10` (an insertion), or '' when unknown.
pub fn fmt_range(start: Option<i64>, end: Option<i64>) -> String {
    let Some(s) = start else { return String::new() };
    match end {
        Some(e) if e < s => format!("+L{s}"),
        Some(e) if e != s => format!("L{s}-{e}"),
        _ => format!("L{s}"),
    }
}

pub fn plural(n: i64, word: &str) -> String {
    format!("{n} {}", if n == 1 { word.to_string() } else { format!("{word}s") })
}
pub fn plural_with(n: i64, word: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { word } else { many })
}

pub fn short_oid(oid: Option<&str>) -> String {
    match oid {
        Some(o) if !o.is_empty() => js_slice(o, 7),
        _ => "∅".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_like_js() {
        assert_eq!(fmt_duration(Some(1250.0)), "1.3s");
        assert_eq!(fmt_duration(Some(999.5)), "1000ms");
        assert_eq!(fmt_duration(Some(61_000.0)), "1m01s");
        assert_eq!(fmt_duration(Some(3_720_000.0)), "1h02m");
        assert_eq!(fmt_duration(None), "");
        assert_eq!(fmt_age(Some(0), 12_300), "12s ago");
        assert_eq!(fmt_age(Some(0), 500), "just now");
        assert_eq!(to_fixed(0.125, 2), "0.13");
        assert_eq!(to_fixed(1.005, 2), "1.00");
        assert_eq!(to_fixed(99.96, 1), "100.0");
        assert_eq!(fmt_bytes(2048), "2.0 KiB");
    }

    #[test]
    fn tables_and_names() {
        let t = table(&[vec!["a".into(), "bb".into(), "c".into()], vec!["dddd".into(), "e".into(), "".into()]], &TableOpts { right_align: &[1], ..Default::default() });
        assert_eq!(t, "a     bb  c\ndddd   e");
        assert_eq!(short_session(Some("abcdefghij/klmnopqr")), "abcdefgh/klmnop");
        assert!(session_matches(Some("abcdefghij/klmnopqr"), "abc/klm"));
        assert_eq!(workspace_label(Some("/x/wt-a"), Some("a")), "wt-a(a)");
        assert_eq!(truncate("a\n  b", 10), "a ⏎ b");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(fmt_range(Some(3), Some(2)), "+L3");
    }

    #[test]
    fn since() {
        assert_eq!(parse_since("30s", 100_000).unwrap(), 70_000);
        assert_eq!(parse_since("1.5s", 10_000).unwrap(), 8_500);
        assert_eq!(parse_since("2026-11-01", 0).unwrap(), 1_793_491_200_000);
        assert_eq!(parse_since("2026-11-01T00:00:00Z", 0).unwrap(), 1_793_491_200_000);
        assert!(parse_since("yesterday", 0).is_err());
    }
}
