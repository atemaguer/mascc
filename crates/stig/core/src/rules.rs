//! Finding rules, ESLint-style: every finding id is a rule with a level ("error" blocks the landing from
//! the rule's min_severity up, "warn" is shown, "off" is not reported). The `isolation` preset sets the default level
//! of every anomaly rule and what the landing checks; the policy's `rules` entries override it, per rule.

use crate::types::{Finding, Severity};
use serde_json::{json, Map, Value};

pub const RULE_IDS: &[&str] = &["ww", "stale_read", "dirty_read", "write_skew", "read_version_mismatch", "phantom", "isolation_violation", "opaque"];
pub const RULE_LEVELS: &[&str] = &["error", "warn", "off"];
pub const ISOLATIONS: &[&str] = &["read-committed", "snapshot", "serializable"];
pub const ANOMALY_RULES: &[&str] = &["ww", "dirty_read", "stale_read", "read_version_mismatch", "write_skew", "phantom"];
pub const DEFAULT_ISOLATION: &str = "serializable";

/// A rule's options (all optional when written; min_severity always set when effective).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RuleOptions {
    pub min_severity: Option<Severity>,
    /// dirty_read: 'stall' | 'reject'
    pub contention: Option<&'static str>,
    /// write_skew: 'both' | 'incoming' | 'outgoing'
    pub direction: Option<&'static str>,
}

impl RuleOptions {
    /// As JSON, in the order min_severity, contention, direction (the order the TypeScript build writes them).
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        if let Some(s) = self.min_severity {
            m.insert("min_severity".into(), json!(s.as_str()));
        }
        if let Some(c) = self.contention {
            m.insert("contention".into(), json!(c));
        }
        if let Some(d) = self.direction {
            m.insert("direction".into(), json!(d));
        }
        Value::Object(m)
    }
    /// The option names a rule takes, in order.
    pub fn allowed(id: &str) -> &'static [&'static str] {
        match id {
            "dirty_read" => &["min_severity", "contention"],
            "write_skew" => &["min_severity", "direction"],
            _ => &["min_severity"],
        }
    }
    /// Each rule's default options.
    pub fn defaults(id: &str) -> RuleOptions {
        RuleOptions {
            min_severity: Some(Severity::High),
            contention: (id == "dirty_read").then_some("stall"),
            direction: (id == "write_skew").then_some("both"),
        }
    }
}

/// A `rules` entry as the policy wrote it.
#[derive(Debug, Clone, PartialEq)]
pub struct RuleOverride {
    pub level: &'static str,
    /// Some (possibly empty) when the entry was `[level, { … }]`.
    pub options: Option<RuleOptions>,
}

impl RuleOverride {
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("level".into(), json!(self.level));
        if let Some(o) = &self.options {
            m.insert("options".into(), o.to_json());
        }
        Value::Object(m)
    }
}

/// A rule's effective setting, and where its level came from: 'preset' | 'rules' | 'default'.
#[derive(Debug, Clone, PartialEq)]
pub struct RuleSetting {
    pub level: &'static str,
    pub options: RuleOptions,
    pub source: &'static str,
}

impl RuleSetting {
    pub fn min_severity(&self) -> Severity {
        self.options.min_severity.unwrap_or(Severity::High)
    }
    pub fn to_json(&self) -> Value {
        json!({ "level": self.level, "options": self.options.to_json(), "source": self.source })
    }
}

/// The effective rules, one per RULE_IDS entry, in that order.
#[derive(Debug, Clone, PartialEq)]
pub struct Rules(pub Vec<(&'static str, RuleSetting)>);

impl Rules {
    pub fn get(&self, id: &str) -> Option<&RuleSetting> {
        self.0.iter().find(|(k, _)| *k == id).map(|(_, v)| v)
    }
    pub fn to_json(&self) -> Value {
        Value::Object(self.0.iter().map(|(k, v)| (k.to_string(), v.to_json())).collect())
    }
}

/// What each preset checks and lets through.
pub struct Preset {
    pub levels: &'static [(&'static str, &'static str)],
    /// How the landing validates reads (landing.reads) unless the policy sets it.
    pub reads: &'static str,
    pub lets: &'static str,
}

pub fn preset(isolation: &str) -> &'static Preset {
    static SERIALIZABLE: Preset = Preset {
        levels: &[("ww", "error"), ("dirty_read", "error"), ("stale_read", "error"), ("read_version_mismatch", "error"), ("write_skew", "error"), ("phantom", "error")],
        reads: "read-set",
        lets: "nothing: every anomaly blocks (from min_severity \"high\")",
    };
    static SNAPSHOT: Preset = Preset {
        levels: &[("ww", "error"), ("dirty_read", "error"), ("stale_read", "warn"), ("read_version_mismatch", "warn"), ("write_skew", "warn"), ("phantom", "warn")],
        reads: "snapshot",
        lets: "the anomalies snapshot isolation allows: write skew, stale reads, read-version mismatches and phantoms are reported, not blocked",
    };
    static READ_COMMITTED: Preset = Preset {
        levels: &[("ww", "error"), ("dirty_read", "error"), ("stale_read", "warn"), ("read_version_mismatch", "warn"), ("write_skew", "warn"), ("phantom", "warn")],
        reads: "read-committed",
        lets: "everything but write-write conflicts and dirty reads: those are reported, not blocked; reads are validated against the latest committed version",
    };
    match isolation {
        "snapshot" => &SNAPSHOT,
        "read-committed" => &READ_COMMITTED,
        _ => &SERIALIZABLE,
    }
}

fn own_default(id: &str) -> Option<&'static str> {
    match id {
        "isolation_violation" => Some("error"),
        "opaque" => Some("warn"),
        _ => None,
    }
}

