//! Opt-in Cook self-review (#19588).
//!
//! A Cook that declares a reviewer extension runs the shared `review ai`
//! command against its green candidate before publication, as a gate command
//! at the Cook's gate placement (#19613). A reviewer that cannot run there is
//! refused at admission. Only a completed
//! review with a `block` verdict blocks; it becomes gate feedback for the next
//! attempt. A skipped, failed, timed-out or invalid review is recorded and never
//! blocks. Homeboy authors no rubric: the request carries the repository's own
//! root `AGENTS.md` and the task text.

use std::path::{Path, PathBuf};
use std::time::Duration;

use homeboy_core::finding::HomeboyFinding;
use homeboy_core::git::run_git;
use homeboy_core::{Error, Result};
use homeboy_review::review::ai::{self, AiReviewExecution, AiReviewVerdict};
use serde::{Deserialize, Serialize};

use crate::agent_task_cook_loop::{
    AgentTaskCookLoopFailureDiagnostic, AgentTaskCookLoopGateFailure,
};
use crate::agent_task_gate::{
    preflight_gate_toolchains, run_gate_command_with_supervision, AgentTaskGateDiagnosticProducer,
    AgentTaskGateEnvironmentPolicy, AgentTaskGateFailureClassification, AgentTaskGateReport,
    AgentTaskGateRevealPolicy, AgentTaskGateToolchainRequirement, AgentTaskGateVisibility,
    VerifyGateOptions,
};

pub const AGENT_TASK_SELF_REVIEW_SCHEMA: &str = "homeboy/agent-task-self-review/v1";
/// The gate id self-review findings carry on the gate-feedback path.
pub const SELF_REVIEW_GATE_ID: &str = "self-review";
pub const DEFAULT_SELF_REVIEW_TIMEOUT_SECONDS: u64 = 600;
const MAX_FEEDBACK_FINDINGS: usize = 20;

fn default_self_review_timeout_seconds() -> u64 {
    DEFAULT_SELF_REVIEW_TIMEOUT_SECONDS
}

/// The reviewer a Cook opted into. Persisted with the recipe's gate policy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskSelfReviewPolicy {
    /// Installed extension providing the `homeboy/ai-review-response/v1` producer.
    pub extension: String,
    #[serde(default = "default_self_review_timeout_seconds")]
    pub timeout_seconds: u64,
}

impl AgentTaskSelfReviewPolicy {
    pub fn new(extension: impl Into<String>) -> Self {
        Self {
            extension: extension.into(),
            timeout_seconds: DEFAULT_SELF_REVIEW_TIMEOUT_SECONDS,
        }
    }
}

/// Durable self-review evidence for one candidate.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskSelfReview {
    #[serde(default = "self_review_schema")]
    pub schema: String,
    /// `<extension>/<producer>` when the producer was invoked, else the
    /// declared extension.
    pub reviewer: String,
    pub candidate_sha: String,
    pub execution: AiReviewExecution,
    pub verdict: AiReviewVerdict,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<HomeboyFinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
}

fn self_review_schema() -> String {
    AGENT_TASK_SELF_REVIEW_SCHEMA.to_string()
}

impl AgentTaskSelfReview {
    /// The shared `review ai` blocking rule.
    pub fn blocks(&self) -> bool {
        ai::blocks(self.execution, self.verdict)
    }

    /// Whether this evidence was produced for `candidate_sha`.
    pub fn reviews(&self, candidate_sha: Option<&str>) -> bool {
        candidate_sha.is_some_and(|sha| !sha.is_empty() && sha == self.candidate_sha)
    }

    fn infrastructure_failure(
        policy: &AgentTaskSelfReviewPolicy,
        candidate_sha: &str,
        reason: String,
    ) -> Self {
        Self {
            schema: self_review_schema(),
            reviewer: policy.extension.clone(),
            candidate_sha: candidate_sha.to_string(),
            execution: AiReviewExecution::Failed,
            verdict: AiReviewVerdict::Inconclusive,
            findings: Vec::new(),
            reason: Some(reason),
            duration_ms: 0,
        }
    }

