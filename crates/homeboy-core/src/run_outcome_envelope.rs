use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::artifact_ref::{ArtifactRef, EvidenceRef};

pub const RUN_OUTCOME_ENVELOPE_SCHEMA: &str = "homeboy/run-outcome-envelope/v1";
pub const RUN_OUTCOME_ENVELOPE_FILE: &str = "run-outcome-envelope.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunOutcomeEnvelope {
    #[serde(default = "run_outcome_envelope_schema")]
    pub schema: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_refs: Vec<ArtifactRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<EvidenceRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handoffs: Vec<RunOutcomeHandoffRef>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub result: Value,
}

/// The inspection view of a run outcome: the same envelope with the opaque
/// `result` payload cleared.
///
/// `result` is `#[serde(skip_serializing_if = "Value::is_null")]`, so "the
/// envelope without `result`" is a *value* of `RunOutcomeEnvelope`, not a
/// second type.
pub type RunOutcomeProjection = RunOutcomeEnvelope;

impl RunOutcomeEnvelope {
    pub fn new(status: impl Into<String>) -> Self {
        Self {
            schema: run_outcome_envelope_schema(),
            status: status.into(),
            run_id: None,
            runner_id: None,
            exit_code: None,
            artifact_refs: Vec::new(),
            evidence_refs: Vec::new(),
            handoffs: Vec::new(),
            result: Value::Null,
        }
    }

    pub fn with_run_id(mut self, run_id: Option<String>) -> Self {
        self.run_id = run_id;
        self
    }

    pub fn with_runner_id(mut self, runner_id: Option<String>) -> Self {
        self.runner_id = runner_id;
        self
    }

    pub fn with_exit_code(mut self, exit_code: i32) -> Self {
        self.exit_code = Some(exit_code);
        self
    }

    pub fn with_result(mut self, result: Value) -> Self {
        self.result = result;
        self
    }

    /// Inspection view: everything except the opaque `result` payload, which is
    /// cleared to `Value::Null` so `skip_serializing_if` drops the key.
    pub fn projection(&self) -> RunOutcomeProjection {
        Self {
            result: Value::Null,
            ..self.clone()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunOutcomeHandoffRef {
    pub runner_id: String,
    pub transport: String,
    pub lifecycle_owner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

fn run_outcome_envelope_schema() -> String {
    RUN_OUTCOME_ENVELOPE_SCHEMA.to_string()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn run_outcome_projection_exposes_inspection_fields_without_result_payload() {
        let envelope = RunOutcomeEnvelope::new("succeeded")
            .with_run_id(Some("run-1".to_string()))
            .with_runner_id(Some("runner-1".to_string()))
            .with_exit_code(0)
            .with_result(json!({ "large": "payload" }));
        let value = serde_json::to_value(envelope.projection()).expect("projection json");

        assert_eq!(value["schema"], RUN_OUTCOME_ENVELOPE_SCHEMA);
        assert_eq!(value["run_id"], "run-1");
        assert_eq!(value["runner_id"], "runner-1");
        assert!(value.get("result").is_none());
    }
}
