//! Conformance: the second lander. Work A calls h1 (new code, in a file B never read); work
//! B changes what h1 returns, its signature or its name. B is warned while both are unlanded, warned again with the call
//! sites when A lands (under automation.sync auto, main is merged into B's workspace and the text lists the calls), and
//! B's landing is stopped (write_skew, direction outgoing) if it would break A's calls on main. Also write skew on a
//! changed return value when the changer lands first. Hook events, `land --json`, git.

use std::cell::RefCell;
use std::path::PathBuf;

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::scenario::{commit_all, is_ancestor, land as land_json, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const H1: &str = "# helper h1\n\n\ndef h1(x):\n    return x + 5\n";
const M10: &str = "# module m10\nfrom pkg import h1\n\n\ndef f10_0(x):\n    return h1.h1(x) + 3\n\n\ndef f10_1(x):\n    return x + 4\n";
const OTHER: &str = "# other\n\n\ndef h1(x):\n    return x - 1\n";
const M12: &str = "# module m12\nfrom pkg import other\n\n\ndef f12_0(x):\n    return other.h1(x) + 2\n";
const FEAT: &str = "\n\ndef feat0_10(x):\n    return h1.h1(x) * 2 + 1\n";

fn files() -> Vec<(String, String)> {
    vec![
        ("pkg/__init__.py".into(), String::new()),
        ("pkg/h1.py".into(), H1.into()),
        ("pkg/m10.py".into(), M10.into()),
        ("pkg/m11.py".into(), M10.replace("10", "11")),
        ("pkg/other.py".into(), OTHER.into()),
        ("pkg/m12.py".into(), M12.into()),
        ("README.md".into(), "# demo\n".into()),
    ]
}

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(&files()))
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

/// The local policy of these tests: warnings on, landing.scope whole, manual boundaries and landing, sync as given.
fn policy(sb: &Sandbox, sync: &str, landing: Value, rules: Value) {
    let mut p = policy_json(&[
        (policy::DEFAULT_ACTION, json!("warn")),
        (policy::WARN, json!({"enabled": true, "max_per_delivery": 10, "uncommitted": false})),
        (policy::SCOPE, json!("whole")),
        (policy::BOUNDARIES, json!("manual")),
        (policy::LANDING_MODE, json!("manual")),
        (policy::SYNC, json!(sync)),
        (policy::RULES, rules),
    ]);
    if let Value::Object(l) = landing {
        p["landing"].as_object_mut().unwrap().extend(l);
    }
    local_policy(sb, &p);
}

/// One agent's tools through hook events; `notes`: the context each call delivered.
struct Agent<'a> {
    a: ClaudeAgent<'a>,
    wt: PathBuf,
    notes: RefCell<Vec<String>>,
}

impl<'a> Agent<'a> {
    fn new(sb: &'a Sandbox, session: &str, wt: PathBuf) -> Self {
        Agent { a: ClaudeAgent::new(sb, session, &wt), wt, notes: RefCell::new(Vec::new()) }
    }
    fn keep(&self, r: CallResult) {
        let mut notes = self.notes.borrow_mut();
        for c in std::iter::once(&r.pre.context).chain(r.post.as_ref().map(|p| &p.context)) {
            if !c.is_empty() {
                notes.push(c.clone());
            }
        }
    }
    fn all(&self) -> String {
        self.notes.borrow().join("\n")
    }
    fn read(&self, rel: &str) {
        self.keep(self.a.read(rel));
    }
    fn edit(&self, rel: &str, from: &str, to: &str) {
        self.keep(self.a.edit(rel, from, to));
    }
    fn write(&self, rel: &str, content: &str) {
        self.keep(self.a.write(rel, content));
    }
    fn append(&self, rel: &str, text: &str) {
        let content = std::fs::read_to_string(self.wt.join(rel)).unwrap();
        let last = content.split('\n').rfind(|l| !l.is_empty()).unwrap().to_string();
        self.edit(rel, &format!("{last}\n"), &format!("{last}\n{text}"));
    }
    /// A commit with plain git (no hook sees it).
    fn commit(&self, msg: &str) {
        commit_all(&self.wt, msg);
    }
    fn note_matching(&self, pattern: &str) -> String {
        let r = re(pattern);
        self.notes.borrow().iter().find(|n| r.is_match(n)).cloned().unwrap_or_default()
    }
}

