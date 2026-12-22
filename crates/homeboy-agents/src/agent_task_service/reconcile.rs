//! Safe reconciliation of stale runs and accepted detached Lab handoffs.
//! Pure move out of the former `agent_task_service.rs` god-file.
//!
//! Also hosts the agent-task side of the daemon's orchestration tick. The
//! daemon lives in `homeboy-core`, which must not depend on this subsystem, so
//! the tick dispatches through a registered driver — see
//! [`register_orchestration_driver`].

use crate::agent_task_lifecycle::{
    self, AgentTaskLifecycleStore as LifecycleStore, AgentTaskRunRecord,
};
use homeboy_control_plane_contract::{
    ControlPlaneAction, ControlPlaneActionOutcome, ControlPlaneActionPayload,
    ControlPlaneActionRequest, CONTROL_PLANE_ACTION_REQUEST_SCHEMA,
};
use homeboy_core::daemon::orchestration::WorkIntentReceipt;
use homeboy_core::{Error, Result};
use homeboy_lifecycle_contract::RunExecutionState;

use crate::agent_task_lifecycle::cook_run_state::classify_liveness;
use crate::agent_task_lifecycle::run_owner::SupervisorJobs;

use super::discovery::{
    discover_runs, discover_runs_in_store, liveness_stale_reason, run_source,
    AgentTaskDiscoveryFilter, AgentTaskLiveness,
};

/// Report returned by [`reconcile_stale_active_runs`]. Records stale-run
/// recovery outcomes and failures converging accepted detached Lab handoffs.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentTaskReconcileReport {
    pub schema: &'static str,
    /// `fleet` for the explicit bulk operation or `run:<id>` for a scoped repair.
    pub scope: String,
    /// The identifier supplied by the caller. It remains distinct from a Cook
    /// alias's exact attempt ids so recovery output cannot hide what was asked.
    pub requested_run_id: Option<String>,
    /// Exact durable records inspected by a scoped operation.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resolved_run_ids: Vec<String>,
    /// `preview` unless the caller supplied explicit `--apply` authorization.
    pub authorization: &'static str,
    /// `true` when no records were actually mutated (preview mode).
    pub dry_run: bool,
    pub considered: usize,
    pub reconciled: usize,
    pub failed: usize,
    pub runs: Vec<AgentTaskReconcileRun>,
}

