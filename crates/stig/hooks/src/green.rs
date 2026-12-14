//! Test runs in shell calls: does a shell line run a test command (`is_green_command`),
//! is its status the test command's (`judge_green_line`), and did the call finish and succeed (`shell_outcome`). The hook
//! uses them to tell a boundary signal ("the tests passed") and, for Codex, a test run whose result can't be read.

use mascc_stig_core::policy::Policy;
use mascc_stig_lang::js::{slice_utf16_prefix, utf16_len};
use mascc_stig_lang::shell::{lex, Tok};
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

/// Test runners whose success counts as a green point when automation.green isn't set (plus landing.checks).
pub const DEFAULT_GREEN: &[&str] = &[
    r"\b(npm|pnpm|yarn|bun)\s+(run\s+)?test\b",
    r"\b(npx\s+)?(vitest|jest|mocha)\b",
    r"\bnode\s+(--\S+\s+)*--test\b",
    r"\b(python3?\s+-m\s+)?(pytest|unittest)\b",
    r"\bcargo\s+(test|nextest)\b",
    r"\bgo\s+test\b",
    r"\bmake\s+(test|check)\b",
    r"\b(deno|dotnet)\s+test\b",
    r"\b(mvn|gradlew?)\s+(\S+\s+)*test\b",
    r"\btox\b",
];

const SHELLS: &[&str] = &["bash", "sh", "zsh", "dash", "ksh"];
const COMPOUND: &[&str] = &["if", "then", "else", "elif", "fi", "do", "done", "while", "until", "for", "case", "esac", "select", "function", "{", "}", "!", "coproc"];
const RUNNERS: &[&str] = &["npx", "bunx", "pnpx"];
const PACKAGE_MANAGERS: &[&str] = &["npm", "pnpm", "yarn", "bun"];

fn basename(p: &str) -> &str {
    let t = p.trim_end_matches('/');
    t.rsplit('/').next().unwrap_or(t)
}

fn green_patterns(policy: &Policy) -> Vec<String> {
    match &policy.automation.green {
        Some(g) => g.clone(),
        None => DEFAULT_GREEN.iter().map(|s| s.to_string()).collect(),
    }
}

/// `new RegExp(re, 'y')` at 0: the pattern anchored at the start. None when it doesn't compile here.
fn sticky(re: &str) -> Option<Regex> {
    Regex::new(&format!("^(?:{re})")).ok()
}

/// Does the shell line run a test command (automation.green, else DEFAULT_GREEN and landing.checks)? Only the commands
/// the line runs count, not text in quotes, arguments or heredoc bodies.
pub fn is_green_command(policy: &Policy, command: &str) -> bool {
    runs_tests(policy, command, &green_checks(policy), 0)
}

fn words_of(toks: &[Tok]) -> impl Iterator<Item = &str> {
    toks.iter().filter_map(|t| match t {
        Tok::Word { v, .. } => Some(v.as_str()),
        _ => None,
    })
}

fn runs_tests(policy: &Policy, src: &str, checks: &[String], depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    let mut words: Vec<String> = Vec::new();
    let run = |words: &mut Vec<String>| -> bool {
        let taken = std::mem::take(words);
        let argv = strip_prefixes(&taken);
        if argv.is_empty() {
            return false;
        }
        match shell_script(argv) {
            Some(script) => runs_tests(policy, &script, checks, depth + 1),
            None => test_run(policy, argv, checks),
        }
    };
    for t in lex(src).toks {
        match t {
            Tok::Word { v, .. } => words.push(v),
            Tok::Op { .. } => {
                if run(&mut words) {
                    return true;
                }
            }
            Tok::Redir { .. } => {}
        }
    }
    run(&mut words)
}

/// The last command of each gate check: it is the test command in the check. Only when automation.green isn't set.
fn green_checks(policy: &Policy) -> Vec<String> {
    if policy.automation.green.is_some() {
        return vec![];
    }
    policy.landing.checks.iter().map(|c| last_command(c)).filter(|c| !c.is_empty()).collect()
}

