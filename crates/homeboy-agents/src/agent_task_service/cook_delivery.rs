//! The Cook delivery record (#16049).
//!
//! Delivery is everything after the provider finishes: apply, gates, base
//! convergence, commit, push and PR. It is persisted in one field of the run
//! record, `cook_delivery` ([`CookDeliveryRecord`]), the only stored form of
//! delivery: its facts ([`CookDelivery`]), the full artifacts callers replay
//! or authenticate ([`CookDeliveryArtifacts`]) and what publication recorded
//! beside them. The lifecycle store's single delivery writer projects the
//! facts from the artifacts when a step records them;
//! [`CookDeliveryRecord::delivery`] only reads them back. A run without the
//! record has no delivery facts. Reporters read the typed result, so they
//! agree on one answer.
//!
//! [`CookDelivery::lifecycle`] is the one place a delivery decides what it
//! contributes to its run's state and its Cook's status.
//!
//! The delivery steps run it (#16049 slice 3): [`ensure_verified`] applies the
//! candidate and runs its gates, and [`ensure_published`] converges the base
//! and finalizes. Each step either continues with its result or ends the Cook
//! with the spine's report. The spine calls them around `evaluate_cook_loop`,
//! since loop feedback decides whether a verified candidate is publishable;
//! [`publish_accepted`] finalizes policy-accepted ones.

use homeboy_lifecycle_contract::RunExecutionState;
use std::ops::ControlFlow;

use homeboy_core::cook_status::{CookDisposition, CookStatus, GateVerdict};
use homeboy_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cook::*;
use super::cook_promotion::*;
use super::cook_recipe::CookRecipeStore;
use super::AgentTaskRunResult;
use crate::agent_task::AgentTaskCandidate;
use crate::agent_task_gate::failure_excerpt::gate_failure_excerpt_from_value;
use crate::agent_task_gate::AgentTaskGateStatus;
use crate::agent_task_lifecycle::{self, AgentTaskLifecycleStore, AgentTaskRunRecord};
use crate::agent_task_promotion::{AgentTaskPromotionReport, AgentTaskPromotionStatus};
use crate::agent_task_timeout::expired_cook_deadline;

/// Evidence pointer of a blocker [`ensure_published`] records in the
/// `cook_delivery` record itself, for steps that leave no receipt of their own.
pub(super) const RECORDED_BLOCKER_EVIDENCE: &str = "/cook_delivery/blocker";

/// One typed read of where a Cook's candidate is on its way to publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookDelivery {
    pub(crate) state: CookDeliveryState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<CookDeliveryCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<CookDeliveryDestination>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<CookDeliveryGate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<CookDeliveryPublication>,
    /// Why delivery stopped, retained when a blocked candidate is published as a draft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<CookDeliveryBlocker>,
}

/// The run record's `cook_delivery` field: the delivery facts, the full
/// artifacts the delivery steps recorded, and what publication recorded beside
/// them. It is sealed on the run and changes only through a typed transition.
/// Once a run has it, it stays, empty or not, so a cleared outcome cannot be
/// taken for one that could not be read.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CookDeliveryRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery: Option<CookDelivery>,
    #[serde(
        default,
        skip_serializing_if = "CookDeliveryArtifacts::is_empty",
        deserialize_with = "inline_only"
    )]
    artifacts: CookDeliveryArtifacts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outcome: Option<CookOutcome>,
    /// The operator published this incomplete candidate on purpose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) partial_delivery: Option<PartialDelivery>,
    /// The GitHub identity publication acts as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) publication_identity: Option<String>,
    /// The review form supplied outside the provider execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recovery_review_form: Option<RecoveryReviewForm>,
}

/// Every field of these records is optional, so a reference to an externalized
/// payload would read as an empty one. Refuse it: the lifecycle store then
/// reads the row again with its payloads resolved.
pub(crate) fn inline_only<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    if value.get("metadata_payload").is_some() {
        return Err(serde::de::Error::custom("unresolved metadata payload"));
    }
    serde_json::from_value(value).map_err(serde::de::Error::custom)
}

/// Receipt of an operator's `--publish-partial`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PartialDelivery {
    pub(crate) remaining_scope: String,
    /// The issue that tracks the remaining scope.
    pub(crate) source: String,
    /// The follow-up issue older receipts created for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) follow_up_url: Option<String>,
}

/// An operator's recovery form or the review continuation's (#20482), with the
/// provenance of the submission.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RecoveryReviewForm {
    pub(crate) submission: AgentTaskSuppliedReviewForm,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub(crate) provenance: Value,
}

/// The outcome a Cook's latest attempt records on its `cook_delivery` record
/// (#18920): the one stored copy of the Cook's settled status label.
///
/// It is the one durable outcome detail beside the run's
/// `RunExecutionState` (the phase) and the delivery facts. `cook_progress`
/// carries only live progress; nothing reads a verdict from it. Every writer
/// goes through [`CookDeliveryRecord::write_outcome`], which records the status the delivery
/// reports in the same commit, so readers take `status` as the answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookOutcome {
    /// The settled Cook status, when one was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<CookStatus>,
    /// The Cook's process exit code, once the Cook ended. `None` while the
    /// status is one a delivery or pre-execution failure reported before the
    /// Cook settled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Why the terminal report stopped, when it supplied a reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// The next action from a verified blocked declaration (empty if omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_blocked_next_action: Option<String>,
}

impl CookOutcome {
    /// The Cook settled: its terminal report recorded a status and exit code.
    pub(crate) fn is_settled(&self) -> bool {
        self.status.is_some() && self.exit_code.is_some()
    }

    /// The settled status and why the Cook stopped there. `status` and
    /// `diagnose` both read the reason here.
    pub fn stop(&self) -> Option<(CookStatus, &str)> {
        let status = self.status.filter(|status| !status.is_in_flight())?;
        let reason = self.stop_reason.as_deref()?;
        (!reason.trim().is_empty()).then_some((status, reason))
    }

    /// `outcome` with the status `delivery` reports, when it reports one. A
    /// settled outcome whose status changes takes that status's exit code; a
    /// failure keeps why the Cook stopped.
    fn reported_by(outcome: Option<Self>, delivery: Option<&CookDelivery>) -> Option<Self> {
        let Some(status) = delivery.and_then(|delivery| delivery.lifecycle().cook_status) else {
            return outcome;
        };
        if outcome
            .as_ref()
            .is_some_and(|outcome| outcome.status == Some(status))
        {
            return outcome;
        }
        let (exit_code, stop_reason) = outcome.map_or((None, None), |outcome| {
            (outcome.exit_code, outcome.stop_reason)
        });
        Some(Self {
            status: Some(status),
            exit_code: exit_code.map(|_| i32::from(!status.is_success_exit())),
            stop_reason: stop_reason.filter(|_| !status.is_success_exit()),
            agent_blocked_next_action: None,
        })
    }

    /// Whether a delivery change from `previous` to `next` retires this
    /// outcome's status. A status the earlier delivery reported, or a
    /// `gate_environment_unavailable` deferral, no longer holds once the
    /// delivery stops reporting it; a later gate run verified or rejected the
    /// candidate.
    fn superseded(&self, previous: Option<&CookDelivery>, next: Option<&CookDelivery>) -> bool {
        let reported = |delivery: Option<&CookDelivery>| {
            delivery.and_then(|delivery| delivery.lifecycle().cook_status)
        };
        self.status.is_some()
            && reported(next).is_none()
            && ((self.exit_code.is_none() && self.status == reported(previous))
                || self.status == Some(CookStatus::Gate(GateVerdict::GateEnvironmentUnavailable)))
    }
}

/// The full artifacts delivery steps recorded, kept verbatim in the
/// `cook_delivery` record because callers replay or authenticate them: the
/// exact promotion report a finalize or resume executes, the manual
/// publication dossier and its digests, and the publication receipt. Facts
/// are projected from them when they are recorded; readers of facts read
/// [`CookDelivery`] instead.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CookDeliveryArtifacts {
    /// The most recent promotion report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promotion: Option<Value>,
    /// Result of delivering a verified candidate to a local branch without a PR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_delivery: Option<Value>,
    /// The append-only history of promotion reports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub promotions: Vec<Value>,
    /// The first post-apply (`verification_pending`) promotion checkpoint,
    /// kept as immutable recovery authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_checkpoint: Option<Value>,
    /// The publication receipt, with shared gate evidence in `proof.gates`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finalization: Option<Value>,
    /// The latest publication push (`PublicationPush`) whose commit no
    /// publication receipt names yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<Value>,
    #[serde(default, skip_serializing_if = "CookManualPublication::is_empty")]
    pub manual: CookManualPublication,
}

/// An operator's manual publication of the candidate.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CookManualPublication {
    /// The validated manual publication dossier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<Value>,
    /// Integrity digest of [`Self::intent`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_digest: Option<Value>,
    /// The failed manual publication receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Value>,
    /// The preflight dossier is a retryable direct publication.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retry: bool,
    /// The retry's candidate fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_candidate: Option<Value>,
    /// The retry candidate a completed receipt consumed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_origin: Option<Value>,
    /// Digest of the completed receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_digest: Option<Value>,
    /// The intent digest the completed receipt was bound to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_intent_digest: Option<Value>,
}

