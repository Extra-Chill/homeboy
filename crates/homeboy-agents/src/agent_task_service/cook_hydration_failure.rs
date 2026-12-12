//! The recorded dependency install that stopped a Cook (#20634).
//!
//! A `dependency_hydration_failed` Cook stopped on a deterministic install
//! (for example `composer install` in a nested package) before the agent ran.
//! Replaying its recorded recipe repeats the same install, so recovery has no
//! step to perform. [`recorded_dependency_hydration_failure`] is the one reader
//! of that recorded failure; the recovery planner turns it into
//! [`super::CookRecoveryStep::DependencyHydrationFailed`] with the operator's
//! real options: reproduce the install where it ran, or start a fresh Cook
//! that skips dependency hydration.

use homeboy_core::error::posix_quote_arg;
use serde_json::Value;

use crate::agent_task_lifecycle::AgentTaskRunRecord;

/// The failing install step a `dependency_hydration_failed` record names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DependencyHydrationFailure {
    /// The setup stage that ran the install (`promotion.gate_setup`,
    /// `lab_workspace_dependency_hydration`).
    stage: String,
    /// The dependency provider (component) whose install failed.
    provider: Option<String>,
    /// The directory holding the provider's manifest.
    manifest_root: Option<String>,
    /// The directory the install ran in.
    cwd: Option<String>,
    /// The install argv.
    command: Vec<String>,
}

/// Read the install step a recorded `dependency_hydration_failed`
/// pre-execution failure names, if the record holds one.
pub(crate) fn recorded_dependency_hydration_failure(
    record: &AgentTaskRunRecord,
) -> Option<DependencyHydrationFailure> {
    let failure = &record.metadata["pre_execution_failure"];
    (failure["error_code"].as_str()
        == Some(homeboy_core::ErrorCode::DependencyHydrationFailed.as_str()))
    .then(|| DependencyHydrationFailure::from_details(&failure["details"]))
}

impl DependencyHydrationFailure {
    fn from_details(details: &Value) -> Self {
        let text = |key: &str| {
            details[key]
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let manifest_root = text("package_root").or_else(|| text("workspace"));
        Self {
            stage: text("step_id")
                .or_else(|| text("field"))
                .or_else(|| text("pre_execution_phase"))
                .unwrap_or_else(|| "dependency_hydration".to_string()),
            provider: text("provider_id"),
            cwd: text("cwd").or_else(|| manifest_root.clone()),
            manifest_root,
            command: details["command"]
                .as_array()
                .map(|argv| {
                    argv.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// Why recovery cannot replay the Cook, naming the step and where it ran.
    pub(crate) fn reason(&self) -> String {
        let mut reason = format!("Dependency install `{}` failed", self.stage);
        if let Some(provider) = &self.provider {
            reason.push_str(&format!(" for component `{provider}`"));
        }
        if let Some(root) = &self.manifest_root {
            reason.push_str(&format!(" (manifest in `{root}`"));
            match &self.cwd {
                Some(cwd) if cwd != root => reason.push_str(&format!(", cwd `{cwd}`)")),
                _ => reason.push(')'),
            }
        } else if let Some(cwd) = &self.cwd {
            reason.push_str(&format!(" (cwd `{cwd}`)"));
        }
        reason.push_str(
            "; replaying this Cook repeats the same install. Reproduce it where it ran, or start a fresh Cook with `--skip-deps-hydration` when the verify gates install dependencies themselves.",
        );
        reason
    }

    /// `cd <cwd> && <argv>`, when the record names both.
    pub(crate) fn reproduce_command(&self) -> Option<String> {
        let cwd = self.cwd.as_deref()?;
        (!self.command.is_empty()).then(|| {
            format!(
                "cd {} && {}",
                posix_quote_arg(cwd),
                homeboy_core::redaction::redact_argv(&self.command)
                    .iter()
                    .map(|arg| posix_quote_arg(arg))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        })
    }
}

/// A fresh Cook with the same arguments that skips dependency hydration. The
/// recorded recipe pins its hydration policy, so retrying it cannot skip the
/// install.
pub(crate) fn skip_hydration_rerun_command() -> String {
    "homeboy --skip-deps-hydration agent-task cook <ORIGINAL-COOK-ARGS>".to_string()
}
