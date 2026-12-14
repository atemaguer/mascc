//! The parts of automation.sync that validation needs: the mode, whether mascc may bring the target
//! into a workspace, and the sentence of a refresh mascc will try again. The refresh itself is mascc-stig-live's.

use mascc_stig_core::Workspace;
use crate::{Db, Result};
use mascc_stig_core::env::env_var;
use mascc_stig_core::Policy;
use mascc_stig_store::Store;

/// automation.sync: 'off' | 'advise' | 'auto'.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshMode {
    Off,
    Advise,
    Auto,
}

impl RefreshMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RefreshMode::Off => "off",
            RefreshMode::Advise => "advise",
            RefreshMode::Auto => "auto",
        }
    }
    pub fn parse(s: &str) -> Option<RefreshMode> {
        match s {
            "off" => Some(RefreshMode::Off),
            "advise" => Some(RefreshMode::Advise),
            "auto" => Some(RefreshMode::Auto),
            _ => None,
        }
    }
}

/// The mode: MASCC_SYNC when it names one, else the policy's automation.sync.
pub fn refresh_mode(policy: &Policy) -> RefreshMode {
    env_var("MASCC_SYNC").and_then(|e| RefreshMode::parse(&e)).or_else(|| RefreshMode::parse(policy.automation.sync)).unwrap_or(RefreshMode::Auto)
}

pub use mascc_stig_store::shared::{working_sessions, Peer, WorkingOpts, OPEN_MS};

/// Policy reasons not to bring the target into this workspace, or None: the mode, the main checkout, a workspace on the
/// target itself, a checkout another session shares (workspaces.shared).
pub fn refresh_blocked(db: &Db, mode: RefreshMode, ws: &Workspace, target: Option<&str>, session: Option<&str>, now: i64) -> Result<Option<String>> {
    if mode == RefreshMode::Off {
        return Ok(Some("automation.sync is off".into()));
    }
    let Some(kind) = mascc_stig_git::kinds::of(ws) else { return Ok(Some(format!("no workspace kind {}", ws.kind))) };
    if kind.is_main_checkout(ws) {
        return Ok(Some("the main checkout".into()));
    }
    let Some(content) = kind.content(ws) else { return Ok(Some("not a git checkout".into())) };
    let branch = content.branch();
    if let Some(t) = target {
        if branch.as_deref() == Some(t) {
            return Ok(Some(format!("the workspace is on {t}")));
        }
    }
    // Shared: another top-level session works there too (without a session to compare with: two or more do).
    let root = match session {
        Some(s) => db.get_session(s)?.and_then(|r| r.parent_id).unwrap_or_else(|| s.to_string()),
        None => "\0".to_string(),
    };
    let peers = working_sessions(db, &ws.id, &root, now, WorkingOpts { top_level: true, ..Default::default() })?;
    // Sessions of this one's owner are one party with it: once quiet (its turn may have ended without a word), they
    // don't hold the sync back.
    let n = if session.is_some() { mascc_stig_store::shared::holding_back(db, &root, peers, now)?.len() } else { peers.len() };
    if n > if session.is_some() { 0 } else { 1 } {
        return Ok(Some("a checkout shared with another session".into()));
    }
    Ok(None)
}

/// The sentence of a refresh mascc will try again (a tool call or git operation is running, or it was out of time).
pub fn pending_sentence(target: &str) -> String {
    format!("mascc will bring {target} into your workspace at the next step, or run `git merge --autostash {target}`.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentence() {
        assert_eq!(pending_sentence("main"), "mascc will bring main into your workspace at the next step, or run `git merge --autostash main`.");
    }
}
