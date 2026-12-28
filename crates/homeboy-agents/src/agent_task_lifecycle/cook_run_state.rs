//! The one Cook run state and the actions it makes legal (#18436 slices 1-2).
//!
//! Projects run-owner observations into phase and action policy.
//! Discovery, stale annotation and action eligibility project this decision;
//! provider process candidates never substitute for an execution owner.
//! [`CookRunState::of`] is the single classifier over the authoritative
//! lifecycle record, and [`legal_actions`] is the single eligibility table.
//! Status, recover, regate and the action-eligibility report read both rather
//! than classifying from raw record fields, so they cannot disagree about a
//! run (#17976, #17384, #17489, #17295). [`CookRunPhase::transition`] is the phase
//! transition table the record's writers are held to.
//!
//! The record's `RunExecutionState` is the only owner of the execution phase;
//! the fenced store refuses commits whose phase change the table forbids.
//! Evidence refinements, fences and liveness are classified on top, never
//! cached as durable verdicts.

use std::collections::BTreeSet;

use homeboy_core::cook_status::CookStatus;
use homeboy_lifecycle_contract::RunExecutionState;
use serde::{Deserialize, Serialize};

use super::run_owner::{live_run_owner_pid, OwnerLiveness, RunOwnerRole, SupervisorJobs};
use super::{AgentTaskRunRecord, StoredRunOwner};
use crate::agent_task_service::AgentTaskLiveness;

use crate::agent_task_service::CookContinuationState as Continuation;
/// Read-only continuation facts shared by settlement and recovery admission.
/// Never persisted: the continuation protocol remains the owner of these facts.
pub(crate) struct CookSettlement(pub(crate) Continuation);

impl CookSettlement {
    pub(crate) fn pending(&self) -> bool {
        self.0 == Continuation::Pending
    }
    pub(crate) fn running(&self) -> bool {
        self.0 == Continuation::Claimed
    }
    pub(crate) fn requires_explicit_rearm(&self) -> bool {
        self.0.requires_explicit_rearm()
    }
    pub(crate) fn completed(&self) -> bool {
        self.0 == Continuation::Completed
    }

    pub(crate) fn is_settled(&self, record: &AgentTaskRunRecord, driver_held: bool) -> bool {
        record.state().is_terminal()
            && !driver_held
            && !self.pending()
            && !self.running()
            && !(self.0 == Continuation::Absent
                && record.runner_id().is_some()
                && matches!(
                    record.state(),
                    RunExecutionState::Succeeded | RunExecutionState::CandidateRecoverable
                ))
    }
}

/// The settlement of Cook attempt `record`, read from the record the caller
/// already holds.
pub(crate) fn cook_settlement(
    record: &AgentTaskRunRecord,
    cook_id: &str,
) -> homeboy_core::Result<CookSettlement> {
    crate::agent_task_service::observe_continuation_state(record, cook_id).map(CookSettlement)
}

pub(crate) fn continuation_child_owner(record: &AgentTaskRunRecord) -> Option<u32> {
    let child_provider_owner_pid = record
        .running_provider_execution()
        .is_some()
        .then(|| live_run_owner_pid(record, RunOwnerRole::Provider))
        .flatten();
    // Missing typed progress does not prove the recorded owner stopped.
    let child_gate_owner_pid = record
        .promotion_progress()
        .is_none_or(|progress| progress.active)
        .then(|| live_run_owner_pid(record, RunOwnerRole::Promotion))
        .flatten();
    child_provider_owner_pid.or(child_gate_owner_pid)
}

/// How recently a gate owner must have heartbeat for its gate phase to count
/// as live (#19108). Gate heartbeats default to every five seconds; a window
/// of several minutes tolerates a slow store write without letting a stalled
/// owner hide a recoverable candidate for long.
pub const LIVE_GATE_HEARTBEAT_WINDOW_SECONDS: i64 = 180;

/// A deterministic gate phase whose owner is still running it (#19108).
///
/// A promotion latches `candidate_recoverable` before its gates start so a
/// controller that dies mid-gate leaves a recoverable candidate. While the
/// gate owner is alive and heartbeating, that latch is not the run's verdict:
/// read surfaces report it as gating and recovery refuses to start a second
/// gate run on top of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiveGateOwner {
    pub owner_pid: u32,
    /// The gate the owner last reported, when it named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// Seconds since the gate phase started, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_seconds: Option<u64>,
    /// The owner's latest gate heartbeat.
    pub heartbeat_at: String,
}

impl LiveGateOwner {
    /// `gate `cargo test` running 3.4m (owner pid 42)`
    pub fn describe(&self) -> String {
        let mut line = match self.gate.as_deref() {
            Some(gate) => format!("gate `{gate}` running"),
            None => "gates running".to_string(),
        };
        if let Some(elapsed) = self.elapsed_seconds {
            line.push_str(&format!(" {:.1}m", elapsed as f64 / 60.0));
        }
        line.push_str(&format!(" (owner pid {})", self.owner_pid));
        line
    }
}

/// The live owner of `record`'s gate phase, if any: the promoted candidate
/// still awaits its gate verdict (`verification_pending`), the durable
/// promotion progress is active in its `gate` phase, its owner process is
/// running and its latest heartbeat is within
/// [`LIVE_GATE_HEARTBEAT_WINDOW_SECONDS`]. A recorded gate verdict ends the
/// gate phase whatever its progress record last said.
pub fn live_gate_owner(record: &AgentTaskRunRecord) -> Option<LiveGateOwner> {
    live_gate_owner_at(record, chrono::Utc::now())
}

pub(crate) fn live_gate_owner_at(
    record: &AgentTaskRunRecord,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<LiveGateOwner> {
    let progress = record.promotion_progress()?;
    if !progress.active || progress.phase != "gate" {
        return None;
    }
    if !record
        .cook_delivery()
        .delivery()
        .is_some_and(|delivery| !delivery.published() && delivery.awaits_verification())
    {
        return None;
    }
    let owner_pid = live_run_owner_pid(record, RunOwnerRole::Promotion)?;
    let heartbeat_at = progress.updated_at.clone()?;
    let heartbeat = chrono::DateTime::parse_from_rfc3339(&heartbeat_at).ok()?;
    if (now - heartbeat.with_timezone(&chrono::Utc)).num_seconds()
        > LIVE_GATE_HEARTBEAT_WINDOW_SECONDS
    {
        return None;
    }
    let elapsed_seconds = progress
        .started_at
        .as_deref()
        .and_then(|started| chrono::DateTime::parse_from_rfc3339(started).ok())
        .map(|started| {
            (now - started.with_timezone(&chrono::Utc))
                .num_seconds()
                .max(0) as u64
        });
    Some(LiveGateOwner {
        owner_pid,
        gate: progress
            .gate
            .as_deref()
            .map(str::trim)
            .filter(|gate| !gate.is_empty())
            .map(str::to_string),
        elapsed_seconds,
        heartbeat_at,
    })
}

/// A live driver re-verifying a gate-passed candidate on a moved publication
/// target (#20562). Its publication is in progress, not unattempted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicationReverification {
    pub owner_pid: u32,
    /// The moved target tip the candidate is re-verified against.
    pub target_sha: String,
    /// The Lab runner its gates are placed on, when placed on one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lab_runner: Option<String>,
    /// Its gate is waiting for runner capacity.
    pub queued: bool,
    /// Seconds since the re-verification started, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_seconds: Option<u64>,
}

impl PublicationReverification {
    /// `reverifying gates on lab-1 against 693009d07d01 (queued 12 min)`
    pub fn describe(&self) -> String {
        let mut line = format!(
            "reverifying gates on {} against {}",
            self.lab_runner.as_deref().unwrap_or("the controller"),
            homeboy_engine_primitives::text::short_sha(&self.target_sha)
        );
        if let Some(elapsed) = self.elapsed_seconds {
            line.push_str(&format!(
                " ({} {} min)",
                if self.queued { "queued" } else { "running" },
                elapsed / 60
            ));
        }
        line
    }
}