    /// One line per finding: `file:line [severity] message`.
    pub fn finding_lines(&self) -> Vec<String> {
        self.findings
            .iter()
            .map(|finding| {
                let location = match (&finding.location.file, finding.location.line) {
                    (Some(file), Some(line)) => format!("{file}:{line} "),
                    (Some(file), None) => format!("{file} "),
                    _ => String::new(),
                };
                let severity = finding
                    .severity
                    .as_deref()
                    .map(|severity| format!("[{severity}] "))
                    .unwrap_or_default();
                format!("{location}{severity}{}", finding.message.trim())
            })
            .collect()
    }

    /// The blocking review as gate feedback for the next attempt.
    pub(crate) fn gate_failure(&self, source_run_id: &str) -> AgentTaskCookLoopGateFailure {
        let evidence_ref = format!("homeboy://agent-task/run/{source_run_id}#self_review");
        let mut lines = vec![format!(
            "gate: {SELF_REVIEW_GATE_ID}\nreviewer: {}\ncandidate: {}\nverdict: block",
            self.reviewer, self.candidate_sha
        )];
        if let Some(reason) = self
            .reason
            .as_deref()
            .filter(|reason| !reason.trim().is_empty())
        {
            lines.push(format!("reason: {}", reason.trim()));
        }
        lines.extend(
            self.finding_lines()
                .into_iter()
                .take(MAX_FEEDBACK_FINDINGS)
                .map(|line| format!("- {line}")),
        );
        let excerpt = lines.join("\n");
        let summary = format!(
            "self-review by {} blocked the candidate with {} finding(s)",
            self.reviewer,
            self.findings.len()
        );
        let producer = AgentTaskGateDiagnosticProducer {
            id: self.reviewer.clone(),
            schema: ai::RESPONSE_SCHEMA.to_string(),
        };
        let diagnostics = self
            .findings
            .iter()
            .take(MAX_FEEDBACK_FINDINGS)
            .enumerate()
            .map(|(index, finding)| AgentTaskCookLoopFailureDiagnostic {
                schema: ai::RESPONSE_SCHEMA.to_string(),
                identity: finding
                    .fingerprint
                    .clone()
                    .or_else(|| finding.rule.clone())
                    .unwrap_or_else(|| format!("finding-{}", index + 1)),
                summary: finding.message.trim().to_string(),
                source_location: finding.location.file.as_ref().map(|file| {
                    finding
                        .location
                        .line
                        .map(|line| format!("{file}:{line}"))
                        .unwrap_or_else(|| file.clone())
                }),
                suggested_actions: Vec::new(),
                producer: producer.clone(),
                full_evidence_ref: evidence_ref.clone(),
            })
            .collect();
        AgentTaskCookLoopGateFailure {
            gate_id: SELF_REVIEW_GATE_ID.to_string(),
            visibility: AgentTaskGateVisibility::Visible,
            reveal_policy: AgentTaskGateRevealPolicy::FullEvidence,
            command: String::new(),
            exit_code: 1,
            classification: AgentTaskGateFailureClassification::CandidateCode,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            failure_excerpt: excerpt.clone(),
            summary,
            agent_feedback: excerpt,
            diagnostics,
            full_evidence_ref: Some(evidence_ref),
        }
    }
}

/// Bound on the task text carried on the reviewer's command line, below the
/// per-argument limit of the shell the gate runs it through.
const MAX_TASK_BYTES: usize = 32 * 1024;
/// Time the gate gets beyond the reviewer's own budget for placement setup
/// (candidate materialization, extension linking) and reporting.
const GATE_SETUP_ALLOWANCE: Duration = Duration::from_secs(300);

impl AgentTaskSelfReviewPolicy {
    /// The Cook's own gate environment (placement included) with the reviewer
    /// linked into it. A reviewer needs no dependency hydration.
    fn gate_environment(&self, gates: &VerifyGateOptions) -> AgentTaskGateEnvironmentPolicy {
        let mut environment = gates.gate_environment.clone();
        environment.hydrate_dependencies = false;
        environment.hydrate_rust_cache = false;
        if !environment.named_extensions.contains(&self.extension) {
            environment.named_extensions.push(self.extension.clone());
        }
        environment
    }

    /// `homeboy review ai` arguments selecting this reviewer for the component
    /// at `path`, relative to the repository root the gate runs from.
    fn review_ai_args(&self, component_id: Option<&str>, path: &str) -> Vec<String> {
        let mut args = ["--placement", "local", "review", "ai"]
            .map(str::to_string)
            .to_vec();
        args.extend(component_id.map(str::to_string));
        args.extend([
            "--path".to_string(),
            path.to_string(),
            "--extension".to_string(),
            self.extension.clone(),
        ]);
        args
    }

