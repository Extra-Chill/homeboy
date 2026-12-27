//! Agent-task run service: discovery/liveness reporting, stale-run
//! reconciliation, plan execution lifecycle, and the deterministic cook
//! orchestration cycle. Split out of a former single-file god-module into
//! concern submodules; this `mod.rs` only wires the submodules together and
//! re-exports their public surface so existing call sites keep resolving
//! `crate::agent_task_service::*` unchanged.

pub use crate::agent_task_gate::failure_excerpt::gate_failure_excerpt_from_value;

mod candidate_proof;
pub use candidate_proof::{
    candidate_proof, CandidateGateProof, CandidateProof, CandidateProofRefusal, CandidateScope,
    ReplacementGateProofKind,
};
mod cook;
mod cook_admission;
mod cook_ci;
mod cook_driver;
mod cook_follow_up;
mod cook_gate_setup;
mod cook_local_dispatch;
mod cook_preacceptance;
mod cook_projections;
mod cook_published_workspace;
mod cook_spine;
mod cook_timeout;
mod cook_workspace;
pub use cook_ci::{
    cook_ci_next_actions, cook_ci_reason, cook_ci_status, repoll_cook_ci, AWAITING_CI_PHASE,
    CI_RETRYING_STATUS,
};
pub(crate) mod cook_activity;
mod cook_admission_key;
mod cook_adoption;
pub(crate) mod task_cook_reservation;
pub use cook_admission_key::{
    acquire_cook_admission_key, precheck_cook_admission_key, CookAdmissionKeyClaim,
    COOK_ADMISSION_KEY_METADATA,
};
pub use task_cook_reservation::unrecorded_cook_admission_status;
/// Per-attempt Cook timeline `agent-task status` reports (#17893).
mod cook_attempt_timeline;
/// Fresh provider attempts start from a clean Cook base tree; gate-guided
/// attempts start from the previous candidate (#18916).
pub(crate) mod cook_attempt_workspace;
pub use cook_attempt_timeline::{
    cook_attempt_timeline, cook_attempt_timeline_in_store, CookAttemptTiming,
};
pub use cook_attempt_workspace::{
    gate_cook_base, gate_cook_target_branch, rebased_gate_base, AttemptWorkspaceNotAtBase,
};
mod cook_baseline;
mod cook_dependency_setup;
mod cook_pre_provider_wait;
pub use cook_pre_provider_wait::{
    cook_pre_provider_wait, cook_pre_provider_wait_at, cook_pre_provider_wait_line,
    cook_runner_heartbeat_in_store, cook_runner_heartbeat_line,
};
mod cook_timeline_phase;
pub use cook_timeline_phase::{
    cook_timeline_phase_at, cook_timeline_phase_in_store, cook_timeline_phase_line,
    refine_cook_phase, CookTimelinePhase, COOK_TIMELINE_PHASE_SCHEMA,
};
mod cook_budget;
mod cook_delivery;
/// The named readers of the artifacts the `cook_delivery` record holds.
mod cook_delivery_artifacts;
pub(crate) mod cook_external_resolution;
pub use cook_external_resolution::supersede_refused_cook;
mod cook_summary;
pub(crate) use cook_summary::cook_summary_in_store;
pub use cook_summary::{
    cook_status_summary, cook_summary, cook_summary_for_run, CookStatusSummary,
};
mod cook_status_batch;
pub use cook_status_batch::{
    cook_status_batch, cook_status_batch_in_store, CookStatusBatch, CookStatusBatchSelection,
    CookStatusRow, COOK_STATUS_BATCH_SCHEMA,
};
mod cook_continuation;
/// `agent-task cook-feedback`: record review feedback and queue its consumer.
mod cook_feedback;
mod cook_feedback_work;
mod cook_steer;
pub use cook_feedback::{
    resolve_cook_feedback, submit_cook_feedback, submit_cook_gate_feedback, CookFeedbackSubmission,
    COOK_FEEDBACK_RESULT_SCHEMA,
};
pub use cook_feedback_work::register_cook_feedback_work;
pub(crate) use cook_feedback_work::target_repair_queued;