fn merge(base: &RuleOptions, over: &RuleOptions) -> RuleOptions {
    RuleOptions {
        min_severity: over.min_severity.or(base.min_severity),
        contention: over.contention.or(base.contention),
        direction: over.direction.or(base.direction),
    }
}

/// Effective rules for a preset with the policy's `rules` entries on top.
pub fn resolve_rules(isolation: &str, overrides: &[(&'static str, RuleOverride)]) -> Rules {
    let p = preset(isolation);
    Rules(
        RULE_IDS
            .iter()
            .map(|&id| {
                let from_preset = p.levels.iter().find(|(k, _)| *k == id).map(|(_, l)| *l);
                let base = RuleSetting {
                    level: from_preset.or(own_default(id)).unwrap_or("warn"),
                    options: RuleOptions::defaults(id),
                    source: if from_preset.is_some() { "preset" } else { "default" },
                };
                let s = match overrides.iter().find(|(k, _)| *k == id) {
                    Some((_, o)) => RuleSetting {
                        level: o.level,
                        options: merge(&base.options, o.options.as_ref().unwrap_or(&RuleOptions::default())),
                        source: "rules",
                    },
                    None => base,
                };
                (id, s)
            })
            .collect(),
    )
}

/// The rule a finding kind belongs to; None for notification-only kinds.
pub fn rule_of(kind: &str) -> Option<&'static str> {
    RULE_IDS.iter().copied().find(|id| *id == kind)
}

/// Is this direction of write_skew checked?
pub fn direction_on(rules: &Rules, direction: &str) -> bool {
    let Some(r) = rules.get("write_skew") else { return true };
    let other = if direction == "incoming" { "outgoing" } else { "incoming" };
    r.level != "off" && r.options.direction.unwrap_or("both") != other
}

/// Is a rule (and, for write_skew, a direction) computed at all?
pub fn rule_on(rules: &Rules, kind: &str, direction: Option<&str>) -> bool {
    let Some(id) = rule_of(kind) else { return true };
    if id == "write_skew" {
        return direction_on(rules, direction.unwrap_or("incoming"));
    }
    rules.get(id).is_none_or(|r| r.level != "off")
}

/// A finding's level: its rule's, except that "error" applies from the rule's min_severity up.
pub fn level_of(rules: &Rules, kind: &str, severity: Severity, direction: Option<&str>) -> &'static str {
    let Some(id) = rule_of(kind) else { return "warn" };
    if !rule_on(rules, kind, direction) {
        return "off";
    }
    let r = rules.get(id).expect("every rule id is resolved");
    if r.level == "error" && (severity.rank() < r.min_severity().rank() || severity == Severity::Info) {
        return "warn";
    }
    r.level
}

/// The findings reported under the rules ("off" ones dropped), each with its level set.
pub fn apply_rules(rules: &Rules, findings: Vec<Finding>) -> Vec<Finding> {
    findings
        .into_iter()
        .filter_map(|mut f| {
            let level = level_of(rules, &f.kind, f.severity, f.direction.as_deref());
            if level == "off" {
                return None;
            }
            f.level = Some(level.to_string());
            Some(f)
        })
        .collect()
}

/// "error" findings block a landing.
pub fn blocks(f: &Finding) -> bool {
    f.level.as_deref() == Some("error")
}

/// A rule's setting as policy.json writes it: "error", or ["error", { … }] when an option differs from its default.
pub fn entry_of(id: &str, s: &RuleSetting) -> Value {
    let d = RuleOptions::defaults(id);
    let changed = RuleOptions {
        min_severity: s.options.min_severity.filter(|v| Some(*v) != d.min_severity),
        contention: s.options.contention.filter(|v| Some(*v) != d.contention),
        direction: s.options.direction.filter(|v| Some(*v) != d.direction),
    };
    if changed == RuleOptions::default() {
        json!(s.level)
    } else {
        json!([s.level, changed.to_json()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets() {
        let r = resolve_rules("snapshot", &[]);
        assert_eq!(r.get("ww").unwrap().level, "error");
        assert_eq!(r.get("stale_read").unwrap().level, "warn");
        assert_eq!(r.get("isolation_violation").unwrap().source, "default");
        assert_eq!(r.get("opaque").unwrap().level, "warn");
        assert_eq!(r.0.len(), RULE_IDS.len());
    }

    #[test]
    fn levels() {
        let over = [("ww", RuleOverride { level: "error", options: Some(RuleOptions { min_severity: Some(Severity::Medium), ..Default::default() }) })];
        let r = resolve_rules("serializable", &over);
        assert_eq!(level_of(&r, "ww", Severity::Medium, None), "error");
        assert_eq!(level_of(&r, "ww", Severity::Low, None), "warn");
        assert_eq!(level_of(&r, "stale_read", Severity::Medium, None), "warn");
        assert_eq!(level_of(&r, "stale_read", Severity::High, None), "error");
        assert_eq!(level_of(&r, "checkpoint", Severity::High, None), "warn");
        let ws = [("write_skew", RuleOverride { level: "error", options: Some(RuleOptions { direction: Some("incoming"), ..Default::default() }) })];
        let r = resolve_rules("serializable", &ws);
        assert_eq!(level_of(&r, "write_skew", Severity::High, Some("outgoing")), "off");
        assert_eq!(level_of(&r, "write_skew", Severity::High, Some("incoming")), "error");
        assert_eq!(entry_of("write_skew", r.get("write_skew").unwrap()), json!(["error", {"direction": "incoming"}]));
        assert_eq!(entry_of("ww", r.get("ww").unwrap()), json!("error"));
    }
}