impl AgentTaskReconcileReport {
    /// Summarize item failures even when the sweep itself returned successfully.
    pub fn failure_summary(&self) -> Option<String> {
        if self.failed == 0 {
            return None;
        }
        let reasons: std::collections::BTreeSet<&str> = self
            .runs
            .iter()
            .filter(|run| run.action == "failed")
            .filter_map(|run| run.error.as_deref())
            .collect();
        Some(format!(
            "{} runs failed to reconcile: {}",
            self.failed,
            if reasons.is_empty() {
                "no item failure cause reported".to_string()
            } else {
                reasons.into_iter().collect::<Vec<_>>().join("; ")
            }
        ))
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentTaskReconcileRun {
    pub run_id: String,
    pub liveness: AgentTaskLiveness,
    pub source: String,
    /// State observed from the durable record after its runner/provider refresh.
    pub authoritative_state: homeboy_lifecycle_contract::RunExecutionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<String>,
    /// `reconciled`, `would-reconcile` (preview), `no-op`, or `failed`.
    pub action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Safely reconcile stale/suspect/unreconciled active runs without manual state
/// edits (#5682). Each candidate is cancelled through the lifecycle cancel path,
/// which terminates a still-live owner process tree only when one actually
/// exists and otherwise just marks the orphaned `running` record cancelled —
/// the exact safe operation an operator would otherwise be tempted to do by
/// hand-editing run JSON.
///
/// Fresh accepted detached Lab handoffs are also probed for terminal results;
/// live runner work is retained. With `dry_run`, candidates are reported but no
/// record is mutated so an operator can preview the blast radius first.
/// [`agent_task_lifecycle::reconcile_status`] (or, `exact`, its exact-record
/// form) against an explicitly injected root.
fn rooted_status(store: &LifecycleStore, run_id: &str, exact: bool) -> Result<AgentTaskRunRecord> {
    Ok(agent_task_lifecycle::reconcile_status_in_store(
        store,
        run_id,
        agent_task_lifecycle::AgentTaskStatusOptions::default(),
        exact,
    )?
    .record)
}

/// Converge the record a reconcile decision is taken from.
///
/// Apply refreshes through [`rooted_status`], which persists the runner,
/// candidate, and admission projections it observes. A preview must not write
/// (#13697: reads never mutate; reconciliation is the explicit action), so it
/// projects retained runner authority in memory using the same validated reader.
/// Preview never commits the projection or cancels a run.
fn converge(
    store: &LifecycleStore,
    run_id: &str,
    mut record: AgentTaskRunRecord,
    liveness: AgentTaskLiveness,
    dry_run: bool,
) -> Result<AgentTaskRunRecord> {
    if dry_run {
        if !record.state().is_terminal() && liveness.is_reconcilable() {
            agent_task_lifecycle::observe_terminal_runner_record_in_store(
                store,
                &mut record,
                false,
            )?;
        }
        return Ok(record);
    }
    if settle_materialized_root(store, &record)? {
        record = agent_task_lifecycle::exact_record_in_store(store, run_id)?;
    }
    if record.state().is_terminal() {
        return rooted_status(store, run_id, true);
    }
    if !liveness.is_reconcilable() {
        return Ok(record);
    }
    // Runner synchronization below is explicit; do not probe it again during
    // lifecycle convergence.
    let converge_local = || {
        Ok(agent_task_lifecycle::reconcile_status_in_store(
            store,
            run_id,
            agent_task_lifecycle::AgentTaskStatusOptions {
                runner_probe: agent_task_lifecycle::AgentTaskRunnerProbe::Never,
            },
            true,
        )?
        .record)
    };
    if agent_task_lifecycle::CookRunState::accepted_lab_handoff(&record) {
        // Read-only runner authority is the sole settlement boundary for
        // accepted work. Inconclusive probes must not even annotate it.
        if agent_task_lifecycle::observe_runner_job_in_store(store, &record).is_some_and(
            |evidence| {
                evidence.observation == agent_task_lifecycle::RunnerJobObservation::RunnerRemoved
            },
        ) {
            agent_task_lifecycle::terminalize_lost_accepted_lab_job_in_store(
                store,
                &mut record,
                0,
            )?;
            return Ok(record);
        }
        agent_task_lifecycle::reconcile_runner_job_state_in_store(store, &mut record, false)?;
        if record.state().is_terminal() {
            return Ok(record);
        }
        // Persisted runner evidence (retained job events) is still projected
        // by the rooted status read; it never cancels runner-owned work.
        return converge_local();
    }
    // Status convergence can itself record an interrupted-owner failure.
    // Retain the decision before that refresh, not only on cancellation.
    let reason = liveness_stale_reason(&record, Some(liveness))
        .unwrap_or_else(|| "controller_owner_not_live".to_string());
    store.advance_runner_phase(run_id, |record, write| {
        let owner_pid = record.owner_pid();
        record.runner_phase_mut(write).reconciliation = Some(serde_json::json!({
            "actor": RECONCILER_ACTOR,
            "liveness": liveness.as_str(),
            "reason": reason,
            (crate::agent_task_lifecycle::run_owner::OWNER_PID_DETAIL): owner_pid,
        }));
        true
    })?;
    let mut record = agent_task_lifecycle::exact_record_in_store(store, run_id)?;
    agent_task_lifecycle::reconcile_runner_job_state_in_store(store, &mut record, false)?;
    converge_local()
}

/// What scoped reconciliation does with one converged record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReconcileVerdict {
    /// Terminal, or an owner is still live: nothing to do.
    Live,
    /// The runner settles this run. Carries the runner job evidence reason
    /// when that evidence, rather than an accepted handoff, retained it.
    RunnerOwned { reason: Option<&'static str> },
    /// Return an orphaned unmaterialized Cook admission to the daemon queue.
    Requeue,
    /// Terminalize an expired detached Cook admission.
    ExpireAdmission,
    /// Cancel the run through the lifecycle cancel path.
    Cancel { reason: String },
    /// Runner ownership is not authoritatively released; refuse to act.
    Refuse { reason: String },
}

/// Evidence a [`ReconcileVerdict`] is decided from, gathered once per record.
#[derive(Debug, Clone)]
pub(crate) struct ReconcileEvidence {
    /// [`classify_liveness`] against the live supervisor jobs.
    pub liveness: AgentTaskLiveness,
    pub stale_reason: Option<String>,
    pub runner_job: Option<agent_task_lifecycle::RunnerJobEvidence>,
    /// A runner job no longer blocks local action: its runner is removed or
    /// idle for an ownerless zero-artifact record.
    pub runner_released: bool,
    pub orphaned_admission: bool,
    pub expired_admission: bool,
}

impl ReconcileEvidence {
    pub(crate) fn gather(
        store: &LifecycleStore,
        record: &AgentTaskRunRecord,
        live_supervisors: &SupervisorJobs,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        let liveness = pre_spawn_driver_liveness(
            store,
            record,
            classify_liveness(record, now, live_supervisors),
        );
        let actionable = !record.state().is_terminal() && liveness.is_reconcilable();
        Self {
            liveness,
            stale_reason: live_supervisors
                .orphaned_controller_job(record)
                .map(|orphaned| orphaned.reason())
                .or_else(|| liveness_stale_reason(record, Some(liveness))),
            orphaned_admission: agent_task_lifecycle::has_orphaned_unmaterialized_cook_admission(
                record,
            ),
            expired_admission: agent_task_lifecycle::has_expired_detached_cook_admission(
                record, now,
            ),
            runner_job: actionable
                .then(|| agent_task_lifecycle::observe_runner_job_in_store(store, record))
                .flatten(),
            runner_released: !actionable
                || record
                    .runner_id()
                    .filter(|_| record.runner_job_id().is_some())
                    .is_none_or(|runner_id| {
                        agent_task_lifecycle::runner_authority(runner_id)
                            == agent_task_lifecycle::RunnerAuthority::Removed
                            || record.is_locally_reconcilable_after_runner_idle()
                    }),
        }
    }
}

/// A root whose detached handoff reserved or materialized its attempt stays
/// live while that attempt holds custody, so it settles here, from its
/// attempt's terminal state, instead of being reaped as a dead owner (#19515,
/// #19561).
///
/// The handoff names only the attempt it first transferred custody to. Cook
/// retries publish later attempts to the Cook index, and the root settles only
/// from the index's latest attempt; settling from the handoff's first attempt
/// after a retry was a silent no-op, so a root whose every attempt had failed
/// stayed `materializing` forever. Settle from the latest attempt, and only
/// once no driver is still deciding whether to retry.
fn settle_materialized_root(store: &LifecycleStore, record: &AgentTaskRunRecord) -> Result<bool> {
    if record.state().is_terminal() {
        return Ok(false);
    }
    let Some(handoff_attempt) = record
        .detached_handoff()
        .and_then(agent_task_lifecycle::DetachedHandoff::child_attempt_run_id)
    else {
        return Ok(false);
    };
    let attempt_run_id = materialized_root_settling_attempt(store, &record.run_id, handoff_attempt);
    let attempt_terminal = store
        .read_record(&attempt_run_id)
        .is_ok_and(|attempt| attempt.state().is_terminal());
    if !attempt_terminal
        || super::cook_recipe::CookRecipeStore::new(store.roots().clone())
            .cook_driver_held(&record.run_id)
            .unwrap_or(true)
    {
        return Ok(false);
    }
    agent_task_lifecycle::settle_cook_root_in_store(store, &record.run_id, &attempt_run_id)?;
    Ok(store
        .read_record(&record.run_id)
        .is_ok_and(|root| root.state().is_terminal()))
}

/// The attempt a materialized root settles from: the Cook index's latest
/// attempt when one is published, otherwise the attempt its handoff names.
fn materialized_root_settling_attempt(
    store: &LifecycleStore,
    cook_id: &str,
    handoff_attempt: &str,
) -> String {
    store
        .read_cook_index(cook_id)
        .map(|index| index.latest_run_id)
        .unwrap_or_else(|_| handoff_attempt.to_string())
}

/// A queued or pre-spawn attempt has no runner pid by design. While a
/// controller holds its Cook's driver lock it is waiting on that driver
/// (admission, worktree or provider lookup), not dead, so it is `Active` and
/// never cancelled as `missing_runner_pid` (#19182).
fn pre_spawn_driver_liveness(
    store: &LifecycleStore,
    record: &AgentTaskRunRecord,
    liveness: AgentTaskLiveness,
) -> AgentTaskLiveness {
    if liveness.is_reconcilable() && super::cook::cook_driver_owns_unspawned_attempt(store, record)
    {
        AgentTaskLiveness::Active
    } else {
        liveness
    }
}

/// Decide what scoped reconciliation does with `record`. Pure: every probe
/// was taken by [`ReconcileEvidence::gather`]. The check order is the contract.
pub(crate) fn reconcile_verdict(
    record: &AgentTaskRunRecord,
    evidence: &ReconcileEvidence,
    _now: chrono::DateTime<chrono::Utc>,
) -> ReconcileVerdict {
    if record.state().is_terminal() || !evidence.liveness.is_reconcilable() {
        return ReconcileVerdict::Live;
    }
    // Accepted work is settled only by convergence, never by cancellation
    // (even after removal).
    if record.runner_id().is_some()
        && record.runner_job_id().is_some()
        && agent_task_lifecycle::CookRunState::accepted_lab_handoff(record)
    {
        return ReconcileVerdict::RunnerOwned { reason: None };
    }
    // A stale projection never proves its runner job is gone. The job is live,
    // heartbeating, or simply unverifiable, so its owning daemon settles it.
    if let Some(runner_job) = evidence
        .runner_job
        .as_ref()
        .filter(|runner_job| !runner_job.permits_cancellation())
    {
        return ReconcileVerdict::RunnerOwned {
            reason: Some(runner_job.reason),
        };
    }
    // This guard protects work a runner is actually executing. A submission
    // that never produced a runner job identity has no remote owner to defer
    // to, so refusing it would strand the record as permanently unreconcilable.
    if let Some(runner_id) = record
        .runner_id()
        .filter(|_| record.runner_job_id().is_some() && !evidence.runner_released)
    {
        return ReconcileVerdict::Refuse {
            reason: format!(
                "runner `{runner_id}` ownership is not authoritatively removed; reconcile it through homeboy runner reconcile {runner_id}"
            ),
        };
    }
    // A queued Cook admission is durable daemon work. If the exact step that
    // claimed it exited before materializing anything, return it to the
    // daemon's admission queue rather than failing it as an ownerless handoff
    // (#18377).
    if evidence.orphaned_admission {
        return ReconcileVerdict::Requeue;
    }
    if evidence.expired_admission {
        return ReconcileVerdict::ExpireAdmission;
    }
    // The runner job, when there is one, was verified gone or terminal above.
    // Name that evidence, not the projection.
    ReconcileVerdict::Cancel {
        reason: evidence
            .runner_job
            .as_ref()
            .map(|runner_job| runner_job.reason.to_string())
            .or_else(|| evidence.stale_reason.clone())
            .unwrap_or_else(|| format!("reconciled stale-{} run", evidence.liveness.as_str())),
    }
}

/// Read back the durable record and its active discovery projection after an
/// apply. A successful reconcile must mean the selected record is no longer a
/// blocking projection, not merely that its cancellation write returned.
fn verified_reconciled_status(
    lifecycle_store: &LifecycleStore,
    run_id: &str,
) -> Result<AgentTaskRunRecord> {
    let record = rooted_status(lifecycle_store, run_id, true)?;
    let remains_active = discover_runs_in_store(
        lifecycle_store,
        AgentTaskDiscoveryFilter::Active,
        Default::default(),
    )?
    .runs
    .into_iter()
    .any(|run| run.run_id == run_id);
    // Only an accepted runner job leaves a projection behind. A submission that
    // never obtained a job identity has nothing for the runner to resolve, so
    // requiring an Idle report would make it permanently unreconcilable.
    let runner_projection_resolved = record.runner_job_id().is_none()
        || record.runner_id().is_none_or(|runner_id| {
            agent_task_lifecycle::runner_authority(runner_id)
                == agent_task_lifecycle::RunnerAuthority::Removed
                || agent_task_lifecycle::runner_live_job_authority(runner_id)
                    == agent_task_lifecycle::RunnerLiveJobAuthority::Idle
        });
    verify_reconciled_postcondition(&record, remains_active, runner_projection_resolved)?;
    Ok(record)
}

pub(super) fn verify_reconciled_postcondition(
    record: &AgentTaskRunRecord,
    remains_active: bool,
    runner_projection_resolved: bool,
) -> Result<()> {
    if record.state().is_terminal() && !remains_active && runner_projection_resolved {
        return Ok(());
    }

    Err(Error::internal_unexpected(format!(
        "agent-task reconciliation did not satisfy its postcondition for `{}`: durable state is {}, unresolved projection remains {}",
        record.run_id,
        run_state_label(record.state()),
        if remains_active {
            "in active discovery"
        } else if !runner_projection_resolved {
            "on the runner"
        } else {
            "non-terminal"
        },
    )))
}

/// Actor recorded on every cancellation reconciliation commits.
const RECONCILER_ACTOR: &str = "fleet-reconciler";
/// Cancellation cause for reconciliation; operator commands keep
/// `operator_requested`. A reconcile cancellation is retryable work loss, not
/// an operator's decision to end the mission.
pub(crate) const RECONCILE_CANCELLATION_CAUSE: &str = "reconcile";

/// The provenance a reconciliation cancel writes, naming the reconciler and the
/// evidence it acted on.
fn reconciler_cancellation_provenance(
    reason: &str,
    liveness: AgentTaskLiveness,
    record: &AgentTaskRunRecord,
    runner_evidence: Option<&agent_task_lifecycle::RunnerJobEvidence>,
) -> serde_json::Value {
    let mut evidence = serde_json::json!({
        "liveness": liveness.as_str(),
        "record_updated_at": record.updated_at,
        "stale_running_reason": record.stale_running_reason(),
        (crate::agent_task_lifecycle::run_owner::OWNER_PID_DETAIL): record.owner_pid(),
    });
    if let Some(runner_evidence) = runner_evidence {
        evidence["runner_job"] = runner_evidence.to_value();
    }
    serde_json::json!({
        "actor": RECONCILER_ACTOR,
        "cause": RECONCILE_CANCELLATION_CAUSE,
        "reason": reason,
        "evidence": evidence,
        "retryable": true,
        "recovery_action": format!("homeboy agent-task retry {} --run", record.run_id),
    })
}

/// Terminal Cook records are absent from active discovery. The daemon's
/// periodic stale-run sweep must inspect them separately or a dead continuation
/// job can remain pending forever. Only stranded pending work is rearmed;
/// failed/exhausted work remains an explicit operator decision.
///
/// Only records whose continuation is pending are read, and every scheduler
/// job is checked through one ledger handle, so a tick costs pending work, not
/// lifecycle history (#20407).
pub(super) fn reconcile_stranded_terminal_cooks(
    store: &LifecycleStore,
    mut schedule: impl FnMut(&serde_json::Value) -> Result<WorkIntentReceipt>,
) -> Result<()> {
    let ledger = store.job_ledger();
    for record in store.read_pending_continuation_records()? {
        if record.state().is_terminal()
            && super::cook_recipe::stranded_continuation_job(ledger.as_ref(), &record).is_some()
        {
            agent_task_lifecycle::reconcile_terminal_cook_provider_result_in_store(
                store,
                &record.run_id,
                &mut schedule,
            )?;
        }
    }
    Ok(())
}

/// Enforce the Cook continuation deadline on this sweep (#20227). The verdict
/// is [`agent_task_lifecycle::cook_continuation_stall`], the one `status`,
/// `diagnose` and `recover` read; the enforcer reads it and alone decides.
/// One run that cannot be fenced does not stop the sweep. Only records a Cook
/// can still be live in are read; settled history is skipped (#20407).
pub(super) fn enforce_cook_continuation_deadlines(store: &LifecycleStore) -> Result<()> {
    for record in store.read_live_cook_candidates()? {
        // Only a Cook an owner still carries has a pass to enforce.
        if agent_task_lifecycle::cook_live_phase(&record).is_none() {
            continue;
        }
        match agent_task_lifecycle::enforce_cook_continuation_deadline_in_store(
            store,
            &record.run_id,
        ) {
            Ok(Some(stall)) => homeboy_core::log_status!(
                "agent-task",
                "Run {} fenced: {}",
                record.run_id,
                stall.message
            ),
            Ok(None) => {}
            Err(error) => homeboy_core::log_status!(
                "agent-task",
                "Run {} continuation deadline enforcement failed: {}",
                record.run_id,
                error
            ),
        }
    }
    Ok(())
}

pub fn reconcile_stale_active_runs(dry_run: bool) -> Result<AgentTaskReconcileReport> {
    // One store for the whole sweep. Every run this classifies, expires, and
    // cancels is decided from a record read here; a decision taken against one
    // installation and committed into another cancels a run it never saw
    // (#7505).
    let lifecycle_store = LifecycleStore::from_environment()?;
    if !dry_run {
        // Hand recorded Cooks over to lifecycle history and leave a terminal
        // record for abandoned launches (#20791).
        if let Err(error) =
            super::task_cook_reservation::settle_task_cook_reservations(&lifecycle_store)
        {
            eprintln!(
                "homeboy: could not sweep Cook reservations: {}",
                error.message
            );
        }
    }
    // Read the durable snapshot first so an expired controller handoff remains
    // visible to this managed recovery command. `status` also converges expiry,
    // but would otherwise terminalize it before this report can record the
    // actionable retry outcome.
    let report = discover_runs(AgentTaskDiscoveryFilter::Active)?;

    if !dry_run {
        enforce_cook_continuation_deadlines(&lifecycle_store)?;
        reconcile_stranded_terminal_cooks(
            &lifecycle_store,
            super::cook_recipe::schedule_terminal_cook_continuation,
        )?;
    }

    let mut runs = Vec::new();
    let mut reconciled = 0usize;
    let mut failed = 0usize;

    for run in report.runs {
        let Some(liveness) = run.liveness else {
            continue;
        };
        let record = agent_task_lifecycle::exact_record_in_store(&lifecycle_store, &run.run_id)?;
        if !dry_run {
            settle_materialized_root(&lifecycle_store, &record)?;
        }
        let liveness = pre_spawn_driver_liveness(&lifecycle_store, &record, liveness);
        let in_flight_handoff = agent_task_lifecycle::CookRunState::accepted_lab_handoff(&record)
            && !(record.state().is_terminal() && record.runner_job_id().is_some());
        if in_flight_handoff && !dry_run {
            // Detached controllers have exited. Probe even a fresh/Active
            // projection, and submit terminal Cook work from this tick rather
            // than waiting for a controller or a later status read.
            let result =
                rooted_status(&lifecycle_store, &run.run_id, false).and_then(|mut refreshed| {
                    agent_task_lifecycle::reconcile_runner_job_state_in_store(
                        &lifecycle_store,
                        &mut refreshed,
                        false,
                    )?;
                    if refreshed.state().is_terminal() {
                        agent_task_lifecycle::reconcile_terminal_cook_provider_result(&run.run_id)
                    } else {
                        Ok(refreshed)
                    }
                });
            match result {
                Ok(refreshed) if refreshed.state().is_terminal() || !liveness.is_reconcilable() => {
                    continue
                }
                Ok(_) => {}
                Err(error) => {
                    failed += 1;
                    runs.push(AgentTaskReconcileRun {
                        run_id: run.run_id,
                        liveness,
                        source: run.source,
                        authoritative_state: record.state(),
                        stale_reason: run.stale_reason,
                        action: "failed",
                        error: Some(error.message),
                    });
                    continue;
                }
            }
        }
        if !liveness.is_reconcilable() {
            continue;
        }

        // The best state known so far. Every construction site below reports
        // the freshest state it actually has rather than the literal `Running`
        // it used to hardcode — which made this report untrustworthy at
        // exactly the point an operator relies on it, because the `reconciled`
        // branch claimed `Running` for a run it had just cancelled.
        let mut authoritative_state = run.state;

        // A runner-backed record is only a local projection. Refresh it from
        // the daemon before treating a dead controller owner as authority: the
        // daemon may still be active or may have already published the terminal
        // aggregate and artifacts while the controller caller was gone.
        // Preview leaves the runner-backed projection unrefreshed: refreshing
        // persists what it observes, and a preview must not write.
        if !dry_run && run.runner_id.is_some() && run.runner_job_id.is_some() {
            match rooted_status(&lifecycle_store, &run.run_id, false) {
                Ok(refreshed) if refreshed.state().is_terminal() => continue,
                Ok(refreshed) if !refreshed.is_stale_running() => continue,
                Ok(refreshed) => authoritative_state = refreshed.state(),
                Err(error) => {
                    failed += 1;
                    runs.push(AgentTaskReconcileRun {
                        run_id: run.run_id.clone(),
                        liveness,
                        source: run.source,
                        // The refresh is what failed, so the discovery
                        // snapshot is the most authoritative state available.
                        authoritative_state,
                        stale_reason: run.stale_reason,
                        action: "failed",
                        error: Some(error.message),
                    });
                    continue;
                }
            }
        }

        let record = agent_task_lifecycle::exact_record_in_store(&lifecycle_store, &run.run_id)?;
        // A runner-backed run is cancelled only once its exact runner job is
        // verifiably gone or terminal. Decide that before claiming the action:
        // a claimed no-op would otherwise be replayed under the same key on
        // every tick, long after the job has actually ended.
        let runner_evidence =
            agent_task_lifecycle::observe_runner_job_in_store(&lifecycle_store, &record);
        if let Some(evidence) = runner_evidence
            .as_ref()
            .filter(|evidence| !evidence.permits_cancellation())
        {
            runs.push(AgentTaskReconcileRun {
                run_id: run.run_id,
                liveness,
                source: run.source,
                authoritative_state,
                stale_reason: Some(evidence.reason.to_string()),
                action: "no-op",
                error: None,
            });
            continue;
        }
        let stale_reason = runner_evidence
            .as_ref()
            .map(|evidence| evidence.reason.to_string())
            .or(run.stale_reason);
        if dry_run {
            runs.push(AgentTaskReconcileRun {
                run_id: run.run_id,
                liveness,
                source: run.source,
                // Preview mutates nothing, so the observed state is the state.
                authoritative_state,
                stale_reason,
                action: "would-reconcile",
                error: None,
            });
            continue;
        }
        // Freeze the discovered target identity into a deterministic per-run
        // action key. The canonical action claim serializes concurrent daemon,
        // cleanup, and CLI replays, and its immutable acknowledgement is the
        // audit record for this fleet member.
        // The observed runner evidence is part of the decision identity, so a
        // changed observation is a new decision rather than a replay.
        let idempotency_key =
            homeboy_control_plane_contract::identity::derived_control_plane_identity(
                "fleet-reconcile",
                &[
                    &run.run_id,
                    record.updated_at.as_deref().unwrap_or(&record.submitted_at),
                    runner_evidence
                        .as_ref()
                        .map_or("", |evidence| evidence.reason),
                ],
            );
        let request = ControlPlaneActionRequest {
            schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
            effect_id: homeboy_control_plane_contract::EffectId(format!(
                "reconcile:{}",
                run.run_id
            )),
            action: ControlPlaneAction::Reconcile,
            idempotency_key,
            actor: "homeboy-fleet-reconciler".to_string(),
            expected_updated_at: record.updated_at.clone(),
            parameters: ControlPlaneActionPayload::empty(),
            confirmed: true,
        };
        match crate::orchestration::execute_action_from_current_environment(&run.run_id, &request) {
            Ok(acknowledgement) if acknowledgement.outcome != ControlPlaneActionOutcome::Failed => {
                let current = rooted_status(&lifecycle_store, &run.run_id, false)?;
                let action =
                    if acknowledgement.outcome == ControlPlaneActionOutcome::AlreadySatisfied {
                        "no-op"
                    } else {
                        "reconciled"
                    };
                if action == "reconciled" {
                    reconciled += 1;
                }
                runs.push(AgentTaskReconcileRun {
                    run_id: run.run_id,
                    liveness,
                    source: run.source,
                    authoritative_state: current.state(),
                    stale_reason,
                    action,
                    error: None,
                });
            }
            Ok(acknowledgement) => {
                failed += 1;
                runs.push(AgentTaskReconcileRun {
                    run_id: run.run_id,
                    liveness,
                    source: run.source,
                    authoritative_state,
                    stale_reason,
                    action: "failed",
                    error: acknowledgement.message,
                });
            }
            Err(error) => {
                failed += 1;
                runs.push(AgentTaskReconcileRun {
                    run_id: run.run_id,
                    liveness,
                    source: run.source,
                    authoritative_state,
                    stale_reason,
                    action: "failed",
                    error: Some(error.message),
                });
            }
        }
    }

    Ok(AgentTaskReconcileReport {
        schema: "homeboy/agent-task-reconcile/v1",
        scope: "fleet".to_string(),
        requested_run_id: None,
        resolved_run_ids: Vec::new(),
        authorization: if dry_run { "preview" } else { "explicit-apply" },
        dry_run,
        considered: runs.len(),
        reconciled,
        failed,
        runs,
    })
}

/// Reconcile one durable run after refreshing its authoritative lifecycle and
/// runner projection. This is intentionally a separate operation from fleet
/// reconciliation: a state or ownership change becomes a no-op rather than a
/// reason to inspect or mutate any other record (#10001).
pub fn reconcile_run(run_id: &str, dry_run: bool) -> Result<AgentTaskReconcileReport> {
    let lifecycle_store = LifecycleStore::from_environment()?;
    reconcile_run_in_store(&lifecycle_store, run_id, dry_run)
}

pub(crate) fn reconcile_run_in_store(
    store: &LifecycleStore,
    run_id: &str,
    dry_run: bool,
) -> Result<AgentTaskReconcileReport> {
    // One store for the whole reconciliation: the scope resolution, every
    // authoritative read, and the expiry or cancellation that follows are one
    // answer about one run.
    let resolved_run_ids = agent_task_lifecycle::reconcile_scope_run_ids_in_store(store, run_id)?;
    // Attempts first: a materialized Cook alias settles from them.
    let mut runs = resolved_run_ids
        .iter()
        .rev()
        .map(|resolved| reconcile_exact_run(store, resolved, dry_run))
        .collect::<Result<Vec<_>>>()?;
    runs.reverse();
    let count = |actions: &[&str]| {
        runs.iter()
            .filter(|run| actions.contains(&run.action))
            .count()
    };
    Ok(AgentTaskReconcileReport {
        schema: "homeboy/agent-task-reconcile/v1",
        scope: format!("run:{run_id}"),
        requested_run_id: Some(run_id.to_string()),
        resolved_run_ids,
        authorization: if dry_run { "preview" } else { "explicit-apply" },
        dry_run,
        considered: runs.len() - count(&["no-op"]),
        reconciled: count(&["reconciled", "requeued"]),
        failed: count(&["failed"]),
        runs,
    })
}

/// Converge once, gather evidence once, decide, apply one effect, and report.
fn reconcile_exact_run(
    store: &LifecycleStore,
    run_id: &str,
    dry_run: bool,
) -> Result<AgentTaskReconcileRun> {
    let live_supervisors = SupervisorJobs::read();
    let before = agent_task_lifecycle::exact_record_in_store(store, run_id)?;
    let before_liveness = pre_spawn_driver_liveness(
        store,
        &before,
        classify_liveness(&before, chrono::Utc::now(), &live_supervisors),
    );
    let record = converge(store, run_id, before.clone(), before_liveness, dry_run)?;
    let mut run = AgentTaskReconcileRun {
        run_id: run_id.to_string(),
        liveness: AgentTaskLiveness::Active,
        source: record
            .runner_id()
            .map_or_else(|| "local".to_string(), |id| format!("runner:{id}")),
        authoritative_state: record.state(),
        stale_reason: None,
        action: "no-op",
        error: None,
    };
    if record.state().is_terminal() {
        if !dry_run && !before.state().is_terminal() {
            run.liveness = before_liveness;
            run.source = "local".to_string();
            run.stale_reason = record
                .runner_phase()
                .reconciliation
                .as_ref()
                .and_then(|evidence| evidence["reason"].as_str())
                .map(str::to_owned);
            run.action = "reconciled";
        }
        return Ok(run);
    }
    let now = chrono::Utc::now();
    let evidence = ReconcileEvidence::gather(store, &record, &live_supervisors, now);
    let verdict = reconcile_verdict(&record, &evidence, now);
    (run.action, run.authoritative_state, run.error) =
        apply_verdict(store, run_id, &record, &verdict, &evidence, dry_run)?;
    run.liveness = evidence.liveness;
    run.source = run_source(&record);
    run.stale_reason = match verdict {
        ReconcileVerdict::RunnerOwned { reason } => reason,
        _ if run.action == "would-reconcile" => evidence.runner_job.as_ref().map(|job| job.reason),
        _ => None,
    }
    .map(str::to_string)
    .or(evidence.stale_reason);
    Ok(run)
}

/// Apply the one effect `verdict` names and verify it took.
fn apply_verdict(
    store: &LifecycleStore,
    run_id: &str,
    record: &AgentTaskRunRecord,
    verdict: &ReconcileVerdict,
    evidence: &ReconcileEvidence,
    dry_run: bool,
) -> Result<(&'static str, RunExecutionState, Option<String>)> {
    let state = record.state();
    let failed = |error: Error| ("failed", state, Some(error.message));
    let verified = |fallback| match verified_reconciled_status(store, run_id) {
        Ok(verified) => ("reconciled", verified.state(), None),
        Err(error) => ("failed", fallback, Some(error.message)),
    };
    let current = || Ok::<_, Error>(rooted_status(store, run_id, false)?.state());
    Ok(match verdict {
        ReconcileVerdict::Live | ReconcileVerdict::RunnerOwned { .. } => ("no-op", state, None),
        _ if dry_run => ("would-reconcile", state, None),
        ReconcileVerdict::Refuse { reason } => ("failed", state, Some(reason.clone())),
        ReconcileVerdict::Requeue => {
            match agent_task_lifecycle::requeue_orphaned_unmaterialized_cook_admission_in_store(
                store, run_id,
            ) {
                Ok(true) => ("requeued", current()?, None),
                Ok(false) => ("no-op", current()?, None),
                Err(error) => failed(error),
            }
        }
        ReconcileVerdict::ExpireAdmission => {
            match agent_task_lifecycle::expire_detached_cook_admission_in_store(store, run_id) {
                Ok(true) => verified(state),
                Ok(false) => ("no-op", current()?, None),
                Err(error) => failed(error),
            }
        }
        ReconcileVerdict::Cancel { reason } => {
            let job = evidence.runner_job.as_ref();
            let provenance =
                reconciler_cancellation_provenance(reason, evidence.liveness, record, job);
            match agent_task_lifecycle::cancel_exact_run_in_store(
                store,
                run_id,
                Some(reason),
                Some(provenance),
            ) {
                Ok(cancelled) => verified(cancelled.state()),
                Err(error) => failed(error),
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Daemon orchestration driver (W3-10)
// ---------------------------------------------------------------------------

/// The agent-task half of the daemon's orchestration tick.
///
/// `reconcile_stale_active_runs` used to have exactly two callers — `cleanup`
/// and `agent-task reconcile --all --apply` — both of which require a human
/// to type them. A detached cook whose owner died therefore stayed `running`
/// forever. Loop Work jobs now own controller wait advancement.
struct AgentTaskOrchestrationDriver;

impl homeboy_core::daemon::orchestration::OrchestrationDriver for AgentTaskOrchestrationDriver {
    fn reconcile_stale_active_runs(&self) -> Result<serde_json::Value> {
        let report = reconcile_stale_active_runs(false)?;
        // Announce what actually changed. A record that moved from `running`
        // to a terminal state without its owner noticing is the operator's
        // problem, and until the daemon drove this it had no producer at all.
        for run in &report.runs {
            if run.action != "reconciled" {
                continue;
            }
            crate::agent_task_notify::run_reconciled(
                &run.run_id,
                run_state_label(run.authoritative_state),
                run.liveness.as_str(),
                run.stale_reason.as_deref(),
            );
        }
        serde_json::to_value(&report)
            .map_err(|error| homeboy_core::Error::internal_json(error.to_string(), None))
    }
}

/// Snake_case labels for the run-state vocabulary, matching the enum's own
/// serde renaming so a notification reads the same as the JSON report.
fn run_state_label(state: homeboy_lifecycle_contract::RunExecutionState) -> &'static str {
    use homeboy_lifecycle_contract::RunExecutionState;
    match state {
        RunExecutionState::Queued => "queued",
        RunExecutionState::Running => "running",
        RunExecutionState::Succeeded => "succeeded",
        RunExecutionState::CandidateRecoverable => "candidate_recoverable",
        RunExecutionState::PartialFailure => "partial_failure",
        RunExecutionState::Failed => "failed",
        RunExecutionState::Unknown => "unknown",
        RunExecutionState::Cancelled => "cancelled",
    }
}

/// Register the agent-task orchestration driver with the daemon. Called once
/// at CLI startup; with no driver registered the daemon's orchestration tick
/// is inert rather than broken.
pub fn register_orchestration_driver() {
    homeboy_core::daemon::orchestration::register_orchestration_driver(std::sync::Arc::new(
        AgentTaskOrchestrationDriver,
    ));
}

#[cfg(test)]
mod tests {

    /// Tests are the entry point for their own unit of work, so the store
    /// resolves once here (#7505).
    fn test_lifecycle_store() -> crate::agent_task_lifecycle::AgentTaskLifecycleStore {
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
            .expect("lifecycle store")
    }
    use super::*;
    use crate::agent_task_scheduler::AgentTaskPlan;
    use homeboy_core::test_support::with_isolated_home;

    /// A `running` record whose recorded owner pid does not exist, which is
    /// exactly the orphan shape a detached cook leaves when its owner dies.
    fn orphaned_running_run(run_id: &str) {
        let plan = AgentTaskPlan::new("reconcile-tick-plan", Vec::new());
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
        agent_task_lifecycle::mark_running(run_id).expect("running");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_runner_pid_for_test(999_999u32);
        })
        .expect("orphaned owner");
    }

    /// The scoped verdict for a record re-read after a stale discovery snapshot.
    fn fenced_verdict(record: &agent_task_lifecycle::AgentTaskRunRecord) -> ReconcileVerdict {
        let now = chrono::Utc::now();
        let evidence = ReconcileEvidence::gather(
            &test_lifecycle_store(),
            record,
            &SupervisorJobs::read(),
            now,
        );
        reconcile_verdict(record, &evidence, now)
    }

    /// Evidence with the given liveness and no runner probe results.
    fn verdict_evidence(liveness: AgentTaskLiveness) -> ReconcileEvidence {
        ReconcileEvidence {
            liveness,
            stale_reason: Some("missing_runner_pid".to_string()),
            runner_job: None,
            runner_released: true,
            orphaned_admission: false,
            expired_admission: false,
        }
    }

    fn runner_job_evidence(
        observation: agent_task_lifecycle::RunnerJobObservation,
    ) -> agent_task_lifecycle::RunnerJobEvidence {
        agent_task_lifecycle::RunnerJobEvidence {
            runner_job_id: "job-1".to_string(),
            runner_id: Some("lab".to_string()),
            source: "runner_live_job_inventory",
            observation,
            reason: observation.reason(),
            job_status: None,
            last_heartbeat_at_ms: None,
            heartbeat_age_seconds: None,
            daemon_lease_id: None,
            job_stale_reason: None,
            observed_at: "2000-01-01T00:00:00Z".to_string(),
        }
    }

    /// A non-terminal record read back after `edit`.
    fn verdict_record(
        run_id: &str,
        edit: impl FnMut(&mut agent_task_lifecycle::AgentTaskRunRecord),
    ) -> agent_task_lifecycle::AgentTaskRunRecord {
        let plan = AgentTaskPlan::new("reconcile-verdict-plan", Vec::new());
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
        agent_task_lifecycle::rewrite_record_for_test(run_id, edit).expect("edited");
        agent_task_lifecycle::exact_record(run_id).expect("record")
    }

    #[test]
    fn verdict_follows_liveness_for_unbound_records() {
        with_isolated_home(|_| {
            let now = chrono::Utc::now();
            let record = verdict_record("verdict-liveness", |_| {});
            let mut suspect = verdict_evidence(AgentTaskLiveness::Suspect);
            suspect.stale_reason = None;
            for (evidence, expected) in [
                (
                    verdict_evidence(AgentTaskLiveness::Active),
                    ReconcileVerdict::Live,
                ),
                (
                    verdict_evidence(AgentTaskLiveness::Stale),
                    ReconcileVerdict::Cancel {
                        reason: "missing_runner_pid".to_string(),
                    },
                ),
                (
                    suspect,
                    ReconcileVerdict::Cancel {
                        reason: "reconciled stale-suspect run".to_string(),
                    },
                ),
            ] {
                assert_eq!(reconcile_verdict(&record, &evidence, now), expected);
            }

            // A terminal record is never reconciled again, whatever its evidence.
            let cancelled = agent_task_lifecycle::cancel_exact_run_in_store(
                &test_lifecycle_store(),
                "verdict-liveness",
                Some("done"),
                None,
            )
            .expect("cancelled");
            assert_eq!(
                reconcile_verdict(&cancelled, &verdict_evidence(AgentTaskLiveness::Stale), now),
                ReconcileVerdict::Live
            );
        });
    }

    #[test]
    fn verdict_refuses_runner_jobs_whose_runner_is_not_released() {
        with_isolated_home(|_| {
            let record = verdict_record("verdict-refuse", |record| {
                record.set_runner_binding_for_test(Some("lab"), Some("job-1"));
            });
            let mut evidence = verdict_evidence(AgentTaskLiveness::Stale);
            evidence.runner_job = Some(runner_job_evidence(
                agent_task_lifecycle::RunnerJobObservation::Terminal,
            ));
            evidence.runner_released = false;
            let verdict = reconcile_verdict(&record, &evidence, chrono::Utc::now());
            assert!(
                matches!(&verdict, ReconcileVerdict::Refuse { reason } if reason.contains("runner `lab`")),
                "{verdict:?}"
            );
            evidence.runner_released = true;
            assert_eq!(
                reconcile_verdict(&record, &evidence, chrono::Utc::now()),
                ReconcileVerdict::Cancel {
                    reason: "runner_job_terminal".to_string()
                }
            );
        });
    }

    #[test]
    fn verdict_requeues_an_orphaned_unmaterialized_admission() {
        with_isolated_home(|_| {
            let run_id = "verdict-requeue";
            let plan = AgentTaskPlan::new("reconcile-verdict-plan", Vec::new());
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
            agent_task_lifecycle::mark_running(run_id).expect("running");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.release_run_owner(
                    &crate::agent_task_lifecycle::SealedWrite::for_test(),
                    crate::agent_task_lifecycle::RunOwnerRole::Runner,
                );
                record.set_unmaterialized_admission_for_test(
                    agent_task_lifecycle::UnmaterializedAdmissionState::Queued,
                    "",
                    serde_json::json!({}),
                );
                record.set_current_execution_intent_for_test("intent-1");
            })
            .expect("orphaned admission");
            let record = agent_task_lifecycle::exact_record(run_id).expect("record");
            assert!(agent_task_lifecycle::has_orphaned_unmaterialized_cook_admission(&record));
            assert_eq!(
                reconcile_verdict(
                    &record,
                    &ReconcileEvidence {
                        orphaned_admission: true,
                        ..verdict_evidence(AgentTaskLiveness::Stale)
                    },
                    chrono::Utc::now()
                ),
                ReconcileVerdict::Requeue
            );
        });
    }

    #[test]
    fn reconcile_keeps_a_handoff_parent_whose_child_attempt_is_live_after_its_launcher_exits() {
        with_isolated_home(|_| {
            let store = test_lifecycle_store();
            let cook_id = "handoff-parent-dead-launcher";
            let child_id = "handoff-parent-dead-launcher-attempt-1";
            let plan = AgentTaskPlan::new("handoff-parent-plan", Vec::new());
            agent_task_lifecycle::submit_plan(&plan, Some(cook_id)).expect("parent");
            agent_task_lifecycle::mark_running(cook_id).expect("launcher owns the parent");
            agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
                record.set_unmaterialized_admission_for_test(
                    agent_task_lifecycle::UnmaterializedAdmissionState::Queued,
                    "",
                    serde_json::json!({}),
                );
                record.set_current_execution_intent_for_test("intent-1");
            })
            .expect("admitted handoff parent");
            agent_task_lifecycle::submit_plan(&plan, Some(child_id)).expect("child");
            agent_task_lifecycle::mark_running(child_id).expect("live child attempt");
            agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
                &store, cook_id, child_id,
            )
            .expect("handoff transfers custody to the child");
            let transferred = store.read_record(cook_id).expect("transferred parent");
            assert!(
                transferred.owner_pid().is_none(),
                "the handoff transfer releases the launcher's ownership"
            );

            // A row written before the transfer released it still names the
            // exited launcher; the live child, not that pid, decides liveness.
            agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
                record.set_runner_pid_for_test(999_999u32);
            })
            .expect("dead launcher pid");
            let parent = store.read_record(cook_id).expect("parent");
            assert_eq!(parent.stale_running_reason(), None);

            let report = reconcile_stale_active_runs(false).expect("fleet sweep");
            assert!(
                report
                    .runs
                    .iter()
                    .all(|run| run.run_id != cook_id || run.action != "reconciled"),
                "{report:?}"
            );
            let retained = store.read_record(cook_id).expect("retained parent");
            assert_eq!(retained.state(), RunExecutionState::Running);
            assert!(retained.runner_phase().reconciliation.is_none());
            assert_eq!(
                store.read_record(child_id).expect("child").state(),
                RunExecutionState::Running
            );
        });
    }

    #[test]
    fn exited_provider_does_not_release_live_controller_ownership() {
        with_isolated_home(|_| {
            let run_id = "reconcile-controller-after-provider-exit";
            let plan = AgentTaskPlan::new("controller-after-provider-exit", Vec::new());
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit");
            agent_task_lifecycle::mark_running(run_id).expect("controller running");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.metadata["provider_executions"] = serde_json::json!([{
                    "state": "running",
                    "owner_identity": "exited-provider"
                }]);
                record.set_run_owner_for_test(agent_task_lifecycle::StoredRunOwner::for_test(
                    agent_task_lifecycle::RunOwnerRole::Provider,
                    999_999,
                    None,
                ));
            })
            .expect("exited provider awaiting controller bookkeeping");
            let before = test_lifecycle_store().read_record(run_id).expect("before");
            let report = reconcile_stale_active_runs(false).expect("live controller sweep");
            assert_eq!(report.reconciled, 0, "{report:?}");
            let retained = test_lifecycle_store()
                .read_record(run_id)
                .expect("retained");
            assert_eq!(
                retained.state(),
                homeboy_lifecycle_contract::RunExecutionState::Running
            );
            assert_eq!(retained.updated_at, before.updated_at);
            assert!(retained.runner_phase().reconciliation.is_none());

            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.set_runner_pid_for_test(999_999u32);
            })
            .expect("controller exited");
            let report = reconcile_stale_active_runs(false).expect("dead controller sweep");
            assert_eq!(report.reconciled, 1, "{report:?}");
            assert_eq!(report.failed, 0, "{report:?}");
            let reconciled = test_lifecycle_store()
                .read_record(run_id)
                .expect("reconciled");
            assert!(reconciled.state().is_terminal());
            assert_eq!(
                reconciled.runner_phase().reconciliation.as_ref().unwrap()["liveness"],
                "stale"
            );
            assert!(
                reconciled.runner_phase().reconciliation.as_ref().unwrap()["reason"].is_string()
            );
        });
    }

    /// #20241: a gating Cook whose owner process is gone reaches a terminal
    /// state on the stale-run sweep, so `list --active` and duplicate
    /// admission stop counting it.
    #[test]
    fn gating_cook_whose_owner_is_gone_terminalizes_and_leaves_active_discovery() {
        with_isolated_home(|_| {
            let store = test_lifecycle_store();
            let cook_id = "cook-20241-owner-gone";
            let plan = AgentTaskPlan::new("cook-20241-owner-gone", Vec::new());
            agent_task_lifecycle::submit_plan(&plan, Some(cook_id)).expect("submit");
            agent_task_lifecycle::mark_running(cook_id).expect("running");
            agent_task_lifecycle::record_promotion_gate_start_in_store(
                &store,
                cook_id,
                "acceptance",
                agent_task_lifecycle::PromotionGatePosition::default(),
            )
            .expect("gate start");
            let mut owner = std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .expect("start the Cook's owner");
            agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
                record.metadata["cook_id"] = serde_json::json!(cook_id);
                for role in [
                    agent_task_lifecycle::RunOwnerRole::Runner,
                    agent_task_lifecycle::RunOwnerRole::Promotion,
                ] {
                    record.set_run_owner_for_test(agent_task_lifecycle::StoredRunOwner::for_test(
                        role,
                        owner.id(),
                        None,
                    ));
                }
            })
            .expect("owner fixture");
            owner.kill().expect("the owner dies");
            owner.wait().expect("reap the owner");
            let active = || {
                super::super::cook_list::list_cooks(super::super::cook_list::CookListOptions {
                    active: true,
                    ..Default::default()
                })
                .expect("list active")
                .count
            };
            assert_eq!(active(), 1, "the gating Cook is still listed");
            assert!(super::super::cook_admission_key::in_flight_cook(&store, cook_id).is_none());

            let report = reconcile_stale_active_runs(false).expect("stale-run sweep");

            assert_eq!(report.reconciled, 1, "{report:?}");
            assert!(store
                .read_record(cook_id)
                .expect("record")
                .state()
                .is_terminal());
            assert_eq!(active(), 0, "a terminal Cook leaves `list --active`");
            assert!(super::super::cook_admission_key::in_flight_cook(&store, cook_id).is_none());
        });
    }

    #[test]
    fn reconcile_item_failures_have_an_aggregate_cause() {
        let mut report = AgentTaskReconcileReport {
            schema: "homeboy/agent-task-reconcile/v1",
            scope: "fleet".to_string(),
            requested_run_id: None,
            resolved_run_ids: Vec::new(),
            authorization: "explicit-apply",
            dry_run: false,
            considered: 34,
            reconciled: 0,
            failed: 34,
            runs: (0..34)
                .map(|index| AgentTaskReconcileRun {
                    run_id: format!("run-{index}"),
                    liveness: AgentTaskLiveness::Stale,
                    source: "runner:removed".to_string(),
                    authoritative_state: homeboy_lifecycle_contract::RunExecutionState::Running,
                    stale_reason: Some("runner_removed".to_string()),
                    action: "failed",
                    error: Some("idempotency_key too long".to_string()),
                })
                .collect(),
        };
        assert_eq!(
            report.failure_summary().as_deref(),
            Some("34 runs failed to reconcile: idempotency_key too long")
        );
        report.failed = 0;
        assert_eq!(report.failure_summary(), None);
    }

    /// The orchestration sweeps decode only records that can owe work: live
    /// records and records whose continuation is pending or claimed. Settled
    /// history — no continuation, or one consumed — is never read (#20407).
    #[test]
    fn orchestration_sweeps_decode_only_live_and_pending_records() {
        use agent_task_lifecycle::{CookContinuation, CookContinuationStage, CookContinuationWork};
        use homeboy_lifecycle_contract::RunExecutionState;

        let continuation = |stage| CookContinuation {
            work: Some(CookContinuationWork {
                cook_id: "cook".to_string(),
                stage,
                retries: 0,
                generation: 0,
                verified_rearms: 0,
            }),
            scheduler: None,
        };
        let settle = |run_id: &str, work: Option<CookContinuation>| {
            let plan = AgentTaskPlan::new("orchestration-candidates-plan", Vec::new());
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                agent_task_lifecycle::set_run_state(record, RunExecutionState::Succeeded);
                record.set_cook_continuation_for_test(work.clone());
            })
            .expect("settled");
        };
        with_isolated_home(|_| {
            for index in 0..30 {
                settle(&format!("settled-{index}"), None);
                settle(
                    &format!("consumed-{index}"),
                    Some(continuation(CookContinuationStage::Completed)),
                );
            }
            orphaned_running_run("live-run");
            settle(
                "pending-run",
                Some(continuation(CookContinuationStage::Pending {
                    next_attempt_at: None,
                    diagnostic: None,
                })),
            );
            let store = test_lifecycle_store();

            let ids = |records: Vec<agent_task_lifecycle::AgentTaskRunRecord>| {
                let mut ids: Vec<_> = records.into_iter().map(|record| record.run_id).collect();
                ids.sort();
                ids
            };
            assert_eq!(
                ids(store.read_live_cook_candidates().unwrap()),
                ["live-run", "pending-run"]
            );
            assert_eq!(
                ids(store.read_pending_continuation_records().unwrap()),
                ["pending-run"]
            );

            let decoded = agent_task_lifecycle::records_decoded_during_for_test(|| {
                enforce_cook_continuation_deadlines(&store).unwrap();
            });
            assert_eq!(decoded, 2, "deadline sweep reads only live and pending");
            let decoded = agent_task_lifecycle::records_decoded_during_for_test(|| {
                reconcile_stranded_terminal_cooks(&store, |_| {
                    panic!("no pending continuation here has a finished scheduler job")
                })
                .unwrap();
            });
            assert_eq!(decoded, 1, "stranded sweep reads only pending");
        });
    }

    #[test]
    fn the_daemon_tick_reconciles_an_orphaned_running_record() {
        // Before the tick existed, `reconcile_stale_active_runs` had two
        // callers and both required a human: a detached cook whose owner died
        // stayed `running` forever.
        with_isolated_home(|_| {
            register_orchestration_driver();
            orphaned_running_run("reconcile-tick-orphan");

            let report = homeboy_core::daemon::orchestration::reconcile_stale_active_runs()
                .expect("tick pass");

            assert_eq!(report["reconciled"], 1, "{report}");
            let refreshed =
                agent_task_lifecycle::reconcile_status("reconcile-tick-orphan").expect("refreshed");
            assert!(
                refreshed.state().is_terminal(),
                "orphan must not stay running: {:?}",
                refreshed.state()
            );
        });
    }

    #[test]
    fn the_daemon_tick_preserves_a_fresh_planned_runner_submission() {
        with_isolated_home(|_| {
            register_orchestration_driver();
            let run_id = "reconcile-tick-planned-runner";
            let plan = AgentTaskPlan::new("reconcile-tick-plan", Vec::new());
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
            agent_task_lifecycle::record_lab_offload_phase(
                run_id,
                "homeboy-lab",
                "materializing",
                None,
                None,
                None,
                Some(&plan),
            )
            .expect("planned runner submission recorded");

            // The production daemon tick runs before the Lab can return the
            // accepted job identity. It must observe the materializing proxy's
            // fresh planned-execution transition, not cancel it as ownerless.
            let report = homeboy_core::daemon::orchestration::reconcile_stale_active_runs()
                .expect("tick pass");

            assert_eq!(report["reconciled"], 0, "{report}");
            let refreshed = agent_task_lifecycle::reconcile_status(run_id).expect("refreshed");
            assert_eq!(
                refreshed.state(),
                homeboy_lifecycle_contract::RunExecutionState::Queued
            );
            assert!(!refreshed.is_stale_running());
            assert!(refreshed
                .cancellation()
                .and_then(|c| c.reason.as_ref())
                .is_none());

            let accepted = agent_task_lifecycle::record_detached_lab_run(
                agent_task_lifecycle::DetachedLabRunRecord {
                    run_id,
                    runner_id: "homeboy-lab",
                    runner_job_id: "delayed-daemon-job",
                    remote_workspace: "/runner/workspace/homeboy",
                    remote_command: &[],
                },
            )
            .expect("delayed daemon identity bound");
            assert_eq!(accepted.runner_job_id(), Some("delayed-daemon-job"));

            let orphan_run_id = "reconcile-tick-ownerless-runner";
            orphaned_running_run(orphan_run_id);
            agent_task_lifecycle::rewrite_record_for_test(orphan_run_id, |record| {
                record.release_run_owner(
                    &crate::agent_task_lifecycle::SealedWrite::for_test(),
                    crate::agent_task_lifecycle::RunOwnerRole::Runner,
                );
            })
            .expect("owner identity removed");
            let stale = agent_task_lifecycle::reconcile_status(orphan_run_id)
                .expect("PID-less owner is projected stale before daemon reconciliation");
            assert_eq!(stale.stale_running_reason(), Some("missing_runner_pid"));

            let report = homeboy_core::daemon::orchestration::reconcile_stale_active_runs()
                .expect("ownerless tick pass");
            assert_eq!(report["reconciled"], 1, "{report}");
            let terminal =
                agent_task_lifecycle::reconcile_status(orphan_run_id).expect("ownerless run");
            assert_eq!(
                terminal.state(),
                homeboy_lifecycle_contract::RunExecutionState::Cancelled
            );
            assert_eq!(terminal.cancellation_reason(), Some("missing_runner_pid"));
        });
    }

    #[test]
    fn planned_lab_proxy_at_provider_start_survives_initiating_client_exit() {
        with_isolated_home(|_| {
            register_orchestration_driver();
            let run_id = "reconcile-lab-planned-provider-start";
            let plan = AgentTaskPlan::new("reconcile-tick-plan", Vec::new());
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
            agent_task_lifecycle::record_cook_progress_in_store(
                &test_lifecycle_store(),
                run_id,
                "provider_start",
                1,
                None,
            )
            .expect("provider_start");
            let remote_command = [
                "homeboy".to_string(),
                "--placement".to_string(),
                "local".to_string(),
                "agent-task".to_string(),
                "run-plan".to_string(),
            ];
            agent_task_lifecycle::record_lab_offload_planned(
                agent_task_lifecycle::LabOffloadProxyPlan {
                    run_id,
                    runner_id: "homeboy-lab",
                    remote_workspace: "/runner/workspace/homeboy",
                    remote_command: &remote_command,
                    durable_plan: Some(&plan),
                },
            )
            .expect("planned Lab proxy");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.release_run_owner(
                    &crate::agent_task_lifecycle::SealedWrite::for_test(),
                    crate::agent_task_lifecycle::RunOwnerRole::Runner,
                );
            })
            .expect("initiating client ended");

            let live = agent_task_lifecycle::reconcile_status(run_id).expect("planned proxy");
            assert!(
                live.has_fresh_controller_pre_provider_heartbeat()
                    || (live.has_planned_runner_execution() && live.has_fresh_update()),
                "{live:?}"
            );
            assert!(
                live.updated_at.is_some(),
                "planned proxy must stamp a heartbeat"
            );
            assert_eq!(
                live.runner_execution_status().unwrap_or_default(),
                "planned"
            );
            assert!(!live.is_stale_running());

            let report = homeboy_core::daemon::orchestration::reconcile_stale_active_runs()
                .expect("tick after initiating client exit");
            assert_eq!(report["reconciled"], 0, "{report}");
            let retained = agent_task_lifecycle::reconcile_status(run_id).expect("retained run");
            assert!(
                !retained.state().is_terminal(),
                "Lab proxy must survive initiating-client exit: {:?}",
                retained.state()
            );
            assert!(retained
                .cancellation()
                .and_then(|c| c.reason.as_ref())
                .is_none());
            assert_eq!(retained.runner_id(), Some("homeboy-lab"));
            assert!(retained.runner_job_id().is_none());
        });
    }

    #[test]
    fn controller_heartbeat_keeps_queued_pre_provider_materialization_out_of_runner_pid_watchdog() {
        with_isolated_home(|_| {
            register_orchestration_driver();
            let run_id = "reconcile-controller-pre-provider-heartbeat";
            let plan = AgentTaskPlan::new("reconcile-tick-plan", Vec::new());
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.release_run_owner(
                    &crate::agent_task_lifecycle::SealedWrite::for_test(),
                    crate::agent_task_lifecycle::RunOwnerRole::Runner,
                );
                record.set_runner_binding_for_test(Some("homeboy-lab"), None);
            })
            .expect("runner has not been submitted yet");
            agent_task_lifecycle::record_cook_progress_in_store(
                &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                    .expect("lifecycle store"),
                run_id,
                "worktree_provider_ensure",
                1,
                Some("provider budget is 120 seconds; ensure remains active after 20 seconds"),
            )
            .expect("controller heartbeat");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.metadata["cook_progress"]["started_at"] = serde_json::json!(
                    (chrono::Utc::now() - chrono::Duration::seconds(21)).to_rfc3339()
                );
                record.metadata["cook_progress"]["provider_budget_ms"] =
                    serde_json::json!(120_000u64);
            })
            .expect("record slow provider evidence");

            let status =
                agent_task_lifecycle::reconcile_status(run_id).expect("status while ensure runs");
            assert!(
                status.has_fresh_controller_pre_provider_heartbeat(),
                "{status:?}"
            );
            assert!(!status.is_stale_running());
            assert_eq!(
                status.metadata["cook_progress"]["phase"],
                "worktree_provider_ensure"
            );
            assert_eq!(
                status.metadata["cook_progress"]["provider_budget_ms"],
                120_000
            );

            let report = homeboy_core::daemon::orchestration::reconcile_stale_active_runs()
                .expect("watchdog pass");
            assert_eq!(report["reconciled"], 0, "{report}");
            let retained = agent_task_lifecycle::reconcile_status(run_id).expect("retained run");
            assert_eq!(
                retained.state(),
                homeboy_lifecycle_contract::RunExecutionState::Queued
            );
            assert!(retained
                .cancellation()
                .and_then(|c| c.reason.as_ref())
                .is_none());
        });
    }

    #[test]
    fn fenced_recheck_preserves_ownership_recorded_after_stale_discovery_snapshot() {
        let publish_heartbeat = |run_id: &str| {
            agent_task_lifecycle::record_cook_progress_in_store(
                &test_lifecycle_store(),
                run_id,
                "worktree_provider_lookup",
                1,
                Some("provider lookup started after discovery"),
            )
            .expect("controller heartbeat");
        };
        let publish_owner_pid = |run_id: &str| {
            agent_task_lifecycle::mark_running(run_id).expect("publish owner pid");
        };
        let publish_supervisor_lease = |run_id: &str| {
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                agent_task_lifecycle::record_execution_step_fixture(record, "cook");
            })
            .expect("publish supervisor lease");
        };
        let owners: [(&str, &dyn Fn(&str)); 3] = [
            ("controller heartbeat", &publish_heartbeat),
            ("local owner pid", &publish_owner_pid),
            ("supervisor lease", &publish_supervisor_lease),
        ];
        for (owner, publish) in owners {
            with_isolated_home(|_| {
                let run_id = "reconcile-owner-after-snapshot";
                let plan = AgentTaskPlan::new("reconcile-tick-plan", Vec::new());
                agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");

                let snapshot = discover_runs(AgentTaskDiscoveryFilter::Active)
                    .expect("ownerless queued run discovered");
                let discovered = snapshot
                    .runs
                    .iter()
                    .find(|run| run.run_id == run_id)
                    .expect("stale snapshot contains run");
                assert_eq!(discovered.liveness, Some(AgentTaskLiveness::Stale));

                publish(run_id);

                let fenced =
                    agent_task_lifecycle::exact_record_in_store(&test_lifecycle_store(), run_id)
                        .expect("fenced record");
                assert_eq!(fenced_verdict(&fenced), ReconcileVerdict::Live, "{owner}");
                assert!(!fenced.state().is_terminal(), "{owner}");
            });
        }
    }

    #[test]
    fn parallel_local_supervised_submissions_survive_daemon_reconciliation() {
        with_isolated_home(|_| {
            register_orchestration_driver();
            let job_id = uuid::Uuid::new_v4().to_string();
            let _supervisor = homeboy_core::test_support::EnvVarGuard::set(
                homeboy_core::daemon::step_job::LOCAL_COOK_SUPERVISOR_JOB_ID_ENV,
                &job_id,
            );
            let run_ids = ["reconcile-parallel-local-a", "reconcile-parallel-local-b"];
            std::thread::scope(|scope| {
                for run_id in run_ids {
                    scope.spawn(move || {
                        let plan = AgentTaskPlan::new("parallel-local-cook", Vec::new());

                        agent_task_lifecycle::submit_plan_with_runtime_admission_in_store(
                            &test_lifecycle_store(),
                            &plan,
                            Some(run_id),
                            None,
                            None,
                            |_| Ok(serde_json::json!({ "build": "test" })),
                        )
                        .expect("submit supervised local Cook");
                    });
                }
            });

            let report = homeboy_core::daemon::orchestration::reconcile_stale_active_runs()
                .expect("tick after parallel local submission");
            assert_eq!(report["reconciled"], 0, "{report}");
            for run_id in run_ids {
                let record = agent_task_lifecycle::reconcile_status(run_id).expect("retained");
                assert!(!record.state().is_terminal(), "{run_id} was terminalized");
                assert_eq!(
                    record.execution_supervisor(),
                    Some(&agent_task_lifecycle::ExecutionSupervisor::supervising(
                        job_id.clone(),
                        run_id
                    )),
                );
                assert_eq!(
                    record
                        .run_owner(agent_task_lifecycle::RunOwnerRole::Runner)
                        .and_then(|owner| owner.pid()),
                    Some(std::process::id())
                );
                assert!(record.owner_process_is_running());
                assert!(record
                    .cancellation()
                    .and_then(|c| c.reason.as_ref())
                    .is_none());
            }
        });
    }

    #[test]
    fn missing_runner_pid_after_runner_submission_still_cancels() {
        with_isolated_home(|_| {
            register_orchestration_driver();
            let run_id = "reconcile-missing-post-submission-runner-pid";
            let plan = AgentTaskPlan::new("reconcile-tick-plan", Vec::new());
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
            agent_task_lifecycle::mark_running(run_id).expect("running");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.release_run_owner(
                    &crate::agent_task_lifecycle::SealedWrite::for_test(),
                    crate::agent_task_lifecycle::RunOwnerRole::Runner,
                );
                record.set_runner_binding_for_test(Some("homeboy-lab"), None);
                record.metadata["cook_progress"] = serde_json::json!({
                    "phase": "runner_submission",
                    "attempt": 1,
                });
            })
            .expect("runner submission without PID");

            let stale =
                agent_task_lifecycle::reconcile_status(run_id).expect("status after submission");
            assert_eq!(stale.stale_running_reason(), Some("missing_runner_pid"));

            let report = homeboy_core::daemon::orchestration::reconcile_stale_active_runs()
                .expect("watchdog pass");
            assert_eq!(report["reconciled"], 1, "{report}");
            let cancelled = agent_task_lifecycle::reconcile_status(run_id).expect("cancelled run");
            assert_eq!(
                cancelled.state(),
                homeboy_lifecycle_contract::RunExecutionState::Cancelled
            );
            assert_eq!(cancelled.cancellation_reason(), Some("missing_runner_pid"));
        });
    }

    #[test]
    fn queued_pre_spawn_attempt_with_live_driver_is_not_cancelled() {
        // #19182: a queued attempt in worktree/provider lookup has no runner
        // pid by design. While its Cook driver lock is held it is waiting, not
        // dead, so the fleet reconciler must not cancel it.
        with_isolated_home(|_| {
            register_orchestration_driver();
            let cook_id = "reconcile-pre-spawn-cook";
            let run_id = "reconcile-pre-spawn-cook-attempt-1";
            let plan = AgentTaskPlan::new("reconcile-tick-plan", Vec::new());
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.release_run_owner(
                    &crate::agent_task_lifecycle::SealedWrite::for_test(),
                    crate::agent_task_lifecycle::RunOwnerRole::Runner,
                );
                let metadata = record.metadata.as_object_mut().expect("metadata object");
                metadata.insert("cook_id".to_string(), serde_json::json!(cook_id));
                metadata.insert(
                    "cook_progress".to_string(),
                    serde_json::json!({"phase": "worktree_provider_lookup", "attempt": 1}),
                );
            })
            .expect("queued pre-spawn attempt");

            let (held_tx, held_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let driver = std::thread::spawn(move || {
                let store = super::super::cook_recipe::CookRecipeStore::from_current_data_root()
                    .expect("recipe store");
                let guard = store
                    .try_acquire_cook_driver(cook_id)
                    .expect("acquire")
                    .expect("driver lock free");
                held_tx.send(()).expect("signal held");
                let _ = release_rx.recv();
                drop(guard);
            });
            held_rx.recv().expect("driver held");

            let report = homeboy_core::daemon::orchestration::reconcile_stale_active_runs()
                .expect("watchdog pass");
            release_tx.send(()).expect("release driver");
            driver.join().expect("driver thread");

            assert_eq!(report["reconciled"], 0, "{report}");
            let retained = agent_task_lifecycle::exact_record(run_id).expect("retained run");
            assert_eq!(
                retained.state(),
                homeboy_lifecycle_contract::RunExecutionState::Queued
            );
            assert!(retained
                .cancellation()
                .and_then(|c| c.reason.as_ref())
                .is_none());
        });
    }

    #[test]
    fn fresh_cook_progress_prevents_fleet_cancellation_before_lab_job_binding() {
        // Every controller-owned startup phase, including the repro base check
        // that runs a full gate before dispatch.
        for phase in [
            "workspace_capacity_reservation",
            "prior_attempt_candidate_preservation",
            "repro_base_check",
        ] {
            with_isolated_home(|_| {
                register_orchestration_driver();
                let run_id = format!("cook-pre-provider-heartbeat-{phase}");
                let run_id = run_id.as_str();
                agent_task_lifecycle::submit_plan(
                    &AgentTaskPlan::new("controller-owned-before-lab-binding", Vec::new()),
                    Some(run_id),
                )
                .expect("submit Cook attempt");
                let now = chrono::Utc::now();
                let old = (now - chrono::Duration::minutes(31)).to_rfc3339();
                agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                    record.set_runner_binding_for_test(Some("fixture-lab"), None);
                    record.metadata["cook_progress"] = serde_json::json!({
                        "phase": phase,
                        "attempt": 1,
                        "updated_at": now.to_rfc3339(),
                    });
                    // Runner-targeted progress can be newer than the run-level
                    // timestamp before a runner job id exists.
                    record.updated_at = Some(old.clone());
                })
                .expect("retain controller progress before Lab accepts the job");

                let active =
                    agent_task_lifecycle::exact_record(run_id).expect("queued Cook attempt");
                assert!(active.has_fresh_controller_pre_provider_heartbeat());
                let report = reconcile_stale_active_runs(false).expect("daemon watchdog pass");
                assert_eq!(report.reconciled, 0, "{report:?}");
                assert_eq!(
                    agent_task_lifecycle::exact_record(run_id).unwrap().state(),
                    homeboy_lifecycle_contract::RunExecutionState::Queued,
                    "a live controller heartbeat in `{phase}` must protect its unbound Lab attempt"
                );

                agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                    record.metadata["cook_progress"]["updated_at"] = serde_json::json!(old);
                })
                .expect("expire controller heartbeat");
                let expired = reconcile_stale_active_runs(false).expect("expired watchdog pass");
                assert_eq!(expired.reconciled, 1, "{expired:?}");
                assert_eq!(
                    agent_task_lifecycle::exact_record(run_id).unwrap().state(),
                    homeboy_lifecycle_contract::RunExecutionState::Cancelled,
                    "an expired unbound attempt remains recoverable by the stale-run watchdog"
                );
            });
        }
    }

    #[test]
    fn pre_supervisor_detached_cook_admission_is_not_reconciled_as_stale_work() {
        with_isolated_home(|_| {
            let cook_id = "reconcile-pre-supervisor-cook";
            agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
                &test_lifecycle_store(),
                cook_id,
            )
            .expect("persist detached admission");

            let report = reconcile_stale_active_runs(false).expect("reconcile admission state");

            assert!(
                report.runs.is_empty(),
                "a pre-supervisor admission is not an abandoned executor: {report:#?}"
            );
            let parent =
                agent_task_lifecycle::reconcile_status(cook_id).expect("read durable admission");
            assert_eq!(
                parent.state(),
                homeboy_lifecycle_contract::RunExecutionState::Queued
            );
            assert_eq!(
                parent.detached_admission(),
                Some(&agent_task_lifecycle::DetachedAdmission::PreSupervisor)
            );
        });
    }

    /// Once its attempt takes custody, a materialized root's own step exits.
    /// The sweep settles the root with its attempt's outcome instead of reaping
    /// it as a dead owner, which would fence the attempt (#19515).
    #[test]
    fn materialized_root_settles_from_its_attempt_instead_of_being_reaped() {
        with_isolated_home(|_| {
            let store = test_lifecycle_store();
            let cook_id = "materialized-root";
            let attempt_id = "materialized-root-attempt-1";
            agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&store, cook_id)
                .unwrap();
            agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
                agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
                record.set_runner_pid_for_test(999_999u32);
                let handoff = record.detached_handoff_for_test();
                handoff.admission = agent_task_lifecycle::DetachedAdmission::Materialized;
                handoff.attempt_run_id = Some(attempt_id.to_string());
            })
            .unwrap();
            let plan = AgentTaskPlan::new("materialized-attempt", Vec::new());
            agent_task_lifecycle::submit_plan(&plan, Some(attempt_id)).unwrap();
            agent_task_lifecycle::rewrite_record_for_test(attempt_id, |record| {
                agent_task_lifecycle::set_run_state(record, RunExecutionState::Failed);
            })
            .unwrap();
            store.record_cook_attempt(cook_id, 1, attempt_id).unwrap();

            reconcile_stale_active_runs(false).unwrap();

            let root = agent_task_lifecycle::exact_record_in_store(&store, cook_id).unwrap();
            assert_eq!(root.state(), RunExecutionState::Failed);
        });
    }

    /// A materialized root records the first attempt it handed custody to.
    /// After Cook retries, the index's latest attempt is the one the root
    /// settles from; settling from the handoff's first attempt silently did
    /// nothing, stranding the root in `materializing` for days.
    fn retried_materialized_root(cook_id: &str, latest_state: RunExecutionState) -> String {
        let store = test_lifecycle_store();
        let first = format!("{cook_id}-attempt-1");
        let latest = format!("{cook_id}-attempt-2");
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&store, cook_id)
            .unwrap();
        agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Queued);
            record.set_runner_pid_for_test(999_999u32);
            let handoff = record.detached_handoff_for_test();
            handoff.admission = agent_task_lifecycle::DetachedAdmission::Materialized;
            handoff.attempt_run_id = Some(first.clone());
        })
        .unwrap();
        let plan = AgentTaskPlan::new("retried-materialized-attempt", Vec::new());
        for (attempt, run_id, state) in [
            (1, &first, RunExecutionState::CandidateRecoverable),
            (2, &latest, latest_state),
        ] {
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).unwrap();
            if state == RunExecutionState::Running {
                // This test process owns the live attempt.
                agent_task_lifecycle::mark_running(run_id).unwrap();
            } else {
                agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                    agent_task_lifecycle::set_run_state(record, state);
                })
                .unwrap();
            }
            store.record_cook_attempt(cook_id, attempt, run_id).unwrap();
        }
        latest
    }

    #[test]
    fn retried_materialized_root_settles_from_its_latest_attempt() {
        with_isolated_home(|_| {
            let store = test_lifecycle_store();
            let cook_id = "retried-materialized-root";
            retried_materialized_root(cook_id, RunExecutionState::Failed);

            reconcile_stale_active_runs(false).unwrap();

            let root = agent_task_lifecycle::exact_record_in_store(&store, cook_id).unwrap();
            assert_eq!(root.state(), RunExecutionState::Failed);
            assert!(
                discover_runs_in_store(
                    &store,
                    AgentTaskDiscoveryFilter::Active,
                    Default::default()
                )
                .unwrap()
                .runs
                .iter()
                .all(|run| run.run_id != cook_id),
                "a settled root leaves active discovery"
            );
        });
    }

    #[test]
    fn retried_materialized_root_stays_live_while_its_latest_attempt_runs() {
        with_isolated_home(|_| {
            let store = test_lifecycle_store();
            let cook_id = "retried-materialized-root-live";
            retried_materialized_root(cook_id, RunExecutionState::Running);

            reconcile_stale_active_runs(false).unwrap();

            let root = agent_task_lifecycle::exact_record_in_store(&store, cook_id).unwrap();
            assert!(!root.state().is_terminal(), "{:?}", root.state());
        });
    }

    #[test]
    fn expired_unattached_detached_admission_terminalizes() {
        with_isolated_home(|_| {
            let cook_id = "expired-pre-supervisor";
            agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
                &test_lifecycle_store(),
                cook_id,
            )
            .unwrap();
            agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
                let handoff = record.detached_handoff_for_test();
                handoff.launcher = None;
                handoff.deadline = Some("2000-01-01T00:00:00Z".parse().unwrap());
            })
            .unwrap();
            let report = reconcile_stale_active_runs(false).unwrap();
            assert_eq!(report.reconciled, 1, "{report:#?}");
            let parent = agent_task_lifecycle::reconcile_status(cook_id).unwrap();
            assert_eq!(
                parent.state(),
                homeboy_lifecycle_contract::RunExecutionState::Failed
            );
            assert!(matches!(
                parent.detached_admission(),
                Some(agent_task_lifecycle::DetachedAdmission::Failed { .. })
            ));
        });
    }

    #[test]
    fn attached_detached_admission_outlives_its_pre_supervisor_deadline() {
        with_isolated_home(|_| {
            let cook_id = "attached-detached-admission";
            agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
                &test_lifecycle_store(),
                cook_id,
            )
            .expect("persist detached admission");
            agent_task_lifecycle::record_detached_cook_handoff_child_in_store(
                &test_lifecycle_store(),
                cook_id,
                1,
                homeboy_core::process::ProcessStartIdentity::Macos {
                    start_seconds: 1,
                    start_microseconds: 1,
                },
            )
            .expect("attach child identity");
            agent_task_lifecycle::record_detached_cook_supervisor_in_store(
                &test_lifecycle_store(),
                cook_id,
                "supervisor-1",
            )
            .expect("attach supervisor");
            agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
                record.detached_handoff_for_test().deadline =
                    Some("2000-01-01T00:00:00+00:00".parse().unwrap());
            })
            .expect("expire old admission lease");

            let report = reconcile_stale_active_runs(false).expect("reconcile attached admission");

            assert!(report.runs.is_empty(), "{report:#?}");
            assert_eq!(
                agent_task_lifecycle::reconcile_status(cook_id)
                    .expect("read protected parent")
                    .detached_admission(),
                Some(&agent_task_lifecycle::DetachedAdmission::Supervising)
            );
        });
    }

    /// A runner-local `running` record (the shape a Lab daemon reconciles for
    /// its own runs) whose projection heartbeat aged past the liveness window
    /// and that has no local owner pid: only its runner job can say whether the
    /// work is still alive.
    fn stale_runner_backed_run(run_id: &str, runner_job_id: &str) {
        let plan = AgentTaskPlan::new("reconcile-runner-job-plan", Vec::new());
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
        agent_task_lifecycle::mark_running(run_id).expect("running");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.release_run_owner(
                &crate::agent_task_lifecycle::SealedWrite::for_test(),
                crate::agent_task_lifecycle::RunOwnerRole::Runner,
            );
            let runner = record.runner_id().unwrap_or("homeboy-lab").to_owned();
            record.set_runner_binding_for_test(Some(&runner), Some(&runner_job_id));
            record.updated_at = Some(
                (chrono::Utc::now() - chrono::Duration::hours(2))
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            );
        })
        .expect("stale runner-backed projection");
    }

    fn local_job_store() -> homeboy_core::api_jobs::JobStore {
        homeboy_core::api_jobs::JobStore::open_without_reconciliation(
            test_lifecycle_store().observation_db_path(),
        )
        .expect("local daemon job store")
    }

    #[test]
    fn fleet_reconcile_never_cancels_a_stale_projection_of_a_live_runner_job() {
        with_isolated_home(|_| {
            register_orchestration_driver();
            let jobs = local_job_store();
            let job = jobs.create("agent-task.run-plan");
            jobs.start(job.id).expect("runner job is running");
            let run_id = "reconcile-live-runner-job";
            stale_runner_backed_run(run_id, &job.id.to_string());

            let report = reconcile_stale_active_runs(false).expect("fleet reconcile");

            assert_eq!(report.reconciled, 0, "{report:?}");
            let run = report
                .runs
                .iter()
                .find(|run| run.run_id == run_id)
                .expect("stale projection is considered");
            assert_eq!(run.action, "no-op");
            assert_eq!(run.stale_reason.as_deref(), Some("runner_job_live"));
            let retained = agent_task_lifecycle::exact_record(run_id).expect("retained run");
            assert_eq!(
                retained.state(),
                homeboy_lifecycle_contract::RunExecutionState::Running
            );
            assert!(retained
                .cancellation()
                .and_then(|c| c.reason.as_ref())
                .is_none());
            assert!(retained
                .cancellation()
                .and_then(|c| c.provenance.as_ref())
                .is_none());
            assert!(
                retained.metadata.get("stale_running").is_none(),
                "reconcile never persists a stale-running latch"
            );

            // The scoped reconcile the daemon action performs is equally inert.
            let scoped =
                reconcile_run_in_store(&test_lifecycle_store(), run_id, false).expect("scoped");
            assert_eq!(scoped.reconciled, 0, "{scoped:?}");
            assert!(!agent_task_lifecycle::exact_record(run_id)
                .expect("retained run")
                .state()
                .is_terminal());
        });
    }

    /// Age a daemon job's own heartbeat (its row, body, and events) as a job
    /// that emitted no job event for two hours would look.
    fn age_runner_job(job_id: uuid::Uuid) {
        let aged_ms = (chrono::Utc::now() - chrono::Duration::hours(2)).timestamp_millis();
        let ledger = rusqlite::Connection::open(test_lifecycle_store().observation_db_path())
            .expect("open daemon job ledger");
        ledger
            .execute(
                "UPDATE daemon_jobs SET updated_at_ms = ?1,
                     body = json_set(body, '$.job.updated_at_ms', ?1)
                 WHERE job_id = ?2",
                rusqlite::params![aged_ms, job_id.to_string()],
            )
            .expect("age job row");
        ledger
            .execute(
                "UPDATE daemon_job_events SET body = json_set(body, '$.timestamp_ms', ?1)
                 WHERE job_id = ?2",
                rusqlite::params![aged_ms, job_id.to_string()],
            )
            .expect("age job events");
    }

    /// #17648: a runner job that is still writing output is live from its own
    /// progress evidence, even when its job events and the run projection have
    /// aged past the liveness window.
    #[test]
    fn runner_job_progress_keeps_a_quiet_job_out_of_heartbeat_stale() {
        with_isolated_home(|home| {
            register_orchestration_driver();
            let jobs = local_job_store();
            let job = jobs.create("agent-task.run-plan");
            jobs.start(job.id).expect("runner job is running");
            age_runner_job(job.id);
            let run_id = "reconcile-progressing-runner-job";
            stale_runner_backed_run(run_id, &job.id.to_string());

            let quiet = agent_task_lifecycle::exact_record(run_id).expect("run");
            let evidence =
                agent_task_lifecycle::observe_runner_job_in_store(&test_lifecycle_store(), &quiet)
                    .expect("runner job evidence");
            assert_eq!(
                evidence.observation,
                agent_task_lifecycle::RunnerJobObservation::HeartbeatStale,
                "a job with no progress evidence is still heartbeat-stale"
            );

            // The provider keeps writing output on the runner host.
            let stdout = home.path().join("provider-stdout.log");
            std::fs::write(&stdout, "still working\n").expect("provider output");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.metadata["provider_executions"] = serde_json::json!([{
                    "key": "task:1",
                    "task_id": "task",
                    "state": "running",
                    "started_at": "2020-01-01T00:00:00Z",
                    "runtime_evidence": { "stdout": format!("file://{}", stdout.display()) },
                }]);
            })
            .expect("record provider execution");

            let progressing = agent_task_lifecycle::exact_record(run_id).expect("run");
            let evidence = agent_task_lifecycle::observe_runner_job_in_store(
                &test_lifecycle_store(),
                &progressing,
            )
            .expect("runner job evidence");
            assert_eq!(
                evidence.observation,
                agent_task_lifecycle::RunnerJobObservation::Live
            );

            let report = reconcile_stale_active_runs(false).expect("fleet reconcile");
            assert_eq!(report.reconciled, 0, "{report:?}");
            assert!(report.runs.iter().all(|run| run.run_id != run_id
                || run.stale_reason.as_deref() != Some("runner_heartbeat_stale")));
            let retained = agent_task_lifecycle::exact_record(run_id).expect("retained run");
            assert_eq!(
                retained.state(),
                homeboy_lifecycle_contract::RunExecutionState::Running
            );
            assert!(!retained.is_stale_running(), "{:?}", retained.metadata);
        });
    }

    #[test]
    fn fleet_reconcile_cancels_a_verifiably_gone_runner_job_with_reconciler_provenance() {
        with_isolated_home(|_| {
            register_orchestration_driver();
            let _runner = agent_task_lifecycle::RunnerContinuationTestGuard::install(Box::new(
                super::super::tests::RunnerAuthorityFixture::removed(),
            ));
            let run_id = "reconcile-gone-runner-job";
            stale_runner_backed_run(run_id, &uuid::Uuid::new_v4().to_string());

            let report = reconcile_stale_active_runs(false).expect("fleet reconcile");

            assert_eq!(report.reconciled, 1, "{report:?}");
            let cancelled = agent_task_lifecycle::exact_record(run_id).expect("cancelled run");
            assert_eq!(
                cancelled.state(),
                homeboy_lifecycle_contract::RunExecutionState::Cancelled
            );
            assert_eq!(cancelled.cancellation_reason(), Some("runner_removed"));
            let provenance = cancelled
                .cancellation()
                .unwrap()
                .provenance
                .as_ref()
                .unwrap();
            assert_eq!(provenance["actor"], "fleet-reconciler");
            assert_eq!(provenance["cause"], "reconcile");
            assert_eq!(provenance["reason"], "runner_removed");
            assert_eq!(
                provenance["evidence"]["runner_job"]["observation"],
                "runner_removed"
            );
            assert_eq!(
                provenance["evidence"]["runner_job"]["source"],
                "runner_configuration"
            );
            assert_ne!(
                provenance["reason"], "runner_job_unverified_after_daemon_restart",
                "no daemon restart was evidenced"
            );
        });
    }

    struct DetachedRunnerProbe(homeboy_core::api_jobs::RunnerJobLogSnapshot);

    impl agent_task_lifecycle::runner_continuation::RunnerContinuationProvider for DetachedRunnerProbe {
        fn runner_job_log_snapshot(
            &self,
            _: &str,
            _: &str,
        ) -> Result<homeboy_core::api_jobs::RunnerJobLogSnapshot> {
            Ok(self.0.clone())
        }

        fn is_runner_connected(&self, _: &str) -> bool {
            true
        }

        fn run_continuation_exec(&self, _: &str, _: &str, _: &[String], _: &str) -> Result<i32> {
            panic!("reconcile must not execute runner commands")
        }
    }

    fn fresh_detached_handoff_tick(terminal: bool) {
        with_isolated_home(|_| {
            let run_id = "reconcile-fresh-detached";
            let cook_id = "reconcile-fresh-cook";
            let request = serde_json::from_value(serde_json::json!({
                "schema": "homeboy/agent-task-request/v1",
                "task_id": "task",
                "executor": { "backend": "test" },
                "instructions": "test"
            }))
            .expect("task request");
            let plan = AgentTaskPlan::new("fresh-detached-plan", vec![request]);
            let mut job = local_job_store().create("agent-task.run-plan");
            job.status = if terminal {
                homeboy_core::api_jobs::JobStatus::Succeeded
            } else {
                homeboy_core::api_jobs::JobStatus::Running
            };
            job.finished_at_ms = terminal.then_some(job.updated_at_ms);
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit");
            agent_task_lifecycle::record_detached_lab_run(
                agent_task_lifecycle::DetachedLabRunRecord {
                    run_id,
                    runner_id: "test-lab",
                    runner_job_id: &job.id.to_string(),
                    remote_workspace: "/runner/workspace",
                    remote_command: &["homeboy".to_string()],
                },
            )
            .expect("accept detached handoff");
            let store = super::super::cook_recipe::CookRecipeStore::for_lifecycle_store(
                &test_lifecycle_store(),
            );
            store
                .persist_recipe(&super::super::cook_recipe::AgentTaskCookRecipe {
                    schema: "homeboy/agent-task-cook-recipe/v1".to_string(),
                    cook_id: cook_id.to_string(),
                    attempts: vec![super::super::cook_recipe::AgentTaskCookRecipeAttempt {
                        attempt: 1,
                        run_id: run_id.to_string(),
                        plan,
                        lineage: None,
                    }],
                    promotion_transport: serde_json::json!({}),
                    gate_policy: serde_json::json!({}),
                    retry_budget: serde_json::json!({"max_attempts": 1}),
                    finalization: serde_json::json!({}),
                    source_refs: Vec::new(),
                    runtime_generation: homeboy_core::build_identity::current().display,
                    sensitive_mappings: Vec::new(),
                    harvest_context: Default::default(),
                    defaulted_gate_runner: false,
                    preacceptance_fallback: None,
                })
                .expect("persist Cook recipe");
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                1,
                run_id,
            )
            .expect("register Cook attempt");
            let _probe = agent_task_lifecycle::RunnerContinuationTestGuard::install(Box::new(
                DetachedRunnerProbe(homeboy_core::api_jobs::RunnerJobLogSnapshot {
                    events: if terminal {
                        vec![homeboy_core::api_jobs::JobEvent {
                            sequence: 1,
                            job_id: job.id,
                            kind: homeboy_core::api_jobs::JobEventKind::Progress,
                            timestamp_ms: job.updated_at_ms,
                            message: None,
                            data: Some(serde_json::json!({
                                "schema": "homeboy/agent-task-run-plan-lifecycle-event/v1",
                                "identity": {
                                    "runner_id": "test-lab", "runner_job_id": job.id.to_string(),
                                    "persisted_run_id": run_id, "run_id": run_id
                                },
                                "aggregate": crate::agent_task_scheduler::AgentTaskAggregate {
                                    schema: "homeboy/agent-task-aggregate/v1".to_string(),
                                    plan_id: "fresh-detached-plan".to_string(),
                                    totals: crate::agent_task_scheduler::AgentTaskAggregateTotals::from_outcomes(1, &[crate::agent_task::AgentTaskOutcome {
                                        task_id: "task".to_string(),
                                        status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
                                        ..Default::default()
                                    }]),
                                    outcomes: vec![crate::agent_task::AgentTaskOutcome {
                                        task_id: "task".to_string(),
                                        status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
                                        ..Default::default()
                                    }],
                                    events: Vec::new(), artifact_lineage: Vec::new(), child_runs: Vec::new(), artifact_bindings: Vec::new(), queue: Default::default(),
                                }
                            })),
                        }]
                    } else {
                        Vec::new()
                    },
                    job,
                }),
            ));
            let before = agent_task_lifecycle::exact_record(run_id).expect("before tick");
            assert!(!before.state().is_terminal());
            assert!(!before.is_stale_running());
            let preview = reconcile_stale_active_runs(true).expect("preview");
            assert_eq!(preview.failed, 0);
            assert_eq!(
                agent_task_lifecycle::exact_record(run_id).expect("preview untouched"),
                before
            );
            let report = reconcile_stale_active_runs(false).expect("daemon tick");
            if terminal {
                // This unit-test harness has no CLI scheduler registered. A
                // failed submission must retain pending work, and the error
                // proves the tick attempted submission, not only enqueueing.
                assert_eq!(report.failed, 1, "{report:?}");
                assert_eq!(
                    report.runs[0].error.as_deref(),
                    Some("terminal Cook scheduler is not registered")
                );
            } else {
                assert_eq!(report.failed, 0, "{report:?}");
            }
            let after = agent_task_lifecycle::exact_record(run_id).expect("after tick");
            if terminal {
                assert!(after.state().is_terminal());
                let continuation = after.cook_continuation().cloned();
                assert!(
                    matches!(
                        continuation
                            .as_ref()
                            .and_then(|c| c.work.as_ref())
                            .map(|w| &w.stage),
                        Some(agent_task_lifecycle::CookContinuationStage::Pending { .. })
                    ),
                    "{continuation:?}"
                );
                // The failed submission handed the work to no consumer job.
                assert_eq!(
                    continuation.as_ref().and_then(|c| c.scheduler.as_ref()),
                    None
                );
                reconcile_stale_active_runs(false).expect("repeat tick");
                assert_eq!(
                    agent_task_lifecycle::exact_record(run_id)
                        .expect("replayed")
                        .cook_continuation()
                        .cloned(),
                    continuation
                );
            } else {
                assert!(!after.state().is_terminal());
                assert!(after.cook_continuation().is_none());
                assert!(after
                    .cancellation()
                    .and_then(|c| c.reason.as_ref())
                    .is_none());
                assert_eq!(after.state(), before.state());
            }
        });
    }

    #[test]
    fn reconcile_fresh_detached_handoff_retains_runner_or_submits_cook_continuation() {
        for terminal in [false, true] {
            fresh_detached_handoff_tick(terminal);
        }
    }

    #[test]
    fn fleet_reconcile_names_a_terminal_runner_job() {
        with_isolated_home(|_| {
            register_orchestration_driver();
            let jobs = local_job_store();
            let job = jobs.create("agent-task.run-plan");
            jobs.start(job.id).expect("runner job started");
            jobs.cancel(job.id, "runner job ended")
                .expect("runner job terminal");
            let _runner = agent_task_lifecycle::RunnerContinuationTestGuard::install(Box::new(
                super::super::tests::RunnerAuthorityFixture::removed(),
            ));
            let run_id = "reconcile-terminal-runner-job";
            stale_runner_backed_run(run_id, &job.id.to_string());

            let preview = reconcile_stale_active_runs(true).expect("preview");
            let previewed = preview
                .runs
                .iter()
                .find(|run| run.run_id == run_id)
                .expect("candidate");
            assert_eq!(previewed.action, "would-reconcile");
            assert_eq!(
                previewed.stale_reason.as_deref(),
                Some("runner_job_terminal")
            );

            let report = reconcile_stale_active_runs(false).expect("fleet reconcile");
            assert_eq!(report.reconciled, 1, "{report:?}");
            let cancelled = agent_task_lifecycle::exact_record(run_id).expect("cancelled run");
            assert_eq!(cancelled.cancellation_reason(), Some("runner_job_terminal"));
            assert_eq!(
                cancelled
                    .cancellation()
                    .unwrap()
                    .provenance
                    .as_ref()
                    .unwrap()["evidence"]["runner_job"]["job_status"],
                "cancelled"
            );
        });
    }

    #[test]
    fn runner_job_observation_permits_cancellation_only_for_gone_or_terminal_jobs() {
        use agent_task_lifecycle::RunnerJobObservation as Observation;
        for observation in [
            Observation::Live,
            Observation::HeartbeatStale,
            Observation::Unverifiable,
        ] {
            assert!(!observation.permits_cancellation(), "{observation:?}");
        }
        for observation in [
            Observation::Terminal,
            Observation::LostAfterDaemonRestart,
            Observation::NotFound,
            Observation::RunnerRemoved,
        ] {
            assert!(observation.permits_cancellation(), "{observation:?}");
        }
    }
}
