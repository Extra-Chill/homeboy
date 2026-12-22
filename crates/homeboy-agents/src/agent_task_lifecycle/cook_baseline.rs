use homeboy_lifecycle_contract::RunExecutionState;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// What a Cook established about its baseline before provider work: sealed on
/// the run record and changed only by `AgentTaskAdvance::CookBaseline`. The
/// pinned base itself is `CookWorkspaceBinding::pinned_base`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CookBaseline {
    /// Each repro gate's run against the pinned base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repro_base: Option<crate::agent_task_service::CookReproBaseEvidence>,
    /// Where a prior failed attempt's uncommitted candidate was preserved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_attempt_candidate: Option<PriorAttemptCandidate>,
}

/// A prior attempt's candidate, preserved under a Git ref before its worktree
/// was reset. The ref is the recovery authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorAttemptCandidate {
    pub prior_run_id: String,
    pub prior_run_state: RunExecutionState,
    pub handle: String,
    pub workspace: PathBuf,
    pub base_head: String,
    pub commit: String,
    pub tree: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub changed_paths: Vec<String>,
    pub changed_path_count: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed_paths_truncated: bool,
    pub recovery_command: String,
    pub preserved_by_run_id: String,
    pub preserved_by_cook_id: String,
}
