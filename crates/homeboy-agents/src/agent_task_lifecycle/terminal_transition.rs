//! Typed compare-and-swap terminal transitions for agent-task runs (#15718).
//!
//! `write_record` rewrites the whole snapshot under the config lock. A writer
//! that read the record earlier and then decided to terminalize it replaced
//! whatever had happened since, including another writer's terminal decision:
//! the only guard was SQL refusing a `running` status over a terminal row, and
//! a terminal-over-terminal write is not `running`.
//!
//! [`AgentTaskLifecycleStore::transition`] instead takes the revision the
//! caller decided from. The store commits only while the stored revision still
//! equals it (checked in the same SQL statement as the row replacement), bumps
//! the revision, and appends a `run.transitioned` event in that transaction. A
//! stale writer gets [`AgentTaskTransitionError::Conflict`] and writes nothing.
//!
//! Non-terminal advances validate against the stored record. Untyped
//! annotations run under the lifecycle lock and commit at the revision read.
//!
//! Whatever the commit kind, the edge from the stored state to the committed
//! one must be legal in [`RunExecutionState::can_transition_to`]. The single
//! write path refuses any other edge with [`AGENT_TASK_ILLEGAL_TRANSITION`];
//! the per-kind rules below only narrow it.

use super::*;
use homeboy_control_plane_contract::ControlPlaneState;
use homeboy_lifecycle_contract::RunExecutionState;

/// A typed terminal transition. The store applies it to the record stored at
/// the expected revision, never to a caller-held snapshot of unknown age.
#[derive(Debug, Clone)]
pub enum AgentTaskTransition {
    /// Terminalize a detached admission with its typed outcome.
    EndDetachedHandoff {
        handoff: super::DetachedHandoff,
        failure: Option<super::CookControllerFailure>,
    },
    /// Terminalize the run. `metadata` entries replace the same top-level
    /// metadata keys (a `null` value removes the key); every other field of
    /// the stored record is preserved.
    Terminate {
        outcome: RunExecutionState,
        metadata: serde_json::Map<String, Value>,
    },
    /// Terminalize the run from its execution step, recording the step's
    /// failure and, when given, its final scheduling fence.
    TerminateExecutionStep {
        outcome: RunExecutionState,
        scheduling: Option<Box<ExecutionScheduling>>,
        failure: Value,
    },
    /// Commit a terminal aggregate projection the caller prepared from the
    /// record at the expected revision.
    ///
    /// The aggregate projection still replaces the record's task, artifact,
    /// handle and evidence fields wholesale, and its callers attach
    /// source-specific evidence to the prepared record first, so the prepared
    /// record is carried as-is. The revision check is what makes that safe: it
    /// commits only if nothing else was written since the caller read it.
    ProjectAggregate {
        prepared: Box<AgentTaskRunRecord>,
        aggregate: Box<AgentTaskAggregate>,
    },
    /// Commit a terminal record the caller prepared from the record at the
    /// expected revision, leaving the mirrored aggregate untouched.
    ///
    /// For terminal writes whose source-specific projection touches more than
    /// top-level metadata (task states, provider handles, runner evidence), so
    /// it cannot be expressed as [`Self::Terminate`]. As with
    /// [`Self::ProjectAggregate`], the revision check is what makes carrying
    /// the prepared record safe.
    CommitRecord { prepared: Box<AgentTaskRunRecord> },
    /// Settle a cancellation and its evidence in the same terminal commit.
    SettleCancellation {
        prepared: Box<AgentTaskRunRecord>,
        cancellation: Box<RunCancellation>,
        aggregate: Option<Box<AgentTaskAggregate>>,
        /// Whether this is an explicit terminal commit rather than a live
        /// cancellation settlement, which has its own `run.cancelled` receipt.
        record_transition: bool,
    },
    /// A typed non-terminal state or ownership change, prepared from the
    /// record at the expected revision and validated against it.
    Advance {
        kind: AgentTaskAdvance,
        prepared: Box<AgentTaskRunRecord>,
    },
}

