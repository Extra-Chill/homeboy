//! Candidate-adoption lifecycle for agent-task Cook runs.
//!
//! Adopting a candidate is the entry point of a Cook attempt: it opens the
//! adoption gate, heartbeats and checkpoints gate progress, honors cancellation,
//! finishes the adoption, and reconciles adopted state back onto the run record.
//! It also reconstructs the authenticated pre-provider recovery outcome that lets
//! an externally prepared immutable candidate be admitted after a transport
//! failure. Extracted from `lifecycle_ops` so the adoption state machine stays
//! reviewable in isolation.

use super::run_owner::live_run_owner_pid;
use super::RunOwnerRole::CandidateAdoption;
use super::*;

/// Project the authoritative candidate adoption of a Cook alias onto its parent
/// record from the indexed attempts in the injected store.
///
/// A pure projection: an attempt whose adoption owner died is shown as
/// interrupted here, and that transition is persisted only when the attempt
/// itself is converged (#15718). Every attempt is read from the same
/// installation the index came from (#7505).
pub(crate) fn project_cook_alias_adoption_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
    index: &AgentTaskCookIndex,
) {
    let mut selected: Option<(
        bool,
        String,
        usize,
        String,
        AgentTaskCandidateAdoptionAttempt,
    )> = None;

    for (index_order, indexed_attempt) in index.attempts.iter().enumerate() {
        let Ok(mut attempt_record) = lifecycle_store.read_record(&indexed_attempt.run_id) else {
            continue;
        };
        project_interrupted_adoption(&mut attempt_record);
        let Some(adoption) = attempt_record.candidate_adoption().cloned() else {
            continue;
        };
        let candidate = (
            adoption.is_active(),
            adoption.updated_at.clone(),
            index_order,
            indexed_attempt.run_id.clone(),
            adoption,
        );
        let replace = selected.as_ref().is_none_or(|current| {
            candidate.0 & !current.0
                // Among equally active or inactive attempts, the newest
                // adoption timestamp wins; index order breaks timestamp ties.
                || (candidate.0 == current.0
                    && (candidate.1.as_str(), candidate.2)
                        > (current.1.as_str(), current.2))
        });
        if replace {
            selected = Some(candidate);
        }
    }

    if let Some((_, _, _, adoption_run_id, adoption)) = selected {
        record.adoption_run_id = Some(adoption_run_id);
        record.project_candidate_adoption(Some(adoption));
    } else {
        record.adoption_run_id = None;
        record.project_candidate_adoption(None);
    }
}

pub fn start_candidate_adoption_with_rerun_policy(
    run_id: &str,
    candidate_sha: &str,
    ai_model: &str,
    active_gate: &str,
    rerun_completed_gates: bool,
) -> Result<AgentTaskRunRecord> {
    start_candidate_adoption_with_policy(
        run_id,
        candidate_sha,
        ai_model,
        active_gate,
        rerun_completed_gates,
        false,
    )
}

pub(crate) fn start_candidate_adoption_with_policy(
    run_id: &str,
    candidate_sha: &str,
    ai_model: &str,
    active_gate: &str,
    rerun_completed_gates: bool,
    replace_interrupted: bool,
) -> Result<AgentTaskRunRecord> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        run_id,
        candidate_sha,
        ai_model,
        active_gate,
        rerun_completed_gates,
        replace_interrupted,
    )
}

