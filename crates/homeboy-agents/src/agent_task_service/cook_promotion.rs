//! Agent-task cook promotion & finalization.
//!
//! Extracted from `cook.rs`: promotion-source resolution
//! (`promotion_source_in_store`/`source_worktree_path`), the durable
//! promote-or-load boundary (`promote_attempt`/`promote_or_load_attempt_in_store`/
//! `persisted_promotion_for_attempt`), PR finalization
//! (`publish_cook_candidate`), the
//! `cook_report` builder, and small spec helpers. These sit downstream of a
//! terminal provider result and publish controller-owned state; grouping them
//! keeps the promote → finalize boundary in one place.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use homeboy_core::cook_status::{CookDisposition, CookStatus, GateVerdict};
use homeboy_core::engine::canonical_json::canonical_json_bytes;
use homeboy_core::error::posix_quote_arg;
use homeboy_engine_primitives::content_hash;
use homeboy_engine_primitives::shell::quote_args;

use super::candidate_proof::ReplacementGateProofKind;
use crate::agent_task_finalization::{
    finalize_pr_with_checkpoint, preflight_pr_with_backend, AgentTaskPrEvidence,
    AgentTaskPrFinalizationBackend, AgentTaskPrFinalizationOptions, AgentTaskPrRuntimeGuardrails,
    AgentTaskPrSourceRelationship, AgentTaskPrVerification,
};
use crate::agent_task_lifecycle;
use crate::agent_task_lifecycle::run_owner::live_run_owner_pid;
use crate::agent_task_lifecycle::{AgentTaskAdvance, RunOwnerRole::ReplacementGate, SealedWrite};
use crate::agent_task_promotion::{
    candidate_fingerprint, promote_with_checkpoint_in_observation_store,
    resume_promoted_patch_in_observation_store,
    resume_promoted_patch_replacement_gates_in_observation_store, AgentTaskPromotionCandidate,
    AgentTaskPromotionReport, AgentTaskPromotionRequest, AgentTaskPromotionStatus,
};
use crate::agent_task_review_dossier::{
    gate_evidence_excerpt, resolve_review_profile, AgentTaskReviewAiAssistance,
    AgentTaskReviewCookRun, AgentTaskReviewDossier, AgentTaskReviewEvidence,
    AgentTaskReviewOverride,
};
use crate::agent_task_scheduler::AgentTaskAggregate;
use homeboy_core::{Error, Result};

use super::cook::{
    canonical_candidate_finalization, canonical_cook_candidate, canonical_cook_candidate_in_store,
    cook_finalization_is_pr_receipt, AgentTaskCookAttemptReport, AgentTaskCookReport, CookRequest,
};
use super::cook_delivery_artifacts::*;
use super::AgentTaskRunResult;

pub fn source_worktree_path(cwd: Option<String>, workspace: Option<String>) -> Option<PathBuf> {
    cwd.or_else(|| {
        workspace.and_then(|workspace| {
            let path = PathBuf::from(&workspace);
            path.exists().then_some(workspace)
        })
    })
    .map(PathBuf::from)
}

/// Locate the admitted package for dependency-tool discovery and validate
/// its containment when adopting a candidate. It is not a gate command cwd.
pub(crate) fn component_dependency_workspace(options: &CookRequest) -> Result<Option<PathBuf>> {
    let Some(source) = options.workspace.source_worktree_path.as_ref() else {
        return Ok(None);
    };
    let Some(component_cwd) = options
        .identity
        .initial_plan
        .metadata
        .pointer("/gate_workspace/component_cwd")
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    let source = source.canonicalize().map_err(|error| {
        Error::validation_invalid_argument(
            "component_cwd",
            format!("canonicalize Cook source workspace: {error}"),
            Some(source.display().to_string()),
            None,
        )
    })?;
    let component =
        homeboy_core::resolve_contained_local_path(&source, component_cwd, "component_cwd")
            .map_err(|error| {
                Error::validation_invalid_argument(
                    "promotion_provider.patch",
                    error.to_string(),
                    Some(component_cwd.to_string()),
                    None,
                )
            })?;
    let component = component.canonicalize().map_err(|error| {
        Error::validation_invalid_argument(
            "component_cwd",
            format!("canonicalize Cook component workspace: {error}"),
            Some(component.display().to_string()),
            None,
        )
    })?;
    if !component.starts_with(&source) {
        return Err(Error::validation_invalid_argument(
            "component_cwd",
            "canonical Cook component workspace escapes its source workspace",
            Some(component.display().to_string()),
            None,
        ));
    }
    Ok(Some(component))
}

pub(crate) fn promotion_source_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<String> {
    match lifecycle_store.aggregate_source(run_id) {
        Ok(raw) => Ok(raw),
        Err(aggregate_error) => {
            let record = lifecycle_store.read_record(run_id)?;
            recover_executor_outcome_source(lifecycle_store, &record, &aggregate_error)
        }
    }
}

/// Replayable dry-run command for a recoverable Cook, or a structured reason
/// that promotion cannot be reconstructed. Does not write aggregate state.
pub fn promotion_replay_guidance(requested_id: &str) -> Value {
    let lifecycle_store = match agent_task_lifecycle::AgentTaskLifecycleStore::from_environment() {
        Ok(store) => store,
        Err(error) => return promotion_replay_unavailable(requested_id, requested_id, &error),
    };
    let resolved = match agent_task_lifecycle::resolve_cook_reader_run_id_in_store(
        &lifecycle_store,
        requested_id,
    ) {
        Ok(run_id) => run_id,
        Err(error) => return promotion_replay_unavailable(requested_id, requested_id, &error),
    };
    let record = lifecycle_store.read_record_bounded(&resolved).ok();
    let candidate = record
        .as_ref()
        .map(preserved_candidate_evidence)
        .unwrap_or(Value::Null);
    let gates = record
        .as_ref()
        .map(preserved_gate_evidence)
        .unwrap_or(Value::Null);
    if let Some(record) = record.as_ref() {
        if lifecycle_store.aggregate_source(&record.run_id).is_ok()
            || executor_outcome_available(&lifecycle_store, record)
        {
            let command = replay_promotion_command(requested_id, &resolved, record);
            return json!({
                "available": command.is_some(),
                "requested_id": requested_id,
                "run_id": resolved,
                "command": command,
                "candidate": candidate,
                "gates": gates,
                "reason": if command.is_some() {
                    "replayable promotion dry-run"
                } else {
                    "promotion source is replayable but the cook recipe has no destination or base"
                },
            });
        }
    }
    let aggregate_error = lifecycle_store
        .aggregate_source(&resolved)
        .err()
        .unwrap_or_else(|| {
            Error::validation_invalid_argument(
                "run_id",
                "agent-task run has no aggregate artifact yet",
                Some(resolved.clone()),
                None,
            )
        });
    let recovery_error = record.as_ref().map_or_else(
        || {
            Error::validation_invalid_argument(
                "run_id",
                "the lifecycle record has no persisted executor outcome evidence",
                Some(resolved.clone()),
                None,
            )
        },
        |record| {
            missing_promotion_source_error(
                &record.run_id,
                &aggregate_error,
                "the lifecycle record has no persisted executor outcome evidence",
            )
        },
    );
    let error = record.as_ref().map_or_else(
        || recovery_error.clone(),
        |record| {
            promotion_reconstruction_error(
                &lifecycle_store,
                requested_id,
                record,
                &aggregate_error,
                &recovery_error,
            )
        },
    );
    let mut guidance = promotion_replay_unavailable(requested_id, &resolved, &error);
    if candidate != Value::Null {
        guidance["candidate"] = candidate;
    }
    if gates != Value::Null {
        guidance["gates"] = gates;
    }
    guidance
}

fn promotion_replay_unavailable(requested_id: &str, run_id: &str, error: &Error) -> Value {
    json!({
        "available": false,
        "requested_id": requested_id,
        "run_id": error.details.get("run_id").and_then(Value::as_str).unwrap_or(run_id),
        "reason": error.message,
        "aggregate_key": error.details.get("aggregate_key").cloned().unwrap_or(Value::Null),
        "transports": error.details.get("transports").cloned().unwrap_or(Value::Null),
        "candidate": error.details.get("candidate").cloned().unwrap_or(Value::Null),
        "gates": error.details.get("gates").cloned().unwrap_or(Value::Null),
        "remediation": error.details.get("remediation").cloned().unwrap_or(Value::Null),
    })
}

fn replay_promotion_command(
    requested_id: &str,
    resolved: &str,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<String> {
    let cook_id = record.cook_id().unwrap_or(requested_id);
    let recipe = super::load_recipe(cook_id).ok().or_else(|| {
        super::load_recipe_for_attempt(resolved, None)
            .ok()
            .flatten()
    })?;
    let to_worktree = recipe.finalization.get("to_worktree")?.as_str()?;
    let base = recipe.finalization.get("base")?.as_str()?;
    let mut command = vec![
        "homeboy".to_string(),
        "agent-task".to_string(),
        "promote".to_string(),
        resolved.to_string(),
        "--to-worktree".to_string(),
        to_worktree.to_string(),
        "--base".to_string(),
        base.to_string(),
        "--gates-from-cook-recipe".to_string(),
        "--dry-run".to_string(),
    ];
    // The dry-run replays the exact persisted promotion's selectors.
    let promotion = recorded_promotion_report(record.cook_delivery())
        .ok()
        .flatten();
    let promotion = promotion.as_ref();
    if let Some(task_id) = promotion
        .and_then(|promotion| promotion.pointer("/source/task_id"))
        .and_then(Value::as_str)
    {
        command.extend(["--task-id".to_string(), task_id.to_string()]);
    }
    Some(quote_args(&command))
}

fn executor_outcome_available(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> bool {
    let referenced_outcome_available = record.latest_executor_evidence().is_some_and(|evidence| {
        evidence
            .outcome_ref
            .uri
            .strip_prefix("file://")
            .is_some_and(|path| Path::new(path).is_file())
    });
    if referenced_outcome_available {
        return true;
    }
    record.tasks.iter().any(|task| {
        crate::agent_task_executor_evidence::executor_result_evidence_path(
            &lifecycle_store.artifact_root(),
            &record.run_id,
            &task.task_id,
        )
        .is_file()
    })
}

fn promotion_reconstruction_error(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    requested_id: &str,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    aggregate_error: &Error,
    recovery_error: &Error,
) -> Error {
    let transports = aggregate_transport_report(lifecycle_store, &record.run_id);
    let missing = transports
        .iter()
        .filter(|transport| transport.get("available") != Some(&Value::Bool(true)))
        .filter_map(|transport| transport.get("transport").and_then(Value::as_str))
        .collect::<Vec<_>>();
    let message = if missing.is_empty() {
        format!(
            "promotion source is unavailable: aggregate key `agent_task_aggregate` could not be reconstructed ({})",
            recovery_error.message
        )
    } else {
        format!(
            "promotion source is unavailable: missing aggregate key `agent_task_aggregate` on transport {}",
            missing.join(", ")
        )
    };
    Error::new(
        homeboy_core::ErrorCode::ValidationInvalidArgument,
        message,
        json!({
            "requested_id": requested_id,
            "run_id": record.run_id,
            "aggregate_key": "agent_task_aggregate",
            "transports": transports,
            "candidate": preserved_candidate_evidence(record),
            "gates": preserved_gate_evidence(record),
            "cause": recovery_error.message,
            "cause_details": recovery_error.details,
            "aggregate_error": aggregate_error.to_string(),
            "remediation": "retain or restore the run's aggregate key agent_task_aggregate, or the referenced executor-result evidence, before promotion",
        }),
    )
}

fn aggregate_transport_report(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Vec<Value> {
    let mirror_error = lifecycle_store
        .read_aggregate(run_id)
        .err()
        .map(|error| error.message);
    vec![json!({
            "transport": "observation_mirror",
            "key": "agent_task_aggregate",
            "available": mirror_error.is_none(),
            "detail": mirror_error,
    })]
}

fn preserved_candidate_evidence(record: &agent_task_lifecycle::AgentTaskRunRecord) -> Value {
    let promotion = recorded_promotion_report(record.cook_delivery())
        .ok()
        .flatten();
    let promotion = promotion.as_ref();
    json!({
        "status": promotion.and_then(|promotion| promotion.get("status")),
        "task_id": promotion.and_then(|promotion| {
            promotion
                .pointer("/source/task_id")
                .or_else(|| promotion.get("task_id"))
        }),
        "candidate": promotion.and_then(|promotion| promotion.get("candidate")),
        "fingerprint": promotion.and_then(|promotion| promotion.pointer("/provenance/candidate")),
    })
}

fn preserved_gate_evidence(record: &agent_task_lifecycle::AgentTaskRunRecord) -> Value {
    recorded_promotion_report(record.cook_delivery())
        .ok()
        .flatten()
        .and_then(|mut promotion| promotion.get_mut("deterministic_gates").map(Value::take))
        .unwrap_or(Value::Null)
}

fn recover_executor_outcome_source(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    aggregate_error: &Error,
) -> Result<String> {
    let (task_id, path) = match record.latest_executor_evidence().and_then(|evidence| {
        evidence
            .outcome_ref
            .uri
            .strip_prefix("file://")
            .map(PathBuf::from)
            .filter(|path| path.is_file())
            .map(|path| (evidence.task_id.as_str(), path))
    }) {
        Some((task_id, path)) => (task_id, path),
        None => {
            let candidates = record
                .tasks
                .iter()
                .map(|task| {
                    (
                        task.task_id.as_str(),
                        crate::agent_task_executor_evidence::executor_result_evidence_path(
                            &lifecycle_store.artifact_root(),
                            &record.run_id,
                            &task.task_id,
                        ),
                    )
                })
                .filter(|(_, path)| path.is_file())
                .collect::<Vec<_>>();
            match candidates.as_slice() {
                [(task_id, path)] => (*task_id, path.clone()),
                [] => {
                    let reason = if record
                        .latest_executor_evidence()
                        .is_some_and(|evidence| !evidence.outcome_ref.uri.starts_with("file://"))
                    {
                        "the executor outcome evidence is not a local file reference"
                    } else {
                        "the lifecycle record has no persisted executor outcome evidence"
                    };
                    return Err(missing_promotion_source_error(
                        &record.run_id,
                        aggregate_error,
                        reason,
                    ));
                }
                _ => {
                    return Err(missing_promotion_source_error(
                        &record.run_id,
                        aggregate_error,
                        "multiple persisted executor outcomes exist; select a task-specific promotion source",
                    ));
                }
            }
        }
    };
    let canonical_path = path.canonicalize().map_err(|error| {
        missing_promotion_source_error(
            &record.run_id,
            aggregate_error,
            &format!("the executor outcome evidence cannot be read: {error}"),
        )
    })?;
    let canonical_artifact_root =
        lifecycle_store
            .artifact_root()
            .canonicalize()
            .map_err(|error| {
                missing_promotion_source_error(
                    &record.run_id,
                    aggregate_error,
                    &format!("the artifact root cannot be resolved: {error}"),
                )
            })?;
    if !canonical_path.starts_with(&canonical_artifact_root) {
        return Err(missing_promotion_source_error(
            &record.run_id,
            aggregate_error,
            "the executor outcome evidence is outside the configured artifact root",
        ));
    }

    let source = fs::read_to_string(&canonical_path).map_err(|error| {
        missing_promotion_source_error(
            &record.run_id,
            aggregate_error,
            &format!("the executor outcome evidence cannot be read: {error}"),
        )
    })?;
    let outcome: crate::agent_task::AgentTaskOutcome =
        serde_json::from_str(&source).map_err(|error| {
            missing_promotion_source_error(
                &record.run_id,
                aggregate_error,
                &format!("the executor outcome evidence is invalid JSON: {error}"),
            )
        })?;
    if outcome.schema != crate::agent_task::AGENT_TASK_OUTCOME_SCHEMA
        || outcome.task_id != task_id
        || !record.tasks.iter().any(|task| task.task_id == task_id)
    {
        return Err(missing_promotion_source_error(
            &record.run_id,
            aggregate_error,
            "the executor outcome evidence does not match the lifecycle record",
        ));
    }

    agent_task_lifecycle::recover_single_task_aggregate_from_executor_outcome_in_store(
        lifecycle_store,
        record,
        outcome,
    )?;
    lifecycle_store.aggregate_source(&record.run_id)
}

fn missing_promotion_source_error(
    run_id: &str,
    aggregate_error: &Error,
    recovery_error: &str,
) -> Error {
    Error::new(
        homeboy_core::ErrorCode::ValidationInvalidArgument,
        "promotion source is unavailable",
        json!({
            "run_id": run_id,
            "aggregate_error": aggregate_error.to_string(),
            "executor_evidence_error": recovery_error,
            "remediation": "retain or restore the run's aggregate or the referenced executor-result evidence before promotion",
        }),
    )
}

fn cook_candidate_base_sha(
    options: &CookRequest,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<String> {
    if let Some(base) = record.delivery_repair_base() {
        return Some(base.sha.clone());
    }
    record
        .cook_workspace_binding()
        .and_then(|binding| binding.base_snapshot.as_ref())
        .map(|snapshot| snapshot.resolved_base.clone())
        .or_else(|| {
            record
                .cook_workspace_binding()?
                .pinned_base
                .as_ref()
                .map(|base| base.sha.clone())
        })
        .or_else(|| super::cook_workspace::pinned_cook_base_sha(options))
}

pub(crate) fn promote_attempt_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    options: &CookRequest,
    run_id: &str,
) -> Result<AgentTaskPromotionReport> {
    let record = lifecycle_store.read_record_bounded(run_id)?;
    agent_task_lifecycle::reject_retired_attempt_evidence(
        lifecycle_store,
        Some(&record),
        None,
        run_id,
    )?;
    let source = promotion_source_in_store(lifecycle_store, run_id)?;
    let selected_task_id = selected_candidate_task_id_in_store(lifecycle_store, run_id)?;
    let artifact_id = None;
    let repository_integrity_evidence =
        admitted_repository_integrity_evidence(lifecycle_store, run_id)?;
    let declared_pin = record
        .cook_workspace_binding()
        .and_then(|binding| binding.pinned_base.as_ref())
        .or(options.identity.initial_plan.cook_workspace_base.as_ref())
        .filter(|pin| pin.base == options.finalization.base)
        .map(|pin| pin.sha.as_str());
    let observation_store = lifecycle_store.open_observation_initialized()?;
    snapshot_promotion_deadline(lifecycle_store, options, run_id)?;
    agent_task_lifecycle::with_durable_promotion_progress(
        lifecycle_store,
        run_id,
        cook_gate_supervision(lifecycle_store, options, run_id),
        || {
            promote_with_checkpoint_in_observation_store(
                AgentTaskPromotionRequest {
                    source,
                    source_run_id: Some(run_id.to_string()),
                    source_path: None,
                    source_worktree_path: options.workspace.source_worktree_path.clone(),
                    base_ref: Some(options.finalization.base.clone()),
                    task_base_sha: cook_candidate_base_sha(options, &record),
                    candidate_ref: None,
                    to_worktree: options.workspace.to_worktree.clone(),
                    task_id: selected_task_id,
                    artifact_id,
                    dry_run: false,
                    gates: options.gates.clone(),
                    provider_invocation: options.provider_transport.provider_invocation.clone(),
                    repository_integrity_evidence,
                },
                &observation_store,
                declared_pin,
                |checkpoint| {
                    lifecycle_store.record_promotion(
                        run_id,
                        serde_json::to_value(checkpoint).map_err(|error| {
                            Error::internal_json(
                                error.to_string(),
                                Some("serialize pending cook promotion".to_string()),
                            )
                        })?,
                    )?;
                    Ok(())
                },
            )
        },
    )
}

/// A foreground promotion (including stranded-candidate regate) can open a
/// pass without a terminal continuation claim. Claims snapshot their own
/// budget before entering the driver.
fn snapshot_promotion_deadline(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    options: &CookRequest,
    run_id: &str,
) -> Result<()> {
    let deadline = super::cook_timeout::continuation_deadline_seconds(
        &options.identity.initial_plan,
        &options.gates,
    );
    store.advance_when(
        run_id,
        agent_task_lifecycle::AgentTaskAdvance::PromotionProgress,
        |record, write| {
            if super::cook_recipe::live_cook_continuation(record).is_some() {
                return false;
            }
            record.set_cook_continuation_deadline_seconds(write, deadline);
            true
        },
    )?;
    Ok(())
}

/// Fresh and resumed gates share budgets and durable progress reporting.
fn cook_gate_supervision(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    options: &CookRequest,
    run_id: &str,
) -> crate::agent_task_gate::GateSupervision {
    let supervision = agent_task_lifecycle::durable_progress_gate_supervision(
        lifecycle_store,
        &options.gates,
        run_id,
    );
    let run_id = run_id.to_string();
    let gate_store = lifecycle_store.clone();
    let cook_id = options.identity.cook_id.clone();
    crate::agent_task_gate::GateSupervision {
        // `recover --regate --placement` re-places this attempt's queued
        // gates while this driver runs them (#20563).
        placement_override: agent_task_lifecycle::gate_placement_override_source(
            &gate_store,
            &run_id,
        ),
        is_cancelled: Arc::new({
            let gate_store = gate_store.clone();
            let fenced = move || {
                gate_store
                    .read_cook_index(&cook_id)
                    .is_ok_and(|index| index.cancellation_fence.is_some())
            };
            // A fence written while these gates run cancels the running gate
            // and every later one. A fence that already closed the mission
            // does not: regating a preserved candidate is the path that
            // mission cancellation keeps open.
            let fenced_at_start = fenced();
            let cancel_store = lifecycle_store.clone();
            let run_id = run_id.clone();
            // A signalled terminal continuation worker stops its gates too
            // (#19844). The scope is captured because gate supervision may be
            // polled off this thread.
            let scope = homeboy_core::foreground_wait::current();
            move || {
                scope
                    .as_ref()
                    .is_some_and(|scope| scope.stop_requested().is_some())
                    || (!fenced_at_start && fenced())
                    || super::cook_gate_setup::promotion_cancel_requested(&cancel_store, &run_id)
            }
        }),
        ..supervision
    }
}

fn admitted_repository_integrity_evidence(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Option<homeboy_core::repository_integrity::RepositoryIntegrityEvidence>> {
    let record = lifecycle_store.read_record(run_id)?;
    Ok(record
        .materialization()
        .source_checkout
        .as_ref()
        .and_then(|checkout| checkout.repository_integrity_evidence())
        .cloned())
}

/// The provider outcome a continuation promotes, with its aggregate.
pub(super) fn continuation_outcome<'a>(
    run_id: &str,
    aggregate: Option<&'a AgentTaskAggregate>,
) -> Result<(
    &'a AgentTaskAggregate,
    &'a crate::agent_task::AgentTaskOutcome,
)> {
    let aggregate = aggregate.ok_or_else(|| {
        Error::validation_invalid_argument(
            "agent_task_aggregate",
            "authoritative observation has no mirrored agent-task aggregate",
            Some(run_id.to_string()),
            None,
        )
    })?;
    let outcome = aggregate
        .selected_outcome()
        .or_else(|| {
            (aggregate.outcomes.len() == 1)
                .then(|| aggregate.outcomes.first())
                .flatten()
        })
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "provider_model",
                "Cook promotion has no selected provider outcome",
                Some(run_id.to_string()),
                None,
            )
        })?;
    Ok((aggregate, outcome))
}

/// The outcome's immutable candidate, or `None` for a verified no-change
/// outcome. Any other outcome without a candidate cannot be promoted.
fn continuation_candidate(
    outcome: &crate::agent_task::AgentTaskOutcome,
) -> Result<Option<&crate::agent_task::AgentTaskCandidate>> {
    if outcome.candidate.is_none()
        && (outcome.is_verified_unchanged_attempt()
            || outcome.status == crate::agent_task::AgentTaskOutcomeStatus::NoOp)
    {
        return Ok(None);
    }
    outcome.candidate.as_ref().map(Some).ok_or_else(|| {
        Error::validation_invalid_argument(
            "source.candidate",
            "non-recoverable: outcome has no immutable candidate; run a new Cook",
            None,
            None,
        )
    })
}

/// Why continuation cannot admit this terminal attempt's candidate: the
/// `candidate_admission` check `recover --preflight` runs, read from the same
/// durable evidence, so the planner never names a continuation it refuses.
pub(crate) fn continuation_candidate_refusal(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<String> {
    if !super::cook_continuation_requires_model_provenance(record)
        || recorded_finalization_receipt(record.cook_delivery())
            .is_some_and(|receipt| !receipt.is_null())
    {
        return None;
    }
    let promotion = persisted_promotion_from_record(&record.run_id, record)
        .ok()
        .flatten();
    if promotion.as_ref().is_some_and(|promotion| {
        !matches!(
            promotion.status,
            AgentTaskPromotionStatus::VerificationPending
                | AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
        )
    }) {
        return None;
    }
    let (_, aggregate) = lifecycle_store
        .read_record_with_aggregate_bounded(&record.run_id)
        .ok()?;
    let result =
        continuation_outcome(&record.run_id, aggregate.as_ref()).and_then(|(_, outcome)| {
            if promotion.is_some() {
                Ok(None)
            } else {
                continuation_candidate(outcome)
            }
        });
    result.err().map(|error| error.message)
}

pub fn preflight_cook_promotion_for_observation(
    options: &CookRequest,
    run_id: &str,
    artifact_id: Option<&str>,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    aggregate: Option<&AgentTaskAggregate>,
) -> Result<Value> {
    if let Some(promotion) = persisted_promotion_from_record(run_id, record)? {
        let behavior = if promotion.status
            == AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
        {
            "resume_deferred_gates"
        } else if promotion.status == AgentTaskPromotionStatus::VerificationPending {
            "resume_verification_pending"
        } else {
            "load_persisted"
        };
        if !matches!(
            promotion.status,
            AgentTaskPromotionStatus::VerificationPending
                | AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
        ) {
            return Ok(json!({
                "behavior": behavior,
                "status": promotion.status,
                "candidate": promotion.candidate,
                "candidate_fingerprint": promotion.provenance.get("candidate").cloned().unwrap_or(Value::Null),
                "execution_only_checks": persisted_promotion_execution_only_checks(
                    promotion.status,
                    options.finalization.no_finalize,
                ),
            }));
        }
    }
    let (aggregate, outcome) = continuation_outcome(run_id, aggregate)?;
    if let Some(promotion) = persisted_promotion_from_record(run_id, record)? {
        let behavior = if promotion.status
            == AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
        {
            "resume_deferred_gates"
        } else if promotion.status == AgentTaskPromotionStatus::VerificationPending {
            "resume_verification_pending"
        } else {
            "load_persisted"
        };
        return Ok(json!({
            "behavior": behavior,
            "status": promotion.status,
            "candidate": promotion.candidate,
            "candidate_fingerprint": promotion.provenance.get("candidate").cloned().unwrap_or(Value::Null),
            "execution_only_checks": persisted_promotion_execution_only_checks(
                promotion.status,
                options.finalization.no_finalize,
            ),
        }));
    }
    let source = serde_json::to_string_pretty(&aggregate).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some(format!("serialize agent-task aggregate {run_id}")),
        )
    })?;
    let promotion_options = AgentTaskPromotionRequest {
        source,
        source_run_id: Some(run_id.to_string()),
        source_path: None,
        source_worktree_path: options.workspace.source_worktree_path.clone(),
        base_ref: Some(options.finalization.base.clone()),
        task_base_sha: cook_candidate_base_sha(options, record),
        candidate_ref: None,
        to_worktree: options.workspace.to_worktree.clone(),
        task_id: Some(outcome.task_id.clone()),
        artifact_id: artifact_id.map(str::to_string),
        dry_run: false,
        gates: options.gates.clone(),
        provider_invocation: options.provider_transport.provider_invocation.clone(),
        repository_integrity_evidence: None,
    };
    let Some(candidate) = continuation_candidate(outcome)? else {
        return Ok(
            json!({"behavior": "no_changes", "artifact_id": Value::Null, "candidate_fingerprint": Value::Null, "execution_only_checks": []}),
        );
    };
    if let Some(path) = promotion_options.source_worktree_path.as_deref() {
        crate::agent_task_promotion::validate_candidate_commit(path, candidate)?;
    }
    Ok(json!({
        "behavior": "promote_new",
        "artifact_id": Value::Null,
        "candidate_fingerprint": candidate,
        "execution_only_checks": ["promotion_target_resolution", "candidate_materialization", "verification_gates"],
    }))
}

fn persisted_promotion_execution_only_checks(
    status: AgentTaskPromotionStatus,
    no_finalize: bool,
) -> Vec<&'static str> {
    let mut checks = Vec::new();
    if status == AgentTaskPromotionStatus::VerificationPending {
        checks.extend([
            "promotion_target_resolution",
            "patch_presence",
            "verification_gates",
        ]);
    }
    if status == AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed) {
        checks.push("gate_failure_differential");
    }
    checks.push("cook_loop_evaluation");
    if !no_finalize && status.patch_promoted() {
        checks.push("finalization");
    }
    checks
}

#[cfg(test)]
mod preflight_report_tests {
    use super::*;

    #[test]
    fn every_persisted_promotion_status_reports_remaining_execution() {
        for status in [
            AgentTaskPromotionStatus::DryRun,
            AgentTaskPromotionStatus::VerificationPending,
            AgentTaskPromotionStatus::Applied,
            AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
            AgentTaskPromotionStatus::VerifiedNoChanges,
            AgentTaskPromotionStatus::Gate(GateVerdict::NoChangesGateFailed),
            AgentTaskPromotionStatus::Gate(GateVerdict::NoChanges),
        ] {
            let checks = persisted_promotion_execution_only_checks(status, false);
            assert!(checks.contains(&"cook_loop_evaluation"), "{status:?}");
            if status.patch_promoted() {
                assert!(checks.contains(&"finalization"), "{status:?}");
            }
        }

        let verification = persisted_promotion_execution_only_checks(
            AgentTaskPromotionStatus::VerificationPending,
            true,
        );
        assert!(verification.contains(&"promotion_target_resolution"));
        assert!(verification.contains(&"patch_presence"));
        assert!(verification.contains(&"verification_gates"));
        assert!(!verification.contains(&"finalization"));
    }
}

pub(crate) fn selected_candidate_task_id_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Option<String>> {
    let aggregate = lifecycle_store.read_aggregate(run_id)?;
    Ok(aggregate
        .selected_outcome()
        .or_else(|| {
            (aggregate.outcomes.len() == 1)
                .then(|| aggregate.outcomes.first())
                .flatten()
        })
        .map(|outcome| outcome.task_id.clone()))
}

// The ambient `promote_or_load_attempt()` shim that used to sit above this
// resolved a root and delegated straight here. It had no callers, so it was a
// resolution point that existed for nobody (#7505).