fn is_assignment(w: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").unwrap()).is_match(w)
}

/// `env`, `time` and `VAR=value` before a command.
fn strip_prefixes(words: &[String]) -> &[String] {
    let mut argv = words;
    while argv.len() > 1 && (argv[0] == "env" || argv[0] == "time" || is_assignment(&argv[0])) {
        argv = &argv[1..];
    }
    argv
}

/// The script of `bash -c '…'` (any shell, `-lc` and the like), or None.
fn shell_script(argv: &[String]) -> Option<String> {
    if !SHELLS.contains(&basename(&argv[0])) {
        return None;
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^-[a-zA-Z]*c[a-zA-Z]*$").unwrap());
    let ci = argv.iter().enumerate().position(|(k, a)| k > 0 && re.is_match(a))?;
    argv.get(ci + 1).cloned()
}

/// Is this simple command (prefixes stripped) a test run? A pattern counts only when it matches from the first word;
/// the command is also tried after the program that runs it (`npx vitest`, `npm run test`), and by the file name of a
/// program given by its path.
fn test_run(policy: &Policy, argv: &[String], checks: &[String]) -> bool {
    let mut forms: Vec<Vec<String>> = Vec::new();
    let mut a: Vec<String> = argv.to_vec();
    while !a.is_empty() {
        forms.push(a.clone());
        if a[0].contains('/') {
            let mut f = vec![basename(&a[0]).to_string()];
            f.extend(a[1..].iter().cloned());
            forms.push(f);
        }
        let mut k = if RUNNERS.contains(&a[0].as_str()) {
            1
        } else if PACKAGE_MANAGERS.contains(&a[0].as_str()) && a.get(1).is_some_and(|x| ["run", "exec", "dlx", "x"].contains(&x.as_str())) {
            2
        } else {
            0
        };
        if k == 0 {
            break;
        }
        while a.get(k).is_some_and(|x| x.starts_with('-')) {
            k += 1;
        }
        a = a.get(k..).map(<[String]>::to_vec).unwrap_or_default();
    }
    let texts: Vec<String> = forms.iter().map(|f| f.join(" ")).collect();
    if texts.iter().any(|t| checks.iter().any(|c| t == c || t.starts_with(&format!("{c} ")))) {
        return true;
    }
    green_patterns(policy).iter().any(|re| match sticky(re) {
        Some(r) => texts.iter().any(|t| r.is_match(t)),
        None => false,
    })
}

/// Whether a shell line counts as a passing test run, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GreenVerdict {
    pub green: bool,
    pub reason: String,
}

/// Does this shell line run a test command whose exit status is the line's? (src/auto.ts judgeGreenLine, with the
/// rules there: chains, pipes and pipefail, `||`, background, subshells and nested shells; compound commands and
/// lines that don't parse are not green.) Codex needs one isolated test command.
pub fn judge_green_line(policy: &Policy, command: &str, agent: &str) -> GreenVerdict {
    let r = green_list(policy, command, 0);
    if r.green == Some(true) && agent == "codex" && !isolated_command(command) {
        return GreenVerdict { green: false, reason: "Codex needs one isolated test command: chains, pipes, redirects and nested shells can hide its result".into() };
    }
    GreenVerdict { green: r.green == Some(true), reason: r.why }
}

fn isolated_command(command: &str) -> bool {
    let l = lex(command);
    if l.malformed || l.opaque || l.toks.is_empty() || l.toks.iter().any(|t| !matches!(t, Tok::Word { .. })) {
        return false;
    }
    let words: Vec<String> = words_of(&l.toks).map(str::to_string).collect();
    let argv = strip_prefixes(&words);
    !argv.is_empty() && shell_script(argv).is_none()
}