/// The non-terminal state and ownership transitions a run can make. Each is
/// validated against the stored record it replaces; a conflict names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentTaskAdvance {
    /// Create the run from a plan submission, or replace its plan-derived
    /// fields on re-submission.
    Submit,
    /// Update cancellation requests or observations without changing run state.
    RequestCancellation,
    /// Advance a detached admission or reclaim a failed launch.
    DetachedHandoff,
    /// A consumer claimed the run: `Queued` -> `Running`, or a new owner
    /// reclaimed a running run whose owner is gone.
    Start,
    /// Return a live run to the queue before provider work begins.
    Requeue,
    /// Register a Cook attempt, inheriting its parent's supervisor reference.
    InheritExecutionSupervisor,
    /// Publish or refresh the controller's pending Lab handoff.
    PendLabHandoff,
    /// Bind the runner daemon's accepted job, moving the run to `Running`.
    BindLabHandoff,
    /// Drop an unaccepted Lab handoff so the run executes locally.
    ReleaseLabHandoff,
    /// Mark an unaccepted Lab handoff expired on a run already cancelled.
    ExpireLabHandoff,
    /// Change the Cook continuation without changing run state.
    CookContinuation,
    /// Bind workspace evidence without changing execution state or custody.
    CookWorkspace,
    /// Record baseline evidence without changing execution state or custody.
    CookBaseline,
    /// Bind a run to its Cook without changing execution state or custody.
    CookMembership,
    /// Rebind a claimed run to the control-plane request that executes it,
    /// without changing execution state or custody.
    BindSubmission,
    /// Record retry successors or recovery without changing execution state or
    /// custody.
    RetryLineage,
    /// Adopt a placement decision, or record its outcome, admission wait or Lab
    /// preacceptance receipt, without changing run state.
    ExecutionPlacement,
    /// Hand promotion custody to this process with its progress.
    PromotionProgress,
    /// Reserve provider execution or hand its custody to the child process,
    /// or record the execution step that runs it without changing run state.
    ProviderExecution,
    /// Claim, supersede or release a replacement gate fence and its custody.
    ReplacementGate,
    /// Start, interrupt or close adoption without changing run state.
    CandidateAdoption,
    RecordDaemonOwner,
    /// Bind runner-local execution without changing the run state.
    BindRunnerExecution,
    /// Project the phase, failure or recovery evidence of the run's runner
    /// without changing run state.
    RunnerPhase,
    /// Record a controller failure, its replacement run or a registered
    /// reference without changing run state.
    ControllerRecord,
    /// Record Cook progress or delivery evidence without changing run state.
    CookDelivery,
    /// Record `recover`'s takeover from an owner that only waited for
    /// admission, clearing its wait, without changing run state.
    AdmissionWaitTakeover,
    /// Record the operator's re-placement of a queued gate without changing
    /// run state.
    GateReplacement,
}

