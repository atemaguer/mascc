//! Conformance: the specification (spec/) against the build. The JSON Schemas in spec/schemas validate real `--json`
//! output; `mascc --help` and `mascc <command> --help` name exactly the commands and options of spec/cli.md; the default
//! policy validates against spec/schemas/policy.json; every finding id is in spec/findings.md.
//!
//! The validator is a small subset of JSON Schema (draft 2020-12), so the suite needs no dependency. It fails on a
//! keyword it doesn't know, so a schema can't silently use more than it checks. Schema patterns are ECMAScript regular
//! expressions (with lookahead), which the `regex` crate doesn't take: a small backtracking matcher for the subset the
//! schemas and this file use is below (`es`).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

use mascc_conformance::scenario::{commit_all, AREA_SIG, FILES};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

fn spec_dir() -> PathBuf {
    checkout().join("spec")
}

fn schemas_dir() -> PathBuf {
    spec_dir().join("schemas")
}

// ---- a backtracking ECMAScript regex subset ----

mod es {
    //! Literals, `.`, `^`, `$`, classes (`[a-z\s]`, negated), `\s \S \d \D \w \W` and escaped literals, groups
    //! (`(…)`, `(?:…)`), lookahead and lookbehind (`(?=…)`, `(?!…)`, `(?<=…)`, `(?<!…)`), alternation, and the
    //! quantifiers `* + ? {n} {n,} {n,m}` (a lazy `?` after one is accepted and matched greedily: `test` only asks
    //! whether there is a match, and the scans below don't use lazy quantifiers).

    #[derive(Debug, Clone)]
    enum Item {
        Ch(char),
        Range(char, char),
        Esc(char),
    }

    #[derive(Debug, Clone)]
    enum Node {
        Ch(char),
        Any,
        Esc(char),
        Class(Vec<Item>, bool),
        Start,
        End,
        Group(Alt),
        Look(Alt, bool, bool), // (alternatives, ahead, negated)
        Repeat(Box<Node>, usize, usize),
    }

    type Alt = Vec<Vec<Node>>;

    pub struct Re {
        alt: Alt,
    }

    struct Parser<'a> {
        s: &'a [char],
        i: usize,
    }

    impl Parser<'_> {
        fn peek(&self) -> Option<char> {
            self.s.get(self.i).copied()
        }
        fn eat(&mut self, c: char) -> bool {
            if self.peek() == Some(c) {
                self.i += 1;
                true
            } else {
                false
            }
        }
        fn alt(&mut self) -> Result<Alt, String> {
            let mut alts = vec![self.seq()?];
            while self.eat('|') {
                alts.push(self.seq()?);
            }
            Ok(alts)
        }
        fn seq(&mut self) -> Result<Vec<Node>, String> {
            let mut out = Vec::new();
            while let Some(c) = self.peek() {
                if c == '|' || c == ')' {
                    break;
                }
                let atom = self.atom()?;
                out.push(self.quantified(atom)?);
            }
            Ok(out)
        }
        fn number(&mut self) -> Option<usize> {
            let start = self.i;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.i += 1;
            }
            if start == self.i {
                None
            } else {
                self.s[start..self.i].iter().collect::<String>().parse().ok()
            }
        }
        fn quantified(&mut self, atom: Node) -> Result<Node, String> {
            let (min, max) = match self.peek() {
                Some('*') => (0, usize::MAX),
                Some('+') => (1, usize::MAX),
                Some('?') => (0, 1),
                Some('{') => {
                    let save = self.i;
                    self.i += 1;
                    let Some(min) = self.number() else {
                        return Err("bad quantifier".into());
                    };
                    let max = if self.eat(',') { self.number().unwrap_or(usize::MAX) } else { min };
                    if !self.eat('}') || max < min {
                        self.i = save;
                        return Err("bad quantifier".into());
                    }
                    self.i -= 1;
                    (min, max)
                }
                _ => return Ok(atom),
            };
            self.i += 1;
            if matches!(atom, Node::Start | Node::End | Node::Look(..)) {
                return Err("nothing to repeat".into());
            }
            self.eat('?');
            Ok(Node::Repeat(Box::new(atom), min, max))
        }
        fn escape(&mut self) -> Result<char, String> {
            match self.peek() {
                Some(c) => {
                    self.i += 1;
                    if c.is_ascii_alphanumeric() && !"sSdDwW".contains(c) {
                        return Err(format!("unsupported escape \\{c}"));
                    }
                    Ok(c)
                }
                None => Err("\\ at end of pattern".into()),
            }
        }
        fn atom(&mut self) -> Result<Node, String> {
            let c = self.peek().expect("an atom");
            self.i += 1;
            Ok(match c {
                '.' => Node::Any,
                '^' => Node::Start,
                '$' => Node::End,
                '\\' => Node::Esc(self.escape()?),
                '(' => {
                    let node = if self.eat('?') {
                        if self.eat(':') {
                            Node::Group(self.alt()?)
                        } else if self.eat('=') {
                            Node::Look(self.alt()?, true, false)
                        } else if self.eat('!') {
                            Node::Look(self.alt()?, true, true)
                        } else if self.eat('<') {
                            let neg = if self.eat('!') {
                                true
                            } else if self.eat('=') {
                                false
                            } else {
                                return Err("named groups are outside the subset".into());
                            };
                            Node::Look(self.alt()?, false, neg)
                        } else {
                            return Err("bad group".into());
                        }
                    } else {
                        Node::Group(self.alt()?)
                    };
                    if !self.eat(')') {
                        return Err("unterminated group".into());
                    }
                    node
                }
                ')' => return Err("unmatched )".into()),
                '[' => {
                    let neg = self.eat('^');
                    let mut items = Vec::new();
                    loop {
                        let Some(c) = self.peek() else { return Err("unterminated class".into()) };
                        self.i += 1;
                        if c == ']' {
                            break;
                        }
                        let item = if c == '\\' { Item::Esc(self.escape()?) } else { Item::Ch(c) };
                        if self.peek() == Some('-') && self.s.get(self.i + 1).is_some_and(|&n| n != ']') {
                            if let Item::Ch(lo) | Item::Esc(lo) = item {
                                if !"sSdDwW".contains(lo) || matches!(item, Item::Ch(_)) {
                                    self.i += 1;
                                    let hc = self.s[self.i];
                                    self.i += 1;
                                    let hi = if hc == '\\' { self.escape()? } else { hc };
                                    if hi < lo {
                                        return Err("range out of order".into());
                                    }
                                    items.push(Item::Range(lo, hi));
                                    continue;
                                }
                            }
                        }
                        items.push(item);
                    }
                    Node::Class(items, neg)
                }
                '*' | '+' | '?' | '{' => return Err("nothing to repeat".into()),
                c => Node::Ch(c),
            })
        }
    }

    fn esc_matches(e: char, c: char) -> bool {
        let space = c.is_whitespace() || c == '\u{feff}';
        let digit = c.is_ascii_digit();
        let word = c.is_ascii_alphanumeric() || c == '_';
        match e {
            's' => space,
            'S' => !space,
            'd' => digit,
            'D' => !digit,
            'w' => word,
            'W' => !word,
            other => other == c,
        }
    }

    impl Re {
        pub fn new(pattern: &str) -> Result<Re, String> {
            let chars: Vec<char> = pattern.chars().collect();
            let mut p = Parser { s: &chars, i: 0 };
            let alt = p.alt()?;
            if p.i != chars.len() {
                return Err("unmatched )".into());
            }
            Ok(Re { alt })
        }

        /// The first match at or after `from`: (start, end).
        pub fn find_at(&self, text: &[char], from: usize) -> Option<(usize, usize)> {
            (from..=text.len()).find_map(|s| {
                let end = std::cell::Cell::new(None);
                m_alt(&self.alt, text, s, &mut |e| {
                    end.set(Some(e));
                    true
                })
                .then(|| (s, end.get().expect("an end")))
            })
        }

        pub fn test(&self, text: &str) -> bool {
            let chars: Vec<char> = text.chars().collect();
            self.find_at(&chars, 0).is_some()
        }
    }

    fn m_alt(alt: &Alt, t: &[char], i: usize, k: &mut dyn FnMut(usize) -> bool) -> bool {
        alt.iter().any(|seq| m_seq(seq, t, i, k))
    }

    fn m_seq(seq: &[Node], t: &[char], i: usize, k: &mut dyn FnMut(usize) -> bool) -> bool {
        match seq.split_first() {
            None => k(i),
            Some((n, rest)) => m_node(n, t, i, &mut |j| m_seq(rest, t, j, k)),
        }
    }

    fn one(t: &[char], i: usize, f: impl Fn(char) -> bool, k: &mut dyn FnMut(usize) -> bool) -> bool {
        t.get(i).is_some_and(|&c| f(c)) && k(i + 1)
    }

    fn m_node(n: &Node, t: &[char], i: usize, k: &mut dyn FnMut(usize) -> bool) -> bool {
        match n {
            Node::Ch(c) => one(t, i, |x| x == *c, k),
            Node::Any => one(t, i, |x| !matches!(x, '\n' | '\r' | '\u{2028}' | '\u{2029}'), k),
            Node::Esc(e) => one(t, i, |x| esc_matches(*e, x), k),
            Node::Class(items, neg) => one(
                t,
                i,
                |x| {
                    let hit = items.iter().any(|it| match it {
                        Item::Ch(c) => *c == x,
                        Item::Range(lo, hi) => *lo <= x && x <= *hi,
                        Item::Esc(e) => esc_matches(*e, x),
                    });
                    hit != *neg
                },
                k,
            ),
            Node::Start => i == 0 && k(i),
            Node::End => i == t.len() && k(i),
            Node::Group(alt) => m_alt(alt, t, i, k),
            Node::Look(alt, ahead, neg) => {
                let found = if *ahead {
                    m_alt(alt, t, i, &mut |_| true)
                } else {
                    (0..=i).any(|s| m_alt(alt, t, s, &mut |e| e == i))
                };
                found != *neg && k(i)
            }
            Node::Repeat(node, min, max) => rep(node, *min, *max, 0, t, i, k),
        }
    }

    fn rep(n: &Node, min: usize, max: usize, count: usize, t: &[char], i: usize, k: &mut dyn FnMut(usize) -> bool) -> bool {
        if count < max && m_node(n, t, i, &mut |j| (j != i || count < min) && rep(n, min, max, count + 1, t, j, k)) {
            return true;
        }
        count >= min && k(i)
    }
}