/// The live publication re-verification of `record`: its promotion progress
/// is active and names one, and its promotion owner process still runs.
pub(crate) fn publication_reverification_at(
    record: &AgentTaskRunRecord,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<PublicationReverification> {
    let progress = record.active_promotion_progress()?;
    let reverification = progress.publication_reverification.as_ref()?;
    let owner_pid = live_run_owner_pid(record, RunOwnerRole::Promotion)?;
    Some(PublicationReverification {
        owner_pid,
        target_sha: reverification.target_sha.clone(),
        lab_runner: reverification.lab_runner.clone(),
        queued: progress.admission_wait.is_some(),
        elapsed_seconds: chrono::DateTime::parse_from_rfc3339(&reverification.started_at)
            .ok()
            .map(|started| {
                (now - started.with_timezone(&chrono::Utc))
                    .num_seconds()
                    .max(0) as u64
            }),
    })
}

pub(crate) fn reads_stale(record: &AgentTaskRunRecord) -> bool {
    if record.runner_job_id().is_some() && record.has_fresh_update() {
        return false;
    }
    classify_liveness(record, chrono::Utc::now(), &SupervisorJobs::default()).is_reconcilable()
}

pub(crate) fn classify_liveness(
    record: &AgentTaskRunRecord,
    now: chrono::DateTime<chrono::Utc>,
    live: &SupervisorJobs,
) -> AgentTaskLiveness {
    let runner = record
        .run_owner(RunOwnerRole::Runner)
        .map(StoredRunOwner::liveness);
    if runner == Some(OwnerLiveness::Live)
        || crate::agent_task_service::live_cook_continuation(record).is_some()
        || record.has_live_execution_step_owner()
        || live.has_live_supervisor(record)
    {
        return AgentTaskLiveness::Active;
    }
    // A controller job whose daemon generation is gone advances nothing, so
    // no custody marker or fresh heartbeat it left behind keeps the run live.
    if live.orphaned_controller_job(record).is_some() {
        return AgentTaskLiveness::Stale;
    }
    if crate::agent_task_lifecycle::detached_cook_admission_is_live(record, now) {
        return AgentTaskLiveness::Active;
    }
    if durable_queued_retry_is_live(record) {
        return AgentTaskLiveness::Active;
    }
    if record.has_fresh_controller_pre_provider_heartbeat() {
        return AgentTaskLiveness::Active;
    }
    if crate::agent_task_lifecycle::has_expired_pending_runner_submission_intent(record, now) {
        return AgentTaskLiveness::Unreconciled;
    }
    if record.state() != homeboy_lifecycle_contract::RunExecutionState::Running {
        return if record.has_planned_runner_execution() && record.has_fresh_update() {
            AgentTaskLiveness::Active
        } else {
            AgentTaskLiveness::Stale
        };
    }

    if record.has_planned_runner_execution() && record.has_fresh_update() {
        return AgentTaskLiveness::Active;
    }

    // A live runner already returned above.
    match runner {
        Some(OwnerLiveness::Unverifiable) => return AgentTaskLiveness::Unreconciled,
        Some(_) => return AgentTaskLiveness::Stale,
        None => {}
    }

    if record.runner_disconnected() {
        return AgentTaskLiveness::Stale;
    }

    let stale_by_age = record
        .updated_at
        .as_deref()
        .and_then(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).ok())
        .is_some_and(|updated| {
            now.signed_duration_since(updated).num_minutes()
                >= homeboy_core::observation::RUNNING_HEARTBEAT_STALE_MINUTES
        });

    let has_owner_signal = record.owner_pid().is_some() || record.runner_job_id().is_some();

    match (stale_by_age, has_owner_signal) {
        (true, true) => AgentTaskLiveness::Suspect,
        (true, false) => AgentTaskLiveness::Stale,
        (false, true) => AgentTaskLiveness::Active,
        (false, false) => AgentTaskLiveness::Stale,
    }
}

fn durable_queued_retry_is_live(record: &AgentTaskRunRecord) -> bool {
    record.state() == homeboy_lifecycle_contract::RunExecutionState::Queued
        && record.retry_of().is_some()
}

/// The step label of a run whose execution waits on admission.
pub(crate) const ADMISSION_PHASE: &str = "admission";

/// Where one Cook run is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CookRunPhase {
    /// Admitted; no execution owner has started it.
    Queued,
    /// An execution owner (local, runner or transport proxy) carries it.
    Running,
    /// The attempt's execution ended, and a live continuation owner is driving
    /// its remaining phases (harvest, gates, promotion, finalization).
    Continuing,
    /// Execution ended and an unpublished candidate is retained.
    CandidateRecoverable,
    Succeeded,
    PartialFailure,
    Failed,
    Cancelled,
    /// A state written by a newer binary; it carries no verdict.
    Unknown,
}

/// A fact reported to the run's lifecycle. Each moves the phase through
/// [`CookRunPhase::transition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CookRunEvent {
    LabHandoffAccepted,
    LabHandoffExpired,
    LabHandoffRejected,
    DeliveryRecorded {
        phase: CookRunPhase,
    },
    /// An execution owner started (or a recovery re-admitted) the run.
    Started,
    /// Execution ended holding a candidate that has not been published.
    CandidateRetained,
    /// A continuation owner claimed the remaining phases.
    ContinuationClaimed,
    /// The continuation owner released (completed, failed or died).
    ContinuationReleased,
    /// The candidate was verified or published.
    Succeeded,
    /// Execution ended with part of the work refused or incomplete.
    PartiallyFailed,
    Failed,
    Cancelled,
    /// Return a stopped or unclaimed attempt to admission.
    Requeued,
    /// Later durable aggregate, harvest, regate or promotion evidence settles
    /// an outcome. Unlike a new execution, this can replace a prior verdict.
    OutcomeRecorded {
        phase: CookRunPhase,
    },
    /// Refresh fence, status and ownership facts without moving phase.
    FactsUpdated,
}

impl CookRunPhase {
    pub const ALL: [CookRunPhase; 9] = [
        Self::Queued,
        Self::Running,
        Self::Continuing,
        Self::CandidateRecoverable,
        Self::Succeeded,
        Self::PartialFailure,
        Self::Failed,
        Self::Cancelled,
        Self::Unknown,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Continuing => "continuing",
            Self::CandidateRecoverable => "candidate_recoverable",
            Self::Succeeded => "succeeded",
            Self::PartialFailure => "partial_failure",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    /// Whether an owner is still carrying the run.
    pub fn is_in_flight(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Continuing)
    }

    pub(crate) fn of_execution(state: RunExecutionState) -> Self {
        match state {
            RunExecutionState::Queued => Self::Queued,
            RunExecutionState::Running => Self::Running,
            RunExecutionState::CandidateRecoverable => Self::CandidateRecoverable,
            RunExecutionState::Succeeded => Self::Succeeded,
            RunExecutionState::PartialFailure => Self::PartialFailure,
            RunExecutionState::Failed => Self::Failed,
            RunExecutionState::Cancelled => Self::Cancelled,
            RunExecutionState::Unknown => Self::Unknown,
        }
    }

    /// The phase `event` moves this phase to, or `None` when the transition is
    /// illegal. Transitions are idempotent: replaying the event that produced
    /// a phase leaves it unchanged, so a retried write converges.
    pub fn transition(self, event: CookRunEvent) -> Option<Self> {
        use CookRunEvent as E;
        use CookRunPhase as P;
        // Replays of the event that produced the current phase.
        let replay = matches!(
            (self, event),
            (P::Running, E::Started)
                | (P::CandidateRecoverable, E::CandidateRetained)
                | (P::Continuing, E::ContinuationClaimed)
                | (P::Succeeded, E::Succeeded)
                | (P::PartialFailure, E::PartiallyFailed)
                | (P::Failed, E::Failed)
                | (P::Cancelled, E::Cancelled)
        );
        if replay {
            return Some(self);
        }
        match (self, event) {
            (_, E::LabHandoffAccepted) => self.transition(E::OutcomeRecorded { phase: P::Running }),
            (_, E::LabHandoffExpired) => self.transition(E::Cancelled),
            (_, E::LabHandoffRejected) => self.transition(E::Failed),
            (_, E::DeliveryRecorded { phase }) => self.transition(E::OutcomeRecorded { phase }),
            (_, E::FactsUpdated) => Some(self),
            (P::Unknown, E::Requeued) => None,
            (_, E::Requeued) => Some(P::Queued),
            (from, E::OutcomeRecorded { phase }) => {
                let execution = |phase| match phase {
                    P::Queued => RunExecutionState::Queued,
                    P::Running => RunExecutionState::Running,
                    P::Continuing | P::CandidateRecoverable => {
                        RunExecutionState::CandidateRecoverable
                    }
                    P::Succeeded => RunExecutionState::Succeeded,
                    P::PartialFailure => RunExecutionState::PartialFailure,
                    P::Failed => RunExecutionState::Failed,
                    P::Cancelled => RunExecutionState::Cancelled,
                    P::Unknown => RunExecutionState::Unknown,
                };
                (phase != P::Continuing && execution(from).can_transition_to(execution(phase)))
                    .then_some(phase)
            }
            // A newer binary's state carries no verdict to transition from.
            (P::Unknown, _) => None,
            // A cancelled attempt's Cook may still hand its remaining phases
            // (successor admission, finalization) to a continuation owner;
            // the attempt's own cancellation outcome is otherwise final.
            (P::Cancelled, E::ContinuationClaimed) => Some(P::Continuing),
            (P::Cancelled, E::ContinuationReleased) => Some(P::Cancelled),
            // Cancellation is final, and any live phase can be cancelled.
            (P::Cancelled, _) => None,
            (_, E::Cancelled) => Some(P::Cancelled),
            (P::Queued, E::Started) => Some(P::Running),
            (P::Queued | P::Running, E::Failed) => Some(P::Failed),
            (P::Running, E::CandidateRetained) => Some(P::CandidateRecoverable),
            (P::Running, E::Succeeded) => Some(P::Succeeded),
            (P::Running, E::PartiallyFailed) => Some(P::PartialFailure),
            // Recovery re-admits a stopped attempt's execution.
            (P::CandidateRecoverable | P::PartialFailure | P::Failed, E::Started) => {
                Some(P::Running)
            }
            // Only a terminal attempt hands its remaining phases to a
            // continuation owner; the owner reports the outcome it reached.
            (
                P::CandidateRecoverable | P::Succeeded | P::PartialFailure | P::Failed,
                E::ContinuationClaimed,
            ) => Some(P::Continuing),
            // Releasing an already-released continuation changes nothing.
            (
                P::CandidateRecoverable | P::Succeeded | P::PartialFailure | P::Failed,
                E::ContinuationReleased,
            ) => Some(self),
            (P::Continuing, E::ContinuationReleased | E::CandidateRetained) => {
                Some(P::CandidateRecoverable)
            }
            (P::Continuing, E::Succeeded) => Some(P::Succeeded),
            (P::Continuing, E::PartiallyFailed) => Some(P::PartialFailure),
            (P::Continuing, E::Failed) => Some(P::Failed),
            // Regate and replacement proof settle a retained candidate.
            (P::CandidateRecoverable, E::Succeeded) => Some(P::Succeeded),
            (P::CandidateRecoverable, E::Failed) => Some(P::Failed),
            (P::CandidateRecoverable, E::PartiallyFailed) => Some(P::PartialFailure),
            _ => None,
        }
    }
}