pub fn start_candidate_adoption_with_policy_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    candidate_sha: &str,
    ai_model: &str,
    active_gate: &str,
    rerun_completed_gates: bool,
    replace_interrupted: bool,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let candidate_sha = candidate_sha.to_string();
    let ai_model = ai_model.to_string();
    let active_gate = active_gate.to_string();
    let kind = AgentTaskAdvance::CandidateAdoption;
    let record = lifecycle_store.advance_when(&run_id, kind, |record, write| {
        let now = now_timestamp();
        let mut replacement = None;
        let owner_live = live_run_owner_pid(record, CandidateAdoption).is_some();
        let superseded_recovery_intent = record.current_execution_intent_id().map(str::to_string);
        if let Some(existing) = record.candidate_adoption_mut(write).as_mut() {
            if existing.gate_process_group.is_some_and(|pgid| {
                homeboy_engine_primitives::command::process_group_is_running(pgid).unwrap_or(false)
            }) {
                return false;
            }
            if existing.state == "verification_running" {
                if owner_live {
                    return false;
                }
                existing.state = "interrupted".to_string();
                existing.phase = "owner_stale".to_string();
                existing.updated_at = now.clone();
                existing.terminal_error = Some("adoption owner process is not running".to_string());
            }
            if existing.state == "interrupted" && replace_interrupted {
                replacement = Some(existing.clone());
            } else if existing.state == "interrupted"
                && existing.candidate_sha == candidate_sha
                && existing.ai_model == ai_model
            {
                existing.state = "verification_running".to_string();
                existing.phase = "verification".to_string();
                existing.active_gate = active_gate.clone();
                existing.heartbeat_at = now.clone();
                existing.updated_at = now.clone();
                existing.resume_count += 1;
                existing.terminal_error = None;
                existing.superseded_recovery_intent = superseded_recovery_intent;
                record.hand_run_owner_to_current_process(write, CandidateAdoption);
                record.updated_at = Some(now);
                return true;
            }
            if existing.state == "completed"
                && existing.candidate_sha == candidate_sha
                && existing.ai_model == ai_model
                && !rerun_completed_gates
                || (existing.state == "interrupted" && replacement.is_none())
            {
                return false;
            }
            if replacement.is_none() && existing.state == "failed" {
                replacement = Some(existing.clone());
            }
        }
        if let Some(replacement) = replacement {
            record
                .candidate_acceptance_mut(write)
                .adoption_replacements
                .push(replacement);
        }
        *record.candidate_adoption_mut(write) = Some(AgentTaskCandidateAdoptionAttempt {
            candidate_sha: candidate_sha.clone(),
            ai_model: ai_model.clone(),
            state: "verification_running".to_string(),
            phase: "verification".to_string(),
            active_gate: active_gate.clone(),
            started_at: now.clone(),
            updated_at: now.clone(),
            heartbeat_at: now.clone(),
            gate_process_group: None,
            gate_started_at: None,
            gate_timeout_seconds: None,
            gate_output_tail: String::new(),
            gate_last_progress_ms_ago: None,
            gate_progress: None,
            resume_count: 0,
            terminal_error: None,
            completed_at: None,
            cancel_requested_at: None,
            result: None,
            remediation_run_id: None,
            remediation_status_command: None,
            superseded_recovery_intent,
        });
        record.hand_run_owner_to_current_process(write, CandidateAdoption);
        record.updated_at = Some(now);
        true
    })?;
    record
        .filter(|record| live_run_owner_pid(record, CandidateAdoption) == Some(std::process::id()))
        .ok_or_else(|| Error::validation_invalid_argument(
            "candidate_ref",
            "candidate adoption conflicts with an existing durable attempt; use its immutable candidate SHA and model after recovery",
            Some(candidate_sha),
            None,
        ))
}

pub(crate) fn checkpoint_candidate_adoption_remediation_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    remediation_run_id: &str,
) -> Result<()> {
    // Decided from the record read under the lock, so the checkpoint can never
    // replace adoption progress another writer committed (#15718).
    let checkpointed = lifecycle_store.advance_when(
        &sanitize_run_id(run_id),
        AgentTaskAdvance::CandidateAdoption,
        |record, write| {
            let Some(attempt) = record.candidate_adoption_mut(write).as_mut() else {
                return false;
            };
            let now = now_timestamp();
            attempt.state = "verification_running".to_string();
            attempt.phase = "provider_remediation".to_string();
            attempt.active_gate = "provider remediation".to_string();
            attempt.updated_at = now.clone();
            attempt.heartbeat_at = now;
            attempt.remediation_run_id = Some(remediation_run_id.to_string());
            attempt.remediation_status_command =
                Some(format!("homeboy agent-task status {remediation_run_id}"));
            true
        },
    )?;
    if checkpointed.is_none() {
        return Err(Error::validation_invalid_argument(
            "run_id",
            "candidate adoption remediation requires an active adoption",
            Some(run_id.to_string()),
            None,
        ));
    }
    Ok(())
}