/// Promotion is the durable boundary between a terminal provider result and
/// controller-owned gates. Reconciliation must reuse this exact report rather
/// than apply the selected artifact again.
///
/// The persisted promotion this loads and the one it writes have to come from
/// one installation, or a reconciliation would reuse a report the injected
/// store never recorded.
pub(crate) fn promote_or_load_attempt_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    options: &CookRequest,
    run_id: &str,
) -> Result<AgentTaskPromotionReport> {
    let timing_store = lifecycle_store
        .open_observation_initialized()
        .map_err(|error| {
            homeboy_core::log_status!("observe", "phase timing persistence failed: {}", error);
        })
        .ok();
    let _recovery = timing_store.as_ref().map(|store| {
        store
            .phase_timer(run_id)
            .into_guard("promote.recover.candidate")
    });
    let _git = homeboy_core::git::fixed_read_scope();
    if let Some(promotion) = persisted_promotion_for_attempt_in_store(lifecycle_store, run_id)? {
        // Infrastructure deferral has no verdict to replay. Reverify the
        // fingerprint-bound candidate without invoking the provider again.
        if !matches!(
            promotion.status,
            AgentTaskPromotionStatus::VerificationPending
                | AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
        ) || promotion
            .finalization_blocking_gates()
            .any(|gate| gate.non_retryable_lab_failure())
        {
            if promotion.provenance.get("replacement_gate_proof").is_some() {
                validate_replacement_promotion_in_store(lifecycle_store, &promotion)?;
            }
            return Ok(promotion);
        }
    }
    if let Some(promotion) = persisted_promotion_for_attempt_in_store(lifecycle_store, run_id)? {
        if matches!(
            promotion.status,
            AgentTaskPromotionStatus::VerificationPending
                | AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
        ) {
            let target_path = promotion.target.path.as_deref().or_else(|| {
                promotion.provenance.get("worktree_path").and_then(Value::as_str)
            }).map(PathBuf::from).or_else(|| {
                homeboy_core::worktree_provider::resolve_worktree_ownership_if_present(&promotion.to_worktree)
                    .ok()
                    .flatten()
                    .map(|workspace| PathBuf::from(workspace.path))
            }).ok_or_else(|| {
                Error::validation_invalid_argument(
                    "promotion.target.path",
                    "verification-pending promotion has no durable candidate worktree path or registered worktree handle",
                    Some(run_id.to_string()),
                    None,
                )
            })?;
            let source = persisted_promotion_source_in_store(lifecycle_store, &promotion, run_id)?;
            let record = lifecycle_store.read_record_bounded(run_id)?;
            let observation_store = lifecycle_store.open_observation_initialized()?;
            snapshot_promotion_deadline(lifecycle_store, options, run_id)?;
            let resumed = agent_task_lifecycle::with_durable_promotion_progress(
                lifecycle_store,
                run_id,
                cook_gate_supervision(lifecycle_store, options, run_id),
                || {
                    resume_promoted_patch_in_observation_store(
                        AgentTaskPromotionRequest {
                            source,
                            source_run_id: Some(run_id.to_string()),
                            source_path: None,
                            source_worktree_path: options.workspace.source_worktree_path.clone(),
                            base_ref: Some(options.finalization.base.clone()),
                            task_base_sha: cook_candidate_base_sha(options, &record),
                            candidate_ref: None,
                            to_worktree: options.workspace.to_worktree.clone(),
                            // A resumed verification must retain the scheduler-selected
                            // candidate rather than falling back to aggregate outcome order.
                            task_id: selected_candidate_task_id_in_store(lifecycle_store, run_id)?,
                            // The checkpoint already authenticated this exact artifact;
                            // retain its identity rather than selecting an equivalent alias.
                            artifact_id: None,
                            dry_run: false,
                            gates: options.gates.clone(),
                            provider_invocation: options
                                .provider_transport
                                .provider_invocation
                                .clone(),
                            repository_integrity_evidence: promotion
                                .repository_integrity_evidence
                                .clone(),
                        },
                        &target_path,
                        &serde_json::to_value(&promotion)
                            .map_err(|error| Error::internal_json(error.to_string(), None))?,
                        &observation_store,
                    )
                },
            )?;
            lifecycle_store.record_promotion(
                run_id,
                serde_json::to_value(&resumed)
                    .map_err(|error| Error::internal_json(error.to_string(), None))?,
            )?;
            return Ok(resumed);
        }
        return Ok(promotion);
    }
    super::cook_attempt_workspace::align_delivery_repair_destination(
        lifecycle_store,
        options,
        run_id,
    )?;
    let promotion = match promote_attempt_in_store(lifecycle_store, options, run_id) {
        Ok(promotion) => promotion,
        Err(error) => {
            super::cook_attempt_workspace::record_moved_destination(
                lifecycle_store,
                options,
                run_id,
                &error,
            )?;
            return Err(error);
        }
    };
    lifecycle_store.record_promotion(
        run_id,
        serde_json::to_value(&promotion).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize cook promotion".to_string()),
            )
        })?,
    )?;
    Ok(promotion)
}

pub(crate) fn persisted_promotion_for_attempt(
    run_id: &str,
) -> Result<Option<AgentTaskPromotionReport>> {
    let record = agent_task_lifecycle::reconcile_status(run_id)?;
    persisted_promotion_from_record(run_id, &record)
}

pub(crate) fn persisted_promotion_from_record(
    requested_run_id: &str,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Result<Option<AgentTaskPromotionReport>> {
    let Some(value) = recorded_promotion_report(record.cook_delivery())? else {
        return Ok(None);
    };
    let mut promotion: AgentTaskPromotionReport =
        serde_json::from_value(value).map_err(|error| {
            Error::validation_invalid_argument(
                "cook_delivery.artifacts.promotion",
                format!("persisted cook promotion is invalid: {error}"),
                Some(requested_run_id.to_string()),
                None,
            )
        })?;
    // `status` resolves a Cook alias to its immutable latest attempt. Validate
    // against that concrete owner so aliases and exact durable IDs share the
    // same persisted-promotion contract.
    if promotion.source.run_id.as_deref() != Some(record.run_id.as_str()) {
        let mut error = Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.source.run_id",
            "persisted cook promotion does not belong to this attempt",
            Some(requested_run_id.to_string()),
            None,
        );
        error.details["requested_run_id"] = serde_json::json!(requested_run_id);
        error.details["resolved_run_id"] = serde_json::json!(record.run_id);
        error.details["promotion_run_id"] = serde_json::json!(promotion.source.run_id);
        return Err(error);
    }
    promotion.normalize_gate_outcome();
    Ok(Some(promotion))
}

pub(crate) fn persisted_promotion_for_attempt_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Option<AgentTaskPromotionReport>> {
    let mut record = lifecycle_store.read_record(run_id)?;
    record.resolve_promotion_payload(
        &lifecycle_store
            .open_observation_initialized()?
            .artifact_root()?,
    )?;
    persisted_promotion_from_record(run_id, &record)
}

/// Whether `promotion` is an already-applied candidate whose verification
/// failed or never completed and that no replacement proof has made
/// finalization-eligible. This is the only state replacement gates accept.
pub(crate) fn applied_candidate_needs_replacement_gates(
    promotion: &AgentTaskPromotionReport,
) -> bool {
    promotion.status.applied_without_passing_verdict()
        && promotion.provenance.get("replacement_gate_proof").is_none()
        && !promotion.finalization_eligible()
}

pub(super) fn record_external_gate_proof(
    run_id: &str,
    proof: &super::CookExternalProof,
) -> Result<AgentTaskPromotionReport> {
    if proof.operator.trim().is_empty()
        || proof.report_sha256.len() != 64
        || !proof
            .report_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(Error::invalid_argument_for(
            "promotion",
            "external proof requires an operator and a report SHA-256 digest",
            run_id,
        ));
    }
    record_replacement_gate_proof_inner(
        run_id,
        (*proof.promotion).clone(),
        ReplacementGateProofKind::External,
        proof.authorization.clone(),
        Some(proof),
    )
}

/// Records green verification produced after a gate
/// failure without rewriting the original promotion evidence. The replacement
/// must describe the exact already-applied candidate, so recovery never
/// re-applies a patch or silently broadens its verification scope.
pub fn record_replacement_gate_proof(
    run_id: &str,
    replacement: AgentTaskPromotionReport,
    kind: ReplacementGateProofKind,
    authorization: String,
) -> Result<AgentTaskPromotionReport> {
    record_replacement_gate_proof_inner(run_id, replacement, kind, authorization, None)
}

fn record_replacement_gate_proof_inner(
    run_id: &str,
    mut replacement: AgentTaskPromotionReport,
    kind: ReplacementGateProofKind,
    authorization: String,
    external: Option<&super::CookExternalProof>,
) -> Result<AgentTaskPromotionReport> {
    let original = persisted_promotion_for_attempt(run_id)?.ok_or_else(|| {
        Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion",
            "replacement gate proof requires a persisted failed promotion",
            Some(run_id.to_string()),
            None,
        )
    })?;
    if original.provenance.get("replacement_gate_proof").is_some() {
        if original.finalization_eligible()
            && replacement.source == original.source
            && replacement.target == original.target
            && replacement.to_worktree == original.to_worktree
            && replacement.candidate == original.candidate
            && replacement.changed_files == original.changed_files
            && replacement.verified_base == original.verified_base
            && replacement.deterministic_gates == original.deterministic_gates
            && replacement.command_evidence == original.command_evidence
        {
            return Ok(original);
        }
        return Err(Error::validation_invalid_argument(
            "replacement_gate_proof",
            "replacement proof is already recorded; replay its exact evidence",
            Some(run_id.to_string()),
            None,
        ));
    }
    // While these replacement gates ran, the Cook's own continuation may have
    // re-verified the same candidate whose gates never completed and recorded
    // its green verdict (#20397). That persisted verdict already proves the
    // candidate: accept it instead of refusing a second green proof, so the
    // candidate publishes without another gate pass.
    if original.applied_with_passing_verdict()
        && original.source.run_id == replacement.source.run_id
        && original.provenance.get("candidate_commit").is_some()
        && original.provenance.get("candidate_commit")
            == replacement.provenance.get("candidate_commit")
        && replacement.finalization_eligible()
    {
        return Ok(original);
    }
    if !original.status.applied_without_passing_verdict() {
        return Err(Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.status",
            "replacement gate proof is only valid for an already-applied candidate whose verification failed, deferred or did not complete",
            Some(run_id.to_string()),
            None,
        ));
    }
    if authorization.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "reason",
            "externally produced replacement gate proof requires explicit operator authorization (--reason)",
            Some(run_id.to_string()),
            None,
        ));
    }
    // Replacement gates authenticate the already-admitted candidate; they must
    // never replace or discard the policy evidence bound at original promotion.
    replacement.repository_integrity_evidence = original.repository_integrity_evidence.clone();
    replacement.normalize_gate_outcome();
    validate_replacement_proof_finalization_eligibility(run_id, &replacement)?;
    validate_legacy_replacement_candidate_checkout(run_id, &original, &replacement)?;
    let expected_candidate = original.provenance.get("candidate_commit").cloned();
    let observed_candidate = replacement.provenance.get("candidate_commit").cloned();
    let same_candidate = observed_candidate == expected_candidate;
    let drifted = serde_json::json!({
        "run_id": replacement.source.run_id.as_deref() != Some(run_id),
        "target": replacement.target.worktree != original.target.worktree || replacement.target.path != original.target.path,
        "worktree": replacement.to_worktree != original.to_worktree,
        "changed_files": replacement.changed_files != original.changed_files,
        "verified_base": replacement.verified_base != original.verified_base,
        "candidate": !same_candidate || (external.is_some() && (
            original.candidate.as_ref().is_none_or(|candidate| {
                replacement.provenance["candidate_checkout"]["commit"] != candidate.candidate_sha
                    || replacement.provenance["candidate_checkout"]["tree"] != candidate.tree_sha
            }) || replacement.candidate != original.candidate
            || replacement.provenance.get("candidate") != original.provenance.get("candidate")
            || replacement.source.task_id != original.source.task_id
        )),
    });
    if drifted
        .as_object()
        .is_some_and(|fields| fields.values().any(|value| value.as_bool() == Some(true)))
    {
        let mut error = Error::validation_invalid_argument(
            "replacement_gate_proof",
            "replacement proof drifted from the exact failed promotion candidate, base, target, artifact, or scope",
            Some(run_id.to_string()),
            None,
        );
        error.details["drift"] = drifted;
        error.details["candidate_fingerprint"] = serde_json::json!({
            "expected": expected_candidate,
            "observed": observed_candidate,
        });
        return Err(error);
    }
    let record = agent_task_lifecycle::reconcile_status(run_id)?;
    let latest = recorded_promotion_report(record.cook_delivery())?;
    let history = recorded_promotion_history(record.cook_delivery())?;
    let (original_history_index, original_history) = history
        .as_ref()
        .zip(latest.as_ref())
        .and_then(|(promotions, latest)| {
            let index = promotions
                .iter()
                .rposition(|promotion| promotion == latest)?;
            Some((index, &promotions[index]))
        })
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_delivery.artifacts.promotion",
                "replacement gate proof requires the original immutable promotion in history",
                Some(run_id.to_string()),
                None,
            )
        })?;
    let original_digest =
        content_hash::sha256_hex(&canonical_json_bytes(original_history).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize original promotion history".to_string()),
            )
        })?);
    let reason = match original.status {
        AgentTaskPromotionStatus::VerificationPending => "interrupted_original_verification",
        _ if external.is_some() => "operator_override",
        _ => "infrastructure_invalid_original_gates",
    };
    replacement.provenance["replacement_gate_proof"] = serde_json::json!({
        "schema": "homeboy/agent-task-replacement-gate-proof/v1",
        "original_history": {
            "run_id": record.run_id,
            "metadata_key": "cook_delivery.artifacts.promotions",
            "index": original_history_index,
            "status": original.status,
            "deterministic_gate_count": original.deterministic_gates.len(),
            "sha256": original_digest,
        },
        "reason": reason,
        "kind": kind,
        "operator_authorization": authorization,
        "externally_produced": true,

        // `Inherit` serializes as the default in gate reports; recording the
        // resolved policy here keeps that valid standard policy explicit.
        "environment_policy": replacement.deterministic_gates.iter().map(|gate| serde_json::json!({
            "gate_id": gate.id,
            "runner_id": gate.environment.lab_runner,
            "lab_receipt": gate.lab_receipt,
            "environment": gate.environment,
        })).collect::<Vec<_>>(),
    });
    if let Some(external) = external {
        replacement.provenance["replacement_gate_proof"]["operator_override"] = json!({
            "operator": external.operator,
            "reason": external.authorization,
            "report_sha256": external.report_sha256,
            "candidate_sha": original.candidate.as_ref().map(|candidate| &candidate.candidate_sha),
            "gate_ids": original.finalization_blocking_gates().map(|gate| &gate.id).collect::<Vec<_>>(),
        });
    }
    let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    lifecycle_store.supersede_continuation_cancellation(run_id)?;
    lifecycle_store.record_promotion(
        run_id,
        serde_json::to_value(&replacement)
            .map_err(|error| Error::internal_json(error.to_string(), None))?,
    )?;
    Ok(replacement)
}

fn canonical_candidate_fingerprint(candidate: Option<&Value>) -> Value {
    let Some(candidate) = candidate else {
        return Value::Null;
    };
    serde_json::from_value::<AgentTaskPromotionCandidate>(candidate.clone())
        .and_then(serde_json::to_value)
        // Preserve malformed legacy data verbatim so an identity mismatch is
        // still inspectable rather than silently treated as equivalent.
        .unwrap_or_else(|_| candidate.clone())
}

/// Both continuation and adoption consume the same admitted proof and candidate.
/// A green projection alone cannot authorize recovery of a failed provider run.
pub(super) fn validate_replacement_promotion_in_store(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    promotion: &AgentTaskPromotionReport,
) -> Result<()> {
    let run_id = promotion.source.run_id.as_deref().unwrap_or_default();
    let record = store.read_record(run_id)?;
    let proof = &promotion.provenance["replacement_gate_proof"];
    let reference = &proof["original_history"];
    let history = recorded_promotion_history(record.cook_delivery())?;
    let original = reference["index"]
        .as_u64()
        .and_then(|index| history.as_ref()?.get(index as usize));
    let valid_history = original.is_some_and(|original| {
        reference["run_id"] == run_id
            && reference["metadata_key"] == "cook_delivery.artifacts.promotions"
            && canonical_json_bytes(original)
                .is_ok_and(|bytes| reference["sha256"] == content_hash::sha256_hex(&bytes))
            && serde_json::from_value::<AgentTaskPromotionReport>(original.clone()).is_ok_and(
                |original| {
                    original.status.applied_without_passing_verdict()
                        && original.source.run_id == promotion.source.run_id
                        && original.source.task_id == promotion.source.task_id
                        && original.target.worktree == promotion.target.worktree
                        && original.target.path == promotion.target.path
                        && original.to_worktree == promotion.to_worktree
                        && original.changed_files == promotion.changed_files
                        && original.verified_base == promotion.verified_base
                        && original.provenance.get("candidate_commit").is_some()
                        && original.provenance.get("candidate_commit")
                            == promotion.provenance.get("candidate_commit")
                },
            )
    });
    if !crate::agent_task_finalization::authorized_replacement_gate_proof(promotion)
        || !valid_history
        || selected_candidate_task_id_in_store(store, run_id)?.as_deref()
            != Some(promotion.source.task_id.as_str())
    {
        return Err(Error::validation_invalid_argument(
            "replacement_gate_proof",
            "recovery requires authorized proof bound to the selected candidate and immutable original promotion",
            Some(run_id.to_string()),
            None,
        ));
    }
    validate_replacement_proof_finalization_eligibility(run_id, promotion)?;
    // A completed publication can change HEAD and consume the dirty candidate.
    // Its durable receipt, rather than the pre-publication tree, owns replay.
    if !record
        .cook_delivery()
        .delivery()
        .is_some_and(|delivery| delivery.has_publication_receipt())
    {
        let path = promotion.target.path.as_deref().ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_delivery.artifacts.promotion.target.path",
                "corrected-gate recovery requires its recorded candidate destination",
                Some(run_id.to_string()),
                None,
            )
        })?;
        let current =
            serde_json::to_value(crate::agent_task_promotion::candidate_fingerprint(path)?)
                .map_err(|error| Error::internal_json(error.to_string(), None))?;
        if canonical_candidate_fingerprint(Some(&current))
            != canonical_candidate_fingerprint(promotion.provenance.get("candidate"))
        {
            return Err(Error::validation_invalid_argument(
                "candidate",
                "corrected-gate candidate changed after verification",
                Some(run_id.to_string()),
                None,
            ));
        }
    }
    Ok(())
}

/// Older failed promotions did not retain the checkout used by their gates.
/// Their immutable candidate fingerprint remains sufficient to authenticate a
/// replacement checkout, but only when its content tree matches.
fn validate_legacy_replacement_candidate_checkout(
    run_id: &str,
    original: &AgentTaskPromotionReport,
    replacement: &AgentTaskPromotionReport,
) -> Result<()> {
    if original
        .provenance
        .get("candidate_checkout")
        .is_some_and(|checkout| !checkout.is_null())
    {
        return Ok(());
    }
    let failed = |predicate: &'static str| {
        let mut error = Error::validation_invalid_argument(
            "replacement_gate_proof",
            format!("legacy replacement checkout is not proven: failed `{predicate}`"),
            Some(run_id.to_string()),
            None,
        );
        error.details["failed_eligibility_predicate"] = serde_json::json!(predicate);
        error
    };
    let fingerprint = original
        .provenance
        .pointer("/candidate/fingerprint")
        .ok_or_else(|| failed("legacy_candidate_fingerprint"))?;
    let head = fingerprint
        .get("head")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| failed("legacy_candidate_fingerprint"))?;
    let tree = fingerprint
        .get("tree")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| failed("legacy_candidate_fingerprint"))?;
    let checkout = replacement
        .provenance
        .get("candidate_checkout")
        .ok_or_else(|| failed("legacy_candidate_checkout"))?;
    if checkout.get("tree").and_then(Value::as_str) != Some(tree) {
        return Err(failed("legacy_candidate_checkout_fingerprint"));
    }
    if replacement.provenance.get("candidate") != original.provenance.get("candidate") {
        return Err(failed("legacy_candidate_fingerprint"));
    }
    if let Some(adopted) = original
        .provenance
        .pointer("/adoption/candidate_ref")
        .and_then(Value::as_str)
    {
        if adopted != head {
            return Err(failed("legacy_candidate_adoption"));
        }
    }
    Ok(())
}

/// Admission and recovery share the same gate facts: an accepted replacement
/// must be able to hydrate a reviewer-runnable finalization dossier.
fn validate_replacement_proof_finalization_eligibility(
    run_id: &str,
    replacement: &AgentTaskPromotionReport,
) -> Result<()> {
    let failed = |predicate: &'static str, gate_id: Option<&str>| {
        let mut error = Error::validation_invalid_argument(
            "replacement_gate_proof",
            format!("replacement proof is not finalization-eligible: failed `{predicate}`"),
            Some(run_id.to_string()),
            None,
        );
        error.details["failed_eligibility_predicate"] = serde_json::json!(predicate);
        if let Some(gate_id) = gate_id {
            error.details["gate_id"] = serde_json::json!(gate_id);
        }
        error
    };

    if !replacement.status.patch_promoted() {
        return Err(failed("promoted_status", None));
    }
    if replacement.deterministic_gates.is_empty() {
        return Err(failed("non_empty_deterministic_gates", None));
    }
    if replacement.verified_base.is_none() {
        return Err(failed("verified_base", None));
    }
    super::candidate_proof::candidate_gate_proof(run_id, replacement)?;
    let candidate_checkout = replacement.provenance.get("candidate_checkout");
    for gate in &replacement.deterministic_gates {
        if gate.command.is_empty() {
            return Err(failed("command", Some(&gate.id)));
        }
        if !replacement.command_evidence.iter().any(|evidence| {
            evidence.command == gate.command
                && match gate.status {
                    crate::agent_task_gate::AgentTaskGateStatus::Succeeded => {
                        evidence.exit_code == 0
                    }
                    _ => false,
                }
        }) {
            return Err(failed("matching_command_evidence", Some(&gate.id)));
        }
        if candidate_checkout.is_none()
            || gate
                .candidate_checkout
                .as_ref()
                .and_then(|checkout| serde_json::to_value(checkout).ok())
                .as_ref()
                != candidate_checkout
        {
            return Err(failed("candidate_checkout", Some(&gate.id)));
        }
    }
    let visible_gates = replacement
        .deterministic_gates
        .iter()
        .filter(|gate| gate.visibility == homeboy_core::gate::HomeboyGateVisibility::Visible)
        .collect::<Vec<_>>();
    if visible_gates.is_empty() {
        return Err(failed("visibility", None));
    }
    let candidate_bound_gates = visible_gates
        .iter()
        .copied()
        .filter(|gate| match gate.status {
            crate::agent_task_gate::AgentTaskGateStatus::Succeeded => gate.exit_code == 0,
            _ => false,
        })
        .collect::<Vec<_>>();
    if candidate_bound_gates.is_empty() {
        return Err(failed("candidate_checkout", None));
    }
    if !candidate_bound_gates.iter().any(|gate| {
        gate.invocation()
            .map(|invocation| invocation.reviewer_command())
            .is_ok_and(|command| {
                crate::agent_task_review_dossier::reviewer_runnable_command(&command)
            })
    }) {
        return Err(failed("reviewer_runnable_command", None));
    }
    Ok(())
}

/// Execute corrected gates against the exact failed applied candidate and record
/// the resulting #11290 replacement proof without replaying provider work or
/// applying the patch again.
pub(super) fn replacement_gate_operation_key(run_id: &str) -> String {
    format!("verify-replacement:{run_id}")
}

const REPLACEMENT_GATE_PROOF_CLAIM_LEASE: std::time::Duration =
    std::time::Duration::from_secs(30 * 60);

/// Re-run deterministic gates on the candidate for `recover --regate`, with
/// the recorded gates or the operator's replacement commands, whether the
/// candidate's original gates failed, deferred or timed out.
///
/// A passing run records replacement gate proof carrying `authorization`. A
/// failing or unavailable run is returned (not raised) after it is persisted
/// as the attempt's latest promotion, so status, diagnose and the Cook report
/// show the new gate run while the promotion history keeps the earlier one.
/// Rerunning an interrupted execution requires operator authorization. A
/// finished Lab receipt can be adopted without rerunning the gate, but a
/// live owner still vetoes recovery.
pub(crate) fn regate_candidate_gates(
    cook_or_attempt_id: &str,
    gates: crate::agent_task_gate::VerifyGateOptions,
    proof: (ReplacementGateProofKind, String),
    interrupted_rerun_authorization: Option<String>,
) -> Result<AgentTaskPromotionReport> {
    let run_id = super::cook_recipe::resolve_cook_continuation_run_id(cook_or_attempt_id)?;
    let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let operation_key = replacement_gate_operation_key(&run_id);
    match lifecycle_store.claim_cook_operation(
        &run_id,
        &operation_key,
        REPLACEMENT_GATE_PROOF_CLAIM_LEASE,
    )? {
        agent_task_lifecycle::ClaimOutcome::AlreadyCompleted(result) => {
            let report: AgentTaskPromotionReport =
                serde_json::from_value(result).map_err(|error| {
                    Error::internal_json(
                        error.to_string(),
                        Some("deserialize completed replacement gate proof".to_string()),
                    )
                })?;
            if !report.finalization_eligible() {
                return Err(Error::validation_invalid_argument(
                    "replacement_gate_proof",
                    "completed replacement proof is not finalization-eligible; inspect the persisted evidence with agent-task status",
                    Some(run_id),
                    None,
                ));
            }
            Ok(report)
        }
        agent_task_lifecycle::ClaimOutcome::LeaseHeld => {
            let claim = lifecycle_store.operation_claim(&run_id, &operation_key)?;
            let mut error = Error::validation_invalid_argument(
                "replacement_gate_proof",
                "operation_in_progress",
                Some(operation_key),
                Some(vec![format!("homeboy agent-task status {run_id}")]),
            );
            error.details["claim"] = serde_json::to_value(claim).unwrap_or(Value::Null);
            Err(error)
        }
        agent_task_lifecycle::ClaimOutcome::Acquired(_lease) => {
            let result = regate_candidate_gates_owned(
                &lifecycle_store,
                &run_id,
                gates,
                proof,
                interrupted_rerun_authorization,
            );
            // Gates that returned, green or failing, are finished, not interrupted.
            // Release the claim even if the lifecycle update fails during teardown.
            let finished = lifecycle_store.advance_when(
                &run_id,
                AgentTaskAdvance::ReplacementGate,
                finish_replacement_gate_execution,
            );
            if matches!(finished, Ok(Some(_))) {
                agent_task_lifecycle::run_processes::release(&run_id);
            }
            match result.and_then(|report| finished.map(|_| report)) {
                // A regate that ran but did not pass is persisted evidence, not
                // a completed proof: fail the claim so the next regate runs
                // fresh gates instead of replaying this result.
                Ok(report) if !report.finalization_eligible() => {
                    _lease.fail(serde_json::json!({
                        "code": "regate_gates_not_passing",
                        "message": format!("regate gates did not pass (status: {:?})", report.status),
                    }))?;
                    Ok(report)
                }
                Ok(report) => {
                    _lease.complete(
                        serde_json::to_value(&report)
                            .map_err(|error| Error::internal_json(error.to_string(), None))?,
                    )?;
                    Ok(report)
                }
                Err(error) => {
                    _lease.fail(serde_json::json!({
                        "code": error.code.as_str(),
                        "message": error.message.clone(),
                    }))?;
                    Err(error)
                }
            }
        }
    }
}

/// A foreground client that was signalled or outlived its admission bound
/// returns that stop instead of recording whatever the cancelled gates
/// reported: they did not judge the candidate (#18042).
fn foreground_gate_stop() -> Option<Error> {
    let scope = homeboy_core::foreground_wait::current()?;
    let stop = scope.stop_requested()?;
    Some(stop.error(
        "replacement gate execution",
        scope.last_subject().as_ref(),
        "any queued or running runner work was withdrawn, the operation lease was released and no start fence was kept",
    ))
}