/// The status label a [`CookRunState`] reports: a Cook status when the run's
/// evidence settles one, otherwise the bare phase. Serialized as the label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum CookRunStatus {
    Cook(CookStatus),
    Phase(CookRunPhase),
}

impl CookRunStatus {
    /// The status of a run whose phase is the only evidence. Phases that share
    /// a Cook status label report that status.
    fn of_phase(phase: CookRunPhase) -> Self {
        match phase {
            CookRunPhase::Queued => Self::Cook(CookStatus::Queued),
            CookRunPhase::Continuing => Self::Cook(CookStatus::InFlight),
            CookRunPhase::CandidateRecoverable => Self::Cook(CookStatus::CandidateRecoverable),
            CookRunPhase::Failed => Self::Cook(CookStatus::Failed),
            CookRunPhase::Cancelled => Self::Cook(CookStatus::Cancelled),
            phase => Self::Phase(phase),
        }
    }

    /// The Cook status this label reports, when it is one.
    pub fn cook_status(self) -> Option<CookStatus> {
        match self {
            Self::Cook(status) => Some(status),
            Self::Phase(_) => None,
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Cook(status) => status.as_str(),
            Self::Phase(phase) => phase.as_str(),
        }
    }
}

impl std::fmt::Display for CookRunStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a Cook declared before it ran (#20062). Its recipe owns these facts;
/// [`crate::agent_task_service::cook_declaration_in_store`] is the one reader,
/// and an attempt carries the answer from its registration onward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookDeclaration {
    /// Deterministic gates the Cook declared for its candidate.
    pub gates: usize,
    /// The Cook asked Homeboy to publish its candidate as a pull request.
    pub publication_requested: bool,
    /// Automatically land each successfully published attempt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ship: bool,
}

/// Why a run whose execution reads `succeeded` has not succeeded as a Cook
/// (#20062): its declared gates did not all run and pass, or the publication
/// it requested was never attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UnsettledSuccess {
    /// The executing side ran the candidate with an empty gate set although
    /// the Cook declared gates: the gate declaration was lost in transit.
    GateDeclarationLost { declared: usize },
    /// Declared gates have no complete passing evidence for the candidate.
    GateEvidenceMissing { declared: usize, passed: usize },
    /// The candidate passed its gates, but the requested publication was
    /// never attempted.
    PublicationNotAttempted,
}

impl UnsettledSuccess {
    /// The diagnostic class `diagnose` reports as the root cause.
    pub fn class(self) -> &'static str {
        match self {
            Self::GateDeclarationLost { .. } => "agent_task.gate_declaration_lost",
            Self::GateEvidenceMissing { .. } => "agent_task.gate_evidence_missing",
            Self::PublicationNotAttempted => "agent_task.publication_not_attempted",
        }
    }

    pub fn describe(self) -> String {
        let gates = |count: usize| match count {
            1 => "1 gate".to_string(),
            count => format!("{count} gates"),
        };
        match self {
            Self::GateDeclarationLost { declared } => format!(
                "gate declaration lost: the Cook declared {} but the executing side received none, so no gate ran; candidate not verified or published",
                gates(declared)
            ),
            Self::GateEvidenceMissing { declared, passed } => format!(
                "missing gate evidence: the Cook declared {} but {passed} passing gate result(s) were recorded for the candidate; candidate not verified or published",
                gates(declared)
            ),
            Self::PublicationNotAttempted => {
                "candidate verified, but the requested publication was never attempted".to_string()
            }
        }
    }
}

/// The gate verdicts that count as passing evidence for a candidate.
fn gate_passed(state: crate::agent_task_gate::AgentTaskGateStatus) -> bool {
    use crate::agent_task_gate::AgentTaskGateStatus as G;
    state == G::Succeeded
}

/// The candidate carries gate evidence: at least one recorded gate, and every
/// recorded gate passed.
fn candidate_gates_passed(delivery: Option<&crate::agent_task_service::CookDelivery>) -> bool {
    delivery.is_some_and(|delivery| {
        !delivery.gates.is_empty() && delivery.gates.iter().all(|gate| gate_passed(gate.state))
    })
}

/// Why `record`'s settled `succeeded` execution is not a Cook success, or
/// `None` when it is one (#20062). A published or no-change delivery, a run
/// with no candidate, and a Cook whose declaration is unreadable all keep
/// their execution verdict.
fn unsettled_success(record: &AgentTaskRunRecord) -> Option<UnsettledSuccess> {
    let delivery = record.cook_delivery().delivery();
    if delivery
        .as_ref()
        .is_some_and(|delivery| delivery.published() || delivery.is_no_change())
    {
        return None;
    }
    let has_candidate = record.candidate().is_some()
        || delivery
            .as_ref()
            .and_then(|delivery| delivery.candidate.as_ref())
            .is_some_and(|candidate| candidate.candidate.is_some());
    if !has_candidate {
        return None;
    }
    // A writer that settled the Cook's outcome already decided its
    // publication; a settled no-change outcome has nothing to gate either.
    let outcome = record
        .cook_delivery()
        .outcome()
        .cloned()
        .and_then(|outcome| outcome.status)
        .filter(|status| !status.is_in_flight());
    if matches!(
        outcome,
        Some(
            CookStatus::IntentionalNoChange
                | CookStatus::NoCandidate
                | CookStatus::Superseded
                | CookStatus::Gate(homeboy_lifecycle_contract::GateVerdict::NoChanges)
        )
    ) {
        return None;
    }
    let declaration = record.cook_declaration()?;
    if declaration.gates > 0 && !candidate_gates_passed(delivery.as_ref()) {
        if crate::agent_task_service::recorded_gate_contract_is_empty(record.cook_delivery()) {
            return Some(UnsettledSuccess::GateDeclarationLost {
                declared: declaration.gates,
            });
        }
        let passed = delivery
            .as_ref()
            .map(|delivery| {
                delivery
                    .gates
                    .iter()
                    .filter(|gate| gate_passed(gate.state))
                    .count()
            })
            .unwrap_or_default();
        return Some(UnsettledSuccess::GateEvidenceMissing {
            declared: declaration.gates,
            passed,
        });
    }
    let publication_attempted = delivery
        .as_ref()
        .is_some_and(|delivery| delivery.blocker.is_some() || delivery.has_publication_receipt());
    (declaration.publication_requested && !publication_attempted && outcome.is_none())
        .then_some(UnsettledSuccess::PublicationNotAttempted)
}

/// Publication still owned by the Cook driver, before a receipt or refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LivePublication {
    Queued,
    InProgress,
}