mod cook_ship;
pub use cook_ship::{cook_ship_intent, cook_ship_status, COOK_SHIP_INTENT_KIND};
pub(crate) use cook_steer::{amend_non_live_prompt, carry_admission_input, execution_mailbox};
pub use cook_steer::{bind_runner_input, cook_steers, steer_cook};
mod cook_lineage;
pub(crate) mod cook_pre_execution;
mod cook_prior_candidate;
mod cook_promotion;
pub(crate) use cook_promotion::operator_acceptance_evidence;
mod cook_recipe;
mod cook_retention;
pub use cook_retention::register_cook_retention;
/// Repro gates that must fail on the Cook base and pass on the candidate.
mod cook_repro;
mod cook_review_continuation;
mod cook_self_review;
mod cook_task_pr;
pub(crate) mod cook_test_baseline;
pub use cook_repro::{CookReproBaseEvidence, CookReproBaseResult};
mod cook_hydration_failure;
mod cook_input_error;
pub use cook_input_error::closed_cook_pull_request;
/// One row per Cook for `agent-task list`.
mod cook_list;
/// The one Cook recovery decision and its `agent-task recover` executor.
mod cook_recovery;
/// Detached Cook execution as a daemon `step` with an admitted environment.
mod cook_step;
/// Resource supervision of a running Cook against its declared budgets.
mod cook_supervision;
pub use cook_list::{
    cook_elapsed_seconds, list_cooks, CookList, CookListOptions, CookListRow, COOK_LIST_SCHEMA,
};
mod discovery;
mod lab_admission;
pub use lab_admission::{
    admission_queue_blocker, cook_admission_wait, cook_controller_behind_wait, execution_step_wait,
    local_run_exists, project_pressure_holders, queued_admission, step_admission_wait,
    QueuedAdmission,
};
mod execution;
mod execution_step;
mod gate_failure;
mod gate_replacement;
pub use gate_replacement::{replace_live_gate, GATE_REPLACEMENT_REPORT_SCHEMA};
/// Read-only process-tree activity sampling for a running Cook.
///
/// Lived in `homeboy-core` as a top-level module even though `cook_activity`
/// here was its only consumer anywhere in the workspace (#11143). Kept `pub`
/// so the sampling primitives stay addressable evidence rather than becoming
/// unreachable internals.
pub mod process_activity;
mod promotion_service;
mod reconcile;
mod status_support;
pub use gate_failure::{first_rejecting_gate, gate_failure_projection, gate_failure_summaries};
/// Shared daemon lifecycle for newly submitted orchestration work.
mod work_job;

/// The promotion request is defined once in `agent_task_promotion`; the service
/// layer re-exports it so existing importers keep one canonical type.
pub use crate::agent_task_promotion::AgentTaskPromotionRequest;
pub(crate) use cook::review_form_from_aggregate;
pub use cook::*;
pub use cook_activity::{worktree_files_changed, CookActivityProbe, CookProviderActivity};
pub use cook_admission::{intentional_no_change_from_aggregate, runner_reported_success};
pub use cook_adoption::*;
pub use cook_baseline::*;
pub use cook_budget::*;
pub use cook_continuation::*;
pub use cook_delivery::publication_receipt;
#[cfg(any(test, feature = "test-support"))]
pub use cook_delivery::test_support::*;
pub(crate) use cook_delivery::{
    inline_only, CookDeliveryState, PartialDelivery, RecoveryReviewForm,
};
pub use cook_delivery::{
    CookDelivery, CookDeliveryArtifacts, CookDeliveryBlocker, CookDeliveryBlockerCode,
    CookDeliveryCandidate, CookDeliveryDestination, CookDeliveryGate, CookDeliveryLifecycle,
    CookDeliveryPublication, CookDeliveryRecord, CookManualPublication, CookOutcome,
    CookPublishedRevision,
};
pub use cook_delivery_artifacts::*;
pub use cook_dependency_setup::{plan_cook_dependency_setup, CookDependencySetupStep};
pub use cook_lineage::{CookAttemptLineage, CookLineageKind};
#[cfg(test)]
pub(crate) use cook_pre_execution::*;
pub use cook_pre_execution::{recover_recipe_attempt, retryable_pre_execution_failure};
pub use cook_promotion::*;
pub use cook_recipe::*;
#[cfg(any(test, feature = "test-support"))]
pub use cook_recovery::recovery_plans_built_for_test;
pub use cook_recovery::{
    cook_recovery_delegation, ensure_recover_failure_contract, is_store_contention,
    is_store_contention_message, local_operator, owned_pr_rework_admission,
    perform_admitted_continuation, plan_cook_recovery, plan_cook_recovery_recorded,
    prepare_admitted_recovery_continuation, published_feedback_admission,
    published_feedback_candidate, recover_cook, recovers_as_run, resolve_recovery_target,
    timed_out_regate_command, with_store_contention_backoff, CookContinueNoProgressReason,
    CookExternalProof, CookPublishRequest, CookRecoveryNextAction, CookRecoveryOverrides,
    CookRecoveryPerformer, CookRecoveryPlan, CookRecoveryReport, CookRecoveryRequest,
    CookRecoveryStep, CookRegateInputs, CONTINUE_NO_PROGRESS_CODE, COOK_RECOVERY_SCHEMA,
    RECOVER_UNDECLARED_FAILURE_CODE, STORE_BUSY_CODE,
};
#[cfg(test)]
pub(crate) use cook_recovery::{cook_recovery_step, CookRecoveryInputs};
pub(crate) use cook_recovery::{
    incomplete_review_recovery_command, published_cook_pull_request, record_base_conflict,
    recorded_delivery_blocker, regate_recovery_command,
};
pub use cook_task_pr::COOK_TASK_PR_FIELDS;

