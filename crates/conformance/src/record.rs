//! Recording a golden trace ([`crate::trace`]): how a bench routes mascc through the recorder
//! shim, and how the events the shim wrote become one trace file and a git bundle.
//!
//! ```text
//! let rec = TraceRecorder::new(run_root, shim_argv());   // before the first mascc call
//! spawn([rec.shim, "hook"], env + rec.env())               // instead of the mascc binary
//! rec.finish(main_worktree, "out/name", "sim seed 1")      // writes out/name.trace.json and out/name.bundle
//! ```
//!
//! The shim itself is `mascc-bench trace shim` (crates/bench): it forwards each invocation to the real mascc
//! (`BENCH_TRACE_TARGET`) and writes one event file into `BENCH_TRACE_DIR`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::trace::{compact_states, git_run, git_run_input, rel, replace_paths, shim_env, Trace, TraceEvent, HOME, ROOT, TRACE_VERSION};

/// The shim's command line: this workspace's `target/release/mascc-bench trace shim`.
pub fn shim_argv() -> Vec<String> {
    vec![crate::checkout().join("target/release/mascc-bench").to_string_lossy().into_owned(), "trace".into(), "shim".into()]
}

/// Quote a word for a POSIX shell.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

pub struct TraceRecorder {
    /// The run's root directory (the repository, its worktrees and MASCC_HOME are under it).
    pub root: PathBuf,
    /// Where the shim writes its event files.
    pub dir: PathBuf,
    /// Epoch ms of the start of the recording.
    pub t0: u128,
    /// The shim's command line (put where the mascc binary was).
    pub shim: Vec<String>,
    /// The mascc command line the shim forwards to (None: the shim's default).
    pub target: Option<Vec<String>>,
}

impl TraceRecorder {
    pub fn new(root: impl Into<PathBuf>, shim: Vec<String>) -> TraceRecorder {
        let dir = tempfile::Builder::new().prefix("mascc-trace-").tempdir().expect("a temp dir").keep();
        let t0 = SystemTime::now().duration_since(UNIX_EPOCH).expect("time").as_millis();
        TraceRecorder { root: root.into(), dir, t0, shim, target: None }
    }

    /// Forward to this mascc command line.
    pub fn target(mut self, target: Vec<String>) -> Self {
        self.target = Some(target);
        self
    }

    /// The shim's environment.
    pub fn env(&self) -> Vec<(String, String)> {
        let mut e = vec![
            (shim_env::DIR.to_string(), self.dir.to_string_lossy().into_owned()),
            (shim_env::ROOT.to_string(), self.root.to_string_lossy().into_owned()),
            (shim_env::T0.to_string(), self.t0.to_string()),
        ];
        if let Some(t) = &self.target {
            e.push((shim_env::TARGET.to_string(), serde_json::to_string(t).expect("JSON")));
        }
        e
    }

    /// A shell prefix setting env() (for hook commands a harness runs through a shell).
    pub fn shell_env(&self) -> String {
        self.env().iter().map(|(k, v)| format!("{k}={}", shell_quote(v))).collect::<Vec<_>>().join(" ")
    }

    /// The shim's command line as shell words.
    pub fn shell_shim(&self) -> String {
        self.shim.iter().map(|w| shell_quote(w)).collect::<Vec<_>>().join(" ")
    }

