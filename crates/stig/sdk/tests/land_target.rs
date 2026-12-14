//! The landing through the workspace contract's target (its land, mascc_stig_core::workspace). A test kind, registered in
//! the registry, lands like `git-worktree` but with targets made for the test: one where another landing wins the
//! compare-and-swap, and one whose swap meets a git lock that never clears. The landing must answer as it does with
//! the local target: validate and build again on the new tip (or, with an expected tip, a conflict), and a clear
//! rejection that names the lock.

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{git, set_kind, write, Repo};
use mascc_stig_check::land::{land, LandOptions, LandResult};
use mascc_stig_check::{Error, RepoContext};
use mascc_stig_core::workspace::{Content, Swap, SyncOutcome, Target, Workspace, WorkspaceKind};
use mascc_stig_git::git_worktree::target::LocalTarget;
use mascc_stig_sdk::{open, BeginOptions, OpenOptions, WriteObservation};
use mascc_stig_store::{SqliteStore, Store, StoreOptions};

/// Makes a test kind's target (the coordinator's clone, the target's name).
type MakeTarget = Box<dyn Fn(&Path, &str) -> Box<dyn Target> + Send + Sync>;

/// A kind that is `git-worktree` in everything but its target, which `target` makes.
struct TestKind {
    name: &'static str,
    target: MakeTarget,
}

fn git_kind() -> Arc<dyn WorkspaceKind> {
    mascc_stig_git::kinds::local()
}

impl WorkspaceKind for TestKind {
    fn name(&self) -> &str {
        self.name
    }
    fn resolve(&self, _: &str) -> Option<Workspace> {
        None
    }
    fn content(&self, ws: &Workspace) -> Option<Box<dyn Content>> {
        git_kind().content(ws)
    }
    fn sync(&self, ws: &Workspace, tip: &str, target: &str, deadline: i64, hold: mascc_stig_core::workspace::Hold) -> SyncOutcome {
        git_kind().sync(ws, tip, target, deadline, hold)
    }
    fn busy(&self, ws: &Workspace) -> Option<String> {
        git_kind().busy(ws)
    }
    fn target(&self, repo: &Path, name: &str) -> Box<dyn Target> {
        (self.target)(repo, name)
    }
    fn exists(&self, ws: &Workspace) -> bool {
        git_kind().exists(ws)
    }
}

/// The local target, except that the first `wins` swaps lose to another landing: just before the swap, another
/// commit is fast-forwarded onto the target in its checkout, as another `mascc land` would.
struct AnotherWins {
    local: LocalTarget,
    main: PathBuf,
    wins: usize,
    swaps: Arc<AtomicUsize>,
}

impl Target for AnotherWins {
    fn name(&self) -> &str {
        self.local.name()
    }
    fn tip(&self) -> Option<String> {
        self.local.tip()
    }
    fn swap(&self, expected: &str, new: &str) -> Swap {
        let n = self.swaps.fetch_add(1, Ordering::SeqCst) + 1;
        if n <= self.wins {
            write(&self.main, &format!("other-{n}.txt"), "another landing\n");
            git(&self.main, &["add", "-A"]);
            git(&self.main, &["commit", "-q", "-m", &format!("another landing {n}")]);
        }
        self.local.swap(expected, new)
    }
}

/// The local target, waiting at most 0.2 s for a lock, with the index.lock of the checkout that has the target held
/// by "another git process" for the whole swap.
struct LockNeverClears {
    local: LocalTarget,
    main: PathBuf,
}

impl Target for LockNeverClears {
    fn name(&self) -> &str {
        self.local.name()
    }
    fn tip(&self) -> Option<String> {
        self.local.tip()
    }
    fn swap(&self, expected: &str, new: &str) -> Swap {
        let lock = self.main.join(".git/index.lock");
        std::fs::write(&lock, "").unwrap();
        let out = self.local.swap(expected, new);
        std::fs::remove_file(&lock).unwrap();
        out
    }
}

/// A repository with one transaction in workspace a, which has committed one new file: ready to land on main.
struct Ready {
    r: Repo,
    _m: mascc_stig_sdk::Mascc,
    ctx: RepoContext,
    db: SqliteStore,
    workspace: String,
}

fn ready() -> Ready {
    let r = Repo::new(&[], &["a"]);
    let m = open(&r.main, OpenOptions::default()).unwrap();
    let t = m.begin(BeginOptions::new(r.wt("a")).agent("alice")).unwrap();
    let feature = "def feature():\n    return 1\n";
    write(r.wt("a"), "src/feature.py", feature);
    t.observe(WriteObservation { created: true, after: Some(feature.into()), ..WriteObservation::new("src/feature.py") }).unwrap();
    git(r.wt("a"), &["add", "-A"]);
    git(r.wt("a"), &["commit", "-q", "-m", "feature"]);
    let ctx = r.ctx();
    let db = SqliteStore::open(&ctx.db_path, StoreOptions::default()).unwrap();
    let workspace = t.workspace_id().to_string();
    Ready { r, _m: m, ctx, db, workspace }
}

impl Ready {
    /// Make a's workspace one of the kind `name`, registered with targets from `target`.
    fn kind(&self, name: &'static str, target: impl Fn(&Path, &str) -> Box<dyn Target> + Send + Sync + 'static) {
        mascc_stig_core::workspace::register(Arc::new(TestKind { name, target: Box::new(target) }));
        set_kind(&self.r, &self.workspace, name);
    }

