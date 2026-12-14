//! Command-line parsing as node's `util.parseArgs` does it in strict mode: the same
//! acceptance rules and the same error messages, which the help-and-usage error output shows.

use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Bool,
    Str,
}

/// One option: its long name, kind and optional short letter.
#[derive(Clone, Copy, Debug)]
pub struct Opt {
    pub name: &'static str,
    pub kind: Kind,
    pub short: Option<char>,
}

pub const fn flag(name: &'static str) -> Opt {
    Opt { name, kind: Kind::Bool, short: None }
}
pub const fn string(name: &'static str) -> Opt {
    Opt { name, kind: Kind::Str, short: None }
}
pub const fn with_short(o: Opt, c: char) -> Opt {
    Opt { name: o.name, kind: o.kind, short: Some(c) }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Bool(bool),
    Str(String),
}

#[derive(Debug, Default, Clone)]
pub struct Parsed {
    pub values: HashMap<String, Val>,
    pub positionals: Vec<String>,
}

impl Parsed {
    pub fn flag(&self, name: &str) -> bool {
        matches!(self.values.get(name), Some(Val::Bool(true)))
    }
    pub fn str(&self, name: &str) -> Option<&str> {
        match self.values.get(name) {
            Some(Val::Str(s)) => Some(s),
            _ => None,
        }
    }
    pub fn has(&self, name: &str) -> bool {
        self.values.contains_key(name)
    }
}

/// parseArgs({ args, options, allowPositionals, strict: true }).
pub fn parse_args(args: &[String], opts: &[Opt], allow_positionals: bool) -> Result<Parsed, String> {
    let mut out = Parsed::default();
    let by_long = |n: &str| opts.iter().find(|o| o.name == n);
    let by_short = |c: char| opts.iter().find(|o| o.short == Some(c));
    let unknown = |raw: &str| {
        if allow_positionals {
            format!("Unknown option '{raw}'. To specify a positional argument starting with a '-', place it at the end of the command after '--', as in '-- \"{raw}\"")
        } else {
            format!("Unknown option '{raw}'")
        }
    };
    let missing = |o: &Opt| match o.short {
        Some(c) => format!("Option '-{c}, --{} <value>' argument missing", o.name),
        None => format!("Option '--{} <value>' argument missing", o.name),
    };
    let ambiguous = |raw: &str, o: &Opt| {
        let example = if raw.starts_with("--") { format!("'{raw}=-XYZ'") } else { format!("'--{}=-XYZ' or '{raw}-XYZ'", o.name) };
        format!("Option '{raw}' argument is ambiguous.\nDid you forget to specify the option argument for '{raw}'?\nTo specify an option argument starting with a dash use {example}.")
    };
    let positional = |out: &mut Parsed, a: &str| -> Result<(), String> {
        if !allow_positionals {
            return Err(format!("Unexpected argument '{a}'. This command does not take positional arguments"));
        }
        out.positionals.push(a.to_string());
        Ok(())
    };
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        if a == "--" {
            for rest in &args[i..] {
                positional(&mut out, rest)?;
            }
            break;
        }
        if let Some(body) = a.strip_prefix("--") {
            let (name, inline) = match body.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (body, None),
            };
            let raw = format!("--{name}");
            let Some(o) = by_long(name) else { return Err(unknown(&raw)) };
            match o.kind {
                Kind::Bool => {
                    if inline.is_some() {
                        return Err(format!("Option '{raw}' does not take an argument"));
                    }
                    out.values.insert(o.name.into(), Val::Bool(true));
                }
                Kind::Str => {
                    let v = match inline {
                        Some(v) => v,
                        None => {
                            let Some(next) = args.get(i) else { return Err(missing(o)) };
                            if next.len() > 1 && next.starts_with('-') {
                                return Err(ambiguous(&raw, o));
                            }
                            i += 1;
                            next.clone()
                        }
                    };
                    out.values.insert(o.name.into(), Val::Str(v));
                }
            }
            continue;
        }
        if a.len() > 1 && a.starts_with('-') {
            let chars: Vec<char> = a[1..].chars().collect();
            let mut j = 0;
            while j < chars.len() {
                let c = chars[j];
                let raw = format!("-{c}");
                let Some(o) = by_short(c) else { return Err(unknown(&raw)) };
                match o.kind {
                    Kind::Bool => {
                        out.values.insert(o.name.into(), Val::Bool(true));
                        j += 1;
                    }
                    Kind::Str => {
                        let rest: String = chars[j + 1..].iter().collect();
                        let v = if !rest.is_empty() {
                            rest
                        } else {
                            let Some(next) = args.get(i) else { return Err(missing(o)) };
                            if next.len() > 1 && next.starts_with('-') {
                                return Err(ambiguous(&raw, o));
                            }
                            i += 1;
                            next.clone()
                        };
                        out.values.insert(o.name.into(), Val::Str(v));
                        break;
                    }
                }
            }
            continue;
        }
        positional(&mut out, a)?;
    }
    Ok(out)
}