fn land(sb: &Sandbox, cwd: PathBuf, want: Option<&str>) -> Value {
    let r = land_json(sb, cwd, NO_ARGS);
    assert!(
        [land::exit::LANDED, land::exit::REJECTED, land::exit::DEFERRED].contains(&r.code),
        "{} {}",
        r.code,
        to_json(&r.raw)
    );
    let res = r.raw["results"][0].clone();
    if let Some(w) = want {
        assert_eq!(res["result"], w, "{}", pretty(&res));
    }
    res
}

fn kinds(res: &Value) -> Vec<Value> {
    res["blocking"].as_array().unwrap().iter().map(|f| f["kind"].clone()).collect()
}

fn callers(f: &Value) -> Vec<String> {
    f["callers"].as_array().unwrap().iter().map(|c| format!("{}:{}", c["path"].as_str().unwrap(), c["line"])).collect()
}

fn msg(f: &Value) -> &str {
    f["message"].as_str().unwrap_or("")
}

fn line_of(text: &str, needle: &str) -> usize {
    text.split('\n').position(|l| l.contains(needle)).map_or(0, |i| i + 1)
}

fn breaks_callers(notes: &str) -> Vec<String> {
    notes.split('\n').filter(|l| l.contains("(not landed yet) the old way")).map(str::to_string).collect()
}

fn outgoing(res: &Value) -> bool {
    res["blocking"].as_array().unwrap().iter().any(|f| f["kind"] == finding::WRITE_SKEW && f["direction"] == "outgoing")
}

/// alice (wt-a, the feature) reads h1 and adds a function to m10 that uses the value it returns, uncommitted.
fn alice_calls<'a>(sb: &'a Sandbox, alice: Option<Agent<'a>>, read_helper: bool) -> Agent<'a> {
    let alice = alice.unwrap_or_else(|| Agent::new(sb, "cc-alice", sb.wt("a")));
    if read_helper {
        alice.read("pkg/h1.py");
    }
    alice.read("pkg/m10.py");
    alice.append("pkg/m10.py", FEAT);
    alice
}

/// bob (wt-b, the disruptor) makes h1 return a pair and updates the calls in his snapshot.
fn bob_pairs(sb: &Sandbox) -> Agent<'_> {
    let bob = Agent::new(sb, "cc-bob", sb.wt("b"));
    bob.read("pkg/h1.py");
    bob.edit("pkg/h1.py", "return x + 5", "return (x + 5, x)");
    bob.edit("pkg/m10.py", "h1.h1(x) + 3", "h1.h1(x)[0] + 3");
    bob.edit("pkg/m11.py", "h1.h1(x) + 3", "h1.h1(x)[0] + 3");
    bob
}

/// conformance: the second lander, warnings while both are unlanded
mod warnings_while_both_are_unlanded {
    use super::*;

    // TS: 'alice writes the call first: bob is warned when he changes h1, with where; alice too; carol (another h1) gets nothing'
    #[test]
    fn alice_writes_the_call_first_bob_is_warned_when_he_changes_h1_with_where_alice_too_carol_gets_nothing() {
        let sb = Sandbox::with(RepoOptions::new().files(&files()).workspaces(&["a", "b", "c"]));
        policy(&sb, "advise", json!({}), json!({}));
        let alice = alice_calls(&sb, None, true);
        let carol = Agent::new(&sb, "cc-carol", sb.wt("c"));
        carol.read("pkg/m12.py");
        carol.append("pkg/m12.py", "\n\ndef g12(x):\n    return other.h1(x) * 2\n");
        let bob = bob_pairs(&sb);
        bob.read("README.md");
        let m10 = sb.read_file(sb.wt("a"), "pkg/m10.py");
        let line = match line_of(&m10, "feat0_10(x) *") {
            0 => line_of(&m10, "h1.h1(x) * 2"),
            n => n,
        };
        let warned = breaks_callers(&bob.all());
        assert_eq!(warned.len(), 1, "{}", bob.all());
        let want = format!(
            r"\[high\] pkg/h1\.py: agent cc-alice \(workspace wt-a, branch a\) calls h1 in pkg/m10\.py:{line} \(not landed yet\) the old way \(it uses the value h1 returns\); your change to h1 \(you changed what h1 returns \(now a pair\)\) breaks it unless one of you adapts"
        );
        assert!(re(&want).is_match(&warned[0]), "{}", warned[0]);
        assert!(!re("carol|m12").is_match(&bob.all()), "carol calls pkg/other.py's h1: not a caller of bob's");
        // alice read h1 before bob changed it: she is told as today.
        alice.read("README.md");
        assert!(
            re(r"pkg/h1\.py: agent cc-bob \(workspace wt-b, branch b\) changed what h1 returns").is_match(&alice.all()),
            "{}",
            alice.all()
        );
        carol.read("README.md");
        assert!(!carol.all().contains("h1.py"), "carol is not told about bob's h1");
        // Not twice for the same call; again for a new one.
        alice.read("pkg/m11.py");
        alice.edit("pkg/m10.py", "return x + 4", "return x + 4  # unchanged");
        bob.read("README.md");
        assert_eq!(breaks_callers(&bob.all()).len(), 1, "the same call is not news");
        alice.append("pkg/m11.py", &FEAT.replace("10", "11"));
        bob.read("README.md");
        let again = breaks_callers(&bob.all());
        assert_eq!(again.len(), 2, "{}", bob.all());
        assert!(re(r"calls h1 in pkg/m10\.py:\d+, pkg/m11\.py:\d+ \(not landed yet\)").is_match(&again[1]), "{}", again[1]);
    }

