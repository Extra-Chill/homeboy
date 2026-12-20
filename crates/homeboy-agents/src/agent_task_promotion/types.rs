use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent_task_gate::{AgentTaskGateReport, AgentTaskGateStatus, VerifyGateOptions};
use homeboy_core::command_invocation::CommandInvocation;
use homeboy_core::cook_status::GateVerdict;
use homeboy_core::gate::{HomeboyGateResult, HomeboyGateVisibility};
use homeboy_core::git::output_allow_empty;
use homeboy_core::repository_integrity::RepositoryIntegrityEvidence;
use homeboy_core::stream_capture::StreamCaptureMetadata;

pub const AGENT_TASK_PROMOTION_REPORT_SCHEMA: &str = "homeboy/agent-task-promotion-report/v1";

/// A fully resolved promotion input.
///
/// This is the durable shape: `AgentTaskPromotionJob` persists it under
/// `homeboy/agent-task-promotion-job/v1`, so a recovered job never reparses
/// operator argv or reselects an aggregate candidate. It is also what the
/// in-process promotion path takes, so there is one field group and one
/// serialized shape rather than two that must be kept in step by hand.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPromotionRequest {
    pub source: String,
    pub source_run_id: Option<String>,
    pub source_path: Option<PathBuf>,
    pub source_worktree_path: Option<PathBuf>,
    pub to_worktree: String,
    pub base_ref: Option<String>,
    /// Immutable task workspace base captured before provider dispatch. This is
    /// required when recovering agent-created commits so promotion never picks
    /// up commits that were already present in a reused workspace.
    pub task_base_sha: Option<String>,
    /// An immutable commit selected by a controller-owned candidate adoption.
    /// When present promotion derives the patch from this revision rather than
    /// the source workspace's current HEAD.
    pub candidate_ref: Option<String>,
    pub task_id: Option<String>,
    pub artifact_id: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    /// Deterministic verification gates.
    #[serde(default)]
    pub gates: VerifyGateOptions,
    pub provider_invocation: Option<CommandInvocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_integrity_evidence: Option<RepositoryIntegrityEvidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskPromotionReport {
    #[serde(default = "promotion_report_schema")]
    pub schema: String,
    pub status: AgentTaskPromotionStatus,
    pub source: AgentTaskPromotionSource,
    pub to_worktree: String,
    pub target: AgentTaskPromotionTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_ref: Option<String>,
    pub candidate: Option<crate::agent_task::AgentTaskCandidate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command_evidence: Vec<AgentTaskPromotionCommandReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deterministic_gates: Vec<AgentTaskGateReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_results: Vec<HomeboyGateResult>,
    /// Declared base branch snapshot captured immediately before promotion gates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_base: Option<AgentTaskPromotionVerifiedBase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_integrity_evidence: Option<RepositoryIntegrityEvidence>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub provenance: Value,
    pub operator_notification: AgentTaskPromotionNotification,
}

/// The single durable projection of deterministic gate evidence for a promoted
/// candidate. Detailed gate reports are authoritative; `gate_results` and the
/// promotion status are compatibility views derived from them.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentTaskPromotionGateOutcome {
    pub status: AgentTaskPromotionStatus,
    pub gate_results: Vec<HomeboyGateResult>,
}

impl AgentTaskPromotionReport {
    /// Whether the report can cross the finalization boundary. Every gate must
    /// pass on the candidate; a gate the base also fails is baseline-red
    /// evidence, not verification (#19943).
    pub fn finalization_eligible(&self) -> bool {
        !self.deterministic_gates.is_empty() && self.finalization_blocking_gates().next().is_none()
    }

    /// Whether this report is an already-applied candidate carrying a passing
    /// verdict: the one rule both recovery step selection and the publication
    /// guard apply, so they cannot disagree about what may publish (#17508).
    pub fn applied_with_passing_verdict(&self) -> bool {
        matches!(
            self.status,
            AgentTaskPromotionStatus::Applied
                | AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
        ) && self.finalization_eligible()
    }

    /// Gates that keep the report from crossing the finalization boundary,
    /// using the same per-gate rule as [`Self::finalization_eligible`].
    pub fn finalization_blocking_gates(&self) -> impl Iterator<Item = &AgentTaskGateReport> {
        self.deterministic_gates
            .iter()
            .filter(|gate| !gate_finalization_eligible(gate))
    }