// ---- a dependency-free JSON Schema subset ----

/// Keywords the validator checks.
const CHECKED: &[&str] = &[
    "type", "properties", "required", "additionalProperties", "patternProperties", "items", "prefixItems", "minItems",
    "maxItems", "enum", "const", "anyOf", "oneOf", "allOf", "$ref", "minimum", "maximum", "minLength", "pattern",
];
/// Keywords that only annotate.
const ANNOTATIONS: &[&str] = &["$schema", "$id", "$comment", "title", "description", "default", "examples", "$defs"];

fn known(k: &str) -> bool {
    CHECKED.contains(&k) || ANNOTATIONS.contains(&k)
}

thread_local! {
    static CACHE: RefCell<BTreeMap<String, Value>> = const { RefCell::new(BTreeMap::new()) };
}

fn load_schema(file: &str) -> Value {
    CACHE.with(|c| {
        c.borrow_mut()
            .entry(file.to_string())
            .or_insert_with(|| {
                let f = schemas_dir().join(file);
                let text = fs::read_to_string(&f).unwrap_or_else(|e| panic!("read {}: {e}", f.display()));
                serde_json::from_str(&text).unwrap_or_else(|e| panic!("{file}: {e}"))
            })
            .clone()
    })
}

/// `#/$defs/x`, `other.json`, `other.json#/$defs/x`: relative to the schema file `file`.
fn resolve_ref(r: &str, file: &str) -> Result<(Value, String), String> {
    let (target, pointer) = r.split_once('#').unwrap_or((r, ""));
    let f = if target.is_empty() { file.to_string() } else { target.to_string() };
    let mut s = load_schema(&f);
    for part in pointer.split('/').filter(|p| !p.is_empty()) {
        let key = part.replace("~1", "/").replace("~0", "~");
        s = match s.get(&key) {
            Some(v) => v.clone(),
            None => return Err(format!("{file}: unresolved $ref {r}")),
        };
    }
    Ok((s, f))
}

fn type_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Array(_) => "array",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() || n.as_f64().is_some_and(|f| f.fract() == 0.0) {
                "integer"
            } else {
                "number"
            }
        }
        Value::Bool(_) => "boolean",
        Value::String(_) => "string",
        Value::Object(_) => "object",
    }
}

fn type_matches(want: &str, v: &Value) -> bool {
    let t = type_of(v);
    want == t || (want == "number" && t == "integer")
}