/// `set -o pipefail` / `set +o pipefail` (also `set -euo pipefail`, zsh's `setopt pipefail`): the new setting.
fn pipefail_setting(words: &[String]) -> Option<bool> {
    static PF: OnceLock<Regex> = OnceLock::new();
    static FLAG: OnceLock<Regex> = OnceLock::new();
    let pf_re = PF.get_or_init(|| Regex::new(r"(?i)^pipe_?fail$").unwrap());
    let pf = |w: Option<&String>| w.is_some_and(|w| pf_re.is_match(w));
    let first = words.first().map(String::as_str);
    if first == Some("setopt") || first == Some("unsetopt") {
        return words[1..].iter().any(|w| pf(Some(w))).then_some(first == Some("setopt"));
    }
    if first != Some("set") {
        return None;
    }
    let flag = FLAG.get_or_init(|| Regex::new(r"^[-+][a-zA-Z]*o$").unwrap());
    let mut r = None;
    for k in 1..words.len() {
        if flag.is_match(&words[k]) && pf(words.get(k + 1)) {
            r = Some(words[k].starts_with('-'));
        }
    }
    r
}

/// A test command in the arguments of a command that isn't a test run (`echo npm test`), for a reason.
fn mentioned_test(policy: &Policy, args: &[String], checks: &[String]) -> Option<String> {
    let text = args.join(" ");
    if let Some(c) = checks.iter().find(|c| text.contains(c.as_str())) {
        return Some(c.clone());
    }
    for re in green_patterns(policy) {
        if let Ok(r) = Regex::new(&re) {
            if let Some(m) = r.find(&text) {
                if !m.as_str().is_empty() {
                    return Some(m.as_str().to_string());
                }
            }
        }
    }
    None
}