fn regate_candidate_gates_owned(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    gates: crate::agent_task_gate::VerifyGateOptions,
    (kind, authorization): (ReplacementGateProofKind, String),
    interrupted_rerun_authorization: Option<String>,
) -> Result<AgentTaskPromotionReport> {
    let mut gates = gates;
    // Recovery admits new commands, not a new component environment. Reuse
    // the recorded one as fresh and continued Cook promotion do.
    if let Some(recipe) = super::cook_recipe::load_recipe_for_attempt(run_id, None)? {
        let environment = &recipe.gate_policy["gate_environment"];
        if gates.gate_environment.component_cwd.is_none() {
            gates.gate_environment.component_cwd =
                environment["component_cwd"].as_str().map(str::to_owned);
        }
        if gates.gate_environment.admitted_component_id.is_none() {
            gates.gate_environment.admitted_component_id = environment["admitted_component_id"]
                .as_str()
                .map(str::to_owned);
        }
    }
    let original = persisted_promotion_for_attempt(run_id)?.ok_or_else(|| {
        Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion",
            "replacement gates require a persisted failed promotion",
            Some(run_id.to_string()),
            None,
        )
    })?;
    // A process can die after `record_replacement_gate_proof()` commits and
    // before its operation claim is completed. Recover that durable success
    // without repeating the gate execution that produced the proof.
    if original.provenance.get("replacement_gate_proof").is_some() {
        if original.finalization_eligible() {
            return Ok(original);
        }
        return Err(Error::validation_invalid_argument(
            "replacement_gate_proof",
            "completed replacement proof is not finalization-eligible; inspect the persisted evidence with agent-task status",
            Some(run_id.to_string()),
            None,
        ));
    }
    let interrupted_rerun_authorization =
        interrupted_rerun_authorization.filter(|authorization| !authorization.trim().is_empty());
    // A gate job the daemon admitted after its controller died is a started
    // gate even though no local fence was written (#18709).
    // A finished one is offered to the gates below: a gate whose request its
    // receipt is bound to adopts that verdict instead of running again (#18727).
    let adoptable_gate_jobs = reconcile_admitted_replacement_gate_jobs(lifecycle_store, run_id)?;
    let record = lifecycle_store.read_record(run_id)?;
    if replacement_gate_execution_owner_live(&record) == Some(true) {
        return Err(live_replacement_gate_execution_error(run_id));
    }
    let recovering_interrupted_execution = replacement_gate_rerun_needs_reason(&record);
    let rerun_refusal = (recovering_interrupted_execution
        && interrupted_rerun_authorization.is_none())
    .then(|| {
        let mut error = Error::invalid_argument_for(
            "reason",
            "rerunning interrupted gate execution requires --reason",
            run_id,
        );
        let (regate, external) = super::CookRecoveryStep::candidate_regate_actions(run_id);
        error.details["next_command"] = Value::String(regate.unwrap_or(external));
        error
    });
    if let Some(error) = rerun_refusal
        .as_ref()
        .filter(|_| adoptable_gate_jobs.is_empty())
    {
        return Err(error.clone());
    }
    if !original.status.applied_without_passing_verdict() {
        return Err(Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.status",
            "replacement gates require an already-applied candidate whose verification failed, deferred or did not complete",
            Some(run_id.to_string()),
            None,
        ));
    }
    let has_reviewer_runnable_gate = gates
        .test_execution_plan
        .as_ref()
        .and_then(|plan| plan.declared_command().ok())
        .map(homeboy_engine_primitives::shell::quote_args)
        .into_iter()
        .chain(gates.verify.iter().cloned())
        .any(|command| crate::agent_task_review_dossier::reviewer_runnable_command(&command));
    if !has_reviewer_runnable_gate {
        let mut error = Error::validation_invalid_argument(
            "replacement_gate_proof",
            "replacement verification requires a reviewer-runnable visible gate",
            Some(run_id.to_string()),
            None,
        );
        error.details["failed_eligibility_predicate"] =
            serde_json::json!("reviewer_runnable_command");
        return Err(error);
    }
    let target_path = original.target.path.as_deref().or_else(|| {
        original.provenance.get("worktree_path").and_then(Value::as_str)
    }).map(PathBuf::from).or_else(|| {
        homeboy_core::worktree_provider::resolve_worktree_ownership_if_present(&original.to_worktree)
            .ok()
            .flatten()
            .map(|workspace| PathBuf::from(workspace.path))
    }).ok_or_else(|| Error::validation_invalid_argument(
        "promotion.target.path",
        "replacement gates require the failed promotion's durable candidate worktree path or registered worktree handle",
        Some(run_id.to_string()),
        None,
    ))?;
    let verified_base = original.verified_base.as_ref().ok_or_else(|| {
        Error::validation_invalid_argument(
            "promotion.verified_base",
            "replacement gates require the failed promotion's verified base",
            Some(run_id.to_string()),
            None,
        )
    })?;
    let inputs = original
        .provenance
        .pointer("/resume_contract/inputs")
        .or_else(|| original.provenance.pointer("/resume_inputs"));
    // The persisted candidate, not the mutable Cook selection, owns this
    // replay. A later retry may have an empty aggregate (or a different task).
    let source = persisted_promotion_source_in_store(lifecycle_store, &original, run_id)?;
    let observation_store = lifecycle_store.open_observation_initialized()?;
    let original_value = serde_json::to_value(&original)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    // Replacement gates run under the same declared supervision as Cook
    // promotion. Without this scope the gate runner falls back to its default
    // no-progress budget and silently drops the operator's declaration (#15856).
    // The verified-base differential replays below must run inside the same
    // scope: they reach the gate runner without explicit supervision and rely
    // on the active scope for the declared budgets on a Lab runner (#15856).
    let supervision = gates.foreground_supervision();
    let job_submission: std::rc::Rc<dyn Fn(&str, &str, &Value) -> Result<()>> = {
        let lifecycle_store = lifecycle_store.clone();
        let run_id = run_id.to_string();
        std::rc::Rc::new(move |runner_id: &str, job_id: &str, submission: &Value| {
            mark_replacement_gate_job_submitted(
                &lifecycle_store,
                &run_id,
                runner_id,
                job_id,
                submission,
            )
        })
    };
    let mut gate_job_adoptions = Vec::new();
    let mut superseded_fence = if recovering_interrupted_execution && rerun_refusal.is_none() {
        Some(supersede_interrupted_replacement_gate_fence(
            lifecycle_store,
            run_id,
        )?)
    } else {
        None
    };
    let replacement = crate::agent_task_promotion::with_gate_supervision(supervision, || {
        // Each runner job is recorded as soon as its daemon accepts it, so
        // recovery reads the daemon's start record for it even if this
        // controller dies before it sees the job leave the queue (#18709).
        let (resumed, adoptions) = crate::agent_task_gate::placement::with_adoptable_gate_jobs(
            adoptable_gate_jobs,
            || {
                crate::agent_task_gate::execution_start::with_job_submission(job_submission, || {
                    crate::agent_task_gate::execution_start::with_fresh_dispatch_guard(
                        rerun_refusal,
                        || {
                            resume_promoted_patch_replacement_gates_in_observation_store(
                                AgentTaskPromotionRequest {
                                    source,
                                    source_run_id: Some(run_id.to_string()),
                                    source_path: None,
                                    // Candidate identity remains rooted at the persisted promotion target.
                                    source_worktree_path: None,
                                    base_ref: Some(verified_base.base.clone()),
                                    task_base_sha: inputs
                                        .and_then(|value| value.get("task_base_sha"))
                                        .and_then(Value::as_str)
                                        .map(str::to_string),
                                    candidate_ref: inputs
                                        .and_then(|value| value.get("candidate_ref"))
                                        .and_then(Value::as_str)
                                        .map(str::to_string),
                                    to_worktree: original.to_worktree.clone(),
                                    task_id: Some(original.source.task_id.clone()),
                                    artifact_id: None,
                                    dry_run: false,
                                    gates,
                                    provider_invocation: None,
                                    repository_integrity_evidence: original
                                        .repository_integrity_evidence
                                        .clone(),
                                },
                                &target_path,
                                &original_value,
                                &observation_store,
                                {
                                    let lifecycle_store = lifecycle_store.clone();
                                    let run_id = run_id.to_string();
                                    move || {
                                        mark_replacement_gate_execution_started(
                                            &lifecycle_store,
                                            &run_id,
                                        )
                                    }
                                },
                            )
                        },
                    )
                })
            },
        );
        gate_job_adoptions = adoptions;
        resumed
    });
    record_replacement_gate_job_adoptions(lifecycle_store, run_id, &gate_job_adoptions)?;
    if let Some(stop) = foreground_gate_stop() {
        return Err(stop);
    }
    let mut replacement = replacement?;
    if recovering_interrupted_execution && superseded_fence.is_none() {
        // All candidate gates were adopted (or already cached); none started.
        superseded_fence = Some(supersede_interrupted_replacement_gate_fence(
            lifecycle_store,
            run_id,
        )?);
    }
    if recovering_interrupted_execution {
        lifecycle_store.advance_when(
            run_id,
            AgentTaskAdvance::ReplacementGate,
            |record, write| {
                let jobs = &mut record.replacement_gate_execution_mut(write).jobs;
                let changed = !jobs.is_empty();
                jobs.clear();
                changed
            },
        )?;
    }
    let adopted_gate_jobs = gate_job_adoptions
        .iter()
        .filter(|outcome| outcome["adopted"] == true)
        .cloned()
        .collect::<Vec<_>>();
    if !gate_job_adoptions.is_empty() {
        replacement.provenance["replacement_gate_job_adoption"] = serde_json::json!({
            "schema": "homeboy/agent-task-replacement-gate-job-adoption/v1",
            "outcomes": gate_job_adoptions,
        });
    }
    // #11290's import boundary requires command evidence for each accepted gate.
    // The shared gate runner retains that evidence in detailed gate reports, so
    // project it into the typed promotion command-evidence view before recording.
    replacement.command_evidence.extend(
        replacement
            .deterministic_gates
            .iter()
            .filter(|gate| {
                // Exit 0 alone is not proof: unexecuted gates also carry it.
                gate.status == crate::agent_task_gate::AgentTaskGateStatus::Succeeded
                    && gate.exit_code == 0
            })
            .map(
                |gate| crate::agent_task_promotion::AgentTaskPromotionCommandReport {
                    command: gate.command.clone(),
                    exit_code: gate.exit_code,
                    stdout: gate.stdout.clone(),
                    stderr: gate.stderr.clone(),
                    capture: Default::default(),
                },
            ),
    );
    if let Some(fence) = superseded_fence {
        replacement.provenance["replacement_gate_execution_recovery"] = serde_json::json!({
            "schema": "homeboy/agent-task-replacement-gate-execution-recovery/v1",
            "superseded_by": "regate",
            "reason": REGATE_SUPERSEDES_FENCE_REASON,
            "superseded_fence": fence,
            "automatic_rerun": false,
            "adopted_gate_jobs": adopted_gate_jobs,
        });
        if let Some(authorization) = interrupted_rerun_authorization {
            replacement.provenance["replacement_gate_execution_recovery"]
                ["operator_authorization"] = Value::String(authorization);
        }
    }
    replacement.repository_integrity_evidence = original.repository_integrity_evidence.clone();
    replacement.normalize_gate_outcome();
    if !replacement.finalization_eligible() && replacement.status.applied_without_passing_verdict()
    {
        return record_regate_gate_run(
            lifecycle_store,
            run_id,
            &original,
            replacement,
            &authorization,
        );
    }
    record_replacement_gate_proof(run_id, replacement, kind, authorization)
}

const REGATE_SUPERSEDES_FENCE_REASON: &str = "recover --regate re-runs the deterministic gates of the already-produced candidate without provider work; the interrupted execution's owner is gone, so its start fence is superseded";

/// Lift a start fence whose owner process is gone so `recover --regate` can
/// run fresh gates, recording which fence was superseded and why.
fn supersede_interrupted_replacement_gate_fence(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Value> {
    let mut superseded = Value::Null;
    let kind = AgentTaskAdvance::ReplacementGate;
    let settled = lifecycle_store.advance_when(run_id, kind, |record, write| {
        superseded = Value::Null;
        let owner = record.run_owner(ReplacementGate).cloned();
        let execution = record.replacement_gate_execution_mut(write);
        if let Some(fence) = execution.fence.take() {
            superseded = fence.evidence();
            execution
                .supersessions
                .push(agent_task_lifecycle::ReplacementGateFenceSupersession {
                    fence,
                    owner,
                    superseded_at: chrono::Utc::now().to_rfc3339(),
                });
        } else if owner.is_some() && execution.jobs.is_empty() {
            // The typed owner survived an upgrade, but its execution evidence did not.
            superseded = serde_json::json!({ "state": "unknown_after_upgrade" });
        } else {
            return false;
        }
        let supersessions = &mut execution.supersessions;
        let overflow = supersessions.len().saturating_sub(16);
        supersessions.drain(..overflow);
        record.release_run_owner(write, ReplacementGate);
        true
    })?;
    if settled.is_some() {
        agent_task_lifecycle::run_processes::release(run_id);
    }
    Ok(superseded)
}

/// Persist a regate whose fresh gates ran but did not pass as the attempt's
/// latest promotion. The earlier promotion stays in the promotion history.
/// The report carries no replacement proof, so it stays a recoverable,
/// unverified candidate that a later regate or replacement may verify.
fn record_regate_gate_run(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    original: &AgentTaskPromotionReport,
    mut report: AgentTaskPromotionReport,
    authorization: &str,
) -> Result<AgentTaskPromotionReport> {
    let reviewer_command = |gate: &crate::agent_task_gate::AgentTaskGateReport| {
        if gate.visibility == crate::agent_task_gate::AgentTaskGateVisibility::Private {
            return "<private>".to_string();
        }
        gate.invocation()
            .map(|invocation| invocation.reviewer_command())
            .unwrap_or_else(|_| quote_args(&gate.command))
    };
    let gate_summary = |promotion: &AgentTaskPromotionReport| {
        promotion
            .deterministic_gates
            .iter()
            .map(|gate| {
                serde_json::json!({
                    "gate_id": gate.id,
                    "command": reviewer_command(gate),
                    "status": gate.status,
                    "lab_execution": gate
                        .lab_receipt
                        .as_ref()
                        .and_then(|receipt| receipt.get("execution_context"))
                        .cloned(),
                })
            })
            .collect::<Vec<_>>()
    };
    report.provenance["regate_gate_run"] = serde_json::json!({
        "schema": "homeboy/agent-task-regate-gate-run/v1",
        "operator_authorization": authorization,
        "verdict": report.status,
        "commands": report
            .deterministic_gates
            .iter()
            .map(reviewer_command)
            .collect::<Vec<_>>(),
        "gates": gate_summary(&report),
        "superseded_gate_run": {
            "status": original.status,
            "gates": gate_summary(original),
        },
        "recorded_at": chrono::Utc::now().to_rfc3339(),
    });
    lifecycle_store.supersede_continuation_cancellation(run_id)?;
    lifecycle_store.record_promotion(
        run_id,
        serde_json::to_value(&report)
            .map_err(|error| Error::internal_json(error.to_string(), None))?,
    )?;
    Ok(report)
}

pub(crate) fn persisted_promotion_source_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    promotion: &AgentTaskPromotionReport,
    fallback_run_id: &str,
) -> Result<String> {
    // Promotions persisted before the owning attempt was recorded have no
    // source run; they can only belong to the run being resumed.
    let owner = promotion
        .source
        .run_id
        .as_deref()
        .unwrap_or(fallback_run_id);
    let source = promotion_source_in_store(lifecycle_store, owner)?;
    bind_persisted_promotion_artifact(source, promotion)
}

fn bind_persisted_promotion_artifact(
    source: String,
    promotion: &AgentTaskPromotionReport,
) -> Result<String> {
    let mut source_value: Value = serde_json::from_str(&source).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("deserialize replacement gate promotion source".to_string()),
        )
    })?;
    let outcome = if let Some(outcomes) = source_value
        .get_mut("outcomes")
        .and_then(Value::as_array_mut)
    {
        outcomes
            .iter_mut()
            .find(|outcome| {
                outcome.get("task_id").and_then(Value::as_str)
                    == Some(promotion.source.task_id.as_str())
            })
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "promotion.source.task_id",
                    "replacement gate source aggregate has no outcome for the persisted promotion",
                    Some(promotion.source.task_id.clone()),
                    None,
                )
            })?
    } else {
        &mut source_value
    };
    let candidate = promotion
        .provenance
        .get("candidate_commit")
        .filter(|candidate| !candidate.is_null())
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "promotion.candidate_commit",
                "non-recoverable: checkpoint has no immutable candidate; run a new Cook",
                None,
                None,
            )
            .with_retryable(false)
        })?;
    outcome["candidate"] = candidate.clone();
    serde_json::to_string(&source_value)
        .map_err(|error| Error::internal_json(error.to_string(), None))
}

/// A replacement gate execution still fenced: `Some(live)` says whether its
/// owner process runs. A finished or never-started execution is `None`.
pub(crate) fn replacement_gate_execution_owner_live(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<bool> {
    let execution = record.replacement_gate_execution();
    let live = live_run_owner_pid(record, ReplacementGate).is_some();
    // An owner without typed execution evidence may be an interrupted
    // pre-upgrade run. Never treat it as a fresh execution without consent.
    (execution.fence.is_some()
        || (execution.jobs.is_empty() && record.run_owner(ReplacementGate).is_some())
        || live)
        .then_some(live)
}

/// Running an interrupted gate again needs consent. A finished Lab receipt
/// may still be adopted without rerunning it. Read the same admission evidence
/// as reconciliation so a hint can account for a daemon start not yet fenced.
pub(super) fn replacement_gate_rerun_needs_reason(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> bool {
    match replacement_gate_execution_owner_live(record) {
        Some(live) => !live,
        None => dead_owner_admitted_gate_jobs(record)
            .is_some_and(|jobs| !jobs.is_empty() && !jobs.iter().any(AdmittedGateJob::running)),
    }
}

fn owns_replacement_gate(record: &agent_task_lifecycle::AgentTaskRunRecord) -> bool {
    record
        .run_owner(ReplacementGate)
        .is_some_and(|owner| owner.pid() == Some(std::process::id()))
}

/// Written immediately before the first replacement gate command executes.
pub(crate) fn mark_replacement_gate_execution_started(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<()> {
    lifecycle_store.supersede_continuation_cancellation(run_id)?;
    let kind = AgentTaskAdvance::ReplacementGate;
    lifecycle_store.advance_when(run_id, kind, |record, write| {
        record.replacement_gate_execution_mut(write).fence =
            Some(agent_task_lifecycle::ReplacementGateFence::Controller);
        record.hand_run_owner_to_current_process(write, ReplacementGate);
        true
    })?;
    Ok(())
}

/// Lift this process's fence and submitted-job record once its gate
/// execution has returned.
fn finish_replacement_gate_execution(
    record: &mut agent_task_lifecycle::AgentTaskRunRecord,
    write: &SealedWrite,
) -> bool {
    if !owns_replacement_gate(record) {
        return false;
    }
    record.release_run_owner(write, ReplacementGate);
    let execution = record.replacement_gate_execution_mut(write);
    execution.fence = None;
    execution.jobs.clear();
    true
}

/// Record a runner job the replacement gates handed to a daemon, as soon as
/// the daemon accepted it and before it may leave the daemon's queue. The
/// daemon stamps the job's start itself; this job id is how recovery reads
/// that start after a controller that died before seeing it (#18709).
pub(crate) fn mark_replacement_gate_job_submitted(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    runner_id: &str,
    job_id: &str,
    submission: &Value,
) -> Result<()> {
    let kind = AgentTaskAdvance::ReplacementGate;
    lifecycle_store.advance_when(run_id, kind, |record, write| {
        let owned = owns_replacement_gate(record);
        record.hand_run_owner_to_current_process(write, ReplacementGate);
        let jobs = &mut record.replacement_gate_execution_mut(write).jobs;
        if !owned {
            jobs.clear();
        }
        jobs.push(agent_task_lifecycle::ReplacementGateJob {
            runner_id: runner_id.to_owned(),
            job_id: job_id.to_owned(),
            submission: submission.clone(),
            submitted_at: chrono::Utc::now().to_rfc3339(),
        });
        true
    })?;
    Ok(())
}

/// A replacement gate job the daemon admitted out of its queue, submitted by
/// a controller that is gone. The daemon's start record stands in for the
/// start fence that controller never wrote (#18709).
#[derive(Debug, Clone)]
struct AdmittedGateJob {
    runner_id: String,
    job_id: String,
    owner_pid: Option<u32>,
    state: crate::agent_task_gate::placement::LabGateJobState,
    submission: Value,
}

impl AdmittedGateJob {
    fn running(&self) -> bool {
        !self.state.status.is_terminal()
    }

    /// A finished job that ran its gate to a verdict: recovery offers its
    /// receipt for adoption before running the gate again (#18727).
    fn adoptable(&self) -> bool {
        use homeboy_core::api_jobs::JobStatus;
        matches!(self.state.status, JobStatus::Succeeded | JobStatus::Failed)
    }

    fn submitted(&self) -> crate::agent_task_gate::placement::LabGateSubmittedJob {
        crate::agent_task_gate::placement::LabGateSubmittedJob {
            runner_id: self.runner_id.clone(),
            job_id: self.job_id.clone(),
            submission: self.submission.clone(),
        }
    }

    fn to_value(&self) -> Value {
        serde_json::json!({
            "runner_id": self.runner_id,
            "job_id": self.job_id,
            (crate::agent_task_lifecycle::run_owner::OWNER_PID_DETAIL): self.owner_pid,
            "status": self.state.status,
            "running": self.running(),
            "adoptable": self.adoptable(),
            "logs_command": format!(
                "homeboy runner job logs {} {}{}",
                self.runner_id,
                self.job_id,
                if self.running() { " --follow" } else { " --json" }
            ),
        })
    }
}

/// Submitted jobs whose controller is gone, with the daemon's record of
/// each: `None` when there is no such record. Jobs the daemon never admitted
/// (still queued, or reaped from the queue) are not returned: no gate ran.
fn dead_owner_admitted_gate_jobs(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<Vec<AdmittedGateJob>> {
    let jobs = &record.replacement_gate_execution().jobs;
    if jobs.is_empty() || live_run_owner_pid(record, ReplacementGate).is_some() {
        return None;
    }
    let owner_pid = record
        .run_owner(ReplacementGate)
        .and_then(|owner| owner.pid());
    Some(
        jobs.iter()
            .filter_map(|job| {
                let runner_id = &job.runner_id;
                let job_id = &job.job_id;
                // An unreadable daemon cannot prove the gate started; the
                // regate then goes through that runner's own admission.
                let state = crate::agent_task_gate::placement::gate_job(runner_id, job_id)
                    .ok()
                    .flatten()?;
                state.started.then(|| AdmittedGateJob {
                    runner_id: runner_id.to_string(),
                    job_id: job_id.to_string(),
                    owner_pid,
                    state,
                    submission: job.submission.clone(),
                })
            })
            .collect(),
    )
}

/// The replacement gate job the daemon admitted for `run_id` after its
/// controller died, preferring one still running (#18709). `recover` reports
/// it instead of offering a fresh regate as if no gate had run.
pub(crate) fn admitted_replacement_gate_job(run_id: &str) -> Option<Value> {
    let record = agent_task_lifecycle::exact_record(run_id).ok()?;
    let jobs = dead_owner_admitted_gate_jobs(&record)?;
    jobs.iter()
        .find(|job| job.running())
        .or_else(|| jobs.iter().find(|job| job.adoptable()))
        .or_else(|| jobs.first())
        .map(AdmittedGateJob::to_value)
}

/// Reconcile the local start fence with the daemon's start record of jobs a
/// dead controller submitted: an admitted job becomes the fence it never
/// wrote, and one still running vetoes a second execution. Finished jobs
/// remain available for adoption until recovery settles (#18727).
fn reconcile_admitted_replacement_gate_jobs(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Vec<crate::agent_task_gate::placement::LabGateSubmittedJob>> {
    let record = lifecycle_store.read_record(run_id)?;
    let Some(jobs) = dead_owner_admitted_gate_jobs(&record) else {
        return Ok(Vec::new());
    };
    let running = jobs.iter().find(|job| job.running()).cloned();
    lifecycle_store.advance_when(
        run_id,
        AgentTaskAdvance::ReplacementGate,
        |current, write| {
            let execution = current.replacement_gate_execution_mut(write);
            if let Some(job) = running
                .as_ref()
                .or_else(|| jobs.first())
                .filter(|_| execution.fence.is_none())
            {
                execution.fence =
                    Some(agent_task_lifecycle::ReplacementGateFence::DaemonJobStart {
                        runner_job: job.to_value(),
                    });
            } else if jobs.is_empty() {
                execution.jobs.clear();
                if execution.fence.is_none() {
                    current.release_run_owner(write, ReplacementGate);
                }
            } else {
                return false;
            }
            true
        },
    )?;
    match running {
        Some(job) => {
            let mut error = live_replacement_gate_execution_error(run_id);
            let logs = job.to_value()["logs_command"].clone();
            error.details["recovery"]["runner_job"] = job.to_value();
            if let Some(logs) = logs.as_str() {
                error = error.with_hint(format!("Wait for the admitted gate job: {logs}"));
            }
            Err(error)
        }
        None => Ok(jobs
            .iter()
            .filter(|job| job.adoptable())
            .map(AdmittedGateJob::submitted)
            .collect()),
    }
}

/// Record what recovery did with each finished gate job it offered for
/// adoption: adopted, or why the gate ran again instead (#18727).
fn record_replacement_gate_job_adoptions(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    outcomes: &[Value],
) -> Result<()> {
    if outcomes.is_empty() {
        return Ok(());
    }
    lifecycle_store.advance_when(
        run_id,
        AgentTaskAdvance::ReplacementGate,
        |record, write| {
            let entries = &mut record.replacement_gate_execution_mut(write).adoptions;
            let recorded_at = chrono::Utc::now().to_rfc3339();
            entries.extend(outcomes.iter().cloned().map(|outcome| {
                agent_task_lifecycle::ReplacementGateJobAdoption {
                    outcome,
                    recorded_at: recorded_at.clone(),
                }
            }));
            let overflow = entries.len().saturating_sub(16);
            entries.drain(..overflow);
            true
        },
    )?;
    Ok(())
}

fn live_replacement_gate_execution_error(run_id: &str) -> Error {
    let mut error = Error::validation_invalid_argument(
        "replacement_gate_proof",
        "replacement gate execution still has a live owner; Homeboy will not rerun shell gates concurrently",
        Some(run_id.to_string()),
        Some(vec![format!("homeboy agent-task status {run_id}")]),
    );
    error.details["recovery"] = serde_json::json!({
        "kind": "replacement_gate_execution_live",
        "run_id": run_id,
        "status_command": format!("homeboy agent-task status {run_id}"),
    });
    error
}

/// Whether the attempt's run record is still non-terminal (or unreadable), so
/// its provider execution has not settled yet.
pub(crate) fn attempt_needs_execution_with_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> bool {
    lifecycle_store
        .read_record(run_id)
        .map(|record| run_record_needs_execution(&record))
        .unwrap_or(true)
}

fn run_record_needs_execution(record: &agent_task_lifecycle::AgentTaskRunRecord) -> bool {
    !matches!(
        record.state(),
        homeboy_lifecycle_contract::RunExecutionState::Succeeded
            | homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable
            | homeboy_lifecycle_contract::RunExecutionState::PartialFailure
            | homeboy_lifecycle_contract::RunExecutionState::Failed
            | homeboy_lifecycle_contract::RunExecutionState::Cancelled
    )
}

fn normalized_changed_files(files: &[String]) -> Vec<String> {
    let mut files = files.to_vec();
    files.sort();
    files.dedup();
    files
}

/// The reviewer-visible gap that requires draft publication.
/// Automatic finalization and `recover --preflight` read this one decision,
/// so preflight never refuses a candidate `recover` publishes as a draft.
pub(super) fn draft_publication_gap(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    promotion: &AgentTaskPromotionReport,
    supplied_form: bool,
    title_policy: crate::agent_task_review_dossier::PrTitlePolicy,
) -> Result<Option<String>> {
    if promotion.infrastructure_only_blocking_gates() {
        return Ok(Some(
            "Deterministic verification did not complete: gate infrastructure failed".into(),
        ));
    }
    if promotion.status
        == crate::agent_task_promotion::AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
    {
        let failed = promotion
            .deterministic_gates
            .iter()
            .filter(|gate| gate.status == crate::agent_task_gate::AgentTaskGateStatus::Failed)
            .map(|gate| gate.id.as_str())
            .collect::<Vec<_>>();
        return Ok(Some(format!(
            "Incomplete candidate; deterministic verification failed: {}",
            failed.join(", ")
        )));
    }
    if crate::agent_task_review_dossier::verified_commands_from_promotion(promotion).is_empty() {
        return Err(Error::validation_invalid_argument(
            "verification",
            "Cook cannot publish a test command without matching successful visible durable gate evidence bound to the promoted candidate",
            None,
            None,
        ));
    }
    // A blocking self-review still open when the attempt budget ran out
    // publishes as a draft with its findings (#19588).
    if let Some(review) = blocking_self_review(lifecycle_store, run_id, promotion) {
        return Ok(Some(format!(
            "Self-review by {} left {} blocking finding(s) open after the attempt budget",
            review.reviewer,
            review.findings.len()
        )));
    }
    let review_failure = if supplied_form {
        None
    } else {
        let aggregate = lifecycle_store.read_aggregate(run_id)?;
        match super::cook::review_form_from_aggregate(&aggregate) {
            Ok(Some(form)) => form
                .validate(title_policy)
                .err()
                .map(|error| error.to_string()),
            Ok(None) => Some(
                aggregate
                    .outcomes
                    .iter()
                    .flat_map(|outcome| &outcome.diagnostics)
                    .map(|diagnostic| diagnostic.class.clone())
                    .next()
                    .unwrap_or_else(|| "missing review_form output".to_string()),
            ),
            Err(error) => Some(error.to_string()),
        }
    };
    Ok(review_failure.map(|reason| {
        format!(
            "Review form unavailable: {}; completion not assessed; deterministic gates passed",
            reason.replace(['\n', '\r'], " ")
        )
    }))
}

/// The run's self-review of exactly this promotion's candidate.
fn recorded_self_review(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    promotion: &AgentTaskPromotionReport,
) -> Option<crate::agent_task_self_review::AgentTaskSelfReview> {
    let candidate_sha = promotion
        .candidate
        .as_ref()
        .map(|candidate| candidate.candidate_sha.as_str());
    lifecycle_store
        .read_record(run_id)
        .ok()?
        .self_review()
        .filter(|review| review.reviews(candidate_sha))
        .cloned()
}

pub(super) fn blocking_self_review(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    promotion: &AgentTaskPromotionReport,
) -> Option<crate::agent_task_self_review::AgentTaskSelfReview> {
    recorded_self_review(lifecycle_store, run_id, promotion).filter(|review| review.blocks())
}

/// The one finalize-and-record tail shared by automatic Cook finalization and
/// `--recover`. Publication persists the promotion it publishes, runs the
/// engine, and records the receipt on the attempt's Cook delivery; a preflight
/// mutates nothing.
fn publish_cook_finalization<B: AgentTaskPrFinalizationBackend + ?Sized>(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    promotion: &AgentTaskPromotionReport,
    finalization: AgentTaskPrFinalizationOptions,
    backend: &mut B,
    (preflight, recovery): (bool, bool),
    (receipt, incomplete_draft_prs): (Option<&RecoveryPublicationReceipt>, Option<&[String]>),
) -> Result<Value> {
    if preflight {
        return preflight_pr_with_backend(finalization, backend, lifecycle_store)
            .map(|report| serde_json::to_value(report).unwrap_or(Value::Null));
    }
    lifecycle_store.record_promotion(
        run_id,
        serde_json::to_value(promotion).unwrap_or(Value::Null),
    )?;
    let report = finalize_pr_with_checkpoint(
        finalization,
        backend,
        lifecycle_store,
        incomplete_draft_prs,
        |push| {
            if recovery {
                lifecycle_store.supersede_continuation_cancellation(run_id)?;
            }
            match receipt {
                Some(RecoveryPublicationReceipt::OperatorAcceptance(acceptance)) => {
                    lifecycle_store.record_operator_acceptance(run_id, acceptance)?
                }
                Some(RecoveryPublicationReceipt::Partial(partial)) => {
                    lifecycle_store.record_partial_delivery(run_id, partial)?
                }
                None => {}
            }
            if let Some(push) = push {
                agent_task_lifecycle::record_cook_push_in_store(lifecycle_store, run_id, &push)?;
            }
            Ok(())
        },
    )?;
    let mut value = serde_json::to_value(&report).unwrap_or(Value::Null);
    if let Some(override_receipt) = promotion
        .provenance
        .pointer("/replacement_gate_proof/operator_override")
    {
        value["operator_override"] = override_receipt.clone();
    }
    if let Some(RecoveryPublicationReceipt::OperatorAcceptance(acceptance)) = receipt {
        if acceptance.waiver.is_some() {
            value["operator_acceptance"] = json!(acceptance);
        }
    }
    lifecycle_store.record_cook_finalization(run_id, value.clone())?;
    Ok(value)
}

/// Publish a multi-component Cook's linked pull requests after its primary
/// pull request (#20274). The primary receipt is already durable, so a failed
/// linked push or PR leaves it for recovery; the merge order is recorded on
/// the same finalization evidence.
fn publish_linked_cook_finalization<B: AgentTaskPrFinalizationBackend + ?Sized>(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    backend: &mut B,
    linked: Option<&crate::agent_task_linked_components::AgentTaskLinkedComponents>,
    mut value: Value,
    incomplete_draft_prs: Option<&[String]>,
) -> Result<Value> {
    let Some(linked) = linked else {
        return Ok(value);
    };
    let report: crate::agent_task_finalization::AgentTaskPrFinalizationReport =
        serde_json::from_value(value.clone())
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
    let (Some(number), Some(url)) = (report.pr_number, report.pr_url) else {
        return Ok(value);
    };
    let publication = crate::agent_task_linked_components::publish_linked_pull_requests_guarded(
        backend,
        linked,
        crate::agent_task_linked_components::AgentTaskLinkedPrimary {
            path: &report.path,
            pr: crate::agent_task_finalization::AgentTaskPrRef {
                number,
                url,
                is_draft: report.pr_draft.unwrap_or(false),
            },
            title: &report.title,
        },
        incomplete_draft_prs,
    )?;
    value["linked_pull_requests"] = serde_json::to_value(publication)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    lifecycle_store.record_cook_finalization(run_id, value.clone())?;
    Ok(value)
}

#[cfg(test)]
pub(crate) fn cook_finalization_options(
    options: &CookRequest,
    successful_run_id: &str,
    promotion: &AgentTaskPromotionReport,
    overrides: Vec<AgentTaskReviewOverride>,
) -> Result<AgentTaskPrFinalizationOptions> {
    cook_finalization_options_with_stores(
        &super::cook_recipe::CookRecipeStore::from_current_data_root()?,
        &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
        options,
        successful_run_id,
        promotion,
        overrides,
        None,
    )
}

#[cfg(test)]
pub(crate) fn cook_finalization_options_with_stores(
    store: &super::cook_recipe::CookRecipeStore,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    options: &CookRequest,
    successful_run_id: &str,
    promotion: &AgentTaskPromotionReport,
    overrides: Vec<AgentTaskReviewOverride>,
    review_form: Option<&AgentTaskSuppliedReviewForm>,
) -> Result<AgentTaskPrFinalizationOptions> {
    cook_finalization_options_with_receipt(
        store,
        lifecycle_store,
        options,
        successful_run_id,
        promotion,
        overrides,
        review_form,
        None,
        false,
    )
}

/// The explicit scope an operator publishes under, before it is recorded.
enum RecoveryPublicationReceipt {
    OperatorAcceptance(agent_task_lifecycle::OperatorAcceptance),
    Partial(super::PartialDelivery),
}

impl RecoveryPublicationReceipt {
    /// The acceptance being published, or else the one `record` holds.
    fn acceptance<'a>(
        receipt: Option<&'a Self>,
        record: &'a agent_task_lifecycle::AgentTaskRunRecord,
    ) -> Option<&'a agent_task_lifecycle::OperatorAcceptance> {
        match receipt {
            Some(Self::OperatorAcceptance(acceptance)) => Some(acceptance),
            _ => record.candidate_acceptance().operator_acceptance.as_ref(),
        }
    }

    /// The partial delivery being published, or else the one `record` holds.
    fn partial<'a>(
        receipt: Option<&'a Self>,
        record: Option<&'a agent_task_lifecycle::AgentTaskRunRecord>,
    ) -> Option<&'a super::PartialDelivery> {
        match receipt {
            Some(Self::Partial(partial)) => Some(partial),
            _ => record?.cook_delivery().partial_delivery.as_ref(),
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "explicit store, candidate and review inputs"
)]
fn cook_finalization_options_with_receipt(
    store: &super::cook_recipe::CookRecipeStore,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    options: &CookRequest,
    successful_run_id: &str,
    promotion: &AgentTaskPromotionReport,
    overrides: Vec<AgentTaskReviewOverride>,
    review_form: Option<&AgentTaskSuppliedReviewForm>,
    receipt: Option<&RecoveryPublicationReceipt>,
    allow_incomplete_review: bool,
) -> Result<AgentTaskPrFinalizationOptions> {
    let path = promotion
        .provenance
        .get("worktree_path")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "promotion.provenance.worktree_path",
                "promotion provider did not report the applied worktree path",
                None,
                None,
            )
        })?
        .to_string();
    let source_refs = options
        .workspace
        .source_refs
        .iter()
        .cloned()
        .chain(std::iter::once(format!(
            "homeboy://agent-task/run/{successful_run_id}"
        )))
        .collect();
    let artifact_refs = Vec::new();
    let (published_head_sha, pushed) =
        cook_published_head(store, lifecycle_store, &options.identity.cook_id)?;
    let verified_base = promotion
        .verified_base
        .as_ref()
        .filter(|base| base.base == options.finalization.base && !base.sha.trim().is_empty())
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "promotion.verified_base",
                "cook finalization requires the typed declared base snapshot captured before promotion gates; rerun promotion against the configured base before finalizing",
                None,
                None,
            )
        })?;
    let (mut review_dossier, cumulative_title) = cook_review_dossier_with_stores_and_review_form(
        store,
        lifecycle_store,
        options,
        promotion,
        successful_run_id,
        review_form,
        receipt,
        allow_incomplete_review,
    )?;
    review_dossier.overrides = overrides;
    let record = lifecycle_store.read_record(successful_run_id).ok();
    let partial_source = RecoveryPublicationReceipt::partial(receipt, record.as_ref())
        .map(|partial| partial.source.as_str());
    // Issue links must be relative to the same repository finalization uses.
    // Reuse the admitted registration rather than re-deriving it from the
    // worktree, which may match multiple components in a shared repo (#14725).
    let component_id = super::cook_workspace::admitted_registration_id(options);
    review_dossier.source_relationships = cook_task_issue_relationships(
        &options.workspace.source_refs,
        &options.identity.initial_plan,
        component_id.as_deref(),
        &path,
        partial_source,
    );
    if allow_incomplete_review
        && review_dossier.completion
            == Some(crate::agent_task_review_dossier::AiReviewCompletion::Incomplete)
    {
        // An incomplete draft must not close its task, even when explicitly requested.
        for relationship in &mut review_dossier.source_relationships {
            if relationship.kind
                == crate::agent_task_review_dossier::AgentTaskReviewIssueRelationshipKind::Closes
            {
                relationship.explicit = false;
            }
        }
    }
    let targeted_checks_run = review_dossier
        .verified_commands
        .iter()
        .map(|verified| verified.command.clone())
        .collect();
    let attempt_summary = if promotion.status
        == crate::agent_task_promotion::AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
    {
        format!(
            "{} deterministic cook gate attempt(s) completed; verification failed",
            promotion.deterministic_gates.len()
        )
    } else {
        format!(
            "{} deterministic cook gate attempt(s) completed green",
            promotion.deterministic_gates.len()
        )
    };
    let review_profile = resolve_review_profile(component_id.as_deref(), &path)?;
    let title_policy =
        crate::agent_task_review_dossier::PrTitlePolicy::from_plan(&options.identity.initial_plan);
    let infrastructure_waiver =
        infrastructure_acceptance(lifecycle_store, successful_run_id, promotion, receipt)?
            .is_some();
    let gap = draft_publication_gap(
        lifecycle_store,
        successful_run_id,
        promotion,
        review_form.is_some(),
        title_policy,
    )?;
    // Passing regression gates is not proof that the task was completed. Only
    // a Cook that proved its task authorizes a new ready PR (#18931). `Closes`
    // wording needs only a completed task and does not change the draft state.
    let draft_pr = options.finalization.draft_pr
        || gap.is_some()
        || !crate::agent_task_finalization::cook_proved_task(&review_dossier);
    review_dossier.validate_for_publication(&review_profile, draft_pr)?;
    let form_title = if !options.finalization.title.is_empty() {
        None
    } else if gap.is_some() {
        Some(super::cook::form_unavailable_title(
            cumulative_title.as_deref(),
            title_policy,
        )?)
    } else {
        cumulative_title
    };
    let pr_title = form_title
        .clone()
        .unwrap_or_else(|| options.finalization.title.clone());
    if !title_policy.accepts(&pr_title) {
        return Err(Error::validation_invalid_argument(
            "title",
            title_policy.violation(),
            Some(pr_title),
            None,
        ));
    }
    let commit_message = cook_commit_message(
        &options.finalization.commit_message,
        &pr_title,
        component_id.as_deref(),
    );
    Ok(AgentTaskPrFinalizationOptions {
        path: path.clone(),
        component_id,
        run_id: successful_run_id.to_string(),
        base: options.finalization.base.clone(),
        verified_base_sha: Some(verified_base.sha.clone()),
        head: options.finalization.head.clone(),
        published_head_sha,
        pushed,
        title: pr_title,
        cook_form_title: form_title,
        commit_message,
        gate_results: Vec::new(),
        normalized_gate_results: promotion.gate_results.clone(),

        changed_files: promotion.changed_files.clone(),
        evidence: AgentTaskPrEvidence {
            source_refs,
            artifact_refs,
            attempt_summary,
            ai_tool: String::new(),
            // Runtime rotation can select a fallback after the immutable Cook
            // request was persisted. The dossier carries that terminal route.
            ai_model: Some(review_dossier.ai_assistance.model.clone()),
            source_relationship: AgentTaskPrSourceRelationship::default(),
            verification: AgentTaskPrVerification {
                targeted_checks_run,
                dependency_hydration: Vec::new(),
                targeted_checks_unavailable: None,
                ci_expected: vec!["Homeboy CI after push".to_string()],
                manual_reviewer_check: None,
            },
            runtime_guardrails: AgentTaskPrRuntimeGuardrails::default(),
            changed_public_contracts: Vec::new(),
            public_contract_evidence: None,
            lifecycle: lifecycle_store
                .read_record(successful_run_id)
                .ok()
                .map(|record| {
                    crate::agent_task_finalization::AgentTaskPrDurableRun::from_record(&record)
                }),
        },
        review_dossier,
        review_profile,
        manual_finalization: false,
        candidate: promotion.candidate.clone(),
        expected_candidate_tree: None,
        verified_candidate_tree: None,
        inherited_gate_evidence: None,
        protected_branches: options.finalization.protected_branches.clone(),
        draft_pr,
        reverification: None,
        reverification_skip: options.gates.moved_target.reverification_skip(),
        gate_failed_draft: infrastructure_waiver
            || (options.finalization.publish_incomplete_draft && failed_draft_candidate(promotion)),
        publish_mode: options.finalization.publish_mode,
        repository_integrity_evidence: promotion.repository_integrity_evidence.clone(),
    })
}