    /// Refuse a reviewer that cannot run at the gates' placement, before any
    /// work: the same `review ai` resolution, run with `--preflight-only` in
    /// the environment the review will run in (#19613).
    pub(crate) fn preflight(&self, root: &Path, gates: &VerifyGateOptions) -> Result<()> {
        let environment = self.gate_environment(gates);
        let path = environment
            .component_cwd
            .clone()
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| ".".to_string());
        let mut probe_arguments = self.review_ai_args(environment.component_id(), &path);
        probe_arguments.push("--preflight-only".to_string());
        let probe = AgentTaskGateToolchainRequirement {
            command: "homeboy".to_string(),
            resolve_only: false,
            probe_arguments,
        };
        preflight_gate_toolchains(
            root,
            &environment,
            std::slice::from_ref(&probe),
            &[],
            None,
            gates.gate_timeout(),
        )
        .map_err(|cause| self.unavailable(&environment, &probe, cause))
    }

    fn unavailable(
        &self,
        environment: &AgentTaskGateEnvironmentPolicy,
        probe: &AgentTaskGateToolchainRequirement,
        cause: Error,
    ) -> Error {
        // A probe the Lab transport never ran says nothing about the reviewer.
        if crate::agent_task_gate::placement::is_lab_gate_transport_failure(&cause) {
            return cause;
        }
        let placement = environment
            .lab_runner
            .as_deref()
            .map(|runner| format!("Lab runner `{runner}`"))
            .unwrap_or_else(|| "this host".to_string());
        let message = cause
            .details
            .pointer("/diagnostic/message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&cause.message);
        let remediation = format!(
            "Install the reviewer extension `{}` with its provider and authentication on {placement}, or drop --self-review, then retry Cook.",
            self.extension
        );
        let mut error = Error::validation_invalid_argument(
            "self-review",
            format!(
                "self-review extension `{}` cannot run at the Cook's placement ({placement}): `{} {}` failed: {message}. {remediation}",
                self.extension,
                probe.command,
                probe.probe_arguments.join(" "),
            ),
            Some(self.extension.clone()),
            None,
        );
        error.retryable = Some(false);
        error.details = serde_json::json!({
            "failure_classification": "self_review_unavailable",
            "extension": self.extension,
            "lab_runner": environment.lab_runner,
            "probe": {"command": probe.command, "arguments": probe.probe_arguments},
            "remediation": remediation,
            "cause": {"code": cause.code.as_str(), "message": message, "details": cause.details},
        });
        error
    }
}

/// Review `candidate_sha` of the repository at `repository` with the declared
/// reviewer. The candidate is checked out detached in a temporary worktree,
/// and `review ai` runs on it as a gate command: at the gates' placement,
/// through the runner path their deterministic gates use. Every failure to
/// review is returned as non-blocking evidence, never as an error.
pub fn review_candidate(
    policy: &AgentTaskSelfReviewPolicy,
    gates: &VerifyGateOptions,
    component_id: Option<&str>,
    repository: &Path,
    candidate: (&str, &str),
    task: Option<&str>,
) -> AgentTaskSelfReview {
    match run_review(policy, gates, component_id, repository, candidate, task) {
        Ok(review) => review,
        Err(error) => {
            AgentTaskSelfReview::infrastructure_failure(policy, candidate.0, error.message)
        }
    }
}

