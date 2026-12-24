//! What a Cook's controller last reported about its work on a run.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The run's sealed progress record. Once a run has it, it stays, empty or
/// not, so progress a resumed Cook cleared cannot be taken for progress an
/// older process dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RecordedCookProgress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<CookProgress>,
}

/// The controller phase a Cook is in and how long it has been there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookProgress {
    pub phase: String,
    /// Absent until the attempt reports its first phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_owner: Option<String>,
    /// The last sample a probe took of the work, for display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_observed_at: Option<String>,
}

impl CookProgress {
    pub(crate) fn at_phase(phase: &str) -> Self {
        Self {
            phase: phase.to_string(),
            updated_at: super::now_timestamp(),
            ..Self::default()
        }
    }

    /// The progress that follows `previous` when the Cook reports `phase`.
    pub(crate) fn next(
        previous: Option<&Self>,
        phase: &str,
        attempt: u32,
        detail: Option<&str>,
        activity: Option<Value>,
    ) -> Self {
        let now = super::now_timestamp();
        let phase_started_at = previous
            .filter(|previous| previous.phase == phase)
            .and_then(|previous| previous.phase_started_at.clone())
            .unwrap_or_else(|| now.clone());
        let elapsed_ms = chrono::DateTime::parse_from_rfc3339(&now)
            .ok()
            .zip(chrono::DateTime::parse_from_rfc3339(&phase_started_at).ok())
            .map(|(now, started)| now.signed_duration_since(started).num_milliseconds().max(0))
            .unwrap_or_default() as u64;
        // A probe that could not read the worktree or the process table says
        // nothing about the provider. Carry the last real sample forward with
        // its own observation time so a reader can see both what was last seen
        // and how stale it is.
        let (activity, activity_observed_at) = match activity {
            Some(activity) => (Some(activity), Some(now.clone())),
            None => previous
                .filter(|previous| previous.activity.is_some())
                .map(|previous| {
                    (
                        previous.activity.clone(),
                        previous.activity_observed_at.clone(),
                    )
                })
                .unwrap_or_default(),
        };
        Self {
            phase: phase.to_string(),
            attempt: Some(attempt),
            detail: detail.map(str::to_string),
            updated_at: now,
            phase_started_at: Some(phase_started_at),
            elapsed_ms: Some(elapsed_ms),
            wait_owner: Some(wait_owner(phase).to_string()),
            activity,
            activity_observed_at,
        }
    }

    /// The local admission wait of a Cook queued behind host pressure.
    pub fn local_dispatch_wait(&self) -> Option<&Value> {
        (self.phase == "queued_local_pressure")
            .then(|| self.activity.as_ref()?.get("local_dispatch_wait"))
            .flatten()
    }
}

fn wait_owner(phase: &str) -> &'static str {
    match phase {
        phase if phase.starts_with("worktree") => "worktree_provider",
        phase if phase.starts_with("runtime_promotion") => "runtime_promotion",
        phase if phase.starts_with("queue") || phase == "queued" => "cook_queue",
        "provider_start" | "retry" => "provider_execution",
        phase if phase.contains("readiness") || phase == "provider_ready" => "provider_readiness",
        phase if phase.starts_with("provider") => "provider_execution",
        phase if phase.starts_with("gate") || phase == "promotion" => "gate_or_promotion",
        _ => "cook_controller",
    }
}