fn num(v: &Value) -> f64 {
    v.as_f64().expect("a number")
}

/// Errors of `value` against `schema` (from file `file`), each as `<json path>: <what>`; Err for a keyword outside the
/// subset (TS: it throws).
fn validate(schema: &Value, value: &Value, file: &str, at: &str) -> Result<Vec<String>, String> {
    let s = match schema {
        Value::Bool(true) => return Ok(vec![]),
        Value::Bool(false) => return Ok(vec![format!("{at}: not allowed")]),
        Value::Object(o) => o,
        _ => return Err(format!("{file}: not a schema")),
    };
    for k in s.keys() {
        if !known(k) {
            return Err(format!("{file}: keyword '{k}' is outside the validator's subset"));
        }
    }
    let mut errs = Vec::new();
    if let Some(r) = s.get("$ref") {
        let (sub, f) = resolve_ref(r.as_str().expect("a $ref string"), file)?;
        errs.extend(validate(&sub, value, &f, at)?);
    }
    if let Some(t) = s.get("type") {
        let types: Vec<&str> = match t {
            Value::Array(a) => a.iter().map(|x| x.as_str().expect("a type")).collect(),
            x => vec![x.as_str().expect("a type")],
        };
        if !types.iter().any(|t| type_matches(t, value)) {
            errs.push(format!("{at}: expected {}, got {}", types.join("|"), type_of(value)));
            return Ok(errs);
        }
    }
    if let Some(c) = s.get("const") {
        if stable(c) != stable(value) {
            errs.push(format!("{at}: expected {}", to_json(c)));
        }
    }
    if let Some(e) = s.get("enum") {
        if !e.as_array().expect("an enum").iter().any(|x| stable(x) == stable(value)) {
            errs.push(format!("{at}: {} not in {}", to_json(value), to_json(e)));
        }
    }
    if let Value::Number(_) = value {
        let v = num(value);
        if let Some(m) = s.get("minimum") {
            if v < num(m) {
                errs.push(format!("{at}: below {m}"));
            }
        }
        if let Some(m) = s.get("maximum") {
            if v > num(m) {
                errs.push(format!("{at}: above {m}"));
            }
        }
    }
    if let Value::String(text) = value {
        if let Some(m) = s.get("minLength") {
            if (text.encode_utf16().count() as f64) < num(m) {
                errs.push(format!("{at}: shorter than {m}"));
            }
        }
        if let Some(p) = s.get("pattern") {
            let p = p.as_str().expect("a pattern");
            let re = es::Re::new(p).map_err(|e| format!("{file}: bad pattern /{p}/: {e}"))?;
            if !re.test(text) {
                errs.push(format!("{at}: doesn't match /{p}/"));
            }
        }
    }
    if let Value::Array(items) = value {
        if let Some(m) = s.get("minItems") {
            if (items.len() as f64) < num(m) {
                errs.push(format!("{at}: fewer than {m} items"));
            }
        }
        if let Some(m) = s.get("maxItems") {
            if (items.len() as f64) > num(m) {
                errs.push(format!("{at}: more than {m} items"));
            }
        }
        let prefix = s.get("prefixItems").and_then(Value::as_array).cloned().unwrap_or_default();
        for (i, v) in items.iter().enumerate() {
            if i < prefix.len() {
                errs.extend(validate(&prefix[i], v, file, &format!("{at}[{i}]"))?);
            } else if let Some(it) = s.get("items") {
                errs.extend(validate(it, v, file, &format!("{at}[{i}]"))?);
            }
        }
    }
    if let Value::Object(o) = value {
        for r in s.get("required").and_then(Value::as_array).cloned().unwrap_or_default() {
            let r = r.as_str().expect("a required name");
            if !o.contains_key(r) {
                errs.push(format!("{at}: missing '{r}'"));
            }
        }
        let props = s.get("properties").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut patterns = Vec::new();
        for (p, sc) in s.get("patternProperties").and_then(Value::as_object).cloned().unwrap_or_default() {
            patterns.push((es::Re::new(&p).map_err(|e| format!("{file}: bad pattern /{p}/: {e}"))?, sc));
        }
        for (k, v) in o {
            let mut matched = false;
            if let Some(sc) = props.get(k) {
                matched = true;
                errs.extend(validate(sc, v, file, &format!("{at}.{k}"))?);
            }
            for (re, sc) in &patterns {
                if re.test(k) {
                    matched = true;
                    errs.extend(validate(sc, v, file, &format!("{at}.{k}"))?);
                }
            }
            if !matched {
                if let Some(ap) = s.get("additionalProperties") {
                    errs.extend(validate(ap, v, file, &format!("{at}.{k}"))?);
                }
            }
        }
    }
    if let Some(all) = s.get("allOf") {
        for sub in all.as_array().expect("allOf") {
            errs.extend(validate(sub, value, file, at)?);
        }
    }
    if let Some(any) = s.get("anyOf") {
        let subs = any.as_array().expect("anyOf");
        let mut firsts = Vec::new();
        let mut ok = false;
        for sub in subs {
            let e = validate(sub, value, file, at)?;
            if e.is_empty() {
                ok = true;
                break;
            }
            firsts.push(e[0].clone());
        }
        if !ok {
            errs.push(format!("{at}: matches none of anyOf ({})", firsts.join("; ")));
        }
    }
    if let Some(one) = s.get("oneOf") {
        let mut n = 0;
        for sub in one.as_array().expect("oneOf") {
            if validate(sub, value, file, at)?.is_empty() {
                n += 1;
            }
        }
        if n != 1 {
            errs.push(format!("{at}: matches {n} of oneOf, not exactly 1"));
        }
    }
    Ok(errs)
}

fn validate_ok(schema: &Value, value: &Value, file: &str) -> Vec<String> {
    validate(schema, value, file, "$").unwrap_or_else(|e| panic!("{e}"))
}

/// Assert that `value` validates against the schema file (it may name a definition: `workspace.json#/$defs/list`).
fn assert_valid(file: &str, value: &Value, what: &str) {
    let errs = validate_ok(&json!({"$ref": file}), value, file.split('#').next().unwrap());
    let first: Vec<String> = errs.into_iter().take(20).collect();
    let shown: String = serde_json::to_string_pretty(value).unwrap().chars().take(3000).collect();
    assert_eq!(first, Vec::<String>::new(), "{what} doesn't fit spec/schemas/{file}:\n{}\n{shown}", first.join("\n"));
}

