//! Which commands a text given to an agent may name (spec/hooks.md "Commands in agent-facing text").
//!
//! A warning is self-sufficient: what the agent needs is inline and its `Do:` says the action in plain words. Commands
//! come only as optional extra sentences, in three tiers, each taken out where its reader can't (or shouldn't) run it:
//! - **reads** (`mascc diff --uncommitted`, `mascc check`, `mascc status`): where the agent can run mascc
//!   (`warn.commands`, [`Reader::decide`]);
//! - **landing** (`mascc land`, `mascc prepare`): only for an agent that lands its own work (`automation.lander: agent`,
//!   not an attached workspace, whose host lands);
//! - **git** (`git merge --autostash`, `git fetch`, rebasing): only where the agent does that git step in its own
//!   workspace; never in an attached one, whose host merges.
//!
//! The texts mascc writes for agents name commands in a few fixed forms; [`for_reader`] takes each out and keeps (or
//! rewords) the rest of the sentence. It runs where a text is given to an agent (the hook's answer, the SDK's digest),
//! because a warning queued by another workspace's hook is delivered under the recipient's policy.

use std::sync::OnceLock;

use mascc_stig_core::policy::Policy;
use regex::Regex;

/// The command tiers a reader may be told to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reader {
    /// mascc's read commands.
    pub reads: bool,
    /// `mascc land` and `mascc prepare`.
    pub lands: bool,
    /// git steps in its workspace.
    pub git: bool,
}

impl Reader {
    /// Every command may be named.
    pub const ALL: Reader = Reader { reads: true, lands: true, git: true };

    /// The reader of a hook's answer: `attached` is whether its workspace is an attached one.
    pub fn decide(policy: &Policy, attached: bool) -> Reader {
        Reader::decide_with(policy, attached, mascc_on_path)
    }

    /// [`Reader::decide`], with how to tell whether mascc is on the agent's PATH (asked only for `warn.commands auto`).
    pub fn decide_with(policy: &Policy, attached: bool, on_path: impl FnOnce() -> bool) -> Reader {
        let harness = policy.automation.lander == "harness";
        let reads = match policy.warn.commands {
            "on" => true,
            "off" => false,
            _ => !attached && !harness && on_path(),
        };
        Reader { reads, lands: !attached && !harness, git: !attached }
    }
}

/// Is a program `mascc` on this process's PATH? One `stat` per PATH entry; the hook runs in the agent's environment, so
/// this is what the agent's shell would find (a sandbox without mascc, a host that runs the hook with a full path and
/// gives the agent no mascc).
pub fn mascc_on_path() -> bool {
    let Some(path) = std::env::var_os("PATH") else { return false };
    std::env::split_paths(&path).filter(|d| !d.as_os_str().is_empty()).any(|d| executable(&d.join("mascc")))
}

