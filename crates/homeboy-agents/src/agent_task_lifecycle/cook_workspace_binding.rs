use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub(crate) fn reject_retired_run_workspace_evidence(
    record: &super::AgentTaskRunRecord,
    run_id: &str,
) -> homeboy_core::Result<()> {
    reject_retired_workspace_evidence(
        record.metadata(),
        run_id,
        &[
            "cook_workspace_identity",
            "cook_workspace_identity_predecessor",
            "cook_workspace_base",
            "cook_workspace_base_snapshot",
            "cook_attempt_workspace_identity",
            "cook_continuation_workspace",
            "caller_workspace",
            "logical_workspace_branch",
            "superseded_by_run_id",
            "superseded_by_active_cook",
            "superseded_candidate",
            "cook_repro_base",
            "cook_prior_attempt_candidate_preservation",
        ],
    )?;
    // Finished runs may still hold the metadata keys that typed fields
    // replaced. A key without its typed value is one that could not be read.
    let submission = record.submission();
    // Admission wrote a null component for a repository that has none.
    let names_no_component = record
        .metadata()
        .pointer("/cook_repository_identity/component_id")
        .is_some_and(serde_json::Value::is_null);
    let unread = [
        (
            "cook_repository_identity",
            names_no_component || submission.is_some_and(|bound| bound.repository.is_some()),
        ),
        (
            "fanout",
            submission.is_some_and(|bound| bound.fanout.is_some()),
        ),
        (
            "control_plane_submission",
            submission.is_some_and(|bound| bound.control_plane.is_some()),
        ),
    ]
    .into_iter()
    .filter_map(|(key, bound)| (!bound).then_some(key))
    .collect::<Vec<_>>();
    reject_retired_workspace_evidence(record.metadata(), run_id, &unread)?;
    // Delivery was converted as a whole, so a run without the typed field
    // still holding one of these has a value that could not be read.
    if !record.has_cook_delivery() {
        reject_retired_workspace_evidence(
            record.metadata(),
            run_id,
            &[
                "cook_delivery",
                "partial_delivery",
                "publication_identity",
                "recovery_review_form",
            ],
        )?;
    }
    // So does candidate acceptance.
    if !record.has_candidate_acceptance() {
        reject_retired_workspace_evidence(
            record.metadata(),
            run_id,
            &[
                "candidate_adoption_replacements",
                "candidate_preserved",
                "cook_dispatch_acceptance_receipts",
            ],
        )?;
    }
    // So does terminal evidence.
    if !record.has_terminal_evidence() {
        reject_retired_workspace_evidence(
            record.metadata(),
            run_id,
            &[
                "interrupted_owner",
                "terminal_phase",
                "terminal_failure_classification",
                "stop_reason",
                "artifact_projection",
                "recovered_controller_disconnect",
                "pre_execution_recovery",
                "cancelled_stale_running",
                "detached_cook_handoff_cancellation",
            ],
        )?;
    }
    // So does the provider execution.
    if !record.has_provider_execution() {
        reject_retired_workspace_evidence(
            record.metadata(),
            run_id,
            &[
                "provider_state",
                "runner_queue",
                "active_provider",
                "runner_job_last_seen_at",
                "local_provider_ownership",
                "runner_execution_context",
                "runner_execution_runtime",
                "provider_rotation",
                "provider_run_ids",
            ],
        )?;
    }
    // So does the materialization.
    if !record.has_materialization() {
        reject_retired_workspace_evidence(
            record.metadata(),
            run_id,
            &[
                "source_checkout",
                "materialization_execution_ids",
                "materialization_owner",
                "materialization_resume",
            ],
        )?;
    }
    // So does what the controller recorded.
    if !record.has_controller_record() {
        reject_retired_workspace_evidence(
            record.metadata(),
            run_id,
            &[
                "cook_controller_failure",
                "runner_result_projection",
                "lab_staging_controller_job_id",
                "lab_staging_controller_runner_id",
                "remote_command",
                "recovered_by",
                "client_context",
                "control_plane_references",
            ],
        )?;
    }
    // So does the Cook progress.
    if !record.has_cook_progress() {
        reject_retired_workspace_evidence(
            record.metadata(),
            run_id,
            &[
                "cook_progress",
                "worktree_provision",
                "cook_operation_claims",
                "fresh_attempt_workspace_reset",
            ],
        )?;
    }
    // So does the ledger of provider executions.
    if !record.has_provider_execution_ledger() {
        reject_retired_workspace_evidence(record.metadata(), run_id, &["provider_executions"])?;
    }
    Ok(())
}

/// Refuse a run served by a runner too old for the typed fields. Its record
/// would read as one without provider executions, failure or client.
pub fn reject_run_from_older_runner(
    run: &serde_json::Value,
    run_id: &str,
) -> homeboy_core::Result<()> {
    let unread = [
        ("provider_executions", "provider_executions"),
        ("cook_controller_failure", "controller_record"),
        ("client_context", "controller_record"),
    ]
    .into_iter()
    .filter(|(_, field)| run.get(*field).is_none_or(serde_json::Value::is_null))
    .map(|(key, _)| key)
    .collect::<Vec<_>>();
    reject_retired_workspace_evidence(&run["metadata"], run_id, &unread)
}