impl AgentTaskAdvance {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Submit => "submit",
            Self::RequestCancellation => "request_cancellation",
            Self::DetachedHandoff => "detached_handoff",
            Self::Start => "start",
            Self::Requeue => "requeue",
            Self::InheritExecutionSupervisor => "inherit_execution_supervisor",
            Self::PendLabHandoff => "pend_lab_handoff",
            Self::BindLabHandoff => "bind_lab_handoff",
            Self::ReleaseLabHandoff => "release_lab_handoff",
            Self::ExpireLabHandoff => "expire_lab_handoff",
            Self::CookContinuation => "cook_continuation",
            Self::CookWorkspace => "cook_workspace",
            Self::CookBaseline => "cook_baseline",
            Self::CookMembership => "cook_membership",
            Self::BindSubmission => "bind_submission",
            Self::RetryLineage => "retry_lineage",
            Self::ExecutionPlacement => "execution_placement",
            Self::PromotionProgress => "promotion_progress",
            Self::ProviderExecution => "provider_execution",
            Self::ReplacementGate => "replacement_gate",
            Self::CandidateAdoption => "candidate_adoption",
            Self::BindRunnerExecution => "bind_runner_execution",
            Self::RecordDaemonOwner => "record_daemon_owner",
            Self::RunnerPhase => "runner_phase",
            Self::ControllerRecord => "controller_record",
            Self::CookDelivery => "cook_delivery",
            Self::AdmissionWaitTakeover => "admission_wait_takeover",
            Self::GateReplacement => "gate_replacement",
        }
    }

    /// Why `prepared` is not this transition from `stored`, if it is not.
    fn violation(
        self,
        stored: &AgentTaskRunRecord,
        prepared: &AgentTaskRunRecord,
    ) -> Option<&'static str> {
        let handoff_state = |record: &AgentTaskRunRecord| record.lab_handoff().map(|h| h.state);
        if stored.execution_step_process() != prepared.execution_step_process()
            && !matches!(self, Self::Submit | Self::Start | Self::Requeue)
        {
            return Some("this transition cannot change the execution-step process");
        }
        if stored.execution_supervisor() != prepared.execution_supervisor()
            && !matches!(self, Self::Submit | Self::InheritExecutionSupervisor)
        {
            return Some("this transition cannot change the execution supervisor");
        }
        if stored.execution_step() != prepared.execution_step()
            && !matches!(
                self,
                Self::Submit | Self::DetachedHandoff | Self::Requeue | Self::ProviderExecution
            )
        {
            return Some("this transition cannot change the execution-step intents");
        }
        // A requeue returns an unmaterialized admission to the daemon queue,
        // so it may move that admission's sub-state and nothing else.
        let handoff_phase = |record: &AgentTaskRunRecord| {
            record.detached_handoff().cloned().map(|mut handoff| {
                handoff.unmaterialized = None;
                handoff
            })
        };
        if prepared.detached_handoff() != stored.detached_handoff()
            && self != Self::DetachedHandoff
            && !(self == Self::Requeue
                && stored.unmaterialized_admission().is_some()
                && prepared.unmaterialized_admission().is_some()
                && handoff_phase(prepared) == handoff_phase(stored))
        {
            return Some("this transition cannot change detached admission");
        }
        if prepared.admission_wait_takeover() != stored.admission_wait_takeover()
            && self != Self::AdmissionWaitTakeover
        {
            return Some("this transition cannot change the admission-wait takeover");
        }
        if (
            prepared.execution_placement_decision(),
            prepared.execution_placement_outcome(),
            prepared.execution_placement_transition(),
        ) != (
            stored.execution_placement_decision(),
            stored.execution_placement_outcome(),
            stored.execution_placement_transition(),
        ) && !matches!(self, Self::Submit | Self::ExecutionPlacement)
        {
            return Some("this transition cannot change the execution placement");
        }
        if prepared.execution_placement_invalidation() != stored.execution_placement_invalidation()
            && self != Self::Submit
        {
            return Some("the placement invalidation is fixed at submission");
        }
        if prepared.admission_wait() != stored.admission_wait()
            && !matches!(
                self,
                Self::Submit | Self::ExecutionPlacement | Self::AdmissionWaitTakeover
            )
        {
            return Some("this transition cannot change the admission wait");
        }
        if prepared.gate_replacement() != stored.gate_replacement() && self != Self::GateReplacement
        {
            return Some("this transition cannot change the gate replacement");
        }
        if prepared.cook_continuation() != stored.cook_continuation()
            && self != Self::CookContinuation
        {
            return Some("this transition cannot change the Cook continuation");
        }
        if prepared.cook_workspace_binding() != stored.cook_workspace_binding()
            && !matches!(
                self,
                Self::CookWorkspace | Self::Submit | Self::DetachedHandoff
            )
        {
            return Some("this transition cannot change the Cook workspace binding");
        }
        if prepared.controller_record() != stored.controller_record()
            && !matches!(
                self,
                Self::Submit
                    | Self::ControllerRecord
                    | Self::CookContinuation
                    | Self::BindRunnerExecution
                    | Self::BindLabHandoff
                    | Self::ReleaseLabHandoff
                    | Self::RunnerPhase
            )
        {
            return Some("this transition cannot change the controller record");
        }
        if prepared.cook_progress() != stored.cook_progress()
            && !matches!(self, Self::Submit | Self::CookDelivery)
        {
            return Some("this transition cannot change the Cook progress");
        }
        if prepared.provider_executions() != stored.provider_executions()
            && !matches!(
                self,
                Self::Submit | Self::ProviderExecution | Self::RunnerPhase
            )
        {
            return Some("this transition cannot change the provider executions");
        }
        if prepared.cook_baseline() != stored.cook_baseline() && self != Self::CookBaseline {
            return Some("this transition cannot change the Cook baseline");
        }
        if prepared.cook_membership() != stored.cook_membership()
            && !matches!(
                self,
                Self::Submit | Self::CookMembership | Self::InheritExecutionSupervisor
            )
        {
            return Some("this transition cannot change the Cook membership");
        }
        if prepared.submission() != stored.submission()
            && !matches!(self, Self::Submit | Self::BindSubmission)
        {
            return Some("this transition cannot change the submission");
        }
        if prepared.retry_lineage() != stored.retry_lineage()
            && !matches!(self, Self::Submit | Self::RetryLineage)
        {
            return Some("this transition cannot change the retry lineage");
        }
        if prepared.delivery_repair_base() != stored.delivery_repair_base() {
            return Some("the delivery repair base is fixed at submission");
        }
        if prepared.cancellation() != stored.cancellation() && self != Self::RequestCancellation {
            return Some("this transition cannot change cancellation");
        }
        match self {
            Self::Submit => None,
            Self::BindRunnerExecution => (stored.state() != prepared.state())
                .then_some("runner binding cannot change run state"),
            Self::RequestCancellation => (ownership_change(stored, prepared).is_some()
                || cancellation_settlement_changed(stored, prepared))
                .then_some("a cancellation request cannot change ownership, run state or settled evidence"),
            Self::DetachedHandoff => (stored.detached_handoff().is_none()
                || prepared.detached_handoff().is_none()
                || (prepared.state() != stored.state()
                    && !(matches!(stored.detached_admission(), Some(super::DetachedAdmission::Failed { .. }))
                        && stored.state() == RunExecutionState::Failed
                        && prepared.state() == RunExecutionState::Queued)))
                .then_some("detached admission must advance an existing handoff or reclaim a failed launch"),
            Self::Start => (stored.state().is_terminal()
                || prepared.state() != RunExecutionState::Running)
                .then_some("start must move a live run to running"),
            Self::Requeue => (stored.state().is_terminal()
                || prepared.state() != RunExecutionState::Queued)
                .then_some("requeue must return a live run to the queue"),
            Self::InheritExecutionSupervisor => (prepared.state() != stored.state()
                || stored.execution_supervisor().is_some()
                || !matches!(
                    prepared.execution_supervisor(),
                    Some(ExecutionSupervisor::Inherited { .. })
                ))
            .then_some(
                "an inherited supervisor can only fill an empty binding without changing run state",
            ),
            Self::PendLabHandoff => (stored.state().is_terminal()
                || prepared.state() != stored.state()
                || accepted(stored).is_some()
                || handoff_state(prepared) != Some(AgentTaskLabHandoffState::Pending))
            .then_some("a pending Lab handoff requires a live, unaccepted run"),
            Self::BindLabHandoff => match (accepted(stored), accepted(prepared)) {
                _ if prepared.state() != RunExecutionState::Running => {
                    Some("binding a Lab handoff must leave the run running")
                }
                (_, None) => Some("binding a Lab handoff must accept a runner job"),
                (Some(stored), Some(prepared))
                    if stored.runner_job_id != prepared.runner_job_id =>
                {
                    Some("an accepted Lab handoff cannot be rebound to another job")
                }
                // Late acceptance may supersede only the synthetic expiry
                // cancellation of an unaccepted handoff.
                _ if stored.state().is_terminal()
                    && handoff_state(stored) != Some(AgentTaskLabHandoffState::Expired) =>
                {
                    Some("a terminal run cannot bind a Lab handoff")
                }
                _ => None,
            },
            Self::ReleaseLabHandoff => (stored.state().is_terminal()
                || prepared.state() != stored.state()
                || accepted(stored).is_some()
                || prepared.lab_handoff().is_some())
            .then_some("only a live, unaccepted Lab handoff can be released"),
            Self::ExpireLabHandoff => (stored.state() != RunExecutionState::Cancelled
                || prepared.state() != stored.state()
                || handoff_state(prepared) != Some(AgentTaskLabHandoffState::Expired))
            .then_some("only a cancelled run's Lab handoff can expire"),
            Self::CookContinuation
            | Self::CookWorkspace
            | Self::CookBaseline
            | Self::CookMembership
            | Self::BindSubmission
            | Self::RetryLineage
            | Self::ExecutionPlacement
            | Self::PromotionProgress
            | Self::ProviderExecution
            | Self::ReplacementGate
            | Self::CandidateAdoption
            | Self::RecordDaemonOwner
            | Self::RunnerPhase
            | Self::ControllerRecord
            | Self::CookDelivery
            | Self::AdmissionWaitTakeover
            | Self::GateReplacement => {
                ownership_change(stored, prepared)
                    .is_some()
                    .then_some("this transition cannot change run state or ownership")
            }
        }
    }
}