#[cfg(unix)]
fn executable(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable(p: &std::path::Path) -> bool {
    p.is_file() || p.with_extension("exe").is_file()
}

type Rules = Vec<(Regex, &'static str)>;

fn compile(r: &[(&str, &'static str)]) -> Rules {
    r.iter().map(|(p, by)| (Regex::new(p).expect("a valid pattern"), *by)).collect()
}

/// The read commands: (pattern, replacement), in order.
fn read_rules() -> &'static Rules {
    static R: OnceLock<Rules> = OnceLock::new();
    R.get_or_init(|| {
        compile(&[
            // A warning's last line (warn.uncommitted).
            (r"\n?[ \t]*See their current code: `mascc diff --uncommitted [^`\n]*`\.?", ""),
            // An envelope's "Do:" line ends with the look at their change, or with `mascc check` for landed work.
            (r" See their change: `mascc diff --uncommitted [^`\n]*`\.", ""),
            (r" `mascc check` says whether your work still conflicts with it\.", ""),
            // Their change's hunks, cut.
            (r"( more hunks? in this change): `mascc diff --uncommitted [^`\n]*`", "$1."),
            (r", then run `mascc check` again\.", "."),
            (r" \(run `mascc check --live` in this workspace to see all\)", ""),
            (r" See them: `mascc status --warnings`\.", ""),
            // A consolidated warning's last line.
            (r" Details: `mascc check --live`\.", ""),
            (r"see `mascc status`", "no reason recorded"),
            (r"; use `mascc diff --uncommitted` to see another agent's code", ""),
        ])
    })
}

/// `mascc land` and `mascc prepare`.
fn land_rules() -> &'static Rules {
    static R: OnceLock<Rules> = OnceLock::new();
    R.get_or_init(|| {
        compile(&[
            // A prepared transaction a write put back to active: whoever lands prepares.
            (r" ?Run `mascc prepare` again when the work is ready\.", ""),
            (r",? or run `mascc land` to land them now", ""),
            (r"; `mascc land` runs them", ""),
        ])
    })
}

/// git steps: never in an attached workspace, whose host merges and lands.
fn git_rules() -> &'static Rules {
    static R: OnceLock<Rules> = OnceLock::new();
    R.get_or_init(|| {
        compile(&[
            // A landed change a line of the agent's uses (spec/hooks.md "Warning delivery").
            (r"Bring \S+ into your workspace \(`git merge --autostash [^`\n]*`\) and update your ([^.\n]+)\.", "Your landing will be checked against it: update your $1 to fit it."),
            // The landing check's findings about the target.
            (
                r"; rebase onto \S+, resolve the conflict(?:, then run `mascc check` again)?\.",
                "; your landing will be checked against it: make your change fit it.",
            ),
            (r"; rebase onto \S+ and review the combination before relying on it\.", "; review the combination before relying on it: your landing will be checked against it."),
            // A sync mascc could not make, or will make (the host syncs an attached workspace).
            (r",? or run `git merge --autostash [^`\n]*`", ""),
            (r"; run `git merge --autostash [^`\n]*`", ""),
            // Another branch's change.
            (r"see it with `git fetch [^`\n]*` and `git show [^`\n]*`; ", ""),
            (r" \(`git (?:fetch|merge)[^`\n]*`\)", ""),
        ])
    })
}

fn apply(rules: &Rules, text: &str) -> String {
    let mut t = text.to_string();
    for (re, by) in rules {
        t = re.replace_all(&t, *by).into_owned();
    }
    t
}

/// `text` for `reader`: without the commands it can't or shouldn't run.
pub fn for_reader(text: &str, reader: Reader) -> String {
    let mut t = text.to_string();
    if !reader.reads && t.contains("`mascc ") {
        t = apply(read_rules(), &t);
    }
    if !reader.lands && t.contains("`mascc ") {
        t = apply(land_rules(), &t);
    }
    if !reader.git && (t.contains("`git ") || t.contains("rebase onto")) {
        t = apply(git_rules(), &t);
    }
    t
}

/// `text` without the mascc commands it tells the agent to run (`automation.lander: harness`).
pub fn without_commands(text: &str) -> String {
    for_reader(text, Reader { reads: false, lands: false, git: true })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_form_goes_and_the_sentence_stays() {
        let cases = [
            ("bob changed f.py.\n  See their current code: `mascc diff --uncommitted f.py`", "bob changed f.py."),
            (
                "x\n  Do: account for their change before you change docs/guide.md again. See their change: `mascc diff --uncommitted docs/guide.md`.\n  y",
                "x\n  Do: account for their change before you change docs/guide.md again.\n  y",
            ),
            ("  2 more hunks in this change: `mascc diff --uncommitted a.py`", "  2 more hunks in this change."),
            (
                "  Do: read a.py again before you change it. `mascc check` says whether your work still conflicts with it.",
                "  Do: read a.py again before you change it.",
            ),
            ("rebase onto main, resolve the conflict, then run `mascc check` again.", "rebase onto main, resolve the conflict."),
            ("- …and 3 more (run `mascc check --live` in this workspace to see all).", "- …and 3 more."),
            (
                "- 2 more warnings held: this session's interruptions reached their ceiling (12 an hour, `signals.budget`). They come at your next commit or passing test run. See them: `mascc status --warnings`.",
                "- 2 more warnings held: this session's interruptions reached their ceiling (12 an hour, `signals.budget`). They come at your next commit or passing test run.",
            ),
            ("  Do: re-read these places before you rely on them. Details: `mascc check --live`.", "  Do: re-read these places before you rely on them."),
            (
                "mascc: txn #1 was prepared (validated against main@1492a15); this write puts it back to active. Run `mascc prepare` again when the work is ready.",
                "mascc: txn #1 was prepared (validated against main@1492a15); this write puts it back to active.",
            ),
            ("and the landing check rejected it: see `mascc status`.", "and the landing check rejected it: no reason recorded."),
        ];
        for (from, to) in cases {
            assert_eq!(without_commands(from), to, "{from}");
            assert!(!without_commands(from).contains("`mascc "), "{from}");
        }
        assert_eq!(without_commands("no command here"), "no command here");
    }

    #[test]
    fn each_tier_goes_on_its_own() {
        let reads_only = Reader { reads: false, ..Reader::ALL };
        let t = "a\n  See their current code: `mascc diff --uncommitted f.py`\n- x, or run `mascc land` to land them now.";
        assert_eq!(for_reader(t, reads_only), "a\n- x, or run `mascc land` to land them now.");
        assert_eq!(for_reader(t, Reader { lands: false, ..Reader::ALL }), "a\n  See their current code: `mascc diff --uncommitted f.py`\n- x.");
        assert_eq!(for_reader(t, Reader::ALL), t);
    }

    #[test]
    fn no_git_step_in_an_attached_workspace() {
        let attached = Reader { reads: false, lands: false, git: false };
        let cases = [
            (
                "main now has bob's change to h0. Bring main into your workspace (`git merge --autostash main`) and update your calls.",
                "main now has bob's change to h0. Your landing will be checked against it: update your calls to fit it.",
            ),
            (
                "main changed lines 3–4 (a05f1bb) after your snapshot, overlapping your change; rebase onto main, resolve the conflict, then run `mascc check` again.",
                "main changed lines 3–4 (a05f1bb) after your snapshot, overlapping your change; your landing will be checked against it: make your change fit it.",
            ),
            (
                "main changed other lines of a.py that you also changed; rebase onto main and review the combination before relying on it.",
                "main changed other lines of a.py that you also changed; review the combination before relying on it: your landing will be checked against it.",
            ),
            ("mascc will bring main into your workspace at the next step, or run `git merge --autostash main`.", "mascc will bring main into your workspace at the next step."),
            ("  Do: see it with `git fetch origin b` and `git show 1a2b3c4 -- a.py`; it reaches you when it lands on main.", "  Do: it reaches you when it lands on main."),
        ];
        for (from, to) in cases {
            assert_eq!(for_reader(from, attached), to, "{from}");
        }
    }

    #[test]
    fn the_reader_follows_the_policy_and_the_workspace() {
        let mut p = mascc_stig_core::policy::default_policy();
        assert_eq!(Reader::decide_with(&p, false, || true), Reader::ALL);
        assert_eq!(Reader::decide_with(&p, false, || false), Reader { reads: false, ..Reader::ALL });
        assert_eq!(Reader::decide_with(&p, true, || true), Reader { reads: false, lands: false, git: false });
        p.automation.lander = "harness";
        assert_eq!(Reader::decide_with(&p, false, || true), Reader { reads: false, lands: false, git: true });
        p.warn.commands = "on";
        assert_eq!(Reader::decide_with(&p, false, || false), Reader { reads: true, lands: false, git: true });
        p.automation.lander = "agent";
        p.warn.commands = "off";
        assert_eq!(Reader::decide_with(&p, false, || true), Reader { reads: false, ..Reader::ALL });
    }
}