/// The commit the Cook's latest publication pushed to its head, from its
/// durable receipt (`None` before the Cook first publishes), and the push made
/// since then that has no receipt yet.
fn cook_published_head(
    store: &super::cook_recipe::CookRecipeStore,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<(
    Option<String>,
    Option<crate::agent_task_finalization::PublicationPush>,
)> {
    if !store.recipe_exists(cook_id) {
        return Ok((None, None));
    }
    let recipe = store.load_recipe(cook_id)?;
    Ok((
        super::cook_recovery::latest_published_attempt(lifecycle_store, &recipe)?
            .and_then(|(_, record)| super::cook_recovery::published_head_sha(&record)),
        super::cook_recovery::unfinished_push(lifecycle_store, &recipe)?,
    ))
}

/// Source relationships for the Cook PR: the task's source refs mapped against
/// the GitHub repository the PR is published to, plus the relationship
/// directives in the requester's instructions. A task issue body closes only what it
/// lists on an explicit `Cook-Closes:` marker line; closing phrases in its
/// prose describe context, not this publication (#20433).
pub(super) fn cook_task_issue_relationships(
    source_refs: &[String],
    plan: &crate::agent_task_schedule::AgentTaskPlan,
    component_id: Option<&str>,
    worktree: &str,
    partial_source: Option<&str>,
) -> Vec<crate::agent_task_review_dossier::AgentTaskReviewIssueRelationship> {
    use crate::agent_task_review_dossier::{
        instructed_task_relationships, marked_task_closures, task_issue_relationship,
        AgentTaskReviewIssueRelationship, AgentTaskReviewIssueRelationshipKind as Kind,
    };

    let destination = homeboy_core::git::publication_repository(component_id, worktree).ok();
    let destination = destination.as_ref();
    let mut instructed: Vec<_> = plan
        .tasks
        .iter()
        .flat_map(|task| instructed_task_relationships(&task.instructions, destination))
        .collect();
    // Requester closings win over requester refs, regardless of prompt order.
    // Both outrank issue-body markers and defaults.
    instructed.sort_by_key(|relationship| relationship.kind != Kind::Closes);
    let marked = plan.tasks.iter().flat_map(|task| {
        let source = &task.inputs[crate::agent_task_prompt_template::HOMEBOY_CONTEXT_INPUT_KEY]
            [crate::agent_task_source_snapshot::TASK_SOURCE_INPUT_KEY];
        // A reworked PR's old body is not a task instruction. Use the
        // original issue body when the snapshot includes it.
        let issue = if source["kind"] == "pull_request" {
            &source["linked_issue"]
        } else {
            source
        };
        marked_task_closures(issue["body"].as_str().unwrap_or_default(), destination)
    });
    let candidates = instructed.into_iter().chain(marked).chain(
        source_refs
            .iter()
            .filter_map(|source_ref| task_issue_relationship(source_ref, destination)),
    );
    let mut relationships: Vec<AgentTaskReviewIssueRelationship> = Vec::new();
    for relationship in candidates {
        if !relationships
            .iter()
            .any(|existing| existing.reference == relationship.reference)
        {
            relationships.push(relationship);
        }
    }
    // A partial delivery leaves its remaining scope on the source issue, so a
    // closing directive in the task must not close that issue when it merges.
    if let Some(source) =
        partial_source.and_then(|source| task_issue_relationship(source, destination))
    {
        for relationship in &mut relationships {
            if relationship.reference == source.reference && relationship.kind == Kind::Closes {
                relationship.explicit = false;
            }
        }
    }
    relationships
}

/// The subject a Cook candidate is committed under.
///
/// An explicit `--commit-message` always wins. Otherwise the commit carries the
/// PR title, which is the validated agent-authored title unless the operator
/// supplied one: a Cook PR has one commit, and GitHub squash-merges a
/// single-commit PR under that commit's subject, so a generic message here
/// becomes the permanent history entry (#16052). The generic subject remains
/// only for a Cook with no title at all.
pub(crate) fn cook_commit_message(
    explicit: &str,
    pr_title: &str,
    component_id: Option<&str>,
) -> String {
    if !explicit.trim().is_empty() {
        return explicit.to_string();
    }
    let title = pr_title.trim();
    if !title.is_empty() {
        return title.to_string();
    }
    format!("fix: cook {}", component_id.unwrap_or("agent task"))
}

#[path = "cook_partial_publication.rs"]
mod partial_publication;
pub(super) use partial_publication::partial_tracker_command;

/// Auditable authorship for a review form supplied outside provider execution.
/// The Cook controller owns the surrounding deterministic dossier, while this
/// records who authored the non-deterministic reviewer prose.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskSuppliedReviewForm {
    pub form: crate::agent_task_review_dossier::AiFilledReviewForm,
    pub tool: String,
    pub model: String,
    pub operator: String,
}

impl AgentTaskSuppliedReviewForm {
    fn validate(
        &self,
        title_policy: crate::agent_task_review_dossier::PrTitlePolicy,
    ) -> Result<()> {
        self.form.validate(title_policy)?;
        self.form.ensure_publishable()?;
        for (field, value) in [
            ("review_form.tool", &self.tool),
            ("review_form.model", &self.model),
            ("review_form.operator", &self.operator),
        ] {
            if value.trim().is_empty() {
                return Err(Error::validation_invalid_argument(
                    field,
                    "supplied review form provenance must not be empty",
                    None,
                    None,
                ));
            }
        }
        if concrete_provider_model(Some(&self.model)).is_none() {
            return Err(Error::validation_invalid_argument(
                "review_form.model",
                "supplied review form provenance requires a concrete authoring model",
                None,
                None,
            ));
        }
        Ok(())
    }
}

fn failed_draft_candidate(promotion: &AgentTaskPromotionReport) -> bool {
    promotion.status == AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
        && !promotion.changed_files.is_empty()
}

pub(super) type PartialTracker<'a> = dyn FnMut(&[&str]) -> Result<String> + 'a;

enum RecoveryScope<'a> {
    Recorded,
    OperatorAccepted(&'a str),
    Partial(&'a mut PartialTracker<'a>),
}

pub(crate) enum CookPublication<'a> {
    Automatic(&'a CookRequest, &'a AgentTaskPromotionReport),
    Reverify(&'a super::CookRegateInputs),
    ExhaustedDraft(&'a CookRequest),
    Recovery {
        request: &'a super::CookPublishRequest,
        preflight: bool,
        tracker: &'a mut PartialTracker<'a>,
    },
}

/// A publication receipt for an update proves delivery, not that Cook opened the PR.
fn cook_created_prs(stores: CookStores<'_>, cook_id: &str) -> Result<Vec<String>> {
    let mut urls = Vec::new();
    for attempt in stores.recipe.load_recipe(cook_id)?.attempts {
        let record = stores.lifecycle.read_record(&attempt.run_id)?;
        let Some(receipt) = &record.cook_delivery().artifacts().finalization else {
            continue;
        };
        if let Some(url) = receipt["pr_url"].as_str().filter(|_| {
            receipt["pr_action"] == "created" || receipt["created_by_this_attempt"] == true
        }) {
            urls.push(url.to_string());
        }
        if let Some(linked) = receipt
            .pointer("/linked_pull_requests/merge_order")
            .and_then(Value::as_array)
        {
            urls.extend(
                linked
                    .iter()
                    .filter(|pr| pr["status"] == "created")
                    .filter_map(|pr| pr["pr_url"].as_str().map(str::to_string)),
            );
        }
    }
    Ok(urls)
}

/// Derive the proof, build the dossier, and open or load the candidate's PR.
pub(crate) fn publish_cook_candidate<B: AgentTaskPrFinalizationBackend + ?Sized>(
    run_or_cook_id: &str,
    scope_input: CookPublication<'_>,
    backend: &mut B,
    stores: CookStores<'_>,
) -> Result<Value> {
    let CookStores {
        recipe: recipe_store,
        lifecycle: lifecycle_store,
    } = stores;
    let _git = homeboy_core::git::fixed_read_scope();
    let recovery = matches!(
        scope_input,
        CookPublication::Recovery { .. } | CookPublication::Reverify(_)
    );
    let reverification = match &scope_input {
        CookPublication::Reverify(inputs) => Some(*inputs),
        _ => None,
    };
    let allow_incomplete_review = matches!(
        &scope_input,
        CookPublication::Automatic(options, promotion)
            if options.finalization.publish_incomplete_draft
                && !options.finalization.no_finalize
                && promotion.applied_with_passing_verdict()
    );
    let mut finalize = |run_id: &str,
                        options: &CookRequest,
                        promotion: &AgentTaskPromotionReport,
                        overrides,
                        supplied_form: Option<&AgentTaskSuppliedReviewForm>,
                        preflight,
                        (receipt, reverification_skip): (
        Option<&RecoveryPublicationReceipt>,
        Option<crate::agent_task_finalization::PublicationReverificationSkip>,
    )| {
        let mut finalization = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .time("publish.finalization.request", || {
                cook_finalization_options_with_receipt(
                    recipe_store,
                    lifecycle_store,
                    options,
                    run_id,
                    promotion,
                    overrides,
                    supplied_form,
                    receipt,
                    allow_incomplete_review,
                )
            })?;
        finalization.reverification = reverification.cloned();
        // An explicit regate runs the gates; an explicit recovery skip replaces
        // the Cook's own policy.
        if reverification.is_some() || reverification_skip.is_some() {
            finalization.reverification_skip = reverification_skip;
        }
        if let (false, Some(submission)) = (preflight, supplied_form) {
            persist_supplied_review_form(
                lifecycle_store,
                run_id,
                submission,
                promotion,
                options,
                "operator_supplied_recovery",
            )?;
        }
        let incomplete_draft = !recovery
            && (finalization.gate_failed_draft
                || (allow_incomplete_review
                    && finalization.review_dossier.completion
                        == Some(crate::agent_task_review_dossier::AiReviewCompletion::Incomplete)));
        let owned_prs = incomplete_draft
            .then(|| cook_created_prs(stores, &options.identity.cook_id))
            .transpose()?;
        let result = publish_cook_finalization(
            lifecycle_store,
            run_id,
            promotion,
            finalization,
            backend,
            (preflight, recovery),
            (receipt, owned_prs.as_deref()),
        )
        .and_then(|value| {
            if preflight {
                return Ok(value);
            }
            publish_linked_cook_finalization(
                lifecycle_store,
                run_id,
                backend,
                options.gates.linked_components.as_ref(),
                value,
                owned_prs.as_deref(),
            )
        });
        match result {
            Err(error)
                if incomplete_draft && error.details["incomplete_draft_foreign_pr"].is_string() =>
            {
                let pr = error.details["incomplete_draft_foreign_pr"]
                    .as_str()
                    .unwrap_or_default();
                let command = if failed_draft_candidate(promotion) {
                    let (regate, external) =
                        super::CookRecoveryStep::candidate_regate_actions(run_id);
                    regate.unwrap_or(external)
                } else {
                    super::cook_recovery::incomplete_review_recovery_command(run_id)
                };
                let message = format!("Cook left {pr} unchanged because it did not open that pull request. The candidate was retained. To publish deliberately, run `{command}`.");
                Ok(json!({"incomplete_draft_skipped": message}))
            }
            result => result,
        }
    };
    let default_request = super::CookPublishRequest::default();
    let (request, preflight, tracker) = match scope_input {
        CookPublication::Automatic(options, promotion) => {
            let mut promotion = promotion.clone();
            promotion.normalize_gate_outcome();
            if !(options.finalization.publish_incomplete_draft
                && failed_draft_candidate(&promotion))
            {
                super::candidate_proof::candidate_proof_in_store(
                    run_or_cook_id,
                    lifecycle_store,
                    Some(&promotion),
                )?;
            }
            // A review the continuation recorded is the run's form (#20482).
            let supplied = match lifecycle_store.read_record(run_or_cook_id) {
                Ok(record) => supplied_review_form(&record).cloned(),
                Err(_) => None,
            };
            if supplied.is_none() {
                super::cook::refuse_unfinished_provider_candidate(
                    lifecycle_store,
                    &options.identity.cook_id,
                    run_or_cook_id,
                )?;
            }
            return finalize(
                run_or_cook_id,
                options,
                &promotion,
                Vec::new(),
                supplied.as_ref(),
                false,
                (None, None),
            );
        }
        CookPublication::ExhaustedDraft(options) => {
            if options.finalization.publish_incomplete_draft && !options.finalization.no_finalize {
                // Newer ungated attempts must not hide the latest gate-failed candidate.
                let recipe = recipe_store.load_recipe(run_or_cook_id)?;
                for attempt in recipe.attempts.iter().rev() {
                    if lifecycle_store
                        .read_aggregate(&attempt.run_id)
                        .as_ref()
                        .is_ok_and(crate::agent_task_cook_loop::provider_left_partial_work)
                    {
                        // A stopped provider never authorized publication of its partial work.
                        break;
                    }
                    if let Some(promotion) =
                        persisted_promotion_for_attempt_in_store(lifecycle_store, &attempt.run_id)?
                            .filter(failed_draft_candidate)
                    {
                        return finalize(
                            &attempt.run_id,
                            options,
                            &promotion,
                            Vec::new(),
                            None,
                            false,
                            (None, None),
                        );
                    }
                }
            }
            return Ok(Value::Null);
        }
        CookPublication::Recovery {
            request,
            preflight,
            tracker,
        } => (request, preflight, tracker),
        CookPublication::Reverify(_) => (
            &default_request,
            false,
            &mut partial_tracker_command as &mut PartialTracker<'_>,
        ),
    };
    let target_skip_requested = request.publish
        && !request.partial
        && (request.evidence.is_some()
            || request.verify_ci
            || recipe_store
                .load_recipe_for_attempt(run_or_cook_id, None)?
                .is_some_and(|recipe| recipe.gate_policy["verify_ci"] == true));
    let target_blocker = target_skip_requested
        .then(|| {
            lifecycle_store
                .read_record(run_or_cook_id)
                .ok()
                .as_ref()
                .and_then(super::cook_recovery::recorded_delivery_blocker)
                .filter(|blocker| {
                    blocker.recovery_step() == Some(super::CookRecoveryStep::Reverify)
                })
        })
        .flatten();
    let scope = if request.partial {
        RecoveryScope::Partial(tracker)
    } else if let Some(evidence) = request
        .evidence
        .as_deref()
        .filter(|_| target_blocker.is_none())
    {
        if evidence.trim().is_empty() {
            return Err(Error::validation_invalid_argument(
                "evidence",
                "operator-verified publication requires non-empty evidence",
                None,
                None,
            ));
        }
        RecoveryScope::OperatorAccepted(evidence)
    } else {
        RecoveryScope::Recorded
    };
    let explicit_scope = !matches!(scope, RecoveryScope::Recorded);
    let exact_run;
    let run_or_cook_id = if matches!(scope, RecoveryScope::OperatorAccepted(_)) {
        exact_run = super::cook_recipe::resolve_cook_continuation_in_store(
            recipe_store,
            lifecycle_store,
            run_or_cook_id,
            &[],
        )?
        .run_id;
        exact_run.as_str()
    } else {
        run_or_cook_id
    };
    let review_form = &request.review_form;
    let (recipe, recovered_retry) = if recipe_store.recipe_exists(run_or_cook_id) {
        (recipe_store.load_recipe(run_or_cook_id)?, false)
    } else if let Some(recipe) = recipe_store.load_recipe_for_attempt(run_or_cook_id, None)? {
        (recipe, false)
    } else if let Some(recipe) = (!explicit_scope)
        .then(|| cook_recipe_for_retry_lineage(run_or_cook_id))
        .transpose()?
        .flatten()
    {
        (recipe, true)
    } else {
        return Err(Error::validation_invalid_argument(
            "run_or_cook_id",
            "recovery requires a durable Cook run",
            Some(run_or_cook_id.to_string()),
            None,
        ));
    };
    if let Some(form) = review_form {
        form.validate(title_policy_for_recipe(&recipe, run_or_cook_id))?;
    }
    let completed = if explicit_scope || recovered_retry {
        completed_finalization_receipt_for_run(run_or_cook_id)?
    } else {
        completed_finalization_receipt_for_recovery(&recipe, run_or_cook_id)?
    };
    if !explicit_scope {
        if let Some(receipt) = completed {
            return Ok(receipt);
        }
    }
    let run_id = if explicit_scope
        || recovered_retry
        || recipe
            .attempts
            .iter()
            .any(|attempt| attempt.run_id == run_or_cook_id)
    {
        run_or_cook_id.to_string()
    } else {
        review_form
            .as_ref()
            .and_then(|_| canonical_cook_candidate(&recipe.cook_id))
            .and_then(|candidate| candidate["run_id"].as_str().map(str::to_string))
            .or_else(|| canonical_cook_recovery_run_id(&recipe.cook_id))
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "run_or_cook_id",
                    "durable Cook has no canonical promotable candidate",
                    Some(run_or_cook_id.to_string()),
                    None,
                )
            })?
    };
    // A verified empty remediation is evidence about the already-applied
    // candidate, not a replacement candidate. Recover the source promotion so
    // an exact `--recover <remediation>` cannot hide that applied promotion.
    let run_id = substantive_source_for_empty_remediation(&recipe, &run_id).unwrap_or(run_id);
    if explicit_scope && run_id != run_or_cook_id {
        return Err(Error::validation_invalid_argument(
            "run_id",
            "publication receipt must bind to the exact candidate attempt",
            Some(run_id),
            None,
        ));
    }
    let timing_store = lifecycle_store
        .open_observation_initialized()
        .map_err(|error| {
            homeboy_core::log_status!("observe", "phase timing persistence failed: {}", error);
        })
        .ok();
    let _execution = timing_store.as_ref().map(|store| {
        store
            .phase_timer(&run_id)
            .into_guard("promote.recover.finalization")
    });
    if !explicit_scope {
        if let Some(receipt) =
            recover_verified_no_change_finalization(lifecycle_store, &recipe, &run_id, preflight)?
        {
            return Ok(receipt);
        }
    }
    let proof = super::candidate_proof::recovery_candidate_proof(
        &run_id,
        lifecycle_store,
        matches!(scope, RecoveryScope::OperatorAccepted(_)),
    )?;
    let promotion = &proof.promotion;
    // An operator who names the publication has read the diff; a moved-target
    // re-verification continues a publication that already passed this check.
    if reverification.is_none()
        && request.title.is_none()
        && request.review_form.is_none()
        && request.evidence.is_none()
        && supplied_review_form(&lifecycle_store.read_record(&run_id)?).is_none()
    {
        super::cook::refuse_unfinished_provider_candidate(
            lifecycle_store,
            &recipe.cook_id,
            &run_id,
        )?;
    }
    let mut options = super::cook_recipe::reconstruct_options_without_dispatcher(&recipe)?;
    use crate::agent_task_finalization::PublicationReverificationSkip;
    let reverification_skip = if let Some(blocker) = target_blocker {
        if !promotion.applied_with_passing_verdict()
            || run_id != run_or_cook_id
            || blocker.target_move.as_ref().is_some_and(|verdict| {
                promotion
                    .candidate
                    .as_ref()
                    .is_none_or(|candidate| candidate.candidate_sha != verdict.candidate_sha)
            })
        {
            return Err(Error::invalid_argument(
                "publish",
                "target re-verification must have been blocked for this exact green candidate",
            ));
        }
        match request.evidence.as_deref() {
            Some(evidence) if !evidence.trim().is_empty() => Some(
                PublicationReverificationSkip::OperatorEvidence(evidence.to_owned()),
            ),
            Some(_) => {
                return Err(Error::invalid_argument(
                    "evidence",
                    "operator evidence must not be empty",
                ))
            }
            None => Some(PublicationReverificationSkip::PrCi),
        }
    } else if request.verify_ci {
        return Err(Error::validation_invalid_argument("verify-ci", "deferring target verification to CI requires a green candidate with a recorded target verification environment failure", Some(run_id.clone()), Some(vec![format!("homeboy agent-task recover {}", homeboy_core::error::posix_quote_arg(&run_id))])));
    } else {
        None
    };
    let verify_ci = options.gates.verify_ci
        || matches!(
            reverification_skip,
            Some(PublicationReverificationSkip::PrCi)
        );
    // The operator's recovery `--title` is the operator title publication
    // already ranks first; the title policy still validates it.
    if let Some(title) = request
        .title
        .as_deref()
        .filter(|_| !explicit_scope)
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        options.finalization.title = title.to_string();
    }
    if recovered_retry {
        let verified_base = promotion.verified_base.as_ref().ok_or_else(|| {
            Error::validation_invalid_argument(
                "promotion.verified_base",
                "detached Cook retry recovery requires the typed base snapshot verified by promotion",
                Some(run_id.clone()),
                None,
            )
        })?;
        options.finalization.base = verified_base.base.clone();
        options.finalization.head = promotion.target.branch.clone();
    }
    // A supplied form replaces the agent's form whatever its state; the
    // agent's form is never consulted alongside it (#16441).
    let mut publish = |preflight, receipt: Option<&RecoveryPublicationReceipt>| {
        if let Some(value) = &completed {
            return Ok(value.clone());
        }
        let supplied_form = resolve_supplied_recovery_review_form(&run_id, review_form.clone())?;
        finalize(
            &run_id,
            &options,
            promotion,
            request.review_overrides.clone(),
            supplied_form.as_ref(),
            preflight,
            (receipt, reverification_skip.clone()),
        )
    };
    let result = if explicit_scope {
        partial_publication::prepare_publication_scope(
            &run_id,
            &recipe,
            request,
            preflight,
            scope,
            lifecycle_store,
            &proof,
            &mut publish,
        )
    } else {
        publish(preflight, None)
    };
    if !preflight {
        if let Some(url) = result
            .as_ref()
            .ok()
            .filter(|_| !explicit_scope && verify_ci)
            .and_then(|value| value["pr_url"].as_str())
        {
            super::cook_ci::save(
                recipe_store,
                &recipe.cook_id,
                &json!({
                    "cook_id": recipe.cook_id, "pr_url": url, "status": super::cook_ci::AWAITING_CI_PHASE,
                }),
            )?;
        }
        if let Err(error) = &result {
            if let Some(blocker) = super::CookDeliveryBlocker::from_target_move(error)
                .filter(|blocker| blocker.recovery_step().is_some())
            {
                lifecycle_store.record_cook_delivery_blocker(&run_id, blocker)?;
            }
        }
    }
    result
}

pub(super) fn reverify_cook_candidate(
    run_id: &str,
    inputs: &super::CookRegateInputs,
) -> Result<Value> {
    publish_cook_candidate(
        run_id,
        CookPublication::Reverify(inputs),
        &mut crate::agent_task_finalization::RealAgentTaskPrFinalizationBackend,
        CookStores {
            recipe: &super::CookRecipeStore::from_current_data_root()?,
            lifecycle: &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
        },
    )
}

fn resolve_supplied_recovery_review_form(
    run_id: &str,
    supplied: Option<AgentTaskSuppliedReviewForm>,
) -> Result<Option<AgentTaskSuppliedReviewForm>> {
    let record = agent_task_lifecycle::reconcile_status(run_id)?;
    let persisted = supplied_review_form(&record).cloned();
    match (supplied, persisted) {
        (Some(submitted), Some(existing)) if submitted != existing => Err(Error::validation_invalid_argument(
            "review_form",
            "recovery already has a different supplied review form receipt; retry with the recorded submission",
            Some(run_id.to_string()),
            None,
        )),
        (Some(submitted), _) => Ok(Some(submitted)),
        (None, Some(existing)) => Ok(Some(existing)),
        (None, None) => Ok(None),
    }
}