/// The runner daemon's accepted handoff, when the record carries one.
fn accepted(record: &AgentTaskRunRecord) -> Option<&AgentTaskLabHandoff> {
    record
        .lab_handoff()
        .filter(|handoff| handoff.is_valid() && handoff.state == AgentTaskLabHandoffState::Accepted)
}

/// Why `prepared` changes something only a typed transition may change.
pub(super) fn ownership_change(
    stored: &AgentTaskRunRecord,
    prepared: &AgentTaskRunRecord,
) -> Option<&'static str> {
    let lease_owner = |record: &AgentTaskRunRecord| {
        record
            .workspace_owner_lease
            .as_ref()
            .map(|lease| (lease.workspace.clone(), lease.owner_id.clone()))
    };
    if prepared.state() != stored.state() {
        Some("the run state")
    } else if prepared.lab_handoff() != stored.lab_handoff() {
        Some("the Lab handoff")
    } else if prepared.detached_handoff() != stored.detached_handoff() {
        Some("detached admission")
    } else if prepared.execution_step_process() != stored.execution_step_process()
        || prepared.execution_supervisor() != stored.execution_supervisor()
    {
        // `violation` owns which transitions may change the intents beside these.
        Some("execution custody")
    } else if prepared.workspace_identity != stored.workspace_identity
        || prepared.workspace_claim != stored.workspace_claim
        || lease_owner(prepared) != lease_owner(stored)
    {
        Some("workspace ownership")
    } else {
        None
    }
}