pub(crate) fn start_candidate_adoption_gate_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    command: &str,
    process_group: u32,
    timeout_seconds: u64,
) -> Result<()> {
    let run_id = sanitize_run_id(run_id);
    lifecycle_store.advance_when(
        &run_id,
        AgentTaskAdvance::CandidateAdoption,
        |record, write| {
            let Some(attempt) = record.candidate_adoption_mut(write).as_mut() else {
                return false;
            };
            if attempt.state != "verification_running" {
                return false;
            }
            let now = now_timestamp();
            attempt.phase = "gate_running".to_string();
            attempt.active_gate = command.to_string();
            attempt.gate_process_group = Some(process_group);
            attempt.gate_started_at = Some(now.clone());
            attempt.gate_timeout_seconds = Some(timeout_seconds);
            attempt.gate_output_tail.clear();
            attempt.gate_last_progress_ms_ago = None;
            attempt.gate_progress = None;
            attempt.heartbeat_at = now.clone();
            attempt.updated_at = now.clone();
            record.updated_at = Some(now);
            true
        },
    )?;
    Ok(())
}

pub(crate) fn heartbeat_candidate_adoption_gate_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    visibility: crate::agent_task_gate::AgentTaskGateVisibility,
    reveal_policy: crate::agent_task_gate::AgentTaskGateRevealPolicy,
    status: &crate::agent_task_gate::AgentTaskGateLiveStatus,
) -> Result<()> {
    let status = match (visibility, reveal_policy) {
        (
            crate::agent_task_gate::AgentTaskGateVisibility::Private,
            crate::agent_task_gate::AgentTaskGateRevealPolicy::SummaryOnly,
        ) => crate::agent_task_gate::AgentTaskGateLiveStatus {
            output_tail: "private gate output withheld".to_string(),
            ..Default::default()
        },
        (
            crate::agent_task_gate::AgentTaskGateVisibility::Private,
            crate::agent_task_gate::AgentTaskGateRevealPolicy::Redacted,
        ) => crate::agent_task_gate::AgentTaskGateLiveStatus {
            output_tail: "private gate progress redacted".to_string(),
            ..Default::default()
        },
        (
            crate::agent_task_gate::AgentTaskGateVisibility::Private,
            crate::agent_task_gate::AgentTaskGateRevealPolicy::NoDetail,
        ) => crate::agent_task_gate::AgentTaskGateLiveStatus::default(),
        _ => status.clone(),
    };
    let run_id = sanitize_run_id(run_id);
    lifecycle_store.advance_when(
        &run_id,
        AgentTaskAdvance::CandidateAdoption,
        |record, write| {
            let Some(attempt) = record.candidate_adoption_mut(write).as_mut() else {
                return false;
            };
            if attempt.state != "verification_running" {
                return false;
            }
            let now = now_timestamp();
            attempt.heartbeat_at = now.clone();
            attempt.updated_at = now.clone();
            attempt.gate_output_tail = status.output_tail.clone();
            attempt.gate_last_progress_ms_ago = status.last_progress_ms_ago;
            attempt.gate_progress = status.progress.clone();
            record.updated_at = Some(now);
            true
        },
    )?;
    Ok(())
}

pub(crate) fn candidate_adoption_cancel_requested_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<bool> {
    Ok(lifecycle_store
        .read_record(&sanitize_run_id(run_id))?
        .candidate_adoption()
        .is_some_and(|attempt| attempt.state == "cancel_requested" || attempt.state == "cancelled"))
}

pub(crate) fn checkpoint_candidate_adoption_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    phase: &str,
    active_gate: &str,
) -> Result<()> {
    let run_id = sanitize_run_id(run_id);
    lifecycle_store.advance_when(
        &run_id,
        AgentTaskAdvance::CandidateAdoption,
        |record, write| {
            let Some(attempt) = record.candidate_adoption_mut(write).as_mut() else {
                return false;
            };
            if attempt.state != "verification_running" {
                return false;
            }
            let now = now_timestamp();
            attempt.phase = phase.to_string();
            attempt.active_gate = active_gate.to_string();
            attempt.updated_at = now.clone();
            attempt.heartbeat_at = now.clone();
            record.updated_at = Some(now);
            true
        },
    )?;
    Ok(())
}

