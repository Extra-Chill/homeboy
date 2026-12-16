use crate::agent_task_prompt_template::{
    apply_prompt_template, merge_homeboy_facts, replace_metadata_keeping_prompt_base,
    PromptPurpose, HOMEBOY_CONTEXT_INPUT_KEY,
};
use homeboy_engine_primitives::text::truncate_bytes;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

use crate::agent_task::{
    AgentTaskRequest, AgentTaskSourceRef, AgentTaskWorkspaceMode, AGENT_TASK_REQUEST_SCHEMA,
};
use crate::agent_task_gate::failure_excerpt::gate_failure_excerpt;
use crate::agent_task_gate::{
    text_tail, AgentTaskGateDiagnosticProducer, AgentTaskGateDiagnosticRecord,
    AgentTaskGateFailureClassification, AgentTaskGateReport, AgentTaskGateRevealPolicy,
    AgentTaskGateStatus, AgentTaskGateVisibility,
};
use crate::agent_task_promotion::{AgentTaskPromotionReport, AgentTaskPromotionStatus};
use crate::agent_task_review_dossier::AiFilledReviewForm;
use homeboy_core::cook_status::GateVerdict;
use homeboy_core::gate::{HomeboyGateResult, HomeboyGateStatus};

pub const AGENT_TASK_COOK_FEEDBACK_REPORT_SCHEMA: &str =
    "homeboy/agent-task-cook-feedback-report/v1";