impl LivePublication {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::InProgress => "in_progress",
        }
    }

    pub(crate) fn describe(self) -> &'static str {
        match self {
            Self::Queued => "publication queued",
            Self::InProgress => "publication in progress",
        }
    }

    fn observe(
        record: &AgentTaskRunRecord,
        store: Option<&super::AgentTaskLifecycleStore>,
    ) -> Option<Self> {
        if !matches!(
            record.state(),
            RunExecutionState::Succeeded | RunExecutionState::CandidateRecoverable
        ) {
            return None;
        }
        let declaration = record.cook_declaration()?;
        if !declaration.publication_requested {
            return None;
        }
        let delivery = record.cook_delivery().delivery()?;
        if delivery.promotion()
            != Some(crate::agent_task_promotion::AgentTaskPromotionStatus::Applied)
            || delivery.blocker.is_some()
            || delivery.has_publication_receipt()
            || (declaration.gates > 0 && !candidate_gates_passed(Some(&delivery)))
            || record
                .cook_delivery()
                .outcome()
                .cloned()
                .and_then(|outcome| outcome.status)
                .is_some_and(|status| !status.is_in_flight())
        {
            return None;
        }
        let cook_id = record.cook_id()?;
        let ambient;
        let store = match store {
            Some(store) => store,
            None => {
                ambient = super::AgentTaskLifecycleStore::from_environment().ok()?;
                &ambient
            }
        };
        let index = super::cook_index_in_store(store, cook_id).ok()?;
        if index.latest_run_id != record.run_id
            || !crate::agent_task_service::CookRecipeStore::for_lifecycle_store(store)
                .foreign_cook_driver(cook_id)
                .is_ok_and(|holder| holder.is_some())
        {
            return None;
        }
        let finalizing = record.cook_progress_phase() == Some("finalization")
            || record
                .active_promotion_progress()
                .is_some_and(|progress| progress.phase == "finalization");
        Some(if finalizing {
            Self::InProgress
        } else {
            Self::Queued
        })
    }
}

/// The one classification of a Cook run, read by every surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CookRunState {
    #[serde(skip)]
    pub(crate) liveness: AgentTaskLiveness,
    pub phase: CookRunPhase,
    /// The record's execution ended. A [`CookRunPhase::Continuing`] run is
    /// terminal but still in flight: its continuation owner carries it.
    pub terminal: bool,
    /// A fresh successor attempt may replace this one.
    pub retryable: bool,
    /// An unpublished candidate is retained for recovery.
    pub recoverable: bool,
    /// The Cook mission was fenced. The fence lives on the Cook index, so
    /// [`CookRunState::of`] never sets it; a store-aware caller applies
    /// [`super::cook_cancellation_fence`] through [`CookRunState::with_cook_index_fence`].
    pub fenced: bool,
    /// The recorded controller process is still alive, even after execution
    /// ended, so the run can still be cancelled. A live gate owner counts.
    pub live_owner: bool,
    /// A live process holds the run's continuation claim.
    #[serde(skip)]
    pub(crate) live_continuation: bool,
    /// A gate phase still owned by a live, heartbeating process (#19108).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_gate: Option<LiveGateOwner>,
    /// A live driver re-verifying the candidate on a moved target (#20562).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reverifying: Option<PublicationReverification>,
    /// The current verified candidate is still being delivered by its driver.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_publication: Option<LivePublication>,
    /// The record's execution reads `succeeded`, but the Cook has not
    /// succeeded: the run is classified recoverable and this names why
    /// (#20062).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsettled_success: Option<UnsettledSuccess>,
    /// The live owner has only waited for admission past the takeover
    /// threshold, so it does not hold the run against `recover` (#20094).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_owner: Option<super::AdmissionWaitingOwner>,
    /// The daemon generation running this run's controller job is gone, so
    /// nothing advances the run and `recover` takes it over. Only a caller
    /// that supplies daemon evidence ([`CookRunState::of_in_store`]) sees it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orphaned_owner: Option<homeboy_core::daemon::OrphanedDaemonJob>,
    /// The Cook status label this state reports. A label that reads as in
    /// flight never survives on a terminal record: the record's execution
    /// state outranks a stale label from an earlier exit.
    pub status: CookRunStatus,
}

impl CookRunState {
    pub(crate) fn accepted_lab_handoff(record: &AgentTaskRunRecord) -> bool {
        record.lab_handoff().is_some_and(|handoff| {
            handoff.is_valid() && handoff.state == super::AgentTaskLabHandoffState::Accepted
        })
    }

    /// Classify `record`. This is the only place a Cook run's phase,
    /// terminality and recoverability are decided. Daemon supervisor evidence
    /// is unavailable unless the caller supplies it to `of_at`.
    pub fn of(record: &AgentTaskRunRecord) -> Self {
        Self::of_at(record, chrono::Utc::now(), &SupervisorJobs::default())
    }

    /// Classify `record` against the daemon serving `store`, so a run whose
    /// controller job lost its daemon reads as orphaned instead of in flight.
    pub fn of_in_store(
        record: &AgentTaskRunRecord,
        store: &super::AgentTaskLifecycleStore,
    ) -> Self {
        Self::classify(
            record,
            chrono::Utc::now(),
            &SupervisorJobs::read_in_store(store),
            Some(store),
        )
    }

    pub(crate) fn of_at(
        record: &AgentTaskRunRecord,
        now: chrono::DateTime<chrono::Utc>,
        jobs: &SupervisorJobs,
    ) -> Self {
        Self::classify(record, now, jobs, None)
    }

    fn classify(
        record: &AgentTaskRunRecord,
        now: chrono::DateTime<chrono::Utc>,
        jobs: &SupervisorJobs,
        store: Option<&super::AgentTaskLifecycleStore>,
    ) -> Self {
        let execution_phase = CookRunPhase::of_execution(record.state());
        // Delivery, fences and live owners refine the execution phase; they
        // are observations, not durable phase-transition facts.
        let liveness = classify_liveness(record, now, jobs);
        let terminal = !matches!(
            execution_phase,
            CookRunPhase::Queued | CookRunPhase::Running
        );
        // Pending work is not an owner. A settled execution keeps its
        // recovery path until a live continuation actually claims it.
        let live_continuation = crate::agent_task_service::live_cook_continuation(record).is_some();
        // A `succeeded` execution whose controller has exited is the Cook's
        // verdict only when its declared gates passed and its requested
        // publication happened (#20062). While the controller lives, its
        // gates and publication are still ahead of it (#20030).
        // A live driver re-verifying the candidate on a moved target is
        // still publishing it (#20562).
        let reverifying = publication_reverification_at(record, now);
        let live_publication = if reverifying.is_some() {
            Some(LivePublication::InProgress)
        } else {
            LivePublication::observe(record, store)
        };
        let unsettled_success = (execution_phase == CookRunPhase::Succeeded
            && !live_continuation
            && live_publication.is_none()
            && !record.owner_process_is_running())
        .then(|| unsettled_success(record))
        .flatten();
        let phase = if terminal && (live_continuation || live_publication.is_some()) {
            CookRunPhase::Continuing
        } else if unsettled_success.is_some()
            || (execution_phase == CookRunPhase::Succeeded
                && record.cook_continuation_work().is_some_and(|work| {
                    matches!(work.stage, super::CookContinuationStage::Pending { .. })
                        || work.claim_abandoned()
                }))
        {
            CookRunPhase::CandidateRecoverable
        } else {
            execution_phase
        };
        let status = match phase {
            CookRunPhase::Queued | CookRunPhase::Running | CookRunPhase::Continuing => {
                CookRunStatus::of_phase(phase)
            }
            _ if unsettled_success.is_some() => CookRunStatus::of_phase(phase),
            _ => settled_status(record, phase),
        };
        let live_gate = live_gate_owner_at(record, now);
        let waiting_owner = super::admission_waiting_owner_at(record, now);
        Self {
            liveness,
            phase,
            terminal,
            retryable: matches!(
                phase,
                CookRunPhase::Failed | CookRunPhase::Cancelled | CookRunPhase::PartialFailure
            ),
            recoverable: phase == CookRunPhase::CandidateRecoverable,
            fenced: false,
            live_owner: live_continuation
                || record.owner_process_is_running()
                || live_gate.is_some()
                || live_publication.is_some(),
            live_continuation,
            live_gate,
            reverifying,
            live_publication,
            unsettled_success,
            waiting_owner,
            orphaned_owner: jobs.orphaned_controller_job(record),
            status,
        }
    }