/// The review form recorded on a run outside its provider execution: an
/// operator's recovery form or the review continuation's (#20482).
pub(super) fn supplied_review_form(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<&AgentTaskSuppliedReviewForm> {
    let recorded = record.cook_delivery().recovery_review_form.as_ref()?;
    Some(&recorded.submission)
}

/// Record `submission` as the run's supplied review form. Publishing a form
/// already recorded (for example the review continuation's) keeps its
/// original provenance.
pub(super) fn persist_supplied_review_form(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    submission: &AgentTaskSuppliedReviewForm,
    promotion: &AgentTaskPromotionReport,
    options: &CookRequest,
    source: &str,
) -> Result<()> {
    let recorded = lifecycle_store.read_record(run_id)?;
    if supplied_review_form(&recorded) == Some(submission) {
        return Ok(());
    }
    lifecycle_store.record_recovery_review_form(
        run_id,
        &super::RecoveryReviewForm {
            submission: submission.clone(),
            provenance: serde_json::json!({
                "source": source,
                "run_id": run_id,
                "tree_sha": promotion.candidate.as_ref().map(|candidate| &candidate.tree_sha),
                "source_refs": options.workspace.source_refs,
                "deterministic_gates": promotion.deterministic_gates,
            }),
        },
    )
}

/// Resolve an ordinary durable retry back to the Cook attempt whose policy it
/// inherited. The retry remains the publication and gate-proof authority; the
/// ancestor recipe supplies only the immutable Cook finalization policy.
fn cook_recipe_for_retry_lineage(
    run_id: &str,
) -> Result<Option<super::cook_recipe::AgentTaskCookRecipe>> {
    const MAX_RETRY_LINEAGE_DEPTH: usize = 64;

    let mut current = run_id.to_string();
    let mut visited = BTreeSet::new();
    for _ in 0..MAX_RETRY_LINEAGE_DEPTH {
        if !visited.insert(current.clone()) {
            return Err(Error::validation_invalid_argument(
                "retry_of",
                "durable retry lineage contains a cycle",
                Some(run_id.to_string()),
                None,
            ));
        }
        let record = match agent_task_lifecycle::exact_record(&current) {
            Ok(record) => record,
            Err(_) if current == run_id => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(parent) = record.retry_of() else {
            return Ok(None);
        };
        if let Some(recipe) = super::cook_recipe::load_recipe_for_attempt(parent, None)? {
            return Ok(Some(recipe));
        }
        current = parent.to_string();
    }

    Err(Error::validation_invalid_argument(
        "retry_of",
        "durable retry lineage exceeds the supported depth",
        Some(run_id.to_string()),
        None,
    ))
}

/// Finalize a verified no-change Cook without routing it through patch publication.
/// The candidate is still re-read exactly: a no-change declaration authorizes no
/// publication only for the clean, bound candidate that deterministic gates checked.
fn recover_verified_no_change_finalization(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
    run_id: &str,
    preflight: bool,
) -> Result<Option<Value>> {
    let Some(promotion) = persisted_promotion_for_attempt(run_id)? else {
        return Ok(None);
    };
    if promotion.status != AgentTaskPromotionStatus::VerifiedNoChanges
        || !promotion.changed_files.is_empty()
    {
        return Ok(None);
    }
    let aggregate = agent_task_lifecycle::read_attempt_aggregate(run_id)?;
    let declaration = super::cook::intentional_no_change_from_aggregate(&aggregate).ok_or_else(|| {
        Error::validation_invalid_argument(
            "intentional_no_change",
            "verified no-change recovery requires the attempt's durable intentional-no-change declaration",
            Some(run_id.to_string()),
            None,
        )
    })?;
    let options = super::cook_recipe::reconstruct_options_without_dispatcher(recipe)?;
    let _verified_base = promotion
        .verified_base
        .as_ref()
        .filter(|base| base.base == options.finalization.base && !base.sha.trim().is_empty())
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "promotion.verified_base",
                "verified no-change recovery requires the Cook's declared immutable base snapshot",
                Some(run_id.to_string()),
                None,
            )
        })?;
    super::candidate_proof::candidate_gate_proof(run_id, &promotion)?;
    let selection = canonical_cook_candidate(&recipe.cook_id)
        .filter(|candidate| {
            candidate["incomplete"] != true && candidate["run_id"].as_str() == Some(run_id)
        })
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "run_or_cook_id",
                "verified no-change recovery requires the exact Cook-bound candidate",
                Some(run_id.to_string()),
                None,
            )
        })?;
    if selection["selected_task_id"].as_str() != Some(promotion.source.task_id.as_str()) {
        return Err(Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.source.task_id",
            "verified no-change recovery requires the promotion source task to match the Cook-bound candidate",
            Some(run_id.to_string()),
            None,
        ));
    }
    let expected: AgentTaskPromotionCandidate = serde_json::from_value(
        promotion
            .provenance
            .get("candidate")
            .cloned()
            .unwrap_or(Value::Null),
    )
    .map_err(|_| {
        Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.provenance.candidate",
            "verified no-change recovery requires a durable Git candidate fingerprint",
            Some(run_id.to_string()),
            None,
        )
    })?;
    let AgentTaskPromotionCandidate::Git { .. } = &expected else {
        return Err(Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.provenance.candidate",
            "verified no-change recovery requires a durable Git candidate fingerprint",
            Some(run_id.to_string()),
            None,
        ));
    };
    let path = promotion
        .provenance
        .pointer("/worktree_path")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_delivery.artifacts.promotion.provenance.worktree_path",
                "verified no-change recovery requires the verified candidate worktree path",
                Some(run_id.to_string()),
                None,
            )
        })?;
    let actual = candidate_fingerprint(path)?;
    if !verified_no_change_candidate_is_valid(&expected, &actual) {
        return Err(Error::validation_invalid_argument(
            "path",
            "verified no-change recovery requires the exact clean candidate checked by deterministic gates",
            Some(path.to_string()),
            None,
        ));
    }
    let receipt = json!({
        "schema": "homeboy/agent-task-cook-no-change-finalization/v1",
        "run_id": run_id,
        "status": "intentional_no_change_finalized",
        "disposition": "no_change_finalized",
        "publication": { "action": "none", "committed": false, "pushed": false, "published": false },
        "source_attempt": { "cook_id": recipe.cook_id, "run_id": run_id, "candidate": selection },
        "intentional_no_change": declaration,
        "gate_results": promotion.gate_outcome().gate_results,
    });
    // A completed receipt makes recovery idempotent without inventing a patch publication.
    if !preflight {
        lifecycle_store.supersede_continuation_cancellation(run_id)?;
        lifecycle_store.record_cook_finalization(run_id, receipt.clone())?;
    }
    Ok(Some(receipt))
}

fn verified_no_change_candidate_is_valid(
    expected: &AgentTaskPromotionCandidate,
    actual: &AgentTaskPromotionCandidate,
) -> bool {
    let AgentTaskPromotionCandidate::Git { fingerprint } = expected else {
        return false;
    };
    expected == actual && fingerprint.changed_files.is_empty()
}

#[cfg(test)]
mod no_change_recovery_tests {
    use super::*;

    fn candidate(head: &str, changed_files: &[&str]) -> AgentTaskPromotionCandidate {
        serde_json::from_value(json!({
            "kind": "git",
            "fingerprint": {
                "schema": "homeboy/agent-task-candidate-fingerprint/v2",
                "target_path": "/fixture",
                "head": head,
                "tree": "candidate-tree",
                "changed_files": changed_files
            }
        }))
        .expect("candidate fixture")
    }

    #[test]
    fn verified_no_change_candidate_requires_exact_clean_binding() {
        let bound = candidate("candidate-head", &[]);
        assert!(verified_no_change_candidate_is_valid(&bound, &bound,));

        assert!(!verified_no_change_candidate_is_valid(
            &candidate("candidate-head", &["dirty.rs"]),
            &candidate("candidate-head", &["dirty.rs"])
        ));
        assert!(!verified_no_change_candidate_is_valid(
            &bound,
            &candidate("different-head", &[])
        ));
        assert!(!verified_no_change_candidate_is_valid(
            &candidate("candidate-head", &[]),
            &serde_json::from_value(
                json!({ "kind": "non_git", "disposition": "not_a_git_worktree" })
            )
            .expect("unbound candidate fixture")
        ));
    }
}

pub(crate) fn canonical_cook_recovery_run_id(cook_id: &str) -> Option<String> {
    canonical_cook_recovery_run_id_with_stores(None, cook_id)
}

pub(crate) fn canonical_cook_recovery_run_id_with_stores(
    stores: Option<(
        &super::cook_recipe::CookRecipeStore,
        &agent_task_lifecycle::AgentTaskLifecycleStore,
    )>,
    cook_id: &str,
) -> Option<String> {
    let candidate = stores
        .and_then(|(_, lifecycle)| canonical_cook_candidate_in_store(lifecycle, cook_id))
        .or_else(|| {
            stores
                .is_none()
                .then(|| canonical_cook_candidate(cook_id))
                .flatten()
        })
        .filter(|candidate| candidate["incomplete"] != true)?;
    let source_run_id = candidate["run_id"].as_str()?.to_string();
    if source_run_id.is_empty() {
        return None;
    }
    Some(source_run_id)
}

fn substantive_source_for_empty_remediation(
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
    run_id: &str,
) -> Option<String> {
    let remediation = persisted_promotion_for_attempt(run_id).ok().flatten()?;
    if !is_empty_verified_remediation(&remediation) {
        return None;
    }
    let source_run_id = remediation
        .provenance
        .pointer("/cook_follow_up/source_run_id")
        .and_then(Value::as_str)?;
    if !recipe
        .attempts
        .iter()
        .any(|attempt| attempt.run_id == source_run_id)
        || canonical_cook_candidate(&recipe.cook_id)
            .and_then(|candidate| candidate["run_id"].as_str().map(str::to_string))
            .as_deref()
            != Some(source_run_id)
    {
        return None;
    }
    persisted_promotion_for_attempt(source_run_id)
        .ok()
        .flatten()
        .filter(|promotion| {
            promotion.status == AgentTaskPromotionStatus::Applied
                && !promotion.changed_files.is_empty()
        })?;
    Some(source_run_id.to_string())
}

fn is_empty_verified_remediation(promotion: &AgentTaskPromotionReport) -> bool {
    promotion.status == AgentTaskPromotionStatus::VerifiedNoChanges
        && promotion.changed_files.is_empty()
        && promotion
            .provenance
            .pointer("/cook_follow_up/source_run_id")
            .and_then(Value::as_str)
            .is_some_and(|run_id| !run_id.is_empty())
}

fn completed_finalization_receipt_for_recovery(
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
    run_or_cook_id: &str,
) -> Result<Option<Value>> {
    if run_or_cook_id == recipe.cook_id {
        let selected_candidate = canonical_cook_candidate(&recipe.cook_id);
        if selected_candidate.is_some() {
            let receipt = canonical_candidate_finalization(selected_candidate.as_ref(), None, None);
            return Ok(receipt.filter(cook_finalization_is_pr_receipt));
        }
    }
    let run_ids = if recipe
        .attempts
        .iter()
        .any(|attempt| attempt.run_id == run_or_cook_id)
    {
        vec![run_or_cook_id]
    } else {
        recipe
            .attempts
            .iter()
            .rev()
            .map(|attempt| attempt.run_id.as_str())
            .collect()
    };
    for run_id in run_ids {
        if let Some(receipt) = completed_finalization_receipt_for_run(run_id)? {
            return Ok(Some(receipt));
        }
    }
    Ok(None)
}

fn completed_finalization_receipt_for_run(run_id: &str) -> Result<Option<Value>> {
    let record = agent_task_lifecycle::reconcile_status(run_id)?;
    let Some(value) = recorded_finalization_receipt(record.cook_delivery()) else {
        return Ok(None);
    };
    if value["status"].as_str() == Some("intentional_no_change_finalized") {
        return Ok(Some(value.clone()));
    }
    if !cook_finalization_is_pr_receipt(value) {
        return Ok(None);
    }
    Ok(Some(value.clone()))
}

fn cook_review_dossier_with_stores_and_review_form(
    store: &super::cook_recipe::CookRecipeStore,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    options: &CookRequest,
    promotion: &AgentTaskPromotionReport,
    successful_run_id: &str,
    review_form: Option<&AgentTaskSuppliedReviewForm>,
    receipt: Option<&RecoveryPublicationReceipt>,
    allow_incomplete_review: bool,
) -> Result<(AgentTaskReviewDossier, Option<String>)> {
    // A form-only run owns reviewer metadata but carries forward the durable
    // gate proof while its authenticated source owns candidate scope.
    let terminal_promotion = promotion;
    let source_run_id = terminal_promotion
        .provenance
        .pointer("/cook_follow_up/source_run_id")
        .and_then(Value::as_str);
    // The source attempt's persisted promotion must exist; it owns the
    // candidate scope a form-only continuation carries forward.
    source_run_id
        .map(|run_id| {
            persisted_promotion_for_attempt_in_store(lifecycle_store, run_id)?.ok_or_else(|| {
                Error::validation_invalid_argument(
                    "promotion.provenance.cook_follow_up.source_run_id",
                    "form-only finalization requires its source attempt's persisted promotion",
                    Some(run_id.to_string()),
                    None,
                )
            })
        })
        .transpose()?;
    // A form-only continuation carries its source's normalized gate proof.
    // The terminal record is therefore the durable reviewer-proof boundary.
    let verification_promotion = terminal_promotion;
    let gate_count = verification_promotion.gate_results.len();
    let title_policy =
        crate::agent_task_review_dossier::PrTitlePolicy::from_plan(&options.identity.initial_plan);
    // Every reviewer-visible verification line derives from a passed, visible
    // gate bound to the promoted candidate; without one there is nothing to show.
    let infrastructure_acceptance =
        infrastructure_acceptance(lifecycle_store, successful_run_id, promotion, receipt)?;
    let gap = draft_publication_gap(
        lifecycle_store,
        successful_run_id,
        promotion,
        review_form.is_some(),
        title_policy,
    )?;

    let terminal_form = match review_form {
        Some(form) => {
            if gap.is_none() && options.finalization.title.is_empty() {
                form.form.validate(title_policy)?;
            }
            form.form.clone()
        }
        None if gap.is_some() => {
            let aggregate = lifecycle_store.read_aggregate(successful_run_id)?;
            super::cook::review_form_from_aggregate(&aggregate)
                .ok()
                .flatten()
                .unwrap_or(serde_json::from_value(json!({"summary": ""}))?)
        }
        None => review_form_for_finalization_in_store(
            lifecycle_store,
            successful_run_id,
            title_policy,
            receipt,
            allow_incomplete_review,
        )?,
    };
    let verified_commands = if gap.is_some() {
        crate::agent_task_review_dossier::verified_commands_from_promotion(verification_promotion)
    } else {
        terminal_form.verify_against_promotion(verification_promotion)?
    };
    let out_of_scope_changes = remediation_out_of_scope_changes(
        lifecycle_store,
        source_run_id.unwrap_or(successful_run_id),
        terminal_promotion,
    );
    let lineage = cook_ai_lineage_with_stores(store, lifecycle_store, options, successful_run_id)?;
    // A supplied or form-only review describes the whole candidate. For an
    // implementation remediation, preserve the framing of the patch it extends.
    let mut publication_form = terminal_form.clone();
    if review_form.is_none() && source_run_id.is_none() {
        merge_contribution_forms(
            lifecycle_store,
            &lineage.prior_run_ids,
            title_policy,
            &mut publication_form,
        );
    }
    // Historical framing cannot replace the terminal attempt's required title.
    let title = terminal_form.specific_title().map(|title| {
        if title_policy.accepts(title) {
            publication_form.pr_title.clone()
        } else {
            title.to_string()
        }
    });
    let record = lifecycle_store.read_record(successful_run_id)?;
    let operator_verified = RecoveryPublicationReceipt::acceptance(receipt, &record)
        .map(|attestation| &attestation.promotion)
        == serde_json::to_value(promotion).ok().as_ref();
    let repro = if operator_verified && promotion.applied_with_passing_verdict() {
        crate::agent_task_review_dossier::AgentTaskReviewRepro::OperatorVerified
    } else {
        super::cook_repro::candidate_repro_verdict(
            &options.gates.repro,
            // Candidate gating requires a recorded reproducing base result.
            super::cook_repro::recorded_repro_base_evidence(
                lifecycle_store,
                &options.identity.cook_id,
            )
            .as_ref(),
            verification_promotion,
        )
    };
    let mut evidence: Vec<AgentTaskReviewEvidence> = terminal_form
        .evidence
        .iter()
        .cloned()
        .map(AgentTaskReviewEvidence::for_reviewers)
        .collect();
    if let Some(files) = promotion.provenance["lint_formatting_files"].as_array() {
        let files = files.iter().filter_map(Value::as_str).collect::<Vec<_>>();
        evidence.push(AgentTaskReviewEvidence::new(
            format!(
                "Homeboy applied formatting before re-running the gates: {}.",
                files.join(", ")
            ),
            None,
        ));
    }
    if let Some(candidate) = promotion
        .candidate
        .as_ref()
        .filter(|candidate| candidate.excluded_dependency_paths > 0)
    {
        evidence.push(AgentTaskReviewEvidence::new(
            format!(
                "Candidate capture excluded {} unchanged dependency setup paths.",
                candidate.excluded_dependency_paths
            ),
            None,
        ));
    }
    if let Ok(recipe) = store.load_recipe(&options.identity.cook_id) {
        if let Some(amendments) = recipe.gate_policy["amendments"].as_array() {
            evidence.extend(amendments.iter().map(|amendment| {
                use homeboy_core::redaction::redact_string;

                // Redact before taking the excerpt so it cannot expose part of a secret.
                let reason = gate_evidence_excerpt(&redact_string(
                    amendment["reason"].as_str().unwrap_or_default(),
                ));
                let commands = redact_string(&format!(
                    "{} → {}",
                    amendment["old_commands"], amendment["new_commands"],
                ));
                AgentTaskReviewEvidence::new(
                    format!(
                        "Gate-policy amendment ({}; {reason}): {commands}",
                        amendment["recorded_at"].as_str().unwrap_or_default(),
                    ),
                    None,
                )
            }));
        }
    }
    for steer in super::cook_steers(lifecycle_store, &options.identity.cook_id) {
        let field = |key: &str| steer[key].as_str().unwrap_or_default();
        evidence.push(AgentTaskReviewEvidence::new(
            format!(
                "Cook steer on {} at {} by {} ({}; {}; SHA-256 `{}`).",
                field("run_id"),
                field("timestamp"),
                field("author"),
                field("state"),
                field("delivery_mode"),
                field("content_sha256")
            ),
            None,
        ));
    }
    if let Some(form) = review_form {
        evidence.push(AgentTaskReviewEvidence::new(
            format!(
                "Review form provenance: supplied by {} using {} ({}) rather than a recorded provider outcome.",
                form.operator, form.tool, form.model
            ),
            None,
        ));
    }
    let partial = RecoveryPublicationReceipt::partial(receipt, Some(&record));
    if let Some(partial) = partial {
        evidence.push(AgentTaskReviewEvidence::new(
            format!(
                "Partial delivery. Remaining scope: {}",
                terminal_form.incomplete_reason
            ),
            Some(partial.source.clone()),
        ));
    }
    // Form-only continuations may substitute the implementation promotion for
    // candidate metadata; the persisted terminal record remains recovery proof.
    if let Some(replacement) = lifecycle_store
        .read_record(successful_run_id)
        .ok()
        .and_then(|record| {
            recorded_promotion_history(record.cook_delivery())
                .ok()
                .flatten()
                .and_then(|promotions| {
                    promotions.iter().rev().find_map(|promotion| {
                        promotion
                            .pointer("/provenance/replacement_gate_proof")
                            .cloned()
                    })
                })
        })
    {
        if let Some(override_receipt) = replacement.get("operator_override") {
            evidence.push(gate_override_evidence(override_receipt, "External proof"));
        } else {
            let original_gates = replacement["original_history"]["deterministic_gate_count"]
                .as_u64()
                .unwrap_or_default();
            evidence.extend([
                // The durable record is operator-only. Keep this reviewer-facing
                // provenance as text so `enrich_dossier` does not remove it.
                AgentTaskReviewEvidence::new(
                    format!(
                        "Recovery retained {original_gates} infrastructure-invalid gate record(s)."
                    ),
                    None,
                ),
                AgentTaskReviewEvidence::new(
                    format!("Replacement proof covers {gate_count} gate(s)."),
                    None,
                ),
                AgentTaskReviewEvidence::new(
                    "Replacement verification authorized by operator.",
                    None,
                ),
            ]);
        }
    }
    if let Some(acceptance) = infrastructure_acceptance {
        evidence.push(gate_override_evidence(
            &json!(acceptance),
            "Infrastructure waiver",
        ));
    }
    // A form with a publication gap (missing, invalid, or failed gates) has no
    // verdict that can prove the task (#18931).
    let completion = if gap.is_none() {
        terminal_form.completion
    } else {
        None
    };
    let mut summary = publication_form.summary;
    if allow_incomplete_review {
        if let Some(reason) = terminal_form.incomplete_reason() {
            summary.push_str(&format!(
                " The agent reported the task incomplete: {reason}"
            ));
        }
    }
    let mut what_changed = publication_form.what_changed;
    if let Some(gap) = gap.filter(|_| review_form.is_none()) {
        let missing_summary = summary.trim().is_empty();
        if missing_summary {
            summary = gap;
        } else {
            summary.push_str(&format!(" {gap}"));
        }
        if what_changed.iter().all(|line| line.trim().is_empty()) {
            let framing = publication_framing(&options.identity.initial_plan);
            what_changed = vec![framing.clone()];
            if missing_summary {
                summary = format!("{framing}. {summary}");
            }
        }
    }
    // Use durable timestamps so re-rendering preserves the Cook wall time.
    // Missing records or invalid timestamps must never block finalization.
    let cook_seconds = (|| {
        let mut attempts = store.load_recipe(&options.identity.cook_id).ok()?.attempts;
        attempts.sort_by_key(|attempt| attempt.attempt);
        let first = lifecycle_store
            .read_record(&attempts.first()?.run_id)
            .ok()?;
        let successful = lifecycle_store.read_record(successful_run_id).ok()?;
        let start = chrono::DateTime::parse_from_rfc3339(&first.submitted_at).ok()?;
        let end = chrono::DateTime::parse_from_rfc3339(
            successful
                .updated_at
                .as_deref()
                .unwrap_or(&successful.submitted_at),
        )
        .ok()?;
        let span = end.signed_duration_since(start);
        if span < chrono::Duration::zero() {
            return None;
        }
        u64::try_from(span.num_seconds()).ok()
    })();
    let dossier = AgentTaskReviewDossier {
        schema: "homeboy/agent-task-review-dossier/v1".to_string(),
        summary,
        what_changed,
        how_to_test: Vec::new(),
        // Deterministic evidence: orchestrator-owned. Each candidate-bound
        // gate renders once from `verified_commands`; `evidence` carries only
        // provenance that changes how a reviewer should read the result.
        evidence,
        verified_commands,
        cook_run: Some(AgentTaskReviewCookRun {
            cook_id: options.identity.cook_id.clone(),
            attempt_run_id: successful_run_id.to_string(),
        }),
        failed_gates: promotion
            .deterministic_gates
            .iter()
            .filter(|gate| gate.status == crate::agent_task_gate::AgentTaskGateStatus::Failed)
            .map(|gate| {
                let output = crate::agent_task_review_dossier::plain_text(&format!(
                    "{}\n{}",
                    gate.stdout, gate.stderr
                ));
                let lines = output.lines().collect::<Vec<_>>();
                crate::agent_task_review_dossier::AgentTaskReviewFailedGate {
                    command: (gate.visibility
                        == crate::agent_task_gate::AgentTaskGateVisibility::Visible)
                        .then(|| gate.invocation().ok())
                        .flatten()
                        .map(|invocation| invocation.reviewer_command())
                        .unwrap_or_else(|| gate.id.clone()),
                    label: gate.label.clone(),
                    elapsed_ms: gate.verdict.as_ref().map(|verdict| verdict.elapsed_ms),
                    output_tail: lines[lines.len().saturating_sub(40)..].join("\n"),
                }
            })
            .collect(),
        // Finalization settles this from the recipe for every publication.
        gate_output_withheld_by: None,
        self_review: recorded_self_review(lifecycle_store, successful_run_id, promotion),
        changed_public_contracts: Vec::new(),
        public_contract_evidence: None,
        verified_base: None,
        ai_assistance: AgentTaskReviewAiAssistance {
            // Deterministic: the orchestrator knows whether/what tool+model ran,
            // and attributes Homeboy as the harness that drove the change.
            used: true,
            tool: lineage.runtime,
            agent: lineage.agent,
            model: lineage.model,
            cook_seconds,
            contribution: terminal_form.used_for.clone(),
        },
        source_relationships: Vec::new(),
        template_checks: terminal_form.template_checks.clone(),
        overrides: Vec::new(),
        out_of_scope_changes,
        repro: Some(repro),
        // The task checklist from the admission snapshot is the delivery
        // contract: an item the form leaves unreported is not delivered (#18900).
        delivery: crate::agent_task_review_dossier::delivery_checklist::reconcile_delivery(
            &options
                .identity
                .initial_plan
                .tasks
                .first()
                .map(crate::agent_task_review_dossier::delivery_checklist::request_delivery_items)
                .unwrap_or_default(),
            &if partial.is_some() {
                let mut delivery = publication_form.delivery;
                delivery.push(serde_json::from_value(json!({
                    "item": "Remaining scope",
                    "status": "not_delivered",
                    "reason": terminal_form.incomplete_reason,
                }))?);
                delivery
            } else {
                publication_form.delivery
            },
        )
        .into_iter()
        .map(|mut item| {
            if operator_verified {
                item.status = homeboy_control_plane_contract::CookDeliveryItemStatus::Delivered;
                item.reason = None;
            }
            item
        })
        .collect(),
        completion,
    };
    Ok((dossier, title))
}

/// Files the candidate-producing remediation attempt changed outside its
/// dispatched `remediation_scope`: the original candidate's files plus the
/// conflict or gate-failure paths it was asked to fix (#17651). A first
/// attempt carries no scope and has nothing out of scope.
pub(super) fn remediation_out_of_scope_changes(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    candidate_run_id: &str,
    promotion: &AgentTaskPromotionReport,
) -> Vec<String> {
    let Some(scope) = lifecycle_store
        .read_controller_plan(candidate_run_id)
        .ok()
        .and_then(|plan| plan.tasks.into_iter().next())
        .and_then(|task| {
            task.inputs
                .pointer("/cook_loop/remediation_scope")
                .and_then(Value::as_array)
                .map(|paths| {
                    paths
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<std::collections::BTreeSet<_>>()
                })
        })
    else {
        return Vec::new();
    };
    normalized_changed_files(&promotion.changed_files)
        .into_iter()
        .filter(|file| !scope.contains(file))
        .collect()
}

struct CookAiLineage {
    prior_run_ids: Vec<String>,
    agent: Option<String>,
    runtime: String,
    model: String,
}

struct CookContribution {
    run_id: String,
    execution: crate::execution_provenance::ExecutionProvenance,
}

struct CookContributionSource {
    run_id: String,
    task_id: String,
    patch_sha256: String,
}

fn concrete_provider_model(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .filter(|model| {
            !matches!(
                model.to_ascii_lowercase().as_str(),
                "not recorded" | "unknown" | "ai-assisted" | "ai assisted"
            )
        })
        .map(str::to_string)
}

pub(super) fn selected_outcome_for_attempt_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<crate::agent_task::AgentTaskOutcome> {
    let aggregate = lifecycle_store.read_aggregate(run_id)?;
    aggregate
        .selected_outcome()
        .cloned()
        .or_else(|| {
            (aggregate.outcomes.len() == 1)
                .then(|| aggregate.outcomes.first())
                .flatten()
                .cloned()
        })
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "Cook lineage attempt has no selected provider outcome",
                Some(run_id.to_string()),
                None,
            )
        })
}

fn cook_attempt_execution_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<crate::execution_provenance::ExecutionProvenance> {
    let plan = lifecycle_store.read_controller_plan(run_id)?;
    let record = lifecycle_store.read_record(run_id)?;
    // `candidate_adoption_recovery_outcome` only recognizes its own narrow set
    // of authenticated recovery markers (an expired preacceptance handoff with
    // no runner job ever recorded, or a specific pre-execution failure
    // phase). A historical source attempt can be a genuine never-executed
    // orphan through a path that helper does not cover — e.g. a lab handoff
    // that was dispatched (recording a runner job id) and only later expired
    // — while still having produced no outcome evidence at all. A single
    // field like `provider_executions_consumed == 0` is not a safe stand-in
    // by itself: plenty of legitimately-executed fixtures never bump that
    // counter. Require the same durable absence-of-evidence combination
    // `candidate_adoption_recovery_outcome`'s own expired-handoff branch
    // checks (minus its narrower runner-job-id requirement) before treating
    // this attempt as never having produced a real outcome, so an attempt
    // that genuinely executed keeps reading its authoritative outcome
    // (homeboy#15005).
    let never_executed = record.totals.is_none()
        && record.artifact_refs.is_empty()
        && record.provider_handles().is_empty()
        && record.latest_executor_evidence().is_none()
        && record.provider_executions_consumed() == 0;
    let described_task = plan
        .tasks
        .iter()
        .find(|task| {
            agent_task_lifecycle::candidate_adoption_recovery_outcome(&record, task).is_some()
        })
        .or_else(|| never_executed.then(|| plan.tasks.first()).flatten());
    if let Some(task) = described_task {
        if task.executor.backend.trim().is_empty() {
            return Err(Error::validation_invalid_argument(
                "provider_tool",
                "Cook lineage attempt has no dispatched provider tool",
                Some(run_id.to_string()),
                None,
            ));
        }
        // Never executed: disclose the dispatched route from the plan alone.
        return Ok(crate::execution_provenance::ExecutionProvenance {
            tool: task.executor.backend.clone(),
            route: task.executor.model().unwrap_or_default().to_string(),
            served_models: Vec::new(),
        });
    }
    let outcome = selected_outcome_for_attempt_in_store(lifecycle_store, run_id)?;
    if !plan
        .tasks
        .iter()
        .any(|task| task.task_id == outcome.task_id)
    {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.attempts",
            "Cook lineage outcome does not match a task in its durable execution plan",
            Some(run_id.to_string()),
            None,
        ));
    }
    Ok(crate::execution_provenance::execution_provenance(&record))
}

fn cook_contribution_source(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Option<CookContributionSource>> {
    let plan = lifecycle_store.read_controller_plan(run_id)?;
    let outcome = selected_outcome_for_attempt_in_store(lifecycle_store, run_id)?;
    let task = plan
        .tasks
        .iter()
        .find(|task| task.task_id == outcome.task_id)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "Cook lineage outcome does not match a task in its durable execution plan",
                Some(run_id.to_string()),
                None,
            )
        })?;
    let provenance = &task.inputs["cook_loop"]["artifact_provenance"];
    // A follow-up of an attempt that produced no candidate records the source
    // run with a null tree: there is nothing to bind, so the chain ends here
    // and this attempt's own candidate is the contribution.
    if provenance.is_null() || provenance["source_candidate_tree_sha"].is_null() {
        return Ok(None);
    }
    let source = CookContributionSource {
        run_id: provenance["source_run_id"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        task_id: provenance["source_task_id"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        patch_sha256: provenance["source_candidate_tree_sha"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    };
    if source.run_id.is_empty() || source.task_id.is_empty() || source.patch_sha256.is_empty() {
        return Err(Error::validation_invalid_argument(
            "cook_loop.artifact_provenance",
            "Cook contribution source binding is incomplete",
            Some(run_id.to_string()),
            None,
        ));
    }
    Ok(Some(source))
}

fn exact_promotion_for_contribution(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskPromotionReport> {
    let record = lifecycle_store.read_record(run_id)?;
    let value = recorded_promotion_report(record.cook_delivery())?.ok_or_else(|| {
        Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion",
            "Cook contribution source has no persisted promotion",
            Some(run_id.to_string()),
            None,
        )
    })?;
    let promotion: AgentTaskPromotionReport = serde_json::from_value(value).map_err(|error| {
        Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion",
            format!("persisted Cook contribution promotion is invalid: {error}"),
            Some(run_id.to_string()),
            None,
        )
    })?;
    if promotion.source.run_id.as_deref() != Some(run_id) {
        return Err(Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.source.run_id",
            "persisted Cook contribution promotion belongs to another attempt",
            Some(run_id.to_string()),
            None,
        ));
    }
    Ok(promotion)
}

fn substantive_contribution_chain(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    attempts: &[super::AgentTaskCookRecipeAttempt],
    terminal_run_id: &str,
) -> Result<Vec<CookContribution>> {
    let positions = attempts
        .iter()
        .enumerate()
        .map(|(index, attempt)| (attempt.run_id.as_str(), index))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut contributions = Vec::new();
    let mut current_run_id = terminal_run_id.to_string();
    // A Homeboy-verified no-change attempt still materializes the baseline its
    // follow-up runs in, so it is a provenance link, but it authored nothing
    // and is never disclosed as a contribution (#15923).
    let mut current_contributes = true;
    let mut visited = std::collections::BTreeSet::new();
    loop {
        if !visited.insert(current_run_id.clone()) {
            return Err(Error::validation_invalid_argument(
                "cook_loop.artifact_provenance",
                "Cook contribution lineage contains a cycle",
                Some(current_run_id),
                None,
            ));
        }
        let current_position =
            positions
                .get(current_run_id.as_str())
                .copied()
                .ok_or_else(|| {
                    Error::validation_invalid_argument(
                        "cook_recipe.attempts",
                        "Cook contribution is absent from the persisted recipe",
                        Some(current_run_id.clone()),
                        None,
                    )
                })?;
        if current_contributes {
            let execution = cook_attempt_execution_in_store(lifecycle_store, &current_run_id)?;
            contributions.push(CookContribution {
                run_id: current_run_id.clone(),
                execution,
            });
        }
        let source = cook_contribution_source(lifecycle_store, &current_run_id)?;
        let Some(source) = source else {
            break;
        };
        let source_position = positions
            .get(source.run_id.as_str())
            .copied()
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "cook_loop.artifact_provenance.source_run_id",
                    "Cook contribution source is absent from the persisted recipe",
                    Some(source.run_id.clone()),
                    None,
                )
            })?;
        if source_position >= current_position {
            return Err(Error::validation_invalid_argument(
                "cook_loop.artifact_provenance.source_run_id",
                "Cook contribution source must precede its consumer",
                Some(source.run_id),
                None,
            ));
        }
        let source_promotion = exact_promotion_for_contribution(lifecycle_store, &source.run_id)?;
        let source_contributes = source_promotion.status.patch_promoted();
        if !(source_contributes
            || verified_no_change_link(lifecycle_store, &source.run_id, &source_promotion)?)
            || source_promotion.source.task_id.as_str() != source.task_id.as_str()
            || source_promotion
                .candidate
                .as_ref()
                .map(|candidate| candidate.tree_sha.as_str())
                != Some(source.patch_sha256.as_str())
        {
            return Err(Error::validation_invalid_argument(
                "cook_loop.artifact_provenance",
                "Cook contribution source binding does not match its persisted promotion",
                Some(source.run_id),
                None,
            ));
        }
        current_run_id = source.run_id;
        current_contributes = source_contributes;
    }
    contributions.reverse();
    Ok(contributions)
}

