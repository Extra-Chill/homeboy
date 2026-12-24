//! The stored index of one Cook and its attempts.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::schemas;

fn cook_index_schema() -> String {
    schemas::COOK_INDEX.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskCookIndex {
    #[serde(default = "cook_index_schema")]
    pub schema: String,
    pub cook_id: String,
    pub latest_run_id: String,
    /// The latest completed attempt with controller-validated canonical patch
    /// bytes. Unlike `latest_run_id`, empty retries never replace this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_substantive_candidate: Option<AgentTaskCookLatestSubstantiveCandidate>,
    /// Mission-level cancellation is durable authority over later Cook attempt
    /// admission and completion projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellation_fence: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<AgentTaskCookIndexAttempt>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskCookLatestSubstantiveCandidate {
    pub schema: String,
    pub run_id: String,
    pub attempt: u32,
    pub task_id: String,
    pub candidate: crate::agent_task::AgentTaskCandidate,
    pub integrity: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promotion_provenance: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_provenance: Option<Value>,
    pub recorded_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskCookIndexAttempt {
    pub attempt: u32,
    pub run_id: String,
    pub recorded_at: String,
}