    /// The state of an ownerless attempt whose settled status label is `label`.
    #[cfg(test)]
    pub(crate) fn settled_as_for_test(label: &str) -> Self {
        let mut record: AgentTaskRunRecord = serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-run/v1", "run_id": "run", "plan_id": "plan",
            "state": "failed", "submitted_at": "2026-01-01T00:00:00Z", "plan_path": "/plan",
        }))
        .expect("record");
        let status = CookStatus::from_status(label);
        if status == Some(CookStatus::CandidateRecoverable) {
            record.set_state_for_test(RunExecutionState::CandidateRecoverable);
        } else if label == "succeeded" {
            record.set_state_for_test(RunExecutionState::Succeeded);
        }
        let mut state = Self::of(&record);
        if let Some(status) = status {
            state.status = CookRunStatus::Cook(status);
        }
        state
    }

    /// The attempt's execution verdict is not yet the Cook's outcome.
    pub fn is_provisional(&self) -> bool {
        self.phase.is_in_flight() || self.live_gate.is_some()
    }

    /// The live process other than this one that still carries `record`'s
    /// work: its continuation claim, the owner of its active promotion (gate)
    /// progress, or the runner of its in-flight execution. A controller
    /// leaving on its own error must not report such a run as stopped; that
    /// owner decides the outcome (#20241).
    pub(crate) fn carried_by_another_process(record: &AgentTaskRunRecord) -> Option<u32> {
        let promoting = record
            .promotion_progress()
            .is_none_or(|progress| progress.active);
        [
            crate::agent_task_service::live_cook_continuation(record)
                .and_then(super::CookContinuationWork::owner_pid),
            promoting
                .then(|| live_run_owner_pid(record, RunOwnerRole::Promotion))
                .flatten(),
            Self::of(record)
                .is_provisional()
                .then(|| live_run_owner_pid(record, RunOwnerRole::Runner))
                .flatten(),
        ]
        .into_iter()
        .flatten()
        .find(|pid| *pid != std::process::id())
    }

    /// Only owned, in-flight work overrides settled candidate arbitration.
    pub(crate) fn is_live_attempt_in_store(
        store: &super::AgentTaskLifecycleStore,
        record: &AgentTaskRunRecord,
    ) -> bool {
        let state = Self::of(record);
        if crate::agent_task_service::recovery_step_owner(record).is_some_and(|owner| {
            owner.ledger_liveness(store.job_ledger().as_ref()) == OwnerLiveness::Live
        }) {
            return true;
        }
        state.is_provisional()
            && (state.live_owner
                || record.has_live_execution_step_owner()
                || (Self::accepted_lab_handoff(record) && record.has_fresh_update())
                || record
                    .daemon_run_owner(RunOwnerRole::LabAdmission)
                    .is_some_and(|owner| {
                        owner.scope.as_deref() == record.runner_id()
                            && owner.lease_expires_at_ms.is_some_and(|expires| {
                                i64::try_from(expires).is_ok_and(|expires| {
                                    expires > chrono::Utc::now().timestamp_millis()
                                })
                            })
                    })
                || crate::agent_task_service::cook_driver_owns_unspawned_attempt(store, record))
    }

    /// Apply an event, refusing an illegal edge.
    pub fn apply(&self, event: CookRunEvent) -> Result<Self, CookRunTransitionError> {
        let phase =
            self.phase
                .transition(event)
                .ok_or(CookRunTransitionError::IllegalTransition {
                    from: self.phase,
                    event,
                })?;
        let mut next = self.clone();
        next.phase = phase;
        next.terminal = !matches!(phase, CookRunPhase::Queued | CookRunPhase::Running);
        next.retryable = matches!(
            phase,
            CookRunPhase::Failed | CookRunPhase::Cancelled | CookRunPhase::PartialFailure
        );
        next.recoverable = phase == CookRunPhase::CandidateRecoverable;
        next.unsettled_success = None;
        next.status = CookRunStatus::of_phase(phase);
        Ok(next)
    }

    /// The same state seen through the Cook index's mission fence. The fence
    /// stops future attempts; a candidate that already exists stays
    /// recoverable.
    pub fn with_cook_index_fence(mut self, fenced: bool) -> Self {
        self.fenced |= fenced;
        self
    }

    /// The mission fence ended this run: nothing continues it and it left no
    /// candidate to recover.
    pub(crate) fn cancelled_by_fence(&self) -> bool {
        self.fenced
            && !self.live_continuation
            && !self.allows(homeboy_control_plane_contract::ControlPlaneAction::Recover)
    }

    /// The phase `record`'s public run resource reports, or `None` when it
    /// reads as stale. A Cook reports its own phase: `recover` acts on a Cook
    /// whose owner is gone, and a step owner does not replace its outcome
    /// (#19398). Any other run is only as live as its owner.
    pub(crate) fn resource_phase(&self, record: &AgentTaskRunRecord) -> Option<CookRunPhase> {
        if record.cook_id().is_some() {
            return Some(self.phase);
        }
        if record.has_live_execution_step_owner()
            || (self.phase == CookRunPhase::CandidateRecoverable && self.live_owner)
        {
            return Some(CookRunPhase::Running);
        }
        (!record.is_stale_running()).then_some(self.phase)
    }

    /// The step `record` is at, as its public run resource names it.
    pub(crate) fn step_label<'r>(&self, record: &'r AgentTaskRunRecord) -> Option<&'r str> {
        let runner = record.runner_phase();
        // Terminal durable failures outrank stale staging/progress and owner hints.
        match record.state() {
            RunExecutionState::Failed | RunExecutionState::PartialFailure => {
                let unstarted = runner.failure().is_object() && !record.has_cook_agent_progress();
                return Some(if unstarted {
                    "pre_execution_failure"
                } else {
                    "failed"
                });
            }
            RunExecutionState::CandidateRecoverable
                if self.recoverable && runner.transport_follow_up_failure.is_some() =>
            {
                return Some("candidate_recoverable");
            }
            _ => {}
        }
        if record.is_controller_pre_provider_phase() && record.is_materializing_source() {
            return Some("source_materialization");
        }
        // A queued execution step, or one parked in `pending_resource_admission`,
        // is waiting on admission, not running gates (#18638).
        let live_step = record.has_live_execution_step_owner();
        let parked = !self.terminal
            && record.execution_scheduling().is_some_and(|scheduling| {
                homeboy_core::pending_admission::PendingAdmission::is_pending(
                    scheduling.admission_wait(),
                )
            });
        if parked || (live_step && record.state() == RunExecutionState::Queued) {
            return Some(ADMISSION_PHASE);
        }
        if live_step {
            return Some("promotion_gates");
        }
        if record.state() == RunExecutionState::Running
            && record.running_provider_execution().is_some()
        {
            return Some("provider_execution");
        }
        if let Some(progress) = record
            .promotion_progress()
            .filter(|_| record.owner_process_is_running())
        {
            return Some(&progress.phase);
        }
        let named = |value: &&str| !value.trim().is_empty();
        record
            .cook_progress_phase()
            .filter(named)
            .or_else(|| {
                let adoption = record.candidate_adoption()?;
                Some(adoption.phase.as_str()).filter(|phase| !phase.is_empty())
            })
            .or_else(|| runner.phase.as_deref().filter(named))
    }

    pub fn allows_regate(&self) -> bool {
        self.phase != CookRunPhase::Running
            && self.allows(homeboy_control_plane_contract::ControlPlaneAction::Recover)
    }

    pub fn allows(&self, action: homeboy_control_plane_contract::ControlPlaneAction) -> bool {
        legal_actions(self).contains(&action)
    }

    /// Why a run in this state has no pull request (#18817). Read surfaces
    /// project this instead of re-deriving it from delivery facts. `None`
    /// while an owner may still publish.
    pub fn no_pull_request_reason(&self) -> Option<String> {
        // A finished provider attempt whose controller is still alive has not
        // run its gates yet; it is neither verified nor declined publication.
        if !self.terminal || (self.phase == CookRunPhase::Succeeded && self.live_owner) {
            return None;
        }
        if let Some(unsettled) = self.unsettled_success {
            return Some(unsettled.describe());
        }
        if self.status == CookRunStatus::Cook(CookStatus::Superseded) {
            return Some("task resolved outside Homeboy; nothing left to publish".to_string());
        }
        Some(
            match self.phase {
                CookRunPhase::Continuing => "continuation owner is still delivering the candidate",
                CookRunPhase::CandidateRecoverable if self.fenced => {
                    "mission cancelled; candidate preserved, publication not attempted"
                }
                CookRunPhase::CandidateRecoverable => "publication not attempted",
                CookRunPhase::Succeeded => "execution succeeded; no publication recorded",
                CookRunPhase::PartialFailure | CookRunPhase::Failed => {
                    "run ended before a candidate was published"
                }
                CookRunPhase::Cancelled => "run was cancelled before publication",
                CookRunPhase::Unknown => "state written by a newer binary; publication unknown",
                CookRunPhase::Queued | CookRunPhase::Running => "publication not reached",
            }
            .to_string(),
        )
    }
}

/// The record's durable delivery published its candidate as a pull request.
pub(crate) fn delivery_published(record: &AgentTaskRunRecord) -> bool {
    record
        .cook_delivery()
        .delivery()
        .is_some_and(|delivery| delivery.published())
}

/// A refused state write. It never mutates the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CookRunTransitionError {
    IllegalTransition {
        from: CookRunPhase,
        event: CookRunEvent,
    },
    /// Publication wrote the run's final state; nothing may lower it.
    PublishedStateLowered { to: CookRunPhase },
    /// A candidate awaiting its gates (`verification_pending`) has not
    /// succeeded yet; its run stays recoverable until verification settles it.
    VerificationPending,
}

/// Why delivery refuses moving `stored` to `next` (carrying `delivery`), or
/// `None` when the move is allowed. Publication writes `Succeeded` once and no
/// later writer lowers it (#19665); an unpublished candidate awaiting its gates
/// is not committed as `Succeeded` (#14828). The commit boundary holds every
/// state writer to this, so readers take `record.state()` as the answer.
fn delivery_state_refusal(
    stored: &AgentTaskRunRecord,
    next: RunExecutionState,
    delivery: &crate::agent_task_service::CookDeliveryRecord,
) -> Option<CookRunTransitionError> {
    if stored.state() == next {
        return None;
    }
    if stored.state() == RunExecutionState::Succeeded && delivery_published(stored) {
        return Some(CookRunTransitionError::PublishedStateLowered {
            to: CookRunPhase::of_execution(next),
        });
    }
    (next == RunExecutionState::Succeeded
        && delivery
            .delivery()
            .is_some_and(|delivery| !delivery.published() && delivery.awaits_verification()))
    .then_some(CookRunTransitionError::VerificationPending)
}