/// A source attempt Homeboy proved changed nothing: its persisted promotion
/// promoted no patch and its selected outcome carries Homeboy's unchanged
/// checkout proof. Its follow-up still binds to it because its promotion owns
/// the retry baseline, so the chain passes through it to its own source.
fn verified_no_change_link(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    promotion: &AgentTaskPromotionReport,
) -> Result<bool> {
    if promotion.status != AgentTaskPromotionStatus::Gate(GateVerdict::NoChanges)
        || !promotion.changed_files.is_empty()
    {
        return Ok(false);
    }
    let outcome = selected_outcome_for_attempt_in_store(lifecycle_store, run_id)?;
    Ok(outcome.task_id == promotion.source.task_id && outcome.is_verified_unchanged_attempt())
}

/// Fold only attempts whose patches are proven to feed the final candidate.
/// Earlier prose can describe a patch that failed gates, so it contributes
/// framing, not completion, verification evidence, or reviewer attestations.
fn merge_contribution_forms(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    prior_run_ids: &[String],
    title_policy: crate::agent_task_review_dossier::PrTitlePolicy,
    terminal: &mut crate::agent_task_review_dossier::AiFilledReviewForm,
) {
    use crate::agent_task_review_dossier::{delivery_checklist, AiFilledReviewForm};

    let mut title = None;
    let mut summaries = Vec::new();
    let mut changes = Vec::new();
    let mut delivery = Vec::new();
    for run_id in prior_run_ids {
        let Ok(outcome) = selected_outcome_for_attempt_in_store(lifecycle_store, run_id) else {
            continue;
        };
        let Ok(Some(form)) = AiFilledReviewForm::from_outcome_outputs(&outcome.outputs) else {
            continue;
        };
        // Missing or malformed historical metadata must not block publication.
        if form.validate(title_policy).is_err() {
            continue;
        }
        title.get_or_insert(form.pr_title);
        if !summaries.contains(&form.summary) {
            summaries.push(form.summary);
        }
        for change in form.what_changed {
            if !changes.contains(&change) {
                changes.push(change);
            }
        }
        delivery_checklist::merge_delivery(&mut delivery, form.delivery);
    }
    let Some(title) = title else { return };
    terminal.pr_title = title;
    let summary = std::mem::take(&mut terminal.summary);
    if !summary.is_empty() && !summaries.contains(&summary) {
        summaries.push(summary);
    }
    terminal.summary = summaries.join(" ");
    for change in std::mem::take(&mut terminal.what_changed) {
        if !changes.contains(&change) {
            changes.push(change);
        }
    }
    terminal.what_changed = changes;
    delivery_checklist::merge_delivery(&mut delivery, std::mem::take(&mut terminal.delivery));
    terminal.delivery = delivery;
}

fn substantive_lineage(
    contributions: Vec<CookContribution>,
    agent: Option<String>,
) -> Result<CookAiLineage> {
    let Some(terminal) = contributions.last() else {
        return Err(Error::internal_unexpected(
            "substantive Cook lineage has no authenticated contribution",
        ));
    };
    if contributions.len() == 1 {
        return Ok(CookAiLineage {
            prior_run_ids: Vec::new(),
            agent,
            runtime: terminal.execution.runtime().to_string(),
            model: terminal.execution.model_disclosure(),
        });
    }
    let mut runtimes = Vec::new();
    let mut models = Vec::new();
    for (index, contribution) in contributions.iter().enumerate() {
        let role = format!("Implementation {}", index + 1);
        let runtime = contribution.execution.runtime();
        let model = contribution.execution.model_disclosure();
        runtimes.push(format!(
            "{role}: {}",
            if runtime.is_empty() {
                "not recorded"
            } else {
                runtime
            }
        ));
        models.push(format!("{role}: {model}"));
    }
    Ok(CookAiLineage {
        prior_run_ids: contributions[..contributions.len() - 1]
            .iter()
            .map(|contribution| contribution.run_id.clone())
            .collect(),
        agent,
        runtime: runtimes.join("; "),
        model: models.join("; "),
    })
}

fn cook_ai_lineage_with_stores(
    store: &super::cook_recipe::CookRecipeStore,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    options: &CookRequest,
    successful_run_id: &str,
) -> Result<CookAiLineage> {
    let recipe = store.load_recipe(&options.identity.cook_id)?;
    let mut attempts = recipe.attempts;
    attempts.sort_by_key(|attempt| attempt.attempt);
    let terminal_index = match attempts
        .iter()
        .position(|attempt| attempt.run_id == successful_run_id)
    {
        Some(index) => index,
        None if retry_descends_from_recipe(lifecycle_store, &attempts, successful_run_id)? => {
            let attempt = attempts
                .iter()
                .map(|attempt| attempt.attempt)
                .max()
                .unwrap_or_default()
                .saturating_add(1);
            attempts.push(super::cook_recipe::AgentTaskCookRecipeAttempt {
                attempt,
                run_id: successful_run_id.to_string(),
                plan: agent_task_lifecycle::load_plan_in_store(lifecycle_store, successful_run_id)?,
                // In-memory only: orders the lineage chain, never persisted.
                lineage: None,
            });
            attempts.len() - 1
        }
        None => {
            return Err(Error::validation_invalid_argument(
                "successful_run_id",
                "finalizing Cook run is absent from its persisted recipe lineage",
                Some(successful_run_id.to_string()),
                None,
            ));
        }
    };
    attempts.truncate(terminal_index + 1);
    // Publication options may point to a retry. Attribute the caller of the
    // original submission, not the worker or operator that resumed it.
    let agent = attempts[0].plan.metadata["client_context"]["agent"]
        .as_str()
        .map(str::to_string);
    substantive_lineage(
        substantive_contribution_chain(lifecycle_store, &attempts, successful_run_id)?,
        agent,
    )
}

fn retry_descends_from_recipe(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    attempts: &[super::cook_recipe::AgentTaskCookRecipeAttempt],
    run_id: &str,
) -> Result<bool> {
    const MAX_RETRY_LINEAGE_DEPTH: usize = 64;

    let recipe_runs = attempts
        .iter()
        .map(|attempt| attempt.run_id.as_str())
        .collect::<BTreeSet<_>>();
    let mut current = run_id.to_string();
    let mut visited = BTreeSet::new();
    for _ in 0..MAX_RETRY_LINEAGE_DEPTH {
        if !visited.insert(current.clone()) {
            return Err(Error::validation_invalid_argument(
                "retry_of",
                "durable retry lineage contains a cycle",
                Some(run_id.to_string()),
                None,
            ));
        }
        // Both retries and remediations are lineage edges (#15567).
        let parent = match attempts.iter().find(|attempt| attempt.run_id == current) {
            Some(attempt) => {
                super::cook_lineage::recipe_attempt_lineage(attempt).map(|edge| edge.source_run_id)
            }
            None => {
                super::cook_lineage::lifecycle_retry_parent_in_store(lifecycle_store, &current)?
            }
        };
        let Some(parent) = parent else {
            return Ok(false);
        };
        if recipe_runs.contains(parent.as_str()) {
            return Ok(true);
        }
        current = parent;
    }
    Err(Error::validation_invalid_argument(
        "retry_of",
        "durable retry lineage exceeds the supported depth",
        Some(run_id.to_string()),
        None,
    ))
}

/// Load and validate the AI-authored review form for a finalizing run.
///
/// Resolve the human-facing subject from the selected review form or declared issue title.
pub fn candidate_publication_title(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<String> {
    // The attempt's own plan declares its review-form title rule.
    let title_policy = agent_task_lifecycle::load_plan_in_store(store, run_id)
        .map(|plan| crate::agent_task_review_dossier::PrTitlePolicy::from_plan(&plan))
        .unwrap_or(crate::agent_task_review_dossier::PrTitlePolicy::ConventionalCommit);
    if let Ok(form) =
        review_form_for_finalization_in_store(store, run_id, title_policy, None, false)
    {
        return Ok(form.pr_title);
    }
    let recipe = super::load_recipe_for_attempt(run_id, None)?;
    let plan = agent_task_lifecycle::load_plan_in_store(store, run_id).ok();
    let recorded_form = store.read_aggregate(run_id).ok().and_then(|aggregate| {
        super::cook::review_form_from_aggregate(&aggregate)
            .ok()
            .flatten()
    });
    let operator = recipe
        .as_ref()
        .and_then(|recipe| recipe.finalization["title"].as_str())
        .filter(|title| !title.trim().is_empty());
    let agent = recorded_form
        .as_ref()
        .and_then(|form| form.specific_title());
    // Read the tracker only when the Cook recorded no title of its own.
    let tracker = (operator.is_none() && agent.is_none())
        .then(|| plan.as_ref().and_then(tracker_publication_title))
        .flatten();
    let goal = plan
        .as_ref()
        .and_then(|plan| plan.metadata["cook_goal"].as_str());
    // No placeholder: without a real title the candidate keeps its own
    // subject (#18129).
    if operator.is_none()
        && agent.is_none()
        && tracker.is_none()
        && goal.and_then(crate::agent_task::goal_headline).is_none()
    {
        return Err(Error::validation_invalid_argument(
            "candidate",
            "Cook has no publication title",
            None,
            None,
        ));
    }
    super::cook::draft_title(operator, agent, tracker.as_deref(), goal, title_policy)
}

/// Resolve tracker framing only when a task URL is available. Tracker outages
/// must not prevent publishing an otherwise authenticated candidate.
fn tracker_publication_title(plan: &crate::agent_task_scheduler::AgentTaskPlan) -> Option<String> {
    let url = plan
        .tasks
        .iter()
        .find_map(|task| task.workspace.task_url.as_deref())?;
    crate::agent_task::tracker_issue_title(url)
}

fn publication_framing(plan: &crate::agent_task_scheduler::AgentTaskPlan) -> String {
    tracker_publication_title(plan)
        .or_else(|| {
            plan.metadata["cook_goal"]
                .as_str()
                .and_then(crate::agent_task::goal_headline)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "Deliver candidate changes".to_string())
}

/// The PR-title rule a durable Cook declared on the attempt's review form
/// (falling back to its initial attempt).
fn title_policy_for_recipe(
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
    run_id: &str,
) -> crate::agent_task_review_dossier::PrTitlePolicy {
    recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == run_id)
        .or_else(|| recipe.attempts.first())
        .map(|attempt| crate::agent_task_review_dossier::PrTitlePolicy::from_plan(&attempt.plan))
        .unwrap_or(crate::agent_task_review_dossier::PrTitlePolicy::ConventionalCommit)
}

/// Ready publication requires a valid, publishable recorded form.
fn review_form_for_finalization_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    title_policy: crate::agent_task_review_dossier::PrTitlePolicy,
    receipt: Option<&RecoveryPublicationReceipt>,
    allow_incomplete_review: bool,
) -> Result<crate::agent_task_review_dossier::AiFilledReviewForm> {
    let outcome = selected_outcome_for_attempt_in_store(lifecycle_store, run_id)?;
    crate::agent_task_review_dossier::AiFilledReviewForm::from_outcome_outputs(&outcome.outputs)
        .and_then(|form| {
            let mut form = form.ok_or_else(|| {
                Error::validation_invalid_argument(
                    "review_form",
                    format!(
                        "cook finalization requires an AI-authored review form on run {run_id}; none was recorded. {}",
                        crate::agent_task_review_dossier::AiFilledReviewForm::requirement_feedback()
                    ),
                    None,
                    None,
                )
            })?;
            form.validate(title_policy)?;
            let record = lifecycle_store.read_record(run_id)?;
            if let Some(attestation) = RecoveryPublicationReceipt::acceptance(receipt, &record) {
                let promotion = persisted_promotion_for_attempt_in_store(lifecycle_store, run_id)?;
                if promotion.as_ref().is_some_and(|promotion| {
                    promotion.applied_with_passing_verdict()
                        && serde_json::to_value(promotion).ok().as_ref() == Some(&attestation.promotion)
                }) {
                    form.completion = Some(crate::agent_task_review_dossier::AiReviewCompletion::Complete);
                    form.incomplete_reason.clear();
                    form.evidence.extend(operator_acceptance_evidence(
                        &attestation.evidence,
                    ));
                }
            }
            if !allow_incomplete_review
                && RecoveryPublicationReceipt::partial(receipt, Some(&record)).is_none()
            {
                form.ensure_publishable()?;
            }
            Ok(form)
        })
        .map_err(|mut error| {
            error.message = format!(
                "{} For a green incomplete candidate, publish its remaining scope with `homeboy agent-task recover {run_id} --publish-partial`. A missing or invalid form can instead be supplied with `--review-form` and authorship inputs.",
                error.message
            );
            error
        })
}

/// Every field a Cook report is built from, named at the call site.
///
/// This is a struct input rather than a positional argument list because
/// `invocation_latest_run_id` is the field that decides whether the report —
/// and every recovery command derived from it — points at THIS invocation's
/// run or at some prior session's run recorded in the cross-invocation Cook
/// index. When it was an optional trailing positional argument, two call sites
/// silently passed `None` and reported a stale run id to the orchestrator. A
/// required named field makes that class of mistake a compile error.
#[non_exhaustive]
pub(crate) struct CookReportInput<'a> {
    pub cook_id: String,
    pub status: CookStatus,
    /// Whether this exit handed the work to a durable owner or stopped.
    ///
    /// Required, and deliberately not defaulted: this is the fact the
    /// orchestrator's completion depends on, and the exit building the report
    /// is the only place that knows it.
    pub disposition: CookDisposition,
    pub attempts: Vec<AgentTaskCookAttemptReport>,
    pub finalization: Option<Value>,
    pub stop_reason: Option<String>,
    pub exit_code: i32,
    /// The run this invocation is reporting on. `None` is legal only when the
    /// caller genuinely has no invocation-scoped run id — it falls back to the
    /// cross-invocation Cook index, which may name a prior session's run.
    pub invocation_latest_run_id: Option<&'a str>,
}

/// The recipe and lifecycle stores that own one Cook.
#[derive(Clone, Copy)]
pub(crate) struct CookStores<'a> {
    pub recipe: &'a super::cook_recipe::CookRecipeStore,
    pub lifecycle: &'a agent_task_lifecycle::AgentTaskLifecycleStore,
}

impl CookStores<'_> {
    /// Every Cook report is built from the stores that own the Cook: there is
    /// no ambient report, so a report can never describe another installation.
    pub(crate) fn report(
        self,
        input: CookReportInput<'_>,
    ) -> AgentTaskRunResult<AgentTaskCookReport> {
        cook_report(self.recipe, self.lifecycle, input)
    }
}

pub(crate) fn cook_report(
    recipe_store: &super::cook_recipe::CookRecipeStore,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    input: CookReportInput<'_>,
) -> AgentTaskRunResult<AgentTaskCookReport> {
    let _finalization = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
        .into_guard("mission.finalization");
    let CookReportInput {
        cook_id,
        status,
        disposition,
        attempts,
        finalization,
        stop_reason,
        exit_code,
        invocation_latest_run_id,
    } = input;
    let ci_deferred = recipe_store
        .load_recipe(&cook_id)
        .ok()
        .is_some_and(|recipe| recipe.gate_policy["verify_ci"] == true);
    let awaiting_ci = ci_deferred
        && finalization
            .as_ref()
            .and_then(|value| value["pr_url"].as_str())
            .is_some();
    let status = if awaiting_ci {
        CookStatus::AwaitingCi
    } else {
        status
    };
    let disposition = if awaiting_ci {
        CookDisposition::InFlight
    } else {
        disposition
    };
    // Defense in depth, not a second source of truth: `disposition` remains
    // authoritative in release builds. This only catches an exit whose
    // declared disposition contradicts the status it reports, which is a
    // producer bug rather than a condition to recover from.
    debug_assert!(
        !status.is_in_flight() || disposition == CookDisposition::InFlight,
        "cook exit reported in-flight status {status:?} but declared {disposition:?}"
    );
    let history_run_ids = lifecycle_store
        .read_cook_index(&cook_id)
        .map(|index| {
            index
                .attempts
                .into_iter()
                .map(|attempt| attempt.run_id)
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|_| {
            recipe_store
                .load_recipe(&cook_id)
                .map(|recipe| {
                    recipe
                        .attempts
                        .into_iter()
                        .map(|attempt| attempt.run_id)
                        .collect()
                })
                .unwrap_or_default()
        });
    let latest_run_id = invocation_latest_run_id
        .filter(|run_id| !run_id.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            lifecycle_store
                .read_cook_index(&cook_id)
                .ok()
                .map(|index| index.latest_run_id)
        })
        .or_else(|| {
            // A recipe is persisted before its lifecycle record and Cook index. If
            // materialization fails in that window, its final immutable attempt is
            // still the only durable identity we can safely report.
            recipe_store
                .load_recipe(&cook_id)
                .ok()
                .and_then(|recipe| recipe.attempts.last().map(|attempt| attempt.run_id.clone()))
        });
    // A controller failure produces no attempt report, but its run id is still
    // part of THIS invocation. Union it in so invocation scope is never empty
    // just because the failure happened outside an attempt.
    let mut invocation_run_ids: Vec<String> = attempts
        .iter()
        .map(|attempt| attempt.run_id.clone())
        .collect();
    if let Some(run_id) = invocation_latest_run_id {
        if !invocation_run_ids.iter().any(|known| known == run_id) {
            invocation_run_ids.push(run_id.to_string());
        }
    }
    let selected_candidate =
        cook_selected_candidate_provenance(lifecycle_store, &cook_id, &invocation_run_ids);
    let failure_context = (exit_code != 0)
        .then(|| {
            cook_failure_context_with_stores(
                recipe_store,
                lifecycle_store,
                &cook_id,
                latest_run_id.as_deref(),
                status.as_str(),
            )
        })
        .flatten();
    let notes = provider_route_notes_for_run(lifecycle_store, latest_run_id.as_deref());
    let mut report = AgentTaskRunResult {
        value: AgentTaskCookReport {
            schema: "homeboy/agent-task-cook/v1",
            cook_id,
            latest_run_id,
            history_run_ids,
            invocation_run_ids,
            status,
            disposition,
            attempts,
            finalization,
            intentional_no_change: None,
            selected_candidate,
            stop_reason,
            terminal_phase: None,
            terminal_failure_classification: None,
            primary_failure: None,
            provider_route_notes: notes,
            failure_context,
            report_stores: Some((recipe_store.clone(), lifecycle_store.clone())),
        },
        exit_code,
    };
    if report.exit_code != 0 {
        if let Some(run_id) = report.value.latest_run_id.clone() {
            if let Ok(record) = lifecycle_store.read_record(&run_id) {
                super::cook::apply_resource_guard_stop(&mut report, &record);
            }
        }
    }
    report
}

/// Rebind reports returned through `CookService` to its authoritative stores.
/// Cook's legacy report constructors remain ambient entry points, but the public
/// runtime owns explicit stores and must replace every derived durable projection
/// before the result can be serialized or handed to a caller.
pub(crate) fn bind_report_to_stores(
    report: &mut AgentTaskCookReport,
    recipe_store: &super::cook_recipe::CookRecipeStore,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    failure_context_required: bool,
) {
    report.history_run_ids = lifecycle_store
        .read_cook_index(&report.cook_id)
        .map(|index| {
            index
                .attempts
                .into_iter()
                .map(|attempt| attempt.run_id)
                .collect()
        })
        .unwrap_or_else(|_| {
            recipe_store
                .load_recipe(&report.cook_id)
                .map(|recipe| {
                    recipe
                        .attempts
                        .into_iter()
                        .map(|attempt| attempt.run_id)
                        .collect()
                })
                .unwrap_or_default()
        });
    if report.latest_run_id.is_none() {
        report.latest_run_id = lifecycle_store
            .read_cook_index(&report.cook_id)
            .ok()
            .map(|index| index.latest_run_id)
            .or_else(|| {
                recipe_store
                    .load_recipe(&report.cook_id)
                    .ok()
                    .and_then(|recipe| recipe.attempts.last().map(|attempt| attempt.run_id.clone()))
            });
    }
    report.selected_candidate = cook_selected_candidate_provenance(
        lifecycle_store,
        &report.cook_id,
        &report.invocation_run_ids,
    );
    let enriched_failure_context = report.failure_context.take().filter(|context| {
        matches!(
            context.reason_code.as_str(),
            "provider_timeout" | "review_form_timeout" | "provider_rotation_exhausted"
        )
    });
    report.failure_context = failure_context_required
        .then(|| {
            cook_failure_context_with_stores(
                recipe_store,
                lifecycle_store,
                &report.cook_id,
                report.latest_run_id.as_deref(),
                report.status.as_str(),
            )
        })
        .flatten();
    // A Cook whose attempt never materialized has no lifecycle record to hold
    // its controller failure; the report's `primary_failure` is the only
    // carrier, so the rebuilt context keeps naming it (#19411).
    if let (Some(context), Some(primary)) = (
        report.failure_context.as_mut(),
        report.primary_failure.as_ref(),
    ) {
        if context.lifecycle_state == RECIPE_ONLY_LIFECYCLE_STATE && context.diagnostic.is_none() {
            context.phase = primary.phase.clone();
            context.reason_code = primary.operation.clone();
            context.diagnostic = primary.diagnostic.clone();
        }
    }
    if let (Some(context), Some(enriched)) =
        (report.failure_context.as_mut(), enriched_failure_context)
    {
        context.phase = enriched.phase;
        context.reason_code = enriched.reason_code;
        context.diagnostic = enriched.diagnostic;
        if matches!(
            context.reason_code.as_str(),
            "provider_timeout" | "review_form_timeout"
        ) {
            context.recovery_legal = enriched.recovery_legal;
            context.recovery_reason = enriched.recovery_reason;
            context.legal_actions = enriched.legal_actions;
            context.next_actions = enriched.next_actions;
            context.recovery_step = enriched.recovery_step;
        }
    }
    report.provider_route_notes =
        provider_route_notes_for_run(lifecycle_store, report.latest_run_id.as_deref());
    report.report_stores = Some((recipe_store.clone(), lifecycle_store.clone()));
}

/// One bounded operator-facing line per provider route the run skipped as
/// unready before dispatch, prefixed once with the route that actually ran
/// (#15881). The projection reads the durable run record and its admission
/// plan; without either, a run rendered no route notes.
fn provider_route_notes_for_run(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: Option<&str>,
) -> Vec<String> {
    let store = lifecycle_store;
    let Some(run_id) = run_id else {
        return Vec::new();
    };
    let Ok(record) = store.read_record(run_id) else {
        return Vec::new();
    };
    let Ok(plan) = agent_task_lifecycle::load_plan_in_store(store, run_id) else {
        return Vec::new();
    };
    let mut notes = crate::agent_task_route_notes::provider_route_notes(&record, Some(&plan));
    if let Some(evidence) = record
        .cook_workspace_binding()
        .and_then(|binding| binding.superseded_candidate.as_ref())
    {
        notes.push(format!(
            "Superseded candidate of {}; preserved in Git stash {}.",
            evidence.superseded_run_id, evidence.stash_oid,
        ));
    }
    notes
}

/// `select_cook_candidate` deliberately selects across the whole Cook index
/// with no invocation scope — adopting the best candidate across attempts is
/// what a Cook is for. But a report can therefore say `latest_run_id: <this
/// run>` while `selected_candidate.run_id` names a prior session's run, and
/// `cook_failure_context` prefers that cross-invocation id when it builds
/// recovery commands. The orchestrator could not previously tell the two apart.
/// `invocation_scoped` states it explicitly. The selection itself is unchanged.
fn cook_selected_candidate_provenance(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    invocation_run_ids: &[String],
) -> Option<Value> {
    let selection = lifecycle_store.select_cook_candidate(cook_id).ok()?;
    let mut value = serde_json::to_value(&selection).ok()?;
    value["invocation_scoped"] = serde_json::json!(
        !selection.run_id.is_empty()
            && invocation_run_ids
                .iter()
                .any(|run_id| run_id == &selection.run_id)
    );
    if selection.incomplete || selection.run_id.is_empty() {
        return Some(value);
    }
    let record = lifecycle_store.read_record(&selection.run_id).ok()?;
    if let Ok(Some(promotion)) = recorded_promotion_report(record.cook_delivery()) {
        value["applied_promotion"] = serde_json::json!({
            "identity": promotion.pointer("/candidate/tree_sha"),
            "destination": promotion.get("to_worktree"),
            "fingerprint": promotion.pointer("/provenance/candidate"),
        });
    }
    Some(value)
}

/// Map a zero-budget aggregate diagnostic onto a pre-provider cause.
///
/// Harvest and other scheduler refusals fail before provider dispatch, so the
/// Cook report would otherwise fall through to `phase=provider` with no class.
pub(crate) fn pre_provider_diagnostic_cause<'a>(
    provider_executions_consumed: u64,
    diagnostics: impl IntoIterator<Item = &'a crate::agent_task::AgentTaskDiagnostic>,
) -> Option<(String, String, Value)> {
    let diagnostic = diagnostics.into_iter().find(|item| {
        (crate::agent_task_provider::is_cargo_admission_failure(&item.class)
            && item.data["pre_provider"] == Value::Bool(true))
            || (provider_executions_consumed == 0
                && (item.class.starts_with("agent_task.committed_harvest_")
                    || item.data["pre_provider"] == Value::Bool(true)))
    })?;
    let phase = if crate::agent_task_provider::is_cargo_admission_failure(&diagnostic.class) {
        "cargo_target_admission"
    } else if diagnostic
        .class
        .starts_with("agent_task.committed_harvest_")
    {
        "committed_harvest_preflight"
    } else {
        "pre_provider"
    };
    Some((
        phase.to_string(),
        diagnostic.class.clone(),
        json!({
            "class": diagnostic.class,
            "message": diagnostic.message,
            "data": diagnostic.data,
        }),
    ))
}

/// Build recovery coordinates from durable controller records only. Provider
/// failures contribute only a bounded, redacted causal command projection;
/// expanded output remains behind `diagnose`.
/// Lifecycle state of a Cook attempt whose immutable recipe is durable but
/// whose lifecycle record was never written.
pub(crate) const RECIPE_ONLY_LIFECYCLE_STATE: &str = "recipe_persisted_without_lifecycle_record";

/// What a failed finalization of `record_run_id` reported, while it is the
/// latest one of the candidate being delivered.
fn failed_finalization(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    record_run_id: &str,
    record: Option<&agent_task_lifecycle::AgentTaskRunRecord>,
) -> Option<Value> {
    let claim = |operation: String| {
        lifecycle_store
            .operation_claim(record_run_id, &operation)
            .ok()
            .flatten()
    };
    record
        .and_then(|record| record.cook_delivery().delivery())
        .and_then(|delivery| {
            Some(
                delivery
                    .candidate
                    .as_ref()?
                    .candidate
                    .as_ref()?
                    .tree_sha
                    .clone(),
            )
        })
        .and_then(|sha| claim(format!("finalize:{record_run_id}:{sha}")))
        .or_else(|| claim(format!("finalize:{record_run_id}")))
        .filter(|claim| claim.state == agent_task_lifecycle::ClaimState::Failed)
        .and_then(|claim| claim.result)
}

/// What the promotion or finalization that failed a Cook run reported.
pub fn failed_cook_operation(record: &agent_task_lifecycle::AgentTaskRunRecord) -> Option<Value> {
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().ok()?;
    failed_finalization(&store, &record.run_id, Some(record)).or_else(|| {
        store
            .operation_claim(&record.run_id, &format!("promote:{}", record.run_id))
            .ok()
            .flatten()
            .filter(|claim| claim.state == agent_task_lifecycle::ClaimState::Failed)
            .and_then(|claim| claim.result)
    })
}

pub fn cook_failure_context(
    cook_id: &str,
    latest_run_id: Option<&str>,
    status: &str,
) -> Option<super::AgentTaskCookFailureContext> {
    let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().ok()?;
    let recipe_store = super::cook_recipe::CookRecipeStore::for_lifecycle_store(&lifecycle_store);
    cook_failure_context_with_stores(
        &recipe_store,
        &lifecycle_store,
        cook_id,
        latest_run_id,
        status,
    )
}

/// Reason code of a Cook attempt whose controller job lost its daemon.
pub const ORPHANED_CONTROLLER_JOB_CODE: &str = "orphaned_controller_job";

pub(crate) fn cook_failure_context_with_stores(
    recipe_store: &super::cook_recipe::CookRecipeStore,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    latest_run_id: Option<&str>,
    status: &str,
) -> Option<super::AgentTaskCookFailureContext> {
    cook_failure_context_with_probe_policy(
        recipe_store,
        lifecycle_store,
        cook_id,
        latest_run_id,
        status,
        true,
        None,
    )
}

pub(crate) fn cook_failure_context_with_probe_policy(
    recipe_store: &super::cook_recipe::CookRecipeStore,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    latest_run_id: Option<&str>,
    status: &str,
    live_probes: bool,
    latest_record: Option<&agent_task_lifecycle::AgentTaskRunRecord>,
) -> Option<super::AgentTaskCookFailureContext> {
    let recipe = recipe_store.load_recipe(cook_id).ok()?;
    cook_failure_context_from_recipe(
        &recipe,
        lifecycle_store,
        latest_run_id,
        status,
        live_probes,
        latest_record,
        None,
    )
}