impl CookManualPublication {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

impl CookDeliveryArtifacts {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Builders that record a `cook_delivery` fixture the way the writer does.
#[cfg(any(test, feature = "test-support"))]
#[path = "cook_delivery_test_support.rs"]
pub mod test_support;

impl CookDeliveryRecord {
    /// The run's delivery facts. `None` without delivery evidence (no
    /// promotion, publication or manual publication).
    pub fn delivery(&self) -> Option<CookDelivery> {
        let mut delivery = self.delivery.clone()?;
        // Older projections dropped the post-apply proof when the final gate
        // report replaced the checkpoint. Reuse that same durable proof on read.
        if let Some(candidate) = delivery
            .candidate
            .as_mut()
            .filter(|candidate| !candidate.target_applied)
        {
            candidate.target_applied = can_have_applied(candidate.promotion)
                && self
                    .artifacts
                    .source_checkpoint
                    .as_ref()
                    .is_some_and(|checkpoint| {
                        let proof = read_candidate(
                            checkpoint,
                            AgentTaskPromotionStatus::VerificationPending,
                            None,
                        );
                        let destination = read_destination(Some(checkpoint), None);
                        proof.target_applied
                            && proof.candidate == candidate.candidate
                            && destination
                                .as_ref()
                                .zip(delivery.destination.as_ref())
                                .is_some_and(|(recorded, current)| {
                                    recorded.worktree == current.worktree
                                        && recorded.path == current.path
                                })
                    });
        }
        Some(delivery)
    }

    /// The full artifacts the delivery steps recorded.
    pub fn artifacts(&self) -> &CookDeliveryArtifacts {
        &self.artifacts
    }

    pub(crate) fn artifacts_mut(&mut self) -> &mut CookDeliveryArtifacts {
        &mut self.artifacts
    }

    /// The outcome the run's Cook recorded, if any.
    pub fn outcome(&self) -> Option<&CookOutcome> {
        self.outcome.as_ref()
    }

    /// Whether the delivery facts, artifacts and outcome equal `other`'s.
    pub(crate) fn same_delivery(&self, other: &Self) -> bool {
        self.delivery == other.delivery
            && self.artifacts == other.artifacts
            && self.outcome == other.outcome
    }

    /// Store `delivery` and the artifacts it was projected from, with the
    /// outcome the change leaves standing (see [`Self::write_outcome`]).
    pub(crate) fn store(
        &mut self,
        delivery: Option<&CookDelivery>,
        artifacts: &CookDeliveryArtifacts,
    ) {
        let previous = self.delivery();
        let mut outcome = self
            .outcome
            .take()
            .filter(|outcome| !outcome.superseded(previous.as_ref(), delivery));
        // A delivery that changes the status leaves the old reason behind.
        let reported = delivery.and_then(|delivery| delivery.lifecycle().cook_status);
        if let Some(outcome) = outcome
            .as_mut()
            .filter(|outcome| reported.is_some() && outcome.status != reported)
        {
            outcome.stop_reason = None;
            outcome.agent_blocked_next_action = None;
        }
        self.delivery = delivery.cloned();
        self.artifacts = artifacts.clone();
        self.write_outcome(outcome);
        if let Some((_, settled)) =
            delivery.and_then(|delivery| delivery.terminal_cook_outcome(self.outcome.as_ref()))
        {
            if let Some(outcome) = self
                .outcome
                .as_mut()
                .filter(|outcome| outcome.status == settled.status)
            {
                outcome.stop_reason = settled.stop_reason;
            }
        }
    }

    /// Record `outcome` (or clear it with `None`), leaving the delivery facts
    /// and artifacts untouched. The status the delivery reports outranks the
    /// one given. Returns whether the outcome changed.
    pub(crate) fn write_outcome(&mut self, outcome: Option<CookOutcome>) -> bool {
        let outcome = CookOutcome::reported_by(outcome, self.delivery.as_ref());
        let changed = self.outcome != outcome;
        self.outcome = outcome;
        changed
    }

    /// Record the `pre_execution_failure` status of a run that failed before
    /// any provider work, beside the failure the same commit records.
    pub(crate) fn record_pre_execution_failure(&mut self, failure: &Value) {
        let status = if failure["error_code"]
            == homeboy_core::ErrorCode::DependencyHydrationFailed.as_str()
        {
            CookStatus::DependencyHydrationFailed
        } else {
            CookStatus::PreExecutionFailure
        };
        self.write_outcome(Some(CookOutcome {
            status: Some(status),
            exit_code: None,
            stop_reason: None,
            agent_blocked_next_action: None,
        }));
    }

