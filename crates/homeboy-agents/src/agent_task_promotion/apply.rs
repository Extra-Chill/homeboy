use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::agent_task_gate::{
    AgentTaskGateReport, AgentTaskGateRevealPolicy, AgentTaskGateVisibility,
};
use homeboy_core::git::output_allow_empty;
use homeboy_core::worktree_provider;
use homeboy_core::{Error, Result};

use super::types::AgentTaskPromotionCommandReport;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct TrustedUnpushedCandidateDestination {
    pub(crate) path: PathBuf,
    pub(crate) head: String,
}

pub(crate) const AGENT_TASK_PROMOTION_APPLY_REQUEST_SCHEMA: &str =
    "homeboy/agent-task-promotion-apply-request/v1";
pub(crate) const AGENT_TASK_PROMOTION_APPLY_RESPONSE_SCHEMA: &str =
    "homeboy/agent-task-promotion-apply-response/v1";

/// Confirm that the controller can promote into a validated direct Git
/// workspace or an active native managed workspace before it spends a provider
/// attempt.
pub fn preflight_managed_workspace(to_workspace: &str) -> Result<()> {
    if Path::new(to_workspace).is_dir() {
        return validate_provider_workspace_path(Path::new(to_workspace));
    }
    worktree_provider::resolve_native_worktree_mutation_target(to_workspace)?.ok_or_else(|| {
        Error::validation_invalid_argument(
            "to_worktree",
            "promotion requires an active native Homeboy worktree",
            Some(to_workspace.to_string()),
            None,
        )
    })?;
    Ok(())
}

/// Apply a promotion-provider request to an already materialized Git workspace.
///
/// Lab uses this adapter after it has safely staged the target workspace on the
/// runner, so promotion stays within the runner without requiring a controller
/// workspace provider.
pub fn apply_materialized_workspace_patch(workspace: &Path, request_json: &str) -> Result<String> {
    let request = decode_apply_request(request_json)?;
    validate_provider_workspace_path(workspace)?;
    super::destination::check(workspace, None)?;
    // The provider can run in a different materialized workspace from the
    // producer, so prefer the patch carried through the stdin request.
    let inline_patch = request
        .patch
        .as_deref()
        .map(|patch| {
            let mut file = NamedTempFile::new().map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some("create inline agent-task promotion patch".to_string()),
                )
            })?;
            file.write_all(patch.as_bytes()).map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some("write inline agent-task promotion patch".to_string()),
                )
            })?;
            Ok::<_, Error>(file)
        })
        .transpose()?;
    let patch_path = inline_patch
        .as_ref()
        .map(|file| file.path().to_string_lossy().into_owned())
        .unwrap_or_else(|| request.patch_path.clone());
    let already_applied = if request
        .trusted_unpushed_candidate_destination
        .as_ref()
        .is_some_and(|trusted| trusted_candidate_destination_matches(workspace, trusted))
    {
        patch_is_already_applied(workspace, &patch_path)?
    } else {
        // Resume after a failure that followed a successful apply (#15297):
        // the destination already holds exactly this candidate as uncommitted
        // changes. Skip the apply only when the working tree's diff against
        // HEAD is precisely the candidate patch, so a partially applied or
        // otherwise modified destination still fails loudly.
        !request.dry_run && worktree_holds_exactly_patch(workspace, &patch_path)?
    };
    if already_applied {
        return serde_json::to_string(&AgentTaskPromotionApplyResponse {
            schema: AGENT_TASK_PROMOTION_APPLY_RESPONSE_SCHEMA.to_string(),
            workspace_path: workspace.display().to_string(),
            command_evidence: Vec::new(),
        })
        .map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize promotion provider response".to_string()),
            )
        });
    }
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(workspace)
        .args(["apply", "--whitespace=nowarn", &patch_path]);
    if request.dry_run {
        command.arg("--check");
    }
    let output = command.output().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("apply agent-task promotion patch".to_string()),
        )
    })?;
    if !output.status.success() {
        return Err(Error::validation_invalid_argument(
            "promotion_provider.patch",
            format!(
                "could not apply promotion patch in {}: {}",
                workspace.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Some(request.patch_path),
            None,
        ));
    }
    serde_json::to_string(&AgentTaskPromotionApplyResponse {
        schema: AGENT_TASK_PROMOTION_APPLY_RESPONSE_SCHEMA.to_string(),
        workspace_path: workspace.display().to_string(),
        command_evidence: Vec::new(),
    })
    .map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize promotion provider response".to_string()),
        )
    })
}

fn decode_apply_request(input: &str) -> Result<AgentTaskPromotionApplyRequest> {
    const REQUEST: &str = "promotion_provider.request";
    const SCHEMA: &str = "promotion_provider.request.schema";
    // Check the discriminator before interpreting any patch-specific fields.
    let payload: serde_json::Value = serde_json::from_str(input).map_err(|error| {
        Error::invalid_argument(
            REQUEST,
            format!(
                "malformed JSON at line {}, column {}",
                error.line(),
                error.column()
            ),
        )
    })?;
    let schema = payload
        .as_object()
        .ok_or_else(|| Error::invalid_argument(REQUEST, "expected a JSON object"))?
        .get("schema");
    let expected = AGENT_TASK_PROMOTION_APPLY_REQUEST_SCHEMA;
    if schema.and_then(serde_json::Value::as_str) != Some(expected) {
        let actual = match schema {
            None => "missing schema",
            Some(serde_json::Value::String(name))
                if name.len() <= 128
                    && name.starts_with("homeboy/")
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/-_.".contains(&b)) =>
            {
                name
            }
            Some(serde_json::Value::String(_)) => "unrecognized schema identifier",
            Some(_) => "non-string schema",
        };
        return Err(Error::invalid_argument(
            SCHEMA,
            format!("expected {expected}, got {actual}"),
        ));
    }
    // Deserialize the original input so duplicate fields are still rejected.
    let mut deserializer = serde_json::Deserializer::from_str(input);
    serde_path_to_error::deserialize(&mut deserializer).map_err(|error| {
        let path = error.path().to_string();
        let field = if path == "." {
            REQUEST.to_string()
        } else {
            format!("{REQUEST}.{path}")
        };
        let cause = error.inner();
        let message = cause.to_string();
        // Missing and duplicate fields name only fields defined by the contract.
        // Other serde errors may embed the rejected value (e.g. patch text).
        let problem =
            if message.starts_with("missing field `") || message.starts_with("duplicate field `") {
                message
            } else {
                format!(
                    "invalid {expected} field at line {}, column {}",
                    cause.line(),
                    cause.column()
                )
            };
        Error::invalid_argument(field, problem)
    })
}