fn js_space_collapse(s: &str) -> String {
    let mut out = String::new();
    let mut in_space = false;
    for c in s.chars() {
        if mascc_stig_lang::js::is_space(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out
}

/// A command's words for a reason: `npm test -- --grep x`, shortened.
fn quote(words: &[String]) -> String {
    let s = js_space_collapse(&words.join(" "));
    if utf16_len(&s) > 40 {
        format!("`{}…`", slice_utf16_prefix(&s, 39))
    } else {
        format!("`{s}`")
    }
}

#[derive(Debug, Clone)]
struct Judged {
    green: Option<bool>,
    why: String,
    test: Option<String>,
    words: Vec<String>,
}

fn unparsed() -> Judged {
    Judged { green: None, why: "the line doesn't parse".into(), test: None, words: vec![] }
}

fn judged(green: Option<bool>, why: impl Into<String>) -> Judged {
    Judged { green, why: why.into(), test: None, words: vec![] }
}

struct Parser<'a> {
    policy: &'a Policy,
    toks: Vec<Tok>,
    pos: usize,
    checks: Vec<String>,
    no_test: String,
    depth: usize,
}

fn op_is(t: Option<&Tok>, vs: &[&str]) -> bool {
    matches!(t, Some(Tok::Op { v }) if vs.contains(&v.as_str()))
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    /// A simple command or `( list )`, and whether its success means the tests passed.
    fn element(&mut self, pf: bool) -> Judged {
        if op_is(self.peek(), &["("]) {
            self.pos += 1;
            let inner = self.list(pf, Some(")"));
            if !op_is(self.peek(), &[")"]) {
                return if inner.green.is_none() { inner } else { unparsed() };
            }
            self.pos += 1;
            while matches!(self.peek(), Some(Tok::Redir { .. })) {
                self.pos += 1;
            }
            return Judged { words: vec![], ..inner };
        }
        let mut words: Vec<String> = Vec::new();
        while let Some(t) = self.peek() {
            if matches!(t, Tok::Op { .. }) {
                break;
            }
            if let Tok::Word { v, .. } = t {
                words.push(v.clone());
            }
            self.pos += 1;
        }
        if words.is_empty() {
            return if op_is(self.peek(), &["("]) {
                Judged { green: None, why: "it defines a function".into(), test: None, words }
            } else {
                Judged { green: Some(false), why: self.no_test.clone(), test: None, words }
            };
        }
        if COMPOUND.contains(&words[0].as_str()) {
            let why = format!("`{}` makes a compound or negated command, and mascc doesn't judge those", words[0]);
            return Judged { green: None, why, test: None, words };
        }
        let argv = strip_prefixes(&words).to_vec();
        if let Some(script) = shell_script(&argv) {
            let inner = green_list(self.policy, &script, self.depth + 1);
            let upto = argv.iter().position(|a| *a == script).unwrap_or(argv.len());
            let why = format!("in `{}`: {}", argv[..upto].join(" "), inner.why);
            return Judged { green: inner.green, why, test: inner.test, words };
        }
        if test_run(self.policy, &argv, &self.checks) {
            let q = quote(&words);
            return Judged { green: Some(true), why: format!("{q} is the last command, so its status is the line's"), test: Some(q), words };
        }
        let why = match mentioned_test(self.policy, &argv[1..], &self.checks) {
            Some(m) => format!("`{}` runs, `{m}` is only an argument", argv[0]),
            None => self.no_test.clone(),
        };
        Judged { green: Some(false), why, test: None, words }
    }

    /// Without pipefail, a pipeline's status is its last command's; with it, the pipeline succeeds only if all do.
    fn pipeline(&mut self, pf: bool) -> Judged {
        let mut parts = vec![self.element(pf)];
        while op_is(self.peek(), &["|", "|&"]) {
            self.pos += 1;
            while op_is(self.peek(), &["\n"]) {
                self.pos += 1;
            }
            parts.push(self.element(pf));
        }
        if let Some(bad) = parts.iter().find(|p| p.green.is_none()) {
            return bad.clone();
        }
        if parts.len() == 1 {
            return parts.pop().unwrap();
        }
        let Some(tested) = parts.iter().find(|p| p.green == Some(true)).cloned() else { return judged(Some(false), self.no_test.clone()) };
        let last = parts.last().unwrap().clone();
        let t = tested.test.clone().unwrap_or_default();
        if pf {
            return Judged { green: Some(true), why: format!("{t} is in a pipeline after `set -o pipefail`, so the pipeline fails when it fails"), test: tested.test, words: vec![] };
        }
        if last.green == Some(true) {
            return Judged { words: vec![], ..last };
        }
        let paren = ["( … )".to_string()];
        let piped = quote(if last.words.is_empty() { &paren } else { &last.words });
        Judged { green: Some(false), why: format!("{t} is piped into {piped} without pipefail"), test: tested.test, words: vec![] }
    }

    /// Pipelines joined by ; newline && || &: the line's status is the last pipeline's.
    fn list(&mut self, mut pf: bool, close: Option<&str>) -> Judged {
        let mut green = false;
        let mut why = self.no_test.clone();
        let mut test: Option<String> = None;
        let mut last_tested = false;
        let mut join = ";".to_string();
        loop {
            while op_is(self.peek(), &["\n"]) || (join == ";" && op_is(self.peek(), &[";"])) {
                self.pos += 1;
            }
            let Some(t) = self.peek() else { break };
            if close.is_some_and(|c| op_is(Some(t), &[c])) {
                break;
            }
            if let Tok::Op { v } = t {
                if v != "(" {
                    let shown = if v == "\n" { "newline" } else { v.as_str() };
                    return judged(None, format!("unexpected `{shown}`"));
                }
            }
            let p = self.pipeline(pf);
            if p.green.is_none() {
                return p;
            }
            pf = pipefail_setting(&p.words).unwrap_or(pf);
            let p_green = p.green == Some(true);
            if join == "||" {
                green = false;
                why = if p_green {
                    format!("{} runs after `||`, so the line can succeed without it", p.test.clone().unwrap_or_default())
                } else if let Some(t) = &test {
                    format!("`||` after the test command: the line succeeds even when {t} fails")
                } else {
                    p.why.clone()
                };
            } else {
                green = p_green;
                why = if p_green || p.test.is_some() || test.is_none() {
                    p.why.clone()
                } else {
                    let dots = ["…".to_string()];
                    let w = quote(if p.words.is_empty() { &dots } else { &p.words });
                    format!("{w} runs after {}, so the line's status is not the tests'", test.clone().unwrap_or_default())
                };
            }
            last_tested = p.test.is_some();
            if p.test.is_some() {
                test = p.test.clone();
            }
            let sep = self.peek();
            if sep.is_none() || close.is_some_and(|c| op_is(sep, &[c])) {
                join = ";".into();
                break;
            }
            if !op_is(sep, &["&&", "||", "&", ";", "\n"]) {
                return unparsed();
            }
            let v = match sep {
                Some(Tok::Op { v }) => v.clone(),
                _ => unreachable!(),
            };
            join = if v == "\n" { ";".into() } else { v };
            self.pos += 1;
        }
        if join == "&&" || join == "||" {
            return judged(None, format!("the line ends with `{join}`"));
        }
        if join == "&" {
            let w = if last_tested { format!("{} runs in the background (`&`)", test.clone().unwrap_or_default()) } else { why };
            return Judged { green: Some(false), why: w, test, words: vec![] };
        }
        Judged { green: Some(green), why, test, words: vec![] }
    }
}

fn green_list(policy: &Policy, src: &str, depth: usize) -> Judged {
    if depth > 4 {
        return judged(None, "too many nested shells");
    }
    let l = lex(src);
    if l.malformed {
        return unparsed();
    }
    let checks = green_checks(policy);
    let no_test = match &policy.automation.green {
        None => format!("no test command (automation.green: default{})", if checks.is_empty() { "" } else { ", plus landing.checks" }),
        Some(g) => format!("no test command (automation.green: {})", mascc_stig_core::json::stringify(&serde_json::json!(g))),
    };
    let mut p = Parser { policy, toks: l.toks, pos: 0, checks, no_test, depth };
    let r = p.list(false, None);
    if r.green.is_some() && p.pos < p.toks.len() {
        return unparsed();
    }
    r
}

/// The last simple command of a shell line, its words joined by spaces.
pub fn last_command(src: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    for t in lex(src).toks {
        match t {
            Tok::Op { .. } => words.clear(),
            Tok::Word { v, .. } => words.push(v),
            Tok::Redir { .. } => {}
        }
    }
    words.join(" ")
}

/// 'passed' | 'failed' | 'unknown': unknown is deliberately distinct from success (Codex PostToolUse does not imply
/// exit 0).
pub fn shell_outcome(event: &str, response: &Value, input: Option<&Value>, agent: &str) -> &'static str {
    if event != "PostToolUse" {
        return "failed";
    }
    if input.and_then(|i| i.get("run_in_background")) == Some(&Value::Bool(true)) {
        return "unknown";
    }
    let codex = agent == "codex";
    let mut text = String::new();
    let mut has_status = false;
    if let Value::String(s) = response {
        text = s.clone();
        static CODEX: OnceLock<Regex> = OnceLock::new();
        static ANY: OnceLock<Regex> = OnceLock::new();
        let re = if codex {
            CODEX.get_or_init(|| Regex::new(r"(?i)\AExit code:[ \t]*(-?\d+)[ \t]*(?:\r?\n|\z)").unwrap())
        } else {
            ANY.get_or_init(|| Regex::new(r"(?i)Exit code:\s*(-?\d+)").unwrap())
        };
        if let Some(c) = re.captures(s) {
            if &c[1] != "0" {
                return "failed";
            }
            has_status = true;
        }
    }
    if let Value::Object(r) = response {
        if r.get("interrupted") == Some(&Value::Bool(true)) || r.get("is_error") == Some(&Value::Bool(true)) {
            return "failed";
        }
        let present = |k: &str| r.get(k).is_some_and(|v| !v.is_null());
        if present("backgroundTaskId") || present("timedOutAfterMs") || present("session_id") || r.get("truncated") == Some(&Value::Bool(true)) {
            return "unknown";
        }
        text = ["stdout", "stderr", "output"].iter().filter_map(|k| r.get(*k).and_then(Value::as_str)).collect::<Vec<_>>().join("\n");
        for k in ["exit_code", "exitCode", "returnCode", "code"] {
            if codex && r.contains_key(k) && !r[k].is_number() {
                return "unknown";
            }
            if let Some(n) = r.get(k).and_then(Value::as_f64) {
                if n != 0.0 {
                    return "failed";
                }
                has_status = true;
            }
        }
    }
    if !codex {
        return "passed";
    }
    static TRUNC: OnceLock<Regex> = OnceLock::new();
    let trunc = TRUNC.get_or_init(|| {
        Regex::new(r"(?i)truncated output|(?:tokens?|characters?) truncated|(?:output|content) (?:was |has been )?truncated|\bProcess (?:running|exited with code [1-9])").unwrap()
    });
    if trunc.is_match(&text) {
        return "unknown";
    }
    // A failure in stdout wins even over a contradictory status 0.
    static FAIL: OnceLock<Regex> = OnceLock::new();
    let fail = FAIL.get_or_init(|| Regex::new(r"(?m)^\s*not ok\b|^# (?:fail|cancelled) [1-9]\d*\s*$").unwrap());
    if fail.is_match(&text) {
        return "failed";
    }
    if has_status {
        return "passed";
    }
    let Some(command) = shell_command(input) else { return "unknown" };
    if !isolated_command(&command) {
        return "unknown";
    }
    summary_outcome(&text)
}