    /// Whether the outcome is the `pre_execution_failure` status that
    /// [`Self::record_pre_execution_failure`] records.
    pub(crate) fn reports_pre_execution_failure(&self) -> bool {
        self.outcome.as_ref().is_some_and(|outcome| {
            matches!(
                outcome.status,
                Some(CookStatus::PreExecutionFailure | CookStatus::DependencyHydrationFailed)
            )
        })
    }
}

/// What a delivery contributes to its run's lifecycle, decided only by
/// [`CookDelivery::lifecycle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookDeliveryLifecycle {
    /// The run state this delivery asks for. `CandidateRecoverable` while the
    /// candidate is unverified or rejected; `Succeeded` once it is verified.
    /// `None` when delivery says nothing about the run state.
    pub run_state: Option<RunExecutionState>,
    /// The Cook status this delivery reports on its own, if any.
    pub cook_status: Option<CookStatus>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CookDeliveryState {
    /// The candidate reached its destination but its gates have not passed.
    Applied,
    /// The candidate's deterministic gates passed; it is not yet published.
    Verified,
    /// A pull request publishes the candidate.
    Published,
    /// Delivery finished without a change to publish.
    NoChange,
    /// Delivery stopped; [`CookDelivery::blocker`] says why.
    Blocked,
}

/// The closed set of reasons delivery can stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CookDeliveryBlockerCode {
    BaseConflict,
    ForeignCommits,
    PublishRefused,
    #[serde(rename = "review_form.incomplete")]
    ReviewFormIncomplete,
    /// The gate-green candidate has no usable review form: the agent session
    /// ended before writing it and the review continuation supplied none.
    /// A flagless `agent-task recover` runs the continuation again (#20482).
    ReviewMissing,
    /// Operator feedback for the Cook is still pending, so the candidate is
    /// not the feedback result and must not publish as one.
    #[serde(rename = "cook_feedback.unconsumed")]
    FeedbackUnconsumed,
    Policy,
    Cancelled,
    /// The task was resolved outside the Cook, so its candidate has nothing
    /// left to deliver (#20209).
    ResolvedExternally,
    Environment,
    /// The candidate's gate verdict stopped delivery.
    #[serde(untagged)]
    Gate(GateVerdict),
}

impl CookDeliveryBlockerCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gate(verdict) => verdict.as_str(),
            Self::BaseConflict => "base_conflict",
            Self::ForeignCommits => "foreign_commits",
            Self::PublishRefused => "publish_refused",
            Self::ReviewFormIncomplete => "review_form.incomplete",
            Self::ReviewMissing => "review_missing",
            Self::FeedbackUnconsumed => "cook_feedback.unconsumed",
            Self::Policy => "policy",
            Self::Cancelled => "cancelled",
            Self::ResolvedExternally => "resolved_externally",
            Self::Environment => "environment",
        }
    }

    /// Mark `error` as a delivery stop of this kind, so callers read the kind
    /// instead of its message.
    pub(crate) fn mark(self, mut error: Error) -> Error {
        error.details["delivery_blocker"] = Value::from(self.as_str());
        error
    }

    pub(crate) fn of_error(error: &Error) -> Option<Self> {
        serde_json::from_value(error.details.get("delivery_blocker")?.clone()).ok()
    }

    /// The status a Cook ends with when delivery stops on this code: a gate
    /// verdict ends it under that verdict (`gate_failed`), a task resolved
    /// elsewhere as superseded.
    pub(crate) fn cook_status(self) -> CookStatus {
        match self {
            Self::Gate(verdict) => CookStatus::Gate(verdict),
            Self::Environment => CookStatus::BlockedEnvironment,
            Self::FeedbackUnconsumed => CookStatus::CandidateRecoverable,
            Self::ResolvedExternally => CookStatus::Superseded,
            _ => CookStatus::Blocked,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookDeliveryCandidate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// The latest promotion's status.
    pub promotion: AgentTaskPromotionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<AgentTaskCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_base: Option<String>,
    /// The post-apply checkpoint proves this exact candidate reached its
    /// declared destination. A promotion status alone does not.
    pub target_applied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookDeliveryDestination {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookDeliveryGate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub state: AgentTaskGateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proof_refs: Vec<String>,
    /// Bounded failure excerpt for a failed gate: command, exit code, cwd and
    /// the relevant output lines (#16218).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookDeliveryPublication {
    /// The receipt status exactly as the publisher recorded it.
    pub status: String,
    /// A pull request receipt with a usable identity.
    pub published: bool,
    pub draft: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pushed_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<CookPublishedRevision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    /// The agent's per-item delivery accounting the published dossier
    /// carried (#18884).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivery: Vec<homeboy_control_plane_contract::CookDeliveryItem>,
}

/// The remote commit and the pinned target recorded by its publication proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookPublishedRevision {
    pub publication_sha: String,
    pub base: String,
    pub verified_base_sha: String,
    pub verification_passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_behind_by: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_tip_sha: Option<String>,
    /// How publication reconciled with the target's move (#20070, #20389).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_move: Option<crate::agent_task_finalization::PublicationBaseMove>,
}

impl CookPublishedRevision {
    pub fn headline(&self) -> String {
        use homeboy_engine_primitives::text::short_sha;

        let verification = if self.verification_passed {
            "verified against"
        } else {
            "not verified against"
        };
        let mut line = format!(
            "published {} · {verification} {}@{}",
            short_sha(&self.publication_sha),
            self.base,
            short_sha(&self.verified_base_sha),
        );
        if let (Some(base_move), Some(tip)) = (self.base_move, self.base_tip_sha.as_deref()) {
            line.push_str(&format!(
                " · {}",
                crate::agent_task_finalization::reverification_label(base_move, short_sha(tip)),
            ));
        } else if let Some(behind) = self.base_behind_by.filter(|count| *count > 0) {
            line.push_str(&format!(" · base_behind_by: {behind}"));
            if let Some(tip) = self.base_tip_sha.as_deref() {
                line.push_str(&format!(" ({} tip {})", self.base, short_sha(tip)));
            }
        }
        line
    }
}

impl CookDeliveryPublication {
    /// The recorded remote SHA, falling back to the commit from the receipt.
    pub(super) fn head_sha(&self) -> Option<&str> {
        self.pushed_sha.as_deref().or(self.commit.as_deref())
    }

    /// The PR number when recorded, otherwise its URL.
    pub fn pr_identity(&self) -> Option<String> {
        self.pr_number
            .map(|number| number.to_string())
            .or_else(|| self.pr_url.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookDeliveryBlocker {
    pub code: CookDeliveryBlockerCode,
    /// Names the step that stopped delivery.
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// The durable command recorded for this blocker, when one is legal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
    /// The writer's own error code, when it recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    /// Immutable finalization verdict, when the target moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target_move: Option<crate::agent_task_finalization::TargetMoveRefusal>,
    /// JSON pointer into the run record holding the blocker's evidence.
    pub evidence: String,
    /// Bounded output excerpt of the failed gate behind this blocker (#16218).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

impl CookDeliveryBlocker {
    pub(super) fn from_target_move(error: &Error) -> Option<Self> {
        let verdict = crate::agent_task_finalization::TargetMoveRefusal::of_error(error)?;
        let code = CookDeliveryBlockerCode::of_error(error)?;
        Some(Self {
            code,
            message: error.message.clone(),
            paths: verdict.paths.clone(),
            next_action: None,
            cause: Some(verdict.cause.clone()),
            target_move: Some(verdict),
            evidence: RECORDED_BLOCKER_EVIDENCE.to_string(),
            output: crate::agent_task_finalization::red_gate_output_of(error),
        })
    }

    /// Refuse to repair a moved target whose tip was never recorded: blockers
    /// from before the verdict was stored name only the move.
    pub(super) fn require_target_tip(&self, cook_id: &str) -> Result<()> {
        let moved = self
            .cause
            .as_deref()
            .is_some_and(|cause| cause.starts_with("target_move."));
        if !moved || self.target_move.is_some() {
            return Ok(());
        }
        let command = format!(
            "homeboy agent-task recover {} --replace --reason 'target tip not recorded'",
            homeboy_core::error::posix_quote_arg(cook_id)
        );
        Err(Error::validation_invalid_argument(
            "base",
            format!("The delivery blocker of Cook {cook_id} says its target moved but records no target tip, so its candidate cannot be repaired onto one. Replace the attempt with `{command}`."),
            Some(cook_id.to_string()),
            Some(vec![command]),
        ))
    }

    pub(super) fn recovery_step(&self) -> Option<super::CookRecoveryStep> {
        use CookDeliveryBlockerCode as Code;
        // Older finalizers marked a blocked prerequisite followed by skipped
        // dependents as red. Only reclassify the old verdict when no gate in
        // the diagnostic actually returned a failing verdict.
        if self.cause.as_deref() == Some("target_move.red")
            && self
                .message
                .split_once("red gates: ")
                .is_some_and(|(_, gates)| {
                    gates.split(", ").any(|gate| {
                        gate.ends_with("=Blocked") || gate.ends_with("=Blocked (exit 0)")
                    }) && gates.split(", ").all(|gate| {
                        gate.rsplit_once('=').is_some_and(|(_, status)| {
                            matches!(
                                status,
                                "Blocked" | "Blocked (exit 0)" | "Skipped" | "Skipped (exit 0)"
                            )
                        })
                    })
                })
        {
            return Some(super::CookRecoveryStep::Reverify);
        }
        match (self.code, self.cause.as_deref()) {
            (Code::BaseConflict, _)
            | (Code::Gate(GateVerdict::GateFailed), Some("target_move.red")) => {
                Some(super::CookRecoveryStep::RepairTarget)
            }
            (
                Code::Gate(GateVerdict::GateEnvironmentUnavailable),
                Some("target_move.unverifiable"),
            ) => Some(super::CookRecoveryStep::Reverify),
            _ => None,
        }
    }
}

impl CookDelivery {
    /// The delivery `blocker` records before any promotion: only a recorded
    /// harvest base conflict or an already resolved task stops delivery there.
    pub(crate) fn before_promotion(blocker: &CookDeliveryBlocker) -> Option<Self> {
        (matches!(
            blocker.code,
            CookDeliveryBlockerCode::BaseConflict | CookDeliveryBlockerCode::ResolvedExternally
        ) && blocker.evidence == RECORDED_BLOCKER_EVIDENCE)
            .then(|| Self {
                state: CookDeliveryState::Blocked,
                candidate: None,
                destination: None,
                gates: Vec::new(),
                publication: None,
                blocker: Some(blocker.clone()),
            })
    }

    /// Project delivery facts from the artifacts the delivery steps recorded.
    /// `recorded` is the delivery the record held before: a blocker a delivery
    /// step recorded without a receipt of its own holds while its candidate is
    /// still the latest one. Only the single writer calls this.
    pub(crate) fn project(
        artifacts: &CookDeliveryArtifacts,
        recorded: Option<&Self>,
    ) -> Option<Self> {
        let promotion = non_null(artifacts.promotion.as_ref());
        let promotion_status = promotion.and_then(promotion_status);
        let finalization = non_null(artifacts.finalization.as_ref());
        let manual_intent = non_null(artifacts.manual.intent.as_ref());
        let manual_failure = non_null(artifacts.manual.failure.as_ref());
        if promotion_status.is_none()
            && finalization.is_none()
            && manual_intent.is_none()
            && manual_failure.is_none()
        {
            // A harvest base conflict or an already resolved task stops
            // delivery before any promotion exists; a later promotion of a
            // candidate supersedes it (#20391, #20363).
            return recorded
                .filter(|recorded| recorded.candidate.is_none())
                .and_then(|recorded| recorded.blocker.as_ref())
                .and_then(Self::before_promotion);
        }

        let checkpoint = non_null(artifacts.source_checkpoint.as_ref());
        let candidate = promotion
            .zip(promotion_status)
            .map(|(promotion, status)| read_candidate(promotion, status, checkpoint));
        let gates = promotion.map(read_gates).unwrap_or_default();
        let recorded = recorded.filter(|recorded| {
            recorded.candidate == candidate
                && recorded
                    .blocker
                    .as_ref()
                    .is_some_and(|blocker| blocker.evidence == RECORDED_BLOCKER_EVIDENCE)
        });
        let publication = finalization.map(read_publication);
        let destination = read_destination(promotion, finalization.or(manual_intent));

        let blocked = |blocker: CookDeliveryBlocker| (CookDeliveryState::Blocked, Some(blocker));
        let (state, blocker) = if publication.as_ref().is_some_and(|p| p.published) {
            (
                CookDeliveryState::Published,
                recorded.and_then(|delivery| delivery.blocker.clone()),
            )
        } else if finalization.is_some_and(is_no_change_receipt) {
            (CookDeliveryState::NoChange, None)
        } else if let Some(resolved) = recorded
            .and_then(|recorded| recorded.blocker.clone())
            .filter(|blocker| blocker.code == CookDeliveryBlockerCode::ResolvedExternally)
        {
            // A task resolved outside the Cook outranks its candidate's own
            // gate verdict: there is nothing left to repair (#20209).
            blocked(resolved)
        } else if let Some(message) = promotion.and_then(promotion_environment_block) {
            blocked(CookDeliveryBlocker {
                code: CookDeliveryBlockerCode::Environment,
                message,
                paths: Vec::new(),
                next_action: None,
                cause: None,
                evidence: "/cook_delivery/artifacts/promotion".to_string(),
                target_move: None,
                output: None,
            })
        } else if matches!(
            promotion_status,
            Some(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
                    | AgentTaskPromotionStatus::Gate(GateVerdict::NoChangesGateFailed)
            )
        ) {
            blocked(gate_blocker(
                CookDeliveryBlockerCode::Gate(GateVerdict::GateFailed),
                &gates,
            ))
        } else if promotion_status
            == Some(AgentTaskPromotionStatus::Gate(
                GateVerdict::GateEnvironmentUnavailable,
            ))
        {
            blocked(gate_blocker(
                CookDeliveryBlockerCode::Gate(GateVerdict::GateEnvironmentUnavailable),
                &gates,
            ))
        } else if let Some(blocker) = recorded
            .and_then(|recorded| recorded.blocker.clone())
            .or_else(|| manual_failure.map(manual_failure_blocker))
            .or_else(|| finalization.and_then(finalization_blocker))
        {
            blocked(blocker)
        } else {
            let state = match promotion_status {
                Some(AgentTaskPromotionStatus::Applied) => CookDeliveryState::Verified,
                Some(
                    AgentTaskPromotionStatus::VerifiedNoChanges
                    | AgentTaskPromotionStatus::Gate(GateVerdict::NoChanges),
                ) => CookDeliveryState::NoChange,
                Some(AgentTaskPromotionStatus::VerificationPending) => CookDeliveryState::Applied,
                // Publication is only attempted after green gates.
                _ if publication.is_some() => CookDeliveryState::Verified,
                _ => CookDeliveryState::Applied,
            };
            (state, None)
        };

        let mut delivery = Self {
            state,
            candidate,
            destination,
            gates,
            publication,
            blocker,
        };
        if let Some(diagnostic) = promotion
            .and_then(super::gate_failure::first_rejecting_gate)
            .and_then(|(_, gate)| super::gate_failure::gate_transport_diagnostic(gate))
        {
            if let Some(blocker) = delivery.blocker.as_mut() {
                blocker.cause = Some("runner.lab_transport_failure".into());
                blocker.next_action =
                    super::gate_failure::transport_next_action(diagnostic).map(str::to_owned);
            }
        }
        Some(delivery)
    }

    /// What this delivery contributes to its run state and Cook status.
    ///
    /// Decided from [`Self::state`] and the blocker code alone, so every
    /// writer and reader agrees: an unverified (`applied`, `gate_environment_unavailable`)
    /// or rejected (`gate_failed`) candidate leaves its run recoverable; a
    /// verified or published one lets it succeed. Gate failures with and
    /// without a patch both report `gate_failed`-family Cook statuses; the
    /// no-patch one is the canonical `no_changes_gate_failed`.
    pub fn lifecycle(&self) -> CookDeliveryLifecycle {
        use CookDeliveryBlockerCode as Code;
        let recoverable = Some(RunExecutionState::CandidateRecoverable);
        let (run_state, cook_status) = match (self.state, self.blocker_code()) {
            (CookDeliveryState::Applied, _) if self.candidate.is_some() => (recoverable, None),
            (CookDeliveryState::Applied, _) => (None, None),
            (CookDeliveryState::Verified, _) => (Some(RunExecutionState::Succeeded), None),
            (CookDeliveryState::Published, _) => (
                Some(RunExecutionState::Succeeded),
                Some(match self.publication.as_ref() {
                    Some(p) if p.delivery.iter().any(|item| !item.is_delivered()) => {
                        CookStatus::SucceededPartial
                    }
                    Some(p) if p.draft => CookStatus::DraftPublished,
                    _ => CookStatus::ReviewReady,
                }),
            ),
            (CookDeliveryState::NoChange, _) => (None, None),
            (CookDeliveryState::Blocked, Some(Code::Gate(GateVerdict::GateFailed))) => (
                recoverable,
                Some(
                    match self.promotion()
                        == Some(AgentTaskPromotionStatus::Gate(
                            GateVerdict::NoChangesGateFailed,
                        )) {
                        true => CookStatus::Gate(GateVerdict::NoChangesGateFailed),
                        false => CookStatus::Gate(GateVerdict::GateFailed),
                    },
                ),
            ),
            (
                CookDeliveryState::Blocked,
                Some(Code::Gate(GateVerdict::GateEnvironmentUnavailable)),
            ) => (
                recoverable,
                Some(CookStatus::Gate(GateVerdict::GateEnvironmentUnavailable)),
            ),
            (
                CookDeliveryState::Blocked,
                Some(Code::ReviewFormIncomplete | Code::ReviewMissing | Code::FeedbackUnconsumed),
            ) => (recoverable, Some(CookStatus::CandidateRecoverable)),
            (CookDeliveryState::Blocked, Some(Code::Environment)) => {
                (recoverable, Some(CookStatus::BlockedEnvironment))
            }
            (CookDeliveryState::Blocked, Some(Code::ResolvedExternally)) => (
                Some(RunExecutionState::Succeeded),
                Some(CookStatus::Superseded),
            ),
            (CookDeliveryState::Blocked, Some(Code::PublishRefused)) => {
                (None, Some(CookStatus::FinalizationFailed))
            }
            (CookDeliveryState::Blocked, _) => (None, None),
        };
        CookDeliveryLifecycle {
            run_state,
            cook_status,
        }
    }

    /// Delivery settles the Cook independently of the attempt's execution:
    /// a rejected attempt can still retain its candidate for recovery.
    pub(crate) fn terminal_cook_outcome(
        &self,
        recorded: Option<&CookOutcome>,
    ) -> Option<(RunExecutionState, CookOutcome)> {
        let reported = self.lifecycle().cook_status;
        let (state, status) = match self.state {
            CookDeliveryState::Published => (RunExecutionState::Succeeded, reported?),
            CookDeliveryState::Blocked => (
                RunExecutionState::Failed,
                reported.or_else(|| {
                    self.blocker_code()
                        .map(CookDeliveryBlockerCode::cook_status)
                })?,
            ),
            _ => return None,
        };
        let stop_reason = (state == RunExecutionState::Failed)
            .then(|| {
                recorded
                    .filter(|outcome| outcome.status == Some(status))
                    .and_then(|outcome| outcome.stop_reason.clone())
                    .or_else(|| {
                        self.blocker
                            .as_ref()
                            .map(|blocker| homeboy_core::redaction::redact_string(&blocker.message))
                    })
            })
            .flatten();
        Some((
            state,
            CookOutcome {
                status: Some(status),
                exit_code: Some(i32::from(state == RunExecutionState::Failed)),
                stop_reason,
                agent_blocked_next_action: None,
            },
        ))
    }

    pub(crate) fn is_pending(&self) -> bool {
        matches!(
            self.state,
            CookDeliveryState::Applied | CookDeliveryState::Verified
        )
    }

    pub(crate) fn is_no_change(&self) -> bool {
        self.state == CookDeliveryState::NoChange
    }

    pub fn is_unverified(&self) -> bool {
        self.state == CookDeliveryState::Applied
            || matches!(
                self.blocker_code(),
                Some(
                    CookDeliveryBlockerCode::Environment
                        | CookDeliveryBlockerCode::Gate(GateVerdict::GateEnvironmentUnavailable)
                )
            )
    }

    pub fn blocker_code(&self) -> Option<CookDeliveryBlockerCode> {
        self.blocker.as_ref().map(|blocker| blocker.code)
    }

    /// The candidate's promotion status, when a promotion was recorded.
    pub fn promotion(&self) -> Option<AgentTaskPromotionStatus> {
        self.candidate.as_ref().map(|candidate| candidate.promotion)
    }

    /// The candidate is applied and waits for its gates to run
    /// (`verification_pending`), e.g. after a dependency rebase re-armed it.
    pub fn awaits_verification(&self) -> bool {
        self.promotion() == Some(AgentTaskPromotionStatus::VerificationPending)
    }

    /// The candidate commit the recorded gates passed on (`gated_sha`): the
    /// commit an operator may publish when the Cook did not publish it. At
    /// least one gate succeeded and none failed; deferred gates are allowed
    /// because landing still requires green CI on the PR head.
    pub fn gated_candidate_sha(&self) -> Option<&str> {
        let passed = self
            .gates
            .iter()
            .any(|gate| gate.state == AgentTaskGateStatus::Succeeded);
        let failed = self
            .gates
            .iter()
            .any(|gate| gate.state == AgentTaskGateStatus::Failed);
        if !passed || failed {
            return None;
        }
        let candidate = self.candidate.as_ref()?.candidate.as_ref()?;
        Some(candidate.candidate_sha.as_str())
    }

    /// A publication receipt was recorded, whatever it proves.
    pub fn has_publication_receipt(&self) -> bool {
        self.publication.is_some()
    }

    /// A pull request with a usable identity publishes the candidate.
    pub fn published(&self) -> bool {
        self.publication
            .as_ref()
            .is_some_and(|publication| publication.published)
    }

    /// The pull request URL the publication receipt recorded, at any of its
    /// historical paths, whether or not the receipt proves publication.
    pub fn pr_url(&self) -> Option<&str> {
        self.publication
            .as_ref()
            .and_then(|publication| publication.pr_url.as_deref())
    }
}

fn non_null(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| !value.is_null())
}

fn string_at(value: &Value, pointer: &str) -> Option<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Dry runs are not delivery, and an unknown status is not evidence.
fn promotion_status(promotion: &Value) -> Option<AgentTaskPromotionStatus> {
    let status: AgentTaskPromotionStatus =
        serde_json::from_value(promotion.get("status")?.clone()).ok()?;
    (status != AgentTaskPromotionStatus::DryRun).then_some(status)
}

fn read_candidate(
    promotion: &Value,
    status: AgentTaskPromotionStatus,
    checkpoint: Option<&Value>,
) -> CookDeliveryCandidate {
    // The first post-apply checkpoint keeps the candidate's identity when a
    // later report omits it.
    let identity = |pointer: &str| {
        string_at(promotion, pointer)
            .or_else(|| checkpoint.and_then(|checkpoint| string_at(checkpoint, pointer)))
    };
    let candidate: Option<AgentTaskCandidate> = promotion
        .get("candidate")
        .and_then(|candidate| serde_json::from_value(candidate.clone()).ok());
    let proves_application = |report: &Value| {
        report
            .pointer("/provenance/candidate")
            .is_some_and(|fingerprint| !fingerprint.is_null())
            && (report.pointer("/provenance/post_apply") == Some(&Value::Bool(true))
                || report.pointer("/provenance/resumed_post_apply_promotion")
                    == Some(&Value::Bool(true)))
    };
    let matching_checkpoint = checkpoint.is_some_and(|checkpoint| {
        proves_application(checkpoint)
            && checkpoint.get("candidate") == promotion.get("candidate")
            && destination_worktree(checkpoint) == destination_worktree(promotion)
            && string_at(checkpoint, "/target/path") == string_at(promotion, "/target/path")
    });
    let target_applied = can_have_applied(status)
        && candidate.is_some()
        && destination_worktree(promotion).is_some()
        && (proves_application(promotion) || matching_checkpoint);
    CookDeliveryCandidate {
        task_id: string_at(promotion, "/task_id"),
        promotion: status,
        candidate,
        verified_base: identity("/verified_base/sha"),
        target_applied,
    }
}

fn can_have_applied(status: AgentTaskPromotionStatus) -> bool {
    matches!(
        status,
        AgentTaskPromotionStatus::VerificationPending
            | AgentTaskPromotionStatus::Applied
            | AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
    )
}

fn destination_worktree(promotion: &Value) -> Option<String> {
    string_at(promotion, "/target/worktree").or_else(|| string_at(promotion, "/to_worktree"))
}

fn read_destination(
    promotion: Option<&Value>,
    publication: Option<&Value>,
) -> Option<CookDeliveryDestination> {
    let from_promotion =
        |pointer: &str| promotion.and_then(|promotion| string_at(promotion, pointer));
    let from_publication =
        |pointer: &str| publication.and_then(|publication| string_at(publication, pointer));
    let destination = CookDeliveryDestination {
        worktree: promotion.and_then(destination_worktree),
        path: from_promotion("/target/path").or_else(|| from_publication("/path")),
        branch: from_promotion("/target/branch").or_else(|| from_publication("/head")),
        head: from_promotion("/target/head"),
    };
    (destination
        != CookDeliveryDestination {
            worktree: None,
            path: None,
            branch: None,
            head: None,
        })
    .then_some(destination)
}

/// Detailed gate reports are authoritative; the normalized `gate_results`
/// view is read only when a report carries no detailed gates.
fn promotion_environment_block(promotion: &Value) -> Option<String> {
    promotion
        .get("deterministic_gates")?
        .as_array()?
        .iter()
        .find_map(|gate| {
            let gate = serde_json::from_value(gate.clone()).ok()?;
            crate::agent_task_cook_loop::gate_environment_block(&gate)
        })
}

fn read_gates(promotion: &Value) -> Vec<CookDeliveryGate> {
    promotion
        .get("deterministic_gates")
        .or_else(|| promotion.get("gate_results"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|gate| {
            let state = gate
                .get("status")
                .or_else(|| gate.get("state"))
                .and_then(Value::as_str)
                .and_then(gate_status)?;
            let proof_refs = ["/capture/stdout/sha256", "/capture/stderr/sha256"]
                .into_iter()
                .filter_map(|pointer| string_at(gate, pointer))
                .map(|sha| format!("sha256:{sha}"))
                .collect();
            Some(CookDeliveryGate {
                id: gate_name(gate),
                state,
                summary: super::gate_failure::workspace_mutation_summary(gate)
                    .or_else(|| string_at(gate, "/failure_evidence/summary"))
                    .or_else(|| string_at(gate, "/summary"))
                    .or_else(|| string_at(gate, "/message"))
                    .or_else(|| {
                        gate.get("lab_receipt")
                            .and_then(crate::agent_task_gate::lab_non_execution_cause)
                            .map(|cause| {
                                format!(
                                    "{cause}; {}",
                                    crate::agent_task_gate::NON_EXECUTION_NEXT_STEP
                                )
                            })
                    }),
                proof_refs,
                output: gate_failure_excerpt_from_value(gate),
            })
        })
        .collect()
}

/// Gate reports, normalized gate results and older fixtures spell the same
/// outcome differently.
fn gate_status(status: &str) -> Option<AgentTaskGateStatus> {
    match status {
        "passed" => Some(AgentTaskGateStatus::Succeeded),
        "failure" => Some(AgentTaskGateStatus::Failed),
        "blocked" => Some(AgentTaskGateStatus::Unavailable),
        status => serde_json::from_value(Value::String(status.to_string())).ok(),
    }
}

/// A production gate report is named by `id` and `command: Vec<String>`;
/// normalized results and older reports carry `name` or a string command
/// (#14735).
pub(super) fn gate_name(gate: &Value) -> Option<String> {
    string_at(gate, "/id")
        .or_else(|| string_at(gate, "/name"))
        .or_else(|| string_at(gate, "/failure_evidence/command"))
        .or_else(|| match gate.get("command")? {
            Value::String(command) => Some(command.clone()),
            Value::Array(parts) => {
                let joined = parts
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ");
                (!joined.is_empty()).then_some(joined)
            }
            _ => None,
        })
}

fn gate_blocker(code: CookDeliveryBlockerCode, gates: &[CookDeliveryGate]) -> CookDeliveryBlocker {
    let (gate_state, verb) = match code {
        CookDeliveryBlockerCode::Gate(GateVerdict::GateEnvironmentUnavailable) => {
            (AgentTaskGateStatus::Deferred, "deferred")
        }
        _ => (AgentTaskGateStatus::Failed, "failed"),
    };
    // A gate that never executed reads `unavailable`; it is deferred too.
    let gate = gates.iter().find(|gate| {
        gate.state == gate_state
            || (gate_state == AgentTaskGateStatus::Deferred
                && gate.state == AgentTaskGateStatus::Unavailable)
    });
    let named = gate.and_then(|gate| gate.id.as_deref());
    let summary = gate.and_then(|gate| gate.summary.as_deref());
    let message = match (named, summary, code) {
        (Some(id), Some(summary), _) => format!("deterministic gate `{id}` {verb}: {summary}"),
        (Some(id), None, CookDeliveryBlockerCode::Gate(GateVerdict::GateEnvironmentUnavailable)) => format!(
            "deterministic gate `{id}` deferred because no runner could execute it; the candidate is unverified"
        ),
        (Some(id), None, _) => format!("deterministic gate `{id}` failed"),
        (None, Some(summary), _) => summary.to_string(),
        (None, None, CookDeliveryBlockerCode::Gate(GateVerdict::GateEnvironmentUnavailable)) => {
            "deterministic gates deferred; the candidate is unverified".to_string()
        }
        (None, None, _) => "deterministic gates rejected the candidate".to_string(),
    };
    CookDeliveryBlocker {
        code,
        message,
        paths: Vec::new(),
        next_action: None,
        cause: None,
        evidence: "/cook_delivery/artifacts/promotion".to_string(),
        target_move: None,
        output: gate.and_then(|gate| gate.output.clone()),
    }
}

fn manual_failure_blocker(failure: &Value) -> CookDeliveryBlocker {
    CookDeliveryBlocker {
        code: CookDeliveryBlockerCode::PublishRefused,
        message: string_at(failure, "/error/message")
            .unwrap_or_else(|| "manual publication failed".to_string()),
        paths: Vec::new(),
        next_action: None,
        cause: string_at(failure, "/error/code"),
        evidence: "/cook_delivery/artifacts/manual/failure".to_string(),
        target_move: None,
        output: None,
    }
}

fn finalization_blocker(finalization: &Value) -> Option<CookDeliveryBlocker> {
    let status = finalization.get("status").and_then(Value::as_str)?;
    matches!(status, "failed" | "finalization_failed").then(|| CookDeliveryBlocker {
        code: CookDeliveryBlockerCode::PublishRefused,
        message: string_at(finalization, "/message")
            .unwrap_or_else(|| "Cook finalization failed after promotion.".to_string()),
        paths: Vec::new(),
        next_action: None,
        cause: string_at(finalization, "/code"),
        evidence: "/cook_delivery/artifacts/finalization".to_string(),
        target_move: None,
        output: None,
    })
}

fn is_no_change_receipt(finalization: &Value) -> bool {
    finalization.get("status").and_then(Value::as_str) == Some("intentional_no_change_finalized")
}

/// The publication a single `cook_finalization` receipt proves, for callers
/// that hold the receipt rather than the run metadata (a Cook report's
/// `finalization`). Every tolerated PR-identity path is read here.
pub fn publication_receipt(finalization: &Value) -> CookDeliveryPublication {
    read_publication(finalization)
}

fn read_publication(finalization: &Value) -> CookDeliveryPublication {
    // The receipt keeps its own status vocabulary; only a Cook publication
    // label marks it published.
    let status = string_at(finalization, "/status").unwrap_or_default();
    let cook_status = CookStatus::from_status(&status);
    // Receipts have recorded the PR identity at several paths. A malformed
    // field never hides a valid identity at another.
    let pr_number = ["/pr_number", "/pr/number"]
        .into_iter()
        .find_map(|pointer| {
            finalization
                .pointer(pointer)?
                .as_u64()
                .filter(|number| *number > 0)
        });
    let pr_url = ["/pr_url", "/pull_request_url", "/pr/url"]
        .into_iter()
        .find_map(|pointer| string_at(finalization, pointer));
    let receipt = cook_status.as_ref().is_some_and(CookStatus::is_published);
    // A partial delivery records the PR's own draft state; the label alone
    // does not say whether an existing ready PR was kept ready.
    let draft = finalization
        .get("pr_draft")
        .and_then(Value::as_bool)
        .unwrap_or(cook_status == Some(CookStatus::DraftPublished));
    let delivery = finalization
        .pointer("/review_dossier/delivery")
        .cloned()
        .and_then(|delivery| serde_json::from_value(delivery).ok())
        .unwrap_or_default();
    let published = receipt && (pr_number.is_some() || pr_url.is_some());
    let proof = &finalization["publication_proof"];
    let worktree_warning = string_at(proof, "/git_tracking/worktree_warning");
    let pushed_sha = string_at(proof, "/publication_sha")
        .or_else(|| string_at(proof, "/binding/remote_sha"))
        .or_else(|| string_at(proof, "/git_tracking/verified_remote_sha"));
    let revision = (|| {
        if !published {
            return None;
        }
        let target = &proof["target"];
        let verification_passed = crate::agent_task_finalization::finalization_gates(finalization)
            .and_then(|gates| {
                gates
                    .iter()
                    .map(homeboy_core::gate::HomeboyGateResult::deserialize)
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .ok()
            })
            .is_some_and(|gates| {
                crate::agent_task_finalization::validate_finalization_gates(&gates).is_ok()
            });
        Some(CookPublishedRevision {
            publication_sha: pushed_sha.clone()?,
            base: string_at(target, "/base")?,
            verified_base_sha: string_at(target, "/verified_base_sha")?,
            verification_passed,
            base_behind_by: target["publication_base_behind_by"].as_u64(),
            base_tip_sha: string_at(target, "/publication_base_sha"),
            base_move: crate::agent_task_finalization::PublicationBaseMove::of_target(target),
        })
    })();
    CookDeliveryPublication {
        published,
        draft,
        delivery,
        commit: string_at(proof, "/binding/candidate_sha")
            .or_else(|| string_at(proof, "/git_identity/commit_sha")),
        pushed_sha,
        worktree_warning,
        revision,
        pr_number,
        pr_url,
        status,
    }
}

/// Everything a delivery step borrows from its Cook spine attempt.
pub(super) struct CookDeliveryContext<'a, 'e> {
    pub store: &'a CookRecipeStore,
    pub lifecycle_store: &'a AgentTaskLifecycleStore,
    pub options: &'a CookRequest,
    pub side_effects: &'a mut CookSideEffects<'e>,
    pub observer: Option<&'a CookProgressObserver<'a>>,
    pub cook_id: &'a str,
    pub run_id: &'a str,
    pub attempt: u32,
    pub attempts: &'a mut Vec<AgentTaskCookAttemptReport>,
}

/// A step's result: hand the value to the next step, or end the Cook.
pub(super) type CookDeliveryStep<T> = ControlFlow<AgentTaskRunResult<AgentTaskCookReport>, T>;

impl<'a> CookDeliveryContext<'a, '_> {
    fn stores(&self) -> CookStores<'a> {
        CookStores {
            recipe: self.store,
            lifecycle: self.lifecycle_store,
        }
    }

    fn progress(&self, phase: &str, detail: Option<&str>) -> Result<()> {
        let (store, observer) = (self.lifecycle_store, self.observer);
        report_cook_progress(
            store,
            observer,
            self.cook_id,
            self.run_id,
            phase,
            self.attempt,
            detail,
        )
    }

    fn push_attempt(
        &mut self,
        record: &AgentTaskRunRecord,
        promotion: Option<AgentTaskPromotionReport>,
    ) {
        self.attempts.push(AgentTaskCookAttemptReport {
            attempt: self.attempt,
            run_id: self.run_id.to_string(),
            run_state: format!("{:?}", record.state()),
            promotion,
            feedback: None,
        });
    }

    /// End the Cook with this attempt's terminal report.
    fn report(
        &mut self,
        status: CookStatus,
        finalization: Option<Value>,
        stop_reason: Option<&str>,
        exit_code: i32,
    ) -> AgentTaskRunResult<AgentTaskCookReport> {
        self.stores().report(CookReportInput {
            cook_id: self.cook_id.to_string(),
            status,
            disposition: CookDisposition::Terminal,
            attempts: std::mem::take(self.attempts),
            finalization,
            stop_reason: stop_reason.map(str::to_string),
            exit_code,
            invocation_latest_run_id: Some(self.run_id),
        })
    }

    /// Finalize `promotion`. Red gates never reach the finalizer: the
    /// finalization gate rule is asked first, and its gate-failed refusal
    /// (also returned by finalization itself, e.g. after re-verifying on a
    /// moved target) ends the Cook as `gate_failed` naming the gate (#20241).
    fn finalize(
        &mut self,
        promotion: &AgentTaskPromotionReport,
    ) -> Result<CookDeliveryStep<Value>> {
        let latest = superseding_green_promotion(self.lifecycle_store, self.run_id, promotion)?;
        let promotion = latest.as_ref().unwrap_or(promotion);
        let refusal =
            crate::agent_task_finalization::validate_finalization_gates(&promotion.gate_results)
                .err()
                .filter(|refusal| {
                    CookDeliveryBlockerCode::of_error(refusal)
                        == Some(CookDeliveryBlockerCode::Gate(GateVerdict::GateFailed))
                });
        let error = match refusal {
            Some(refusal) => refusal,
            None => match (self.side_effects).finalize(
                self.lifecycle_store,
                self.options,
                self.run_id,
                promotion,
            ) {
                Ok(finalization) => return Ok(ControlFlow::Continue(finalization)),
                Err(error) => error,
            },
        };
        // A moved target's verdict is typed: a target that already contains
        // the candidate settles the Cook as superseded with the containing tip
        // as evidence (#20302); any other verdict is its blocker (#20389).
        if let Some(target_move) =
            crate::agent_task_finalization::TargetMoveRefusal::of_error(&error)
        {
            let code = CookDeliveryBlockerCode::of_error(&error);
            if code == Some(CookDeliveryBlockerCode::ResolvedExternally) {
                let resolution =
                    super::cook_external_resolution::ExternalResolution::CandidateOnBase {
                        base: target_move.branch,
                        base_sha: target_move.tip,
                        candidate_sha: target_move.candidate_sha,
                    };
                return super::cook_external_resolution::supersede(
                    self.stores(),
                    self.cook_id.to_string(),
                    self.run_id,
                    std::mem::take(self.attempts),
                    &resolution,
                )
                .map(ControlFlow::Break);
            }
            if let Some(code) = code {
                return self.blocked(code, error).map(ControlFlow::Break);
            }
        }
        // A refusal is decided from durable facts the next pass reads
        // unchanged: stop on it instead of re-running gates (#16441).
        if let Some(repair) = super::cook_pre_execution::environment_repair(&error) {
            let mut error = error;
            error.message = format!(
                "{}; repair the environment ({repair})",
                super::cook_gate_setup::redact_diagnostic_text(&error.message)
            );
            return self
                .blocked(CookDeliveryBlockerCode::Environment, error)
                .map(ControlFlow::Break);
        }
        match CookDeliveryBlockerCode::of_error(&error) {
            Some(code) => self.blocked(code, error).map(ControlFlow::Break),
            None => Err(error),
        }
    }

    /// Keep the delivery verdict and hand repairable blockers to the feedback queue.
    fn blocked(
        &mut self,
        code: CookDeliveryBlockerCode,
        error: Error,
    ) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
        // A red-gate refusal keeps its gates' output on the blocker (#20461).
        let output = crate::agent_task_finalization::red_gate_output_of(&error);
        let next_action = match code {
            CookDeliveryBlockerCode::FeedbackUnconsumed => {
                Some(super::cook_recovery::unconsumed_feedback_next_action(
                    self.lifecycle_store,
                    self.cook_id,
                ))
            }
            CookDeliveryBlockerCode::ReviewMissing | CookDeliveryBlockerCode::Environment => Some(
                error.details["next_action"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("homeboy agent-task recover {}", self.cook_id)),
            ),
            _ => None,
        };
        let blocker =
            CookDeliveryBlocker::from_target_move(&error).unwrap_or_else(|| CookDeliveryBlocker {
                code,
                message: error.message,
                paths: Vec::new(),
                next_action,
                cause: None,
                target_move: None,
                evidence: RECORDED_BLOCKER_EVIDENCE.to_string(),
                output,
            });
        let mut stop_reason = format!("{}: {}", code.as_str(), blocker.message);
        if code == CookDeliveryBlockerCode::Environment {
            stop_reason.push_str(&format!(
                "; then run `homeboy agent-task recover {}`",
                self.cook_id
            ));
        }
        let record = self
            .lifecycle_store
            .record_cook_delivery_blocker(self.run_id, blocker.clone())?;
        if blocker.recovery_step() == Some(super::CookRecoveryStep::RepairTarget) {
            match super::cook_feedback::submit_delivery_feedback(
                self.store,
                self.cook_id,
                &record,
                Some(&blocker),
                false,
            ) {
                Ok(receipt) if receipt["state"] == "queued" => {
                    return Ok(target_repair_pending(
                        self.stores(),
                        self.cook_id,
                        self.run_id,
                        std::mem::take(self.attempts),
                    ));
                }
                Ok(_) => {}
                Err(error) => homeboy_core::log_status!(
                    "agent-task",
                    "Could not queue target repair: {}",
                    error
                ),
            }
        }
        Ok(self.report(code.cook_status(), None, Some(&stop_reason), 1))
    }
}

/// The durable promotion that supersedes a red `promotion` this pass holds: a
/// regate that proved the same candidate green while this pass ran recorded
/// the latest verdict, and finalization reads that, not the first run's red
/// gates (#20461).
fn superseding_green_promotion(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    promotion: &AgentTaskPromotionReport,
) -> Result<Option<AgentTaskPromotionReport>> {
    if promotion.finalization_eligible() || promotion.candidate.is_none() {
        return Ok(None);
    }
    Ok(
        persisted_promotion_for_attempt_in_store(lifecycle_store, run_id)?.filter(|latest| {
            latest.candidate == promotion.candidate && latest.applied_with_passing_verdict()
        }),
    )
}

/// A finalization's status, and whether it published the candidate.
pub(super) fn publication_status(finalization: &Value) -> (CookStatus, bool) {
    let delivery = CookDelivery::project(
        &CookDeliveryArtifacts {
            finalization: Some(finalization.clone()),
            ..Default::default()
        },
        None,
    );
    let status = CookStatus::deserialize(&finalization["status"])
        .ok()
        .or_else(|| delivery.and_then(|delivery| delivery.lifecycle().cook_status))
        .unwrap_or(CookStatus::FinalizationFailed);
    let published = status.is_published();
    (status, published)
}

/// Apply the candidate and run its gates. Return the candidate verdict,
/// or end the Cook if another live owner holds the claim or promotion was rejected.
pub(super) fn ensure_verified(
    ctx: &mut CookDeliveryContext<'_, '_>,
    record: &AgentTaskRunRecord,
) -> Result<CookDeliveryStep<AgentTaskPromotionReport>> {
    let (lifecycle_store, options, observer) = (ctx.lifecycle_store, ctx.options, ctx.observer);
    let (cook_id, run_id, attempt) = (ctx.cook_id, ctx.run_id, ctx.attempt);
    // Gate dispatch boundary. Promotion is where the deterministic gates
    // run, and gates are the expensive half of the budget: five gates at
    // the default 30-minute timeout outlast the provider execution that
    // produced the candidate. Checked before dispatch so an expired budget
    // does not start a fresh multi-hour gate sweep.
    //
    // The provider's candidate is already durable at this point, so this
    // stops without discarding work: the Cook is recoverable by the normal
    // continuation route once the operator grants more budget.
    if let Some(deadline) = expired_cook_deadline() {
        ctx.push_attempt(record, None);
        let boundary = format!("attempt {attempt} could enter promotion and run its gates");
        let attempts = std::mem::take(ctx.attempts);
        let report = cook_deadline_report(
            ctx.stores(),
            cook_id.to_string(),
            attempts,
            run_id,
            &deadline,
            &boundary,
        );
        return Ok(ControlFlow::Break(report));
    }
    ctx.progress("promotion", None)?;
    // A regate the operator starts on an already-cancelled mission may
    // publish; a cancel that lands during this promotion ends it unpublished.
    let fenced_at_start = mission_fenced(lifecycle_store, cook_id);
    let promotion = match promote_with_gate_setup_retries(
        ctx.side_effects,
        lifecycle_store,
        options,
        run_id,
        |cause, retry, budget, delay| {
            let _ = report_cook_progress(
                lifecycle_store,
                observer,
                cook_id,
                run_id,
                "promotion",
                attempt,
                Some(&format!(
                    "{cause}; retrying promotion of the same candidate automatically ({retry} of {budget}) in {}s",
                    delay.as_secs(),
                )),
            );
        },
    ) {
        Ok(report) => report,
        Err(error) if promotion_claim_held_by_live_owner(lifecycle_store, run_id, &error) => {
            // Another live owner holds the exactly-once promotion claim and
            // is still running the gates. It owns the outcome and its
            // terminal notification; this pass must not record a
            // controller failure or declare the Cook terminal (#15472).
            ctx.push_attempt(record, None);
            return Ok(ControlFlow::Break(ctx.stores().report(CookReportInput {
                cook_id: cook_id.to_string(),
                status: CookStatus::InFlight,
                disposition: CookDisposition::InFlight,
                attempts: std::mem::take(ctx.attempts),
                finalization: None,
                stop_reason: Some(format!(
                    "promotion is in progress under its live owner; watch with `homeboy agent-task status {run_id}`"
                )),
                exit_code: 0,
                invocation_latest_run_id: Some(run_id),
            })));
        }
        Err(error) => {
            ctx.push_attempt(record, None);
            let selection_required = error.details["selection_required"] == Value::Bool(true);
            let base_stop = super::cook_test_baseline::stop_status(&error.details);
            let diagnostic = bounded_error_diagnostic(&error);
            let stop_reason = if selection_required {
                "Cook found distinct canonical patch candidates. Select one of the exact commands in failure_context before promotion.".to_string()
            } else {
                let cause = diagnostic["deepest_cause"]["message"]
                    .as_str()
                    .or_else(|| diagnostic["message"].as_str())
                    .unwrap_or("no diagnostic available");
                if base_stop.is_some() {
                    super::cook_pre_execution::cook_stop_reason(
                        "Promotion stopped during base test comparison",
                        cause,
                        &super::cook_pre_execution::cook_failure_next_action(&error, cook_id),
                    )
                } else {
                    let preflight = cook_recovery_command_with_prefix(
                        &cook_recovery_command_prefix_for_record(record),
                        &["recover", run_id, "--preflight"],
                    );
                    format!(
                        "Promotion failed: {cause}. Cook retained this attempt and its artifacts. See failure_context for recovery, or check admission with `{preflight}`."
                    )
                }
            };
            agent_task_lifecycle::record_cook_controller_failure_in_store(
                lifecycle_store,
                run_id,
                &diagnostic,
            )?;
            let status = base_stop.unwrap_or(if selection_required {
                CookStatus::SelectionRequired
            } else {
                CookStatus::DurableFailure
            });
            let mut report = ctx.report(status, None, Some(&stop_reason), 1);
            if base_stop.is_some() {
                report.value.terminal_phase = Some("promotion".to_string());
                report.value.terminal_failure_classification =
                    error.details["classification"].as_str().map(str::to_owned);
            }
            return Ok(ControlFlow::Break(report));
        }
    };
    if super::cook_gate_setup::promotion_cancel_requested(lifecycle_store, run_id)
        || (!fenced_at_start && mission_fenced(lifecycle_store, cook_id))
    {
        ctx.push_attempt(record, Some(promotion));
        let report = ctx.report(
            CookStatus::Cancelled,
            None,
            Some("Cook was cancelled during promotion; its candidate is preserved and was not published"),
            1,
        );
        return Ok(ControlFlow::Break(report));
    }
    Ok(ControlFlow::Continue(promotion))
}

/// Deliver the already-gated commit without entering PR finalization.
pub(super) fn deliver_local_candidate(
    store: &AgentTaskLifecycleStore,
    cook: &str,
    run: &str,
    promotion: &AgentTaskPromotionReport,
) -> Result<&'static str> {
    use crate::agent_task_promotion::local_delivery::{advance, LocalDelivery};

    let Some(delivery) = advance(promotion, cook) else {
        return Ok("deterministic gates completed green; no local branch to advance; --no-finalize skipped publication");
    };
    let reason = match delivery {
        LocalDelivery::Applied => "deterministic gates completed green; advanced the local destination without PR finalization",
        LocalDelivery::Refused(_) => "deterministic gates completed green; local fast-forward refused; see candidate status for the reason and apply command",
    };
    let delivery = serde_json::to_value(delivery).expect("local delivery receipt serializes");
    agent_task_lifecycle::record_cook_delivery(store, run, |_, draft, _| {
        draft.artifacts.local_delivery = Some(delivery.clone());
        Some(agent_task_lifecycle::CookDeliveryCommit::FollowDelivery)
    })?;
    Ok(reason)
}

pub(super) fn target_repair_pending(
    stores: CookStores<'_>,
    cook_id: &str,
    run_id: &str,
    attempts: Vec<AgentTaskCookAttemptReport>,
) -> AgentTaskRunResult<AgentTaskCookReport> {
    stores.report(CookReportInput {
        cook_id: cook_id.to_string(),
        status: CookStatus::InFlight,
        disposition: CookDisposition::InFlight,
        attempts,
        finalization: None,
        stop_reason: Some("target repair queued".into()),
        exit_code: 0,
        invocation_latest_run_id: Some(run_id),
    })
}

pub(super) fn ensure_published(
    ctx: &mut CookDeliveryContext<'_, '_>,
    promotion: AgentTaskPromotionReport,
) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
    let (lifecycle_store, options) = (ctx.lifecycle_store, ctx.options);
    let run_id = ctx.run_id;
    if options.finalization.no_finalize {
        use crate::agent_task_feedback::refuse_unconsumed_feedback;
        let latest = superseding_green_promotion(lifecycle_store, run_id, &promotion)?;
        let reason =
            refuse_unconsumed_feedback(lifecycle_store, ctx.cook_id, run_id).and_then(|()| {
                deliver_local_candidate(
                    lifecycle_store,
                    ctx.cook_id,
                    run_id,
                    latest.as_ref().unwrap_or(&promotion),
                )
            });
        let reason = match reason {
            Ok(reason) => reason,
            Err(error)
                if CookDeliveryBlockerCode::of_error(&error)
                    == Some(CookDeliveryBlockerCode::FeedbackUnconsumed) =>
            {
                return ctx.blocked(CookDeliveryBlockerCode::FeedbackUnconsumed, error);
            }
            Err(error) => return Err(error),
        };
        return Ok(ctx.report(CookStatus::GreenNoFinalize, None, Some(reason), 0));
    }
    ctx.progress("finalization", None)?;
    let finalization = match ctx.finalize(&promotion) {
        Ok(ControlFlow::Continue(finalization)) => finalization,
        Ok(ControlFlow::Break(report)) => return Ok(report),
        Err(error) if error.message.contains("awaiting_acceptance") => {
            return Ok(ctx.report(
                CookStatus::AwaitingAcceptance,
                Some(serde_json::json!({
                    "status": "awaiting_acceptance",
                    "reason": error.message,
                    "run_id": run_id,
                    "status_command": cook_recovery_command_in_store(
                        lifecycle_store,
                        run_id,
                        &["status", run_id, "--full"],
                    ),
                })),
                Some(
                    "deterministic gates passed; an independent acceptance verdict \
     is required before PR finalization",
                ),
                1,
            ));
        }
        Err(error) => return Err(error),
    };
    let (final_status, published) = publication_status(&finalization);
    let stop_reason = (final_status == CookStatus::Gate(GateVerdict::NoChanges)).then_some(
        "cook completed provider execution and gates, but finalization found no changed files; task likely still requires review or retry",
    );
    let exit_code = if published { 0 } else { 1 };
    Ok(ctx.report(final_status, Some(finalization), stop_reason, exit_code))
}

