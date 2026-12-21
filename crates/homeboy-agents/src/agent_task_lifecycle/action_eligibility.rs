use super::{AgentTaskRunRecord, CookRunPhase, CookRunState};
use crate::agent_task_schedule::AgentTaskPlan;
use homeboy_control_plane_contract::{
    ControlPlaneAction, ControlPlaneActionAvailability, ControlPlaneActionConfirmation,
    ControlPlaneActionEligibility, ControlPlaneActionEligibilityReport, RunId,
    CONTROL_PLANE_ACTION_ELIGIBILITY_SCHEMA,
};

/// Canonical non-mutating lifecycle action policy for CLI, daemon, and API projections.
/// Every decision projects the one [`CookRunState`] and its legal actions; this
/// report adds only transport and input preconditions. Mutation commands
/// revalidate these snapshot decisions under their own locks.
pub fn lifecycle_action_eligibility(
    record: &AgentTaskRunRecord,
    plan: Option<&AgentTaskPlan>,
) -> ControlPlaneActionEligibilityReport {
    lifecycle_action_eligibility_fenced(record, plan, false)
}

/// `fenced` is the Cook index's mission fence ([`super::cook_cancellation_fence`]).
pub(crate) fn lifecycle_action_eligibility_fenced(
    record: &AgentTaskRunRecord,
    plan: Option<&AgentTaskPlan>,
    fenced: bool,
) -> ControlPlaneActionEligibilityReport {
    let state = CookRunState::of_at(
        record,
        chrono::Utc::now(),
        &super::run_owner::SupervisorJobs::default(),
    )
    .with_cook_index_fence(fenced);
    project_action_eligibility(record, plan, &state)
}

fn project_action_eligibility(
    record: &AgentTaskRunRecord,
    plan: Option<&AgentTaskPlan>,
    state: &CookRunState,
) -> ControlPlaneActionEligibilityReport {
    if record.metadata.get("cook_id").is_some() && super::legal_actions(state).is_empty() {
        return ControlPlaneActionEligibilityReport {
            schema: CONTROL_PLANE_ACTION_ELIGIBILITY_SCHEMA.to_string(),
            run: RunId::new(&record.run_id).expect("validated durable run ID"),
            actions: Vec::new(),
        };
    }
    let cancellation = if !state.allows(ControlPlaneAction::Cancel) {
        unavailable(format!(
            "agent-task run '{}' is already terminal with state {} and no live owner",
            record.run_id,
            state.phase.as_str()
        ))
    } else {
        match super::cancellation::ensure_rooted_exact_cancellation_supported(record) {
            Ok(()) => available("run is non-terminal and its ownership transport is supported"),
            Err(error) => unavailable(error.message),
        }
    };
    let resume = resume_availability(record, state);
    let placement_update = placement_update_availability(record, state);
    let retry = retry_availability(record, state, plan);
    let reconcile = reconcile_availability(record, state);

    ControlPlaneActionEligibilityReport {
        schema: CONTROL_PLANE_ACTION_ELIGIBILITY_SCHEMA.to_string(),
        run: RunId::new(&record.run_id).expect("durable run IDs are validated before persistence"),
        actions: vec![
            action(
                ControlPlaneAction::Cancel,
                cancellation,
                ControlPlaneActionConfirmation::Required,
                Vec::new(),
                true,
                "agent_task_run",
            ),
            action(
                ControlPlaneAction::Recover,
                resume,
                ControlPlaneActionConfirmation::None,
                Vec::new(),
                true,
                "agent_task_run",
            ),
            action(
                ControlPlaneAction::PlacementUpdate,
                placement_update,
                ControlPlaneActionConfirmation::Required,
                vec!["placement"],
                true,
                "agent_task_run",
            ),
            action(
                ControlPlaneAction::Retry,
                retry,
                ControlPlaneActionConfirmation::Required,
                Vec::new(),
                true,
                "agent_task_run",
            ),
            action(
                ControlPlaneAction::Reconcile,
                reconcile,
                ControlPlaneActionConfirmation::None,
                Vec::new(),
                true,
                "agent_task_run",
            ),
        ],
    }
}

