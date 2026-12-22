use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Bound on a lineage walk and on the successors one record names.
pub(super) const RETRY_LINEAGE_LIMIT: usize = 16;

/// Where a run stands in its retry lineage: the run it retries, what that run
/// left behind, and the successors reserved from this one. Sealed on the run
/// record, set by its submission and changed only by
/// `AgentTaskAdvance::RetryLineage`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RetryLineage {
    /// The run this one retries; `None` for the root of a lineage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<String>,
    /// The first run of the lineage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_root: Option<String>,
    /// The latest successors reserved from this run, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub retries: Vec<String>,
    /// Runner and failure evidence copied from the retried run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<Value>,
    /// The attempt dispatch a Cook retry inherits from its recipe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cook_placement: Option<Value>,
    /// The run whose retry materialized this one from a recipe attempt that
    /// had lost its lifecycle record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe_recovered_from: Option<String>,
}

impl RetryLineage {
    /// Name `run_id` as a successor reserved in the lineage of `root_run_id`.
    pub(super) fn add_successor(&mut self, run_id: &str, root_run_id: &str) {
        if !self.retries.iter().any(|retry| retry == run_id) {
            self.retries.push(run_id.to_string());
            let excess = self.retries.len().saturating_sub(RETRY_LINEAGE_LIMIT);
            self.retries.drain(..excess);
        }
        self.retry_root = Some(root_run_id.to_string());
    }
}
