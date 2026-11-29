use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Campaign metadata with typed outcome signals and lossless runner-specific JSON.
/// Only the original metadata is serialized; signals are derived on ingestion.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(from = "Value")]
pub struct FuzzCampaignMetadata {
    raw: Value,
    outcome: FuzzCampaignMetadataOutcome,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FuzzCampaignMetadataOutcome {
    pub reports_success: bool,
    pub reports_failure: bool,
    pub non_proof_status: Option<FuzzNonProofStatus>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuzzNonProofStatus {
    Skipped,
    Unsupported,
    NotExecuted,
}

impl FuzzNonProofStatus {
    fn from_runner_status(status: &str) -> Option<Self> {
        let status = status.trim();
        [
            ("skipped", Self::Skipped),
            ("skip", Self::Skipped),
            ("unsupported", Self::Unsupported),
            ("not_executed", Self::NotExecuted),
            ("not-executed", Self::NotExecuted),
        ]
        .into_iter()
        .find_map(|(label, value)| status.eq_ignore_ascii_case(label).then_some(value))
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skipped => "skipped",
            Self::Unsupported => "unsupported",
            Self::NotExecuted => "not_executed",
        }
    }
}

impl FuzzCampaignMetadata {
    pub fn as_json(&self) -> &Value {
        &self.raw
    }

    pub fn outcome(&self) -> FuzzCampaignMetadataOutcome {
        self.outcome
    }

    pub(crate) fn is_null(&self) -> bool {
        self.raw.is_null()
    }

    /// Keep the projection in sync after payload bounding rewrites the JSON.
    pub(crate) fn update_json<T>(&mut self, update: impl FnOnce(&mut Value) -> T) -> T {
        let result = update(&mut self.raw);
        self.outcome = FuzzCampaignMetadataOutcome::from_json(&self.raw);
        result
    }
}

impl From<Value> for FuzzCampaignMetadata {
    fn from(raw: Value) -> Self {
        let outcome = FuzzCampaignMetadataOutcome::from_json(&raw);
        Self { raw, outcome }
    }
}

impl Serialize for FuzzCampaignMetadata {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.raw.serialize(serializer)
    }
}

impl FuzzCampaignMetadataOutcome {
    fn from_json(value: &Value) -> Self {
        let status = value.get("status").and_then(Value::as_str);
        let success = value.get("success").and_then(Value::as_bool);
        let case_failed = value.get("case_counts").is_some_and(|counts| {
            ["failed", "errored"]
                .into_iter()
                .any(|key| counts.get(key).and_then(Value::as_u64).unwrap_or_default() > 0)
        });
        let mut outcome = Self {
            reports_success: success == Some(true)
                || matches!(status, Some("pass" | "passed" | "success")),
            reports_failure: success == Some(false)
                || matches!(status, Some("failed" | "errored" | "error"))
                || case_failed,
            non_proof_status: None,
        };
        outcome.scan_nested_signals(value);
        outcome
    }

    // Older runners can put non-proof statuses and failure counters anywhere
    // in metadata. Preserve the first non-proof status in depth-first order,
    // checking each object's own status before visiting its children.
    fn scan_nested_signals(&mut self, value: &Value) {
        if self.reports_failure && self.non_proof_status.is_some() {
            return;
        }
        match value {
            Value::Object(object) => {
                if self.non_proof_status.is_none() {
                    self.non_proof_status = object
                        .get("status")
                        .and_then(Value::as_str)
                        .and_then(FuzzNonProofStatus::from_runner_status);
                }
                for (key, child) in object {
                    if !self.reports_failure
                        && (key == "failure_count" || key.ends_with("_failure_count"))
                    {
                        self.reports_failure = positive_count(child);
                    }
                    self.scan_nested_signals(child);
                }
            }
            Value::Array(values) => {
                for child in values {
                    self.scan_nested_signals(child);
                }
            }
            _ => {}
        }
    }
}

fn positive_count(value: &Value) -> bool {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|value| value.parse::<f64>().ok()))
        .is_some_and(|count| count > 0.0)
}
