//! A clone joined to a coordinator on another machine (`mascc workspace join`; spec/grpc.md "Workspaces on other
//! machines"). Its `[mascc]` config section names the coordinator by its address (`server`) instead of a checkout on
//! this machine (`coordinator`); the token and the CA the clone's processes use are kept next to it, in its git
//! directory (`mascc-token`, mode 0600, and `mascc-ca.pem`), unless `MASCC_TOKEN` and `MASCC_CA` say otherwise.
//!
//! Nothing here touches the network: the forwarding process (mascc-stig-hooks `remote`) and the SDK's client do.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_stig_core::workspace::Workspace;

use crate::git::git;
use crate::gitinfo::find_repo;

use super::config_of;

/// The token file of a joined clone, in its git directory.
pub const TOKEN_FILE: &str = "mascc-token";
/// The CA file of a joined clone, in its git directory.
pub const CA_FILE: &str = "mascc-ca.pem";

/// A clone of this machine joined to a coordinator on another machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joined {
    /// Its workspace (machine: the clone's, from its config; locator: its root here).
    pub workspace: Workspace,
    pub root: PathBuf,
    pub git_dir: PathBuf,
    /// The coordinator's address (`<host>:<port>`).
    pub server: String,
    /// The branch its work lands on.
    pub target: Option<String>,
}

impl Joined {
    /// The token its processes send: `MASCC_TOKEN`, else the one kept at join.
    pub fn token(&self) -> Option<String> {
        std::env::var("MASCC_TOKEN")
            .ok()
            .or_else(|| fs::read_to_string(self.git_dir.join(TOKEN_FILE)).ok())
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
    }

    /// The CA file its processes trust the coordinator's certificate by: `MASCC_CA`, else the one kept at join.
    pub fn ca(&self) -> Option<PathBuf> {
        if let Some(p) = std::env::var("MASCC_CA").ok().filter(|p| !p.trim().is_empty()) {
            return Some(PathBuf::from(p));
        }
        let p = self.git_dir.join(CA_FILE);
        p.exists().then_some(p)
    }

    /// The coordinator's address its processes use: `MASCC_SERVER`, else the one kept at join.
    pub fn server(&self) -> String {
        std::env::var("MASCC_SERVER").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| self.server.clone())
    }
}

/// The joined clone that contains `dir`, if it is one: no git process, a read of its config.
pub fn joined_at(dir: &Path) -> Option<Joined> {
    let repo = find_repo(dir)?;
    let cfg = config_of(&repo)?;
    let server = cfg.server.clone()?;
    if cfg.coordinator.as_deref().is_some_and(|c| find_repo(c).is_some()) {
        return None; // the coordinator is on this machine after all
    }
    let root = repo.workspace_root.clone();
    Some(Joined {
        workspace: Workspace { id: cfg.workspace, repository: cfg.repository, kind: cfg.kind, machine: cfg.machine, locator: root.to_string_lossy().into_owned() },
        root,
        git_dir: repo.git_dir.clone(),
        server,
        target: cfg.target,
    })
}

/// What [`write`] records in a clone.
#[derive(Debug, Clone)]
pub struct JoinConfig<'a> {
    pub workspace: &'a str,
    pub clone_id: &'a str,
    pub repository: &'a str,
    pub machine: &'a str,
    pub target: &'a str,
    pub server: &'a str,
    pub token: Option<&'a str>,
    pub ca_pem: Option<&'a [u8]>,
    /// Its kind, as the coordinator registered it (`clone`, or `sandbox` through a gateway).
    pub kind: &'a str,
}

/// Write a joined clone's `[mascc]` section, its token file (0600) and its CA file.
pub fn write(root: &Path, c: &JoinConfig<'_>) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let repo = find_repo(root).ok_or_else(|| format!("{} is not a git checkout", root.display()))?;
    let at = root.to_string_lossy();
    for (k, v) in [
        ("mascc.workspace", c.workspace),
        ("mascc.cloneid", c.clone_id),
        ("mascc.repository", c.repository),
        ("mascc.machine", c.machine),
        ("mascc.target", c.target),
        ("mascc.server", c.server),
        ("mascc.kind", c.kind),
    ] {
        git(at.as_ref(), &["config", k, v]).map_err(|e| e.to_string())?;
    }
    let _ = crate::git::git_maybe(at.as_ref(), &["config", "--unset", "mascc.coordinator"]);
    if let Some(t) = c.token {
        let p = repo.git_dir.join(TOKEN_FILE);
        let mut f = fs::OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        std::io::Write::write_all(&mut f, format!("{t}\n").as_bytes()).map_err(|e| e.to_string())?;
    }
    if let Some(pem) = c.ca_pem {
        let p = repo.git_dir.join(CA_FILE);
        fs::write(&p, pem).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    Ok(())
}

/// A new clone id (16 hex digits).
pub fn new_clone_id(seed: &Path) -> String {
    let s = format!("{}\n{}\n{}\n{:?}", seed.display(), std::process::id(), mascc_stig_core::clock::wall_ms(), std::time::Instant::now());
    mascc_stig_core::home::sha1_hex(s.as_bytes())[..16].to_string()
}