    // TS: 'bob changes h1 first, alice (who never read h1.py) writes the old call: both are warned'
    #[test]
    fn bob_changes_h1_first_alice_who_never_read_h1_writes_the_old_call_both_are_warned() {
        let sb = sandbox();
        policy(&sb, "advise", json!({}), json!({}));
        let bob = bob_pairs(&sb);
        let alice = alice_calls(&sb, None, false);
        alice.read("README.md");
        bob.read("README.md");
        assert_eq!(breaks_callers(&bob.all()).len(), 1, "{}", bob.all());
        assert!(
            re(r"pkg/h1\.py: agent cc-bob \(workspace wt-b, branch b\) changed what h1 returns.*You call h1 in pkg/m10\.py line \d+")
                .is_match(&alice.all()),
            "{}",
            alice.all()
        );
        assert!(alice.all().contains("Now: `def h1(x)`"), "{}", alice.all());
    }

    // TS: 'a compatible change (a parameter with a default) or a call in the new form: no warning'
    #[test]
    fn a_compatible_change_or_a_call_in_the_new_form_no_warning() {
        let sb = sandbox();
        policy(&sb, "advise", json!({}), json!({}));
        alice_calls(&sb, None, true);
        let bob = Agent::new(&sb, "cc-bob", sb.wt("b"));
        bob.read("pkg/h1.py");
        bob.edit("pkg/h1.py", "def h1(x):", "def h1(x, scale=1):");
        bob.read("README.md");
        assert_eq!(breaks_callers(&bob.all()).len(), 0, "{}", bob.all());
        bob.edit("pkg/h1.py", "def h1(x, scale=1):", "def h1(x, scale):");
        bob.read("README.md");
        let first = breaks_callers(&bob.all()).first().cloned().unwrap_or_default();
        assert!(first.contains("the old way (it does not pass scale, which h1 now needs)"), "{first}");
    }
}

/// conformance: the second lander, when the caller lands
mod when_the_caller_lands {
    use super::*;

    // TS: 'advise: bob is told at once, with the call sites on main'
    #[test]
    fn advise_bob_is_told_at_once_with_the_call_sites_on_main() {
        let sb = sandbox();
        policy(&sb, "advise", json!({}), json!({}));
        alice_calls(&sb, None, true).commit("feat0");
        let bob = bob_pairs(&sb);
        land(&sb, sb.wt("a"), Some(land::LANDED));
        bob.read("README.md");
        let line = line_of(&git(&sb.main, &["show", "main:pkg/m10.py"]), "h1.h1(x) * 2");
        let want = format!(
            r"pkg/h1\.py: main has a call of h1 that your change breaks \(you changed what h1 returns \(now a pair\)\): pkg/m10\.py:{line} uses the value h1 returns\. Update that call in your work, or keep h1 compatible\."
        );
        assert!(re(&want).is_match(&bob.all()), "{}", bob.all());
    }

