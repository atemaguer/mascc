//! Two scripted "agents" in two workspaces of a temporary repository, driven through the SDK with no hooks.
//! The refactorer changes the signature of area(); the reporter has read area() and calls it. The reporter is warned
//! about the change while both are still working, and its landing is rejected once the change has landed.
//!
//! Run it: cargo run -p mascc-stig-sdk --example two_agents

use std::fs;
use std::path::Path;
use std::process::Command;

use mascc_stig_sdk::{open, BeginOptions, LandOptions, LandResult, OpenOptions, ReadObservation, Warnings, WriteObservation};

const GEOMETRY: &str = "def area(width, height):\n    return width * height\n";
const GEOMETRY_V2: &str = "def area(width, height, unit):\n    return f\"{width * height} {unit}\"\n";
const REPORT: &str = "from geometry import area\n\n\ndef summary():\n    return area(2, 3)\n";

/// What the run produced.
pub struct Outcome {
    pub warnings: Warnings,
    pub landed: LandResult,
    pub rejected: LandResult,
}

fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git").args(["-c", "user.name=demo", "-c", "user.email=demo@example.com"]).args(args).current_dir(cwd).output().expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn write(cwd: &Path, file: &str, text: &str) {
    fs::write(cwd.join(file), text).expect("write a file");
}

/// The demo; `say` gets each line it prints.
pub fn two_agents(say: &mut dyn FnMut(String)) -> Result<Outcome, Box<dyn std::error::Error>> {
    // A repository with one commit on main, and one workspace (and branch) per agent.
    let tmp = tempfile::Builder::new().prefix("mascc-two-agents-").tempdir()?;
    let dir = fs::canonicalize(tmp.path())?;
    if std::env::var_os("MASCC_HOME").is_none() {
        std::env::set_var("MASCC_HOME", dir.join("mascc-home")); // keep this demo's state inside the temporary directory
    }
    let repo = dir.join("repo");
    fs::create_dir_all(repo.join("src"))?;
    git(&repo, &["init", "-q", "-b", "main"]);
    write(&repo, "src/geometry.py", GEOMETRY);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "geometry"]);
    let refactorer_dir = dir.join("refactorer");
    let reporter_dir = dir.join("reporter");
    git(&repo, &["worktree", "add", "-q", "-b", "refactorer", refactorer_dir.to_str().unwrap()]);
    git(&repo, &["worktree", "add", "-q", "-b", "reporter", reporter_dir.to_str().unwrap()]);

    let m = open(&repo, OpenOptions::default())?;
    let refactorer = m.begin(BeginOptions::new(&refactorer_dir).agent("refactorer").task("add-units"))?;
    let reporter = m.begin(BeginOptions::new(&reporter_dir).agent("reporter").task("summary"))?;

    // The reporter reads area() and writes code that calls it.
    reporter.observe(ReadObservation { content: Some(GEOMETRY.into()), ..ReadObservation::new("src/geometry.py") })?;
    write(&reporter_dir, "src/report.py", REPORT);
    reporter.observe(WriteObservation { created: true, after: Some(REPORT.into()), ..WriteObservation::new("src/report.py") })?;
    git(&reporter_dir, &["add", "-A"]);
    git(&reporter_dir, &["commit", "-q", "-m", "summary"]);

    // The refactorer changes area()'s signature.
    write(&refactorer_dir, "src/geometry.py", GEOMETRY_V2);
    refactorer.observe(WriteObservation { before: Some(GEOMETRY.into()), after: Some(GEOMETRY_V2.into()), ..WriteObservation::new("src/geometry.py") })?;
    git(&refactorer_dir, &["commit", "-q", "-am", "area: add a unit"]);

    // Before the reporter's next step, the harness asks what invalidates its reads, and shows the warnings to the agent.
    let warnings = reporter.invalidations()?;
    for w in &warnings {
        say(format!(
            "warning for reporter: {} {} {} {} ({}) from {}",
            w.severity,
            w.kind,
            w.path.as_deref().unwrap_or("null"),
            w.symbol.as_deref().unwrap_or(""),
            w.facet.as_deref().unwrap_or(""),
            w.from.agent.as_deref().unwrap_or("null"),
        ));
    }
    say(m.format(&warnings));

    // The refactorer commits first. The reporter's transaction now calls area() with the old signature: its commit is
    // rejected.
    let landed = refactorer.commit(&LandOptions::default())?;
    say(format!("refactorer: {}", landed.result.as_str()));
    let rejected = reporter.commit(&LandOptions::default())?;
    say(format!("reporter: {}: {}", rejected.result.as_str(), rejected.reason.as_deref().unwrap_or("null")));
    for f in &rejected.blocking {
        say(format!("  {} {} {}: {}", f.severity, f.kind, f.path.as_deref().unwrap_or("null"), f.message));
    }
    m.close()?;
    Ok(Outcome { warnings, landed, rejected })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    two_agents(&mut |line| println!("{line}"))?;
    Ok(())
}