fn cancellation_settlement_changed(
    stored: &AgentTaskRunRecord,
    prepared: &AgentTaskRunRecord,
) -> bool {
    fn evidence(record: &AgentTaskRunRecord) -> impl PartialEq + '_ {
        let cancellation = record.cancellation();
        (
            cancellation.and_then(|c| c.provenance.as_ref()),
            cancellation.and_then(|c| c.actor.as_ref()),
            cancellation.and_then(|c| c.cancelled_at.as_deref()),
            cancellation.and_then(|c| c.reason.as_deref()),
            cancellation.and_then(|c| c.requested_at.as_deref()),
            cancellation.and_then(|c| c.note.as_deref()),
        )
    }
    evidence(stored) != evidence(prepared)
}

impl AgentTaskTransition {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Terminate { .. }
            | Self::TerminateExecutionStep { .. }
            | Self::EndDetachedHandoff { .. } => "terminate",
            Self::ProjectAggregate { .. } => "project_aggregate",
            Self::CommitRecord { .. } => "commit_record",
            Self::SettleCancellation {
                aggregate: Some(_), ..
            } => "project_aggregate",
            Self::SettleCancellation { .. } => "commit_record",
            Self::Advance { kind, .. } => kind.name(),
        }
    }

    /// Whether the commit is recorded as a durable `run.transitioned` event:
    /// transitions into a terminal state. A non-terminal advance is already
    /// recorded by the state progress event its write emits, and annotations
    /// are not transitions; neither may grow the unpruned durable log.
    pub(crate) fn records_event(&self) -> bool {
        !matches!(
            self,
            Self::Advance { .. }
                | Self::SettleCancellation {
                    record_transition: false,
                    ..
                }
        )
    }

    /// The state this transition commits.
    pub fn target_state(&self) -> RunExecutionState {
        match self {
            Self::Terminate { outcome, .. } | Self::TerminateExecutionStep { outcome, .. } => {
                *outcome
            }
            Self::EndDetachedHandoff { .. } => RunExecutionState::Failed,
            Self::ProjectAggregate { prepared, .. }
            | Self::CommitRecord { prepared }
            | Self::SettleCancellation { prepared, .. }
            | Self::Advance { prepared, .. } => prepared.state(),
        }
    }

    /// Apply to the record stored at the expected revision. Returns the record
    /// to commit and the aggregate to mirror beside it.
    pub(crate) fn apply(
        self,
        stored: AgentTaskRunRecord,
        stored_aggregate: Option<AgentTaskAggregate>,
        write: &super::SealedWrite,
    ) -> Result<(AgentTaskRunRecord, Option<AgentTaskAggregate>)> {
        let settles = !matches!(self, Self::Advance { .. });
        let was_cancelled = stored.state() == RunExecutionState::Cancelled;
        let (mut record, aggregate) = self.apply_record(stored, stored_aggregate, write)?;
        if record.state() == RunExecutionState::Cancelled && !was_cancelled {
            let cancellation = record.cancellation_mut(write);
            // Keep the first writer even if daemon job receipts are pruned.
            cancellation.actor = Some(homeboy_core::process::current_actor());
            cancellation.runner_pending = None;
        }
        if settles && super::orphaned_promotion_progress(&record) {
            super::durable_progress::close_promotion_progress(
                &mut record,
                write,
                "run settled; promotion owner is gone",
            );
        }
        Ok((record, aggregate))
    }

    fn apply_record(
        self,
        stored: AgentTaskRunRecord,
        stored_aggregate: Option<AgentTaskAggregate>,
        write: &SealedWrite,
    ) -> Result<(AgentTaskRunRecord, Option<AgentTaskAggregate>)> {
        match self {
            Self::EndDetachedHandoff { handoff, failure } => {
                let outcome = RunExecutionState::Failed;
                if !matches!(handoff.admission, super::DetachedAdmission::Failed { .. }) {
                    return Err(illegal_transition(
                        &stored,
                        outcome,
                        "terminate",
                        "expected a failed detached admission",
                    ));
                }
                if stored.detached_handoff().is_none()
                    || (stored.state().is_terminal()
                        && !(stored.state() != RunExecutionState::Cancelled
                            && stored.detached_admission()
                                == Some(&super::DetachedAdmission::Materialized)))
                {
                    return Err(illegal_transition(
                        &stored,
                        outcome,
                        "terminate",
                        "expected a live detached admission",
                    ));
                }
                let metadata = serde_json::Map::new();
                let (mut record, aggregate) = Self::Terminate { outcome, metadata }.apply_record(
                    stored,
                    stored_aggregate,
                    write,
                )?;
                record.set_detached_handoff(write, Some(handoff));
                if failure.is_some() {
                    record.controller_record_mut(write).failure = failure;
                }
                Ok((record, aggregate))
            }
            Self::Terminate { outcome, metadata } => {
                if !outcome.is_terminal() || outcome == RunExecutionState::Unknown {
                    return Err(illegal_transition(
                        &stored,
                        outcome,
                        "terminate",
                        "a termination must commit a known terminal run state",
                    ));
                }
                let mut record = stored;
                let object = record.ensure_metadata_object();
                for (key, value) in metadata {
                    if value.is_null() {
                        object.remove(&key);
                    } else {
                        object.insert(key, value);
                    }
                }
                record.updated_at = Some(now_timestamp());
                set_run_state(&mut record, outcome);
                Ok((record, stored_aggregate))
            }
            Self::TerminateExecutionStep {
                outcome,
                scheduling,
                failure,
            } => {
                let metadata = serde_json::Map::new();
                let (mut record, aggregate) = Self::Terminate { outcome, metadata }.apply_record(
                    stored,
                    stored_aggregate,
                    write,
                )?;
                let step = record.execution_step_mut(write);
                if let Some(scheduling) = scheduling {
                    step.scheduling = Some(*scheduling);
                }
                step.failure = Some(failure);
                Ok((record, aggregate))
            }
            Self::ProjectAggregate {
                prepared,
                aggregate,
            } => {
                validate_prepared_terminal_record(
                    &prepared,
                    &stored,
                    "project_aggregate",
                    "an aggregate projection",
                )?;
                let mut record = *prepared;
                record.keep_sealed_state_from(write, Some(&stored));
                Ok((record, Some(*aggregate)))
            }
            Self::CommitRecord { prepared } => {
                validate_prepared_terminal_record(
                    &prepared,
                    &stored,
                    "commit_record",
                    "a terminal record commit",
                )?;
                let mut record = *prepared;
                record.keep_sealed_state_from(write, Some(&stored));
                Ok((record, stored_aggregate))
            }
            Self::SettleCancellation {
                prepared,
                mut cancellation,
                aggregate,
                ..
            } => {
                validate_prepared_terminal_record(
                    &prepared,
                    &stored,
                    "commit_record",
                    "a cancellation settlement",
                )?;
                if prepared.state() != RunExecutionState::Cancelled {
                    return Err(illegal_transition(
                        &stored,
                        prepared.state(),
                        "commit_record",
                        "cancellation must settle as cancelled",
                    ));
                }
                if let Some(committed) = stored.cancellation() {
                    // Neither a rebased projection nor a second decision can
                    // replace the immutable receipt or the first writer.
                    cancellation.provenance =
                        committed.provenance.clone().or(cancellation.provenance);
                    cancellation.actor = committed.actor.clone();
                    cancellation.request = committed.request.clone();
                    cancellation.runner_submission = committed.runner_submission.clone();
                    cancellation.deferred_for_terminal_provider =
                        committed.deferred_for_terminal_provider.clone();
                }
                cancellation.runner_pending = None;
                let mut record = *prepared;
                record.keep_sealed_state_from(write, Some(&stored));
                record.set_cancellation(write, Some(*cancellation));
                Ok((
                    record,
                    aggregate.map(|aggregate| *aggregate).or(stored_aggregate),
                ))
            }
            Self::Advance { kind, prepared } => {
                validate_identity(&prepared, &stored, kind.name())?;
                if let Some(problem) = kind.violation(&stored, &prepared) {
                    return Err(illegal_transition(
                        &stored,
                        prepared.state(),
                        kind.name(),
                        &format!("{problem} (stored state {:?})", stored.state()),
                    ));
                }
                let mut prepared = *prepared;
                if kind == AgentTaskAdvance::BindLabHandoff
                    && stored.state() == RunExecutionState::Cancelled
                {
                    // Late acceptance supersedes synthetic expiry. The durable
                    // receipt remains canonical for any subsequent cancellation.
                    prepared.set_cancellation(write, None);
                }
                Ok((prepared, stored_aggregate))
            }
        }
    }
}