/// The `recover` entry for a single-run read, derived from the recovery step
/// that read already projected (`ControlPlaneRun::recovery`) so the API and
/// `recover` name the same step. A run without a Cook recovery projection
/// recovers by continuing, so it mirrors the continuation entry. Record writes never
/// compute it: it reads the recovery planner, which is read-time only.
pub(crate) fn recover_entry(
    recovery: Option<&homeboy_control_plane_contract::ControlPlaneRecovery>,
    report: &ControlPlaneActionEligibilityReport,
) -> ControlPlaneActionEligibility {
    let continuation = report
        .actions
        .iter()
        .find(|entry| entry.action == ControlPlaneAction::Recover);
    let decision = match recovery {
        Some(recovery) if recovery.step != "none" => available(recovery.step.clone()),
        Some(recovery) => unavailable(format!(
            "no recovery step is available; inspect with `{}`",
            recovery.command
        )),
        None => match continuation {
            Some(entry) if entry.availability == ControlPlaneActionAvailability::Available => {
                available("resume")
            }
            Some(entry) => unavailable(entry.reason.clone()),
            None => unavailable("run has no recovery step"),
        },
    };
    action(
        ControlPlaneAction::Recover,
        decision,
        ControlPlaneActionConfirmation::None,
        Vec::new(),
        true,
        "agent_task_run",
    )
}

/// Reconcile is offered exactly when the fleet reconciler would select the run.
///
/// Both read the one liveness rule, `liveness_for_record` (the classifier
/// behind `runs list --kind agent-task --active` and the daemon reconcile tick). This report used
/// to apply its own narrower test (`Running` without a live local owner), so it
/// advertised Reconcile for a runner-backed run with a fresh heartbeat that the
/// reconciler would leave alone, and withheld it for an ownerless queued run
/// that the reconciler cancels.
fn reconcile_availability(
    record: &AgentTaskRunRecord,
    state: &CookRunState,
) -> (ControlPlaneActionAvailability, String) {
    if dead_candidate_adoption_owner(record) {
        return available("candidate adoption owner is gone");
    }
    if state.terminal {
        return unavailable("terminal runs have no ownership to reconcile");
    }
    let liveness = state.liveness;
    if liveness.is_reconcilable() {
        available(format!(
            "run liveness is {}; no authoritative owner holds it",
            liveness.as_str()
        ))
    } else {
        unavailable(
            "run has a live owner, runner, or admission; reconciliation would cancel live work",
        )
    }
}

fn dead_candidate_adoption_owner(record: &AgentTaskRunRecord) -> bool {
    record.candidate_adoption.as_ref().is_some_and(|adoption| {
        (adoption.state == "verification_running"
            && super::lifecycle_candidate_adoption::adoption_owner_is_missing(record))
            || (adoption.state == "interrupted"
                && matches!(adoption.phase.as_str(), "owner_stale" | "gate_orphaned"))
    })
}

fn placement_update_availability(
    record: &AgentTaskRunRecord,
    state: &CookRunState,
) -> (ControlPlaneActionAvailability, String) {
    if state.phase != CookRunPhase::Queued || !super::is_unmaterialized_cook_admission(record) {
        return unavailable("placement updates require a queued unmaterialized Cook admission");
    }
    if record.metadata["provider_executions"]
        .as_array()
        .is_some_and(|executions| !executions.is_empty())
        || record
            .detached_handoff()
            .is_some_and(|handoff| handoff.materializing_attempt_run_id.is_some())
    {
        return unavailable("execution ownership has crossed the placement-update safety boundary");
    }
    available("explicit local placement can be confirmed before provider execution")
}

fn action(
    action: ControlPlaneAction,
    decision: (ControlPlaneActionAvailability, String),
    confirmation: ControlPlaneActionConfirmation,
    required_inputs: Vec<&str>,
    idempotent: bool,
    result_resource_type: &str,
) -> ControlPlaneActionEligibility {
    ControlPlaneActionEligibility {
        action,
        availability: decision.0,
        reason: decision.1,
        confirmation,
        required_inputs: required_inputs.into_iter().map(str::to_string).collect(),
        idempotent,
        requires_revalidation: true,
        result_resource_type: result_resource_type.to_string(),
    }
}

fn available(reason: impl Into<String>) -> (ControlPlaneActionAvailability, String) {
    (ControlPlaneActionAvailability::Available, reason.into())
}

fn unavailable(reason: impl Into<String>) -> (ControlPlaneActionAvailability, String) {
    (ControlPlaneActionAvailability::Unavailable, reason.into())
}

fn indeterminate(reason: impl Into<String>) -> (ControlPlaneActionAvailability, String) {
    (ControlPlaneActionAvailability::Indeterminate, reason.into())
}

fn resource_guard_blocks_replay(record: &AgentTaskRunRecord, state: &CookRunState) -> bool {
    matches!(
        state.phase,
        CookRunPhase::Failed | CookRunPhase::PartialFailure
    ) && homeboy_runner_contract::find_resource_guard_stop(&record.metadata).is_some()
}