pub(super) fn cook_failure_context_from_recipe(
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    latest_run_id: Option<&str>,
    status: &str,
    live_probes: bool,
    latest_record: Option<&agent_task_lifecycle::AgentTaskRunRecord>,
    regate_hint: Option<&super::cook_recovery::CookRegateHint>,
) -> Option<super::AgentTaskCookFailureContext> {
    let cook_id = recipe.cook_id.as_str();
    let chronological_latest_run_id = latest_run_id
        .map(str::to_string)
        .or_else(|| recipe.attempts.last().map(|attempt| attempt.run_id.clone()))?;
    let selection = lifecycle_store.select_cook_candidate(cook_id).ok();
    let selected_run_id = selection
        .as_ref()
        .filter(|selection| !selection.incomplete && !selection.run_id.is_empty())
        .map(|selection| selection.run_id.clone());
    // Candidate selection intentionally spans Cook history, but recovery is an
    // operation on this invocation. Its legality, phase, diagnostics, and every
    // emitted command must therefore come from this exact durable record.
    let record_run_id = chronological_latest_run_id.as_str();
    // The caller's read of this attempt, when it holds one, is the record;
    // each run record is read at most once per context (#20473).
    let record = match latest_record.filter(|record| record.run_id == record_run_id) {
        Some(record) => Some(record.clone()),
        None => lifecycle_store.read_record(record_run_id).ok(),
    };
    let provider_executions_consumed = recipe
        .attempts
        .iter()
        // Recipe entries are historical attempt identities. `status` resolves a
        // Cook ID alias to its latest attempt, which can count that later
        // provider execution again when an earlier preflight failure used the
        // Cook ID as its run ID.
        .filter_map(|attempt| {
            if attempt.run_id == record_run_id {
                record
                    .as_ref()
                    .map(|record| record.provider_executions_consumed())
            } else {
                lifecycle_store
                    .read_record(&attempt.run_id)
                    .ok()
                    .map(|record| record.provider_executions_consumed())
            }
        })
        .sum();
    let lifecycle_state = record
        .as_ref()
        .map(|record| format!("{:?}", record.state()))
        .unwrap_or_else(|| RECIPE_ONLY_LIFECYCLE_STATE.to_string());
    let recovery_legal = record
        .as_ref()
        .is_some_and(|record| record.superseded_by_run_id().is_none());
    let promotion_claim = lifecycle_store
        .operation_claim(record_run_id, &format!("promote:{record_run_id}"))
        .ok()
        .flatten();
    // Only a promotion claim a live owner still holds blocks recovery. A
    // running claim whose lease went stale has no owner to reconcile with;
    // the persisted promotion decides the step, so a gated candidate
    // publishes instead of settling as a durable failure (#19549).
    let blocking_claim = promotion_claim.as_ref().and_then(|claim| {
        claim
            .is_held()
            .then(|| serde_json::to_value(claim).unwrap_or(Value::Null))
    });
    let promotion_diagnostic = promotion_claim
        .as_ref()
        .filter(|claim| claim.state == agent_task_lifecycle::ClaimState::Failed)
        .and_then(|claim| claim.result.clone());
    // Display only: an unreadable report is named by the controller diagnostic.
    let promotion = record.as_ref().and_then(|record| {
        recorded_promotion_report(record.cook_delivery())
            .ok()
            .flatten()
    });
    let delivery = record
        .as_ref()
        .and_then(|record| record.cook_delivery().delivery());
    let finalization_diagnostic =
        failed_finalization(lifecycle_store, record_run_id, record.as_ref());
    let promotion_gate_failed = delivery.as_ref().is_some_and(|delivery| {
        delivery.blocker_code()
            == Some(super::CookDeliveryBlockerCode::Gate(
                GateVerdict::GateFailed,
            ))
    });
    let cook_status = CookStatus::from_status(status).or_else(|| {
        record.as_ref().and_then(|record| {
            agent_task_lifecycle::CookRunState::of(record)
                .status
                .cook_status()
        })
    });
    let progress_phase = record
        .as_ref()
        .and_then(|record| record.cook_progress_phase());
    let post_agent_failure = record
        .as_ref()
        .filter(|record| record.has_cook_agent_progress())
        .and_then(|record| {
            let phase = record.runner_phase();
            phase
                .transport_follow_up_failure
                .as_ref()
                .or(phase.pre_execution_failure.as_ref())
        });
    let controller_diagnostic = record
        .as_ref()
        .and_then(|record| Some(&record.controller_failure()?.diagnostic))
        .or(post_agent_failure)
        .cloned();
    let live_reserve_failure = record
        .as_ref()
        .and_then(|record| record.runner_phase().pre_execution_failure.as_ref())
        .and_then(|failure| {
            if live_probes {
                reprobe_capacity_reserve_failure(failure)
            } else {
                (failure["error_code"] == "resource.capacity_reserve").then(|| failure.clone())
            }
        });
    let pre_execution_diagnostic = record.as_ref().and_then(|record| {
        let failure = record.runner_phase().pre_execution_failure.as_ref()?;
        let details = failure.get("details")?;
        if failure.get("error_code").and_then(Value::as_str) == Some("resource.capacity_reserve") {
            return live_reserve_failure.as_ref().map(|failure| {
                serde_json::json!({
                    "code": "resource.capacity_reserve",
                    "message": failure.get("message"),
                    "details": failure.get("details"),
                })
            });
        }
        details
            .get("worktree_provider_failure")
            .cloned()
            .map(|evidence| {
                serde_json::json!({
                    "code": failure.get("error_code"),
                    "message": failure.get("message"),
                    "worktree_provider_failure": evidence,
                })
            })
    });
    let aggregate = lifecycle_store.read_aggregate(record_run_id).ok();
    let selected_outcome = continuation_outcome(record_run_id, aggregate.as_ref())
        .ok()
        .map(|(_, outcome)| outcome);
    let candidate_missing = promotion
        .as_ref()
        .is_none_or(|promotion| promotion["candidate"].is_null())
        && record.as_ref().is_none_or(|record| {
            record.candidate_adoption().is_none() && !record.has_harvested_candidate()
        })
        && selected_outcome.is_none_or(|outcome| outcome.candidate.is_none());
    let provider_timeout = record
        .as_ref()
        .zip(selected_outcome)
        .filter(|(record, outcome)| {
            candidate_missing
                && record.state() == homeboy_lifecycle_contract::RunExecutionState::Failed
                && super::cook_timeout::outcome_is_timeout(outcome)
        })
        .and_then(|(record, _)| {
            let plan = &recipe
                .attempts
                .iter()
                .find(|attempt| attempt.run_id == record_run_id)?
                .plan;
            let timeout = super::cook_timeout::provider_timeout_ms(aggregate.as_ref()?, plan)?;
            Some((
                record,
                timeout.max(super::cook_timeout::effective_plan_timeout_ms(plan)),
            ))
        });
    let pre_provider_cause = aggregate.as_ref().and_then(|aggregate| {
        pre_provider_diagnostic_cause(
            provider_executions_consumed,
            aggregate
                .outcomes
                .iter()
                .flat_map(|outcome| &outcome.diagnostics),
        )
    });
    let stranded_job = record.as_ref().and_then(|record| {
        super::cook_recipe::stranded_continuation_job(lifecycle_store.job_ledger().as_ref(), record)
    });
    // The run state read against the serving daemon, so a controller job
    // whose daemon is gone is named here and recovered, not watched.
    let run_state = record
        .as_ref()
        .map(|record| agent_task_lifecycle::CookRunState::of_in_store(record, lifecycle_store));
    let orphaned_owner = run_state
        .as_ref()
        .and_then(|state| state.orphaned_owner.as_ref());
    let (phase, reason_code, diagnostic) = if let Some(job_id) = stranded_job.as_ref() {
        (
            "terminal_continuation".to_string(),
            "stranded_continuation".to_string(),
            Some(serde_json::json!({
                "class": "agent_task.stranded_continuation",
                "message": "Terminal Cook continuation is pending and unclaimed but its scheduled job is terminal",
                "job_id": job_id,
                "repair_command": format!("homeboy agent-task recover {cook_id}"),
            })),
        )
    } else if let Some(orphaned) = orphaned_owner {
        (
            record
                .as_ref()
                .and_then(|record| record.runner_phase().phase.as_deref())
                .unwrap_or("controller_job")
                .to_string(),
            ORPHANED_CONTROLLER_JOB_CODE.to_string(),
            Some(serde_json::json!({
                "class": format!("agent_task.{ORPHANED_CONTROLLER_JOB_CODE}"),
                "message": orphaned.reason(),
                "job_id": orphaned.job_id,
                "daemon_owner": orphaned,
                "repair_command": format!("homeboy agent-task recover {cook_id}"),
            })),
        )
    } else if status == "no_candidate" {
        (
            "candidate_selection".to_string(),
            "no_candidate".to_string(),
            Some(serde_json::json!({
                "class": "agent_task.no_candidate",
                "message": "verified intentional no-change evidence exists, but task policy requires a substantive candidate patch",
            })),
        )
    } else if blocking_claim.is_some() {
        (
            "promotion".to_string(),
            "operation_in_progress".to_string(),
            None,
        )
    } else if let Some(diagnostic) = controller_diagnostic.as_ref() {
        (
            "promotion".to_string(),
            diagnostic
                .pointer("/deepest_cause/code")
                .or_else(|| diagnostic.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("promotion_failure")
                .to_string(),
            Some(diagnostic.clone()),
        )
    } else if let Some(diagnostic) = promotion_diagnostic.as_ref() {
        (
            "promotion".to_string(),
            diagnostic["code"]
                .as_str()
                .unwrap_or("promotion_rejected")
                .to_string(),
            Some(diagnostic.clone()),
        )
    } else if promotion_gate_failed
        || cook_status.is_some_and(|status| status.is_gate_failure())
        || status == "deterministic_gate_failure"
    {
        let diagnostic = promotion
            .as_ref()
            .and_then(|promotion| gate_failure_diagnostic(promotion, record_run_id))
            .or_else(|| {
                Some(json!({
                    "class": "agent_task.promotion_gate_failed",
                    "message": "Deterministic promotion gate failed",
                }))
            });
        (
            "deterministic_gate".to_string(),
            "gate_failed".to_string(),
            diagnostic,
        )
    } else if let Some(diagnostic) = finalization_diagnostic.as_ref() {
        (
            "finalization".to_string(),
            diagnostic["code"]
                .as_str()
                .unwrap_or("finalization_rejected")
                .to_string(),
            Some(diagnostic.clone()),
        )
    } else if progress_phase == Some("finalization")
        || matches!(status, "finalization_failed" | "finalization_failure")
    {
        (
            "finalization".to_string(),
            "finalization_incomplete".to_string(),
            None,
        )
    } else if let Some(diagnostic) = pre_execution_diagnostic {
        (
            record
                .as_ref()
                .and_then(|record| record.runner_phase().failure()["phase"].as_str())
                .unwrap_or("pre_execution")
                .to_string(),
            diagnostic["code"]
                .as_str()
                .unwrap_or("pre_execution_failure")
                .to_string(),
            Some(diagnostic),
        )
    } else if let Some(diagnostic) = controller_diagnostic {
        (
            "controller".to_string(),
            diagnostic
                .pointer("/deepest_cause/code")
                .or_else(|| diagnostic.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("controller_failure")
                .to_string(),
            Some(diagnostic),
        )
    } else if matches!(status, "review_form_timeout") {
        (
            "review_form".to_string(),
            "review_form_timeout".to_string(),
            None,
        )
    } else if let Some((phase, class, diagnostic)) = pre_provider_cause {
        (phase, class, Some(diagnostic))
    } else {
        (
            "provider".to_string(),
            lifecycle_state.to_ascii_lowercase(),
            None,
        )
    };
    let recovery_actions = capacity_reserve_recovery_actions(live_reserve_failure.as_ref())
        .or_else(|| {
            if !live_probes {
                return None;
            }
            dirty_candidate_adoption_recovery_actions(
                recipe,
                record.as_ref(),
                cook_id,
                &chronological_latest_run_id,
                record
                    .as_ref()
                    .map(super::cook_recovery_command_prefix_for_record),
            )
        })
        .or_else(|| {
            if !live_probes {
                return None;
            }
            unfingerprinted_timeout_worktree_recovery(
                recipe,
                &chronological_latest_run_id,
                diagnostic.as_ref(),
                lifecycle_store,
                record
                    .as_ref()
                    .map(super::cook_recovery_command_prefix_for_record),
            )
        })
        .unwrap_or_else(|| {
            let retry_refusal = record.as_ref().map(|record| {
                super::retry_admission_in_root(lifecycle_store, record)
                    .err()
                    .map(|error| error.message)
            });
            let retry_admitted = matches!(retry_refusal, Some(None));
            let pending_operator_feedback =
                crate::agent_task_feedback::has_pending(lifecycle_store, cook_id);
            use agent_task_lifecycle::cook_run_state::cook_settlement;
            let recovery_status = run_state
                .as_ref()
                .and_then(|state| state.status.cook_status());
            let settlement = record
                .as_ref()
                .and_then(|record| cook_settlement(record, cook_id).ok());
            let continuation_admitted = retry_admitted
                || (recovery_status.is_some_and(|status| status.is_gate_failure())
                    && settlement.as_ref().is_some_and(|s| s.pending()));
            let involuntary_cancellation_retry_admitted = retry_admitted
                && record
                    .as_ref()
                    .is_some_and(cancelled_without_operator_request);
            let retry_refusal = retry_refusal.flatten();
            let mut delivered_candidate =
                delivered_candidate_facts(record.as_ref(), delivery.as_ref());
            // Feedback admission cannot revise an older attempt or a fenced Cook.
            delivered_candidate.candidate_code_gate_failure &= recipe
                .attempts
                .last()
                .is_some_and(|attempt| attempt.run_id == record_run_id)
                && record.as_ref().is_some_and(|record| {
                    agent_task_lifecycle::cook_cancellation_fence(lifecycle_store, record).is_none()
                });
            // Recovery has fallen back to the previous candidate. Replaying
            // its continuation would revisit the refused successor, not run
            // fresh gates on the retained candidate.
            if delivered_candidate.applied_gate_failure
                && selection.as_ref().is_some_and(|selection| {
                    let latest = &selection.latest_attempt_run_id;
                    latest != record_run_id
                        && lifecycle_store
                            .read_record_bounded(latest)
                            .is_ok_and(|record| {
                                record.state().is_terminal() && !record.has_cook_agent_progress()
                            })
                        && !agent_task_lifecycle::attempt_preserves_candidate_or_gate(
                            lifecycle_store,
                            latest,
                        )
                })
            {
                delivered_candidate.regate_ready = true;
            }
            // The adopt observation only matters for a terminal `no_changes`
            // attempt; skip the worktree inspection for every other state.
            let adoptable_candidate_ref = (live_probes
                && recovery_status == Some(CookStatus::Gate(GateVerdict::NoChanges)))
            .then(|| no_changes_adoption_candidate(recipe))
            .flatten();
            // The kernel driver lock is the one liveness fact: a live driver
            // owns every transition, so recovery has no step to take, which
            // is what diagnose reports for the same Cook (#17494).
            let admission = record.as_ref().and_then(|record| {
                super::lab_admission::queued_admission_in_store(record, lifecycle_store)
            });
            let live_driver = admission
                .as_ref()
                .map(|wait| wait.live_driver)
                .unwrap_or_else(|| {
                    super::cook_recipe::CookRecipeStore::for_lifecycle_store(lifecycle_store)
                        .foreign_cook_driver(cook_id)
                        .is_ok_and(|driver| driver.is_some())
                });
            // The previous `recover`'s no-progress marker is a planner input,
            // so every surface agrees with what `recover` performs (#17650).
            let no_progress = super::cook_recovery::matching_no_progress(
                lifecycle_store,
                cook_id,
                record.as_ref(),
            );
            let provider_outcome_missing = lifecycle_store
                .read_record_with_aggregate_bounded(record_run_id)
                .is_ok_and(|(_, aggregate)| {
                    aggregate.is_none_or(|aggregate| aggregate.outcomes.is_empty())
                });
            let provider_timeout_retry = provider_timeout.map(|(record, timeout)| {
                super::cook_timeout::provider_timeout_retry_reason(lifecycle_store, record, timeout)
            });
            let continuation_refusal = record
                .as_ref()
                .and_then(|record| continuation_candidate_refusal(lifecycle_store, record));
            // What recovery does is the record's run state, whatever label the
            // caller rendered: `status` and `recover` therefore
            // project one classification (#17976, #17384).
            let feedback_handoff = (pending_operator_feedback
                && !retry_admitted
                && delivered_candidate.verified_unpublished)
                .then(|| super::cook_recovery::feedback_budget_handoff(lifecycle_store, recipe))
                .flatten();
            cook_recovery_actions_with_prefix(
                record.as_ref(),
                regate_hint,
                Some(recipe),
                run_state.clone(),
                &chronological_latest_run_id,
                record.as_ref().is_some_and(|record| {
                    admission
                        .as_ref()
                        .is_some_and(|wait| !wait.live_driver && wait.liveness.is_reconcilable())
                        || agent_task_lifecycle::disconnected_runner_recovery_available(record)
                }),
                // A driver only waiting for admission past the takeover
                // threshold does not own the Cook (#20094).
                live_driver
                    && stranded_job.is_none()
                    && record
                        .as_ref()
                        .and_then(agent_task_lifecycle::admission_waiting_owner)
                        .is_none(),
                recovery_legal,
                blocking_claim.is_some(),
                pending_operator_feedback,
                feedback_handoff.as_deref(),
                if provider_outcome_missing || candidate_missing || pending_operator_feedback {
                    retry_admitted
                } else {
                    continuation_admitted
                },
                retry_refusal.as_deref(),
                involuntary_cancellation_retry_admitted,
                exact_checkpoint_candidate_mismatch(&diagnostic),
                settlement
                    .as_ref()
                    .is_some_and(|s| s.requires_explicit_rearm()),
                settlement.as_ref().is_some_and(|s| s.completed()),
                continuation_refusal.as_deref(),
                provider_outcome_missing,
                candidate_missing,
                provider_timeout_retry.as_deref(),
                selected_outcome
                    .and_then(incomplete_outcome_reason)
                    .as_deref(),
                adoptable_candidate_ref.as_deref(),
                delivered_candidate,
                post_agent_failure.and_then(|failure| failure["message"].as_str()),
                no_progress.as_ref(),
                record.as_ref().and_then(lab_handoff_runtime_recovery),
                record
                    .as_ref()
                    .map(super::cook_recovery_command_prefix_for_record),
            )
        });
    let promotion_provenance = promotion;
    let (recovery_legal, recovery_actions) = recipe_only_recovery(
        record.is_none(),
        provider_executions_consumed,
        &chronological_latest_run_id,
        recovery_legal,
        recovery_actions,
    );
    Some(super::AgentTaskCookFailureContext {
        cook_id: cook_id.to_string(),
        latest_run_id: chronological_latest_run_id,
        selected_run_id,
        selected_task_id: selection
            .as_ref()
            .and_then(|selection| selection.selected_task_id.clone()),
        selected_candidate_sha: selection
            .as_ref()
            .and_then(|selection| selection.selected_candidate_sha.clone()),
        promotion_provenance,
        durable_recipe_ref: format!("homeboy://agent-task/cooks/{cook_id}/recipe"),
        lifecycle_state,
        phase,
        reason_code,
        diagnostic,
        blocking_claim,
        provider_budget_consumed: provider_executions_consumed > 0,
        provider_executions_consumed,
        recovery_legal,
        recovery_reason: recovery_actions.reason,
        next_actions: recovery_actions.next_actions,
        legal_actions: recovery_actions.legal_actions,
        recovery_step: Some(recovery_actions.step),
    })
}

/// Project the first failed controller-owned gate into the Cook-wide bounded
/// cause. Provider output is evidence of candidate production, not the cause
/// after promotion has reached deterministic verification.
pub(super) fn gate_failure_diagnostic(promotion: &Value, run_id: &str) -> Option<Value> {
    let gate = promotion
        .get("deterministic_gates")
        .or_else(|| promotion.get("gate_results"))
        .and_then(Value::as_array)?
        .iter()
        .find(|gate| {
            matches!(
                gate.get("status").and_then(Value::as_str),
                Some("failed" | "failure")
            )
        })?;
    let evidence = gate.get("failure_evidence");
    let termination = gate
        .get("termination")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let exit_code = gate.get("exit_code").and_then(Value::as_i64).or_else(|| {
        evidence
            .and_then(|evidence| evidence.get("exit_code"))
            .and_then(Value::as_i64)
    });
    let message = if termination == "no_progress" {
        "Deterministic gate made no progress before its deadline; inspect the last progress marker and output tail, then split or increase the gate's progress cadence.".to_string()
    } else {
        evidence
            .and_then(|evidence| {
                evidence
                    .get("summary")
                    .or_else(|| evidence.get("agent_feedback"))
            })
            .and_then(Value::as_str)
            .or_else(|| gate.get("message").and_then(Value::as_str))
            .or_else(|| {
                evidence
                    .and_then(|evidence| evidence.get("stderr_tail"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("Deterministic promotion gate failed")
            .to_string()
    };
    let command = gate
        .get("command")
        .or_else(|| evidence.and_then(|evidence| evidence.get("command")));
    let output_tail = |field: &str| {
        evidence
            .and_then(|evidence| evidence.get(field))
            .and_then(Value::as_str)
            .map(|value| bounded_gate_detail(&homeboy_core::redaction::redact_string(value)))
    };
    let private_summary_only = gate.get("visibility").and_then(Value::as_str) == Some("private")
        && gate.get("reveal_policy").and_then(Value::as_str) != Some("full_evidence");
    let command = (!private_summary_only)
        .then(|| {
            command.map(|value| {
                bounded_gate_detail(&homeboy_core::redaction::redact_string(&value.to_string()))
            })
        })
        .flatten();
    let classification = evidence
        .and_then(|evidence| evidence.get("classification"))
        .and_then(Value::as_str);
    let infrastructure_failure = matches!(
        classification,
        Some("gate_declaration" | "execution_budget" | "zero_tests_selected" | "environment")
    );
    Some(json!({
        "class": if infrastructure_failure {
            "agent_task.gate_infrastructure_failed"
        } else {
            "agent_task.promotion_gate_failed"
        },
        "message": bounded_gate_detail(&homeboy_core::redaction::redact_string(&message)),
        "details": {
            "gate": gate.get("id").or_else(|| gate.get("name")),
            "classification": classification,
            "agent_feedback": if private_summary_only { None } else { output_tail("agent_feedback") },
            "command": command,
            "exit_code": exit_code,
            "termination": termination,
            "timed_out": termination == "timed_out" || termination == "no_progress",
            "elapsed_ms": gate.get("elapsed_ms"),
            "last_progress_ms_ago": gate.get("last_progress_ms_ago"),
            "stdout_tail": if private_summary_only { None } else { output_tail("stdout_tail") },
            "stderr_tail": if private_summary_only { None } else { output_tail("stderr_tail") },
            "candidate_checkout": gate.get("candidate_checkout"),
            "evidence_ref": format!("homeboy://agent-task/run/{run_id}/gates#gate={}",
                gate.get("id").and_then(Value::as_str).unwrap_or("unknown")),
        },
    }))
}

fn bounded_gate_detail(value: &str) -> String {
    const LIMIT: usize = 4096;
    if value.len() <= LIMIT {
        return value.to_string();
    }
    let mut boundary = LIMIT;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    format!("{}…[truncated]", &value[..boundary])
}

#[cfg(test)]
mod gate_failure_diagnostic_tests {
    use super::gate_failure_diagnostic;
    use serde_json::json;

    #[test]
    fn setup_gate_diagnostic_surfaces_digest_without_candidate_blame() {
        let promotion = json!({"deterministic_gates": [{
            "id": "gate-2", "status": "failed", "exit_code": 2,
            "failure_evidence": {
                "classification": "gate_declaration",
                "summary": "Homeboy gate setup failed",
                "stdout_tail": "dependency installation failed",
                "stderr_tail": "missing tool",
                "agent_feedback": "Repair the gate environment"
            }
        }]});
        let diagnostic = gate_failure_diagnostic(&promotion, "run").unwrap();
        assert_eq!(diagnostic["class"], "agent_task.gate_infrastructure_failed");
        assert_eq!(
            diagnostic["details"]["stdout_tail"],
            "dependency installation failed"
        );
        assert_eq!(
            diagnostic["details"]["agent_feedback"],
            "Repair the gate environment"
        );
    }

    #[test]
    fn failed_gate_diagnostic_is_bounded_actionable_and_candidate_bound() {
        let promotion = json!({
            "deterministic_gates": [{
                "id": "gate-1", "status": "failed", "command": ["sh", "-lc", "cargo test"],
                "exit_code": 125, "termination": "no_progress", "elapsed_ms": 12000,
                "last_progress_ms_ago": 11000,
                "candidate_checkout": {"commit":"abc", "tree":"tree"},
                "failure_evidence": {"command":"cargo test", "exit_code":125,
                    "stdout_tail":"last test output", "stderr_tail":"stalled"}
            }]
        });
        let diagnostic = gate_failure_diagnostic(&promotion, "cook-run").expect("failure detail");
        let details = &diagnostic["details"];
        assert_eq!(details["exit_code"], 125);
        assert_eq!(details["termination"], "no_progress");
        assert_eq!(details["timed_out"], true);
        assert_eq!(details["stdout_tail"], "last test output");
        assert_eq!(details["candidate_checkout"]["commit"], "abc");
        assert_eq!(
            details["evidence_ref"],
            "homeboy://agent-task/run/cook-run/gates#gate=gate-1"
        );
        assert!(diagnostic["message"]
            .as_str()
            .unwrap()
            .contains("no progress"));
        assert!(!diagnostic.to_string().contains("provider transcript"));
    }
}

/// A cancelled attempt whose recorded provenance is anything but an operator's
/// `agent-task cancel` request.
fn cancelled_without_operator_request(record: &agent_task_lifecycle::AgentTaskRunRecord) -> bool {
    record.state() == homeboy_lifecycle_contract::RunExecutionState::Cancelled
        && record
            .cancellation()
            .and_then(|c| c.provenance.as_ref()?.get("cause"))
            .and_then(Value::as_str)
            .is_some_and(|cause| cause != "operator_requested")
}

/// A persisted failure is normally not trusted to manufacture shell commands.
/// Reserve admission actions are core-owned, explicitly read-only, and retain
/// their structured identifier, so the terminal Cook notification can safely
/// forward the read-only inventory actions: the scoped worktree artifacts and
/// the shared Cargo targets that inventory cannot see
/// (Extra-Chill/homeboy#15474). The confirmation-gated apply action stays in
/// durable diagnostic evidence.
///
/// Re-measure the same filesystem and reserve that refused admission. Missing
/// destinations are normal before materialization; probe their nearest ancestor.
/// Keep unknown measurements blocked rather than treating them as cleared.
fn reprobe_capacity_reserve_failure(failure: &Value) -> Option<Value> {
    reprobe_capacity_reserve_failure_with(failure, |path| {
        let mut root = Path::new(path);
        while !root.exists() {
            root = root.parent()?;
        }
        homeboy_core::observation::disk_budget::disk_budget(
            root,
            "Cook recovery reserve admission",
            "filesystem capacity is not measurable",
        )
        .available_bytes
    })
}

fn reprobe_capacity_reserve_failure_with(
    failure: &Value,
    probe: impl FnOnce(&str) -> Option<u64>,
) -> Option<Value> {
    if failure.get("error_code").and_then(Value::as_str) != Some("resource.capacity_reserve") {
        return None;
    }
    let mut live = failure.clone();
    let filesystem = failure
        .pointer("/details/filesystem")
        .and_then(Value::as_str);
    let reserve = failure
        .pointer("/details/reserve_bytes")
        .and_then(Value::as_u64);
    let available = filesystem.and_then(probe);
    if let (Some(filesystem), Some(reserve), Some(available)) = (filesystem, reserve, available) {
        if available >= reserve {
            return None;
        }
        let error =
            homeboy_core::Error::capacity_reserve(homeboy_core::error::CapacityReserveDetails {
                filesystem: filesystem.to_string(),
                available_bytes: available,
                reserve_bytes: reserve,
                shortfall_bytes: reserve.saturating_sub(available),
            });
        live["message"] = json!(error.message);
        live["details"]["available_bytes"] = json!(available);
        live["details"]["shortfall_bytes"] = json!(reserve.saturating_sub(available));
    } else {
        live["message"] = json!("Filesystem reserve capacity could not be measured; inspect the filesystem before recovering.");
        live["details"]["available_bytes"] = Value::Null;
        live["details"]["shortfall_bytes"] = Value::Null;
    }
    Some(live)
}

fn capacity_reserve_recovery_actions(failure: Option<&Value>) -> Option<CookRecoveryActions> {
    let failure = failure?;
    let actions = failure
        .pointer("/details/_homeboy_actions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|action| {
            action
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id.starts_with("capacity.reserve."))
                && action.get("program").and_then(Value::as_str) == Some("homeboy")
                && action.get("safety").and_then(Value::as_str) == Some("read_only")
        })
        .filter_map(|action| {
            let label = action.get("label")?.as_str()?;
            let args = action
                .get("args")?
                .as_array()?
                .iter()
                .map(Value::as_str)
                .collect::<Option<Vec<_>>>()?
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>();
            Some(super::AgentTaskCookRecoveryAction {
                action: label.to_string(),
                command: format!("homeboy {}", quote_args(&args)),
            })
        })
        .collect::<Vec<_>>();
    Some(CookRecoveryActions {
        step: super::CookRecoveryStep::none(
            failure["message"]
                .as_str()
                .unwrap_or("Filesystem reserve capacity is not measurable."),
        ),
        reason: failure["message"]
            .as_str()
            .unwrap_or("Filesystem reserve capacity is not measurable.")
            .to_string(),
        legal_actions: actions.clone(),
        next_actions: actions,
    })
}

/// A dirty initial checkout is never provider input. Its durable failed attempt
/// can instead adopt a human-committed immutable candidate without replaying a
/// provider patch. This is available only for the recorded first-provider
/// admission failure and a recipe that already names the candidate's model.
fn dirty_candidate_adoption_recovery_actions(
    recipe: &super::AgentTaskCookRecipe,
    record: Option<&agent_task_lifecycle::AgentTaskRunRecord>,
    cook_id: &str,
    run_id: &str,
    prefix: Option<String>,
) -> Option<CookRecoveryActions> {
    let record = record?;
    let task = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == run_id)?
        .plan
        .tasks
        .first()?;
    if record.provider_executions_consumed() != 0
        || record.runner_phase().failure()["details"]["dirty_candidate_adoption"]["reason"]
            != "first_provider_admission"
    {
        return None;
    }
    agent_task_lifecycle::candidate_adoption_recovery_outcome(record, task)?;
    let workspace = record.runner_phase().failure()["details"]["dirty_candidate_adoption"]
        ["workspace"]
        .as_str()?;
    let options = super::cook_recipe::reconstruct_options_without_dispatcher(recipe).ok()?;
    let model = task.executor.model().unwrap_or("operator-finalized");
    let prefix = prefix.unwrap_or_else(|| super::cook_recovery_command_prefix(run_id));
    let actions = vec![
        super::AgentTaskCookRecoveryAction {
            action: "commit_candidate".to_string(),
            command: format!(
                "git -C {} add -A && git -C {} commit -m {}",
                posix_quote_arg(workspace),
                posix_quote_arg(workspace),
                posix_quote_arg(&cook_commit_message(
                    &options.finalization.commit_message,
                    &options.finalization.title,
                    None,
                )),
            ),
        },
        super::AgentTaskCookRecoveryAction {
            action: "review_candidate".to_string(),
            command: format!("{prefix} agent-task review {}", posix_quote_arg(run_id)),
        },
        super::AgentTaskCookRecoveryAction {
            action: "adopt_candidate".to_string(),
            command: format!(
                "{prefix} agent-task recover {} --candidate-ref HEAD --adoption-model {}",
                posix_quote_arg(cook_id),
                posix_quote_arg(model),
            ),
        },
    ];
    Some(CookRecoveryActions {
        step: super::CookRecoveryStep::none(
            "Commit the dirty candidate, review it, then adopt HEAD with `agent-task recover`.",
        ),
        reason: "The first provider admission refused a dirty checkout. Commit the immutable candidate, record its tracked review, then adopt HEAD through the durable Cook gates without provider patch replay.".to_string(),
        legal_actions: actions.clone(),
        next_actions: actions,
    })
}

/// Timeout left a real worktree candidate that could not be bound to its
/// producing run. Retry and recover --artifact-id are both ineligible
/// until an operator inspects that checkout.
fn unfingerprinted_timeout_worktree_recovery(
    recipe: &super::AgentTaskCookRecipe,
    run_id: &str,
    diagnostic: Option<&Value>,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    prefix: Option<String>,
) -> Option<CookRecoveryActions> {
    let message = diagnostic.and_then(|diagnostic| {
        diagnostic
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| {
                diagnostic
                    .pointer("/deepest_cause/message")
                    .and_then(Value::as_str)
            })
    })?;
    if !message.contains("fingerprinted artifact") {
        return None;
    }
    let worktree = timeout_worktree_path(recipe, run_id, lifecycle_store)?;
    let prefix = prefix.unwrap_or_else(|| super::cook_recovery_command_prefix(run_id));
    let command = |args: &[&str]| super::cook_recovery_command_with_prefix(&prefix, args);
    let inspect = super::AgentTaskCookRecoveryAction {
        action: "inspect_worktree".to_string(),
        command: format!("git -C {} status", posix_quote_arg(&worktree)),
    };
    Some(CookRecoveryActions {
        step: super::CookRecoveryStep::none(
            "Inspect the unfingerprinted timeout worktree; retry is not eligible.",
        ),
        reason: "Timeout left uncommitted worktree changes that could not be fingerprinted as the producing run's patch. Inspect the worktree; retry is not eligible.".to_string(),
        legal_actions: vec![
            super::AgentTaskCookRecoveryAction {
                action: "status".to_string(),
                command: command(&["status", run_id]),
            },
            super::AgentTaskCookRecoveryAction {
                action: "diagnose".to_string(),
                command: command(&["diagnose", run_id]),
            },
            inspect.clone(),
        ],
        next_actions: vec![inspect],
    })
}

fn timeout_worktree_path(
    recipe: &super::AgentTaskCookRecipe,
    run_id: &str,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
) -> Option<String> {
    let from_artifact = lifecycle_store
        .read_aggregate(run_id)
        .ok()
        .and_then(|aggregate| {
            aggregate.outcomes.iter().find_map(|outcome| {
                outcome.artifacts.iter().find_map(|artifact| {
                    artifact
                        .metadata
                        .get("workspace_root")
                        .and_then(Value::as_str)
                        .filter(|root| !root.is_empty())
                        .map(str::to_string)
                })
            })
        });
    from_artifact
        .or_else(|| {
            recipe
                .attempts
                .iter()
                .find(|attempt| attempt.run_id == run_id)
                .and_then(|attempt| attempt.plan.tasks.first())
                .and_then(|task| task.workspace.root.clone())
                .filter(|root| !root.is_empty())
        })
        .or_else(|| {
            super::reconstruct_options(recipe)
                .ok()?
                .workspace
                .source_worktree_path
                .map(|path| path.display().to_string())
                .filter(|path| !path.is_empty())
        })
}

/// The `incomplete_reason` of the attempt's recorded review form when the agent
/// declared the task incomplete. Unreadable evidence yields `None`, leaving the
/// step to the remaining recovery facts.
fn agent_incomplete_reason(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Option<String> {
    let outcome = selected_outcome_for_attempt_in_store(lifecycle_store, run_id).ok()?;
    incomplete_outcome_reason(&outcome)
}

fn incomplete_outcome_reason(outcome: &crate::agent_task::AgentTaskOutcome) -> Option<String> {
    crate::agent_task_review_dossier::AiFilledReviewForm::from_outcome_outputs(&outcome.outputs)
        .ok()
        .flatten()?
        .incomplete_reason()
        .map(str::to_string)
}

/// [`agent_incomplete_reason`] for recovery steps outside this module.
pub(crate) fn attempt_agent_incomplete_reason(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Option<String> {
    agent_incomplete_reason(lifecycle_store, run_id)
}

/// Facts about the attempt's applied candidate that select the replacement
/// gate and publication steps.
#[derive(Debug, Clone, Default)]
struct DeliveredCandidateFacts {
    /// Applied candidate whose gates failed or never completed, without
    /// replacement proof.
    applied_gate_failure: bool,
    regate_ready: bool,
    candidate_code_gate_failure: bool,
    /// Why every gate blocking the applied candidate also fails on the
    /// immutable base, when it does (#20291).
    /// An applied immutable candidate can be checked out even when regate
    /// refuses because the destination no longer matches the checkpoint.
    failed_candidate_checkout: bool,
    /// Verified, unpublished candidate.
    verified_unpublished: bool,
}

/// HEAD of the Cook's destination worktree when the worktree's branch holds
/// commits ahead of the recorded immutable task base (#16181). A terminal
/// `no_changes` attempt in that state is adoptable: the operator's verified
/// commits are the candidate the provider could not produce. Only a Cook
/// sourced with `--cwd` records a source worktree path; every other shape,
/// an absent base, or an unreadable worktree keeps today's recovery. The
/// `adopt` step itself still validates cleanliness and lineage.
fn no_changes_adoption_candidate(recipe: &super::AgentTaskCookRecipe) -> Option<String> {
    let worktree = recipe
        .finalization
        .get("source_worktree_path")?
        .as_str()
        .map(std::path::PathBuf::from)?;
    if !worktree.is_dir() {
        return None;
    }
    let base = super::cook_attempt_workspace::recorded_cook_base(recipe)?;
    head_ahead_of_base(&worktree, &base)
}

/// HEAD of `worktree` when `base` is a strict ancestor of it. Ahead of base
/// means at least one commit between the two; unrelated histories and a HEAD
/// equal to base are not adoptable candidates.
pub(crate) fn head_ahead_of_base(worktree: &std::path::Path, base: &str) -> Option<String> {
    let head = homeboy_core::git::run_git(
        worktree,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        "inspect Cook candidate history",
    )
    .ok()?
    .trim()
    .to_string();
    homeboy_core::git::run_git(
        worktree,
        &["merge-base", "--is-ancestor", base, &head],
        "check Cook candidate ancestry",
    )
    .ok()?;
    let ahead = homeboy_core::git::run_git(
        worktree,
        &["rev-list", "--count", &format!("{base}..{head}")],
        "inspect Cook candidate history",
    )
    .ok()?;
    ahead
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|count| *count > 0)?;
    Some(head)
}

/// Whether `record` holds an applied candidate whose recorded gates passed and
/// that has no publication receipt. Its continuation publishes from that
/// recorded verification instead of re-running gates (#20960).
pub(crate) fn verified_unpublished_candidate(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> bool {
    let delivery = record.cook_delivery().delivery();
    delivered_candidate_facts(Some(record), delivery.as_ref()).verified_unpublished
}

fn delivered_candidate_facts(
    record: Option<&agent_task_lifecycle::AgentTaskRunRecord>,
    delivery: Option<&super::CookDelivery>,
) -> DeliveredCandidateFacts {
    let Some(record) = record else {
        return DeliveredCandidateFacts::default();
    };
    let Some(promotion) = persisted_promotion_from_record(&record.run_id, record)
        .ok()
        .flatten()
    else {
        // A committed candidate whose gates never dispatched has nothing to
        // re-run on the provider side: re-gate it (#19427).
        if stranded_gate_candidate(record) {
            return DeliveredCandidateFacts {
                regate_ready: true,
                ..DeliveredCandidateFacts::default()
            };
        }
        return DeliveredCandidateFacts::default();
    };
    let applied_gate_failure = applied_candidate_needs_replacement_gates(&promotion);
    let verified_unpublished = promotion.applied_with_passing_verdict()
        && promotion
            .candidate
            .as_ref()
            .is_some_and(|candidate| !candidate.tree_sha.is_empty())
        && !delivery.is_some_and(super::CookDelivery::published);
    // An agent-declared incomplete form does not hide regate: an unjudged
    // candidate is re-gated first, and the review-form path stays open (#17802).
    use crate::agent_task_gate::{AgentTaskGateFailureClassification, AgentTaskGateStatus};
    let regate_ready = applied_gate_failure
        && promotion.finalization_blocking_gates().all(|gate| {
            matches!(
                gate.status,
                AgentTaskGateStatus::Deferred
                    | AgentTaskGateStatus::Unavailable
                    | AgentTaskGateStatus::Skipped
            ) || gate.failure_evidence.as_ref().is_some_and(|evidence| {
                evidence.classification == AgentTaskGateFailureClassification::Environment
            })
        });
    DeliveredCandidateFacts {
        applied_gate_failure,
        regate_ready,
        candidate_code_gate_failure: applied_gate_failure
            && record.state().is_terminal()
            && crate::agent_task_feedback::candidate_sha(record).is_some()
            && super::cook_feedback::repairable_gates(&promotion)
                .next()
                .is_some(),
        failed_candidate_checkout: applied_gate_failure && promotion.candidate.is_some(),
        verified_unpublished,
    }
}

/// Whether `record` holds a committed provider candidate whose promotion was
/// never persisted because Lab gate dispatch or transport failed before any
/// gate judged it (#19427). Such an attempt is re-gated, not re-armed.
pub(crate) fn stranded_gate_candidate(record: &agent_task_lifecycle::AgentTaskRunRecord) -> bool {
    record.candidate().is_some()
        && recorded_promotion_report(record.cook_delivery())
            .ok()
            .flatten()
            .is_none()
        && record
            .controller_failure()
            .is_some_and(|failure| gate_non_execution_diagnostic(&failure.diagnostic))
}

/// Whether a recorded controller failure is a gate that never executed.
fn gate_non_execution_diagnostic(diagnostic: &Value) -> bool {
    let text = diagnostic.to_string();
    text.contains("Lab gate transport did not produce verified passing evidence")
        || text.contains("runner.lab_transport_failure")
        || text.contains("RunnerLabTransportFailure")
}

/// Re-gate a committed candidate that has no persisted promotion (#19427).
///
/// The provider's candidate is durable but the gate dispatch failed before
/// promotion recorded it, so there is no applied promotion to replay. This
/// runs the attempt's promotion again from its recorded candidate, with the
/// recorded gates (or the operator's regate replacements), and persists the
/// result. No provider work is dispatched.
pub(crate) fn regate_stranded_candidate(
    run_id: &str,
    gates: crate::agent_task_gate::VerifyGateOptions,
) -> Result<AgentTaskPromotionReport> {
    let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let record = lifecycle_store.read_record(run_id)?;
    if record.candidate().is_none() {
        return Err(Error::validation_invalid_argument(
            "regate",
            "attempt has neither a persisted promotion nor a committed candidate to re-gate",
            Some(run_id.to_string()),
            None,
        ));
    }
    let recipe = super::cook_recipe::load_recipe_for_attempt(run_id, None)?.ok_or_else(|| {
        Error::validation_invalid_argument(
            "regate",
            "candidate has no recipe",
            Some(run_id.to_string()),
            None,
        )
    })?;
    let attempt = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == run_id)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "regate attempt is not declared by the durable cook recipe",
                Some(run_id.to_string()),
                None,
            )
        })?;
    let mut options = super::cook_recipe::reconstruct_options_without_dispatcher(&recipe)?;
    options.identity.initial_run_id = run_id.to_string();
    options.identity.initial_plan = attempt.plan.clone();
    options.gates = gates;
    let report = super::cook_gate_setup::promote_with_operation_claim_in_store(
        &lifecycle_store,
        &options,
        run_id,
    )?;
    lifecycle_store.supersede_continuation_cancellation(run_id)?;
    Ok(report)
}