/// The state a projection writer commits when it would move `record` to
/// `next`: `next`, or the record's own state when the commit boundary would
/// refuse the move. Writers that also carry other facts ask this instead of
/// failing the whole commit.
pub(crate) fn admitted_state(
    record: &AgentTaskRunRecord,
    next: RunExecutionState,
) -> RunExecutionState {
    match delivery_state_refusal(record, next, record.cook_delivery()) {
        Some(_) => record.state(),
        None => next,
    }
}

/// Refuse a commit whose phase change is illegal, at the fenced commit
/// boundary. The source is the stored record's state, never a caller's stale
/// projection; an unfenced first write seeds its own phase.
pub(crate) fn transition_record(
    record: &AgentTaskRunRecord,
    stored: Option<&AgentTaskRunRecord>,
) -> homeboy_core::Result<()> {
    let refuse = |error: CookRunTransitionError| {
        homeboy_core::Error::validation_invalid_argument(
            "cook_run_state",
            format!("Cook transition refused: {error:?}"),
            Some(record.run_id.clone()),
            None,
        )
    };
    if let Some(error) = stored
        .and_then(|stored| delivery_state_refusal(stored, record.state(), record.cook_delivery()))
    {
        return Err(refuse(error));
    }
    let phase = CookRunPhase::of_execution(record.state());
    let source = stored.map_or(phase, |stored| CookRunPhase::of_execution(stored.state()));
    let delivery_changed =
        stored.is_some_and(|stored| !stored.cook_delivery().same_delivery(record.cook_delivery()));
    let event = if let Some(event) = super::lab_offload::handoff_event(record, stored) {
        event
    } else if delivery_changed {
        CookRunEvent::DeliveryRecorded { phase }
    } else if source == phase {
        return Ok(());
    } else {
        match phase {
            CookRunPhase::Queued => CookRunEvent::Requeued,
            CookRunPhase::Running if source != CookRunPhase::Cancelled => CookRunEvent::Started,
            phase => CookRunEvent::OutcomeRecorded { phase },
        }
    };
    source.transition(event).map(|_| ()).ok_or_else(|| {
        refuse(CookRunTransitionError::IllegalTransition {
            from: source,
            event,
        })
    })
}

/// The status of a terminal attempt: its recorded Cook outcome, which every
/// outcome writer settles in the same commit (see
/// [`crate::agent_task_service::CookOutcome`]), else its phase. A label that
/// reads as in flight is stale on a terminal record and ignored.
fn settled_status(record: &AgentTaskRunRecord, phase: CookRunPhase) -> CookRunStatus {
    let outcome = record
        .cook_delivery()
        .outcome()
        .cloned()
        .and_then(|outcome| outcome.status)
        .filter(|status| !status.is_in_flight());
    match (outcome, phase) {
        (Some(status), _) => CookRunStatus::Cook(status),
        (None, CookRunPhase::PartialFailure) => CookRunStatus::Cook(CookStatus::Failed),
        (None, phase) => CookRunStatus::of_phase(phase),
    }
}

