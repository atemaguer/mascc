//! The commands' git operations, from mascc-stig-git.

use crate::context::RepoContext;

pub use mascc_stig_git::git::{commits_between, rev_parse};

/// The integration branch for a transaction on `branch` (src/target.ts integrationTarget).
pub fn integration_target(ctx: &RepoContext, recorded: Option<&str>, configured: Option<&str>, branch: Option<&str>) -> Option<String> {
    mascc_stig_git::target::integration_target(&ctx.repo, &mascc_stig_git::target::TargetHints { explicit: None, recorded, configured, setup: None, branch })
}