/// Walk a schema: every subschema uses only known keywords, and every $ref resolves.
fn lint_schema(s: &Value, file: &str, at: &str) -> Vec<String> {
    let o = match s {
        Value::Bool(_) => return vec![],
        Value::Object(o) => o,
        _ => return vec![format!("{file} {at}: not a schema")],
    };
    let mut errs = Vec::new();
    for (k, v) in o {
        if !known(k) {
            errs.push(format!("{file} {at}: keyword '{k}' is outside the validator's subset"));
        }
        if k == "$ref" {
            if let Err(e) = resolve_ref(v.as_str().unwrap_or(""), file) {
                errs.push(format!("{file} {at}: {e}"));
            }
        }
        if ["properties", "patternProperties", "$defs"].contains(&k.as_str()) {
            for (n, sub) in v.as_object().cloned().unwrap_or_default() {
                errs.extend(lint_schema(&sub, file, &format!("{at}/{k}/{n}")));
            }
        }
        if ["items", "additionalProperties"].contains(&k.as_str()) && v.is_object() {
            errs.extend(lint_schema(v, file, &format!("{at}/{k}")));
        }
        if ["prefixItems", "anyOf", "oneOf", "allOf"].contains(&k.as_str()) {
            for (i, sub) in v.as_array().cloned().unwrap_or_default().iter().enumerate() {
                errs.extend(lint_schema(sub, file, &format!("{at}/{k}/{i}")));
            }
        }
        if k == "pattern" {
            if let Err(e) = es::Re::new(v.as_str().unwrap_or("")) {
                errs.push(format!("{file} {at}: bad pattern: {e}"));
            }
        }
    }
    errs
}

// ---- spec/cli.md ----

struct CliSection {
    /// The command as typed: `setup`, `debug capture`, `diff --uncommitted`.
    title: String,
    /// The word after `mascc`: `--help` is asked of it.
    command: String,
    options: Vec<String>,
    other: Vec<String>,
    not_in_help: Vec<String>,
}

fn cli_sections() -> Vec<CliSection> {
    let text = fs::read_to_string(spec_dir().join("cli.md")).expect("spec/cli.md");
    let tick = Regex::new("`([^`]+)`").unwrap();
    let list = |block: &str, label: &str| -> Vec<String> {
        match block.split('\n').find(|l| l.starts_with(&format!("{label}:"))) {
            Some(line) => tick.captures_iter(&line[label.len() + 1..]).map(|c| c[1].to_string()).collect(),
            None => vec![],
        }
    };
    Regex::new(r"(?m)^### ")
        .unwrap()
        .split(&text)
        .skip(1)
        .filter(|b| b.starts_with("mascc "))
        .map(|b| {
            let title = b.split('\n').next().unwrap()["mascc ".len()..].trim().to_string();
            CliSection {
                command: title.split(' ').next().unwrap().to_string(),
                title,
                options: list(b, "Options"),
                other: list(b, "Other names"),
                not_in_help: list(b, "Accepted but not in --help"),
            }
        })
        .collect()
}

/// Every option-like word in a help text: `--name` or `-x`.
fn help_tokens(help: &str) -> BTreeSet<String> {
    let re = es::Re::new(r"(?<![\w-])(--[a-z][a-z0-9-]*|-[a-zA-Z])(?![\w])").unwrap();
    let chars: Vec<char> = help.chars().collect();
    let mut out = BTreeSet::new();
    let mut from = 0;
    while let Some((s, e)) = re.find_at(&chars, from) {
        out.insert(chars[s..e].iter().collect());
        from = if e > s { e } else { s + 1 };
    }
    out
}

fn sorted<I: IntoIterator<Item = String>>(s: I) -> Vec<String> {
    let mut v: Vec<String> = s.into_iter().collect();
    v.sort();
    v
}

fn bare() -> Sandbox {
    Sandbox::with(RepoOptions::new().no_setup().workspaces(&[]))
}

// ---- the tests ----

// TS: 'every schema in spec/schemas is JSON, uses only the validator\'s subset, and its $refs resolve'
#[test]
fn every_schema_in_spec_schemas_is_json_uses_only_the_validators_subset_and_its_refs_resolve() {
    let files: Vec<String> = sorted(
        fs::read_dir(schemas_dir())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|f| f.ends_with(".json")),
    );
    assert!(files.len() >= 5, "schemas: {}", files.join(", "));
    let errs: Vec<String> = files.iter().flat_map(|f| lint_schema(&load_schema(f), f, "#")).collect();
    assert_eq!(errs, Vec::<String>::new());
}

// TS: 'the validator rejects what it should (a self-test)'
#[test]
fn the_validator_rejects_what_it_should_a_self_test() {
    let s = json!({"type": "object", "required": ["a"], "properties": {"a": {"enum": ["x"]}, "b": {"type": "integer", "minimum": 0}}, "additionalProperties": false});
    assert_eq!(validate_ok(&s, &json!({"a": "x", "b": 1}), "self"), Vec::<String>::new());
    assert_eq!(validate_ok(&s, &json!({"a": "y"}), "self").len(), 1);
    assert_eq!(validate_ok(&s, &json!({"a": "x", "b": -1}), "self").len(), 1);
    assert_eq!(validate_ok(&s, &json!({"a": "x", "b": 1.5}), "self").len(), 1);
    assert_eq!(validate_ok(&s, &json!({"a": "x", "c": 1}), "self").len(), 1);
    assert_eq!(validate_ok(&s, &json!({}), "self").len(), 1);
    let err = validate(&json!({"format": "date"}), &json!("x"), "self", "$").expect_err("an unknown keyword fails");
    assert!(Regex::new("outside the validator's subset").unwrap().is_match(&err), "{err}");
    // The regex subset (not in the TS file, which uses JavaScript's own): the schemas' lookaheads and the scan above.
    assert!(es::Re::new("^(?!.*\\.\\.)[^\\s~^:?*\\[\\\\]*$").unwrap().test("feature/x"));
    assert!(!es::Re::new("^(?!.*\\.\\.)[^\\s~^:?*\\[\\\\]*$").unwrap().test("a..b"));
    assert!(!es::Re::new("^(?!!)(?!/$)[^\\\\]*$").unwrap().test("/"));
    assert_eq!(sorted(help_tokens("  --a-b, -x  use --c_d; x-y --e")), vec!["--a-b", "--e", "-x"]);
}