    /// Explicit operator evidence may waive infrastructure failures, including
    /// typed Lab transport non-execution, but never a code verdict or timeout.
    pub(crate) fn infrastructure_only_blocking_gates(&self) -> bool {
        let mut blocking = self.finalization_blocking_gates().peekable();
        blocking.peek().is_some()
            && blocking.all(|gate| {
                gate.environment_unavailable()
                    || (gate.status == AgentTaskGateStatus::Unavailable
                        && gate.termination
                            == crate::agent_task_gate::AgentTaskGateTermination::Completed
                        && gate.lab_transport_non_execution())
            })
    }

    /// Inherited failures that still block finalization (#19943).
    pub fn baseline_red_gates(&self) -> impl Iterator<Item = &AgentTaskGateReport> {
        self.finalization_blocking_gates().filter(|gate| {
            gate.status == AgentTaskGateStatus::AcceptedInheritedFailure
                && matches_baseline_failure(gate)
        })
    }

    /// Whether the only gates keeping this applied candidate from publishing
    /// also fail on the immutable base. Re-running the same declared gates can
    /// only reproduce that verdict (#20291): delivery, status and recovery all
    /// read this one answer.
    pub fn blocked_only_by_baseline_red(&self) -> bool {
        let mut blocking = self.finalization_blocking_gates().peekable();
        blocking.peek().is_some()
            && blocking.all(|gate| self.baseline_red_gates().any(|red| std::ptr::eq(red, gate)))
    }

    pub fn gate_outcome(&self) -> AgentTaskPromotionGateOutcome {
        let gate_results = self
            .deterministic_gates
            .iter()
            .cloned()
            .map(HomeboyGateResult::from)
            .collect::<Vec<_>>();
        let all_gates_passed = self.finalization_eligible();
        // Gates that never executed (a stalled setup, #17423) leave the
        // candidate unverified, not rejected.
        let only_unexecuted_gates_block = self.finalization_blocking_gates().all(|gate| {
            matches!(
                gate.status,
                AgentTaskGateStatus::Deferred
                    | AgentTaskGateStatus::Unavailable
                    | AgentTaskGateStatus::Skipped
            )
        }) && self.deterministic_gates.iter().any(|gate| {
            matches!(
                gate.status,
                AgentTaskGateStatus::Deferred | AgentTaskGateStatus::Unavailable
            )
        });
        let status = match self.status {
            AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
            | AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
            | AgentTaskPromotionStatus::VerificationPending
                if all_gates_passed =>
            {
                AgentTaskPromotionStatus::Applied
            }
            AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
                if only_unexecuted_gates_block =>
            {
                AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
            }
            AgentTaskPromotionStatus::Gate(GateVerdict::NoChangesGateFailed)
                if all_gates_passed =>
            {
                AgentTaskPromotionStatus::VerifiedNoChanges
            }
            status => status,
        };
        AgentTaskPromotionGateOutcome {
            status,
            gate_results,
        }
    }

    /// Rebuild compatibility fields from the authoritative detailed reports
    /// before a report crosses a durable boundary.
    pub fn normalize_gate_outcome(&mut self) {
        // A stalled gate setup is an infrastructure fault, never a gate
        // verdict, including in reports persisted before it was classified.
        for gate in &mut self.deterministic_gates {
            gate.reclassify_setup_stall();
            gate.reclassify_lab_transport_failure();
        }
        let outcome = self.gate_outcome();
        let status_changed = self.status != outcome.status;
        self.status = outcome.status;
        self.gate_results = outcome.gate_results;
        if status_changed {
            self.operator_notification = super::promote::promotion_notification_with_gate_summary(
                self.status,
                &self.target,
                &self.deterministic_gates,
            );
        }
    }

    /// A reviewer-visible command needs its own durable successful receipt on
    /// the immutable candidate, not another receipt for the same command.
    pub(crate) fn visible_successful_candidate_gates(
        &self,
    ) -> impl Iterator<Item = &AgentTaskGateReport> {
        let applied = matches!(
            self.gate_outcome().status,
            AgentTaskPromotionStatus::Applied | AgentTaskPromotionStatus::VerifiedNoChanges
        );
        self.deterministic_gates.iter().filter(move |gate| {
            applied
                && gate.visibility == HomeboyGateVisibility::Visible
                && gate_finalization_eligible(gate)
                && self.gate_candidate_identity_matches(gate)
        })
    }