fn resume_availability(
    record: &AgentTaskRunRecord,
    state: &CookRunState,
) -> (ControlPlaneActionAvailability, String) {
    if state.recoverable
        && record.runner_id().is_some()
        && record.runner_job_id().is_some()
        && record.metadata["cook_id"].as_str().is_some()
    {
        let cook_id = record.metadata["cook_id"]
            .as_str()
            .expect("checked cook_id");
        return unavailable(format!(
            "candidate_recoverable holds an unpromoted candidate; resume only re-reads terminal evidence and cannot verify it: recover the cook with `homeboy agent-task recover {cook_id}`"
        ));
    }
    if resource_guard_blocks_replay(record, state) {
        return unavailable(
            "runner resource guard stopped this attempt; resume would hit the same guard",
        );
    }
    if super::has_pending_detached_cook_handoff(record)
        && matches!(
            record.detached_admission(),
            Some(super::DetachedAdmission::PreSupervisor | super::DetachedAdmission::StepAdmitted)
        )
    {
        return unavailable(
            "pre-supervisor Cook admission has no replayable request; rerun the original Cook invocation to reclaim a dead or expired launcher",
        );
    }
    if state.terminal && record.runner_id().is_some() && record.runner_job_id().is_some() {
        return available(
            "terminal runner evidence may be reprojected idempotently without reopening execution",
        );
    }
    if let Some(waiting) = &state.waiting_owner {
        return available(format!(
            "live {}; recover takes the run over from it",
            waiting.describe()
        ));
    }
    match state.phase {
        CookRunPhase::Queued => {
            if record.is_controller_pre_provider_phase()
                && record.metadata["phase"] == "source_materialization"
            {
                return unavailable("source materialization is controller-owned and has no runner job yet; watch or cancel this exact attempt");
            }
            if super::is_transport_proxy(record)
                || (record.runner_id().is_some()
                    && record
                        .metadata
                        .get("phase")
                        .and_then(serde_json::Value::as_str)
                        == Some("retry"))
            {
                return unavailable(if record.runner_job_id().is_some() {
                    "runner-owned transport proxy has a live job; watch or reconcile the runner job instead of dispatching again"
                } else {
                    "runner-owned transport proxy must be continued by its owning runner; use the runner-scoped agent-task run command instead of resume"
                });
            }
            if super::is_unmaterialized_cook_admission(record) {
                return available(
                    "unmaterialized Cook admission can be explicitly rearmed after remediation and revalidates runner eligibility",
                );
            }
            available("queued run can re-enter execution")
        }
        CookRunPhase::Running => {
            if state.liveness.is_reconcilable() {
                available("running record has no live local owner")
            } else if state.live_owner {
                unavailable("run has an authoritative live local owner")
            } else {
                indeterminate("owner cannot be verified without reconciliation")
            }
        }
        _ => unavailable("terminal runs cannot be resumed"),
    }
}