// TS: '`mascc --help` lists exactly the commands of spec/cli.md'
#[test]
fn mascc_help_lists_exactly_the_commands_of_spec_cli_md() {
    let sb = bare();
    let r = sb.mascc(&["--help"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let cmd_re = Regex::new(r"^ {2}([a-z][a-z-]*) {2,}").unwrap();
    let listed: Vec<String> = r.stdout.split('\n').filter_map(|l| cmd_re.captures(l).map(|c| c[1].to_string())).collect();
    assert!(listed.len() > 10, "{}", r.stdout);
    let specified: BTreeSet<String> = cli_sections().into_iter().map(|s| s.command).collect();
    assert_eq!(sorted(listed.into_iter().collect::<BTreeSet<_>>()), sorted(specified));
    let none = sb.mascc(&[] as &[&str], &sb.main);
    assert_eq!(none.code, 1, "mascc with no command: usage, exit 1");
}

// TS: '`mascc <command> --help` names exactly the options of spec/cli.md'
#[test]
fn mascc_command_help_names_exactly_the_options_of_spec_cli_md() {
    let sb = bare();
    let sections = cli_sections();
    assert!(sections.len() > 10);
    let mut problems = Vec::new();
    for s in &sections {
        let r = sb.mascc_with(&[s.command.as_str(), "--help"], &sb.main, Some(""), &[]);
        assert_eq!(r.code, 0, "{} --help: {}", s.command, r.stderr);
        let got = help_tokens(&r.stdout);
        let want: BTreeSet<String> =
            s.options.iter().filter(|o| !s.not_in_help.contains(o)).chain(s.other.iter()).cloned().collect();
        let missing = sorted(want.iter().filter(|o| !got.contains(*o)).cloned());
        let extra = sorted(got.iter().filter(|o| !want.contains(*o)).cloned());
        if !missing.is_empty() || !extra.is_empty() {
            problems.push(format!(
                "{}: in spec/cli.md but not in --help: [{}]; in --help but not in spec/cli.md: [{}]",
                s.title,
                missing.join(" "),
                extra.join(" ")
            ));
        }
        for o in &s.not_in_help {
            if !s.options.contains(o) {
                problems.push(format!("{}: '{o}' is \"accepted but not in --help\" but not on the Options line", s.title));
            }
        }
    }
    assert_eq!(problems, Vec::<String>::new());
}

// TS: 'the default policy (`mascc setup`, `mascc policy init`) validates against spec/schemas/policy.json'
#[test]
fn the_default_policy_mascc_setup_mascc_policy_init_validates_against_spec_schemas_policy_json() {
    let sb = Sandbox::with(RepoOptions::new().setup(&["--agent", "claude-code"]).workspaces(&[]));
    let file = sb.main.join(".mascc/policy.json");
    assert!(file.exists(), "mascc setup writes .mascc/policy.json");
    let read = || -> Value { serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap() };
    assert_valid("policy.json", &read(), "the policy `mascc setup` writes");
    for args in [vec!["policy", "show", "--json"], vec!["policy", "show", "--target", "main", "--json"]] {
        let r = sb.mascc(&args, &sb.main);
        assert_eq!(r.code, 0, "{}", r.stderr);
        assert_valid("policy-effective.json", &serde_json::from_str(&r.stdout).unwrap(), "resolved policy");
    }
    fs::remove_file(&file).unwrap();
    let init = sb.mascc(&argv![cmd::POLICY, "init"], &sb.main);
    assert_eq!(init.code, 0, "{}", init.stderr);
    assert_valid("policy.json", &read(), "the policy `mascc policy init` writes");
    // The schema rejects what the build rejects: an unknown rule, an unknown top-level key, an unknown level.
    for bad in [json!({"version": 1, "rules": {"nope": "error"}}), json!({"version": 1, "nonsense": true}), json!({"version": 1, "rules": {"ww": "loud"}})] {
        assert_ne!(validate_ok(&load_schema("policy.json"), &bad, "policy.json"), Vec::<String>::new(), "schema accepts {}", to_json(&bad));
        fs::write(&file, to_json(&bad)).unwrap();
        assert_eq!(sb.mascc(&argv![cmd::POLICY, "validate"], &sb.main).code, 2, "the build rejects {}", to_json(&bad));
    }
}

const FINDING_IDS: &[&str] = &[
    finding::WW,
    finding::STALE_READ,
    finding::PHANTOM,
    finding::DIRTY_READ,
    finding::OPAQUE,
    finding::WRITE_SKEW,
    finding::READ_VERSION_MISMATCH,
    finding::ISOLATION_VIOLATION,
];

// TS: 'every finding id of the reference source and of names.ts is in spec/findings.md'
#[test]
fn every_finding_id_is_in_spec_findings_md() {
    let doc = fs::read_to_string(spec_dir().join("findings.md")).unwrap();
    let ids: BTreeSet<String> = FINDING_IDS.iter().map(|s| s.to_string()).collect();
    let missing = sorted(ids.into_iter().filter(|id| !doc.contains(&format!("`{id}`"))));
    assert_eq!(missing, Vec::<String>::new());
    let text = to_json(&load_schema("finding.json"));
    let kinds: BTreeSet<String> = Regex::new(r#""kind":\{[^}]*\}"#)
        .unwrap()
        .find(&text)
        .map(|m| Regex::new(r#""[a-z_]+""#).unwrap().find_iter(m.as_str()).map(|s| s.as_str().trim_matches('"').to_string()).collect())
        .unwrap_or_default();
    for id in FINDING_IDS {
        assert!(kinds.contains(*id) || text.contains(&format!("\"{id}\"")), "finding.json doesn't name {id}");
    }
}

fn json_of(sb: &Sandbox, args: &[String], cwd: impl AsRef<std::path::Path>, codes: &[i32]) -> Value {
    let r = sb.mascc(args, cwd);
    assert!(codes.contains(&r.code), "mascc {}: exit {}\n{}", args.join(" "), r.code, r.stderr);
    serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("mascc {}: {e}: {}", args.join(" "), r.stdout))
}

// TS: 'the --json output of check, land, prepare and abort, and check --format sarif, fit their schemas'
#[test]
fn the_json_output_of_check_land_prepare_and_abort_and_check_format_sarif_fit_their_schemas() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b", "c"]));
    let json = |args: Vec<String>, cwd: PathBuf, codes: &[i32]| json_of(&sb, &args, cwd, codes);
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    commit_all(sb.wt("a"), "alice: double");
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    bob.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(sb.wt("b"), "bob: unit");

    // Before anything lands: --live sees bob's uncommitted-to-main change.
    assert_valid("check.json", &json(argv![cmd::CHECK, "--json", "--live"], sb.wt("a"), &[0, 1]), "check --json --live");
    assert_valid("land.json", &json(argv![cmd::LAND, "--json", "--dry-run"], sb.wt("b"), &[0]), "land --json --dry-run");
    let landed = json(argv![cmd::LAND, "--json"], sb.wt("b"), &[0]);
    assert_eq!(landed["results"][0]["result"], "landed");
    assert_valid("land.json", &landed, "land --json (landed)");

    // Alice's work is now behind: findings in check, prepare and land.
    let checked = json(argv![cmd::CHECK, "--json"], sb.wt("a"), &[1]);
    assert!(!checked["transactions"][0]["findings"].as_array().unwrap().is_empty(), "check finds the stale read");
    assert_valid("check.json", &checked, "check --json (findings)");
    assert_valid("check.json", &json(argv![cmd::CHECK, "--format", "json", "--all", "--warn"], sb.wt("a"), &[1]), "check --format json --all --warn");
    assert_valid("sarif.json", &json(argv![cmd::CHECK, "--format", "sarif"], sb.wt("a"), &[1]), "check --format sarif");
    let not_prepared = json(argv![cmd::DONE, "--json"], sb.wt("a"), &[1]);
    assert_eq!(not_prepared["prepared"], false);
    assert_valid("prepare.json", &not_prepared, "prepare --json (blocked)");
    let rejected = json(argv![cmd::LAND, "--json"], sb.wt("a"), &[1]);
    assert_eq!(rejected["results"][0]["result"], "rejected");
    assert!(!rejected["results"][0]["blocking"].as_array().unwrap().is_empty());
    assert_valid("land.json", &rejected, "land --json (rejected)");

    // Work with nothing in its way: prepared, then aborted.
    let carol = ClaudeAgent::new(&sb, "cc-carol", sb.wt("c"));
    carol.read("pkg/shop.py");
    carol.edit("pkg/shop.py", "return \"item\"", "return \"thing\"");
    git(sb.wt("c"), &["merge", "-q", "main"]);
    let prepared = json(argv![cmd::DONE, "--json"], sb.wt("c"), &[0]);
    assert_eq!(prepared["prepared"], true);
    assert_valid("prepare.json", &prepared, "prepare --json (prepared)");
    assert_valid("check.json", &json(argv![cmd::CHECK, "--json"], sb.wt("c"), &[0]), "check --json (prepared work)");
    assert_valid("abort.json", &json(argv![cmd::DROP, "--json"], sb.wt("c"), &[0]), "abort --json");
}

/// An attached workspace (spec/store.md §7.4): the --json output of `workspace attach`, `prepare --task`, `abort --task`
/// and `land --record` fits its schemas.
#[test]
fn the_json_output_of_the_attached_workspace_commands_fits_their_schemas() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&[]));
    let json = |args: Vec<String>, codes: &[i32]| json_of(&sb, &args, &sb.main, codes);
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir = sb.base.join("host");
    fs::create_dir_all(&dir).unwrap();
    for f in git(&sb.main, &["ls-tree", "-r", "--name-only", "main"]).lines() {
        sb.write_file(&dir, f, &format!("{}\n", git(&sb.main, &["show", &format!("main:{f}")])));
    }
    let attach = |task: &str| json(argv!["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", &base, "--task", task, "--json"], &[0]);
    let a = attach("t1");
    assert_valid("workspace.json#/$defs/attach", &a, "workspace attach --json");
    let id = a["id"].as_str().unwrap().to_string();
    let agent = ClaudeAgent::new(&sb, "t1", &dir).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", &id);
    agent.read("pkg/geo.py");
    agent.edit("pkg/shop.py", "return \"item\"", "return \"thing\"");
    assert_valid("workspace.json#/$defs/attach", &attach("t1"), "workspace attach --json (again)");
    let limits = json(argv!["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", &base, "--task", "t1", "--max-per-delivery", "1", "--interruptions-per-hour", "0", "--json"], &[0]);
    assert_valid("workspace.json#/$defs/attach", &limits, "workspace attach --max-per-delivery --interruptions-per-hour --json");
    assert_valid("prepare.json", &json(argv!["prepare", "--task", "t1", "--target", "main", "--json"], &[0]), "prepare --task --json");
    assert_valid("prepare.json", &json(argv!["prepare", "--task", "none", "--target", "main", "--json"], &[0]), "prepare --task --json (no work)");
    let head = git(&sb.main, &["rev-parse", "HEAD"]);
    assert_valid("land-record.json", &json(argv!["land", "--record", &head, "--task", "t1", "--json"], &[0]), "land --record --json");
    attach("t2");
    assert_valid("abort.json", &json(argv!["abort", "--task", "t2", "--json"], &[0]), "abort --task --json (no work)");
    let t3 = attach("t3");
    ClaudeAgent::new(&sb, "t3", &dir).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", t3["id"].as_str().unwrap()).read("pkg/geo.py");
    assert_valid("abort.json", &json(argv!["abort", "--task", "t3", "--json"], &[0]), "abort --task --json");
}

