use std::path::Path;

use homeboy_core::git::{run_git, run_git_trimmed};
use homeboy_core::{Error, Result};

use super::{
    AgentTaskPrFinalizationBackend, AgentTaskPrFinalizationOptions, AgentTaskReverifiedPublication,
    RealAgentTaskPrFinalizationBackend,
};
use crate::agent_task::AgentTaskCandidate;
use crate::agent_task_lifecycle::AgentTaskLifecycleStore;
use crate::agent_task_promotion::AgentTaskPromotionReport;

/// Error detail naming the live target tip that already contains the
/// candidate, read by the Cook's external-resolution owner.
pub(crate) const TARGET_CONTAINS_CANDIDATE_KEY: &str = "target_contains_candidate";

pub(super) fn reverify(
    options: &AgentTaskPrFinalizationOptions,
    promotion: &AgentTaskPromotionReport,
    live_base: &str,
    original_commit: &str,
    lifecycle_store: &AgentTaskLifecycleStore,
) -> Result<AgentTaskReverifiedPublication> {
    let root = Path::new(&options.path);
    let tree = run_git_trimmed(
        root,
        &[
            "merge-tree",
            "--write-tree",
            "--no-messages",
            live_base,
            original_commit,
        ],
    )?;
    let mut candidate = AgentTaskCandidate {
        base_sha: live_base.to_string(),
        candidate_sha: original_commit.to_string(),
        tree_sha: tree,
    };
    let dates =
        RealAgentTaskPrFinalizationBackend.candidate_dates(&options.path, original_commit)?;
    let commit_sha = RealAgentTaskPrFinalizationBackend.publish_tree(
        &options.path,
        &candidate,
        live_base,
        &options.commit_message,
        &dates,
    )?;
    candidate.candidate_sha.clone_from(&commit_sha);
    let changed_files = run_git_trimmed(
        root,
        &[
            "diff",
            "--no-renames",
            "--name-only",
            live_base,
            &commit_sha,
        ],
    )?
    .lines()
    .map(str::to_string)
    .collect::<Vec<_>>();
    if changed_files.is_empty() {
        // The target already holds the candidate: a resolution of the task,
        // not a publication failure. The Cook settles it as superseded with
        // the containing tip as evidence (#20302).
        let candidate_sha = promotion
            .candidate
            .as_ref()
            .map_or(original_commit, |candidate| &candidate.candidate_sha);
        let mut error = Error::invalid_argument(
            "candidate",
            "the current target already contains the Cook changes",
        );
        error.details[TARGET_CONTAINS_CANDIDATE_KEY] = serde_json::json!({
            "base_sha": live_base,
            "candidate_sha": candidate_sha,
        });
        return Err(error);
    }
    let store = lifecycle_store.open_observation_initialized()?;
    let dir = tempfile::tempdir().map_err(|error| Error::internal_io(error.to_string(), None))?;
    let path = dir.path().join("candidate");
    let checkout = path.to_string_lossy();
    run_git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            "--quiet",
            &checkout,
            &commit_sha,
        ],
        "materialize publication candidate",
    )?;
    let verified = crate::agent_task_promotion::verify_publication_candidate(
        promotion,
        &path,
        &candidate,
        &store,
        lifecycle_store,
        &options.run_id,
    );
    let cleanup = run_git(
        root,
        &["worktree", "remove", "--force", &checkout],
        "remove publication verification worktree",
    );
    let verified = verified?;
    cleanup?;
    Ok(AgentTaskReverifiedPublication {
        commit_sha,
        changed_files,
        verified_commands: crate::agent_task_review_dossier::verified_commands_from_promotion(
            &verified,
        ),
        gate_results: verified.gate_results,
    })
}