const RISKY_CHANGED_FILE_THRESHOLD: usize = 20;
const MAX_FAILURE_DIAGNOSTICS: usize = 8;
const MAX_FAILURE_DELTA_IDENTITIES: usize = 8;
const MAX_DIAGNOSTIC_FIELD_BYTES: usize = 512;
const MAX_DIAGNOSTIC_ACTIONS: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskCookLoopOptions {
    pub source_request: AgentTaskRequest,
    pub promotion_report: AgentTaskPromotionReport,
    pub attempt: u32,
    pub max_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub current_diff: String,
    /// The AI-authored review form parsed off the terminal attempt outcome, if
    /// the agent emitted one. A valid form that reports the task incomplete
    /// withholds publication (#16051); a missing form publishes as a draft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_form: Option<AiFilledReviewForm>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub metadata: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskCookLoopReport {
    #[serde(default = "cook_feedback_report_schema")]
    pub schema: String,
    pub status: AgentTaskCookLoopStatus,
    pub attempt: u32,
    pub max_attempts: u32,
    pub retry_budget_remaining: u32,
    pub source_task_id: String,
    pub source_run_id: Option<String>,
    pub promotion_status: AgentTaskPromotionStatus,
    pub quality: AgentTaskCookLoopQualityReport,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_gates: Vec<AgentTaskCookLoopGateFailure>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_gate_results: Vec<HomeboyGateResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_up_request: Option<AgentTaskRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intentional_no_change: Option<AgentTaskIntentionalNoChange>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub metadata: Value,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskCookLoopStatus {
    GreenCompleted,
    /// Gates are green and the review form is valid, but its author declared
    /// the task incomplete. The candidate is kept for recovery and never
    /// published (#16051).
    AgentReportedIncomplete,
    /// The candidate and immutable baseline failed identically. The candidate
    /// is not a regression, but required verification is still red.
    BaselineRed,
    /// Immutable-base replay could not establish whether the candidate failed
    /// differently, so provider remediation is intentionally withheld.
    IntentionalNoChange,
    /// The declared gate itself was invalid or selected an inadmissible test
    /// population. This is operator remediation, never candidate-code retry.
    GateDeclarationInvalid,
    /// Verification was stopped by its supervisor budget, without a code verdict.
    GateBudgetExceeded,
    BlockedEnvironment,
    RetryRequested,
    RetriesExhausted,
    /// The shared gate verdict. `NoChanges` and `NoChangesGateFailed` report a
    /// no-patch candidate. `GateEnvironmentUnavailable` means at least one
    /// declared deterministic gate deferred rather than executing (no failure
    /// occurred): the candidate patch is promoted and durable but unverified,
    /// and retry is a verification retry that never spends provider execution
    /// budget (#14731). It also covers a gate whose infrastructure failed.
    #[serde(untagged)]
    Gate(GateVerdict),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskCookLoopQualityReport {
    pub classification: AgentTaskCookLoopQualityClassification,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_progression: Option<AgentTaskCookLoopFailureProgression>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskCookLoopQualityClassification {
    NoChanges,
    PatchProduced,
    LargeOrRiskyPatch,
    VerifiedPatch,
    VerifiedNoOp,
    IntentionalNoChange,
    Regressing,
    Stagnating,
}

/// Provider-declared disposition for a review that intentionally produced no
/// patch. The declaration is accepted only after provider normalization binds
/// it to a clean, inspected workspace revision.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskIntentionalNoChange {
    pub schema: String,
    pub verdict: AgentTaskIntentionalNoChangeVerdict,
    pub inspected_revision: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub next_action: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_evidence: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskIntentionalNoChangeVerdict {
    Blocked,
    AlreadySatisfied,
    InvestigationOnly,
}

impl std::fmt::Display for AgentTaskIntentionalNoChangeVerdict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Blocked => "blocked",
            Self::AlreadySatisfied => "already_satisfied",
            Self::InvestigationOnly => "investigation_only",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskCookLoopFailureProgression {
    pub status: AgentTaskCookLoopFailureProgressionStatus,
    pub previous_count: usize,
    pub current_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unchanged: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskCookLoopFailureProgressionStatus {
    Initial,
    Improving,
    Regressing,
    Stagnating,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskCookLoopGateFailure {
    pub gate_id: String,
    #[serde(default)]
    pub visibility: AgentTaskGateVisibility,
    #[serde(default)]
    pub reveal_policy: AgentTaskGateRevealPolicy,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    pub exit_code: i32,
    #[serde(default)]
    pub classification: AgentTaskGateFailureClassification,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stdout_tail: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr_tail: String,
    /// Bounded gate failure excerpt (id, command, exit code, cwd, environment
    /// and the relevant output lines) shown to the gate-fix agent (#16218).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub failure_excerpt: String,
    pub summary: String,
    pub agent_feedback: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<AgentTaskCookLoopFailureDiagnostic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_evidence_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskCookLoopFailureDiagnostic {
    pub schema: String,
    pub identity: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_location: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggested_actions: Vec<String>,
    pub producer: AgentTaskGateDiagnosticProducer,
    pub full_evidence_ref: String,
}

pub fn evaluate_cook_loop(options: AgentTaskCookLoopOptions) -> AgentTaskCookLoopReport {
    let failed_gates: Vec<AgentTaskCookLoopGateFailure> = options
        .promotion_report
        .deterministic_gates
        .iter()
        .filter(|gate| {
            matches!(
                gate.status,
                AgentTaskGateStatus::Failed | AgentTaskGateStatus::AcceptedInheritedFailure
            )
        })
        .map(|gate| gate_failure(gate, options.source_run_id.as_deref()))
        .collect();
    let failed_gate_results: Vec<HomeboyGateResult> = options
        .promotion_report
        .gate_outcome()
        .gate_results
        .into_iter()
        .filter(|gate| gate.status == HomeboyGateStatus::Failed)
        .collect();
    let retry_budget_remaining = options.max_attempts.saturating_sub(options.attempt);
    let baseline_red = options
        .promotion_report
        .baseline_red_gates()
        .next()
        .is_some();
    let intentional_no_change = (options.promotion_report.status
        == AgentTaskPromotionStatus::VerifiedNoChanges)
        .then(|| {
            options
                .metadata
                .get("intentional_no_change")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok())
        })
        .flatten();
    // An attempt that changed nothing is a gap to feed back, exactly like a red
    // gate, while budget remains (#15364). It is not a terminal outcome for a
    // task that is expected to produce a change, unless the provider declared
    // a verified intentional no-change verdict. Once the budget is spent it
    // stays a no-change outcome: an unchanged tree passing its gates is not a
    // green candidate (#15294).
    let no_change_gap = intentional_no_change.is_none()
        && options.promotion_report.changed_files.is_empty()
        && matches!(
            options.promotion_report.status,
            AgentTaskPromotionStatus::VerifiedNoChanges
                | AgentTaskPromotionStatus::Gate(GateVerdict::NoChangesGateFailed)
                | AgentTaskPromotionStatus::Gate(GateVerdict::NoChanges)
        )
        && request_requires_substantive_candidate(&options.source_request);
    let mut quality = classify_cook_loop_quality(
        &options.promotion_report,
        intentional_no_change.is_some(),
        no_change_gap,
    );
    let failure_progression = failure_progression(&options, &failed_gates);
    apply_failure_progression_to_quality(&mut quality, &failure_progression);
    // Supervisor termination is not a candidate verdict, even when an older
    // persisted report carries a candidate-code label or a baseline delta.
    let gate_budget_exceeded = options
        .promotion_report
        .deterministic_gates
        .iter()
        .any(|gate| {
            matches!(
                gate.termination,
                crate::agent_task_gate::AgentTaskGateTermination::TimedOut
                    | crate::agent_task_gate::AgentTaskGateTermination::NoProgress
            )
        });
    let environment_failure = options
        .promotion_report
        .deterministic_gates
        .iter()
        .find_map(gate_environment_block);
    if let Some(reason) = &environment_failure {
        quality.summary = reason.clone();
    }
    let known_flaky_candidate = options.promotion_report.candidate.is_some()
        && crate::agent_task_service::promotion_blocked_only_by_known_flakes(
            &options.promotion_report,
        );
    let unavailable = failed_gates
        .iter()
        .any(|gate| gate.classification == AgentTaskGateFailureClassification::Environment);
    let should_retry = !unavailable && environment_failure.is_none()
        && !known_flaky_candidate
        && !gate_budget_exceeded
        && options.promotion_report.status == AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
        && !failed_gates.is_empty()
        // A candidate-code label describes the candidate-side observation; it is
        // not remediation authority until immutable-base replay proves a delta.
        // This prevents a shared path or environment failure from consuming a
        // provider attempt before it can be classified as inherited.
        && options
            .promotion_report
            .deterministic_gates
            .iter()
            .filter(|gate| {
                matches!(
                    gate.status,
                    AgentTaskGateStatus::Failed | AgentTaskGateStatus::AcceptedInheritedFailure
                )
            })
            .all(|gate| {
                gate.failure_evidence
                    .as_ref()
                    .is_some_and(|evidence| {
                        evidence.classification == AgentTaskGateFailureClassification::CandidateCode
                    })
                    && gate.baseline_comparison.as_ref().is_some_and(|comparison| {
                        comparison.result
                            == crate::agent_task_gate::AgentTaskGateDifferentialResult::CandidateRegression
                    })
            })
        && !baseline_red
        && retry_budget_remaining > 0;
    let invalid_gate_declaration = failed_gates.iter().any(|gate| {
        matches!(
            gate.classification,
            AgentTaskGateFailureClassification::GateDeclaration
                | AgentTaskGateFailureClassification::ZeroTestsSelected
        )
    });
    let gates_green_with_changes = failed_gates.is_empty()
        && options.promotion_report.status == AgentTaskPromotionStatus::Applied;
    // A valid form that declares the task incomplete is the agent's verdict
    // on its own candidate. Gates prove only that the repository still
    // passes, so a green gate cannot overrule it (#16051).
    let title_policy = crate::agent_task_review_dossier::PrTitlePolicy::from_declarations(
        &options.source_request.output_declarations,
    );
    let agent_reported_incomplete = gates_green_with_changes
        && options.review_form.as_ref().is_some_and(|form| {
            form.validate(title_policy).is_ok() && form.incomplete_reason().is_some()
        });

    // Operator feedback recorded against a green candidate is new work for the
    // same Cook (#17611): a provider attempt on the same workspace receives it
    // at dispatch (`homeboy.cook_feedback`) before the candidate publishes.
    let operator_feedback_pending = gates_green_with_changes
        && !agent_reported_incomplete
        && options.metadata["pending_operator_feedback"] == true
        && retry_budget_remaining > 0;

    let follow_up_request = if should_retry {
        Some(build_follow_up_request(
            &options,
            // Ordered fail-fast guarantees this is the only failure. Continue-all
            // still repairs the first declared failure before broad follow-up work.
            &failed_gates[..1],
            &failure_progression,
        ))
    } else if no_change_gap
        && !unavailable
        && environment_failure.is_none()
        && !invalid_gate_declaration
        && !gate_budget_exceeded
        && retry_budget_remaining > 0
    {
        Some(build_no_change_follow_up_request(&options, &failed_gates))
    } else if operator_feedback_pending {
        Some(build_operator_feedback_follow_up_request(&options))
    } else {
        None
    };

    let status = if follow_up_request.is_some() {
        AgentTaskCookLoopStatus::RetryRequested
    } else if environment_failure.is_some() {
        AgentTaskCookLoopStatus::BlockedEnvironment
    } else if unavailable {
        AgentTaskCookLoopStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
    } else if agent_reported_incomplete {
        AgentTaskCookLoopStatus::AgentReportedIncomplete
    } else if gate_budget_exceeded {
        AgentTaskCookLoopStatus::GateBudgetExceeded
    } else if invalid_gate_declaration {
        AgentTaskCookLoopStatus::GateDeclarationInvalid
    } else if options.promotion_report.status
        == AgentTaskPromotionStatus::Gate(GateVerdict::NoChangesGateFailed)
    {
        AgentTaskCookLoopStatus::Gate(GateVerdict::NoChangesGateFailed)
    } else if options.promotion_report.status
        == AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
    {
        // No gate failed, so `follow_up_request`/`failed_gates` are both
        // empty and this would otherwise fall through to `GreenCompleted` —
        // reporting unexecuted verification as a verified green candidate
        // (#14731).
        AgentTaskCookLoopStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
    } else if intentional_no_change.is_some() {
        AgentTaskCookLoopStatus::IntentionalNoChange
    } else if quality.classification == AgentTaskCookLoopQualityClassification::NoChanges {
        AgentTaskCookLoopStatus::Gate(GateVerdict::NoChanges)
    } else if baseline_red && failed_gate_results.is_empty() {
        AgentTaskCookLoopStatus::BaselineRed
    } else if baseline_red {
        // The inherited failure is evidence, not the verdict on a later regression.
        AgentTaskCookLoopStatus::Gate(GateVerdict::GateFailed)
    } else if known_flaky_candidate {
        AgentTaskCookLoopStatus::Gate(GateVerdict::GateFailed)
    } else if !failed_gates.is_empty() {
        AgentTaskCookLoopStatus::RetriesExhausted
    } else {
        AgentTaskCookLoopStatus::GreenCompleted
    };

    AgentTaskCookLoopReport {
        schema: AGENT_TASK_COOK_FEEDBACK_REPORT_SCHEMA.to_string(),
        status,
        attempt: options.attempt,
        max_attempts: options.max_attempts,
        retry_budget_remaining,
        source_task_id: options.source_request.task_id.clone(),
        source_run_id: options.source_run_id.clone(),
        promotion_status: options.promotion_report.status,
        quality,
        failed_gates,
        failed_gate_results,
        follow_up_request,
        intentional_no_change,
        metadata: report_metadata(
            options.metadata,
            &failure_progression,
            baseline_red,
            no_change_gap
                .then(|| source_gate_guided_candidate(&options.source_request))
                .flatten(),
        ),
    }
}

/// Turn a green report into a gate-fix attempt for a failure found after the
/// deterministic gates passed, such as a blocking self-review (#19588). The
/// failure travels the same gate-feedback path as a red gate. The report stays
/// green when the attempt budget is spent.
pub(crate) fn request_post_gate_fix(
    options: &AgentTaskCookLoopOptions,
    report: &mut AgentTaskCookLoopReport,
    failure: AgentTaskCookLoopGateFailure,
) {
    if report.status != AgentTaskCookLoopStatus::GreenCompleted
        || report.retry_budget_remaining == 0
    {
        return;
    }
    let failed_gates = vec![failure];
    let progression = failure_progression(options, &failed_gates);
    report.follow_up_request = Some(build_follow_up_request(
        options,
        &failed_gates,
        &progression,
    ));
    report.failed_gates = failed_gates;
    report.status = AgentTaskCookLoopStatus::RetryRequested;
}

fn classify_cook_loop_quality(
    report: &AgentTaskPromotionReport,
    intentional_no_change: bool,
    no_change_gap: bool,
) -> AgentTaskCookLoopQualityReport {
    let changed_file_count = report.changed_files.len();
    if changed_file_count == 0 {
        if intentional_no_change {
            return AgentTaskCookLoopQualityReport {
                classification: AgentTaskCookLoopQualityClassification::IntentionalNoChange,
                summary: "provider intentionally completed review without a candidate patch"
                    .to_string(),
                signals: vec![
                    "changed_files=0".to_string(),
                    "intentional_no_change=verified".to_string(),
                ],
                failure_progression: None,
            };
        }
        if report.status == AgentTaskPromotionStatus::VerifiedNoChanges && !no_change_gap {
            return AgentTaskCookLoopQualityReport {
                classification: AgentTaskCookLoopQualityClassification::VerifiedNoOp,
                summary:
                    "provider produced no patch and the pinned candidate passed deterministic gates"
                        .to_string(),
                signals: vec![
                    "changed_files=0".to_string(),
                    "verification=passed".to_string(),
                ],
                failure_progression: None,
            };
        }
        return AgentTaskCookLoopQualityReport {
            classification: AgentTaskCookLoopQualityClassification::NoChanges,
            summary: "cook produced no changed files; task likely still requires review or retry"
                .to_string(),
            signals: vec!["changed_files=0".to_string()],
            failure_progression: None,
        };
    }

    let mut signals = vec![format!("changed_files={changed_file_count}")];
    if changed_file_count > RISKY_CHANGED_FILE_THRESHOLD {
        signals.push(format!("changed_files>{RISKY_CHANGED_FILE_THRESHOLD}"));
        return AgentTaskCookLoopQualityReport {
            classification: AgentTaskCookLoopQualityClassification::LargeOrRiskyPatch,
            summary: format!(
                "cook changed {changed_file_count} files; review patch shape before treating it as ready"
            ),
            signals,
            failure_progression: None,
        };
    }

    let outcome = report.gate_outcome();
    let has_passed_gate = outcome
        .gate_results
        .iter()
        .any(|gate| gate.status == HomeboyGateStatus::Passed);
    if outcome.status == AgentTaskPromotionStatus::Applied && has_passed_gate {
        return AgentTaskCookLoopQualityReport {
            classification: AgentTaskCookLoopQualityClassification::VerifiedPatch,
            summary: "cook produced a patch and deterministic gates passed".to_string(),
            signals,
            failure_progression: None,
        };
    }

    AgentTaskCookLoopQualityReport {
        classification: AgentTaskCookLoopQualityClassification::PatchProduced,
        summary: "cook produced a patch that needs promotion or verification".to_string(),
        signals,
        failure_progression: None,
    }
}

fn build_follow_up_request(
    options: &AgentTaskCookLoopOptions,
    failed_gates: &[AgentTaskCookLoopGateFailure],
    failure_progression: &AgentTaskCookLoopFailureProgression,
) -> AgentTaskRequest {
    let mut request = options.source_request.clone();
    let next_attempt = options.attempt.saturating_add(1);
    let mut agent_visible_failed_gates = agent_visible_gate_failures(failed_gates);
    if let Some(root) = worktree_root_hint(&options.promotion_report) {
        for failure in &mut agent_visible_failed_gates {
            relative_to_checkout(failure, &root);
        }
    }
    let gate_guided_candidate = gate_guided_candidate(options);
    request.schema = AGENT_TASK_REQUEST_SCHEMA.to_string();
    request.task_id = format!("{}-gate-fix-{}", request.task_id, next_attempt);
    request.parent_plan_id = request
        .parent_plan_id
        .clone()
        .or_else(|| options.source_run_id.clone());
    let homeboy_facts = request.inputs[HOMEBOY_CONTEXT_INPUT_KEY].clone();
    request.inputs = json!({
        "cook_loop": {
            "source_run_id": options.source_run_id,
            "source_task_id": options.source_request.task_id,
            "source_patch_task_id": options.promotion_report.source.task_id,
            "promotion_status": options.promotion_report.status,
            "attempt": options.attempt,
            "next_attempt": next_attempt,
            "max_attempts": options.max_attempts,
            "retry_budget_remaining_after_dispatch": options.max_attempts.saturating_sub(next_attempt),
            "to_worktree": options.promotion_report.to_worktree,
            "changed_files": options.promotion_report.changed_files,
            "candidate": options.promotion_report.candidate,
            "failed_gates": agent_visible_failed_gates,
            "failure_set": failure_set(failed_gates),
            "failure_progression": failure_progression,
            "retry_policy": retry_policy(failure_progression),
            "current_diff": options.current_diff,
            "candidate_commit": options.promotion_report.provenance.get("candidate_commit"),
            "candidate_ref": options.promotion_report.candidate_ref,
            "remediation_scope": remediation_scope(options, gate_failure_paths(failed_gates)),
            // The attempt's workspace starts from this candidate (#18916).
            "gate_guided_candidate": gate_guided_candidate,
        }
    });
    restore_homeboy_facts(&mut request, homeboy_facts);
    request.instructions = strip_gate_failure_prompt_section(&request.instructions).to_string();
    apply_prompt_template(&mut request, PromptPurpose::FollowUp);
    if let Some(section) = gate_failure_prompt_section(
        &agent_visible_failed_gates,
        gate_guided_candidate.map(|candidate| candidate.candidate_sha.as_str()),
    ) {
        request.instructions = format!("{}\n\n{section}", request.instructions.trim_end());
    }
    request.source_refs.push(AgentTaskSourceRef {
        kind: "agent-task-run".to_string(),
        uri: options
            .source_run_id
            .as_ref()
            .map(|run_id| format!("homeboy://agent-task/run/{run_id}"))
            .unwrap_or_else(|| {
                format!(
                    "homeboy://agent-task/task/{}",
                    options.source_request.task_id
                )
            }),
        revision: None,
    });
    request.source_refs.push(AgentTaskSourceRef {
        kind: "agent-task-promotion".to_string(),
        uri: format!(
            "homeboy://agent-task/promotion/{}/{}",
            options.promotion_report.source.task_id,
            options
                .promotion_report
                .candidate
                .as_ref()
                .map(|candidate| candidate.candidate_sha.as_str())
                .unwrap_or("no-changes")
        ),
        revision: None,
    });
    request.workspace.mode = AgentTaskWorkspaceMode::Existing;
    request.workspace.root = request
        .workspace
        .root
        .clone()
        .or_else(|| worktree_root_hint(&options.promotion_report));
    request.policy.grant_workspace_read_tool();
    replace_metadata_keeping_prompt_base(
        &mut request,
        json!({
            "cook_loop": {
                "kind": "deterministic-gate-feedback",
                "attempt": next_attempt,
                "previous_attempt": options.attempt,
                "max_attempts": options.max_attempts,
                "source_task_id": options.source_request.task_id,
                "source_run_id": options.source_run_id,
                "failed_gate_count": failed_gates.len(),
                "private_failed_gate_count": failed_gates.iter().filter(|gate| gate.visibility == AgentTaskGateVisibility::Private).count(),
                "failure_progression": failure_progression,
                "retry_policy": retry_policy(failure_progression),
            }
        }),
    );
    request
}

/// The previous non-empty candidate a gate-guided retry starts from (#18916):
/// the promoted candidate when it changed files, else the candidate an
/// unchanged gate-guided attempt was itself started from.
fn gate_guided_candidate(
    options: &AgentTaskCookLoopOptions,
) -> Option<&crate::agent_task::AgentTaskCandidate> {
    options
        .promotion_report
        .candidate
        .as_ref()
        .filter(|_| !options.promotion_report.changed_files.is_empty())
        .filter(|candidate| !candidate.candidate_sha.trim().is_empty())
}

/// The candidate a gate-guided source attempt started from, if it was one.
fn source_gate_guided_candidate(request: &AgentTaskRequest) -> Option<Value> {
    request
        .inputs
        .pointer("/cook_loop/gate_guided_candidate")
        .filter(|candidate| {
            candidate
                .get("candidate_sha")
                .and_then(Value::as_str)
                .is_some_and(|sha| !sha.trim().is_empty())
        })
        .cloned()
}

/// Files a remediation attempt may change: the original candidate's files
/// (carried forward from earlier remediations) plus the paths this
/// remediation is about. Anything else it changes is out of scope (#17651).
fn remediation_scope(options: &AgentTaskCookLoopOptions, paths: Vec<String>) -> Vec<String> {
    let original = options
        .source_request
        .inputs
        .pointer("/cook_loop/remediation_scope")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| options.promotion_report.changed_files.clone());
    original
        .into_iter()
        .chain(paths)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Repository paths named by failing gates' producer diagnostics.
fn gate_failure_paths(failed_gates: &[AgentTaskCookLoopGateFailure]) -> Vec<String> {
    failed_gates
        .iter()
        .flat_map(|failure| &failure.diagnostics)
        .filter_map(|diagnostic| diagnostic.source_location.as_deref())
        .filter_map(|location| location.split(':').next())
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect()
}

pub(crate) const OPERATOR_FEEDBACK_KIND: &str = "operator-feedback";

/// Build a follow-up attempt that applies pending operator feedback to a green
/// candidate (#17611). The candidate workspace and task instructions are kept;
/// the feedback itself is attached at the provider dispatch boundary.
fn build_operator_feedback_follow_up_request(
    options: &AgentTaskCookLoopOptions,
) -> AgentTaskRequest {
    let mut request = options.source_request.clone();
    let next_attempt = options.attempt.saturating_add(1);
    request.schema = AGENT_TASK_REQUEST_SCHEMA.to_string();
    request.task_id = format!("{}-feedback-{}", request.task_id, next_attempt);
    request.parent_plan_id = request
        .parent_plan_id
        .clone()
        .or_else(|| options.source_run_id.clone());
    if !request.inputs.is_object() {
        request.inputs = json!({});
    }
    request.inputs["cook_loop"] = json!({
        "source_run_id": options.source_run_id,
        "source_task_id": options.source_request.task_id,
        "source_patch_task_id": options.promotion_report.source.task_id,
        "promotion_status": options.promotion_report.status,
        "attempt": options.attempt,
        "next_attempt": next_attempt,
        "max_attempts": options.max_attempts,
        "retry_budget_remaining_after_dispatch": options.max_attempts.saturating_sub(next_attempt),
        "to_worktree": options.promotion_report.to_worktree,
        "changed_files": options.promotion_report.changed_files,
        "candidate": options.promotion_report.candidate,
        "current_diff": options.current_diff,
        "operator_feedback": true,
        "remediation_scope": remediation_scope(options, Vec::new()),
    });
    request.instructions = strip_gate_failure_prompt_section(&request.instructions).to_string();
    request.source_refs.push(AgentTaskSourceRef {
        kind: "agent-task-run".to_string(),
        uri: options
            .source_run_id
            .as_ref()
            .map(|run_id| format!("homeboy://agent-task/run/{run_id}"))
            .unwrap_or_else(|| {
                format!(
                    "homeboy://agent-task/task/{}",
                    options.source_request.task_id
                )
            }),
        revision: None,
    });
    request.workspace.mode = AgentTaskWorkspaceMode::Existing;
    request.workspace.root = request
        .workspace
        .root
        .clone()
        .or_else(|| worktree_root_hint(&options.promotion_report));
    request.policy.grant_workspace_read_tool();
    replace_metadata_keeping_prompt_base(
        &mut request,
        json!({
            "cook_loop": {
                "kind": OPERATOR_FEEDBACK_KIND,
                "attempt": next_attempt,
                "previous_attempt": options.attempt,
                "max_attempts": options.max_attempts,
                "source_task_id": options.source_request.task_id,
                "source_run_id": options.source_run_id,
            }
        }),
    );
    request
}

/// Build a follow-up attempt for an attempt that produced no change (#15364).
///
/// Unlike gate remediation, there is no candidate to repair, so the original
/// task instructions and inputs are preserved. The feedback travels as data in
/// `inputs.cook_loop` (`no_change_feedback`, attempt counters, and any gate
/// failures observed on the unchanged workspace), rendered by the operator's
/// `no_change` template.
fn build_no_change_follow_up_request(
    options: &AgentTaskCookLoopOptions,
    failed_gates: &[AgentTaskCookLoopGateFailure],
) -> AgentTaskRequest {
    let mut request = options.source_request.clone();
    let next_attempt = options.attempt.saturating_add(1);
    let agent_visible_failed_gates = agent_visible_gate_failures(failed_gates);
    request.schema = AGENT_TASK_REQUEST_SCHEMA.to_string();
    request.task_id = format!("{}-no-change-{}", request.task_id, next_attempt);
    request.parent_plan_id = request
        .parent_plan_id
        .clone()
        .or_else(|| options.source_run_id.clone());
    if !request.inputs.is_object() {
        request.inputs = json!({});
    }
    request.inputs["cook_loop"] = json!({
        "source_run_id": options.source_run_id,
        "source_task_id": options.source_request.task_id,
        "source_patch_task_id": options.promotion_report.source.task_id,
        "promotion_status": options.promotion_report.status,
        "attempt": options.attempt,
        "next_attempt": next_attempt,
        "max_attempts": options.max_attempts,
        "retry_budget_remaining_after_dispatch": options.max_attempts.saturating_sub(next_attempt),
        "to_worktree": options.promotion_report.to_worktree,
        "no_change_feedback": true,
        "failed_gates": agent_visible_failed_gates,
        // An unchanged gate-guided attempt left the previous candidate as it
        // was; the next attempt starts from that candidate again (#18916).
        "gate_guided_candidate": source_gate_guided_candidate(&options.source_request),
        // The agent's own account of what it left unfinished.
        "incomplete_reason": options
            .review_form
            .as_ref()
            .and_then(|form| form.incomplete_reason()),
    });
    request.source_refs.push(AgentTaskSourceRef {
        kind: "agent-task-run".to_string(),
        uri: options
            .source_run_id
            .as_ref()
            .map(|run_id| format!("homeboy://agent-task/run/{run_id}"))
            .unwrap_or_else(|| {
                format!(
                    "homeboy://agent-task/task/{}",
                    options.source_request.task_id
                )
            }),
        revision: None,
    });
    request.workspace.mode = AgentTaskWorkspaceMode::Existing;
    request.workspace.root = request
        .workspace
        .root
        .clone()
        .or_else(|| worktree_root_hint(&options.promotion_report));
    request.policy.grant_workspace_read_tool();
    replace_metadata_keeping_prompt_base(
        &mut request,
        json!({
            "cook_loop": {
                "kind": "no-change-feedback",
                "attempt": next_attempt,
                "previous_attempt": options.attempt,
                "max_attempts": options.max_attempts,
                "source_task_id": options.source_request.task_id,
                "source_run_id": options.source_run_id,
                "failed_gate_count": failed_gates.len(),
            }
        }),
    );
    // The feedback is data in `inputs.cook_loop`; wording is the operator's
    // `no_change` template.
    apply_prompt_template(&mut request, PromptPurpose::NoChange);
    request
}

/// Heading prefix of every remediation section Homeboy appends to a prompt.
const GATE_FAILURE_PROMPT_HEADING_PREFIX: &str = "## Homeboy cook loop: ";
/// Heading of the gate failure section appended to a gate-fix prompt.
const GATE_FAILURE_PROMPT_HEADING: &str = "## Homeboy cook loop: deterministic gate failure output";

/// The gate-fix prompt section carrying each failed gate's bounded output
/// excerpt (#16218), preceded by its non-empty agent feedback (#19754), or
/// `None` when no agent-visible excerpt exists.
fn gate_failure_prompt_section(
    failed_gates: &[AgentTaskCookLoopGateFailure],
    candidate_sha: Option<&str>,
) -> Option<String> {
    let excerpts = failed_gates
        .iter()
        .filter(|failure| !failure.failure_excerpt.is_empty())
        .map(|failure| {
            let excerpt = format!("```text\n{}\n```", failure.failure_excerpt);
            match failure.agent_feedback.trim() {
                "" => excerpt,
                feedback => format!("{feedback}\n\n{excerpt}"),
            }
        })
        .collect::<Vec<_>>();
    let workspace = match candidate_sha {
        Some(sha) => format!(
            "The workspace already contains the previous candidate `{sha}`, checked out on the Cook base. It failed these deterministic gates. Make the smallest change to it that fixes the failure shown in the output below; do not guess from the command alone."
        ),
        None => "The previous attempt's candidate failed these deterministic gates. Fix the cause shown in the output below so the gate passes; do not guess from the command alone.".to_string(),
    };
    (!excerpts.is_empty()).then(|| {
        format!(
            "{GATE_FAILURE_PROMPT_HEADING}\n\n{workspace}\n\n{}",
            excerpts.join("\n\n")
        )
    })
}

/// Instructions without a remediation section (gate failure output or base
/// conflict) left by an earlier attempt, so they never accumulate across retries.
pub(crate) fn strip_gate_failure_prompt_section(instructions: &str) -> &str {
    instructions
        .find(GATE_FAILURE_PROMPT_HEADING_PREFIX)
        .map(|index| instructions[..index].trim_end())
        .unwrap_or(instructions)
}

/// Whether a task is expected to produce a code change (a patch-writing policy
/// or a declared change artifact), as opposed to review or investigation work.
pub(crate) fn request_requires_substantive_candidate(
    request: &crate::agent_task::AgentTaskRequest,
) -> bool {
    request.policy.write == "patch"
}

pub(crate) fn gate_environment_block(gate: &AgentTaskGateReport) -> Option<String> {
    let detail = match gate.status {
        AgentTaskGateStatus::Failed => {
            let failure = gate_failure(gate, None);
            (failure.classification == AgentTaskGateFailureClassification::Environment
                && !crate::agent_task_gate::gate_transport_diagnostic(&failure.summary))
            .then_some(failure.summary)?
        }
        AgentTaskGateStatus::Unavailable
            if gate
                .lab_receipt
                .as_ref()
                .is_some_and(crate::agent_task_gate::gate_materialization_block) =>
        {
            let cause = crate::agent_task_gate::lab_non_execution_cause(gate.lab_receipt.as_ref()?)
                .unwrap_or_else(|| "runner could not materialize the candidate".to_string());
            format!("{cause}; inspect and repair the runner with `homeboy runner doctor <runner-id> --repair`")
        }
        _ => return None,
    };
    Some(format!(
        "gate `{}`: {}",
        gate.id,
        homeboy_core::redaction::redact_string(&detail)
    ))
}

fn gate_failure(
    gate: &AgentTaskGateReport,
    source_run_id: Option<&str>,
) -> AgentTaskCookLoopGateFailure {
    let command = gate
        .failure_evidence
        .as_ref()
        .map(|evidence| evidence.command.clone())
        .unwrap_or_else(|| gate.command.join(" "));
    let stdout_tail = gate
        .failure_evidence
        .as_ref()
        .map(|evidence| evidence.stdout_tail.clone())
        .unwrap_or_else(|| text_tail(&gate.stdout, 20));
    let stderr_tail = gate
        .failure_evidence
        .as_ref()
        .map(|evidence| evidence.stderr_tail.clone())
        .unwrap_or_else(|| text_tail(&gate.stderr, 20));
    let environment_error =
        crate::agent_task_gate::gate_environment_error(&gate.stdout, &gate.stderr)
            .or_else(|| crate::agent_task_gate::gate_environment_error(&stdout_tail, &stderr_tail))
            .map(str::to_owned);
    let summary = gate
        .failure_evidence
        .as_ref()
        .map(|evidence| evidence.summary.clone())
        .unwrap_or_else(|| {
            format!(
                "deterministic gate failed with exit code {}: {command}",
                gate.exit_code
            )
        });
    let agent_feedback = gate
        .failure_evidence
        .as_ref()
        .map(|evidence| evidence.agent_feedback.clone())
        .unwrap_or_else(|| {
            format!(
                "Use the deterministic gate evidence to update the candidate patch so `{command}` passes."
            )
        });

    let diagnostics = gate
        .failure_evidence
        .as_ref()
        .map(|evidence| bounded_diagnostics(&evidence.diagnostics))
        .unwrap_or_default();
    let full_evidence_ref = source_run_id.map(|run_id| gate_evidence_ref(run_id, &gate.id));
    let missing_executable = crate::agent_task_gate::gate_missing_executable(
        &command,
        gate.exit_code,
        &gate.stdout,
        &gate.stderr,
    )
    .is_some();
    // A Homeboy runner that reported its own infrastructure failure never
    // judged the candidate, even when older evidence labels it candidate code.
    let setup_failure = crate::agent_task_gate::homeboy_gate_setup_failure(
        gate.exit_code,
        &gate.stdout,
        &gate.stderr,
    )
    .is_some();
    AgentTaskCookLoopGateFailure {
        gate_id: gate.id.clone(),
        visibility: gate.visibility,
        reveal_policy: gate.reveal_policy,
        command,
        exit_code: gate.exit_code,
        classification: if environment_error.is_some() || missing_executable || setup_failure {
            AgentTaskGateFailureClassification::Environment
        } else {
            gate.failure_evidence
                .as_ref()
                .map(|evidence| evidence.classification)
                .unwrap_or_default()
        },
        stdout_tail,
        stderr_tail,
        failure_excerpt: gate_failure_excerpt(gate).unwrap_or_default(),
        summary: environment_error.map_or(summary, |line| {
            match crate::agent_task_gate::environment_repair_command(&line) {
                Some(command) => format!("{line}; repair with `{command}` in the gate environment"),
                None => line,
            }
        }),
        agent_feedback,
        diagnostics,
        full_evidence_ref,
    }
}

pub(crate) fn visible_gate_failure(
    gate: &AgentTaskGateReport,
    run_id: &str,
) -> AgentTaskCookLoopGateFailure {
    agent_visible_gate_failure(&gate_failure(gate, Some(run_id)))
}

fn agent_visible_gate_failures(
    failed_gates: &[AgentTaskCookLoopGateFailure],
) -> Vec<AgentTaskCookLoopGateFailure> {
    failed_gates
        .iter()
        .map(agent_visible_gate_failure)
        .collect()
}

fn agent_visible_gate_failure(
    failure: &AgentTaskCookLoopGateFailure,
) -> AgentTaskCookLoopGateFailure {
    if failure.visibility == AgentTaskGateVisibility::Visible {
        return failure.clone();
    }

    match failure.reveal_policy {
        AgentTaskGateRevealPolicy::FullEvidence => failure.clone(),
        AgentTaskGateRevealPolicy::SummaryOnly => AgentTaskCookLoopGateFailure {
            gate_id: failure.gate_id.clone(),
            visibility: failure.visibility,
            reveal_policy: failure.reveal_policy,
            command: String::new(),
            exit_code: failure.exit_code,
            classification: failure.classification,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            failure_excerpt: String::new(),
            summary: format!(
                "private deterministic gate {} failed; detailed evidence is withheld by policy",
                failure.gate_id
            ),
            agent_feedback: "A private deterministic verification gate failed. Generalize the fix against the public objective and visible evidence; hidden evaluator details are withheld.".to_string(),
            diagnostics: Vec::new(),
            full_evidence_ref: None,
        },
        AgentTaskGateRevealPolicy::Redacted => AgentTaskCookLoopGateFailure {
            gate_id: failure.gate_id.clone(),
            visibility: failure.visibility,
            reveal_policy: failure.reveal_policy,
            command: String::new(),
            exit_code: failure.exit_code,
            classification: failure.classification,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            failure_excerpt: String::new(),
            summary: "private deterministic gate failed; evidence redacted".to_string(),
            agent_feedback: "A private deterministic verification gate failed. Details are redacted; continue from the public task objective and visible gate evidence.".to_string(),
            diagnostics: Vec::new(),
            full_evidence_ref: None,
        },
        AgentTaskGateRevealPolicy::NoDetail => AgentTaskCookLoopGateFailure {
            gate_id: failure.gate_id.clone(),
            visibility: failure.visibility,
            reveal_policy: failure.reveal_policy,
            command: String::new(),
            exit_code: failure.exit_code,
            classification: failure.classification,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            failure_excerpt: String::new(),
            summary: "private deterministic gate failed".to_string(),
            agent_feedback: "A private deterministic verification gate failed.".to_string(),
            diagnostics: Vec::new(),
            full_evidence_ref: None,
        },
    }
}

/// Carry Homeboy's structured Cook facts (gates, publication) from the source
/// attempt onto a follow-up request whose `inputs` were rebuilt.
fn restore_homeboy_facts(request: &mut AgentTaskRequest, facts: Value) {
    if !facts.is_null() {
        merge_homeboy_facts(request, facts);
    }
}

fn report_metadata(
    metadata: Value,
    progression: &AgentTaskCookLoopFailureProgression,
    baseline_red: bool,
    unchanged_candidate: Option<Value>,
) -> Value {
    let mut metadata = metadata.as_object().cloned().unwrap_or_default();
    metadata.insert("failure_progression".to_string(), json!(progression));
    if let Some(candidate) = unchanged_candidate {
        // A gate-guided attempt that left its starting candidate unchanged is
        // `no_change` relative to that candidate, which stays the Cook's best
        // candidate (#18916).
        metadata.insert("no_change_relative_to_candidate".to_string(), candidate);
    }
    if baseline_red {
        metadata.insert("baseline_red".to_string(), Value::Bool(true));
        metadata.insert(
            "failure_origin".to_string(),
            Value::String("inherited_infrastructure".to_string()),
        );
    }
    Value::Object(metadata)
}

fn retry_policy(progression: &AgentTaskCookLoopFailureProgression) -> &'static str {
    match progression.status {
        AgentTaskCookLoopFailureProgressionStatus::Regressing => "new_failures_first",
        AgentTaskCookLoopFailureProgressionStatus::Stagnating => "shared_root_cause",
        AgentTaskCookLoopFailureProgressionStatus::Improving => "preserve_resolved_failures",
        AgentTaskCookLoopFailureProgressionStatus::Initial => "producer_diagnostics",
    }
}

fn failure_set(failed_gates: &[AgentTaskCookLoopGateFailure]) -> Vec<String> {
    failed_gates
        .iter()
        .flat_map(|failure| {
            if failure.diagnostics.is_empty() {
                vec![failure.gate_id.clone()]
            } else {
                failure
                    .diagnostics
                    .iter()
                    .map(|diagnostic| format!("{}:{}", failure.gate_id, diagnostic.identity))
                    .collect()
            }
        })
        .collect()
}

fn previous_failure_set(options: &AgentTaskCookLoopOptions) -> Vec<String> {
    options
        .metadata
        .get("previous_failure_set")
        .or_else(|| {
            options
                .source_request
                .inputs
                .pointer("/cook_loop/failure_set")
        })
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn failure_progression(
    options: &AgentTaskCookLoopOptions,
    failed_gates: &[AgentTaskCookLoopGateFailure],
) -> AgentTaskCookLoopFailureProgression {
    let previous: BTreeSet<_> = previous_failure_set(options).into_iter().collect();
    let current: BTreeSet<_> = failure_set(failed_gates).into_iter().collect();
    let limit = |items: BTreeSet<String>| -> Vec<String> {
        items
            .into_iter()
            .take(MAX_FAILURE_DELTA_IDENTITIES)
            .collect()
    };
    let added_set: BTreeSet<_> = current.difference(&previous).cloned().collect();
    let removed_set: BTreeSet<_> = previous.difference(&current).cloned().collect();
    let has_added = !added_set.is_empty();
    let added = limit(added_set);
    let removed = limit(removed_set);
    let unchanged = limit(current.intersection(&previous).cloned().collect());
    let status = if previous.is_empty() {
        AgentTaskCookLoopFailureProgressionStatus::Initial
    } else if has_added || current.len() > previous.len() {
        AgentTaskCookLoopFailureProgressionStatus::Regressing
    } else if current == previous {
        AgentTaskCookLoopFailureProgressionStatus::Stagnating
    } else {
        AgentTaskCookLoopFailureProgressionStatus::Improving
    };
    AgentTaskCookLoopFailureProgression {
        status,
        previous_count: previous.len(),
        current_count: current.len(),
        added,
        removed,
        unchanged,
    }
}

fn apply_failure_progression_to_quality(
    quality: &mut AgentTaskCookLoopQualityReport,
    progression: &AgentTaskCookLoopFailureProgression,
) {
    if matches!(
        progression.status,
        AgentTaskCookLoopFailureProgressionStatus::Regressing
    ) {
        quality.classification = AgentTaskCookLoopQualityClassification::Regressing;
        quality.summary =
            "candidate regressed deterministic gate failures; fix newly introduced failures first"
                .to_string();
    } else if matches!(
        progression.status,
        AgentTaskCookLoopFailureProgressionStatus::Stagnating
    ) {
        quality.classification = AgentTaskCookLoopQualityClassification::Stagnating;
        quality.summary =
            "candidate did not reduce deterministic gate failures; focus on shared root causes"
                .to_string();
    }
    quality
        .signals
        .push(format!("failure_progression={:?}", progression.status).to_ascii_lowercase());
    quality.failure_progression = Some(progression.clone());
}

fn bounded_diagnostics(
    records: &[AgentTaskGateDiagnosticRecord],
) -> Vec<AgentTaskCookLoopFailureDiagnostic> {
    let mut identities = BTreeSet::new();
    records
        .iter()
        .filter(|record| record_is_complete(record) && identities.insert(record.identity.clone()))
        .take(MAX_FAILURE_DIAGNOSTICS)
        .map(|record| AgentTaskCookLoopFailureDiagnostic {
            schema: truncate_bytes(&record.schema, MAX_DIAGNOSTIC_FIELD_BYTES, ""),
            identity: truncate_bytes(&record.identity, MAX_DIAGNOSTIC_FIELD_BYTES, ""),
            summary: truncate_bytes(&record.summary, MAX_DIAGNOSTIC_FIELD_BYTES, ""),
            source_location: record
                .source_location
                .as_deref()
                .map(|value| truncate_bytes(value, MAX_DIAGNOSTIC_FIELD_BYTES, "")),
            suggested_actions: record
                .suggested_actions
                .iter()
                .take(MAX_DIAGNOSTIC_ACTIONS)
                .map(|action| truncate_bytes(action, MAX_DIAGNOSTIC_FIELD_BYTES, ""))
                .collect(),
            producer: AgentTaskGateDiagnosticProducer {
                id: truncate_bytes(&record.producer.id, MAX_DIAGNOSTIC_FIELD_BYTES, ""),
                schema: truncate_bytes(&record.producer.schema, MAX_DIAGNOSTIC_FIELD_BYTES, ""),
            },
            full_evidence_ref: truncate_bytes(
                &record.full_evidence_ref,
                MAX_DIAGNOSTIC_FIELD_BYTES,
                "",
            ),
        })
        .collect()
}

fn record_is_complete(record: &AgentTaskGateDiagnosticRecord) -> bool {
    !record.schema.is_empty()
        && !record.identity.is_empty()
        && !record.summary.is_empty()
        && !record.producer.id.is_empty()
        && !record.producer.schema.is_empty()
        && !record.full_evidence_ref.is_empty()
}

fn gate_evidence_ref(run_id: &str, gate_id: &str) -> String {
    format!("homeboy://agent-task/run/{run_id}/gates#gate={gate_id}")
}

/// Gate output names files under the checkout the gate ran in, which is the
/// promotion destination, not the next attempt's workspace. Shown verbatim, an
/// agent follows those absolute paths and edits the destination instead of
/// its own workspace, leaving the candidate unchanged and the destination
/// drifted from it. Paths are made relative to the checkout root, so they name
/// the same files in whatever workspace the agent runs in.
fn relative_to_checkout(failure: &mut AgentTaskCookLoopGateFailure, root: &str) {
    let root = root.trim_end_matches('/');
    if root.is_empty() {
        return;
    }
    let nested = format!("{root}/");
    let relative = |text: &str| text.replace(&nested, "").replace(root, ".");
    for text in [
        &mut failure.stdout_tail,
        &mut failure.stderr_tail,
        &mut failure.failure_excerpt,
        &mut failure.summary,
        &mut failure.agent_feedback,
    ] {
        *text = relative(text);
    }
}

fn worktree_root_hint(report: &AgentTaskPromotionReport) -> Option<String> {
    report
        .provenance
        .get("worktree_path")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn cook_feedback_report_schema() -> String {
    AGENT_TASK_COOK_FEEDBACK_REPORT_SCHEMA.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_task::{
        AgentTaskExecutor, AgentTaskLimits, AgentTaskPolicy, AgentTaskWorkspace,
        AgentToolExecutionLocation, AGENT_TASK_REQUEST_SCHEMA,
    };
    use crate::agent_task_gate::{AgentTaskGateEnvironment, AgentTaskGateFailureEvidence};
    use crate::agent_task_promotion::{
        AgentTaskPromotionNotification, AgentTaskPromotionSource, AgentTaskPromotionTarget,
        AGENT_TASK_PROMOTION_REPORT_SCHEMA,
    };

    /// #18916: a gate-fix retry hands the agent the previous candidate's gate
    /// output, so its workspace must contain that candidate. The destination
    /// was reset to the Cook base (#16292); the gate-guided retry checks the
    /// candidate's tree back out on the base, while a fresh retry still resets.
    #[test]
    fn gate_guided_retry_workspace_contains_the_previous_candidate() {
        use crate::agent_task_service::cook_attempt_workspace as workspace;
        let dir = tempfile::tempdir().expect("tempdir");
        let git = |args: &[&str]| {
            let output = homeboy_test_support::git::GitFixture::new(dir.path()).execute(
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ]
                .into_iter()
                .chain(args.iter().copied())
                .collect::<Vec<_>>(),
            );
            assert!(output.status.success(), "git {args:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q"]);
        std::fs::write(dir.path().join("BoxTree.php"), "<?php // base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        std::fs::write(
            dir.path().join("BoxTree.php"),
            "<?php // names the capture producer\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("Capture.php"), "<?php // new\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "homeboy: cook candidate"]);
        let candidate_sha = git(&["rev-parse", "HEAD"]);
        let tree_sha = git(&["rev-parse", "HEAD^{tree}"]);
        // The destination was reset to the Cook base before the retry.
        git(&["reset", "-q", "--hard", &base]);

        let mut promotion = promotion_report_with_changed_files(
            AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
            vec![failed_gate()],
            vec!["BoxTree.php".to_string(), "Capture.php".to_string()],
        );
        promotion.candidate = Some(crate::agent_task::AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: base.clone(),
            candidate_sha: candidate_sha.clone(),
            tree_sha,
        });
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion,
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("cook-1-attempt-1".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });
        let request = report.follow_up_request.expect("gate-fix follow-up");
        assert!(
            request.instructions.contains(&format!(
                "The workspace already contains the previous candidate `{candidate_sha}`"
            )),
            "{}",
            request.instructions
        );
        assert_eq!(
            workspace::gate_guided_candidate(&request).map(|c| c.candidate_sha),
            Some(candidate_sha.clone())
        );

        let recipe: crate::agent_task_service::AgentTaskCookRecipe =
            serde_json::from_value(json!({
                "schema": "homeboy/agent-task-cook-recipe/v1",
                "cook_id": "cook-1",
                "attempts": [],
                "promotion_transport": null,
                "gate_policy": null,
                "retry_budget": null,
                "finalization": { "task_base_sha": base },
                "source_refs": [],
                "runtime_generation": "test",
                "sensitive_mappings": [],
                "harvest_context": {},
            }))
            .expect("recipe");
        let evidence = workspace::prepare_gate_guided_attempt_workspace(
            &recipe,
            &request,
            dir.path(),
            "cook-1-attempt-2",
        )
        .unwrap()
        .expect("the reset destination is moved onto the candidate");
        assert_eq!(evidence["candidate"], candidate_sha.as_str());
        // HEAD stays the Cook base; the candidate is the working tree's change.
        assert_eq!(git(&["rev-parse", "HEAD"]), base);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("BoxTree.php")).unwrap(),
            "<?php // names the capture producer\n"
        );
        assert!(dir.path().join("Capture.php").exists());
        assert_eq!(
            git(&["diff", "--name-only", &base]),
            "BoxTree.php",
            "tracked changes are measured against the Cook base"
        );
        // Re-preparing a workspace that already holds the candidate is a no-op.
        assert!(workspace::prepare_gate_guided_attempt_workspace(
            &recipe,
            &request,
            dir.path(),
            "cook-1-attempt-2b",
        )
        .unwrap()
        .is_none());

        // A fresh (not gate-guided) retry keeps the #16292 reset to the base.
        assert!(workspace::prepare_gate_guided_attempt_workspace(
            &recipe,
            &source_request(),
            dir.path(),
            "cook-1-attempt-3",
        )
        .unwrap()
        .is_none());
        workspace::reset_attempt_workspace_to_base(dir.path(), &base, "cook-1-attempt-3")
            .unwrap()
            .expect("a fresh retry resets the candidate away");
        workspace::assert_attempt_workspace_at_base(dir.path(), &base).unwrap();
        assert!(!dir.path().join("Capture.php").exists());
    }

    /// An unchanged gate-guided attempt is `no_change` relative to the
    /// candidate it started from; its retry starts from that candidate again.
    #[test]
    fn unchanged_gate_guided_attempt_keeps_the_previous_candidate() {
        let candidate = json!({
            "base_sha": "base",
            "candidate_sha": "2784d784a",
            "tree_sha": "tree",
        });
        let mut request = source_request();
        request.inputs = json!({ "cook_loop": { "gate_guided_candidate": candidate } });
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: request,
            promotion_report: promotion_report_with_changed_files(
                AgentTaskPromotionStatus::Gate(GateVerdict::NoChanges),
                Vec::new(),
                Vec::new(),
            ),
            attempt: 2,
            max_attempts: 3,
            source_run_id: Some("cook-1-attempt-2".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });
        assert_eq!(
            report.metadata["no_change_relative_to_candidate"],
            candidate
        );
        let retry = report.follow_up_request.expect("no-change follow-up");
        assert_eq!(
            retry.inputs["cook_loop"]["gate_guided_candidate"],
            candidate
        );
    }

    #[test]
    fn gate_failure_excerpt_reaches_gate_fix_prompt() {
        let mut gate = failed_gate();
        gate.stdout = "running 2 tests\ntest parser::rejects_empty ... FAILED\n\nfailures:\n    parser::rejects_empty\n\ntest result: FAILED. 1 passed; 1 failed".to_string();
        gate.stderr = "at /tmp/homeboy@fix-3676/crates/demo/src/parser.rs:42".to_string();
        gate.cwd = Some(crate::agent_task_gate::AgentTaskGateCwdEvidence {
            requested: "/tmp/homeboy@fix-3676".to_string(),
            effective: "/tmp/homeboy@fix-3676/crates/demo".to_string(),
        });
        let options = |source_request: AgentTaskRequest| AgentTaskCookLoopOptions {
            source_request,
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![gate.clone()],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-16218".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        };
        let report = evaluate_cook_loop(options(source_request()));
        let excerpt = &report.failed_gates[0].failure_excerpt;
        assert!(excerpt.contains("exit code: 101"), "{excerpt}");
        assert!(excerpt.contains("parser::rejects_empty"), "{excerpt}");
        assert!(excerpt
            .contains("cwd: /tmp/homeboy@fix-3676/crates/demo (requested /tmp/homeboy@fix-3676)"));
        // The gate ran in the promotion destination; the next attempt sees the
        // same files relative to its own workspace, never the destination path.
        let request = report.follow_up_request.expect("follow-up request");
        let agent_excerpt = request.inputs["cook_loop"]["failed_gates"][0]["failure_excerpt"]
            .as_str()
            .expect("agent excerpt")
            .to_string();
        assert!(
            agent_excerpt.contains("cwd: crates/demo (requested .)"),
            "{agent_excerpt}"
        );
        assert!(
            agent_excerpt.contains("at crates/demo/src/parser.rs:42"),
            "{agent_excerpt}"
        );
        assert!(request.instructions.contains(GATE_FAILURE_PROMPT_HEADING));
        assert!(request.instructions.contains(agent_excerpt.as_str()));
        assert!(!request.instructions.contains("/tmp/homeboy@fix-3676"));

        // A second gate-fix attempt replaces, never accumulates, the section.
        let second = evaluate_cook_loop(options(request))
            .follow_up_request
            .expect("second follow-up");
        assert_eq!(
            second
                .instructions
                .matches(GATE_FAILURE_PROMPT_HEADING)
                .count(),
            1
        );
    }

    #[test]
    fn workspace_mutation_gate_feedback_precedes_its_excerpt_in_gate_fix_prompt() {
        let feedback = "The gate `npm run build` rewrote tracked candidate files (src/a.ts). Lab gates must leave non-generated candidate files unchanged. Change the gate to check those files without rewriting them.";
        let mut gate = failed_gate();
        gate.stderr = "the gate modified tracked files: src/a.ts".to_string();
        gate.failure_evidence.as_mut().unwrap().agent_feedback = feedback.to_string();
        gate.workspace_mutation = Some(crate::agent_task_gate::AgentTaskGateWorkspaceMutation {
            differing_paths: vec!["src/a.ts".to_string()],
            generated_paths_restored: vec!["dist/app.js".to_string()],
            expected_tree: "aaa".to_string(),
            actual_tree: "bbb".to_string(),
            path_comparison_error: None,
        });
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![gate],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-19754".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });
        let request = report.follow_up_request.expect("follow-up request");
        let excerpt = request.inputs["cook_loop"]["failed_gates"][0]["failure_excerpt"]
            .as_str()
            .expect("agent excerpt");
        assert!(
            request
                .instructions
                .contains(&format!("{feedback}\n\n```text\n{excerpt}\n```")),
            "{}",
            request.instructions
        );
    }

    #[test]
    fn review_test_failing_ids_reach_gate_fix_prompt_despite_stdout_cap() {
        let (stdout, stderr) = crate::agent_task_gate::huge_review_test_failure_capture();
        let failing = "homeboy-agents::agent_task_gate::tests::needle_gate_regression";
        let mut gate = failed_gate();
        gate.failure_evidence = Some(crate::agent_task_gate::gate_failure_evidence(
            "homeboy review test homeboy",
            100,
            &stdout,
            &stderr,
            None,
        ));
        gate.stdout = stdout;
        gate.stderr = stderr;
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![gate],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-18130".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });
        let request = report.follow_up_request.expect("follow-up request");
        assert!(
            request.instructions.contains(failing),
            "{}",
            request.instructions
        );
        assert!(request.instructions.contains("needle mismatch"));
        let failed = &request.inputs["cook_loop"]["failed_gates"][0];
        assert!(failed["agent_feedback"].as_str().unwrap().contains(failing));
        assert!(failed["failure_excerpt"]
            .as_str()
            .unwrap()
            .contains(failing));
    }

    /// #20313: the gate-fix attempt starts from the lint gate's findings and
    /// its output tail, not from the bare gate command.
    #[test]
    fn review_lint_findings_reach_gate_fix_prompt() {
        let stdout = crate::agent_task_gate::review_lint_failure_stdout();
        let command = "homeboy review lint data-machine --changed-since origin/main";
        let mut gate = failed_gate();
        gate.exit_code = 1;
        gate.failure_evidence = Some(crate::agent_task_gate::gate_failure_evidence(
            command, 1, &stdout, "", None,
        ));
        gate.stdout = stdout;
        gate.stderr = String::new();
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![gate],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-20313".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });
        let request = report.follow_up_request.expect("follow-up request");
        for needle in [
            "assets/js/editor.js:12 [eslint] jsdoc/require-param",
            "inc/Abilities/Flow.php:88 [phpcs] WordPress.Security.EscapeOutput.OutputNotEscaped",
            "inc/Core/Steps.php:141 [phpstan] function.alreadyNarrowedType",
            "Call to function is_array() with array will always evaluate to true.",
            "exit code: 1",
            "output tail:",
        ] {
            assert!(
                request.instructions.contains(needle),
                "{needle}: {}",
                request.instructions
            );
        }
    }

    #[test]
    fn red_gate_creates_follow_up_request_with_failure_evidence_and_diff() {
        let mut source = source_request();
        source.executor.model = Some("provider/model".to_string());
        source.executor.config = json!({
            "client_context": { "conversation_id": "distinct-context" },
            "provider_plugin_paths": ["/provider/plugin"],
            "runtime_env": { "PI_CONFIG_CONTENT": "distinct-policy" },
            "runtime_overlays": [{ "source": "/runtime/overlay" }],
            "workspace_root": "/source/workspace",
        });
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source.clone(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![failed_gate()],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-3676".to_string()),
            current_diff: "diff --git a/src/lib.rs b/src/lib.rs".to_string(),
            review_form: None,
            metadata: Value::Null,
        });

        assert_eq!(report.status, AgentTaskCookLoopStatus::RetryRequested);
        assert_eq!(report.retry_budget_remaining, 2);
        assert_eq!(report.failed_gates.len(), 1);
        let request = report.follow_up_request.expect("follow-up request");
        assert_eq!(request.task_id, "cook-homeboy-gate-fix-2");
        assert_eq!(request.executor, source.executor);
        assert!(request
            .instructions
            .starts_with(source.instructions.trim_end()));
        assert!(request.instructions.contains(GATE_FAILURE_PROMPT_HEADING));
        assert_eq!(
            request.metadata["cook_loop"]["kind"],
            "deterministic-gate-feedback"
        );
        // A visible gate hands the agent its full command and output.
        assert!(request.inputs.to_string().contains("opaque-gate"));
        assert!(request.inputs.to_string().contains("boom"));
        assert_eq!(
            request.inputs["cook_loop"]["failed_gates"][0]["exit_code"],
            101
        );
        assert_eq!(
            request.inputs["cook_loop"]["current_diff"],
            "diff --git a/src/lib.rs b/src/lib.rs"
        );
        assert_eq!(
            request.source_refs[0].uri,
            "homeboy://agent-task/run/run-3676"
        );
        assert_eq!(request.workspace.mode, AgentTaskWorkspaceMode::Existing);
        assert!(request.policy.permits_workspace_read_tool());
        assert_eq!(
            request.policy.tools.execution_location_for("read"),
            AgentToolExecutionLocation::Runner
        );
        assert_eq!(request.policy.write, "patch");
    }

    #[test]
    fn gate_output_decides_environment_stop_or_candidate_retry() {
        for (output, environment) in [
            (
                "Error: spawn /gate-home/.studio/php-bin/8.4.27-studio-1/php ENOENT",
                true,
            ),
            (
                "failed to spawn php: No such file or directory (os error 2)",
                true,
            ),
            ("error: toolchain 'nightly' is not installed", true),
            ("No space left on device", true),
            ("inode exhaustion on /tmp", true),
            ("lab_workspace_dependency_hydration failed", true),
            (
                "Lab workspace dependency hydration failed: provider `pnpm` exited 1 (stderr: ERR_PNPM_OUTDATED_LOCKFILE) in `/runner/workspace`",
                true,
            ),
            ("gh: HTTP 401: Bad credentials", true),
            ("workspace staging failed: connection closed", true),
            ("assertion failed: left == right", false),
            (
                "test workspace::staging_enospc ... ok\ntest actual_failure ... FAILED\ntest result: FAILED. 1 passed; 1 failed",
                false,
            ),
            (
                "failed to open fixture.json: No such file or directory",
                false,
            ),
        ] {
            for unchanged in [false, true] {
                let mut gate = failed_gate();
                // Simulate older reports carrying a candidate-regression verdict.
                gate.stderr = output.to_string();
                let mut promotion = promotion_report(
                    if unchanged {
                        AgentTaskPromotionStatus::Gate(GateVerdict::NoChangesGateFailed)
                    } else {
                        AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
                    },
                    vec![gate],
                );
                if unchanged {
                    promotion.changed_files.clear();
                }
                let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
                    source_request: source_request(),
                    promotion_report: promotion,
                    attempt: 1,
                    max_attempts: 3,
                    source_run_id: Some("run-environment".to_string()),
                    current_diff: "candidate patch".to_string(),
                    review_form: None,
                    metadata: Value::Null,
                });
                if environment {
                    assert_eq!(
                        report.status,
                        AgentTaskCookLoopStatus::BlockedEnvironment,
                        "{output}"
                    );
                    assert!(report.follow_up_request.is_none());
                    assert_eq!(report.retry_budget_remaining, 2);
                    assert!(report.quality.summary.contains(output));
                    assert!(report.quality.summary.contains("gate `"));
                } else {
                    assert_eq!(
                        report.status,
                        AgentTaskCookLoopStatus::RetryRequested,
                        "{output}"
                    );
                    assert!(report.follow_up_request.is_some());
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn supervised_gate_budget_never_dispatches_candidate_or_no_change_repair() {
        use crate::agent_task_gate::*;
        use std::{sync::Arc, time::Duration};
        let worktree = tempfile::tempdir().expect("worktree");
        for no_progress in [true, false] {
            let supervision = GateSupervision {
                timeout: Duration::from_millis(if no_progress { 1000 } else { 30 }),
                no_progress_timeout: Duration::from_millis(if no_progress { 30 } else { 1000 }),
                heartbeat_interval: Duration::from_millis(10),
                on_spawn: Arc::new(|_, _| Ok(())),
                on_heartbeat: Arc::new(|_| Ok(())),
                placement_override: Arc::new(|| None),
                is_cancelled: Arc::new(|| false),
            };
            let gate = run_gate_command_with_supervision(
                worktree.path(),
                1,
                "sleep 1",
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
                None,
                Some(&supervision),
                &AgentTaskGateEnvironmentPolicy::default(),
                &[],
            )
            .expect("supervised report");
            assert_eq!(
                gate.failure_evidence.as_ref().unwrap().classification,
                AgentTaskGateFailureClassification::ExecutionBudget
            );
            for unchanged in [false, true] {
                // An older persisted report may have both a candidate-code label
                // and a candidate-regression comparison. Typed termination wins.
                let mut gate = gate.clone();
                gate.failure_evidence.as_mut().unwrap().classification =
                    AgentTaskGateFailureClassification::CandidateCode;
                gate.baseline_comparison = failed_gate().baseline_comparison;
                let mut promotion = promotion_report(
                    if unchanged {
                        AgentTaskPromotionStatus::Gate(GateVerdict::NoChangesGateFailed)
                    } else {
                        AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
                    },
                    vec![gate],
                );
                if unchanged {
                    promotion.changed_files.clear();
                }
                let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
                    source_request: source_request(),
                    promotion_report: promotion,
                    attempt: 1,
                    max_attempts: 3,
                    source_run_id: None,
                    current_diff: String::new(),
                    review_form: None,
                    metadata: Value::Null,
                });
                assert_eq!(report.status, AgentTaskCookLoopStatus::GateBudgetExceeded);
                assert!(report.follow_up_request.is_none());
                assert_eq!(report.retry_budget_remaining, 2);
            }
        }
    }

    #[test]
    fn unclassified_candidate_gate_failure_does_not_spend_remediation_budget() {
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![AgentTaskGateReport::new(
                    "gate-1",
                    vec![
                        "sh".to_string(),
                        "-lc".to_string(),
                        "opaque-gate".to_string(),
                    ],
                    1,
                    "",
                    "candidate gate failure",
                    Some(AgentTaskGateFailureEvidence {
                        classification: AgentTaskGateFailureClassification::CandidateCode,
                        summary: "candidate gate failed".to_string(),
                        command: "opaque-gate".to_string(),
                        exit_code: 1,
                        stdout_tail: String::new(),
                        stderr_tail: "candidate gate failure".to_string(),
                        failed_tests: Vec::new(),
                        agent_feedback: "Fix the candidate gate failure.".to_string(),
                        diagnostics: Vec::new(),
                    }),
                    AgentTaskGateVisibility::Visible,
                    AgentTaskGateRevealPolicy::FullEvidence,
                    AgentTaskGateEnvironment::default(),
                )],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-provisional".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });

        assert_eq!(report.status, AgentTaskCookLoopStatus::RetriesExhausted);
        assert!(report.follow_up_request.is_none());
    }

    #[test]
    fn intrinsic_failures_cannot_be_accepted_or_finalized_from_a_red_baseline() {
        for classification in [
            AgentTaskGateFailureClassification::GateDeclaration,
            AgentTaskGateFailureClassification::ZeroTestsSelected,
        ] {
            let mut gate = failed_gate();
            gate.failure_evidence
                .as_mut()
                .expect("failure evidence")
                .classification = classification;
            gate.baseline_comparison
                .as_mut()
                .expect("comparison")
                .result = crate::agent_task_gate::AgentTaskGateDifferentialResult::BaselineRed;
            gate.baseline_comparison
                .as_mut()
                .expect("comparison")
                .matches_candidate_failure = true;
            gate.accept_inherited_failure();
            assert_eq!(gate.status, AgentTaskGateStatus::Failed);

            // Defend persisted reports too: a malformed historical status cannot
            // make an intrinsic failure eligible for explicit acceptance.
            gate.status = AgentTaskGateStatus::AcceptedInheritedFailure;
            let promotion = promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![gate],
            );
            assert!(!promotion.finalization_eligible());
        }
    }

    /// An inconclusive baseline must not retry and must not excuse the
    /// candidate. `should_retry` already refuses to spend an attempt unless
    /// every failed gate proved `CandidateRegression`, so the run is terminal
    /// on that alone -- it does not need a status of its own, and giving it one
    /// reported a red candidate gate as broken infrastructure. The specific
    /// reason now travels on `baseline_comparison.diagnostic`.
    #[test]
    fn inconclusive_baseline_replay_is_terminal_without_excusing_the_candidate() {
        let mut gate = failed_gate();
        gate.baseline_comparison
            .as_mut()
            .expect("comparison")
            .result = crate::agent_task_gate::AgentTaskGateDifferentialResult::Inconclusive;
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![gate],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-inconclusive".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });

        // Terminal: no attempt is spent on a comparison that proved nothing.
        assert!(report.follow_up_request.is_none());
        // The candidate gate is red and stays the candidate's problem.
        assert_eq!(report.status, AgentTaskCookLoopStatus::RetriesExhausted);
        // No infrastructure remediation is asserted, because none was proven.
        assert!(report.metadata.get("baseline_inconclusive").is_none());
        assert_ne!(
            report.metadata["failure_origin"],
            "baseline_replay_inconclusive"
        );
    }

    #[test]
    fn ordered_fail_fast_skip_does_not_block_a_proven_candidate_regression() {
        let skipped = AgentTaskGateReport::skipped(
            "gate-2",
            vec![
                "sh".to_string(),
                "-lc".to_string(),
                "later-gate".to_string(),
            ],
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            "gate-1",
        );
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![failed_gate(), skipped],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-ordered-fail-fast".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });

        assert_eq!(report.status, AgentTaskCookLoopStatus::RetryRequested);
        assert_eq!(report.failed_gates.len(), 1);
        assert_eq!(report.failed_gates[0].gate_id, "gate-1");
    }

    #[test]
    fn continue_all_feedback_uses_the_first_failing_gate() {
        let mut later_failure = failed_gate();
        later_failure.id = "gate-2".to_string();
        later_failure.command[2] = "broad-gate".to_string();
        later_failure
            .failure_evidence
            .as_mut()
            .expect("evidence")
            .command = "broad-gate".to_string();
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![failed_gate(), later_failure],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-first-failure".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });

        assert_eq!(report.failed_gates.len(), 2);
        let request = report.follow_up_request.expect("follow-up request");
        assert_eq!(
            request.inputs["cook_loop"]["failed_gates"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
        assert_eq!(
            request.inputs["cook_loop"]["failed_gates"][0]["gate_id"],
            "gate-1"
        );
        assert!(!request.instructions.contains("broad-gate"));
    }

    #[test]
    fn exhausted_retry_budget_stops_without_follow_up_request() {
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![failed_gate()],
            ),
            attempt: 2,
            max_attempts: 2,
            source_run_id: Some("run-3676".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });

        assert_eq!(report.status, AgentTaskCookLoopStatus::RetriesExhausted);
        assert_eq!(report.retry_budget_remaining, 0);
        assert!(report.follow_up_request.is_none());
        assert_eq!(report.failed_gates[0].stderr_tail, "boom");
    }

    #[test]
    fn green_completion_does_not_create_follow_up_request() {
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Applied,
                vec![green_gate()],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: None,
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });

        assert_eq!(report.status, AgentTaskCookLoopStatus::GreenCompleted);
        assert!(report.failed_gates.is_empty());
        assert!(report.follow_up_request.is_none());
        assert_eq!(
            report.quality.classification,
            AgentTaskCookLoopQualityClassification::VerifiedPatch
        );
    }

    /// A gate the shell rejects fails identically on candidate and baseline.
    /// The declaration is what is broken, so it must not read as an
    /// inherited `baseline_red` (Extra-Chill/homeboy#15305).
    #[test]
    fn shell_rejected_gate_reports_declaration_not_baseline_red() {
        let mut rejected = failed_gate();
        if let Some(evidence) = rejected.failure_evidence.as_mut() {
            evidence.classification = AgentTaskGateFailureClassification::GateDeclaration;
        }
        rejected.baseline_comparison =
            Some(crate::agent_task_gate::AgentTaskGateBaselineComparison {
                base_ref: "base".to_string(),
                exit_code: 2,
                failure_fingerprint: "sh: 1: set: Illegal option -o pipefail".to_string(),
                matches_candidate_failure: true,
                result: crate::agent_task_gate::AgentTaskGateDifferentialResult::BaselineRed,
                diagnostic: None,
                failure_attribution: None,
            });
        // The baseline replay's matching failure must not convert a broken
        // declaration into an accepted inherited failure.
        rejected.accept_inherited_failure();
        assert_eq!(rejected.status, AgentTaskGateStatus::Failed);
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![rejected],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-shell-rejected".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });
        assert_eq!(
            report.status,
            AgentTaskCookLoopStatus::GateDeclarationInvalid
        );
        assert!(report.follow_up_request.is_none());
    }

    #[test]
    fn accepted_inherited_failure_reports_baseline_red_without_retrying() {
        let mut inherited = failed_gate();
        inherited.status = AgentTaskGateStatus::AcceptedInheritedFailure;
        inherited.baseline_comparison =
            Some(crate::agent_task_gate::AgentTaskGateBaselineComparison {
                base_ref: "base".to_string(),
                exit_code: 1,
                failure_fingerprint: "rustup unavailable".to_string(),
                matches_candidate_failure: true,
                result: crate::agent_task_gate::AgentTaskGateDifferentialResult::BaselineRed,
                diagnostic: None,
                failure_attribution: None,
            });
        let baseline_red = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![inherited],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-inherited".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });
        assert_eq!(baseline_red.status, AgentTaskCookLoopStatus::BaselineRed);
        assert_eq!(baseline_red.failed_gates.len(), 1);
        assert!(baseline_red.follow_up_request.is_none());
        assert_eq!(
            baseline_red.metadata["failure_origin"],
            "inherited_infrastructure"
        );
    }

    #[test]
    fn ordered_fail_fast_inherited_then_regression_is_not_a_baseline_red_verdict() {
        let mut inherited = failed_gate();
        inherited.baseline_comparison =
            Some(crate::agent_task_gate::AgentTaskGateBaselineComparison {
                base_ref: "base".to_string(),
                exit_code: 1,
                failure_fingerprint: "shared failure".to_string(),
                matches_candidate_failure: true,
                result: crate::agent_task_gate::AgentTaskGateDifferentialResult::BaselineRed,
                diagnostic: None,
                failure_attribution: None,
            });
        inherited.accept_inherited_failure();
        let mut regression = failed_gate();
        regression.id = "gate-2".to_string();
        let feedback = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![inherited, regression],
            ),
            attempt: 1,
            max_attempts: 1,
            source_run_id: None,
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });
        assert_eq!(
            feedback.status,
            AgentTaskCookLoopStatus::Gate(GateVerdict::GateFailed)
        );
        assert_eq!(feedback.metadata["baseline_red"], true);
        assert_eq!(feedback.failed_gate_results.len(), 1);
        assert_eq!(feedback.failed_gate_results[0].id, "gate-2");
    }

    #[test]
    fn no_changed_files_are_terminal_noop_feedback() {
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report_with_changed_files(
                AgentTaskPromotionStatus::Applied,
                vec![green_gate()],
                Vec::new(),
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-4324".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });

        assert_eq!(
            report.status,
            AgentTaskCookLoopStatus::Gate(GateVerdict::NoChanges)
        );
        assert_eq!(
            report.quality.classification,
            AgentTaskCookLoopQualityClassification::NoChanges
        );
        assert!(report.quality.summary.contains("no changed files"));
        assert!(report.follow_up_request.is_none());
    }

    #[test]
    fn verified_no_op_completes_and_failed_no_op_is_terminal_failure() {
        let intentional = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report_with_changed_files(
                AgentTaskPromotionStatus::VerifiedNoChanges,
                vec![green_gate()],
                Vec::new(),
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-intentional-no-change".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: json!({
                "intentional_no_change": {
                    "schema": "homeboy/intentional-no-change/v1",
                    "verdict": "blocked",
                    "inspected_revision": "abc123",
                    "next_action": "Add the missing owning-layer contract.",
                    "source_evidence": ["homeboy://evidence/provider-review"],
                }
            }),
        });
        assert_eq!(
            intentional.status,
            AgentTaskCookLoopStatus::IntentionalNoChange
        );
        assert_eq!(
            intentional.quality.classification,
            AgentTaskCookLoopQualityClassification::IntentionalNoChange
        );
        let declaration = intentional.intentional_no_change.unwrap();
        assert_eq!(
            declaration.verdict,
            AgentTaskIntentionalNoChangeVerdict::Blocked
        );
        assert_eq!(
            declaration.next_action,
            "Add the missing owning-layer contract."
        );
        assert_eq!(
            declaration.source_evidence,
            vec!["homeboy://evidence/provider-review"]
        );
        assert!(intentional.follow_up_request.is_none());

        let verified = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report_with_changed_files(
                AgentTaskPromotionStatus::VerifiedNoChanges,
                vec![green_gate()],
                Vec::new(),
            ),
            // Budget exhausted: a change task that changed nothing stays a
            // terminal no-change outcome, never a green candidate, even when
            // its unchanged tree passed the gates. With budget, it retries
            // instead (#15364, #15294, see below).
            attempt: 1,
            max_attempts: 1,
            source_run_id: Some("run-verified-no-op".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });
        assert_eq!(
            verified.status,
            AgentTaskCookLoopStatus::Gate(GateVerdict::NoChanges)
        );
        assert_eq!(
            verified.quality.classification,
            AgentTaskCookLoopQualityClassification::NoChanges
        );
        assert!(verified.follow_up_request.is_none());

        let failed = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report_with_changed_files(
                AgentTaskPromotionStatus::Gate(GateVerdict::NoChangesGateFailed),
                vec![failed_gate()],
                Vec::new(),
            ),
            attempt: 1,
            max_attempts: 1,
            source_run_id: Some("run-failed-no-op".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });
        assert_eq!(
            failed.status,
            AgentTaskCookLoopStatus::Gate(GateVerdict::NoChangesGateFailed)
        );
        assert!(failed.follow_up_request.is_none());
    }

    /// #15364: an attempt that changed nothing is fed back like a red gate
    /// while budget remains, keeping the original task and adding feedback.
    #[test]
    fn no_change_on_a_change_task_retries_with_feedback() {
        let mut incomplete = valid_review_form();
        incomplete.completion =
            Some(crate::agent_task_review_dossier::AiReviewCompletion::Incomplete);
        incomplete.incomplete_reason = "The candidate regressed parity; reverted.".to_string();
        let options = |status, gates, run| AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report_with_changed_files(status, gates, Vec::new()),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some(run),
            current_diff: String::new(),
            review_form: Some(incomplete.clone()),
            metadata: Value::Null,
        };

        let verified = evaluate_cook_loop(options(
            AgentTaskPromotionStatus::VerifiedNoChanges,
            vec![green_gate()],
            "run-empty".to_string(),
        ));
        assert_eq!(verified.status, AgentTaskCookLoopStatus::RetryRequested);
        let request = verified.follow_up_request.expect("no-change follow-up");
        assert_eq!(request.task_id, "cook-homeboy-no-change-2");
        // Homeboy authors no feedback prose: the model sees the operator's
        // prompt, and the feedback is data for the operator's template.
        assert_eq!(request.instructions, source_request().instructions);
        assert_eq!(request.inputs["cook_loop"]["no_change_feedback"], true);
        // An agent that gave up says why; the next attempt starts from it.
        assert_eq!(
            request.inputs["cook_loop"]["incomplete_reason"],
            "The candidate regressed parity; reverted."
        );
        assert_eq!(request.inputs["cook_loop"]["max_attempts"], 3);
        assert_eq!(request.inputs["cook_loop"]["next_attempt"], 2);
        assert_eq!(request.metadata["cook_loop"]["kind"], "no-change-feedback");
        assert_eq!(request.expected_artifacts, vec!["patch".to_string()]);
        assert!(request
            .source_refs
            .iter()
            .any(|source| source.uri == "homeboy://agent-task/run/run-empty"));

        let failed = evaluate_cook_loop(options(
            AgentTaskPromotionStatus::Gate(GateVerdict::NoChangesGateFailed),
            vec![failed_gate()],
            "run-empty-red".to_string(),
        ));
        assert_eq!(failed.status, AgentTaskCookLoopStatus::RetryRequested);
        let request = failed.follow_up_request.expect("no-change follow-up");
        assert_eq!(request.instructions, source_request().instructions);
        assert_eq!(
            request.inputs["cook_loop"]["failed_gates"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
    }

    /// #16189: each follow-up renders from the operator's base prompt, so a
    /// template applied to one attempt is replaced, never stacked, on the next.
    #[test]
    fn prompt_template_follow_ups_keep_the_operator_base_prompt() {
        let base = source_request().instructions;
        let mut templated = source_request();
        templated.instructions = format!("{base}\n\nattempt template text");
        templated.metadata = json!({
            crate::agent_task_prompt_template::BASE_INSTRUCTIONS_METADATA_KEY: base,
        });
        let options = |source_request, status, gates: Vec<_>| AgentTaskCookLoopOptions {
            source_request,
            promotion_report: promotion_report_with_changed_files(status, gates, Vec::new()),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-template-base".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        };

        let no_change = evaluate_cook_loop(options(
            templated.clone(),
            AgentTaskPromotionStatus::VerifiedNoChanges,
            vec![green_gate()],
        ))
        .follow_up_request
        .expect("no-change follow-up");
        let gate_fix = evaluate_cook_loop(AgentTaskCookLoopOptions {
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![failed_gate()],
            ),
            ..options(
                templated,
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                Vec::new(),
            )
        })
        .follow_up_request
        .expect("gate-fix follow-up");
        for request in [no_change, gate_fix] {
            assert!(
                !request.instructions.contains("attempt template text"),
                "{}: a prior attempt's template stacked: {}",
                request.task_id,
                request.instructions
            );
            assert!(request.instructions.starts_with(&base));
            assert_eq!(
                request.metadata[crate::agent_task_prompt_template::BASE_INSTRUCTIONS_METADATA_KEY],
                base,
                "{}: the next attempt must still know the operator base",
                request.task_id
            );
            assert!(request.metadata["cook_loop"]["kind"].is_string());
        }
    }

    /// #15294: an attempt Homeboy proved unchanged promotes as `NoChanges`
    /// with no gates. It retries within the attempt budget and, once the
    /// budget is spent, ends as a no-change outcome rather than green.
    #[test]
    fn ungated_no_change_attempt_retries_then_terminates_as_no_changes() {
        let options = |attempt| AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report_with_changed_files(
                AgentTaskPromotionStatus::Gate(GateVerdict::NoChanges),
                Vec::new(),
                Vec::new(),
            ),
            attempt,
            max_attempts: 3,
            source_run_id: Some(format!("run-unchanged-{attempt}")),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        };

        let retry = evaluate_cook_loop(options(1));
        assert_eq!(retry.status, AgentTaskCookLoopStatus::RetryRequested);
        let request = retry.follow_up_request.expect("no-change follow-up");
        assert_eq!(request.metadata["cook_loop"]["kind"], "no-change-feedback");
        assert_eq!(retry.retry_budget_remaining, 2);

        let exhausted = evaluate_cook_loop(options(3));
        assert_eq!(
            exhausted.status,
            AgentTaskCookLoopStatus::Gate(GateVerdict::NoChanges)
        );
        assert_eq!(
            exhausted.quality.classification,
            AgentTaskCookLoopQualityClassification::NoChanges
        );
        assert!(exhausted.follow_up_request.is_none());
    }

    #[test]
    fn no_change_without_a_change_contract_or_with_a_declaration_does_not_retry() {
        let mut review_only = source_request();
        review_only.expected_artifacts.clear();
        review_only.policy.write = "none".to_string();
        let review = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: review_only,
            promotion_report: promotion_report_with_changed_files(
                AgentTaskPromotionStatus::VerifiedNoChanges,
                vec![green_gate()],
                Vec::new(),
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-review".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });
        assert_eq!(review.status, AgentTaskCookLoopStatus::GreenCompleted);
        assert!(review.follow_up_request.is_none());

        // An existing committed candidate on the destination is not a no-op.
        let reviewed_candidate = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report_with_changed_files(
                AgentTaskPromotionStatus::VerifiedNoChanges,
                vec![green_gate()],
                vec!["src/lib.rs".to_string()],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-reviewed".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });
        assert!(reviewed_candidate
            .follow_up_request
            .as_ref()
            .is_none_or(|request| request.metadata["cook_loop"]["kind"] != "no-change-feedback"));
    }

    #[test]
    fn large_patch_shape_is_flagged_before_success() {
        let changed_files = (0..=20)
            .map(|index| format!("src/generated/file_{index}.rs"))
            .collect();
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report_with_changed_files(
                AgentTaskPromotionStatus::Applied,
                vec![green_gate()],
                changed_files,
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-4327".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        });

        assert_eq!(report.status, AgentTaskCookLoopStatus::GreenCompleted);
        assert_eq!(
            report.quality.classification,
            AgentTaskCookLoopQualityClassification::LargeOrRiskyPatch
        );
        assert!(report
            .quality
            .signals
            .contains(&"changed_files=21".to_string()));
    }

    #[test]
    fn producer_diagnostic_record_is_bounded_without_interpreting_its_contents() {
        let diagnostic: AgentTaskGateDiagnosticRecord = serde_json::from_str(include_str!(
            "../../../tests/fixtures/agent_task_gate_feedback/producer-diagnostic-record.json"
        ))
        .expect("producer diagnostic fixture");
        let gate = AgentTaskGateReport::new(
            "gate-1",
            vec!["opaque-gate".to_string()],
            1,
            "producer output is opaque",
            String::new(),
            Some(AgentTaskGateFailureEvidence {
                classification: AgentTaskGateFailureClassification::CandidateCode,
                summary: "producer reported a failure".to_string(),
                command: "opaque-gate".to_string(),
                exit_code: 1,
                stdout_tail: String::new(),
                stderr_tail: String::new(),
                failed_tests: Vec::new(),
                agent_feedback: "Use the structured diagnostic.".to_string(),
                diagnostics: vec![diagnostic],
            }),
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            AgentTaskGateEnvironment::default(),
        );

        let failure = gate_failure(&gate, Some("run-1"));

        assert_eq!(failure.diagnostics.len(), 1);
        assert_eq!(failure.diagnostics[0].identity, "rule:stable-identity");
        assert_eq!(
            failure.diagnostics[0].source_location.as_deref(),
            Some("opaque://source/42")
        );
        assert_eq!(
            failure.diagnostics[0].suggested_actions,
            vec!["Apply the producer's remediation."]
        );
        assert_eq!(
            failure.full_evidence_ref.as_deref(),
            Some("homeboy://agent-task/run/run-1/gates#gate=gate-1")
        );
    }

    #[test]
    fn unparsed_output_keeps_a_persisted_full_evidence_ref() {
        let gate = AgentTaskGateReport::new(
            "gate-1",
            vec!["sh".to_string(), "-lc".to_string(), "npm test".to_string()],
            1,
            "unstructured failure",
            "details are retained in the gate report",
            None,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            AgentTaskGateEnvironment::default(),
        );

        let failure = gate_failure(&gate, Some("run-1"));

        assert!(failure.diagnostics.is_empty());
        assert!(failure.full_evidence_ref.as_deref().is_some_and(
            |reference| reference == "homeboy://agent-task/run/run-1/gates#gate=gate-1"
        ));
    }

    #[test]
    fn retry_fixtures_classify_regressing_and_improving_failure_sets() {
        let regressing: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/agent_task_gate_feedback/regressing-retry.json"
        ))
        .expect("regressing fixture");
        let improving: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/agent_task_gate_feedback/improving-retry.json"
        ))
        .expect("improving fixture");

        let failure = |identity: &str| AgentTaskCookLoopGateFailure {
            gate_id: "gate-1".to_string(),
            visibility: AgentTaskGateVisibility::Visible,
            reveal_policy: AgentTaskGateRevealPolicy::FullEvidence,
            command: "opaque-gate".to_string(),
            exit_code: 101,
            classification: AgentTaskGateFailureClassification::CandidateCode,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            failure_excerpt: String::new(),
            summary: String::new(),
            agent_feedback: String::new(),
            diagnostics: vec![AgentTaskCookLoopFailureDiagnostic {
                schema: "example/diagnostic/v7".to_string(),
                identity: identity.to_string(),
                summary: String::new(),
                source_location: None,
                suggested_actions: Vec::new(),
                producer: AgentTaskGateDiagnosticProducer {
                    id: "example-producer".to_string(),
                    schema: "example/producer-output/v7".to_string(),
                },
                full_evidence_ref: "homeboy://agent-task/run/run-1/gates#gate=gate-1".to_string(),
            }],
            full_evidence_ref: None,
        };
        let options = |previous_failure_set: Value| AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![failed_gate()],
            ),
            attempt: 2,
            max_attempts: 3,
            source_run_id: None,
            current_diff: String::new(),
            review_form: None,
            metadata: json!({"previous_failure_set": previous_failure_set}),
        };

        let regression = failure_progression(
            &options(regressing["previous_failure_set"].clone()),
            &[failure("policy:existing"), failure("policy:new")],
        );
        assert_eq!(
            regression.status,
            AgentTaskCookLoopFailureProgressionStatus::Regressing
        );
        assert_eq!(
            regression.added,
            regressing["current_failure_set"].as_array().unwrap()[1..]
        );

        let improvement = failure_progression(
            &options(improving["previous_failure_set"].clone()),
            &[failure("policy:remaining")],
        );
        assert_eq!(
            improvement.status,
            AgentTaskCookLoopFailureProgressionStatus::Improving
        );
        assert_eq!(
            improvement.removed,
            improving["previous_failure_set"].as_array().unwrap()[0..1]
        );

        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![failed_gate()],
            ),
            attempt: 2,
            max_attempts: 3,
            source_run_id: Some("run-regression".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: json!({"previous_failure_set": ["gate-previous"]}),
        });
        let request = report.follow_up_request.expect("regression retries");
        assert_eq!(
            request.inputs["cook_loop"]["retry_policy"],
            "new_failures_first"
        );
        assert_eq!(
            request.metadata["cook_loop"]["retry_policy"],
            "new_failures_first"
        );
    }

    #[test]
    fn producer_diagnostics_are_deduplicated_and_bounded() {
        let record = |identity: &str| AgentTaskGateDiagnosticRecord {
            schema: "example/diagnostic/v7".to_string(),
            identity: identity.to_string(),
            summary: "x".repeat(MAX_DIAGNOSTIC_FIELD_BYTES * 2),
            source_location: None,
            suggested_actions: (0..MAX_DIAGNOSTIC_ACTIONS + 1)
                .map(|_| "action".to_string())
                .collect(),
            producer: AgentTaskGateDiagnosticProducer {
                id: "example-producer".to_string(),
                schema: "example/producer-output/v7".to_string(),
            },
            full_evidence_ref: "homeboy://agent-task/run/run-1/gates#gate=gate-1".to_string(),
        };
        let diagnostics = bounded_diagnostics(&[record("policy:one"), record("policy:one")]);

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].identity, "policy:one");
        assert_eq!(diagnostics[0].summary.len(), MAX_DIAGNOSTIC_FIELD_BYTES);
        assert_eq!(
            diagnostics[0].suggested_actions.len(),
            MAX_DIAGNOSTIC_ACTIONS
        );
    }

    #[test]
    fn incomplete_producer_diagnostics_are_not_consumed() {
        let diagnostics = bounded_diagnostics(&[AgentTaskGateDiagnosticRecord {
            schema: "example/diagnostic/v7".to_string(),
            identity: "policy:missing-evidence".to_string(),
            summary: "The producer did not provide an evidence ref.".to_string(),
            source_location: None,
            suggested_actions: Vec::new(),
            producer: AgentTaskGateDiagnosticProducer {
                id: "example-producer".to_string(),
                schema: "example/producer-output/v7".to_string(),
            },
            full_evidence_ref: String::new(),
        }]);

        assert!(diagnostics.is_empty());
    }

    #[test]
    fn private_gate_reveal_policy_controls_what_reaches_the_follow_up_request() {
        let options = |reveal_policy| AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                vec![private_failed_gate(reveal_policy)],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-3688".to_string()),
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
        };

        let report = evaluate_cook_loop(options(AgentTaskGateRevealPolicy::SummaryOnly));
        // The operator-facing report keeps the evidence...
        assert_eq!(
            report.failed_gates[0].command,
            "./hidden-heldout-check --fixture secret"
        );
        assert_eq!(
            report.failed_gates[0].stdout_tail,
            "secret fixture mismatch"
        );
        // ...while the agent only learns that a private gate failed.
        let request = report.follow_up_request.expect("follow-up request");
        let agent_context = format!("{}\n{}", request.instructions, request.inputs);
        assert!(agent_context.contains("private deterministic gate gate-1 failed"));
        assert!(agent_context.contains("hidden evaluator details are withheld"));
        assert!(!agent_context.contains("./hidden-heldout-check"));
        assert!(!agent_context.contains("secret fixture mismatch"));
        assert!(!agent_context.contains("private evaluator stack trace"));

        let request = evaluate_cook_loop(options(AgentTaskGateRevealPolicy::FullEvidence))
            .follow_up_request
            .expect("follow-up request");
        let agent_context = format!("{}\n{}", request.instructions, request.inputs);
        assert!(agent_context.contains("./hidden-heldout-check"));
        assert!(agent_context.contains("secret fixture mismatch"));
    }

    fn valid_review_form() -> AiFilledReviewForm {
        AiFilledReviewForm {
            used_for: String::new(),
            evidence: Vec::new(),
            evidence_required: false,
            template_checks: Vec::new(),
            pr_title: "fix(agent-task): guard the reload render path".to_string(),
            summary: "Fix the reload crash.".to_string(),
            what_changed: vec!["Guard the null render path.".to_string()],
            completion: Some(crate::agent_task_review_dossier::AiReviewCompletion::Complete),
            incomplete_reason: String::new(),
            delivery: Vec::new(),
        }
    }

    #[test]
    fn pending_operator_feedback_turns_a_green_candidate_into_a_feedback_attempt() {
        // #17611: feedback on a green (or published) candidate is new work for
        // the same Cook, while budget remains; without budget it publishes.
        for (max_attempts, pending, follow_up) in
            [(2, true, true), (1, true, false), (2, false, false)]
        {
            let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
                source_request: source_request(),
                promotion_report: promotion_report(
                    AgentTaskPromotionStatus::Applied,
                    vec![green_gate()],
                ),
                attempt: 1,
                max_attempts,
                source_run_id: Some("run-feedback".to_string()),
                current_diff: String::new(),
                review_form: Some(valid_review_form()),
                metadata: json!({ "pending_operator_feedback": pending }),
            });
            assert_eq!(
                report.follow_up_request.is_some(),
                follow_up,
                "{max_attempts}/{pending}"
            );
            if let Some(request) = report.follow_up_request {
                assert_eq!(report.status, AgentTaskCookLoopStatus::RetryRequested);
                assert_eq!(request.workspace.mode, AgentTaskWorkspaceMode::Existing);
                assert_eq!(request.metadata["cook_loop"]["kind"], "operator-feedback");
                assert_eq!(request.inputs["cook_loop"]["operator_feedback"], true);
            } else {
                assert_eq!(report.status, AgentTaskCookLoopStatus::GreenCompleted);
            }
        }
    }

    #[test]
    fn green_change_with_incomplete_review_form_is_not_completed() {
        // #16051: gates prove the repository still passes, not that the task
        // was done. An agent that says it did not finish must not be published.
        let mut form = valid_review_form();
        form.completion = Some(crate::agent_task_review_dossier::AiReviewCompletion::Incomplete);
        form.incomplete_reason = "The regression test could not be run.".to_string();
        let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: source_request(),
            promotion_report: promotion_report(
                AgentTaskPromotionStatus::Applied,
                vec![green_gate()],
            ),
            attempt: 1,
            max_attempts: 3,
            source_run_id: Some("run-form-incomplete".to_string()),
            current_diff: String::new(),
            review_form: Some(form),
            metadata: Value::Null,
        });

        assert_eq!(
            report.status,
            AgentTaskCookLoopStatus::AgentReportedIncomplete
        );
        assert!(report.follow_up_request.is_none());
    }

    #[test]
    fn non_executed_gates_report_environment_unavailable_without_spending_retry_budget() {
        let mut error = homeboy_core::Error::new(
            homeboy_core::ErrorCode::RunnerLabTransportFailure,
            "runner gate did not return terminal artifact evidence",
            serde_json::json!({"stage":"terminal_projection", "job_id":"job-1"}),
        );
        error.retryable = Some(true);
        let gate = crate::agent_task_gate::placement::gate_non_execution_report(
            1,
            vec!["sh".to_string(), "-c".to_string(), "npm test".to_string()],
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            &error,
        );
        let max_attempts = 3;
        for (case, attempt, gates) in [
            ("deferred", 1, vec![deferred_gate()]),
            ("lab transport", 1, vec![green_gate(), gate.clone()]),
            ("lab transport on last attempt", 3, vec![green_gate(), gate]),
        ] {
            let report = evaluate_cook_loop(AgentTaskCookLoopOptions {
                source_request: source_request(),
                promotion_report: promotion_report(
                    AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable),
                    gates,
                ),
                attempt,
                max_attempts,
                source_run_id: Some("run-gate-unavailable".to_string()),
                current_diff: String::new(),
                review_form: None,
                metadata: Value::Null,
            });

            assert_eq!(
                report.status,
                AgentTaskCookLoopStatus::Gate(GateVerdict::GateEnvironmentUnavailable),
                "{case}"
            );
            assert!(report.follow_up_request.is_none(), "{case}");
            assert!(report.failed_gates.is_empty(), "{case}");
            assert!(report.failed_gate_results.is_empty(), "{case}");
            assert_eq!(
                report.retry_budget_remaining,
                max_attempts - attempt,
                "{case}"
            );
        }
    }

    fn source_request() -> AgentTaskRequest {
        AgentTaskRequest {
            schema: AGENT_TASK_REQUEST_SCHEMA.to_string(),
            task_id: "cook-homeboy".to_string(),
            group_key: Some("cook".to_string()),
            parent_plan_id: None,
            executor: AgentTaskExecutor {
                backend: "test".to_string(),
                selector: Some("fixture".to_string()),
                runtime_selection: None,
                required_capabilities: Vec::new(),
                secret_env: Vec::new(),
                model: None,
                config: Value::Null,
            },
            instructions: "Cook the issue".to_string(),
            inputs: Value::Null,
            source_refs: Vec::new(),
            workspace: AgentTaskWorkspace::default(),
            component_contracts: Vec::new(),
            policy: AgentTaskPolicy {
                write: "patch".into(),
                ..Default::default()
            },
            limits: AgentTaskLimits::default(),
            expected_artifacts: vec!["patch".to_string()],
            artifact_declarations: Vec::new(),
            output_declarations: Vec::new(),
            runtime_tools: Vec::new(),
            metadata: Value::Null,
        }
    }

    fn promotion_report(
        status: AgentTaskPromotionStatus,
        deterministic_gates: Vec<AgentTaskGateReport>,
    ) -> AgentTaskPromotionReport {
        promotion_report_with_changed_files(
            status,
            deterministic_gates,
            vec!["src/core/agent_task_gate.rs".to_string()],
        )
    }

    fn promotion_report_with_changed_files(
        status: AgentTaskPromotionStatus,
        deterministic_gates: Vec<AgentTaskGateReport>,
        changed_files: Vec<String>,
    ) -> AgentTaskPromotionReport {
        AgentTaskPromotionReport {
            candidate_ref: None,
            schema: AGENT_TASK_PROMOTION_REPORT_SCHEMA.to_string(),
            status,
            source: AgentTaskPromotionSource {
                kind: "aggregate".to_string(),
                task_id: "cook-homeboy".to_string(),
                run_id: Some("agent-task-run-1".to_string()),
                path: None,
            },
            to_worktree: "homeboy@fix-3676".to_string(),
            target: AgentTaskPromotionTarget {
                worktree: "homeboy@fix-3676".to_string(),
                path: Some("/tmp/homeboy@fix-3676".to_string()),
                branch: Some("fix/3676".to_string()),
                head: Some("abc123".to_string()),
                dirty: Some(true),
            },
            candidate: Some(crate::agent_task::AgentTaskCandidate {
                excluded_dependency_paths: 0,
                base_sha: "base".to_string(),
                candidate_sha: "patch".to_string(),
                tree_sha: "abc123".to_string(),
            }),
            changed_files,
            command_evidence: Vec::new(),
            deterministic_gates,
            gate_results: Vec::new(),
            verified_base: None,
            repository_integrity_evidence: None,
            provenance: json!({ "worktree_path": "/tmp/homeboy@fix-3676" }),
            operator_notification: AgentTaskPromotionNotification {
                status: if status == AgentTaskPromotionStatus::Applied {
                    "completed".to_string()
                } else {
                    "blocked".to_string()
                },
                message: "test promotion notification".to_string(),
                resumable_blocker: None,
                next_command: None,
            },
        }
    }

    #[test]
    fn gate_feedback_does_not_dispatch_for_known_flakes_only() {
        use crate::agent_task_gate::{AgentTaskGateFailureAttribution, AgentTaskGateFailureOrigin};

        let mut gate = failed_gate();
        gate.stdout = "test suite::flaky ... FAILED\n".into();
        gate.baseline_comparison
            .as_mut()
            .unwrap()
            .failure_attribution = Some(AgentTaskGateFailureAttribution {
            classification: AgentTaskGateFailureOrigin::CandidateBrokeGate,
            base_failures: vec![],
            head_failures: vec!["test:suite::flaky".into()],
            inherited_failures: vec![],
            new_failures: vec!["test:suite::flaky".into()],
            flaky_failures: vec!["test:suite::flaky".into()],
        });
        let evaluate = |gate| {
            evaluate_cook_loop(AgentTaskCookLoopOptions {
                source_request: source_request(),
                promotion_report: promotion_report(
                    AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed),
                    vec![gate],
                ),
                attempt: 1,
                max_attempts: 2,
                source_run_id: Some("agent-task-run-1".into()),
                current_diff: String::new(),
                review_form: None,
                metadata: Value::Null,
            })
        };
        let flaky = evaluate(gate.clone());
        assert_eq!(
            flaky.status,
            AgentTaskCookLoopStatus::Gate(GateVerdict::GateFailed)
        );
        assert!(flaky.follow_up_request.is_none());

        gate.stdout.push_str("test suite::regression ... FAILED\n");
        assert!(evaluate(gate).follow_up_request.is_some());
    }

    fn failed_gate() -> AgentTaskGateReport {
        let mut gate = AgentTaskGateReport::new(
            "gate-1",
            vec![
                "sh".to_string(),
                "-lc".to_string(),
                "opaque-gate".to_string(),
            ],
            101,
            "running tests",
            "boom",
            Some(AgentTaskGateFailureEvidence {
                classification: AgentTaskGateFailureClassification::CandidateCode,
                summary: "opaque gate failed".to_string(),
                command: "opaque-gate".to_string(),
                exit_code: 101,
                stdout_tail: "running tests".to_string(),
                stderr_tail: "boom".to_string(),
                failed_tests: Vec::new(),
                agent_feedback: "Update the patch so opaque-gate passes.".to_string(),
                diagnostics: Vec::new(),
            }),
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            AgentTaskGateEnvironment::default(),
        );
        gate.baseline_comparison = Some(crate::agent_task_gate::AgentTaskGateBaselineComparison {
            base_ref: "base".to_string(),
            exit_code: 0,
            failure_fingerprint: String::new(),
            matches_candidate_failure: false,
            result: crate::agent_task_gate::AgentTaskGateDifferentialResult::CandidateRegression,
            diagnostic: None,
            failure_attribution: None,
        });
        gate
    }

    fn green_gate() -> AgentTaskGateReport {
        AgentTaskGateReport::new(
            "gate-1",
            vec![
                "sh".to_string(),
                "-lc".to_string(),
                "opaque-gate".to_string(),
            ],
            0,
            "ok",
            String::new(),
            None,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            AgentTaskGateEnvironment::default(),
        )
    }

    /// A gate whose declared command emitted the exact durable marker a
    /// portable-Lab-route command produces when it defers rather than
    /// executing (exit code `0`, `homeboy/runner-wait-step/v1`).
    fn deferred_gate() -> AgentTaskGateReport {
        AgentTaskGateReport::new(
            "gate-1",
            vec![
                "sh".to_string(),
                "-lc".to_string(),
                "homeboy review test homeboy".to_string(),
            ],
            0,
            r#"{"schema":"homeboy/runner-wait-step/v1","status":"deferred","job_id":"step-fixture"}"#,
            String::new(),
            None,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            AgentTaskGateEnvironment::default(),
        )
    }

    fn private_failed_gate(reveal_policy: AgentTaskGateRevealPolicy) -> AgentTaskGateReport {
        let mut gate = AgentTaskGateReport::new(
            "gate-1",
            vec![
                "sh".to_string(),
                "-lc".to_string(),
                "./hidden-heldout-check --fixture secret".to_string(),
            ],
            7,
            "secret fixture mismatch",
            "private evaluator stack trace",
            Some(AgentTaskGateFailureEvidence {
                classification: AgentTaskGateFailureClassification::CandidateCode,
                summary: "secret fixture mismatch on randomized private corpus".to_string(),
                command: "./hidden-heldout-check --fixture secret".to_string(),
                exit_code: 7,
                stdout_tail: "secret fixture mismatch".to_string(),
                stderr_tail: "private evaluator stack trace".to_string(),
                failed_tests: Vec::new(),
                agent_feedback: "Fix the randomized secret fixture mismatch.".to_string(),
                diagnostics: Vec::new(),
            }),
            AgentTaskGateVisibility::Private,
            reveal_policy,
            AgentTaskGateEnvironment::default(),
        );
        gate.baseline_comparison = Some(crate::agent_task_gate::AgentTaskGateBaselineComparison {
            base_ref: "base".to_string(),
            exit_code: 0,
            failure_fingerprint: String::new(),
            matches_candidate_failure: false,
            result: crate::agent_task_gate::AgentTaskGateDifferentialResult::CandidateRegression,
            diagnostic: None,
            failure_attribution: None,
        });
        gate
    }
}
