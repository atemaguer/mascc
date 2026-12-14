//! The event envelope: the CloudEvents 1.0 shape (JSON format), for events a component emits.
//!
//! - `type` carries a major version as its last segment: `dev.mascc.board.item.posted.v1` ([`EventType`]). Within a
//!   major version changes are additive; a breaking change is a new major version.
//! - `dataschema` names the schema of `data` (a URI, or `name@version`).
//! - Attributes this build does not know are kept in [`Envelope::extensions`] and written back as they came, and an
//!   unknown `type` is not an error: consumers pass through what they do not understand.

use crate::{Error, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

pub const SPEC_VERSION: &str = "1.0";
pub const JSON: &str = "application/json";

/// A CloudEvents event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub specversion: String,
    /// Unique per `source`: a consumer that sees an (id, source) twice has seen one event.
    pub id: String,
    /// What emitted it, as a URI reference (`mascc://board/<project>`).
    pub source: String,
    /// What happened, with its major version ([`EventType`]).
    #[serde(rename = "type")]
    pub event_type: String,
    /// What it is about, within the source (an item, a task, a lease).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// When it happened, RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataschema: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datacontenttype: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    /// Extension attributes (CloudEvents: lowercase letters and digits), unknown ones included.
    #[serde(flatten)]
    pub extensions: BTreeMap<String, serde_json::Value>,
}

impl Envelope {
    /// An event with JSON data.
    pub fn new(id: impl Into<String>, source: impl Into<String>, event_type: &EventType, data: impl Serialize) -> Result<Envelope> {
        let data = serde_json::to_value(data).map_err(|e| Error::Invalid(format!("event data: {e}")))?;
        Ok(Envelope {
            specversion: SPEC_VERSION.to_string(),
            id: id.into(),
            source: source.into(),
            event_type: event_type.to_string(),
            subject: None,
            time: None,
            dataschema: None,
            datacontenttype: Some(JSON.to_string()),
            data: Some(data),
            extensions: BTreeMap::new(),
        })
    }

    pub fn subject(mut self, subject: impl Into<String>) -> Envelope {
        self.subject = Some(subject.into());
        self
    }

    pub fn dataschema(mut self, schema: impl Into<String>) -> Envelope {
        self.dataschema = Some(schema.into());
        self
    }

    /// Set `time` from epoch ms (UTC, millisecond precision).
    pub fn time_ms(mut self, ms: i64) -> Envelope {
        self.time = Some(format_rfc3339_ms(ms));
        self
    }

    pub fn extension(mut self, name: impl Into<String>, value: impl Into<serde_json::Value>) -> Envelope {
        self.extensions.insert(name.into(), value.into());
        self
    }

    /// The type, parsed. An error if it has no major version (the event still passes through).
    pub fn parsed_type(&self) -> Result<EventType> {
        self.event_type.parse()
    }

    /// `time` as epoch ms.
    pub fn time_as_ms(&self) -> Option<Result<i64>> {
        self.time.as_deref().map(parse_rfc3339_ms)
    }

    pub fn data_as<T: DeserializeOwned>(&self) -> Result<Option<T>> {
        self.data.clone().map(|d| serde_json::from_value(d).map_err(|e| Error::Invalid(format!("event data: {e}")))).transpose()
    }

    /// Check what CloudEvents requires: `specversion` 1.0, non-empty `id`, `source` and `type`; extension names of
    /// lowercase letters and digits; `time` in RFC 3339.
    pub fn validate(&self) -> Result<()> {
        if self.specversion != SPEC_VERSION {
            return Err(Error::Invalid(format!("specversion {:?}, expected {SPEC_VERSION}", self.specversion)));
        }
        for (what, v) in [("id", &self.id), ("source", &self.source), ("type", &self.event_type)] {
            if v.is_empty() {
                return Err(Error::Invalid(format!("empty {what}")));
            }
        }
        for name in self.extensions.keys() {
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
                return Err(Error::Invalid(format!("extension attribute {name:?}: use lowercase letters and digits")));
            }
        }
        if let Some(t) = self.time_as_ms() {
            t?;
        }
        Ok(())
    }
}

/// An event type with its major version: `<name>.v<major>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EventType {
    /// Reverse-DNS, dot-separated: `dev.mascc.board.item.posted`.
    pub name: String,
    pub major: u32,
}

impl EventType {
    pub fn new(name: impl Into<String>, major: u32) -> EventType {
        EventType { name: name.into(), major }
    }
}

impl fmt::Display for EventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.v{}", self.name, self.major)
    }
}

impl FromStr for EventType {
    type Err = Error;
    fn from_str(s: &str) -> Result<EventType> {
        let bad = || Error::Invalid(format!("event type {s:?}: expected <name>.v<major>"));
        let (name, v) = s.rsplit_once('.').ok_or_else(bad)?;
        let major = v.strip_prefix('v').filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())).ok_or_else(bad)?;
        if name.is_empty() {
            return Err(bad());
        }
        Ok(EventType { name: name.to_string(), major: major.parse().map_err(|_| bad())? })
    }
}