    fn land(&self, opts: &LandOptions) -> mascc_stig_check::Result<LandResult> {
        let txn = self.db.list_txns(Some("open"), Some(&self.workspace)).unwrap().pop().expect("an open transaction");
        let policy = mascc_stig_check::check::landing_policy(&self.ctx, txn.locator(), "main").unwrap();
        land(&self.db, &self.ctx, &txn, &policy, opts)
    }

    fn main_tip(&self) -> String {
        git(&self.r.main, &["rev-parse", "main"])
    }

    fn status(&self) -> String {
        self.db.list_txns(None, Some(&self.workspace)).unwrap().pop().unwrap().status
    }

    fn landings(&self) -> i64 {
        self.db.one::<i64>("SELECT count(*) FROM commit_rec WHERE ?1 = ?1", [1]).unwrap().unwrap()
    }

    /// A kind whose target loses the first `wins` swaps to another landing; its count of swaps.
    fn another_wins(&self, name: &'static str, wins: usize) -> Arc<AtomicUsize> {
        let swaps = Arc::new(AtomicUsize::new(0));
        let (main, n) = (self.r.main.clone(), swaps.clone());
        self.kind(name, move |repo, t| Box::new(AnotherWins { local: LocalTarget::new(repo, t), main: main.clone(), wins, swaps: n.clone() }));
        swaps
    }
}

fn opts() -> LandOptions {
    LandOptions { target: "main".into(), max_attempts: 3, ..Default::default() }
}

#[test]
fn when_another_landing_wins_the_swap_the_landing_validates_and_builds_again_on_the_new_tip() {
    let x = ready();
    let before = x.main_tip();
    let swaps = x.another_wins("test-another-wins-once", 1);
    let r = x.land(&opts()).unwrap();
    assert_eq!(r.result, "landed", "{:?}", r.reason);
    assert_eq!(r.attempts, 2);
    assert_eq!(swaps.load(Ordering::SeqCst), 2);
    // Validated first against the tip before, then against the other landing's tip, which the candidate is built on.
    let other = git(&x.r.main, &["rev-parse", "main~1"]);
    assert_eq!(r.validated_at, vec![before, other.clone()]);
    assert_eq!(r.target_tip.as_deref(), Some(other.as_str()));
    assert_eq!(x.main_tip(), r.candidate.clone().unwrap());
    assert!(x.r.main.join("src/feature.py").exists() && x.r.main.join("other-1.txt").exists());
    assert_eq!(x.status(), "committed");
}

#[test]
fn when_another_landing_wins_every_time_the_landing_gives_up_after_its_attempts() {
    let x = ready();
    let swaps = x.another_wins("test-another-wins-always", usize::MAX);
    let r = x.land(&opts()).unwrap();
    assert_eq!(r.result, "rejected");
    assert_eq!(r.reason.as_deref(), Some("main kept moving: gave up after 3 attempts"));
    assert_eq!(swaps.load(Ordering::SeqCst), 3);
    assert_eq!(x.status(), "open");
}

#[test]
fn a_commit_with_an_expected_tip_that_another_landing_wins_is_a_conflict_with_the_new_tip() {
    let x = ready();
    let before = x.main_tip();
    let swaps = x.another_wins("test-another-wins-expected", 1);
    let e = x.land(&LandOptions { expect_tip: Some(before.clone()), ..opts() }).unwrap_err();
    let now = x.main_tip();
    assert_ne!(now, before);
    match e {
        Error::Conflict { target: name, tip } => assert_eq!((name.as_str(), tip.as_deref()), ("main", Some(now.as_str()))),
        e => panic!("expected a conflict, got {e}"),
    }
    // Nothing landed and nothing was recorded; there was no second attempt.
    assert_eq!(swaps.load(Ordering::SeqCst), 1);
    assert_eq!(x.status(), "open");
    assert_eq!(x.landings(), 0);
    assert!(!x.r.main.join("src/feature.py").exists());
}

#[test]
fn a_lock_that_never_clears_rejects_the_landing_naming_the_lock_and_a_later_landing_lands() {
    let x = ready();
    let before = x.main_tip();
    let main = x.r.main.clone();
    x.kind("test-lock-never-clears", move |repo, t| Box::new(LockNeverClears { local: LocalTarget::new(repo, t).waiting(Duration::from_millis(200)), main: main.clone() }));
    let r = x.land(&opts()).unwrap();
    assert_eq!(r.result, "rejected");
    let main = x.r.main.display();
    assert_eq!(
        r.reason.as_deref(),
        Some(format!("could not advance main in {main}: another git process holds {main}/.git/index.lock (still held after 0.2 s; when it is gone, land again)").as_str())
    );
    assert_eq!(r.attempts, 1, "a held lock is not another landing: no second attempt");
    assert_eq!(x.main_tip(), before);
    assert_eq!(x.status(), "open");
    // The lock gone, the same work lands (its workspace a git worktree again: the plain local target).
    set_kind(&x.r, &x.workspace, mascc_stig_core::workspace::GIT_WORKTREE);
    assert_eq!(x.land(&opts()).unwrap().result, "landed");
}
