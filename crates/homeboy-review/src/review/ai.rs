//! Independent advisory reviews produced by operator-installed extensions.
//! Reuses manifest contract producers and the shared bounded process owner.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use homeboy_core::engine::execution_context::ExecutionContext;
use homeboy_core::extension::catalog::load_extension;
use homeboy_core::extension::invoke::deadline_process::execute_deadline_process;
use homeboy_core::{Error, Result};
use homeboy_extension_contract::extension_contract_producer::{
    ExtensionContractProducerPhase, EXTENSION_CONTRACT_PRODUCER_SCHEMA,
};
use homeboy_finding::HomeboyFinding;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{ReviewArtifactCommand, ReviewCommandOutput};

pub const REQUEST_SCHEMA: &str = "homeboy/ai-review-request/v1";
pub const RESPONSE_SCHEMA: &str = "homeboy/ai-review-response/v1";
pub const CAPTURE_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AiReviewExecution {
    Completed,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AiReviewVerdict {
    Pass,
    Findings,
    Block,
    Inconclusive,
}

/// Whether a review blocks its candidate for a caller that gates on it (Cook
/// self-review): only a completed review with a `block` verdict does. Skips,
/// failures and advisory verdicts never block.
pub fn blocks(execution: AiReviewExecution, verdict: AiReviewVerdict) -> bool {
    execution == AiReviewExecution::Completed && verdict == AiReviewVerdict::Block
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiReviewRequest {
    pub schema: String,
    pub component: String,
    pub checkout: String,
    pub base_sha: String,
    pub head_sha: String,
    pub settings: BTreeMap<String, Value>,
    /// What the candidate is reviewed against: the repository's own rules and,
    /// when a caller supplies one, the task the candidate implements.
    #[serde(default, skip_serializing_if = "AiReviewRubric::is_empty")]
    pub rubric: AiReviewRubric,
}

/// Review input owned by the repository and the caller, never by Homeboy:
/// `repository_rules` is the candidate's root `AGENTS.md`, `task` the task text.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AiReviewRubric {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_rules: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
}

impl AiReviewRubric {
    pub fn is_empty(&self) -> bool {
        self.repository_rules.is_none() && self.task.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiReviewResponse {
    pub schema: String,
    pub execution: AiReviewExecution,
    pub verdict: AiReviewVerdict,
    pub base_sha: String,
    pub head_sha: String,
    #[serde(default)]
    pub findings: Vec<HomeboyFinding>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub provenance: Value,
    #[serde(default)]
    pub usage: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiReviewResult {
    pub request: AiReviewRequest,
    pub provider: String,
    pub execution: AiReviewExecution,
    pub verdict: AiReviewVerdict,
    pub findings: Vec<HomeboyFinding>,
    pub reason: Option<String>,
    pub provenance: Value,
    pub usage: Value,
    pub raw_stdout: String,
    pub raw_stderr: String,
    pub exit_code: i32,
    pub duration_ms: u64,
}

/// Reference of the outcome a `review ai` run hands to an enclosing
/// deterministic gate through its artifact handoff. The `gate-outcome`
/// prefix makes the gate keep it on success, not only on failure.
pub const GATE_ARTIFACT_REFERENCE: &str = "homeboy://gate-outcome/review-ai";

/// The candidate-bound outcome of one review: what a caller that gates on the
/// review (Cook self-review) records. Raw provider streams stay out of it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AiReviewOutcome {
    pub provider: String,
    pub base_sha: String,
    pub head_sha: String,
    pub execution: AiReviewExecution,
    pub verdict: AiReviewVerdict,
    #[serde(default)]
    pub findings: Vec<HomeboyFinding>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
}

impl AiReviewResult {
    pub fn outcome(&self) -> AiReviewOutcome {
        AiReviewOutcome {
            provider: self.provider.clone(),
            base_sha: self.request.base_sha.clone(),
            head_sha: self.request.head_sha.clone(),
            execution: self.execution,
            verdict: self.verdict,
            findings: self.findings.clone(),
            reason: self.reason.clone(),
            duration_ms: self.duration_ms,
        }
    }

    /// Model concerns are advisory. Skips and execution failures are explicitly
    /// incomplete, never a successful review of this candidate.
    pub fn command_exit(&self) -> i32 {
        if self.execution == AiReviewExecution::Completed {
            0
        } else {
            2
        }
    }

    pub fn artifact_command(&self) -> ReviewArtifactCommand {
        ReviewArtifactCommand {
            name: "ai".to_string(),
            status: match self.execution {
                AiReviewExecution::Completed => "passed",
                AiReviewExecution::Skipped => "skipped",
                AiReviewExecution::Failed => "failed",
            }
            .to_string(),
            exit_code: self.command_exit(),
            summary: format!(
                "{:?}: {:?}; {} finding(s){}",
                self.execution,
                self.verdict,
                self.findings.len(),
                self.reason
                    .as_ref()
                    .map(|s| format!("; {s}"))
                    .unwrap_or_default()
            ),
            findings: self.findings.clone(),
            artifacts: vec![json!({"kind": "ai-review", "result": self})],
        }
    }

    pub fn attach(self, output: &mut ReviewCommandOutput) -> i32 {
        let code = self.command_exit();
        output.summary.total_findings += self.findings.len();
        output.artifact.commands.push(self.artifact_command());
        output.artifact.base_ref = self.request.base_sha.clone();
        output.artifact.head_ref = self.request.head_sha.clone();
        if code != 0 {
            output.summary.passed = false;
            output.summary.status = "incomplete".to_string();
            output.summary.hints.push(
                self.reason
                    .clone()
                    .unwrap_or_else(|| "AI review did not complete".to_string()),
            );
        }
        output.artifact.status = super::artifact_status(&output.artifact.commands).to_string();
        output.ai = Some(self);
        code
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::validation_invalid_argument("ai-review", message, None, None)
}

/// Bind surrounding-code reads to the same committed candidate as the diff.
/// Working-tree changes are deliberately unsupported by this v1 contract.
pub fn candidate(checkout: &Path, base: &str) -> Result<(String, String)> {
    if !homeboy_core::git::run_git_trimmed(
        checkout,
        &["status", "--porcelain", "--untracked-files=normal"],
        "read committed review scope",
    )
    .map_err(|_| invalid("cannot resolve committed review scope"))?
    .is_empty()
    {
        return Err(invalid(
            "AI review requires a clean committed checkout; working-tree review is unsupported",
        ));
    }
    let base = homeboy_core::git::run_git_trimmed(
        checkout,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{base}^{{commit}}"),
        ],
        "read committed review scope",
    )
    .map_err(|_| invalid("cannot resolve committed review scope"))?;
    let head = homeboy_core::git::run_git_trimmed(
        checkout,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        "read committed review scope",
    )
    .map_err(|_| invalid("cannot resolve committed review scope"))?;
    let base = homeboy_core::git::run_git_trimmed(
        checkout,
        &["merge-base", &base, &head],
        "read committed review scope",
    )
    .map_err(|_| invalid("cannot resolve committed review scope"))?;
    Ok((base, head))
}

/// The candidate's root `AGENTS.md` at the reviewed head, when present.
fn repository_rules(checkout: &Path, head_sha: &str) -> Option<String> {
    homeboy_core::git::run_git_trimmed(
        checkout,
        &["show", &format!("{head_sha}:AGENTS.md")],
        "read committed review scope",
    )
    .map_err(|_| invalid("cannot resolve committed review scope"))
    .ok()
    .filter(|rules| !rules.is_empty())
}

/// The one linked producer a review invokes, resolved from the context.
struct Provider {
    extension_id: String,
    script: std::path::PathBuf,
    root: std::path::PathBuf,
    producer: homeboy_extension_contract::extension_contract_producer::ExtensionContractProducer,
    settings: BTreeMap<String, Value>,
}

impl Provider {
    fn id(&self) -> String {
        format!("{}/{}", self.extension_id, self.producer.id)
    }
}

/// Discover exactly one linked producer declaring the shared request/response.
/// A private local extension is as valid as a published extension.
fn provider(context: &ExecutionContext) -> Result<Provider> {
    let mut providers = Vec::new();
    for (id, scoped) in context.component.extensions.as_ref().into_iter().flatten() {
        let manifest = load_extension(id)?;
        for producer in &manifest.contract_producers {
            if producer.invocation.output_schema.as_deref() != Some(RESPONSE_SCHEMA) {
                continue;
            }
            if producer.schema != EXTENSION_CONTRACT_PRODUCER_SCHEMA
                || producer.phase != ExtensionContractProducerPhase::Result
                || producer.invocation.input_schema.as_deref() != Some(REQUEST_SCHEMA)
            {
                return Err(invalid(
                    "review producer has an invalid phase or schema declaration",
                ));
            }
            let mut settings = BTreeMap::new();
            for setting in &manifest.settings {
                if let Some(value) = &setting.default {
                    settings.insert(setting.id.clone(), value.clone());
                }
            }
            settings.extend(scoped.settings.iter().map(|(k, v)| (k.clone(), v.clone())));
            settings.extend(context.settings.iter().cloned());
            providers.push((
                id.clone(),
                manifest.extension_path.clone(),
                producer.clone(),
                settings,
            ));
        }
    }
    if providers.len() != 1 {
        return Err(invalid(format!("expected one linked AI review producer, found {}; install/link a reviewer extension or select it with --extension", providers.len())));
    }
    let (extension_id, root, producer, settings) = providers.remove(0);
    let root = std::fs::canonicalize(
        root.ok_or_else(|| invalid("review extension has no installation path"))?,
    )
    .map_err(|e| invalid(format!("review extension path is unavailable: {e}")))?;
    let script = std::fs::canonicalize(root.join(&producer.invocation.script))
        .map_err(|e| invalid(format!("review producer script is unavailable: {e}")))?;
    if !script.starts_with(&root) || !script.is_file() {
        return Err(invalid(
            "review producer script must be a regular file inside its installed extension",
        ));
    }
    Ok(Provider {
        extension_id,
        script,
        root,
        producer,
        settings,
    })
}

/// Whether a reviewer can run in this context, without a candidate: the
/// `<extension>/<producer>` id of the one producer a review would invoke.
pub fn preflight(context: &ExecutionContext) -> Result<String> {
    provider(context).map(|provider| provider.id())
}

/// Run the one linked reviewer against the committed candidate. The request
/// carries the repository's rules and the caller's `task`, if any.
pub fn run(
    context: &ExecutionContext,
    base: &str,
    task: Option<&str>,
    timeout: Duration,
) -> Result<AiReviewResult> {
    if timeout.is_zero() || timeout > Duration::from_secs(3600) {
        return Err(invalid("review timeout must be between 1 and 3600 seconds"));
    }
    let (base_sha, head_sha) = candidate(&context.source_path, base)?;
    let provider = provider(context)?;
    let provider_id = provider.id();
    let Provider {
        script,
        root,
        producer,
        settings,
        ..
    } = provider;
    let repository_rules = repository_rules(&context.source_path, &head_sha);
    let request = AiReviewRequest {
        schema: REQUEST_SCHEMA.to_string(),
        component: context.component_id.clone(),
        checkout: context.source_path.to_string_lossy().into_owned(),
        base_sha,
        head_sha,
        settings,
        rubric: AiReviewRubric {
            repository_rules,
            task: task
                .map(str::trim)
                .filter(|task| !task.is_empty())
                .map(str::to_string),
        },
    };
    let mut command = Command::new(script);
    command
        .args(&producer.invocation.args)
        .current_dir(&root)
        .env_clear();
    // Only explicitly declared environment reaches the provider; credentials
    // belong to the installed adapter, never the public request or CLI flags.
    let mut secrets = Vec::new();
    for name in &producer.invocation.env {
        if let Ok(value) = std::env::var(name) {
            command.env(name, &value);
            if value.len() >= 8 && name != "PATH" && name != "HOME" {
                secrets.push(value);
            }
        }
    }
    let started = Instant::now();
    let input = serde_json::to_vec(&request).map_err(|e| invalid(e.to_string()))?;
    if input.len() > CAPTURE_LIMIT {
        return Err(invalid("review request exceeds capture limit"));
    }
    let mut result = AiReviewResult {
        request,
        provider: provider_id,
        execution: AiReviewExecution::Failed,
        verdict: AiReviewVerdict::Inconclusive,
        findings: Vec::new(),
        reason: None,
        provenance: Value::Null,
        usage: Value::Null,
        raw_stdout: String::new(),
        raw_stderr: String::new(),
        exit_code: -1,
        duration_ms: 0,
    };
    match execute_deadline_process(
        command,
        &input,
        started + timeout,
        Duration::from_secs(2),
        CAPTURE_LIMIT,
        "AI review",
    ) {
        Err(e) => result.reason = Some(e.message),
        Ok(output) => {
            result.exit_code = output.status.code().unwrap_or(-1);
            result.raw_stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            result.raw_stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            match serde_json::from_slice::<AiReviewResponse>(&output.stdout) {
                Ok(response)
                    if response.schema == RESPONSE_SCHEMA
                        && response.base_sha == result.request.base_sha
                        && response.head_sha == result.request.head_sha =>
                {
                    result.execution = response.execution;
                    result.verdict = response.verdict;
                    result.findings = response.findings;
                    result.reason = response.reason;
                    result.provenance = response.provenance;
                    result.usage = response.usage;
                    if !output.status.success() {
                        result.execution = AiReviewExecution::Failed;
                        result.reason =
                            Some(format!("review producer exited {}", result.exit_code));
                    }
                }
                _ => {
                    result.reason =
                        Some("invalid review response schema or candidate identity".to_string())
                }
            }
        }
    }
    if candidate(&context.source_path, base).ok()
        != Some((
            result.request.base_sha.clone(),
            result.request.head_sha.clone(),
        ))
    {
        result.execution = AiReviewExecution::Failed;
        result.reason = Some("candidate changed during review; evidence is stale".to_string());
    }
    result.duration_ms = started.elapsed().as_millis() as u64;
    // Redact explicit environment values from every returned field, including
    // provider-authored findings and raw streams, before artifact retention.
    let mut wire = serde_json::to_string(&result).map_err(|e| invalid(e.to_string()))?;
    for secret in secrets {
        let escaped = serde_json::to_string(&secret).map_err(|e| invalid(e.to_string()))?;
        wire = wire.replace(&escaped[1..escaped.len() - 1], "[REDACTED]");
    }
    serde_json::from_str(&wire).map_err(|e| invalid(e.to_string()))
}