/// What parseCli returns: the parsed values, or the exit code it already printed for (help: 0, error: 1).
pub enum Cli {
    Run(Parsed),
    Exit(i32),
}

/// parseCli (src/format.ts): --help prints the usage (exit 0); bad input prints the error and the usage (exit 1).
pub fn parse_cli(cmd: &str, args: &[String], opts: &[Opt], usage: &str, allow_positionals: bool) -> Cli {
    let mut all = opts.to_vec();
    all.push(with_short(flag("help"), 'h'));
    match parse_args(args, &all, allow_positionals) {
        Err(e) => {
            eprint!("mascc {cmd}: {e}\n\n{usage}");
            Cli::Exit(1)
        }
        Ok(p) if p.flag("help") => {
            print!("{usage}");
            Cli::Exit(0)
        }
        Ok(p) => Cli::Run(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> Vec<Opt> {
        vec![string("since"), flag("json"), with_short(string("n"), 'n'), with_short(flag("f"), 'f'), with_short(flag("help"), 'h')]
    }
    fn p(a: &[&str], pos: bool) -> Result<Parsed, String> {
        parse_args(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &opts(), pos)
    }

    #[test]
    fn errors_as_node() {
        assert_eq!(p(&["--foo"], false).unwrap_err(), "Unknown option '--foo'");
        assert_eq!(
            p(&["--foo"], true).unwrap_err(),
            "Unknown option '--foo'. To specify a positional argument starting with a '-', place it at the end of the command after '--', as in '-- \"--foo\""
        );
        assert_eq!(p(&["pos"], false).unwrap_err(), "Unexpected argument 'pos'. This command does not take positional arguments");
        assert_eq!(p(&["--since"], false).unwrap_err(), "Option '--since <value>' argument missing");
        assert_eq!(p(&["-n"], false).unwrap_err(), "Option '-n, --n <value>' argument missing");
        assert_eq!(p(&["--json=1"], false).unwrap_err(), "Option '--json' does not take an argument");
        assert_eq!(
            p(&["--since", "-5"], false).unwrap_err(),
            "Option '--since' argument is ambiguous.\nDid you forget to specify the option argument for '--since'?\nTo specify an option argument starting with a dash use '--since=-XYZ'."
        );
        assert_eq!(p(&["-fx"], false).unwrap_err(), "Unknown option '-x'");
        assert_eq!(p(&["-f=1"], false).unwrap_err(), "Unknown option '-='");
        assert_eq!(p(&["-"], false).unwrap_err(), "Unexpected argument '-'. This command does not take positional arguments");
    }

    #[test]
    fn values_as_node() {
        let r = p(&["-fh"], false).unwrap();
        assert!(r.flag("f") && r.flag("help"));
        assert_eq!(p(&["-nf"], false).unwrap().str("n"), Some("f"));
        assert_eq!(p(&["-n5"], false).unwrap().str("n"), Some("5"));
        assert_eq!(p(&["--since="], false).unwrap().str("since"), Some(""));
        assert_eq!(p(&["--since=a=b"], false).unwrap().str("since"), Some("a=b"));
        assert_eq!(p(&["--", "--x"], true).unwrap().positionals, vec!["--x"]);
        assert_eq!(p(&["-"], true).unwrap().positionals, vec!["-"]);
        assert_eq!(p(&["--n", "3"], false).unwrap().str("n"), Some("3"));
        // A lone dash is a value, as node's isOptionLikeValue has it (`test-status --response - …`).
        assert_eq!(p(&["--since", "-"], false).unwrap().str("since"), Some("-"));
        assert_eq!(p(&["-n", "-"], false).unwrap().str("n"), Some("-"));
        assert!(p(&["--json", "--json"], false).unwrap().flag("json"));
        assert_eq!(p(&["a", "--json", "b"], true).unwrap().positionals, vec!["a", "b"]);
    }
}