pub(crate) fn reject_retired_plan_workspace_evidence(
    plan: &crate::agent_task_schedule::AgentTaskPlan,
    run_id: &str,
) -> homeboy_core::Result<()> {
    reject_retired_workspace_evidence(
        &plan.metadata,
        run_id,
        &["cook_workspace_base", "cook_prepared_base_sha"],
    )?;
    plan.tasks.iter().try_for_each(|task| {
        reject_retired_workspace_evidence(
            &task.metadata,
            run_id,
            &["cook_initial_candidate_baseline", "verified_cook_baseline"],
        )
    })
}

/// Refuse an attempt written with the retired layout, naming the finished
/// candidate `recover` gates and publishes without reading any retired value.
pub(crate) fn reject_retired_attempt_evidence(
    store: &super::AgentTaskLifecycleStore,
    record: Option<&super::AgentTaskRunRecord>,
    plan: Option<&crate::agent_task_schedule::AgentTaskPlan>,
    run_id: &str,
) -> homeboy_core::Result<()> {
    let checked = record
        .map_or(Ok(()), |record| {
            reject_retired_run_workspace_evidence(record, run_id)
        })
        .and_then(|()| {
            plan.map_or(Ok(()), |plan| {
                reject_retired_plan_workspace_evidence(plan, run_id)
            })
        });
    checked.map_err(|mut error| {
        if let Some(candidate) = finished_attempt_candidate(store, run_id) {
            let command = format!(
                "homeboy agent-task recover {}",
                homeboy_core::error::posix_quote_arg(run_id)
            );
            error.message = format!(
                "{}. Its finished candidate `{}` is preserved; gate and publish it with `{command}`",
                error.message, candidate.candidate_sha
            );
            error.details["candidate_sha"] = candidate.candidate_sha.into();
            error.details["next_command"] = command.into();
        }
        error
    })
}

/// The immutable candidate a terminal attempt finished with, when its outcome
/// is one promotion accepts.
pub(crate) fn finished_attempt_candidate(
    store: &super::AgentTaskLifecycleStore,
    run_id: &str,
) -> Option<crate::agent_task::AgentTaskCandidate> {
    use crate::agent_task::AgentTaskOutcomeStatus::{CandidateRecoverable, Succeeded};
    let (task_id, _) = super::substantive_candidate_in_store(run_id, Some(store))?;
    store
        .read_aggregate(run_id)
        .ok()?
        .outcomes
        .into_iter()
        .find(|outcome| {
            outcome.task_id == task_id && matches!(outcome.status, Succeeded | CandidateRecoverable)
        })?
        .candidate
}

/// Outcome metadata and promotion provenance written before the gate-feedback
/// baseline became a typed field on both.
pub(crate) fn reject_retired_gate_feedback_evidence(
    evidence: &serde_json::Value,
    run_id: &str,
) -> homeboy_core::Result<()> {
    reject_retired_workspace_evidence(evidence, run_id, &["gate_feedback_baseline"])
}

/// Reject the old layout without interpreting or transferring any old value.
fn reject_retired_workspace_evidence(
    annotations: &serde_json::Value,
    run_id: &str,
    retired: &[&str],
) -> homeboy_core::Result<()> {
    let found = annotations
        .as_object()
        .and_then(|object| retired.iter().find(|key| object.contains_key(**key)));
    if let Some(key) = found {
        let id = homeboy_core::error::posix_quote_arg(run_id);
        return Err(homeboy_core::Error::validation_invalid_argument(
            "cook_workspace_binding",
            format!("Run carries retired evidence `{key}`; refusing to guess its binding"),
            Some(run_id.to_owned()),
            Some(vec![format!("homeboy agent-task recover {id}")]),
        ));
    }
    Ok(())
}

/// Controller-owned workspace facts. Request metadata still carries workspace
/// instructions and attestations across the scheduler and Lab wire boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookWorkspaceBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_base: Option<CookWorkspaceBase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_snapshot: Option<CookWorkspaceBaseSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_workspace: Option<CallerWorkspace>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub caller_checkout_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by_active_cook: Option<ActiveCookWorkspaceOwner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_candidate: Option<SupersededCandidate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerWorkspace {
    pub repository: String,
    pub working_directory: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveCookWorkspaceOwner {
    pub cook_id: String,
    pub worktree: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupersededCandidate {
    pub superseded_run_id: String,
    pub preserved_ref: String,
    pub stash_oid: String,
    pub workspace: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookWorkspaceBase {
    pub base: String,
    pub sha: String,
    pub provenance: String,
    pub remote_freshness: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookWorkspaceBaseSnapshot {
    pub base: String,
    pub resolved_base: String,
    pub destination_head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_only_commits: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_only_commits: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivery_repair: bool,
}

impl CookWorkspaceBaseSnapshot {
    pub(crate) fn request_evidence(&self) -> serde_json::Value {
        let mut evidence = serde_json::json!(self);
        evidence["schema"] = "homeboy/cook-workspace-base-snapshot/v1".into();
        evidence["mode"] = "isolated_attempt_snapshot".into();
        evidence
    }
}