fn retry_availability(
    record: &AgentTaskRunRecord,
    state: &CookRunState,
    plan: Option<&AgentTaskPlan>,
) -> (ControlPlaneActionAvailability, String) {
    if resource_guard_blocks_replay(record, state) {
        return unavailable(
            "runner resource guard stopped this attempt; retry would hit the same guard",
        );
    }
    // A terminal Cook can also reserve a revision for operator feedback.
    // Let durable Cook admission decide that case, not generic run eligibility.
    if state.fenced {
        return unavailable("Cook mission was cancelled; retries are not admitted");
    }
    let terminal_cook = state.terminal && record.metadata["cook_id"].is_string();
    if !state.retryable && !terminal_cook {
        return unavailable("retry requires a failed, cancelled, or partial-failure run");
    }
    if record.acceptance.as_ref().is_some_and(|acceptance| {
        acceptance.repair_attempts > 1
            || (acceptance.repair_attempts > 0
                && acceptance.verdict != super::AgentTaskAcceptanceVerdict::Rejected)
    }) {
        return unavailable("acceptance rejection repair budget is exhausted for this lineage");
    }
    if super::is_unmaterialized_cook_admission(record) {
        return unavailable(super::unmaterialized_cook_retry_error(record).message);
    }
    if record.metadata["cook_id"].is_string() {
        let admission = super::AgentTaskLifecycleStore::from_environment().and_then(|store| {
            crate::agent_task_service::retry_admission_for_projection(&store, &record.run_id)
        });
        match admission {
            Ok(crate::agent_task_service::RetryProjectionAdmission::DurableCook) => {
                return available(
                "durable Cook retry is admitted; runtime admission will be revalidated before execution",
            )
            }
            Ok(crate::agent_task_service::RetryProjectionAdmission::GenericLifecycle) if !state.retryable => {
                return unavailable("generic retry requires a failed, cancelled, or partial-failure run");
            }
            Ok(crate::agent_task_service::RetryProjectionAdmission::GenericLifecycle) => {
                return available(
                    "generic lifecycle retry is admitted; runtime admission will be revalidated before execution",
                )
            }
            Err(error) => return unavailable(format!(
                "durable Cook retry is unavailable: {}; inspect this exact attempt with: homeboy agent-task status {}",
                error.message, record.run_id
            )),
        }
    }
    match plan {
        Some(plan) if super::plan_has_retry_materialization_identity(plan) => {
            indeterminate(
                "durable plan is materializable; retry lineage and runtime admission require store preflight",
            )
        }
        Some(_) => unavailable("durable plan lacks retry materialization identity"),
        None => indeterminate("durable plan was unavailable to the eligibility projection"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_lifecycle_contract::RunExecutionState;

    fn record(state: RunExecutionState) -> AgentTaskRunRecord {
        serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-run/v1", "run_id": "run", "plan_id": "plan",
            "state": state, "submitted_at": "2026-01-01T00:00:00Z", "plan_path": "/plan"
        }))
        .expect("record")
    }

    fn decision(
        report: &ControlPlaneActionEligibilityReport,
        action: ControlPlaneAction,
    ) -> ControlPlaneActionAvailability {
        report
            .actions
            .iter()
            .find(|candidate| candidate.action == action)
            .expect("action")
            .availability
    }

    #[test]
    fn lifecycle_action_contract_covers_every_durable_state() {
        for state in [
            RunExecutionState::Queued,
            RunExecutionState::Running,
            RunExecutionState::Succeeded,
            RunExecutionState::CandidateRecoverable,
            RunExecutionState::PartialFailure,
            RunExecutionState::Failed,
            RunExecutionState::Cancelled,
        ] {
            let report = lifecycle_action_eligibility(&record(state), None);
            assert_eq!(report.schema, CONTROL_PLANE_ACTION_ELIGIBILITY_SCHEMA);
            // Naming the contract rather than counting it: a bare length made
            // every legitimate action addition look like a regression without
            // saying which action changed.
            assert_eq!(
                report
                    .actions
                    .iter()
                    .map(|entry| entry.action)
                    .collect::<Vec<_>>(),
                vec![
                    ControlPlaneAction::Cancel,
                    ControlPlaneAction::Recover,
                    ControlPlaneAction::PlacementUpdate,
                    ControlPlaneAction::Retry,
                    ControlPlaneAction::Reconcile,
                ]
            );
            if state.is_terminal() {
                assert_eq!(
                    decision(&report, ControlPlaneAction::Cancel),
                    ControlPlaneActionAvailability::Unavailable
                );
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn reconcile_cancel_and_recover_share_run_owner_liveness() {
        use super::super::cook_run_state::classify_liveness;
        use super::super::run_owner::SupervisorJobs;
        use super::super::{
            ExecutionStepProcess, ExecutionSupervisor, RunOwnerRole, StoredRunOwner,
        };
        use crate::agent_task_service::AgentTaskLiveness;
        use serde_json::json;
        use AgentTaskLiveness::{Active, Stale, Unreconciled};
        use ControlPlaneActionAvailability::{Available, Indeterminate, Unavailable};

        let now = chrono::Utc::now();
        let pid = std::process::id();
        let identity = homeboy_core::process::process_start_identity(pid)
            .unwrap()
            .unwrap();
        let other_identity = match identity.clone() {
            homeboy_core::process::ProcessStartIdentity::Linux { starttime_ticks } => {
                homeboy_core::process::ProcessStartIdentity::Linux {
                    starttime_ticks: starttime_ticks + 1,
                }
            }
            homeboy_core::process::ProcessStartIdentity::Macos {
                start_seconds,
                start_microseconds,
            } => homeboy_core::process::ProcessStartIdentity::Macos {
                start_seconds: start_seconds + 1,
                start_microseconds,
            },
        };
        let job_id = uuid::Uuid::new_v4();
        let owner = StoredRunOwner::for_test;
        let process = |pid, identity| ExecutionStepProcess {
            intent_id: "step".into(),
            job_id: Some(job_id.to_string()),
            pid,
            process_start_identity: identity,
        };
        let cases = [
            (
                "live step",
                None,
                Some(process(pid, Some(identity.clone()))),
                None,
                Active,
                Indeterminate,
            ),
            (
                "reused step PID",
                None,
                Some(process(pid, Some(other_identity.clone()))),
                None,
                Stale,
                Available,
            ),
            (
                "superseded step",
                None,
                Some(ExecutionStepProcess {
                    intent_id: "superseded".into(),
                    ..process(pid, Some(identity.clone()))
                }),
                None,
                Stale,
                Available,
            ),
            // A matching admitted step with missing start evidence still fences recovery.
            (
                "unverifiable step",
                None,
                Some(process(pid, None)),
                None,
                Active,
                Indeterminate,
            ),
            (
                "live supervisor",
                None,
                None,
                Some(SupervisorJobs::observed([job_id])),
                Active,
                Indeterminate,
            ),
            (
                "dead supervisor",
                None,
                None,
                Some(SupervisorJobs::observed([])),
                Stale,
                Available,
            ),
            (
                "unverifiable supervisor",
                None,
                None,
                Some(SupervisorJobs::default()),
                Stale,
                Available,
            ),
            ("legacy metadata only", None, None, None, Stale, Available),
            // The stored runner owner, live, reused and unverifiable.
            (
                "live runner",
                Some(owner(RunOwnerRole::Runner, pid, Some(identity.clone()))),
                None,
                None,
                Active,
                Unavailable,
            ),
            (
                "reused runner PID",
                Some(owner(
                    RunOwnerRole::Runner,
                    pid,
                    Some(other_identity.clone()),
                )),
                None,
                None,
                Stale,
                Available,
            ),
            (
                "unverifiable runner",
                Some(owner(RunOwnerRole::Runner, u32::MAX, None)),
                None,
                None,
                Unreconciled,
                Available,
            ),
        ];
        for (label, owner, step, jobs, liveness, recover) in cases {
            let mut record = record(RunExecutionState::Running);
            if let Some(owner) = owner {
                record.set_run_owner_for_test(owner);
            }
            let legacy = step.is_none() && jobs.is_none();
            record.set_current_execution_intent_for_test("step");
            if let Some(step) = step {
                record
                    .execution_custody_mut(&crate::agent_task_lifecycle::SealedWrite::for_test())
                    .step = Some(step);
            }
            if jobs.is_some() {
                let supervisor =
                    ExecutionSupervisor::supervising(job_id.to_string(), &record.run_id);
                record
                    .execution_custody_mut(&crate::agent_task_lifecycle::SealedWrite::for_test())
                    .supervisor = Some(supervisor);
            }
            if legacy {
                record.metadata["execution_step_owner"] =
                    json!(process(pid, Some(identity.clone())));
                record.metadata["local_cook_supervisor"] = json!({
                    "job_id": job_id,
                    "job_type": homeboy_core::daemon::step_job::STEP_JOB_TYPE,
                    "state": "supervising",
                    "pinned_run_id": record.run_id,
                });
            }
            let jobs = jobs.unwrap_or_else(|| SupervisorJobs::observed([job_id]));
            let record: AgentTaskRunRecord =
                serde_json::from_value(serde_json::to_value(&record).unwrap()).unwrap();
            if legacy {
                let custody = record.execution_custody().expect("scheduling fence");
                assert!(custody.step.is_none() && custody.supervisor.is_none());
            }
            let state = CookRunState::of_at(&record, now, &jobs);
            let report = project_action_eligibility(&record, None, &state);
            assert_eq!(classify_liveness(&record, now, &jobs), liveness, "{label}");
            assert_eq!(
                decision(&report, ControlPlaneAction::Cancel),
                Available,
                "{label}"
            );
            assert_eq!(
                decision(&report, ControlPlaneAction::Reconcile),
                if liveness == Active {
                    Unavailable
                } else {
                    Available
                },
                "{label}"
            );
            assert_eq!(
                decision(&report, ControlPlaneAction::Recover),
                recover,
                "{label}"
            );
        }
    }

    /// For each process role below, check the owner and its fencing consumer.
    /// The runner's consumers are covered by the action eligibility table above.
    #[test]
    fn every_stored_owner_role_reads_one_liveness() {
        use super::super::run_owner::{live_run_owner_pid, OwnerLiveness};
        use super::super::{
            annotate_local_provider_ownership, LocalProviderOwnerDecision, ProcessOwner,
            RunOwnerRole, StoredRunOwner,
        };
        use crate::agent_task_scheduler::persisted_claim_is_recoverable_for_test;
        use crate::agent_task_service::replacement_gate_execution_owner_live;
        use serde_json::json;

        let pid = std::process::id();
        let identity = homeboy_core::process::process_start_identity(pid)
            .unwrap()
            .unwrap();
        let reused = match identity.clone() {
            homeboy_core::process::ProcessStartIdentity::Linux { starttime_ticks } => {
                homeboy_core::process::ProcessStartIdentity::Linux {
                    starttime_ticks: starttime_ticks + 1,
                }
            }
            homeboy_core::process::ProcessStartIdentity::Macos {
                start_seconds,
                start_microseconds,
            } => homeboy_core::process::ProcessStartIdentity::Macos {
                start_seconds: start_seconds + 1,
                start_microseconds,
            },
        };
        let evidence = [
            ("live", pid, Some(identity), OwnerLiveness::Live, false),
            (
                "reused PID",
                pid,
                Some(reused.clone()),
                OwnerLiveness::Dead,
                false,
            ),
            (
                "unverifiable",
                u32::MAX,
                None,
                OwnerLiveness::Unverifiable,
                false,
            ),
            (
                "reused postprocess claim PID",
                pid,
                Some(reused),
                OwnerLiveness::Dead,
                true,
            ),
        ];
        // What the role's consumer decides, as the owner liveness it observed.
        // Promotion and replacement gates only fence on a live owner, so
        // every other owner reads as dead to them.
        let consumer = |role: RunOwnerRole, record: &mut AgentTaskRunRecord| match role {
            RunOwnerRole::Promotion | RunOwnerRole::CandidateAdoption => {
                match live_run_owner_pid(record, role) {
                    Some(_) => OwnerLiveness::Live,
                    None => OwnerLiveness::Dead,
                }
            }
            RunOwnerRole::Provider => {
                record.metadata["provider_executions"] = json!([{ "state": "running" }]);
                let decision = annotate_local_provider_ownership(record);
                match record.metadata["provider_executions"][0]["owner_state"].as_str() {
                    Some("live") => {
                        assert!(matches!(decision, LocalProviderOwnerDecision::StayRunning));
                        OwnerLiveness::Live
                    }
                    Some("identity_mismatch") => {
                        assert!(matches!(
                            decision,
                            LocalProviderOwnerDecision::Interrupted { .. }
                        ));
                        OwnerLiveness::Dead
                    }
                    _ => {
                        // An unverifiable owner of a running provider fences it.
                        assert!(matches!(decision, LocalProviderOwnerDecision::StayRunning));
                        OwnerLiveness::Unverifiable
                    }
                }
            }
            RunOwnerRole::ReplacementGate => {
                record
                    .replacement_gate_execution_mut(
                        &crate::agent_task_lifecycle::SealedWrite::for_test(),
                    )
                    .fence = Some(crate::agent_task_lifecycle::ReplacementGateFence::Controller);
                match replacement_gate_execution_owner_live(record) {
                    Some(true) => OwnerLiveness::Live,
                    _ => OwnerLiveness::Dead,
                }
            }
            _ => unreachable!("not a process role"),
        };
        for (label, pid, start_identity, expected, postprocess_claim) in evidence {
            if postprocess_claim {
                let owner = ProcessOwner {
                    pid,
                    start_identity,
                    boot_id: None,
                };
                assert_eq!(owner.liveness(), expected, "{label}");
                assert!(persisted_claim_is_recoverable_for_test(owner), "{label}");
                continue;
            }
            for role in [
                RunOwnerRole::Promotion,
                RunOwnerRole::Provider,
                RunOwnerRole::ReplacementGate,
                RunOwnerRole::CandidateAdoption,
            ] {
                let mut record = record(RunExecutionState::Running);
                record.set_run_owner_for_test(StoredRunOwner::for_test(
                    role,
                    pid,
                    start_identity.clone(),
                ));
                let owner = record.run_owner(role).expect("stored owner");
                assert_eq!(owner.liveness(), expected, "{role:?} {label}");
                let fences_only_live = matches!(
                    role,
                    RunOwnerRole::Promotion
                        | RunOwnerRole::ReplacementGate
                        | RunOwnerRole::CandidateAdoption
                );
                let answer = if fences_only_live && expected != OwnerLiveness::Live {
                    OwnerLiveness::Dead
                } else {
                    expected
                };
                assert_eq!(consumer(role, &mut record), answer, "{role:?} {label}");
            }
        }

        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = super::super::AgentTaskLifecycleStore::new(context.path_roots());
        let jobs = homeboy_core::api_jobs::JobStore::open_without_reconciliation(
            store.observation_db_path(),
        )
        .unwrap();
        let live = jobs.create_running("owner-test").id;
        let dead = jobs.create("owner-test").id;
        jobs.cancel(dead, "finished").unwrap();
        for role in [
            RunOwnerRole::RecoveryStep,
            RunOwnerRole::RuntimeAdmission,
            RunOwnerRole::ContinuationScheduler,
            RunOwnerRole::LabAdmission,
        ] {
            for (id, expected) in [
                (live, OwnerLiveness::Live),
                (dead, OwnerLiveness::Dead),
                (uuid::Uuid::new_v4(), OwnerLiveness::Unverifiable),
            ] {
                let mut record = record(RunExecutionState::Running);
                record.set_run_owner_for_test(StoredRunOwner::job(
                    role,
                    super::super::DaemonJobOwner::new(id.to_string()),
                ));
                let record: AgentTaskRunRecord =
                    serde_json::from_value(serde_json::to_value(record).unwrap()).unwrap();
                let owner = record.daemon_run_owner(role).expect("stored daemon owner");
                assert_eq!(owner.job_id, id.to_string(), "{role:?}");
                assert_eq!(
                    owner.ledger_liveness(store.job_ledger().as_ref()),
                    expected,
                    "{role:?}"
                );
            }
        }
    }

    #[test]
    fn reconcile_availability_is_the_fleet_reconcilers_liveness_rule() {
        let now = chrono::Utc::now();
        let fresh = now.to_rfc3339();
        let old = (now - chrono::Duration::hours(6)).to_rfc3339();

        // A runner-backed run with a fresh heartbeat: the reconciler leaves it
        // alone, so Reconcile must not be advertised.
        let mut runner_fresh = record(RunExecutionState::Running);
        runner_fresh.metadata["runner_id"] = serde_json::json!("homeboy-lab");
        runner_fresh.metadata["runner_job_id"] = serde_json::json!("accepted-job");
        runner_fresh.updated_at = Some(fresh);

        // A queued run with no owner and an old timestamp: the reconciler
        // cancels it, so Reconcile must be advertised.
        let mut queued_orphan = record(RunExecutionState::Queued);
        queued_orphan.updated_at = Some(old.clone());

        // A running run with an aged heartbeat and no owner signal.
        let mut running_stale = record(RunExecutionState::Running);
        running_stale.updated_at = Some(old);

        for (label, fixture, expected) in [
            (
                "runner_fresh",
                &runner_fresh,
                ControlPlaneActionAvailability::Unavailable,
            ),
            (
                "queued_orphan",
                &queued_orphan,
                ControlPlaneActionAvailability::Available,
            ),
            (
                "running_stale",
                &running_stale,
                ControlPlaneActionAvailability::Available,
            ),
        ] {
            let liveness = crate::agent_task_service::liveness_for_record(fixture, now);
            let advertised = decision(
                &lifecycle_action_eligibility(fixture, None),
                ControlPlaneAction::Reconcile,
            );
            assert_eq!(
                advertised,
                expected,
                "{label}: liveness {}",
                liveness.as_str()
            );
            assert_eq!(
                advertised == ControlPlaneActionAvailability::Available,
                liveness.is_reconcilable(),
                "{label}: eligibility and the reconciler must agree"
            );
        }
    }

    #[test]
    fn unmaterialized_cook_resume_is_projected_as_idempotent() {
        let mut record = record(RunExecutionState::Queued);
        record.set_unmaterialized_admission_for_test(
            super::super::UnmaterializedAdmissionState::BlockedRunnerUnavailable,
            "",
            serde_json::json!({}),
        );
        let report = lifecycle_action_eligibility(&record, None);
        let resume = report
            .actions
            .iter()
            .find(|action| action.action == ControlPlaneAction::Recover)
            .expect("resume action");
        assert!(resume.idempotent);
        assert_eq!(
            resume.availability,
            ControlPlaneActionAvailability::Available
        );
        assert!(resume.reason.contains("explicitly rearmed"));
        assert!(
            !resume.reason.contains("scheduled"),
            "the step owns its wait"
        );
    }

    #[test]
    fn queued_runner_proxy_retry_is_not_resumable_but_local_queue_is() {
        let mut proxy = record(RunExecutionState::Queued);
        proxy.metadata["kind"] = serde_json::json!("lab_offload_controller_proxy");
        proxy.metadata["runner_id"] = serde_json::json!("runner-7");
        proxy.metadata["phase"] = serde_json::json!("retry");

        let resume = lifecycle_action_eligibility(&proxy, None)
            .actions
            .into_iter()
            .find(|action| action.action == ControlPlaneAction::Recover)
            .expect("resume action");
        assert_eq!(
            resume.availability,
            ControlPlaneActionAvailability::Unavailable
        );
        assert!(resume.reason.contains("owning runner"));

        let local = lifecycle_action_eligibility(&record(RunExecutionState::Queued), None);
        assert_eq!(
            decision(&local, ControlPlaneAction::Recover),
            ControlPlaneActionAvailability::Available
        );
    }

    #[test]
    fn candidate_recoverable_cook_resume_names_recover() {
        let mut record = record(RunExecutionState::CandidateRecoverable);
        record.metadata["runner_id"] = serde_json::json!("runner-7");
        record.metadata["runner_job_id"] = serde_json::json!("job-7");
        record.metadata["cook_id"] = serde_json::json!("cook-15732");

        let resume = lifecycle_action_eligibility(&record, None)
            .actions
            .into_iter()
            .find(|entry| entry.action == ControlPlaneAction::Recover)
            .expect("resume action");
        assert_eq!(
            resume.availability,
            ControlPlaneActionAvailability::Unavailable
        );
        assert!(resume
            .reason
            .contains("homeboy agent-task recover cook-15732"));
    }

    #[test]
    fn unmaterialized_admission_does_not_bypass_resume_safety_preconditions() {
        let stale = |record: &mut AgentTaskRunRecord| {
            record.set_unmaterialized_admission_for_test(
                super::super::UnmaterializedAdmissionState::BlockedRunnerStale,
                "",
                serde_json::json!({}),
            )
        };
        for state in [RunExecutionState::Cancelled, RunExecutionState::Succeeded] {
            let mut record = record(state);
            stale(&mut record);
            assert_eq!(
                decision(
                    &lifecycle_action_eligibility(&record, None),
                    ControlPlaneAction::Recover
                ),
                ControlPlaneActionAvailability::Unavailable
            );
        }

        let mut running = record(RunExecutionState::Running);
        stale(&mut running);
        running.set_runner_pid_for_test(std::process::id());
        assert_eq!(
            decision(
                &lifecycle_action_eligibility(&running, None),
                ControlPlaneAction::Recover
            ),
            ControlPlaneActionAvailability::Unavailable
        );
    }

    #[test]
    fn failed_unmaterialized_cook_retry_requires_a_fresh_cook() {
        let mut record = record(RunExecutionState::Failed);
        record.set_unmaterialized_admission_for_test(
            super::super::UnmaterializedAdmissionState::Queued,
            "",
            serde_json::json!({
                "admission_inputs": {
                    "cook_id": "run",
                    "argv": ["agent-task", "cook", "--run-id", "run"]
                }
            }),
        );

        let report =
            lifecycle_action_eligibility(&record, Some(&AgentTaskPlan::new("empty", vec![])));

        assert_eq!(
            decision(&report, ControlPlaneAction::Retry),
            ControlPlaneActionAvailability::Unavailable
        );
    }

    #[test]
    fn placement_update_is_available_only_before_execution_ownership() {
        let mut record = record(RunExecutionState::Queued);
        record.set_unmaterialized_admission_for_test(
            super::super::UnmaterializedAdmissionState::BlockedRunnerUnavailable,
            "",
            serde_json::json!({ "admission_inputs": { "argv": ["homeboy"] } }),
        );
        assert_eq!(
            decision(
                &lifecycle_action_eligibility(&record, None),
                ControlPlaneAction::PlacementUpdate
            ),
            ControlPlaneActionAvailability::Available
        );
        record.metadata["provider_executions"] = serde_json::json!([{ "state": "running" }]);
        assert_eq!(
            decision(
                &lifecycle_action_eligibility(&record, None),
                ControlPlaneAction::PlacementUpdate
            ),
            ControlPlaneActionAvailability::Unavailable
        );
    }

    #[test]
    fn cancel_is_available_for_a_live_owner_staging_job_or_pending_runner_transport() {
        let mut recovered = record(RunExecutionState::CandidateRecoverable);
        recovered.set_runner_pid_for_test(std::process::id());

        let mut staging = record(RunExecutionState::Queued);
        staging.metadata["lab_staging_controller_job_id"] = serde_json::json!("controller-job");

        let mut submission = record(RunExecutionState::Queued);
        submission.metadata["runner_submission_intent"] = serde_json::json!({
            "state": "pending",
            "runner_id": "homeboy-lab",
            "submission_key": "agent-task:v1:homeboy-lab:run",
        });

        for (label, record) in [
            ("live owner after candidate recovery", recovered),
            ("rooted controller staging", staging),
            ("pending runner transport", submission),
        ] {
            assert_eq!(
                decision(
                    &lifecycle_action_eligibility(&record, None),
                    ControlPlaneAction::Cancel
                ),
                ControlPlaneActionAvailability::Available,
                "{label}"
            );
        }
    }
}
