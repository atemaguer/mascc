//! How an agent is named in messages.

/// How another agent is named in what agents read (a warning's text): its label; else `agent <session>` when its
/// session id reads as a name; else `another agent`. Never a piece of an opaque session id (a UUID, a long hex id),
/// which names nothing to the reader: the workspace and branch that follow tell two agents apart.
pub fn agent_word(label: Option<&str>, session_id: &str) -> String {
    match label.map(str::trim).filter(|l| !l.is_empty()) {
        Some(l) => l.to_string(),
        None if session_id.trim().is_empty() || opaque_id(session_id.split('/').next().unwrap_or(session_id)) => "another agent".to_string(),
        None => agent_label(None, session_id),
    }
}

/// An id no one reads as a name: a ULID, a UUID, a long hex string (a host's task key, a session id).
pub fn opaque_id(s: &str) -> bool {
    let t = s.trim();
    let crockford = t.len() == 26 && t.chars().all(|c| c.is_ascii_digit() || (c.is_ascii_uppercase() && !"ILOU".contains(c)));
    let hex: String = t.chars().filter(|c| *c != '-').collect();
    let hexish = hex.len() >= 12 && hex.chars().all(|c| c.is_ascii_hexdigit()) && t.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    crockford || hexish
}

/// How an agent is named in messages (src/live.ts agentLabel): its label, else `agent <8 chars of its session id>`
/// (the last 8 of a UUID v7, whose first characters are a timestamp shared by sessions started together).
pub fn agent_label(label: Option<&str>, session_id: &str) -> String {
    if let Some(l) = label {
        return l.to_string();
    }
    let chars: Vec<char> = session_id.chars().collect();
    let short: String = if is_uuid_v7(session_id) { chars[chars.len() - 8..].iter().collect() } else { chars.iter().take(8).collect() };
    format!("agent {short}")
}

/// `/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i`
fn is_uuid_v7(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    let hex = |p: &str| p.chars().all(|c| c.is_ascii_hexdigit());
    parts.len() == 5
        && [8, 4, 4, 4, 12].iter().zip(&parts).all(|(n, p)| p.len() == *n && hex(p))
        && parts[2].starts_with('7')
        && parts[3].chars().next().is_some_and(|c| "89abAB".contains(c))
}

/// How a session's harness is named in text (status, the shared-checkout note): the name its host gave a generic
/// session (`harness`, spec/hooks.md §12), else `Codex`, `Claude Code`, or its kind as stored.
pub fn harness_name<'a>(agent_kind: &'a str, harness: Option<&'a str>) -> &'a str {
    match (harness.filter(|h| !h.is_empty()), agent_kind) {
        (Some(h), _) => h,
        (None, "codex") => "Codex",
        (None, "claude-code") => "Claude Code",
        (None, k) => k,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(agent_label(Some("bob"), "x"), "bob");
        assert_eq!(agent_label(None, "abcdef0123456789"), "agent abcdef01");
        assert_eq!(agent_label(None, "01890a5d-ac96-774b-bcce-b302099a8057"), "agent 099a8057");
    }

    #[test]
    fn harness_names() {
        assert_eq!(harness_name("generic", Some("Cursor")), "Cursor");
        assert_eq!(harness_name("generic", None), "generic");
        assert_eq!(harness_name("codex", None), "Codex");
        assert_eq!(harness_name("claude-code", Some("")), "Claude Code");
    }
}