    // TS: "sync auto: main is merged into bob's workspace, and the text lists the calls to update"
    #[test]
    fn sync_auto_main_is_merged_into_bobs_workspace_and_the_text_lists_the_calls_to_update() {
        let sb = sandbox();
        policy(&sb, "auto", json!({}), json!({}));
        alice_calls(&sb, None, true).commit("feat0");
        let bob = bob_pairs(&sb);
        land(&sb, sb.wt("a"), Some(land::LANDED));
        bob.read("README.md");
        assert!(is_ancestor(sb.wt("b"), "main", "HEAD"), "bob has main");
        let line = line_of(&sb.read_file(sb.wt("b"), "pkg/m10.py"), "h1.h1(x) * 2");
        assert!(line > 0);
        let text = bob.note_matching("mascc merged main into this workspace");
        assert!(text.contains("[high]"), "{text}");
        assert!(
            text.contains("It adds calls of code you changed that use the old form; update them in your work, or keep that code compatible:"),
            "{text}"
        );
        assert!(
            text.contains("h1 (pkg/h1.py): you changed what h1 returns (now a pair); main added calls of it that use the old form"),
            "{text}"
        );
        assert!(
            text.contains(&format!("The calls to update: pkg/m10.py:{line}. Update them in your work, or keep h1 compatible.")),
            "{text}"
        );
        // Bob updates the call, and lands.
        bob.edit("pkg/m10.py", "h1.h1(x) * 2", "h1.h1(x)[0] * 2");
        bob.commit("h1: a pair");
        land(&sb, sb.wt("b"), Some(land::LANDED));
    }

    // TS: 'sync auto, but bob leaves the listed call as it was: the landing check stops him (he was told)'
    #[test]
    fn sync_auto_but_bob_leaves_the_listed_call_as_it_was_the_landing_check_stops_him() {
        let sb = sandbox();
        policy(&sb, "auto", json!({}), json!({}));
        alice_calls(&sb, None, true).commit("feat0");
        let bob = bob_pairs(&sb);
        land(&sb, sb.wt("a"), Some(land::LANDED));
        bob.read("README.md");
        assert!(bob.notes.borrow().iter().any(|n| n.contains("The calls to update: pkg/m10.py")));
        bob.commit("h1: a pair");
        let res = land(&sb, sb.wt("b"), Some(land::REJECTED));
        assert_eq!(kinds(&res), vec![json!(finding::WRITE_SKEW)]);
    }
}

/// conformance: the second lander, the landing check (write_skew outgoing)
mod the_landing_check_write_skew_outgoing {
    use super::*;