/// Observe the local controller daemon with the one freshness report
/// `homeboy daemon status` renders (#16181). Queued work is scheduled by that
/// daemon's step jobs, so this observation — never a second liveness probe —
/// decides whether a waiting admission can still be scheduled. `None` when the
/// report itself is unreadable; a missing observation never claims a live
/// daemon, it only declines to name the blocker.
pub fn scheduling_daemon_evidence(
) -> Option<homeboy_control_plane_contract::ControlPlaneBlockerDaemon> {
    let status = homeboy_core::daemon::read_status().ok()?;
    Some(homeboy_control_plane_contract::ControlPlaneBlockerDaemon {
        admits_work: status.admits_work(),
        summary: status.render_summary(),
    })
}

/// Start the local controller daemon that schedules queued work, as the
/// submitter of daemon-scheduled work must under the on-demand model
/// (#17506). `ensure_running` defers to a service manager and keeps routing to
/// a busy older build. Reports the start error when unavailable without
/// rejecting the durable submission. Status is read-only.
pub fn ensure_scheduling_daemon() -> Option<serde_json::Value> {
    let result = start_scheduling_daemon();
    let status = homeboy_core::daemon::read_status().ok();
    scheduling_daemon_blocker(
        result,
        status.as_ref().map(
            |status| homeboy_control_plane_contract::ControlPlaneBlockerDaemon {
                admits_work: status.admits_work(),
                summary: status.render_summary(),
            },
        ),
    )
}

/// The one cause that blocks scheduling, decided from the start attempt and
/// the daemon status read after it.
///
/// A live daemon that admits work owns the durable submission and will drain
/// it, even when a build replacement it was asked for did not happen (a
/// service manager that did not restart it, or an older daemon that ignored
/// SIGTERM). Reporting that replacement error next to `admits_work: true`
/// contradicts itself (#18377), so it is not a scheduling blocker; the
/// replacement is surfaced by `homeboy daemon status`/`plan` instead.
fn scheduling_daemon_blocker(
    start: homeboy_core::Result<()>,
    daemon: Option<homeboy_control_plane_contract::ControlPlaneBlockerDaemon>,
) -> Option<serde_json::Value> {
    if daemon.as_ref().is_some_and(|daemon| daemon.admits_work) {
        return None;
    }
    let error = start.err()?;
    Some(serde_json::json!({
        "daemon": daemon,
        "error": error.attributed_message(),
        "next_action": "homeboy daemon recover",
    }))
}

fn start_scheduling_daemon() -> homeboy_core::Result<()> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(start) = SCHEDULING_DAEMON_START.with(std::cell::Cell::get) {
        return start();
    }
    homeboy_core::daemon::ensure_running(homeboy_core::daemon::DEFAULT_ADDR).map(drop)
}

/// Start the scheduling daemon without waiting for it. Its startup or
/// replacement may wait for unrelated work, so it runs in a detached process
/// that does not inherit this caller's pipes.
pub fn wake_scheduling_daemon() -> homeboy_core::Result<()> {
    use std::process::{Command, Stdio};

    #[cfg(any(test, feature = "test-support"))]
    if let Some(start) = SCHEDULING_DAEMON_START.with(std::cell::Cell::get) {
        return start();
    }
    let program = homeboy_core::daemon::step_job::durable_step_program()?;
    homeboy_core::process::spawn_detached(
        Command::new(program)
            .args(["daemon", "ensure-running"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .map(drop)
    .map_err(|error| homeboy_core::Error::internal_io(error.to_string(), None))
}

#[cfg(any(test, feature = "test-support"))]
type SchedulingDaemonStart = fn() -> homeboy_core::Result<()>;

// This crate's own unit tests never start a daemon from their test binary.
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static SCHEDULING_DAEMON_START: std::cell::Cell<Option<SchedulingDaemonStart>> =
        const { std::cell::Cell::new(if cfg!(test) { Some(scheduling_daemon_running) } else { None }) };
}

#[cfg(any(test, feature = "test-support"))]
fn scheduling_daemon_running() -> homeboy_core::Result<()> {
    Ok(())
}

/// Run `body` with `start` standing in for starting the scheduling daemon on
/// this thread, so in-process tests never spawn their own binary as a daemon.
#[cfg(any(test, feature = "test-support"))]
pub fn with_scheduling_daemon_start<R>(
    start: SchedulingDaemonStart,
    body: impl FnOnce() -> R,
) -> R {
    let previous = SCHEDULING_DAEMON_START.with(|slot| slot.replace(Some(start)));
    let result = body();
    SCHEDULING_DAEMON_START.with(|slot| slot.set(previous));
    result
}
pub use cook_step::*;
pub use cook_supervision::{resolve_supervision_policy, CookSupervisionTick, CookSupervisor};
pub use discovery::*;
pub use execution::*;
pub use execution_step::*;
pub use promotion_service::*;
pub use reconcile::*;
pub use status_support::*;
pub use work_job::*;

#[cfg(test)]
mod tests;