/// A host's data (spec/hooks.md "The answer for a host"): the warnings of the hook's answer under MASCC_ANSWER=full
/// fit warning.json; `status --task --json` and `status --all --json` fit presence.json; `findings --json` fits
/// findings.json.
#[test]
fn the_host_answer_and_presence_fit_their_schemas() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b"]));
    let json = |args: Vec<String>, codes: &[i32]| json_of(&sb, &args, &sb.main, codes);
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a")).env("MASCC_AGENT", "alice").env("MASCC_TASK", "t-alice").env("MASCC_ANSWER", "full");
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b")).env("MASCC_AGENT", "bob");
    alice.read("pkg/geo.py");
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    let mut n = 0;
    for c in [alice.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1), alice.read("pkg/report.py"), alice.read("pkg/geo.py")] {
        for r in std::iter::once(&c.pre).chain(c.post.as_ref()) {
            let a: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{e}: {}", r.stdout));
            for w in a["mascc"]["warnings"].as_array().unwrap() {
                assert_valid("warning.json", w, "a warning of the hook's answer (MASCC_ANSWER=full)");
                n += 1;
            }
        }
    }
    assert!(n > 0, "alice was warned");
    assert_valid("presence.json", &json(argv!["status", "--task", "t-alice", "--json"], &[0]), "status --task --json");
    assert_valid("presence.json", &json(argv!["status", "--task", "nobody", "--json"], &[0]), "status --task --json (no work)");
    assert_valid("presence.json", &json(argv!["status", "--all", "--json"], &[0]), "status --all --json");
    // The findings feed: one work, every work, after a cursor.
    let one = json(argv!["findings", "--task", "t-alice", "--json"], &[0]);
    assert_valid("findings.json", &one, "findings --task --json");
    assert_valid("findings.json", &json(argv!["findings", "--task", "nobody", "--json"], &[0]), "findings --task --json (no work)");
    let all = json(argv!["findings", "--all", "--json"], &[0]);
    assert!(!all["works"].as_array().unwrap().is_empty(), "{all:#}");
    assert_valid("findings.json", &all, "findings --all --json");
    let c = one["cursor"].as_str().unwrap().to_string();
    bob.edit("pkg/geo.py", AREA_SIG.1, AREA_SIG.0);
    alice.read("pkg/report.py");
    assert_valid("findings.json", &json(argv!["findings", "--all", "--since", &c, "--json"], &[0]), "findings --all --since --json");
    assert_valid("findings.json", &json(argv!["findings", "--task", "t-alice", "--since", &c, "--json"], &[0]), "findings --task --since --json");
}