    /// Hook settings (`mascc setup --print` JSON, after any text before its first `{`) with every mascc command routed
    /// through the shim: `cli` is the mascc binary's path in the commands (quoted as setup quotes it, or bare).
    pub fn wrap_hook_settings(&self, json: &str, cli: &str) -> String {
        let start = json.find('{').unwrap_or(0);
        let mut settings: Value = serde_json::from_str(&json[start..]).expect("hook settings JSON");
        let (quoted, shim) = (shell_quote(cli), self.shell_shim());
        if let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) {
            for groups in hooks.values_mut() {
                for g in groups.as_array_mut().into_iter().flatten() {
                    for h in g.get_mut("hooks").and_then(Value::as_array_mut).into_iter().flatten() {
                        if let Some(c) = h.get("command").and_then(Value::as_str) {
                            let routed = if c.contains(&quoted) { c.replace(&quoted, &shim) } else { c.replace(cli, &shim) };
                            let wrapped = format!("{} {routed}", self.shell_env());
                            h["command"] = Value::String(wrapped);
                        }
                    }
                }
            }
        }
        serde_json::to_string_pretty(&settings).expect("JSON")
    }

    /// The recorded events, in time order, with paths made relative.
    pub fn events(&self) -> Vec<TraceEvent> {
        let dir = self.dir.join("events");
        let mut files: Vec<PathBuf> = fs::read_dir(&dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        files.sort();
        let home = std::env::var("HOME").unwrap_or_default();
        files
            .iter()
            .enumerate()
            .map(|(seq, f)| {
                let mut text = fs::read_to_string(f).expect("an event file");
                text = replace_paths(&text, &self.root, ROOT);
                if !home.is_empty() && !home.starts_with(self.root.to_string_lossy().as_ref()) {
                    text = replace_paths(&text, Path::new(&home), HOME);
                }
                let mut e: TraceEvent = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", f.display()));
                e.seq = seq;
                e
            })
            .collect()
    }

    /// Write `<out>.trace.json` and `<out>.bundle`: the events, and the repository with every recorded commit and
    /// snapshot reachable (refs/trace/*). `main` is the main worktree. The event files are removed (on drop).
    pub fn finish(self, main: &Path, out: &str, source: &str) -> Result<Trace, String> {
        let events = self.events();
        let mut oids: Vec<String> = Vec::new();
        let mut seen = BTreeSet::new();
        for e in &events {
            for s in [&e.before, &e.after].into_iter().flatten() {
                let ws = s.worktrees.iter().flat_map(|w| [w.pin.clone(), w.head.clone()]).flatten();
                for oid in s.refs.values().cloned().chain(ws) {
                    if seen.insert(oid.clone()) {
                        oids.push(oid);
                    }
                }
            }
        }
        let updates: String = oids.iter().enumerate().map(|(i, oid)| format!("update refs/trace/{i} {oid}\n")).collect();
        let u = git_run_input(main, &["update-ref", "--stdin"], &[], Some(&updates));
        if u.code != 0 {
            return Err(format!("git update-ref: {}", u.err));
        }
        let out_path = std::env::current_dir().map_err(|e| e.to_string())?.join(out);
        if let Some(p) = out_path.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let bundle = PathBuf::from(format!("{}.bundle", out_path.display()));
        let b = git_run(main, &["bundle", "create", "-q", &bundle.to_string_lossy(), "--all"], &[]);
        if b.code != 0 {
            return Err(format!("git bundle create: {}", b.err));
        }
        let name = out_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let trace = Trace {
            version: TRACE_VERSION,
            name,
            source: source.to_string(),
            main: rel(&self.root, main),
            bundle: bundle.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            events,
        };
        // One event per line: compact, and a diff between two recordings shows which events changed.
        let head = serde_json::to_string(&Trace { events: Vec::new(), ..trace.clone() }).expect("JSON");
        let head = head.strip_suffix("[]}").unwrap_or(&head);
        let lines: Vec<String> = compact_states(&trace.events).iter().map(|e| serde_json::to_string(e).expect("JSON")).collect();
        fs::write(format!("{}.trace.json", out_path.display()), format!("{head}[\n{}\n]}}\n", lines.join(",\n"))).map_err(|e| e.to_string())?;
        Ok(trace)
    }

    /// Drop the recording (a run that is not kept). Also done when the recorder is dropped (a test that panicked).
    pub fn discard(self) {}
}

impl Drop for TraceRecorder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