fn validate_identity(
    prepared: &AgentTaskRunRecord,
    stored: &AgentTaskRunRecord,
    what: &str,
) -> Result<()> {
    if prepared.run_id != stored.run_id || prepared.plan_id != stored.plan_id {
        return Err(Error::validation_invalid_argument(
            "transition",
            format!("{what} must keep the stored run and plan identity"),
            Some(stored.run_id.clone()),
            None,
        ));
    }
    Ok(())
}

fn validate_prepared_terminal_record(
    prepared: &AgentTaskRunRecord,
    stored: &AgentTaskRunRecord,
    name: &str,
    what: &str,
) -> Result<()> {
    if prepared.run_id != stored.run_id || prepared.plan_id != stored.plan_id {
        return Err(Error::validation_invalid_argument(
            "transition",
            format!("{what} must keep the stored run and plan identity"),
            Some(stored.run_id.clone()),
            None,
        ));
    }
    if !prepared.state().is_terminal() {
        return Err(illegal_transition(
            stored,
            prepared.state(),
            name,
            &format!("{what} must commit a terminal run state"),
        ));
    }
    Ok(())
}

/// `reason_code` carried in the details of a refused transition: the commit
/// would take the run along an edge the run state graph
/// ([`RunExecutionState::can_transition_to`]) or the named transition does
/// not allow. Nothing was written.
pub const AGENT_TASK_ILLEGAL_TRANSITION: &str = "agent_task_illegal_transition";