fn trusted_candidate_destination_matches(
    workspace: &Path,
    trusted: &TrustedUnpushedCandidateDestination,
) -> bool {
    let Ok(workspace) = std::fs::canonicalize(workspace) else {
        return false;
    };
    let Ok(path) = std::fs::canonicalize(&trusted.path) else {
        return false;
    };
    workspace == path
        && Command::new("git")
            .args([
                "-C",
                workspace.to_str().unwrap_or_default(),
                "rev-parse",
                "--verify",
                "HEAD^{commit}",
            ])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .is_some_and(|output| String::from_utf8_lossy(&output.stdout).trim() == trusted.head)
}

/// True when the working tree (index and files) differs from HEAD by exactly
/// `patch_path`: the patch reverse-applies cleanly, and reversing it leaves no
/// other change. Read-only: only `--check` and diff queries run.
fn worktree_holds_exactly_patch(workspace: &Path, patch_path: &str) -> Result<bool> {
    if !patch_is_already_applied(workspace, patch_path)? {
        return Ok(false);
    }
    let changed =
        output_allow_empty(workspace, &["diff", "HEAD", "--name-only"]).unwrap_or_default();
    let untracked = output_allow_empty(workspace, &["ls-files", "--others", "--exclude-standard"])
        .unwrap_or_default();
    let mut actual = changed
        .lines()
        .chain(untracked.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    actual.sort();
    actual.dedup();
    let patched = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["apply", "--numstat", patch_path])
        .output()
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("list agent-task promotion patch paths".to_string()),
            )
        })?;
    if !patched.status.success() {
        return Ok(false);
    }
    let mut expected = String::from_utf8_lossy(&patched.stdout)
        .lines()
        .filter_map(|line| line.splitn(3, '\t').nth(2))
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty())
        .collect::<Vec<_>>();
    expected.sort();
    expected.dedup();
    if actual != expected {
        return Ok(false);
    }
    let current = output_allow_empty(workspace, &["diff", "HEAD", "--binary"]).unwrap_or_default();
    let candidate = std::fs::read_to_string(patch_path).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("read agent-task promotion patch".to_string()),
        )
    })?;
    Ok(normalized_diff_body(&current) == normalized_diff_body(&candidate))
}

/// Compare diffs by their change lines only; index hashes and hunk context
/// formatting can differ between producers without changing content.
fn normalized_diff_body(diff: &str) -> Vec<&str> {
    diff.lines()
        .filter(|line| {
            (line.starts_with('+') || line.starts_with('-'))
                && !line.starts_with("+++")
                && !line.starts_with("---")
        })
        .collect()
}

fn patch_is_already_applied(workspace: &Path, patch_path: &str) -> Result<bool> {
    Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args([
            "apply",
            "--reverse",
            "--check",
            "--whitespace=nowarn",
            patch_path,
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("verify already-applied agent-task promotion patch".to_string()),
            )
        })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct AgentTaskPromotionApplyRequest {
    pub(crate) schema: String,
    pub(crate) to_workspace: String,
    /// Inline patch payload for providers that do not share artifact storage
    /// with the producer. `patch_path` remains provenance and a legacy fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) patch: Option<String>,
    pub(crate) patch_path: String,
    pub(crate) changed_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gate_feedback_baseline: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) trusted_unpushed_candidate_destination: Option<TrustedUnpushedCandidateDestination>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct AgentTaskPromotionApplyResponse {
    schema: String,
    workspace_path: String,
    #[serde(default)]
    command_evidence: Vec<AgentTaskPromotionCommandReport>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "gate execution requires explicit runtime isolation inputs"
)]
pub(crate) fn verify_with_runtime_tmpdir(
    cwd: &Path,
    index: usize,
    command: &str,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    runtime_tmpdir: &Path,
    gate_environment: &crate::agent_task_gate::AgentTaskGateEnvironmentPolicy,
    package_artifacts: &[crate::agent_task_gate::AgentTaskGatePackageArtifactRequirement],
) -> Result<AgentTaskGateReport> {
    crate::agent_task_gate::run_gate_command_with_policy_and_runtime_tmpdir_and_environment(
        cwd,
        index,
        command,
        visibility,
        reveal_policy,
        Some(runtime_tmpdir),
        gate_environment,
        package_artifacts,
    )
}

fn validate_provider_workspace_path(path: &Path) -> Result<()> {
    match output_allow_empty(path, &["rev-parse", "--is-inside-work-tree"]) {
        Some(value) if value == "true" => Ok(()),
        _ => Err(Error::validation_invalid_argument(
            "promotion.workspace_path",
            format!(
                "promotion workspace is not a git worktree: {}",
                path.display()
            ),
            None,
            None,
        )),
    }
}