pub fn finish_candidate_adoption_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    error: Option<String>,
    supersede_pre_execution_failure: bool,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    // Only a direct successful adoption replaces the failed attempt's
    // execution result. A completed adoption can instead have dispatched
    // remediation, whose successor remains authoritative.
    let record = if error.is_none() && supersede_pre_execution_failure {
        // A terminal transition: decide from the stored record and commit at
        // its revision (#15718).
        lifecycle_store.transition_when(&run_id, |current, write| {
            let mut next = current.clone();
            if !finish_candidate_adoption_attempt(&mut next, write, &error) {
                return None;
            }
            set_run_state(&mut next, RunExecutionState::Succeeded);
            Some(AgentTaskTransition::CommitRecord {
                prepared: Box::new(next),
            })
        })?
    } else {
        lifecycle_store.advance_when(
            &run_id,
            AgentTaskAdvance::CandidateAdoption,
            |record, write| finish_candidate_adoption_attempt(record, write, &error),
        )?
    };
    Ok(record.unwrap_or(lifecycle_store.read_record(&run_id)?))
}

/// Close the run's candidate-adoption attempt. `false` when there is none or
/// it was cancelled, which leaves the record untouched.
fn finish_candidate_adoption_attempt(
    record: &mut AgentTaskRunRecord,
    write: &SealedWrite,
    error: &Option<String>,
) -> bool {
    let Some(attempt) = record.candidate_adoption_mut(write).as_mut() else {
        return false;
    };
    if attempt.state == "cancelled" || attempt.state == "cancel_requested" {
        return false;
    }
    let now = now_timestamp();
    attempt.updated_at = now.clone();
    attempt.heartbeat_at = now.clone();
    attempt.completed_at = Some(now.clone());
    attempt.terminal_error = error.clone();
    attempt.state = if error.is_some() {
        "failed"
    } else {
        "completed"
    }
    .to_string();
    attempt.phase = "terminal".to_string();
    record.release_run_owner(write, CandidateAdoption);
    record.updated_at = Some(now);
    true
}

pub fn record_candidate_adoption_result_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    result: Value,
) -> Result<()> {
    let run_id = sanitize_run_id(run_id);
    lifecycle_store.advance_when(
        &run_id,
        AgentTaskAdvance::CandidateAdoption,
        |record, write| {
            let Some(attempt) = record.candidate_adoption_mut(write).as_mut() else {
                return false;
            };
            attempt.result = Some(result.clone());
            attempt.updated_at = now_timestamp();
            record.updated_at = Some(attempt.updated_at.clone());
            true
        },
    )?;
    Ok(())
}

pub(crate) fn reconcile_candidate_adoption(
    record: &mut AgentTaskRunRecord,
    write: &SealedWrite,
) -> bool {
    if !project_interrupted_adoption(record) {
        return false;
    }
    let now = now_timestamp();
    if let Some(attempt) = record.candidate_adoption_mut(write).as_mut() {
        attempt.updated_at = now.clone();
    }
    record.release_run_owner(write, CandidateAdoption);
    record.updated_at = Some(now);
    true
}

/// A projected alias already checked the source attempt's owner. The owner
/// on the resolved record does not apply to that projection.
pub(crate) fn adoption_owner_is_missing(record: &AgentTaskRunRecord) -> bool {
    record.adoption_run_id.is_none() && live_run_owner_pid(record, CandidateAdoption).is_none()
}

/// Read-only projections apply the same interruption rule without inventing a
/// new update timestamp or persisting an owner transition.
pub(crate) fn project_interrupted_adoption(record: &mut AgentTaskRunRecord) -> bool {
    if !adoption_owner_is_missing(record) {
        return false;
    }
    let Some(mut attempt) = record.candidate_adoption().cloned() else {
        return false;
    };
    if attempt.state != "verification_running" {
        return false;
    }
    attempt.state = "interrupted".to_string();
    attempt.phase = if attempt.gate_process_group.is_some_and(|pgid| {
        homeboy_engine_primitives::command::process_group_is_running(pgid).unwrap_or(false)
    }) {
        "gate_orphaned"
    } else {
        "owner_stale"
    }
    .to_string();
    attempt.terminal_error = Some(if attempt.phase == "gate_orphaned" {
        "adoption controller stopped while its gate process group remains live; cancel the adoption before resuming"
    } else {
        "adoption owner process is not running; rerun adopt with the recorded candidate SHA to resume"
    }.to_string());
    record.project_candidate_adoption(Some(attempt));
    true
}