/// An arrival note as a host's data (spec/hooks.md "Arrival notes"): kind `arrival`, with its area, paths and other
/// works, fits warning.json.
#[test]
fn an_arrival_note_fits_the_warning_schema() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b"]));
    sb.unset_env(env::TEST_ARRIVAL);
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a")).env("MASCC_AGENT", "alice");
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b")).env("MASCC_AGENT", "bob").env("MASCC_ANSWER", "full");
    alice.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    let r = bob.read("pkg/report.py");
    let post = r.post.as_ref().expect("a PostToolUse");
    let a: Value = serde_json::from_str(&post.stdout).unwrap_or_else(|e| panic!("{e}: {}", post.stdout));
    let w = a["mascc"]["warnings"].as_array().unwrap().iter().find(|w| w["kind"] == "arrival").cloned().unwrap_or_else(|| panic!("an arrival note: {a:#}"));
    assert_valid("warning.json", &w, "an arrival note (MASCC_ANSWER=full)");
}

/// The generic hook input (spec/hooks.md §12): the events a host sends fit hook-generic-input.json, and what the input
/// schema rejects the hook rejects too (exit 2); every answer fits hook-generic-answer.json, its warnings included.
#[test]
fn the_generic_hook_input_and_answer_fit_their_schemas() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b"]));
    let send = |who: &str, wt: &str, ev: Value| -> process::Run {
        let mut ev = ev;
        ev["session"] = json!(who);
        ev["cwd"] = json!(sb.wt(wt).s());
        assert_valid("hook-generic-input.json", &ev, "a generic event");
        sb.mascc_with(&["hook", "--agent", "generic"], sb.wt(wt), Some(&ev.to_string()), &[(env::HOOK_MARKER, "1"), (env::AGENT, who)])
    };
    let mut answers = vec![];
    let mut run = |who: &str, wt: &str, ev: Value| {
        let r = send(who, wt, ev);
        assert_eq!((r.code, r.stderr.as_str()), (0, ""), "{}", r.stdout);
        answers.push(serde_json::from_str::<Value>(&r.stdout).unwrap_or_else(|e| panic!("{e}: {}", r.stdout)));
    };
    for who in [("alice", "a"), ("bob", "b")] {
        run(who.0, who.1, json!({"event": "start"}));
        run(who.0, who.1, json!({"event": "prompt", "turn": "t1"}));
        for event in ["pre", "post"] {
            run(who.0, who.1, json!({"event": event, "call": "r1", "tool": "read", "name": "view", "paths": ["pkg/geo.py", "pkg/report.py"], "lines": [[1, 3], null]}));
        }
    }
    let geo = sb.wt("b").join("pkg/geo.py");
    run("bob", "b", json!({"event": "pre", "call": "w1", "tool": "write", "paths": ["pkg/geo.py"]}));
    fs::write(&geo, fs::read_to_string(&geo).unwrap().replace(AREA_SIG.0, AREA_SIG.1)).unwrap();
    run("bob", "b", json!({"event": "post", "call": "w1", "tool": "write", "paths": ["pkg/geo.py"], "ok": true}));
    for event in ["pre", "post"] {
        run("alice", "a", json!({"event": event, "call": "x1", "tool": "exec", "command": "cat pkg/geo.py", "output": "…"}));
        run("alice", "a", json!({"event": event, "call": "s1", "tool": "search", "pattern": "area", "paths": ["pkg"], "glob": "*.py", "found": ["pkg/geo.py"]}));
        run("alice", "a", json!({"event": event, "call": "o1", "tool": "other", "name": "web_fetch"}));
    }
    run("alice", "a", json!({"event": "post", "call": "x2", "tool": "exec", "command": "false", "ok": false, "output": "exit 1"}));
    run("alice", "a", json!({"event": "batch", "calls": ["x1", "s1"]}));
    run("alice", "a", json!({"event": "stop"}));
    run("alice", "a", json!({"event": "end", "reason": "exit"}));
    let mut n = 0;
    for a in &answers {
        assert_valid("hook-generic-answer.json", a, "a generic answer");
        n += a["warnings"].as_array().unwrap().len();
    }
    assert!(n > 0, "alice was warned: {answers:#?}");
    // What the input schema rejects, the hook rejects.
    let input = load_schema("hook-generic-input.json");
    for bad in [
        json!({"event": "pre", "tool": "read"}),
        json!({"event": "pre", "tool": "exec"}),
        json!({"event": "post", "tool": "search", "paths": ["pkg"]}),
        json!({"event": "pre"}),
        json!({"event": "pre", "tool": "read", "paths": []}),
        json!({"event": "pre", "tool": "read", "paths": ["a"], "lines": [[0, 1]]}),
        json!({"event": "post", "tool": "other", "ok": "no"}),
        json!({"event": "nap"}),
    ] {
        let mut full = bad.clone();
        full["session"] = json!("x");
        assert!(!validate_ok(&input, &full, "hook-generic-input.json").is_empty(), "the schema takes {full}");
        let r = sb.mascc_with(&["hook", "--agent", "generic"], sb.wt("a"), Some(&full.to_string()), &[(env::HOOK_MARKER, "1")]);
        assert_eq!((r.code, r.stdout.as_str()), (2, ""), "{full}: {}", r.stderr);
    }
}