fn run_review(
    policy: &AgentTaskSelfReviewPolicy,
    gates: &VerifyGateOptions,
    component_id: Option<&str>,
    repository: &Path,
    (candidate_sha, base): (&str, &str),
    task: Option<&str>,
) -> Result<AgentTaskSelfReview> {
    let root = PathBuf::from(
        run_git(repository, &["rev-parse", "--show-toplevel"], "self-review")?.trim(),
    );
    let component_dir = std::fs::canonicalize(repository)
        .ok()
        .and_then(|path| {
            std::fs::canonicalize(&root)
                .ok()
                .and_then(|root| path.strip_prefix(root).ok().map(Path::to_path_buf))
        })
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."));
    let base = run_git(repository, &["rev-parse", "--verify", base], "self-review")?
        .trim()
        .to_string();
    let checkout = CandidateCheckout::add(&root, candidate_sha)?;
    let mut args = policy.review_ai_args(component_id, &component_dir.to_string_lossy());
    args.extend([
        "--changed-since".to_string(),
        base.clone(),
        "--ai-timeout-seconds".to_string(),
        policy.timeout_seconds.to_string(),
    ]);
    if let Some(task) = task.filter(|task| !task.trim().is_empty()) {
        args.extend(["--task".to_string(), bounded_task(task)]);
    }
    // `HOMEBOY_LINT_BASE` makes a Lab placement materialize the candidate
    // with its base commit, which `review ai` diffs against.
    let command = format!(
        "HOMEBOY_LINT_BASE={base} homeboy {}",
        homeboy_engine_primitives::shell::quote_args(&args)
    );
    let mut supervision = gates.declared_supervision();
    supervision.timeout = Duration::from_secs(policy.timeout_seconds) + GATE_SETUP_ALLOWANCE;
    // A reviewer may think silently for its whole budget.
    supervision.no_progress_timeout = supervision.timeout;
    let report = run_gate_command_with_supervision(
        &checkout.path,
        0,
        &command,
        AgentTaskGateVisibility::Visible,
        AgentTaskGateRevealPolicy::FullEvidence,
        None,
        Some(&supervision),
        &policy.gate_environment(gates),
        &[],
    )?;
    let outcome = report
        .test_artifacts
        .iter()
        .find(|artifact| artifact.reference == ai::GATE_ARTIFACT_REFERENCE)
        .and_then(|artifact| serde_json::from_str::<ai::AiReviewOutcome>(&artifact.contents).ok());
    let Some(outcome) = outcome else {
        return Ok(AgentTaskSelfReview::infrastructure_failure(
            policy,
            candidate_sha,
            no_outcome_reason(&report),
        ));
    };
    if outcome.head_sha != candidate_sha {
        return Ok(AgentTaskSelfReview::infrastructure_failure(
            policy,
            candidate_sha,
            format!(
                "review ai reviewed {}, not the candidate {candidate_sha}",
                outcome.head_sha
            ),
        ));
    }
    Ok(AgentTaskSelfReview {
        schema: self_review_schema(),
        reviewer: outcome.provider,
        candidate_sha: candidate_sha.to_string(),
        execution: outcome.execution,
        verdict: outcome.verdict,
        findings: outcome.findings,
        reason: outcome.reason,
        duration_ms: outcome.duration_ms,
    })
}

/// Why a reviewer gate produced no outcome, from the gate's own evidence.
fn no_outcome_reason(report: &AgentTaskGateReport) -> String {
    let detail = report
        .failure_evidence
        .as_ref()
        .map(|evidence| evidence.summary.trim().to_string())
        .filter(|summary| !summary.is_empty())
        .unwrap_or_else(|| {
            report
                .stderr
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or_default()
                .trim()
                .to_string()
        });
    let placement = report
        .environment
        .lab_runner
        .as_deref()
        .map(|runner| format!(" on Lab runner `{runner}`"))
        .unwrap_or_default();
    format!(
        "review ai{placement} produced no outcome (exit {}): {detail}",
        report.exit_code
    )
}

fn bounded_task(task: &str) -> String {
    if task.len() <= MAX_TASK_BYTES {
        return task.to_string();
    }
    let mut end = MAX_TASK_BYTES;
    while !task.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[task truncated]", &task[..end])
}

/// A detached worktree at the candidate, removed on drop.
struct CandidateCheckout {
    repository: PathBuf,
    path: PathBuf,
    _root: tempfile::TempDir,
}

impl CandidateCheckout {
    fn add(repository: &Path, sha: &str) -> Result<Self> {
        let root = tempfile::tempdir().map_err(|error| {
            Error::internal_io(error.to_string(), Some("self_review".to_string()))
        })?;
        let path = root.path().join("candidate");
        let target = path.to_string_lossy().into_owned();
        run_git(
            repository,
            &["worktree", "add", "--detach", "--quiet", &target, sha],
            "self-review",
        )?;
        Ok(Self {
            repository: repository.to_path_buf(),
            path,
            _root: root,
        })
    }
}

impl Drop for CandidateCheckout {
    fn drop(&mut self) {
        let target = self.path.to_string_lossy().into_owned();
        let _ = run_git(
            &self.repository,
            &["worktree", "remove", "--force", &target],
            "self-review",
        );
        let _ = run_git(&self.repository, &["worktree", "prune"], "self-review");
    }
}