/// node:test's complete final TAP footer (a lone '# fail 0' can be partial output).
fn summary_outcome(text: &str) -> &'static str {
    static FOOTER: OnceLock<Regex> = OnceLock::new();
    let re = FOOTER.get_or_init(|| {
        Regex::new(r"\A# tests (\d+)\r?\n# suites (\d+)\r?\n# pass (\d+)\r?\n# fail 0\r?\n# cancelled 0\r?\n# skipped (\d+)\r?\n# todo (\d+)\r?\n# duration_ms \d+(?:\.\d+)?\s*\z").unwrap()
    });
    let from = text.rfind("\n# tests ").map(|i| i + 1).unwrap_or(0);
    let Some(c) = re.captures(&text[from..]) else { return "unknown" };
    let n = |i: usize| c[i].parse::<f64>().unwrap_or(f64::NAN);
    if n(3) > 0.0 && n(1) == n(3) + n(4) + n(5) {
        "passed"
    } else {
        "unknown"
    }
}

pub fn shell_succeeded(event: &str, response: &Value, input: Option<&Value>, agent: &str) -> bool {
    shell_outcome(event, response, input, agent) == "passed"
}

/// The shell command of a Bash call (a string, or argv for Codex, quoted back into a line).
pub fn shell_command(input: Option<&Value>) -> Option<String> {
    match input?.get("command")? {
        Value::String(s) => Some(s.clone()),
        Value::Array(a) if a.iter().all(Value::is_string) => {
            static SAFE: OnceLock<Regex> = OnceLock::new();
            let safe = SAFE.get_or_init(|| Regex::new(r"^[\w@%+=:,./-]+$").unwrap());
            Some(
                a.iter()
                    .map(|x| {
                        let s = x.as_str().unwrap();
                        if safe.is_match(s) && s.is_ascii() {
                            s.to_string()
                        } else {
                            format!("'{}'", s.replace('\'', "'\\''"))
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        }
        _ => None,
    }
}

/// One line, at most `max` characters (UTF-16 units, as JavaScript counts).
pub fn short_text(s: &str, max: usize) -> String {
    let one = js_space_collapse(s);
    let one = mascc_stig_lang::js::trim(&one).to_string();
    if utf16_len(&one) > max {
        format!("{}…", slice_utf16_prefix(&one, max - 1))
    } else {
        one
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn p() -> Policy {
        mascc_stig_core::policy::default_policy()
    }

    fn green(line: &str) -> bool {
        judge_green_line(&p(), line, "claude-code").green
    }

    #[test]
    fn green_lines() {
        for l in ["npm test", "pnpm run test -- --watch=false", "pytest -q tests/", "python3 -m pytest", "cargo test", "go test ./...", "make check", "cd x && npm test", "a; npm test", "bash -lc 'cd x && npm test'", "(cd x && npm test)", "set -o pipefail; npm test | tail", ".venv/bin/pytest"] {
            assert!(green(l), "{l}");
        }
        for l in ["echo npm test", "npm test && echo done", "npm test | tail", "npm test &", "a || npm test", "npm test || true", "if npm test; then :; fi", "npm test 'unterminated", "git commit -m 'fix npm test'"] {
            assert!(!green(l), "{l}");
        }
        assert_eq!(judge_green_line(&p(), "npm test | tail", "claude-code").reason, "`npm test` is piped into `tail` without pipefail");
        assert_eq!(judge_green_line(&p(), "echo npm test", "claude-code").reason, "`echo` runs, `npm test` is only an argument");
        assert!(!judge_green_line(&p(), "cd x && npm test", "codex").green);
        assert!(is_green_command(&p(), "cd x && npm test | tail"));
        assert!(!is_green_command(&p(), "echo 'npm test'"));
    }

    #[test]
    fn outcomes() {
        assert_eq!(shell_outcome("PostToolUse", &json!({ "stdout": "ok" }), None, "claude-code"), "passed");
        assert_eq!(shell_outcome("PostToolUseFailure", &json!({}), None, "claude-code"), "failed");
        assert_eq!(shell_outcome("PostToolUse", &json!({ "stdout": "x", "backgroundTaskId": "b" }), None, "claude-code"), "unknown");
        assert_eq!(shell_outcome("PostToolUse", &json!("Exit code: 1\nboom"), None, "codex"), "failed");
        assert_eq!(shell_outcome("PostToolUse", &json!("Exit code: 0\nok"), None, "codex"), "passed");
        assert_eq!(shell_outcome("PostToolUse", &json!("all good"), Some(&json!({ "command": "npm test" })), "codex"), "unknown");
        let tap = "# tests 3\n# suites 1\n# pass 3\n# fail 0\n# cancelled 0\n# skipped 0\n# todo 0\n# duration_ms 12.5\n";
        assert_eq!(shell_outcome("PostToolUse", &json!(tap), Some(&json!({ "command": "node --test" })), "codex"), "passed");
        assert_eq!(shell_outcome("PostToolUse", &json!(tap), Some(&json!({ "command": "node --test | tail" })), "codex"), "unknown");
        assert_eq!(shell_outcome("PostToolUse", &json!({ "stdout": "not ok 1 - x", "exit_code": 0 }), None, "codex"), "failed");
    }

    #[test]
    fn commands_and_text() {
        assert_eq!(shell_command(Some(&json!({ "command": ["bash", "-lc", "echo 'hi'"] }))).unwrap(), "bash -lc 'echo '\\''hi'\\'''");
        assert_eq!(short_text("  a \n b  ", 80), "a b");
        assert_eq!(short_text(&"x".repeat(100), 10), format!("{}…", "x".repeat(9)));
        assert_eq!(last_command("npm ci && npm test -- --x"), "npm test -- --x");
    }
}