    /// Visible gates on the published candidate that failed and reproduced the
    /// same failure on the recorded base (#19642).
    pub(crate) fn visible_inherited_failure_candidate_gates(
        &self,
    ) -> impl Iterator<Item = &AgentTaskGateReport> {
        self.deterministic_gates.iter().filter(move |gate| {
            gate.visibility == HomeboyGateVisibility::Visible
                && gate.status == AgentTaskGateStatus::AcceptedInheritedFailure
                && self.gate_candidate_identity_matches(gate)
        })
    }

    /// A command that explicitly reports no passed tests cannot prove a repro.
    pub fn has_visible_passed_gate_for_command(&self, command: &str) -> bool {
        use homeboy_engine_primitives::test_execution::TestExecutionOutcome;
        self.visible_successful_candidate_gates().any(|gate| {
            gate.invocation()
                .is_ok_and(|invocation| invocation.reviewer_command() == command)
                && matches!(
                    gate.test_evidence().outcome,
                    None | Some(TestExecutionOutcome::Passed)
                )
        })
    }

    fn gate_candidate_identity_matches(&self, gate: &AgentTaskGateReport) -> bool {
        let Some(candidate) = gate.candidate_checkout.as_ref() else {
            return false;
        };
        let Some(recorded) = self.provenance.get("candidate_checkout") else {
            return false;
        };
        if serde_json::to_value(candidate).ok().as_ref() != Some(recorded) {
            return false;
        }
        let Some(adopted) = self
            .provenance
            .pointer("/adoption/candidate_ref")
            .and_then(Value::as_str)
        else {
            return true;
        };
        // Gate verification runs from an immutable commit-tree checkout, whose
        // synthetic commit differs from the adopted source revision. Bind the
        // adoption to the original candidate fingerprint instead.
        let candidate_head = self
            .provenance
            .pointer("/candidate/fingerprint/head")
            .and_then(Value::as_str);
        // Native direct promotion applies the authenticated source patch to the
        // destination worktree without changing its base commit. Provider-backed
        // promotion may instead advance HEAD to the adopted revision.
        candidate_head == Some(adopted)
            || candidate_head
                == self
                    .provenance
                    .pointer("/adoption/candidate_base")
                    .and_then(Value::as_str)
            || candidate_head
                == self
                    .provenance
                    .pointer("/historical_task_base")
                    .and_then(Value::as_str)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPromotionVerifiedBase {
    pub base: String,
    pub sha: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskPromotionStatus {
    DryRun,
    /// The provider applied the patch and its target is durable, but verification
    /// has not completed. Retrying must resume verification, not apply again.
    VerificationPending,
    Applied,
    /// A provider produced no patch, but the pinned candidate workspace passed
    /// every declared deterministic verification gate.
    VerifiedNoChanges,
    /// The shared gate verdict. `GateEnvironmentUnavailable` means at least
    /// one declared deterministic gate deferred rather than executing and none
    /// of the remaining gates failed: control-plane evidence, not a verdict on
    /// the candidate, so a run whose gates could not execute is never
    /// classified as rejected (#14731). `NoChangesGateFailed` keeps a no-patch
    /// candidate that failed verification available for repair.
    #[serde(untagged)]
    Gate(GateVerdict),
}

impl AgentTaskPromotionStatus {
    /// Whether a patch was actually promoted into the target worktree for this
    /// status (true for clean applies, gate-failed applies, and gate-deferred
    /// applies — the patch reached the destination in all three).
    pub fn patch_promoted(self) -> bool {
        matches!(
            self,
            Self::VerificationPending
                | Self::Applied
                | Self::Gate(GateVerdict::GateFailed | GateVerdict::GateEnvironmentUnavailable)
        )
    }

    /// Whether deterministic gates failed after the patch was promoted.
    /// `GateEnvironmentUnavailable` is deliberately excluded: a gate that could not execute
    /// did not fail, and callers that gate retry/differential-baseline
    /// behavior on "did a gate fail" must not run that behavior for evidence
    /// that was never produced (#14731).
    pub fn gate_failed(self) -> bool {
        matches!(self, Self::Gate(GateVerdict::GateFailed))
    }

    /// Whether at least one declared gate deferred instead of executing, with
    /// no gate failure alongside it.
    pub fn gate_deferred(self) -> bool {
        matches!(self, Self::Gate(GateVerdict::GateEnvironmentUnavailable))
    }

    /// Whether the patch reached its destination without a passing verdict:
    /// its gates failed, deferred (never judged the candidate), or did not
    /// complete. These are exactly the states replacement verification of the
    /// already-applied candidate accepts (#17494).
    pub fn applied_without_passing_verdict(self) -> bool {
        matches!(
            self,
            Self::VerificationPending
                | Self::Gate(GateVerdict::GateFailed | GateVerdict::GateEnvironmentUnavailable)
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPromotionSource {
    pub kind: String,
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPromotionTarget {
    pub worktree: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPromotionCommandReport {
    pub command: Vec<String>,
    pub exit_code: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    /// Per-stream truncation metadata describing the retained-byte bound applied
    /// to `stdout`/`stderr`. Skipped when both streams fit within the cap so the
    /// historical serialized shape is preserved (#5077).
    #[serde(
        default,
        skip_serializing_if = "AgentTaskPromotionCommandCapture::is_empty"
    )]
    pub capture: AgentTaskPromotionCommandCapture,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPromotionCommandCapture {
    #[serde(default, skip_serializing_if = "is_untruncated_stream")]
    pub stdout: StreamCaptureMetadata,
    #[serde(default, skip_serializing_if = "is_untruncated_stream")]
    pub stderr: StreamCaptureMetadata,
}

impl AgentTaskPromotionCommandCapture {
    fn is_empty(&self) -> bool {
        is_untruncated_stream(&self.stdout) && is_untruncated_stream(&self.stderr)
    }
}

fn is_untruncated_stream(stream: &StreamCaptureMetadata) -> bool {
    !stream.truncated
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPromotionNotification {
    pub status: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumable_blocker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_command: Option<String>,
}

impl AgentTaskPromotionTarget {
    pub(crate) fn from_worktree(worktree: String, path: Option<&Path>) -> Self {
        Self {
            worktree,
            path: path.map(|path| path.display().to_string()),
            branch: path
                .and_then(|path| output_allow_empty(path, &["rev-parse", "--abbrev-ref", "HEAD"])),
            head: path.and_then(|path| output_allow_empty(path, &["rev-parse", "HEAD"])),
            dirty: path.and_then(|path| {
                output_allow_empty(path, &["status", "--porcelain"])
                    .map(|status| !status.is_empty())
            }),
        }
    }
}

fn promotion_report_schema() -> String {
    AGENT_TASK_PROMOTION_REPORT_SCHEMA.to_string()
}

fn matches_baseline_failure(gate: &AgentTaskGateReport) -> bool {
    gate.baseline_comparison.as_ref().is_some_and(|comparison| {
        comparison.result == crate::agent_task_gate::AgentTaskGateDifferentialResult::BaselineRed
            && comparison.matches_candidate_failure
    })
}

/// Only a green gate or an inherited failure with a complete structured test
/// digest can verify the candidate. Opaque inherited failures remain red.
fn gate_finalization_eligible(gate: &AgentTaskGateReport) -> bool {
    (gate.status == AgentTaskGateStatus::Succeeded && gate.exit_code == 0)
        || (gate.status == AgentTaskGateStatus::AcceptedInheritedFailure
            && gate.exit_code != 0
            && gate.termination == crate::agent_task_gate::AgentTaskGateTermination::Completed
            && gate.workspace_mutation.is_none()
            && !gate.environment_unavailable()
            && gate.complete_structured_test_failures()
            && matches_baseline_failure(gate)
            && gate.baseline_comparison.as_ref().is_some_and(|comparison| {
                comparison
                    .failure_attribution
                    .as_ref()
                    .is_some_and(|attribution| {
                        attribution.new_failures.is_empty()
                            && !attribution.inherited_failures.is_empty()
                    })
            }))
}