/// Refuse a commit that would move `stored` to `to` along an illegal edge.
pub(crate) fn illegal_transition(
    stored: &AgentTaskRunRecord,
    to: RunExecutionState,
    transition: &str,
    problem: &str,
) -> Error {
    illegal_state_transition(&stored.run_id, stored.state(), to, transition, problem)
}

pub(crate) fn illegal_state_transition(
    run_id: &str,
    from: RunExecutionState,
    to: RunExecutionState,
    transition: &str,
    problem: &str,
) -> Error {
    let mut error = Error::validation_invalid_argument(
        "transition",
        problem.to_string(),
        Some(run_id.to_string()),
        None,
    );
    let extra = json!({
        "reason_code": AGENT_TASK_ILLEGAL_TRANSITION,
        "from_state": from,
        "to_state": to,
        "transition": transition,
    });
    match error.details.as_object_mut() {
        Some(details) => {
            if let Some(extra) = extra.as_object() {
                details.extend(extra.clone());
            }
        }
        None => error.details = extra,
    }
    error
}

/// Outcome of committing a terminal record prepared from a caller-held
/// snapshot (#15718).
#[derive(Debug, Clone)]
pub(crate) enum TerminalRecordCommit {
    /// The prepared record was committed; this is the committed copy.
    Committed(AgentTaskRunRecord),
    /// Another writer terminalized the run after the caller's snapshot was
    /// read. Nothing was written; this is the stored record that won.
    Superseded(AgentTaskRunRecord),
}

/// A transition refused because the stored record moved past the caller's
/// expected revision. Nothing was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTaskTransitionConflict {
    pub run_id: String,
    pub expected_revision: u64,
    pub actual_revision: u64,
    /// The stored state the conflicting writer left behind, when decodable.
    pub actual_state: Option<RunExecutionState>,
    pub transition: &'static str,
}

#[derive(Debug)]
pub enum AgentTaskTransitionError {
    Conflict(AgentTaskTransitionConflict),
    Store(Error),
}

/// `reason_code` carried in the details of a converted conflict, so callers
/// that only see [`Error`] can still recognize it.
pub const AGENT_TASK_TRANSITION_CONFLICT: &str = "agent_task_transition_conflict";

/// Whether `error` is a converted [`AgentTaskTransitionError::Conflict`]: a
/// writer committed after the caller read the record, and nothing was written.
pub(crate) fn is_transition_conflict(error: &Error) -> bool {
    error.details["reason_code"] == serde_json::json!(AGENT_TASK_TRANSITION_CONFLICT)
}