    /// alice's feature (calls of h1 in m10, or of other.h1 in m12) lands; bob, from the old main, then reads h1.
    fn setup<'a>(sb: &'a Sandbox, file: &str, alice_line: &str) -> Agent<'a> {
        policy(sb, "advise", json!({}), json!({}));
        let alice = Agent::new(sb, "cc-alice", sb.wt("a"));
        alice.read(file);
        alice.append(file, alice_line);
        alice.commit("feat0");
        land(sb, sb.wt("a"), Some(land::LANDED));
        let bob = Agent::new(sb, "cc-bob", sb.wt("b"));
        bob.read("pkg/h1.py");
        bob
    }

    // TS: "a changed return value: rejected for alice's new call, which bob never saw; it lands once bob updates it"
    #[test]
    fn a_changed_return_value_rejected_for_alices_new_call_which_bob_never_saw_it_lands_once_bob_updates_it() {
        let sb = sandbox();
        let bob = setup(&sb, "pkg/m10.py", FEAT);
        bob.edit("pkg/h1.py", "return x + 5", "return (x + 5, x)");
        bob.edit("pkg/m10.py", "h1.h1(x) + 3", "h1.h1(x)[0] + 3");
        bob.edit("pkg/m11.py", "h1.h1(x) + 3", "h1.h1(x)[0] + 3");
        bob.commit("h1: a pair");
        let res = land(&sb, sb.wt("b"), Some(land::REJECTED));
        assert_eq!(kinds(&res), vec![json!(finding::WRITE_SKEW)]);
        let line = line_of(&git(&sb.main, &["show", "main:pkg/m10.py"]), "h1.h1(x) * 2");
        let f = &res["blocking"][0];
        let want = format!(
            r"main has a call of h1 that your change breaks \(you changed what h1 returns \(now a pair\)\): pkg/m10\.py:{line} uses the value h1 returns\. Update that call in your work, or keep h1 compatible"
        );
        assert!(re(&want).is_match(msg(f)), "{}", msg(f));
        assert_eq!(callers(f), vec![format!("pkg/m10.py:{line}")]);
        assert!(res["reason"].as_str().unwrap_or("").contains("your change breaks calls on main"), "{}", pretty(&res));
        // Bob brings main in and updates the call.
        git(sb.wt("b"), &["merge", "-q", "--no-edit", "main"]);
        bob.edit("pkg/m10.py", "h1.h1(x) * 2", "h1.h1(x)[0] * 2");
        bob.commit("h1: update the new call");
        land(&sb, sb.wt("b"), Some(land::LANDED));
    }

    // TS: "a changed return value with only old callers left as they were: not this rule's to judge (bob could see them)"
    #[test]
    fn a_changed_return_value_with_only_old_callers_left_as_they_were_not_this_rules_to_judge() {
        let sb = sandbox();
        policy(&sb, "advise", json!({}), json!({}));
        let bob = Agent::new(&sb, "cc-bob", sb.wt("b"));
        bob.read("pkg/h1.py");
        bob.edit("pkg/h1.py", "return x + 5", "return (x + 5, x)");
        bob.commit("h1: a pair");
        let res = land(&sb, sb.wt("b"), None);
        assert!(!outgoing(&res), "{}", pretty(&res));
    }

    // TS: 'a new required parameter: rejected; with a default instead (compatible), it lands'
    #[test]
    fn a_new_required_parameter_rejected_with_a_default_instead_it_lands() {
        let sb = sandbox();
        let bob = setup(&sb, "pkg/m10.py", FEAT);
        bob.edit("pkg/h1.py", "def h1(x):", "def h1(x, scale):");
        bob.edit("pkg/m10.py", "h1.h1(x) + 3", "h1.h1(x, 1) + 3");
        bob.edit("pkg/m11.py", "h1.h1(x) + 3", "h1.h1(x, 1) + 3");
        bob.commit("h1: scale");
        let res = land(&sb, sb.wt("b"), Some(land::REJECTED));
        assert_eq!(kinds(&res), vec![json!(finding::WRITE_SKEW)], "{}", pretty(&res));
        let m = msg(&res["blocking"][0]);
        assert!(re(r"pkg/m10\.py:\d+ does not pass scale, which h1 now needs").is_match(m), "{m}");
        bob.edit("pkg/h1.py", "def h1(x, scale):", "def h1(x, scale=1):");
        bob.commit("h1: scale has a default");
        land(&sb, sb.wt("b"), Some(land::LANDED));
    }

    // TS: "a rename: rejected for h1.h1 calls; calls of pkg/other.py's h1 never count"
    #[test]
    fn a_rename_rejected_for_h1_h1_calls_calls_of_other_h1_never_count() {
        let sb = sandbox();
        let bob = setup(&sb, "pkg/m10.py", FEAT);
        bob.edit("pkg/h1.py", "def h1(x):", "def h1_v2(x):");
        bob.edit("pkg/m10.py", "h1.h1(x) + 3", "h1.h1_v2(x) + 3");
        bob.edit("pkg/m11.py", "h1.h1(x) + 3", "h1.h1_v2(x) + 3");
        bob.commit("h1: rename");
        let res = land(&sb, sb.wt("b"), Some(land::REJECTED));
        assert_eq!(res["blocking"].as_array().unwrap().len(), 1);
        let f = &res["blocking"][0];
        assert!(re(r"you renamed h1 to h1_v2\): pkg/m10\.py:\d+ uses the old name h1").is_match(msg(f)), "{}", msg(f));
        assert!(!f["callers"].as_array().unwrap().iter().any(|c| c["path"] == "pkg/m12.py"));
    }

    // TS: 'a rename when only other.h1 has new calls: lands'
    #[test]
    fn a_rename_when_only_other_h1_has_new_calls_lands() {
        let sb = sandbox();
        let bob = setup(&sb, "pkg/m12.py", "\n\ndef g12(x):\n    return other.h1(x) * 2\n");
        bob.edit("pkg/h1.py", "def h1(x):", "def h1_v2(x):");
        bob.edit("pkg/m10.py", "h1.h1(x) + 3", "h1.h1_v2(x) + 3");
        bob.edit("pkg/m11.py", "h1.h1(x) + 3", "h1.h1_v2(x) + 3");
        bob.commit("h1: rename");
        land(&sb, sb.wt("b"), Some(land::LANDED));
    }

    // The bench's long workload, seed 1 (2026-11-14, `--revise`): the feature lands feat0_N, which
    // calls h1, and tests that use what feat0_N returns; the disruptor makes h1 return a pair, brings main in, updates
    // feat0_N with [0], then revises h1 to return a dict and updates the calls with ["value"]. feat0_N still returns a
    // number: its tests on main are fine, and nothing is rejected.
    const TEST_M10: &str = "from pkg import m10\n\n\ndef test_f10_0():\n    assert isinstance(m10.f10_0(1), int)\n";
    const FEAT_N: &str = "\n\ndef feat0_10(x):\n    return 2 * h1.h1(x) + 9\n";
    const TEST_FEAT: &str = "\n\ndef test_feat0_10():\n    assert isinstance(m10.feat0_10(1), int)\n";

    fn with_tests() -> Sandbox {
        let mut f = files();
        f.push(("tests/test_m10.py".into(), TEST_M10.into()));
        Sandbox::with(RepoOptions::new().files(&f))
    }

    fn feature_lands(sb: &Sandbox) {
        policy(sb, "advise", json!({}), json!({}));
        let alice = Agent::new(sb, "cc-alice", sb.wt("a"));
        alice.read("pkg/h1.py");
        alice.read("pkg/m10.py");
        alice.append("pkg/m10.py", FEAT_N);
        alice.read("tests/test_m10.py");
        alice.append("tests/test_m10.py", TEST_FEAT);
        alice.commit("feat0");
    }

    // TS: "the disruptor updated the feature's calls of h1 ([0], then [\"value\"]): what feat0_N returns did not change, it lands"
    #[test]
    fn the_disruptor_updated_the_features_calls_of_h1_what_feat0_n_returns_did_not_change_it_lands() {
        for revise in [false, true] {
            let sb = with_tests();
            let bob = bob_pairs(&sb);
            bob.commit("h1: a pair");
            feature_lands(&sb);
            land(&sb, sb.wt("a"), Some(land::LANDED));
            git(sb.wt("b"), &["merge", "-q", "--no-edit", "main"]);
            bob.read("pkg/m10.py");
            bob.edit("pkg/m10.py", "2 * h1.h1(x) + 9", "2 * h1.h1(x)[0] + 9");
            bob.commit("h1: update the feature's call");
            if revise {
                bob.edit("pkg/h1.py", "return (x + 5, x)", "return {\"value\": x + 5, \"x\": x}");
                for f in ["pkg/m10.py", "pkg/m11.py"] {
                    let text = sb.read_file(sb.wt("b"), f);
                    for l in text.split('\n').filter(|x| x.contains("h1.h1(x)[0]")) {
                        bob.edit(f, l, &l.replacen("h1.h1(x)[0]", "h1.h1(x)[\"value\"]", 1));
                    }
                }
                bob.commit("h1: a dict");
            }
            let res = land(&sb, sb.wt("b"), None);
            assert!(!outgoing(&res), "{}", pretty(&res));
            assert_eq!(res["result"], land::LANDED, "{}", pretty(&res));
        }
    }

    // TS: "the disruptor brought main in but left the feature's call of h1 in the old form: rejected for that call only"
    #[test]
    fn the_disruptor_brought_main_in_but_left_the_features_call_of_h1_in_the_old_form_rejected_for_that_call_only() {
        let sb = with_tests();
        let bob = bob_pairs(&sb);
        bob.commit("h1: a pair");
        feature_lands(&sb);
        land(&sb, sb.wt("a"), Some(land::LANDED));
        git(sb.wt("b"), &["merge", "-q", "--no-edit", "main"]);
        let res = land(&sb, sb.wt("b"), Some(land::REJECTED));
        assert_eq!(kinds(&res), vec![json!(finding::WRITE_SKEW)], "{}", pretty(&res));
        let line = line_of(&git(&sb.main, &["show", "main:pkg/m10.py"]), "2 * h1.h1(x) + 9");
        let f = &res["blocking"][0];
        assert_eq!(callers(f), vec![format!("pkg/m10.py:{line}")]);
        assert!(!msg(f).contains("feat0_10 returns"), "the tests of feat0_10 are not its calls");
    }

    // TS: 'rules.write_skew: direction "incoming" turns the outgoing direction off; the rule at "warn" no longer blocks'
    #[test]
    fn rules_write_skew_direction_incoming_turns_the_outgoing_direction_off_the_rule_at_warn_no_longer_blocks() {
        for entry in [json!(["error", {"direction": "incoming"}]), json!("warn")] {
            let sb = sandbox();
            let bob = setup(&sb, "pkg/m10.py", FEAT);
            let mut rules = serde_json::Map::new();
            rules.insert(finding::WRITE_SKEW.into(), entry);
            policy(&sb, "advise", json!({}), Value::Object(rules));
            bob.edit("pkg/h1.py", "return x + 5", "return (x + 5, x)");
            bob.commit("h1: a pair");
            land(&sb, sb.wt("b"), Some(land::LANDED));
        }
    }
}