/// A workspace whose git link is broken: `land --json` and `prepare --json` in it fit
/// workspace-broken.json; the rejected landing of its work, from the main checkout, fits land.json.
#[test]
fn the_json_output_for_a_workspace_whose_git_link_is_broken_fits_its_schemas() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&[]));
    let wt = sb.add_worktree_from("a", "main");
    let alice = ClaudeAgent::new(&sb, "cc-alice", &wt);
    alice.write("notes.md", "a\n");
    commit_all(&wt, "alice: notes");
    fs::remove_dir_all(sb.main.join(".git").join("worktrees").join("wt-a")).unwrap();
    for cmd in [cmd::LAND, cmd::DONE] {
        let r = sb.mascc(&argv![cmd, "--json"], &wt);
        assert_eq!(r.code, 1, "{cmd:?}: {}{}", r.stdout, r.stderr);
        assert_valid("workspace-broken.json", &serde_json::from_str(&r.stdout).unwrap(), &format!("{cmd:?} --json (workspace broken)"));
    }
    let txn = sb.sql("SELECT id FROM txn ORDER BY id DESC LIMIT 1", &[])[0]["id"].as_i64().unwrap().to_string();
    let rejected = json_of(&sb, &argv![cmd::LAND, "--json", "--txn", &txn], sb.main.clone(), &[1]);
    assert_eq!(rejected["results"][0]["workspaceBroken"]["why"], "gitdir_missing", "{rejected}");
    assert_valid("land.json", &rejected, "land --json (workspace broken)");
}

// TS: 'the --json output of the reporting commands fits their schemas'
#[test]
fn the_json_output_of_the_reporting_commands_fits_their_schemas() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b", "c"]));
    let check = |schema: &str, args: Vec<String>, cwd: PathBuf, codes: &[i32]| -> Value {
        let out = json_of(&sb, &args, cwd, codes);
        assert_valid(schema, &out, &format!("mascc {}", args.join(" ")));
        out
    };
    let main = || sb.main.clone();
    check("debug.json#/$defs/toggle", argv![cmd::CAPTURE, "on", "--json"], main(), &[0]);
    let store = check("store-path.json", argv!["store", "path", "--json"], main(), &[0]);
    assert_eq!(store["enabled"], json!(true), "{store}");
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    let carol = CodexAgent::new(&sb, "cx-carol", sb.wt("c"));
    alice.start();
    bob.start();
    carol.start();
    alice.read("pkg/geo.py");
    alice.read("pkg/report.py");
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    alice.edit("pkg/report.py", "return \"area \"", "return \"area: \"");
    alice.grep("area");
    alice.bash("npm test", String::new);
    carol.cat("pkg/geo.py");
    carol.patch("pkg/price.py", "return x + 5", "return x + 6");

    // While the work is open.
    let contention = check("contention.json", argv![cmd::CONTENTION, "--json"], main(), &[0]);
    assert!(!contention.as_array().unwrap().is_empty(), "pkg/geo.py is contended");
    check("contention.json", argv![cmd::CONTENTION, "--json", "--all"], main(), &[0]);
    check("diff.json", argv![cmd::PEEK, "pkg/geo.py", "--json"], sb.wt("c"), &[0]);
    check("diff.json", argv![cmd::PEEK, "area", "--json"], sb.wt("c"), &[0]);
    check("diff.json", argv![cmd::PEEK, "README.md", "--json"], sb.wt("c"), &[0]);

    alice.commit("alice report");
    let landed = json_of(&sb, &argv![cmd::LAND, "--json"], sb.wt("a"), &[0]);
    assert_eq!(landed["results"][0]["result"], "landed");
    alice.end();

    // After a landing.
    check("state.json", argv!["state", "--json"], sb.wt("b"), &[0]);
    check("state.json", argv!["state", "--json", "--work", "a"], main(), &[0]);
    check("state.json#/$defs/list", argv!["state", "--json", "--all"], main(), &[0]);
    check("status.json", argv![cmd::STATUS, "--json"], sb.wt("b"), &[0]);
    check("status.json", argv![cmd::STATUS, "--json", "--verbose"], sb.wt("b"), &[0]);
    let log = check("log.json", argv![cmd::LOG, "--json"], main(), &[0]);
    assert!(log.as_array().unwrap().len() > 5, "the calls are logged");
    check("log.json", argv![cmd::LOG, "--json", "--accesses", "-n", "3"], main(), &[0]);
    check("sessions.json", argv![cmd::SESSIONS, "--json"], main(), &[0]);
    check("metrics.json", argv![cmd::METRICS, "--json"], main(), &[0]);
    check("history.json", argv![cmd::HISTORY, "--json"], main(), &[0]);
    check("history.json", argv![cmd::HISTORY, "--json", "--compare"], main(), &[0]);
    check("history.json", argv![cmd::HISTORY, "--json", "--reads", "read-set"], main(), &[0]);
    check("history.json", argv![cmd::HISTORY, "--json", "--reads", "read-committed", "--granularity", "range"], main(), &[0]);
    check("workspace.json#/$defs/list", argv![cmd::WORKSPACE, "list", "--json"], main(), &[0]);
    check("workspace.json#/$defs/new", argv![cmd::WORKTREE, "new", "d", "--json"], main(), &[0]);
    check("workspace.json#/$defs/prune", argv![cmd::WORKSPACE, "prune", "--dry-run", "--json"], main(), &[0]);
    check("debug.json#/$defs/show", argv![cmd::CAPTURE, "show", "--json", "--limit", "2"], main(), &[0]);
    check("debug.json#/$defs/shapes", argv![cmd::CAPTURE, "shapes", "--json"], main(), &[0]);
    check("test-status.json", argv![cmd::TEST_STATUS, "--json", "npm test"], main(), &[0]);
    check("test-status.json", argv![cmd::TEST_STATUS, "--json", "npm test | tail"], main(), &[1]);
    check("setup-print.json", argv![cmd::SETUP, "--print", "--agent", "claude-code"], main(), &[0]);
    check("setup-print.json", argv![cmd::SETUP, "--print", "--agent", "codex"], main(), &[0]);
    let version = check("version.json", argv!["version", "--json"], main(), &[0]);
    assert_eq!(version["git"]["ok"], json!(true), "{version}");
}

// TS: 'status --json fits its schema in a repository where mascc is not enabled'
#[test]
fn status_json_fits_its_schema_in_a_repository_where_mascc_is_not_enabled() {
    let sb = bare();
    let r = sb.mascc(&argv![cmd::STATUS, "--json"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_valid("status.json", &serde_json::from_str(&r.stdout).unwrap(), "status --json (not enabled)");
}