impl From<Error> for AgentTaskTransitionError {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

impl From<AgentTaskTransitionError> for Error {
    fn from(error: AgentTaskTransitionError) -> Self {
        match error {
            AgentTaskTransitionError::Store(error) => error,
            AgentTaskTransitionError::Conflict(conflict) => {
                let mut error = Error::validation_invalid_argument(
                    "expected_revision",
                    format!(
                        "agent-task run `{}` moved from revision {} to {} (state {:?}) before its `{}` transition committed; nothing was written",
                        conflict.run_id,
                        conflict.expected_revision,
                        conflict.actual_revision,
                        conflict.actual_state,
                        conflict.transition,
                    ),
                    Some(conflict.run_id.clone()),
                    None,
                );
                let extra = json!({
                    "reason_code": AGENT_TASK_TRANSITION_CONFLICT,
                    "expected_revision": conflict.expected_revision,
                    "actual_revision": conflict.actual_revision,
                    "actual_state": conflict.actual_state,
                    "transition": conflict.transition,
                });
                match error.details.as_object_mut() {
                    Some(details) => {
                        if let Some(extra) = extra.as_object() {
                            details.extend(extra.clone());
                        }
                    }
                    None => error.details = extra,
                }
                error
            }
        }
    }
}

/// Bounded re-read attempts for transitions whose decision is re-evaluated
/// against each fresh read. Each attempt holds the config lock, so a conflict
/// means a writer outside it (another store) committed.
pub(crate) const TRANSITION_RETRY_ATTEMPTS: usize = 3;

// ---------------------------------------------------------------------------
// State writes (#15718 step 4b).
//
// `AgentTaskRunRecord::state` and `AgentTaskRunTask::state` are private
// fields. Their only writer, `write_state`, demands a `StateWriteAuthority`,
// and only this module can mint one. Every run- and task-state change in
// production code is therefore one of the typed writers below, applied to a
// record that is then committed through the lifecycle store's fenced write
// path (`transition`, `transition_when`, `mutate_record`), which validates the
// edge against the stored state. A new direct assignment anywhere else does
// not compile.
// ---------------------------------------------------------------------------

/// Proof that a state write was issued by the transition module. The private
/// field keeps it unconstructible anywhere else.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StateWriteAuthority(());

const AUTHORITY: StateWriteAuthority = StateWriteAuthority(());

/// Single authoritative setter for the lifecycle execution state.
pub(crate) fn set_run_state(record: &mut AgentTaskRunRecord, state: RunExecutionState) {
    record.write_state(state, AUTHORITY);
    let timestamp = record.updated_at.clone().unwrap_or_else(now_timestamp);
    record.lifecycle.execution.updated_at = Some(timestamp.clone());
    if state == RunExecutionState::Running && record.lifecycle.execution.started_at.is_none() {
        record.lifecycle.execution.started_at = Some(timestamp.clone());
    }
    // A terminal run has finished executing, so stamp `finished_at` for the
    // canonical terminal set (`is_terminal`), matching the legacy-record
    // migration path in `health.rs`.
    if state.is_terminal() {
        record.lifecycle.execution.finished_at = Some(timestamp.clone());
    }
    record.lifecycle.updated_at = Some(timestamp);
}

/// Start the run: `Running`, and every task still `Queued` starts with it.
pub(crate) fn start_run(record: &mut AgentTaskRunRecord) {
    set_run_state(record, RunExecutionState::Running);
    for task in &mut record.tasks {
        if task.state() == ControlPlaneState::Queued {
            task.write_state(ControlPlaneState::Running, AUTHORITY);
        }
    }
}

/// Settle the run in `run_state`, moving every task that had not finished
/// (`Queued` or `Running`) to `task_state`. Tasks that already finished keep
/// their own outcome.
pub(crate) fn settle_run(
    record: &mut AgentTaskRunRecord,
    run_state: RunExecutionState,
    task_state: ControlPlaneState,
) {
    set_run_state(record, run_state);
    for task in &mut record.tasks {
        if matches!(
            task.state(),
            ControlPlaneState::Queued | ControlPlaneState::Running
        ) {
            task.write_state(task_state, AUTHORITY);
        }
    }
}

/// Return a zero-execution run to the queue and drop its exact-step owner.
pub(crate) fn reset_for_requeue(record: &mut AgentTaskRunRecord, write: &super::SealedWrite) {
    set_run_state(record, RunExecutionState::Queued);
    record.lifecycle.execution.started_at = None;
    record.lifecycle.execution.finished_at = None;
    for task in &mut record.tasks {
        task.write_state(ControlPlaneState::Queued, AUTHORITY);
    }
    record.clear_execution_step_process(write);
    record.release_run_owner(write, super::RunOwnerRole::Runner);
}

/// Project a task's state from durable aggregate evidence (its latest event or
/// its outcome) while the run's task list is rebuilt from that aggregate.
pub(crate) fn project_task_state(task: &mut AgentTaskRunTask, state: ControlPlaneState) {
    task.write_state(state, AUTHORITY);
}