/// conformance: write skew on a changed return value (the changer lands first)
mod write_skew_on_a_changed_return_value {
    use super::*;

    // The bench case (2026-11-14 callers-revise2): the disruptor makes h1 return a dict, updates the calls in its
    // snapshot, and lands; the feature then lands a new module that uses h1's value the old way. Git merges it cleanly;
    // it is broken.
    fn h1_dict() -> String {
        H1.replace("return x + 5", "return {\"value\": x + 5, \"x\": x}")
    }

    fn m13(call: &str) -> String {
        format!("# module m13\nfrom pkg import h1\n\n\ndef f13_0(x):\n    return {call} + 4\n")
    }

    fn bob_lands_dict<'a>(sb: &'a Sandbox, ret: &str, taken: &str) -> Agent<'a> {
        let bob = Agent::new(sb, "cc-bob", sb.wt("b"));
        bob.read("pkg/h1.py");
        bob.edit("pkg/h1.py", "return x + 5", ret);
        bob.edit("pkg/m10.py", "h1.h1(x) + 3", &format!("h1.h1(x){taken} + 3"));
        bob.edit("pkg/m11.py", "h1.h1(x) + 3", &format!("h1.h1(x){taken} + 3"));
        bob.commit("h1: a dict");
        land(sb, sb.wt("b"), Some(land::LANDED));
        bob
    }

    const DICT: &str = "return {\"value\": x + 5, \"x\": x}";

    fn reads_case(reads: &str) {
        for call in ["h1.h1(x)", "h1.h1(x)[\"value\"]"] {
            let sb = sandbox();
            policy(&sb, "advise", json!({"reads": reads}), json!({}));
            let alice = Agent::new(&sb, "cc-alice", sb.wt("a"));
            alice.read("pkg/m10.py");
            alice.write("pkg/m13.py", &m13(call));
            bob_lands_dict(&sb, DICT, "[\"value\"]");
            assert_eq!(git(&sb.main, &["show", "main:pkg/h1.py"]), h1_dict().trim_end());
            alice.commit("feat0");
            if call != "h1.h1(x)" {
                land(&sb, sb.wt("a"), Some(land::LANDED));
                continue;
            }
            let res = land(&sb, sb.wt("a"), Some(land::REJECTED));
            assert_eq!(kinds(&res), vec![json!(finding::WRITE_SKEW)], "{}", pretty(&res));
            let m = msg(&res["blocking"][0]);
            assert!(
                re(r"^pkg/m13\.py L6: your change uses the value h1 returns, but main changed what h1 returns \(now a dict\) in pkg/h1\.py — update your code to the new return value").is_match(m),
                "{m}"
            );
        }
    }

    // TS: 'landing.reads read-committed: a new call that uses the value the old way is rejected; taken apart the new way, it lands'
    #[test]
    fn landing_reads_read_committed_a_new_call_that_uses_the_value_the_old_way_is_rejected_taken_apart_the_new_way_it_lands() {
        reads_case("read-committed");
    }

    // TS: 'landing.reads read-set: a new call that uses the value the old way is rejected; taken apart the new way, it lands'
    #[test]
    fn landing_reads_read_set_a_new_call_that_uses_the_value_the_old_way_is_rejected_taken_apart_the_new_way_it_lands() {
        reads_case("read-set");
    }

    // TS: 'landing.reads snapshot: a new call that uses the value the old way is rejected; taken apart the new way, it lands'
    #[test]
    fn landing_reads_snapshot_a_new_call_that_uses_the_value_the_old_way_is_rejected_taken_apart_the_new_way_it_lands() {
        reads_case("snapshot");
    }

    // The bench case (2026-11-15 return-skew, warn+check seed 2): the feature was told h1 now returns a pair (it calls
    // h1 in its new module), the disruptor landed it unrevised, and the feature landed `h1.h1(x) + 4` anyway. Being told
    // isn't adapting: a call whose value the pair can't support is rejected; one mascc can't judge (a name) is not.
    fn told_case(call: &str, want: &str) {
        let sb = sandbox();
        policy(&sb, "advise", json!({"reads": "read-committed"}), json!({}));
        let alice = Agent::new(&sb, "cc-alice", sb.wt("a"));
        let bob = Agent::new(&sb, "cc-bob", sb.wt("b"));
        alice.read("pkg/h1.py");
        alice.write("pkg/m13.py", &m13("h1.h1(x)"));
        bob.read("pkg/h1.py");
        bob.edit("pkg/h1.py", "return x + 5", "return x + 5, x");
        alice.read("README.md");
        assert!(
            re(r"pkg/h1\.py: agent cc-bob \(workspace wt-b, branch b\) changed what h1 returns").is_match(&alice.all()),
            "{}",
            alice.all()
        );
        bob.edit("pkg/m10.py", "h1.h1(x) + 3", "h1.h1(x)[0] + 3");
        bob.edit("pkg/m11.py", "h1.h1(x) + 3", "h1.h1(x)[0] + 3");
        bob.commit("h1: a pair");
        land(&sb, sb.wt("b"), Some(land::LANDED));
        let body = if call.contains('\n') { call.to_string() } else { format!("return {call}") };
        alice.write("pkg/m13.py", &format!("# module m13\nfrom pkg import h1\n\n\ndef f13_0(x):\n    {body}\n"));
        alice.commit("feat0");
        let res = land(&sb, sb.wt("a"), Some(want));
        if want == land::REJECTED {
            assert_eq!(kinds(&res), vec![json!(finding::WRITE_SKEW)], "{}", pretty(&res));
            let m = msg(&res["blocking"][0]);
            assert!(
                re(r"^pkg/m13\.py L6: your change uses the value h1 returns, but main changed what h1 returns \(now a pair\) in pkg/h1\.py").is_match(m),
                "{m}"
            );
        }
    }

    // TS: 'told about the pair, then `h1.h1(x) + 4` → rejected'
    #[test]
    fn told_about_the_pair_then_h1_plus_4_rejected() {
        told_case("h1.h1(x) + 4", land::REJECTED);
    }

    // TS: 'told about the pair, then `h1.h1(x)[0] + 4` → landed'
    #[test]
    fn told_about_the_pair_then_h1_index_0_plus_4_landed() {
        told_case("h1.h1(x)[0] + 4", land::LANDED);
    }

    // TS: 'told about the pair, then `v = h1.h1(x); return v[0] + 4` → landed'
    #[test]
    fn told_about_the_pair_then_v_h1_return_v_0_plus_4_landed() {
        told_case("v = h1.h1(x)\n    return v[0] + 4", land::LANDED);
    }

    // TS: "a return mascc can't read the shape of (a call taken apart) is not judged: it lands"
    #[test]
    fn a_return_mascc_cant_read_the_shape_of_is_not_judged_it_lands() {
        let sb = sandbox();
        policy(&sb, "advise", json!({"reads": "read-committed"}), json!({}));
        let alice = Agent::new(&sb, "cc-alice", sb.wt("a"));
        alice.write("pkg/m13.py", &m13("h1.h1(x)"));
        bob_lands_dict(&sb, "return divmod(x + 5, 1)[0]", "");
        alice.commit("feat0");
        land(&sb, sb.wt("a"), Some(land::LANDED));
    }

    // TS: 'a same-named h1 of another module is not a caller'
    #[test]
    fn a_same_named_h1_of_another_module_is_not_a_caller() {
        let sb = sandbox();
        policy(&sb, "advise", json!({"reads": "read-committed"}), json!({}));
        let alice = Agent::new(&sb, "cc-alice", sb.wt("a"));
        alice.write("pkg/m13.py", "# module m13\nfrom pkg import other\n\n\ndef f13_0(x):\n    return other.h1(x) + 4\n");
        bob_lands_dict(&sb, DICT, "[\"value\"]");
        alice.commit("feat0");
        land(&sb, sb.wt("a"), Some(land::LANDED));
    }

    // TS: 'the feature is warned when the change lands, and the sync lists its call as still using the old version'
    #[test]
    fn the_feature_is_warned_when_the_change_lands_and_the_sync_lists_its_call_as_still_using_the_old_version() {
        for sync in ["advise", "auto"] {
            let sb = sandbox();
            policy(&sb, sync, json!({"reads": "read-committed"}), json!({}));
            let alice = Agent::new(&sb, "cc-alice", sb.wt("a"));
            alice.read("pkg/h1.py");
            alice.write("pkg/m13.py", &m13("h1.h1(x)"));
            alice.commit("feat0");
            bob_lands_dict(&sb, DICT, "[\"value\"]");
            alice.read("README.md");
            if sync == "advise" {
                assert!(
                    re(r"pkg/m13\.py L6: your change uses the value h1 returns, but main changed what h1 returns \(now a dict\) in pkg/h1\.py")
                        .is_match(&alice.all()),
                    "{}",
                    alice.all()
                );
            } else {
                let text = alice.note_matching("mascc merged main into this workspace");
                assert!(text.contains("Your calls that still use the old version: pkg/m13.py:6"), "{}", alice.all());
            }
        }
    }
}