/// Epoch ms as RFC 3339 UTC: `2026-12-02T13:45:00.123Z`.
pub fn format_rfc3339_ms(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let in_day = ms.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    let (h, mi, s, milli) = (in_day / 3_600_000, in_day / 60_000 % 60, in_day / 1000 % 60, in_day % 1000);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{milli:03}Z")
}

/// RFC 3339 (`Z` or a `±hh:mm` offset; a fraction of any length, cut to ms) as epoch ms.
pub fn parse_rfc3339_ms(s: &str) -> Result<i64> {
    let bad = || Error::Invalid(format!("time {s:?}: expected RFC 3339"));
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't') || b[13] != b':' || b[16] != b':' {
        return Err(bad());
    }
    let num = |r: std::ops::Range<usize>| -> Result<i64> {
        let part = s.get(r).ok_or_else(bad)?;
        if !part.bytes().all(|c| c.is_ascii_digit()) {
            return Err(bad());
        }
        part.parse().map_err(|_| bad())
    };
    let (y, mo, d, h, mi, sec) = (num(0..4)?, num(5..7)?, num(8..10)?, num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return Err(bad());
    }
    let mut i = 19;
    let mut milli = 0i64;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return Err(bad());
        }
        let frac = &s[start..i.min(start + 3)];
        milli = format!("{frac:0<3}").parse().map_err(|_| bad())?;
    }
    let offset_min = match &s[i..] {
        "Z" | "z" => 0,
        o if o.len() == 6 && (o.starts_with('+') || o.starts_with('-')) && o.as_bytes()[3] == b':' => {
            let sign = if o.starts_with('-') { -1 } else { 1 };
            sign * (num(i + 1..i + 3)? * 60 + num(i + 4..i + 6)?)
        }
        _ => return Err(bad()),
    };
    let days = days_from_civil(y, mo, d);
    Ok(((days * 86_400 + h * 3600 + mi * 60 + sec - offset_min * 60) * 1000) + milli)
}

// Howard Hinnant's civil-date algorithms.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trips_and_keeps_unknown_attributes() {
        let t = EventType::new("dev.mascc.board.item.posted", 1);
        let e = Envelope::new("01J", "mascc://board/p", &t, json!({ "text": "hi" }))
            .unwrap()
            .subject("item/01J")
            .dataschema("mascc.board.item@1")
            .time_ms(1_764_683_100_123)
            .extension("revision", 42);
        e.validate().unwrap();
        let text = serde_json::to_string(&e).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["type"], "dev.mascc.board.item.posted.v1");
        assert_eq!(v["specversion"], "1.0");
        assert_eq!(v["revision"], 42);
        assert_eq!(v["time"], "2025-12-02T13:45:00.123Z");
        let back: Envelope = serde_json::from_str(&text).unwrap();
        assert_eq!(back, e);
        assert_eq!(back.parsed_type().unwrap(), t);

        let foreign = json!({ "specversion": "1.0", "id": "x", "source": "elsewhere", "type": "com.example.thing",
                              "traceparent": "00-ab", "data": [1, 2] });
        let f: Envelope = serde_json::from_value(foreign.clone()).unwrap();
        assert!(f.parsed_type().is_err(), "no major version, but it still passes through");
        assert_eq!(serde_json::to_value(&f).unwrap(), foreign);
    }

    #[test]
    fn types_need_a_major_version() {
        assert_eq!("a.b.v12".parse::<EventType>().unwrap(), EventType::new("a.b", 12));
        for bad in ["a.b", "a.b.v", "a.b.vx", ".v1", "v1", "a.b.V1"] {
            assert!(bad.parse::<EventType>().is_err(), "{bad}");
        }
    }

    #[test]
    fn times() {
        for ms in [0, 1, 951_782_400_000, 1_764_683_100_123, -86_400_001, 4_102_444_800_000] {
            assert_eq!(parse_rfc3339_ms(&format_rfc3339_ms(ms)).unwrap(), ms, "{}", format_rfc3339_ms(ms));
        }
        assert_eq!(format_rfc3339_ms(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(parse_rfc3339_ms("2025-12-02T14:45:00.1234+01:00").unwrap(), 1_764_683_100_123);
        assert_eq!(parse_rfc3339_ms("2025-12-02T13:45:00Z").unwrap(), 1_764_683_100_000);
        for bad in ["2025-12-02 13:45:00Z", "2025-13-02T13:45:00Z", "2025-12-02T13:45:00", "2025-12-02T13:45:00.Z"] {
            assert!(parse_rfc3339_ms(bad).is_err(), "{bad}");
        }
        let mut e = Envelope::new("1", "s", &EventType::new("a", 1), json!(null)).unwrap();
        e.time = Some("yesterday".into());
        assert!(e.validate().is_err());
        e.time = None;
        e.extensions.insert("Bad_Name".into(), json!(1));
        assert!(e.validate().is_err());
    }
}