/// Publish an existing candidate accepted by a verified no-change review.
/// A published outcome reports `published_status` when set.
pub(super) fn publish_accepted(
    ctx: &mut CookDeliveryContext<'_, '_>,
    promotion: &AgentTaskPromotionReport,
    detail: &str,
    published_status: Option<CookStatus>,
    stop_reason: Option<&str>,
) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
    ctx.progress("finalization", Some(detail))?;
    let finalization = match ctx.finalize(promotion)? {
        ControlFlow::Continue(finalization) => finalization,
        ControlFlow::Break(report) => return Ok(report),
    };
    let (final_status, published) = publication_status(&finalization);
    let status = published_status
        .filter(|_| published)
        .unwrap_or(final_status);
    let exit_code = if published { 0 } else { 1 };
    Ok(ctx.report(status, Some(finalization), stop_reason, exit_code))
}

#[cfg(test)]
#[path = "cook_delivery_tests.rs"]
mod tests;

#[cfg(test)]
mod step_tests {
    #[test]
    fn unknown_receipt_status_is_an_unpublished_finalization_failure() {
        assert_eq!(
            super::publication_status(&serde_json::json!({"status": "future_label"})),
            (super::CookStatus::FinalizationFailed, false)
        );
    }

    use super::super::cook::tests::{compile_options, promotion};
    use super::*;