pub fn candidate_adoption_recovery_outcome(
    record: &AgentTaskRunRecord,
    task: &AgentTaskRequest,
) -> Option<AgentTaskOutcome> {
    let expired_handoff = record.lab_handoff().is_some_and(|handoff| {
        record.state() == RunExecutionState::Cancelled
            && record.totals.is_none()
            && record.artifact_refs.is_empty()
            && record.provider_handles().is_empty()
            && record.latest_executor_evidence().is_none()
            && record.lab_handoff_validation_error().is_none()
            && handoff.runner_job_id.is_none()
            && record.runner_phase().phase.as_deref() == Some("handoff_rejected")
            && record.provider_executions_consumed() == 0
            && record
                .runner_phase()
                .managed_recovery
                .as_ref()
                .is_some_and(|recovery| recovery.reason == EXPIRED_LAB_HANDOFF_REASON)
    });
    let failure = record.runner_phase().failure();
    let recovery_matches_failure =
        match candidate_adoption_recovery_eligibility(&failure["candidate_adoption_recovery"]) {
            Some(CandidateAdoptionRecoveryEligibility::PreProviderTransportFailure) => matches!(
                failure["phase"].as_str(),
                Some("lab_handoff_preacceptance" | "transport_dispatcher_prepare")
            ),
            Some(CandidateAdoptionRecoveryEligibility::DirtyDestinationFirstProviderAdmission) => {
                failure["details"]["dirty_candidate_adoption"]["reason"]
                    == "first_provider_admission"
            }
            None => false,
        };
    let eligible_failed_preexecution = matches!(
        record.state(),
        RunExecutionState::Failed | RunExecutionState::Succeeded
    ) && record.provider_executions_consumed() == 0
        && record.provider_handles().is_empty()
        && no_runner_job_recorded(record)
        && record.provider_runtime().iter().all(|runtime| {
            runtime.external_runtime_ids.is_empty()
                && runtime.metadata["evidence_source"] == "canonical_executor_outcome"
        })
        && recovery_matches_failure;
    (expired_handoff || eligible_failed_preexecution).then(|| {
        let phase = failure["phase"]
            .as_str()
            .unwrap_or("lab_handoff_preacceptance");
        let mut outcome = build_pre_execution_failure_outcome(
            &record.run_id,
            task,
            phase,
            &Error::internal_unexpected(EXPIRED_LAB_HANDOFF_REASON.to_string()),
        );
        if eligible_failed_preexecution {
            outcome.metadata["candidate_adoption_recovery"] =
                failure["candidate_adoption_recovery"].clone();
        }
        outcome
    })
}

fn no_runner_job_recorded(record: &AgentTaskRunRecord) -> bool {
    record.runner_job_id().is_none()
}

/// Schema tag stamped on the pre-provider candidate-adoption recovery marker
/// produced when an adoptable Cook admission fails before any provider executes. It is the
/// single source of truth for that marker's identity across the adoption
/// pipeline (recording, promotion eligibility, publication eligibility).
pub(crate) const CANDIDATE_ADOPTION_RECOVERY_SCHEMA: &str =
    "homeboy/agent-task-candidate-adoption-recovery/v1";

/// Parse the authenticated pre-provider recovery marker that authorizes
/// adopting an externally prepared candidate whose original attempt never ran
/// a provider.
///
/// This is the *one* definition of that check. The adoption recovery pipeline
/// validates the same marker at several independent boundaries (candidate
/// source resolution, promotion eligibility, publication eligibility); routing
/// them all through here keeps those boundaries from drifting apart — the drift
/// that made this path regress repeatedly (issue #8983).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CandidateAdoptionRecoveryEligibility {
    PreProviderTransportFailure,
    DirtyDestinationFirstProviderAdmission,
}

pub(crate) fn candidate_adoption_recovery_eligibility(
    recovery: &Value,
) -> Option<CandidateAdoptionRecoveryEligibility> {
    if recovery["schema"] != CANDIDATE_ADOPTION_RECOVERY_SCHEMA
        || recovery["provider_executions_consumed"] != 0
    {
        return None;
    }
    match recovery["reason"].as_str()? {
        "pre_provider_transport_failure" => {
            Some(CandidateAdoptionRecoveryEligibility::PreProviderTransportFailure)
        }
        "dirty_destination_first_provider_admission" => {
            Some(CandidateAdoptionRecoveryEligibility::DirtyDestinationFirstProviderAdmission)
        }
        _ => None,
    }
}