/// Every action `state` makes legal. Verbs refuse exactly what is absent here,
/// so `status` can never advertise a verb that refuses the same run.
pub fn legal_actions(
    state: &CookRunState,
) -> BTreeSet<homeboy_control_plane_contract::ControlPlaneAction> {
    use homeboy_control_plane_contract::ControlPlaneAction as A;
    use CookRunPhase as P;
    let mut actions = BTreeSet::new();
    if !state.terminal || state.live_owner {
        actions.insert(A::Cancel);
    }
    // An owner only waiting for admission past the takeover threshold does
    // not hold the run: recover takes it over (#20094).
    if state.waiting_owner.is_none()
        && (state.live_owner || (!state.terminal && !state.liveness.is_reconcilable()))
    {
        return actions;
    }
    if state.fenced {
        // The mission fence admits no new attempt, but a candidate that
        // already exists keeps its regate and publication path.
        if matches!(state.phase, P::CandidateRecoverable | P::Succeeded) {
            actions.insert(A::Recover);
        }
        return actions;
    }
    match state.phase {
        P::Queued if state.waiting_owner.is_some() || state.orphaned_owner.is_some() => {
            actions.insert(A::Recover);
        }
        // Admission or a live continuation owns every transition.
        P::Queued | P::Continuing => {}
        // Recovery first reconciles a running record whose owner is gone.
        P::Running
        | P::CandidateRecoverable
        | P::Succeeded
        | P::PartialFailure
        | P::Failed
        | P::Cancelled
        | P::Unknown => {
            actions.insert(A::Recover);
        }
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_control_plane_contract::ControlPlaneAction as A;
    use serde_json::Value;
    use CookRunPhase as P;

    fn record(state: RunExecutionState, metadata: Value) -> AgentTaskRunRecord {
        let mut record: AgentTaskRunRecord = serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-run/v1", "run_id": "run", "plan_id": "plan",
            "state": state, "submitted_at": "2026-01-01T00:00:00Z", "plan_path": "/plan",
        }))
        .expect("record");
        *record.metadata_for_test() = metadata;
        record
    }

    fn state(phase: CookRunPhase, fenced: bool, live_owner: bool) -> CookRunState {
        CookRunState {
            liveness: AgentTaskLiveness::Stale,
            phase,
            terminal: !matches!(phase, P::Queued | P::Running),
            retryable: false,
            recoverable: phase == P::CandidateRecoverable,
            fenced,
            live_owner,
            live_continuation: false,
            live_gate: None,
            reverifying: None,
            live_publication: None,
            unsettled_success: None,
            waiting_owner: None,
            orphaned_owner: None,
            status: CookRunStatus::of_phase(phase),
        }
    }

    /// A provider that never launched or a controller restart (dead pid) is
    /// reconcilable; a live owner outranks an expired heartbeat and a stale
    /// projection.
    #[test]
    fn owner_liveness_gates_recover_while_cancel_stays_available() {
        for (owner, metadata, liveness, recover) in [
            (None, serde_json::json!({}), AgentTaskLiveness::Stale, true),
            (
                Some(99_999_999),
                serde_json::json!({}),
                AgentTaskLiveness::Stale,
                true,
            ),
            (
                Some(std::process::id()),
                serde_json::json!({"stale_running": true}),
                AgentTaskLiveness::Active,
                false,
            ),
        ] {
            let mut record = record(RunExecutionState::Running, metadata.clone());
            if let Some(pid) = owner {
                record.set_runner_pid_for_test(pid);
            }
            let state = CookRunState::of(&record);
            assert_eq!(state.liveness, liveness, "{owner:?} {metadata}");
            assert!(state.allows(A::Cancel), "{owner:?} {metadata}");
            assert_eq!(state.allows(A::Recover), recover, "{owner:?} {metadata}");
        }
    }

    #[test]
    fn illegal_edges_are_refused_in_memory_and_at_commit() {
        let initial = state(P::Queued, false, false);
        assert!(matches!(
            initial.apply(CookRunEvent::Succeeded),
            Err(CookRunTransitionError::IllegalTransition { .. })
        ));
        assert_eq!(initial.phase, P::Queued);
        let stored = record(RunExecutionState::Succeeded, serde_json::json!({}));
        let mut next = stored.clone();
        next.set_state_for_test(RunExecutionState::Running);
        assert!(transition_record(&next, Some(&stored)).is_err());
        assert!(transition_record(&next, None).is_ok());
    }

    /// The exhaustive eligibility table: every phase, with and without a fence
    /// and a live owner, against every action.
    #[test]
    fn legal_actions_table_is_exhaustive() {
        let all = |actions: &[A]| actions.iter().copied().collect::<BTreeSet<_>>();
        for phase in P::ALL {
            for fenced in [false, true] {
                for live_owner in [false, true] {
                    let cancel = matches!(phase, P::Queued | P::Running) || live_owner;
                    let mut expected = match (fenced, phase) {
                        (_, _) if live_owner => all(&[]),
                        // The fence keeps an existing candidate reachable only.
                        (true, P::CandidateRecoverable | P::Succeeded) => all(&[A::Recover]),
                        (true, _) | (false, P::Queued | P::Continuing) => all(&[]),
                        (false, P::Running) => all(&[A::Recover]),
                        (false, P::CandidateRecoverable | P::Succeeded) => all(&[A::Recover]),
                        (false, P::PartialFailure | P::Failed | P::Cancelled | P::Unknown) => {
                            all(&[A::Recover])
                        }
                    };
                    if cancel {
                        expected.insert(A::Cancel);
                    }
                    let actual = legal_actions(&state(phase, fenced, live_owner));
                    assert_eq!(
                        actual, expected,
                        "{phase:?} fenced={fenced} live={live_owner}"
                    );
                    let current = state(phase, fenced, live_owner);
                    assert_eq!(
                        current.allows_regate(),
                        expected.contains(&A::Recover) && phase != P::Running,
                        "regate: {phase:?} fenced={fenced} live={live_owner}"
                    );
                    for action in [A::Recover, A::Cancel] {
                        assert_eq!(
                            state(phase, fenced, live_owner).allows(action),
                            expected.contains(&action),
                            "{phase:?} {action:?}"
                        );
                    }
                }
            }
        }
    }

    /// The exhaustive transition table. Every (phase, event) pair is listed,
    /// and every legal transition is idempotent under replay.
    #[test]
    fn transition_table_is_exhaustive_and_idempotent() {
        use CookRunEvent as E;
        const EVENTS: [E; 8] = [
            E::Started,
            E::CandidateRetained,
            E::ContinuationClaimed,
            E::ContinuationReleased,
            E::Succeeded,
            E::PartiallyFailed,
            E::Failed,
            E::Cancelled,
        ];
        let table: &[(P, [Option<P>; 8])] = &[
            (
                P::Queued,
                [
                    Some(P::Running),
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(P::Failed),
                    Some(P::Cancelled),
                ],
            ),
            (
                P::Running,
                [
                    Some(P::Running),
                    Some(P::CandidateRecoverable),
                    None,
                    None,
                    Some(P::Succeeded),
                    Some(P::PartialFailure),
                    Some(P::Failed),
                    Some(P::Cancelled),
                ],
            ),
            (
                P::Continuing,
                [
                    None,
                    Some(P::CandidateRecoverable),
                    Some(P::Continuing),
                    Some(P::CandidateRecoverable),
                    Some(P::Succeeded),
                    Some(P::PartialFailure),
                    Some(P::Failed),
                    Some(P::Cancelled),
                ],
            ),
            (
                P::CandidateRecoverable,
                [
                    Some(P::Running),
                    Some(P::CandidateRecoverable),
                    Some(P::Continuing),
                    Some(P::CandidateRecoverable),
                    Some(P::Succeeded),
                    Some(P::PartialFailure),
                    Some(P::Failed),
                    Some(P::Cancelled),
                ],
            ),
            (
                P::Succeeded,
                [
                    None,
                    None,
                    Some(P::Continuing),
                    Some(P::Succeeded),
                    Some(P::Succeeded),
                    None,
                    None,
                    Some(P::Cancelled),
                ],
            ),
            (
                P::PartialFailure,
                [
                    Some(P::Running),
                    None,
                    Some(P::Continuing),
                    Some(P::PartialFailure),
                    None,
                    Some(P::PartialFailure),
                    None,
                    Some(P::Cancelled),
                ],
            ),
            (
                P::Failed,
                [
                    Some(P::Running),
                    None,
                    Some(P::Continuing),
                    Some(P::Failed),
                    None,
                    None,
                    Some(P::Failed),
                    Some(P::Cancelled),
                ],
            ),
            (
                P::Cancelled,
                [
                    None,
                    None,
                    Some(P::Continuing),
                    Some(P::Cancelled),
                    None,
                    None,
                    None,
                    Some(P::Cancelled),
                ],
            ),
            (P::Unknown, [None; 8]),
        ];
        assert_eq!(table.len(), P::ALL.len());
        for (phase, row) in table {
            for (event, expected) in EVENTS.iter().zip(row) {
                let next = phase.transition(*event);
                assert_eq!(next, *expected, "{phase:?} --{event:?}-->");
                if let Some(next) = next {
                    assert_eq!(
                        next.transition(*event),
                        Some(next),
                        "{next:?} replays {event:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn classifier_reads_execution_state_fence_and_continuation_owner() {
        for (execution, phase) in [
            (RunExecutionState::Queued, P::Queued),
            (RunExecutionState::Running, P::Running),
            (
                RunExecutionState::CandidateRecoverable,
                P::CandidateRecoverable,
            ),
            (RunExecutionState::Succeeded, P::Succeeded),
            (RunExecutionState::PartialFailure, P::PartialFailure),
            (RunExecutionState::Failed, P::Failed),
            (RunExecutionState::Cancelled, P::Cancelled),
            (RunExecutionState::Unknown, P::Unknown),
        ] {
            let classified = CookRunState::of(&record(execution, serde_json::json!({})));
            assert_eq!(classified.phase, phase);
            assert_eq!(classified.terminal, execution.is_terminal());
            assert_eq!(classified.recoverable, phase == P::CandidateRecoverable);
            assert!(!classified.fenced);
        }

        let mut continuing = record(
            RunExecutionState::CandidateRecoverable,
            serde_json::json!({}),
        );
        continuing.set_cook_continuation_for_test(Some(
            super::super::CookContinuation::claimed_by_this_process_for_test("cook"),
        ));
        let continuing = CookRunState::of(&continuing);
        assert_eq!(continuing.phase, P::Continuing);
        assert_eq!(continuing.status, CookRunStatus::Cook(CookStatus::InFlight));
        assert!(!continuing.allows(A::Recover));

        let fenced = CookRunState::of(&record(
            RunExecutionState::CandidateRecoverable,
            serde_json::json!({}),
        ))
        .with_cook_index_fence(true);
        // A cancelled mission keeps the candidate it already produced.
        assert!(fenced.fenced && fenced.recoverable);
        assert_eq!(legal_actions(&fenced), BTreeSet::from([A::Recover]));
        let fenced_failure =
            CookRunState::of(&record(RunExecutionState::Failed, serde_json::json!({})))
                .with_cook_index_fence(true);
        assert!(legal_actions(&fenced_failure).is_empty());
    }

    #[test]
    fn live_attempt_follows_only_the_current_typed_recovery_owner() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = super::super::AgentTaskLifecycleStore::new(context.path_roots());
        let jobs = homeboy_core::api_jobs::JobStore::open_without_reconciliation(
            store.observation_db_path(),
        )
        .unwrap();
        let job = jobs.create_running("recovery-step");
        let mut record = record(
            RunExecutionState::CandidateRecoverable,
            serde_json::json!({}),
        );
        record.set_current_execution_intent_for_test("current");
        for (intent, expected) in [("superseded", false), ("current", true)] {
            record.set_run_owner_for_test(StoredRunOwner::job(
                RunOwnerRole::RecoveryStep,
                super::super::DaemonJobOwner {
                    scope: Some(intent.into()),
                    ..super::super::DaemonJobOwner::new(job.id.to_string())
                },
            ));
            assert_eq!(
                CookRunState::is_live_attempt_in_store(&store, &record),
                expected
            );
        }
        jobs.cancel(job.id, "finished").unwrap();
        assert!(!CookRunState::is_live_attempt_in_store(&store, &record));
    }

    #[test]
    fn subsystem_events_are_replay_safe() {
        for (event, phase) in [
            (CookRunEvent::LabHandoffAccepted, P::Running),
            (CookRunEvent::LabHandoffExpired, P::Cancelled),
            (CookRunEvent::LabHandoffRejected, P::Failed),
            (
                CookRunEvent::DeliveryRecorded {
                    phase: P::Succeeded,
                },
                P::Succeeded,
            ),
            (
                CookRunEvent::DeliveryRecorded {
                    phase: P::CandidateRecoverable,
                },
                P::CandidateRecoverable,
            ),
        ] {
            let next = state(P::Running, false, false).apply(event).unwrap();
            assert_eq!(next.phase, phase);
            assert_eq!(next.apply(event).unwrap(), next);
        }
    }

    #[test]
    fn subsystem_classification_stays_in_owners() {
        fn scan(path: &std::path::Path) {
            for entry in std::fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy();
                if name.contains("test") || name.contains("fixture") {
                    continue;
                }
                if path.is_dir() {
                    scan(&path);
                    continue;
                }
                if path.extension().is_none_or(|extension| extension != "rs") {
                    continue;
                }
                // Wire validation and fact adapters are the subsystem owners.
                if matches!(
                    name.as_ref(),
                    "records.rs"
                        | "cook_run_state.rs"
                        | "lab_offload.rs"
                        | "lab_handoff_reconciliation.rs"
                        | "terminal_transition.rs"
                        | "lifecycle_ops.rs"
                        | "cook_delivery.rs"
                ) {
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                let production = source.split("#[cfg(test)]").next().unwrap();
                assert!(
                    !production.contains("AgentTaskLabHandoffState::"),
                    "{}",
                    path.display()
                );
                assert!(
                    !production.contains("CookDeliveryState::"),
                    "{}",
                    path.display()
                );
            }
        }
        scan(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
        for source in [
            include_str!("../agent_task_service/cook.rs"),
            include_str!("../agent_task_service/cook_recipe.rs"),
            include_str!("../agent_task_submission_service.rs"),
            include_str!("lifecycle_candidate_adoption.rs"),
            include_str!("runner_exec.rs"),
            include_str!("private_attachment.rs"),
            include_str!("lifecycle_transport_proxy.rs"),
        ] {
            let production = source.split("#[cfg(test)]").next().unwrap();
            assert!(!production.contains("AgentTaskLabHandoffState::"));
            assert!(!production.contains("CookDeliveryState::"));
        }
        // Verbs read the run state rather than reclassifying status.
        for source in [
            include_str!("action_eligibility.rs"),
            include_str!("../agent_task_service/cook_recovery.rs"),
        ] {
            let production = source.split("#[cfg(test)]").next().expect("source");
            assert!(!production.contains("CookStatus::CandidateRecoverable"));
            assert!(!production.contains(".is_in_flight()"));
        }
    }

    #[test]
    fn no_pull_request_reason_is_owned_by_the_run_state() {
        for phase in CookRunPhase::ALL {
            let reason = state(phase, false, false).no_pull_request_reason();
            assert_eq!(
                reason.is_some(),
                !matches!(phase, P::Queued | P::Running),
                "{phase:?}"
            );
            assert!(reason.is_none_or(|reason| !reason.is_empty()), "{phase:?}");
        }
        assert_ne!(
            state(P::CandidateRecoverable, true, false).no_pull_request_reason(),
            state(P::CandidateRecoverable, false, false).no_pull_request_reason()
        );
    }

    #[test]
    fn subsystem_receipts_drive_fenced_record_transitions() {
        use super::super::{AgentTaskLabHandoff, AgentTaskLabHandoffState};
        for (wire_state, execution, phase, expected) in [
            (
                AgentTaskLabHandoffState::Accepted,
                RunExecutionState::Running,
                P::Running,
                CookRunEvent::LabHandoffAccepted,
            ),
            (
                AgentTaskLabHandoffState::Expired,
                RunExecutionState::Cancelled,
                P::Cancelled,
                CookRunEvent::LabHandoffExpired,
            ),
            (
                AgentTaskLabHandoffState::Pending,
                RunExecutionState::Failed,
                P::Failed,
                CookRunEvent::LabHandoffRejected,
            ),
        ] {
            let stored = record(RunExecutionState::Running, serde_json::json!({}));
            let mut next = stored.clone();
            next.set_state_for_test(execution);
            next.set_lab_handoff(
                &crate::agent_task_lifecycle::SealedWrite::for_test(),
                Some(AgentTaskLabHandoff {
                    state: wire_state,
                    runner_id: "lab".into(),
                    runner_job_id: (wire_state == AgentTaskLabHandoffState::Accepted)
                        .then(|| "job".into()),
                    // Use the wire fixture's real validity rules, including acceptance timestamps.
                    accepted_at: Some("2026-06-01T00:00:00Z".into()),
                    ..serde_json::from_value(
                        serde_json::json!({"state":"pending","runner_id":"lab"}),
                    )
                    .unwrap()
                }),
            );
            assert_eq!(
                super::super::lab_offload::handoff_event(&next, Some(&stored)),
                Some(expected)
            );
            transition_record(&next, Some(&stored)).unwrap();
            assert_eq!(CookRunState::of(&next).phase, phase);
            transition_record(&next, Some(&next)).unwrap();
        }
    }

    fn published_finalization() -> Value {
        serde_json::json!({
            "status": "review_ready",
            "pr_number": 1862,
            "pr_url": "https://github.com/Extra-Chill/extrachill/pull/1862",
        })
    }

    /// #19665: publication writes `Succeeded` once. Every later writer that
    /// would lower it is refused (a raw state write fails; a projection keeps
    /// its facts and the published state), and status still reports
    /// `Succeeded` from `record.state()` alone.
    #[test]
    fn published_state_is_never_lowered_by_a_later_writer() {
        use crate::agent_task_lifecycle::AgentTaskLifecycleStore;
        type Writer = fn(&AgentTaskLifecycleStore, &str) -> homeboy_core::Result<()>;
        fn raw(
            store: &AgentTaskLifecycleStore,
            run: &str,
            to: RunExecutionState,
        ) -> homeboy_core::Result<()> {
            store
                .mutate_record(run, |record| {
                    record.set_state_for_test(to);
                    true
                })
                .map(|_| ())
        }
        let writers: [(&str, Writer, bool); 4] = [
            (
                "candidate_recoverable write",
                |s, r| raw(s, r, RunExecutionState::CandidateRecoverable),
                false,
            ),
            (
                "failed write",
                |s, r| raw(s, r, RunExecutionState::Failed),
                false,
            ),
            (
                "partial_failure write",
                |s, r| raw(s, r, RunExecutionState::PartialFailure),
                false,
            ),
            (
                "Cook terminal outcome",
                |s, r| {
                    super::super::record_cook_terminal_result_with_reason_in_store(
                        s,
                        r,
                        CookStatus::CandidateRecoverable,
                        1,
                        None,
                    )
                    .map(|_| ())
                },
                true,
            ),
        ];
        for (name, writer, admitted) in writers {
            homeboy_core::test_support::with_isolated_home(|_| {
                let store = AgentTaskLifecycleStore::from_environment().expect("store");
                let plan = crate::agent_task_scheduler::AgentTaskPlan::new("plan", Vec::new());
                super::super::submit_plan_in_store(&store, &plan, Some("run-published"))
                    .expect("run");
                store
                    .rewrite_record_for_test("run-published", |record| {
                        record.set_state_for_test(RunExecutionState::Running);
                        record.set_cook_id_for_test("run-published");
                        true
                    })
                    .expect("running Cook");
                let published = super::super::record_cook_finalization_in_store(
                    &store,
                    "run-published",
                    published_finalization(),
                )
                .expect("publish");
                assert_eq!(published.state(), RunExecutionState::Succeeded, "{name}");

                assert_eq!(writer(&store, "run-published").is_ok(), admitted, "{name}");

                let record = store.read_record("run-published").expect("read");
                assert_eq!(record.state(), RunExecutionState::Succeeded, "{name}");
                assert_eq!(CookRunState::of(&record).phase, P::Succeeded, "{name}");
                assert_eq!(
                    crate::orchestration::run_state(&record),
                    homeboy_control_plane_contract::ControlPlaneState::Succeeded,
                    "{name}"
                );
            });
        }
    }

    /// #19108: a candidate latched recoverable while a live owner still runs
    /// its gates is not recoverable; a stale or dead gate owner is.
    #[test]
    fn live_gate_owner_blocks_recovery_until_it_stops() {
        use crate::agent_task_service::set_cook_delivery_artifact_for_test;
        let now = chrono::Utc::now();
        let gating_with = |promotion: &str, phase: &str, pid: u64, heartbeat_age: i64| {
            let mut record = record(
                RunExecutionState::CandidateRecoverable,
                serde_json::json!({}),
            );
            set_cook_delivery_artifact_for_test(
                record.cook_delivery_for_test(),
                "/promotion",
                serde_json::json!({ "status": promotion }),
            );
            record.set_cook_id_for_test("cook");
            record.set_promotion_progress_for_test(Some(
                serde_json::from_value(serde_json::json!({
                    "active": true,
                    "phase": phase,
                    "gate": "cargo check",
                    "started_at": (now - chrono::Duration::seconds(204)).to_rfc3339(),
                    "updated_at": (now - chrono::Duration::seconds(heartbeat_age)).to_rfc3339(),
                }))
                .unwrap(),
            ));
            record.set_run_owner_for_test(super::super::StoredRunOwner::for_test(
                RunOwnerRole::Promotion,
                u32::try_from(pid).unwrap(),
                None,
            ));
            record
        };
        let gating = |phase: &str, pid: u64, heartbeat_age: i64| {
            gating_with("verification_pending", phase, pid, heartbeat_age)
        };
        let live_pid = u64::from(std::process::id());

        let live = gating("gate", live_pid, 5);
        let owner = live_gate_owner_at(&live, now).expect("live gate owner");
        assert_eq!(owner.gate.as_deref(), Some("cargo check"));
        assert_eq!(owner.elapsed_seconds, Some(204));
        assert!(owner
            .describe()
            .starts_with("gate `cargo check` running 3.4m"));
        let state = CookRunState::of(&live);
        assert_eq!(state.phase, P::CandidateRecoverable);
        assert!(state.live_gate.is_some());
        assert!(!state.allows(A::Recover));
        assert!(!state.allows_regate());
        assert!(state.allows(A::Cancel));

        for (name, record) in [
            (
                "stale heartbeat",
                gating("gate", live_pid, LIVE_GATE_HEARTBEAT_WINDOW_SECONDS + 1),
            ),
            ("dead owner", gating("gate", 99_999_999, 5)),
            ("gates finished", gating("finalization", live_pid, 5)),
            (
                "gate verdict recorded",
                gating_with("gate_environment_unavailable", "gate", live_pid, 5),
            ),
        ] {
            assert_eq!(live_gate_owner_at(&record, now), None, "{name}");
            assert!(CookRunState::of(&record).allows_regate(), "{name}");
        }
    }
}