/// Whether the attempt's applied candidate still has no passing verdict: its
/// gates failed, deferred or never completed and no replacement proof made
/// them green. Publication refuses such a candidate, so nothing may select
/// publication ahead of the verification that clears it (#17494).
pub(crate) fn applied_candidate_awaits_verification(run_id: &str) -> bool {
    agent_task_lifecycle::reconcile_status(run_id)
        .is_ok_and(|record| record_candidate_awaits_verification(&record))
}

pub(crate) fn record_candidate_awaits_verification(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> bool {
    persisted_promotion_from_record(&record.run_id, record)
        .ok()
        .flatten()
        .is_some_and(|promotion| applied_candidate_needs_replacement_gates(&promotion))
}

struct CookRecoveryActions {
    legal_actions: Vec<super::AgentTaskCookRecoveryAction>,
    next_actions: Vec<super::AgentTaskCookRecoveryAction>,
    reason: String,
    /// The one step `agent-task recover` performs for this state.
    step: super::CookRecoveryStep,
}

#[cfg(test)]
/// Standard Cook actions are built once. Lab runtime repair is legal only for
/// the exact failed admission record, so it is kept out of `next_actions`.
fn cook_recovery_actions(
    status: &str,
    run_id: &str,
    recovery_legal: bool,
    blocking_claim: bool,
    retry_admitted: bool,
    exact_checkpoint_candidate_mismatch: bool,
    lab_runtime_recovery: Option<agent_task_lifecycle::AgentTaskLabRuntimeRecovery>,
) -> CookRecoveryActions {
    let record = agent_task_lifecycle::exact_record(run_id).ok();
    cook_recovery_actions_with_prefix(
        record.as_ref(),
        None,
        None,
        Some(agent_task_lifecycle::CookRunState::settled_as_for_test(
            status,
        )),
        run_id,
        record
            .as_ref()
            .is_some_and(agent_task_lifecycle::disconnected_runner_recovery_available),
        false,
        recovery_legal,
        blocking_claim,
        false,
        None,
        retry_admitted,
        None,
        false,
        exact_checkpoint_candidate_mismatch,
        false,
        false,
        None,
        false,
        false,
        None,
        None,
        None,
        DeliveredCandidateFacts::default(),
        None,
        None,
        lab_runtime_recovery,
        None,
    )
}

fn cook_recovery_actions_with_prefix(
    record: Option<&agent_task_lifecycle::AgentTaskRunRecord>,
    regate_hint: Option<&super::cook_recovery::CookRegateHint>,
    recipe: Option<&super::cook_recipe::AgentTaskCookRecipe>,
    run_state: Option<agent_task_lifecycle::CookRunState>,
    run_id: &str,
    disconnected_runner: bool,
    live_driver: bool,
    recovery_legal: bool,
    blocking_claim: bool,
    pending_operator_feedback: bool,
    feedback_handoff: Option<&str>,
    retry_admitted: bool,
    retry_refusal: Option<&str>,
    involuntary_cancellation_retry_admitted: bool,
    exact_checkpoint_candidate_mismatch: bool,
    continuation_rearm_required: bool,
    continuation_completed: bool,
    continuation_refusal: Option<&str>,
    provider_outcome_missing: bool,
    candidate_missing: bool,
    provider_timeout_retry: Option<&str>,
    agent_incomplete_reason: Option<&str>,
    adoptable_candidate_ref: Option<&str>,
    delivered_candidate: DeliveredCandidateFacts,
    post_agent_failure: Option<&str>,
    no_progress: Option<&super::cook_recovery::CookRecoveryNoProgress>,
    lab_runtime_recovery: Option<agent_task_lifecycle::AgentTaskLabRuntimeRecovery>,
    prefix: Option<String>,
) -> CookRecoveryActions {
    // The mutating action is never classified here: it is the one recovery
    // step `agent-task recover` performs, rendered as that command.
    let delivery_blocker = record.and_then(super::cook_recovery::recorded_delivery_blocker);
    let step =
        super::cook_recovery::cook_recovery_step(&super::cook_recovery::CookRecoveryInputs {
            run_state,
            input_error: record.and_then(super::cook_input_error::recorded_cook_input_error),
            recovery_legal,
            disconnected_runner,
            live_driver,
            blocking_claim,
            pending_operator_feedback,
            feedback_handoff,
            retry_admitted,
            retry_refusal,
            involuntary_cancellation_retry_admitted,
            exact_checkpoint_candidate_mismatch,
            continuation_rearm_required,
            continuation_completed,
            continuation_refusal,
            provider_outcome_missing,
            candidate_missing,
            provider_timeout_retry,
            run_id,
            record,
            agent_incomplete_reason,
            adoptable_candidate_ref,
            applied_gate_failure: delivered_candidate.applied_gate_failure,
            regate_ready: delivered_candidate.regate_ready,
            candidate_code_gate_failure: delivered_candidate.candidate_code_gate_failure,
            delivery_blocker: delivery_blocker.as_ref(),
            verified_unpublished: delivered_candidate.verified_unpublished,
            post_agent_failure,
            no_progress,
        });
    if !recovery_legal {
        let reason = match &step {
            super::CookRecoveryStep::None { reason } => reason.clone(),
            _ => unreachable!("an illegal recovery has no step"),
        };
        return CookRecoveryActions {
            legal_actions: Vec::new(),
            next_actions: Vec::new(),
            reason,
            step,
        };
    }

    let prefix = prefix.unwrap_or_else(|| super::cook_recovery_command_prefix(run_id));
    let command = |args: &[&str]| super::cook_recovery_command_with_prefix(&prefix, args);
    let mut actions = vec![
        super::AgentTaskCookRecoveryAction {
            action: "status".to_string(),
            command: command(&["status", run_id]),
        },
        super::AgentTaskCookRecoveryAction {
            action: "diagnose".to_string(),
            command: command(&["diagnose", run_id]),
        },
    ];
    let resolved_hint;
    let regate_hint = if regate_hint.is_none()
        && matches!(
            step,
            super::CookRecoveryStep::Regate | super::CookRecoveryStep::Repair
        ) {
        resolved_hint = super::cook_recovery::CookRegateHint::from_evidence(recipe, record);
        Some(&resolved_hint)
    } else {
        regate_hint
    };
    let mut recovery = step.recovery_actions(&prefix, run_id, regate_hint);
    // The cause of a gate timeout is already known, so its regate leads (#21270).
    let timeout_regate = regate_hint
        .zip(record)
        .and_then(|(hint, record)| hint.timed_out_command(&step, record, run_id));
    if let Some(command) = timeout_regate {
        for action in &mut recovery {
            action.command.clone_from(&command);
        }
        actions.splice(1..1, recovery);
    } else {
        actions.extend(recovery);
    }
    // A gate-green candidate is never stranded behind `status, diagnose`
    // (#19592): when `recover` has no step for it, the candidate itself is
    // still the way forward, checked out into a clean worktree.
    if !live_driver
        && ((delivered_candidate.verified_unpublished && step.action_name().is_none())
            || (delivered_candidate.failed_candidate_checkout
                && step == super::CookRecoveryStep::Regate))
    {
        actions.push(super::AgentTaskCookRecoveryAction {
            action: "candidate_checkout".to_string(),
            command: format!(
                "{} --into <clean-worktree>",
                command(&["candidate", "checkout", run_id])
            ),
        });
    }
    let next_actions = actions.clone();
    if let Some(recovery) = lab_runtime_recovery {
        actions.push(super::AgentTaskCookRecoveryAction {
            action: "refresh_lab_runtime".to_string(),
            command: recovery.command(),
        });
    }
    let names = actions
        .iter()
        .map(|action| action.action.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let reason = format!("Legal recovery actions for this Cook state: {names}.");
    CookRecoveryActions {
        reason,
        legal_actions: actions,
        next_actions,
        step,
    }
}

/// A durable recipe whose attempt never materialized, with no provider work
/// consumed, is recoverable: `recover` continues the exact attempt, which
/// materializes its lifecycle record from the immutable recipe before any
/// provider work. This is the step `plan_cook_recovery` performs for the same
/// state, so the report no longer tells the operator to start over (#19411).
fn recipe_only_recovery(
    record_missing: bool,
    provider_executions_consumed: u64,
    run_id: &str,
    recovery_legal: bool,
    actions: CookRecoveryActions,
) -> (bool, CookRecoveryActions) {
    if !record_missing || provider_executions_consumed > 0 {
        return (recovery_legal, actions);
    }
    let prefix = super::cook_recovery_command_prefix(run_id);
    let command = |args: &[&str]| super::cook_recovery_command_with_prefix(&prefix, args);
    let step = super::CookRecoveryStep::Continue { rearm: false };
    let mut legal_actions = vec![super::AgentTaskCookRecoveryAction {
        action: "status".to_string(),
        command: command(&["status", run_id]),
    }];
    legal_actions.extend(step.recovery_actions(&prefix, run_id, None));
    (
        true,
        CookRecoveryActions {
            reason: format!(
                "The immutable Cook recipe is durable but attempt `{run_id}` never materialized a lifecycle record and no provider work ran. Continue the exact attempt to materialize it from the recipe: {}",
                command(&["recover", run_id])
            ),
            next_actions: legal_actions.clone(),
            legal_actions,
            step,
        },
    )
}

fn exact_checkpoint_candidate_mismatch(diagnostic: &Option<Value>) -> bool {
    diagnostic
        .as_ref()
        .and_then(|diagnostic| diagnostic.pointer("/details/recovery/action"))
        .and_then(Value::as_str)
        == Some("replace_checkpoint")
}

#[cfg(test)]
mod recovery_action_tests {
    use super::*;

    #[test]
    fn reserve_recovery_uses_live_capacity() {
        let recorded = json!({
            "error_code": "resource.capacity_reserve",
            "message": "recorded shortfall",
            "details": {
                "filesystem": "/recorded/filesystem",
                "available_bytes": 90,
                "reserve_bytes": 100,
                "shortfall_bytes": 10
            }
        });
        for available in [100, 150] {
            let live = reprobe_capacity_reserve_failure_with(&recorded, |path| {
                assert_eq!(path, "/recorded/filesystem");
                Some(available)
            });
            assert!(capacity_reserve_recovery_actions(live.as_ref()).is_none());
        }
        let live = reprobe_capacity_reserve_failure_with(&recorded, |_| Some(95)).unwrap();
        assert_eq!(live["details"]["available_bytes"], 95);
        assert_eq!(live["details"]["shortfall_bytes"], 5);
        let actions = capacity_reserve_recovery_actions(Some(&live)).unwrap();
        assert!(actions.reason.contains("95 bytes available"));
        assert!(actions.reason.contains("5 bytes short"));
        let unknown = reprobe_capacity_reserve_failure_with(&recorded, |_| None).unwrap();
        assert!(unknown["details"]["available_bytes"].is_null());
        assert!(capacity_reserve_recovery_actions(Some(&unknown)).is_some());
        assert_eq!(recorded["details"]["available_bytes"], 90);
    }

    #[test]
    fn recovery_actions_follow_the_cook_state_matrix() {
        let cases = [
            (
                "gate_failed",
                true,
                false,
                vec!["status", "diagnose", "resume"],
            ),
            (
                "execution_budget_exhausted",
                false,
                false,
                vec!["status", "diagnose"],
            ),
            ("cancelled", true, false, vec!["status", "diagnose"]),
            (
                "pre_execution_failure",
                true,
                false,
                vec!["status", "diagnose", "retry"],
            ),
            (
                "verification_pending",
                false,
                false,
                vec!["status", "diagnose", "resume"],
            ),
            (
                "finalization_failed",
                false,
                false,
                vec!["status", "diagnose", "resume"],
            ),
            ("review_ready", false, false, vec!["status", "diagnose"]),
            ("gate_failed", false, false, vec!["status", "diagnose"]),
            (
                "promotion_failed",
                false,
                false,
                vec!["status", "diagnose", "resume"],
            ),
            (
                "durable_failure",
                true,
                false,
                vec!["status", "diagnose", "resume"],
            ),
        ];

        for (status, retry_available, exact_checkpoint_candidate_mismatch, expected) in cases {
            let denied = cook_recovery_actions(
                status,
                "cook-state-matrix-attempt-1",
                false,
                false,
                retry_available,
                exact_checkpoint_candidate_mismatch,
                None,
            );
            assert!(denied.legal_actions.is_empty(), "{status}");
            let recovery = cook_recovery_actions(
                status,
                "cook-state-matrix-attempt-1",
                true,
                false,
                retry_available,
                exact_checkpoint_candidate_mismatch,
                None,
            );
            let actions = recovery
                .legal_actions
                .iter()
                .map(|action| action.action.as_str())
                .collect::<Vec<_>>();
            assert_eq!(actions, expected, "{status}");
            assert_eq!(
                recovery.legal_actions[0].command,
                "homeboy agent-task status cook-state-matrix-attempt-1",
                "status recovery must contain only supported CLI arguments"
            );
            assert_eq!(
                recovery.reason,
                format!(
                    "Legal recovery actions for this Cook state: {}.",
                    expected.join(", ")
                ),
                "{status} prose must be derived from the commands"
            );
            assert!(recovery.legal_actions.iter().all(|action| {
                action.command.starts_with("homeboy agent-task ")
                    && action.command.ends_with("cook-state-matrix-attempt-1")
            }));
            // The one mutating action is always the `recover` entry point, and
            // it is offered exactly when the step decision names a step.
            assert_eq!(
                recovery.legal_actions.iter().any(|action| action.command
                    == "homeboy agent-task recover cook-state-matrix-attempt-1"),
                !recovery.step.is_none(),
                "{status} must advertise recover exactly when it can advance"
            );
            assert_eq!(
                recovery.step.action_name().is_some(),
                expected.len() > 2,
                "{status} step and legal actions must agree"
            );
            assert!(recovery.legal_actions.iter().all(|action| {
                !matches!(
                    action.action.as_str(),
                    "promote_selected_candidate"
                        | "review_selected_candidate"
                        | "finalize_selected_candidate"
                )
            }));
        }
    }

    #[test]
    fn exact_checkpoint_mismatch_offers_a_replacement_not_an_illegal_resume() {
        let recovery = cook_recovery_actions(
            "verification_pending",
            "checkpoint-mismatch-attempt-1",
            true,
            false,
            true,
            true,
            None,
        );

        let actions = |actions: &[super::super::AgentTaskCookRecoveryAction]| {
            actions
                .iter()
                .map(|action| (action.action.clone(), action.command.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            actions(&recovery.legal_actions),
            vec![
                (
                    "status".to_string(),
                    "homeboy agent-task status checkpoint-mismatch-attempt-1".to_string()
                ),
                (
                    "diagnose".to_string(),
                    "homeboy agent-task diagnose checkpoint-mismatch-attempt-1".to_string()
                ),
                (
                    "retry".to_string(),
                    "homeboy agent-task recover checkpoint-mismatch-attempt-1".to_string()
                ),
            ]
        );
        assert_eq!(
            actions(&recovery.next_actions),
            actions(&recovery.legal_actions)
        );

        // Only the typed `replace_checkpoint` recovery names a mismatch.
        assert!(exact_checkpoint_candidate_mismatch(&Some(
            serde_json::json!({
                "details": { "recovery": { "action": "replace_checkpoint" } },
            })
        )));
        assert!(!exact_checkpoint_candidate_mismatch(&Some(
            serde_json::json!({
                "details": { "recovery": { "action": "resume" } },
            })
        )));
    }

    /// #19592: a gate-green, unpublished candidate always has a legal forward
    /// action. Publish is the step when it can be taken; when `recover` has
    /// no step, the legal set still names the candidate checkout, never only
    /// `status, diagnose`.
    #[test]
    fn verified_candidate_always_has_a_legal_forward_action() {
        let run_id = "cook-19592-attempt-1";
        let verified = DeliveredCandidateFacts {
            verified_unpublished: true,
            ..DeliveredCandidateFacts::default()
        };
        let actions = |status: &str,
                       live_driver: bool,
                       candidate: DeliveredCandidateFacts,
                       incomplete: Option<&str>| {
            let recovery = cook_recovery_actions_with_prefix(
                None,
                None,
                None,
                Some(agent_task_lifecycle::CookRunState::settled_as_for_test(
                    status,
                )),
                run_id,
                false,
                live_driver,
                true,
                false,
                false,
                None,
                true,
                None,
                false,
                false,
                false,
                false,
                None,
                false,
                false,
                None,
                incomplete,
                None,
                candidate,
                None,
                None,
                None,
                Some("homeboy".to_string()),
            );
            let names = recovery
                .legal_actions
                .iter()
                .map(|action| action.action.clone())
                .collect::<Vec<_>>();
            assert_eq!(
                recovery
                    .next_actions
                    .iter()
                    .map(|action| &action.command)
                    .collect::<Vec<_>>(),
                recovery
                    .legal_actions
                    .iter()
                    .map(|action| &action.command)
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                recovery.reason,
                format!(
                    "Legal recovery actions for this Cook state: {}.",
                    names.join(", ")
                )
            );
            (recovery.step, names, recovery.legal_actions)
        };

        for status in ["candidate_recoverable", "policy_failure"] {
            let (step, names, legal) = actions(status, false, verified.clone(), None);
            assert_eq!(step, super::super::CookRecoveryStep::Publish, "{status}");
            assert_eq!(names, ["status", "diagnose", "publish"], "{status}");
            assert_eq!(
                legal[2].command,
                format!("homeboy agent-task recover {run_id}")
            );
        }

        // The agent declared its green candidate incomplete: `recover` has no
        // step, but the candidate is still reachable.
        let (step, names, legal) = actions(
            "candidate_recoverable",
            false,
            verified.clone(),
            Some("not done"),
        );
        assert!(step.is_none(), "{step:?}");
        assert_eq!(names, ["status", "diagnose", "candidate_checkout"]);
        assert_eq!(
            legal[2].command,
            format!("homeboy agent-task candidate checkout {run_id} --into <clean-worktree>")
        );

        // A live driver owns the Cook, and a Cook without a verified
        // candidate has nothing to check out.
        let (_, names, _) = actions("candidate_recoverable", true, verified, None);
        assert_eq!(names, ["status", "diagnose"]);
        let (_, names, _) = actions(
            "candidate_recoverable",
            false,
            DeliveredCandidateFacts::default(),
            Some("not done"),
        );
        assert_eq!(names, ["status", "diagnose"]);
    }
}

#[cfg(test)]
mod pre_provider_cause_tests {
    use super::*;
    use crate::agent_task::AgentTaskDiagnostic;

    #[test]
    fn harvest_dirty_workspace_is_a_shared_pre_provider_cause() {
        let diagnostic = AgentTaskDiagnostic {
            class: "agent_task.committed_harvest_dirty_workspace".to_string(),
            message: "refusing committed-change harvest from a workspace with pre-existing uncommitted changes"
                .to_string(),
            data: json!({ "status": " M user-edit.txt" }),
        };

        let (phase, class, value) =
            pre_provider_diagnostic_cause(0, std::iter::once(&diagnostic)).expect("cause");

        assert_eq!(phase, "committed_harvest_preflight");
        assert_eq!(class, "agent_task.committed_harvest_dirty_workspace");
        assert_eq!(value["message"], diagnostic.message);
        assert!(pre_provider_diagnostic_cause(1, std::iter::once(&diagnostic)).is_none());
    }
}

fn lab_handoff_runtime_recovery(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<agent_task_lifecycle::AgentTaskLabRuntimeRecovery> {
    if record.runner_phase().failure()["phase"].as_str() != Some("lab_staging_controller") {
        return None;
    }
    let recovery: agent_task_lifecycle::AgentTaskLabRuntimeRecovery = serde_json::from_value(
        record
            .runner_phase()
            .failure()
            .pointer("/details/lab_handoff_runtime_recovery")?
            .clone(),
    )
    .ok()?;
    recovery.is_valid().then_some(recovery)
}

#[cfg(test)]
mod replacement_gate_supervision_tests {
    use std::time::Duration;

    /// Regression for #15856: the declared no-progress and wall-clock budgets
    /// reach replacement gates instead of the gate runner's 300s default.
    #[test]
    fn replacement_gates_use_declared_budgets() {
        let gates = crate::agent_task_gate::VerifyGateOptions {
            gate_timeout_seconds: 2100,
            gate_no_progress_timeout_seconds: 1500,
            ..Default::default()
        };
        let supervision = gates.foreground_supervision();
        assert_eq!(supervision.timeout, Duration::from_secs(2100));
        assert_eq!(supervision.no_progress_timeout, Duration::from_secs(1500));
        assert_eq!(
            supervision.heartbeat_interval,
            gates.gate_heartbeat_interval()
        );
    }
}

#[cfg(test)]
mod replacement_green_gate_status_tests {
    use super::*;

    fn replacement(gates: Value) -> AgentTaskPromotionReport {
        serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-promotion-report/v1",
            "status": "applied",
            "source": {"kind": "aggregate", "task_id": "task", "run_id": "run-16236"},
            "to_worktree": "homeboy@16236",
            "target": {"worktree": "homeboy@16236", "path": "/tmp/homeboy-16236"},
            "candidate": {"base_sha": "base", "candidate_sha": "patch", "tree_sha": "sha"},
            "deterministic_gates": gates,
            "operator_notification": {"status": "completed", "message": "complete"},
            "verified_base": {"base": "main", "sha": "verified-base"},
            "provenance": {}
        }))
        .expect("replacement report fixture")
    }

    #[test]
    fn non_green_replacement_gate_is_refused_naming_the_blocking_gate() {
        let report = replacement(serde_json::json!([
            {"id": "gate-0", "status": "succeeded", "command": ["sh", "-c", "true"], "exit_code": 0},
            {"id": "gate-1", "status": "failed", "command": ["sh", "-c", "cargo test"], "exit_code": 101}
        ]));

        let error = validate_replacement_proof_finalization_eligibility("run-16236", &report)
            .expect_err("non-green replacement gate is rejected");

        // Replacement proof is refused by the one candidate-proof rule (#19807).
        assert!(
            error
                .message
                .contains("candidate gates are not finalization-eligible (blocking gate `gate-1`)"),
            "{}",
            error.message
        );
        assert!(error.message.contains("--regate"), "{}", error.message);
    }
}

fn infrastructure_acceptance(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    promotion: &AgentTaskPromotionReport,
    receipt: Option<&RecoveryPublicationReceipt>,
) -> Result<Option<agent_task_lifecycle::InfrastructureWaiver>> {
    if !promotion.infrastructure_only_blocking_gates() {
        return Ok(None);
    }
    let record = store.read_record(run_id)?;
    Ok(RecoveryPublicationReceipt::acceptance(receipt, &record)
        .filter(|acceptance| {
            serde_json::to_value(promotion).ok().as_ref() == Some(&acceptance.promotion)
        })
        .and_then(|acceptance| acceptance.waiver.clone()))
}

fn gate_override_evidence(receipt: &Value, label: &str) -> AgentTaskReviewEvidence {
    let gates = receipt["gate_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let field = |name: &str| receipt[name].as_str().unwrap_or_default();
    let digest = receipt["report_sha256"]
        .as_str()
        .map(|digest| format!("; report SHA-256: {digest}"))
        .unwrap_or_default();
    AgentTaskReviewEvidence::new(
        format!(
            "{label}: gate(s) {gates} overridden by {}. Reason: {}. Candidate: {}{digest}.",
            field("operator"),
            field("reason"),
            field("candidate_sha")
        ),
        None,
    )
}

/// Each non-empty line of operator evidence becomes a reviewer evidence entry.
pub(crate) fn operator_acceptance_evidence(text: &str) -> Vec<AgentTaskReviewEvidence> {
    text.lines()
        .map(|line| line.trim().trim_start_matches(['-', '*']).trim())
        .filter(|line| !line.is_empty())
        .map(|line| {
            AgentTaskReviewEvidence::new(format!("Operator-verified acceptance: {line}"), None)
        })
        .collect()
}