    /// `--no-finalize` ends a green Cook before any publication effect.
    #[test]
    fn ensure_published_honors_no_finalize_without_finalizing() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = CookRecipeStore::from_current_data_root().expect("recipe store");
            let lifecycle_store =
                AgentTaskLifecycleStore::from_environment().expect("lifecycle store");
            let options = compile_options("delivery-no-finalize");
            assert!(options.finalization.no_finalize);
            let mut side_effects = CookSideEffects::for_test(
                |_, _, _| unreachable!("publication does not promote"),
                |_, _, _, _| unreachable!("no-finalize must not finalize"),
            );
            let mut attempts = Vec::new();
            let run_id = options.identity.initial_run_id.clone();
            agent_task_lifecycle::submit_plan(&options.identity.initial_plan, Some(&run_id))
                .expect("delivery attempt");

            let report = ensure_published(
                &mut CookDeliveryContext {
                    store: &store,
                    lifecycle_store: &lifecycle_store,
                    options: &options,
                    side_effects: &mut side_effects,
                    observer: None,
                    cook_id: &options.identity.cook_id,
                    run_id: &run_id,
                    attempt: 1,
                    attempts: &mut attempts,
                },
                promotion(&run_id),
            )
            .expect("no-finalize publication");

            assert_eq!(report.value.status.as_str(), "green_no_finalize");
            assert_eq!(report.exit_code, 0);
            assert!(report.value.finalization.is_none());
        });
    }

    #[test]
    fn local_delivery_advances_staged_candidate_and_records_refusals() {
        homeboy_core::test_support::with_isolated_home(|home| {
            use homeboy_test_support::git::output;

            let repo = home.path().join("destination");
            std::fs::create_dir(&repo).unwrap();
            let git = |args: &[&str]| output(&repo, args);
            git(&["init", "-b", "destination"]);
            git(&["config", "user.name", "Test"]);
            git(&["config", "user.email", "test@example.com"]);
            git(&["commit", "--allow-empty", "-m", "base"]);
            let base = git(&["rev-parse", "HEAD"]);
            std::fs::write(repo.join("candidate"), "gated").unwrap();
            git(&["add", "candidate"]);
            let tree = git(&["write-tree"]);
            let sha = git(&["commit-tree", &tree, "-p", &base, "-m", "candidate"]);

            let store = AgentTaskLifecycleStore::from_environment().unwrap();
            let run = "local-delivery-attempt";
            let mut report = promotion(run);
            report.target.path = Some(repo.display().to_string());
            report.target.branch = Some("destination".to_string());
            report.candidate = Some(AgentTaskCandidate {
                base_sha: base.clone(),
                candidate_sha: sha.clone(),
                tree_sha: tree,
                excluded_dependency_paths: 0,
            });
            let mut record = AgentTaskRunRecord::new_queued(
                run.to_string(),
                "plan".to_string(),
                store.controller_plan_path(run).display().to_string(),
                "2026-11-30T00:00:00Z".to_string(),
            );
            crate::agent_task_service::set_cook_delivery_artifact_for_test(
                record.cook_delivery_for_test(),
                "/promotion",
                serde_json::to_value(&report).unwrap(),
            );
            store.write_record(&record).unwrap();
            let deliver = || {
                deliver_local_candidate(&store, "local-delivery", run, &report).unwrap();
                let record = store.read_record(run).unwrap();
                let artifacts = record.cook_delivery().artifacts();
                artifacts.local_delivery.clone().unwrap()
            };

            std::fs::write(repo.join("candidate"), "operator edit").unwrap();
            assert_eq!(
                deliver(),
                serde_json::json!({"status": "refused", "reason": "dirty_worktree"})
            );
            assert_eq!(git(&["rev-parse", "HEAD"]), base);
            assert_eq!(
                std::fs::read_to_string(repo.join("candidate")).unwrap(),
                "operator edit"
            );
            git(&["checkout", "--", "candidate"]);

            assert_eq!(deliver(), serde_json::json!({"status": "applied"}));
            assert_eq!(git(&["rev-parse", "refs/heads/destination"]), sha);
            assert!(git(&["status", "--porcelain"]).is_empty());

            git(&["reset", "--hard", &base]);
            git(&["commit", "--allow-empty", "-m", "diverged"]);
            let diverged = git(&["rev-parse", "HEAD"]);
            assert_eq!(
                deliver(),
                serde_json::json!({"status": "refused", "reason": "diverged_branch"})
            );
            assert_eq!(git(&["rev-parse", "HEAD"]), diverged);
        });
    }

    /// Feedback recorded after the attempt was dispatched never reached its
    /// provider, so its green candidate must not publish as the result (#19591).
    #[test]
    fn ensure_published_refuses_while_operator_feedback_is_pending() {
        use crate::agent_task_finalization::tests::{
            finalize_moved_target_fixture, moved_target_fixture,
        };

        for during_reverification in [false, true] {
            homeboy_core::test_support::with_isolated_home(|home| {
                let store = CookRecipeStore::from_current_data_root().expect("recipe store");
                let lifecycle_store =
                    AgentTaskLifecycleStore::from_environment().expect("lifecycle store");
                let mut options = compile_options("delivery-pending-feedback");
                let (repo, origin, candidate) = moved_target_fixture();
                let mut promotion = promotion(&options.identity.initial_run_id);
                promotion.candidate = Some(candidate.clone());
                options.finalization.no_finalize = false;
                let cook_id = options.identity.cook_id.clone();
                let run_id = options.identity.initial_run_id.clone();
                let mut record = crate::agent_task_lifecycle::AgentTaskRunRecord::new_queued(
                    run_id.clone(),
                    "plan".to_string(),
                    lifecycle_store
                        .controller_plan_path(&run_id)
                        .display()
                        .to_string(),
                    "2026-11-30T00:00:00Z".to_string(),
                );
                *record.metadata_for_test() = serde_json::json!({});
                record.set_cook_id_for_test(&cook_id);
                crate::agent_task_service::set_cook_delivery_artifact_for_test(
                    record.cook_delivery_for_test(),
                    "/promotion",
                    serde_json::to_value(&promotion).expect("promotion"),
                );
                lifecycle_store
                    .write_record(&record)
                    .expect("attempt record");
                let submit_feedback = || {
                    crate::agent_task_feedback::CookFeedbackStore::new(lifecycle_store.data_root())
                        .submit(
                            &cook_id,
                            &candidate.candidate_sha,
                            "reviewer",
                            "cli",
                            "Merge origin/main into this branch",
                            "feedback-merge-main",
                        )
                        .expect("feedback");
                };
                let first = home.path().join("first-gate-started");
                let second = home.path().join("second-gate-started");
                let release = home.path().join("feedback-submitted");
                let quote = |path: &std::path::Path| {
                    homeboy_core::error::posix_quote_arg(&path.to_string_lossy())
                };
                let gates = [
                format!("sh -c {}", homeboy_core::error::posix_quote_arg(&format!(
                    "touch {}; i=0; until test -f {}; do i=$((i+1)); test $i -lt 300 || exit 1; sleep 0.1; done",
                    quote(&first), quote(&release),
                ))),
                format!("touch {}", quote(&second)),
            ];
                let mut side_effects = CookSideEffects::for_test(
                    |_, _, _| unreachable!("publication does not promote"),
                    |store, _, run_id, _| {
                        finalize_moved_target_fixture(
                            store,
                            run_id,
                            repo.path(),
                            &candidate,
                            &gates,
                        )
                        .map(|report| serde_json::to_value(report).unwrap())
                    },
                );
                let mut attempts = Vec::new();

                let report = std::thread::scope(|scope| {
                    if during_reverification {
                        scope.spawn(|| {
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(30);
                            while !first.exists() {
                                assert!(
                                    std::time::Instant::now() < deadline,
                                    "reverification did not start"
                                );
                                std::thread::sleep(std::time::Duration::from_millis(20));
                            }
                            submit_feedback();
                            std::fs::write(&release, "").unwrap();
                        });
                    } else {
                        submit_feedback();
                    }
                    ensure_published(
                        &mut CookDeliveryContext {
                            store: &store,
                            lifecycle_store: &lifecycle_store,
                            options: &options,
                            side_effects: &mut side_effects,
                            observer: None,
                            cook_id: &cook_id,
                            run_id: &run_id,
                            attempt: 1,
                            attempts: &mut attempts,
                        },
                        promotion,
                    )
                    .expect("refused publication")
                });

                assert_eq!(first.exists(), during_reverification);
                assert!(!second.exists(), "feedback must stop later gates");
                assert!(!homeboy_test_support::git::GitFixture::new(origin.path())
                    .execute(&["show-ref", "--verify", "refs/heads/feature"])
                    .status
                    .success());

                assert_eq!(report.value.status, CookStatus::CandidateRecoverable);
                assert_eq!(report.exit_code, 1);
                assert!(report.value.finalization.is_none());
                let delivery = lifecycle_store
                    .read_record(&run_id)
                    .expect("record")
                    .cook_delivery()
                    .delivery()
                    .expect("delivery");
                let blocker = delivery.blocker.expect("blocker");
                assert_eq!(blocker.code, CookDeliveryBlockerCode::FeedbackUnconsumed);
                assert!(
                    blocker
                        .message
                        .contains("feedback `feedback-merge-main` not consumed by any attempt"),
                    "{}",
                    blocker.message
                );
                assert!(blocker
                    .next_action
                    .as_deref()
                    .is_some_and(|action| action.starts_with("homeboy agent-task")));
            });
        }
    }
}
