//! Opt-in Cook self-review (#19588).
//!
//! A Cook that declares a reviewer extension runs the shared `review ai`
//! service against its green candidate before publication. Only a completed
//! review with a `block` verdict blocks; it becomes gate feedback for the next
//! attempt. A skipped, failed, timed-out or invalid review is recorded and never
//! blocks. Homeboy authors no rubric: the request carries the repository's own
//! root `AGENTS.md` and the task text.

use std::path::{Path, PathBuf};
use std::time::Duration;

use homeboy_core::engine::execution_context::{self, ResolveOptions};
use homeboy_core::finding::HomeboyFinding;
use homeboy_core::git::run_git;
use homeboy_review::review::ai::{self, AiReviewExecution, AiReviewVerdict};
use serde::{Deserialize, Serialize};

use crate::agent_task_cook_loop::{
    AgentTaskCookLoopFailureDiagnostic, AgentTaskCookLoopGateFailure,
};
use crate::agent_task_gate::{
    AgentTaskGateDiagnosticProducer, AgentTaskGateFailureClassification, AgentTaskGateRevealPolicy,
    AgentTaskGateVisibility,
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

/// Review `candidate_sha` of the repository at `repository` with the declared
/// reviewer. The candidate is checked out detached in a temporary worktree, so
/// the review sees exactly the committed candidate. Every failure to review is
/// returned as non-blocking evidence, never as an error.
pub fn review_candidate(
    policy: &AgentTaskSelfReviewPolicy,
    component_id: Option<&str>,
    repository: &Path,
    candidate_sha: &str,
    base: &str,
    task: Option<&str>,
) -> AgentTaskSelfReview {
    match run_review(policy, component_id, repository, candidate_sha, base, task) {
        Ok(review) => review,
        Err(error) => {
            AgentTaskSelfReview::infrastructure_failure(policy, candidate_sha, error.message)
        }
    }
}

fn run_review(
    policy: &AgentTaskSelfReviewPolicy,
    component_id: Option<&str>,
    repository: &Path,
    candidate_sha: &str,
    base: &str,
    task: Option<&str>,
) -> homeboy_core::Result<AgentTaskSelfReview> {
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
        .unwrap_or_default();
    let checkout = CandidateCheckout::add(&root, candidate_sha)?;
    let context = execution_context::resolve(&ResolveOptions {
        component_id: component_id.map(str::to_string),
        path_override: Some(
            checkout
                .path
                .join(component_dir)
                .to_string_lossy()
                .into_owned(),
        ),
        extension_overrides: vec![policy.extension.clone()],
        ..Default::default()
    })?;
    let result = ai::run(
        &context,
        base,
        task,
        Duration::from_secs(policy.timeout_seconds),
    )?;
    Ok(AgentTaskSelfReview {
        schema: self_review_schema(),
        reviewer: result.provider,
        candidate_sha: candidate_sha.to_string(),
        execution: result.execution,
        verdict: result.verdict,
        findings: result.findings,
        reason: result.reason,
        duration_ms: result.duration_ms,
    })
}

/// A detached worktree at the candidate, removed on drop.
struct CandidateCheckout {
    repository: PathBuf,
    path: PathBuf,
    _root: tempfile::TempDir,
}

impl CandidateCheckout {
    fn add(repository: &Path, sha: &str) -> homeboy_core::Result<Self> {
        let root = tempfile::tempdir().map_err(|error| {
            homeboy_core::Error::internal_io(error.to_string(), Some("self_review".to_string()))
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
