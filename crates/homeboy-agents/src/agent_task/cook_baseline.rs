use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

/// The immutable baselines a Cook dispatch bound to this task.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CookTaskBaseline {
    /// The adopted candidate this dispatch starts from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_candidate: Option<InitialCandidateBaseline>,
    /// Evidence of the controller-verified baseline checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<VerifiedCookBaseline>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InitialCandidateBaseline {
    /// The durable workspace holding the candidate, never the baseline checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_root: Option<PathBuf>,
    pub commit: String,
    pub tree: String,
}

/// Evidence derived from the controller's process-local baseline capability.
/// It also crosses the Lab boundary as `source_provenance` and does not
/// authorize a remote workspace or snapshot by itself.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VerifiedCookBaseline {
    pub source_run_id: String,
    pub source_task_id: String,
    pub bound_task_id: String,
    pub baseline_commit: String,
    pub baseline_tree: String,
    #[serde(default)]
    pub parent_snapshot_identity: Option<Value>,
    pub preexisting_candidate: bool,
    #[serde(default)]
    pub baseline_admission: Option<Value>,
}
