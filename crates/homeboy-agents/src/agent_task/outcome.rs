use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::schema::outcome_schema;
use super::schema::workflow_schema;
use super::{
    AgentTaskArtifact, AgentTaskDiagnostic, AgentTaskEvidenceRef, AgentTaskFollowUp,
    AgentTaskProviderReadinessExhaustion, AgentTaskProviderReadinessRouting,
    AgentTaskTypedArtifact,
};

/// Completeness of one provider-reported usage field. `Partial` means some
/// execution events supplied the field and others did not; it must not be
/// rendered as a complete total.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskUsageCompleteness {
    Complete,
    Partial,
    #[default]
    Unknown,
}

/// Provider-neutral usage reported by one executor task. Missing values are
/// deliberately omitted: an unavailable provider counter is not zero.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub input_tokens_status: AgentTaskUsageCompleteness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens_status: AgentTaskUsageCompleteness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default)]
    pub total_tokens_status: AgentTaskUsageCompleteness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default)]
    pub cache_read_tokens_status: AgentTaskUsageCompleteness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default)]
    pub cache_write_tokens_status: AgentTaskUsageCompleteness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default)]
    pub reasoning_tokens_status: AgentTaskUsageCompleteness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub cost_usd_status: AgentTaskUsageCompleteness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub source: String,
}

pub const AGENT_TASK_USAGE_METADATA_KEY: &str = "provider_usage";

/// Homeboy-owned outcome metadata: Homeboy verified that the attempt left its
/// checkout exactly at the attempt base, so the provider changed nothing
/// (#15364). Providers cannot assert it; normalization strips it from provider
/// payloads before Homeboy's own verification runs.
pub const HOMEBOY_EMPTY_ATTEMPT_VERIFIED_KEY: &str = "homeboy_empty_attempt_verified";

pub use homeboy_lab_contract::agent_task_outcome::AgentTaskCandidate;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskOutcome {
    #[serde(default = "outcome_schema")]
    pub schema: String,
    pub task_id: String,
    pub status: AgentTaskOutcomeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_classification: Option<AgentTaskFailureClassification>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<AgentTaskArtifact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub typed_artifacts: Vec<AgentTaskTypedArtifact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<AgentTaskEvidenceRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<AgentTaskDiagnostic>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub outputs: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<AgentTaskWorkflowEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_up: Option<AgentTaskFollowUp>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub metadata: Value,
    /// Provider routes Homeboy skipped as unready before this attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_readiness_routing: Option<AgentTaskProviderReadinessRouting>,
    /// Set when no configured provider route was ready to dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_readiness_exhaustion: Option<AgentTaskProviderReadinessExhaustion>,
    /// Homeboy-harvested candidate commit; providers cannot assert it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<AgentTaskCandidate>,
    /// The candidate a gate-feedback attempt continued from. Homeboy's harvest
    /// records it; providers cannot assert it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_feedback_baseline: Option<AgentTaskCandidate>,
}

impl Default for AgentTaskOutcome {
    /// A defaulted outcome carries the current schema, an empty `task_id`, and
    /// `Failed` status, with every optional/collection field empty. `Failed` is
    /// the deliberate status default: a not-yet-populated outcome must never
    /// read as `Succeeded`. Construct with `..Default::default()` and override
    /// `task_id`/`status` (and whatever else is meaningful) to drop the ~10
    /// lines of `None`/`Vec::new()`/`Value::Null` boilerplate every call site
    /// otherwise repeats.
    fn default() -> Self {
        Self {
            schema: outcome_schema(),
            task_id: String::new(),
            status: AgentTaskOutcomeStatus::Failed,
            summary: None,
            failure_classification: None,
            artifacts: Vec::new(),
            typed_artifacts: Vec::new(),
            evidence_refs: Vec::new(),
            diagnostics: Vec::new(),
            outputs: Value::Null,
            workflow: None,
            follow_up: None,
            metadata: Value::Null,
            provider_readiness_routing: None,
            provider_readiness_exhaustion: None,
            candidate: None,
            gate_feedback_baseline: None,
        }
    }
}

impl AgentTaskOutcome {
    /// The Git harvest error that caused the failed outcome, not an inspection
    /// error appended after an unrelated provider failure.
    pub(crate) fn committed_harvest_git_failure(&self) -> Option<&AgentTaskDiagnostic> {
        if self.status != AgentTaskOutcomeStatus::Failed {
            return None;
        }
        self.diagnostics.iter().rev().find(|diagnostic| {
            diagnostic.class == "agent_task.committed_harvest_git_failed"
                && (self.summary.as_deref() == Some(diagnostic.message.as_str())
                    || (self.summary.is_none()
                        && self.evidence_refs.iter().any(|evidence| {
                            evidence.uri == "homeboy://agent-task/committed-harvest-preflight"
                        })))
        })
    }

    /// Historical Lab dispatches refused these Git labels before producing a candidate.
    pub(crate) fn rejected_lab_git_materialization_label(&self) -> bool {
        self.committed_harvest_git_failure()
            .is_some_and(|diagnostic| {
                diagnostic.data["command"] == "verify Lab snapshot harvest provenance"
                    && matches!(
                    diagnostic.data["stderr"].as_str(),
                    Some("has untrusted workspace materialization mode `controller_bundle`"
                        | "has untrusted workspace materialization mode `runner_origin_fetch`")
                )
            })
    }

    /// The immutable change set recorded by harvest, never inferred from evidence.
    pub fn outcome_candidate(&self) -> Option<&AgentTaskCandidate> {
        self.candidate.as_ref()
    }

    /// Read the normalized provider usage retained in outcome metadata.
    pub fn usage(&self) -> Option<AgentTaskUsage> {
        serde_json::from_value(self.metadata.get(AGENT_TASK_USAGE_METADATA_KEY)?.clone()).ok()
    }

    /// The concrete provider model this outcome recorded, if any.
    ///
    /// This is the single authoritative reader for "what model did this run
    /// actually execute under" — the value lives in `metadata.model` and every
    /// lifecycle reconciliation path (aggregate → task, provider handle
    /// backfill, terminal-record repair) needs it, so every site shares one
    /// definition: present, non-blank after trimming, or `None`
    /// (#9405/#9415/#9423).
    pub fn selected_model(&self) -> Option<&str> {
        self.metadata
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
    }

    /// Whether Homeboy proved this attempt produced no change: its change
    /// artifact was empty and its checkout is unchanged from the attempt base.
    /// Such an attempt has no candidate to verify or promote (#15294).
    pub fn is_verified_unchanged_attempt(&self) -> bool {
        self.metadata.get(HOMEBOY_EMPTY_ATTEMPT_VERIFIED_KEY) == Some(&Value::Bool(true))
    }
}

// These enums now live in the homeboy-lab-contract crate (the lab-contract
// `agent_task_config` policy types reference them). Re-exported here so all
// existing `agent_task::{AgentTaskOutcomeStatus, AgentTaskFailureClassification}`
// call sites across core are unchanged.
pub use homeboy_lab_contract::agent_task_outcome::{
    AgentTaskFailureClassification, AgentTaskOutcomeStatus,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskWorkflowEvidence {
    #[serde(default = "workflow_schema")]
    pub schema: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<AgentTaskWorkflowStepEvidence>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub metadata: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskWorkflowStepEvidence {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub status: AgentTaskWorkflowStepStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub metrics: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_refs: Vec<AgentTaskEvidenceRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<AgentTaskDiagnostic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<AgentTaskWorkflowStepSuggestion>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub metadata: Value,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskWorkflowStepStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Skipped,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskWorkflowStepSuggestion {
    pub kind: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
}
