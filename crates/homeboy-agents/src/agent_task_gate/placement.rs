//! Gate placement belongs to the controller, before selecting private HOME.
//! The runner transport is supplied by the existing Lab execution owner.

use super::*;
use crate::agent_task_promotion::{candidate_fingerprint, AgentTaskPromotionCandidate};

pub const LAB_GATE_RECEIPT_SCHEMA: &str = "homeboy/admitted-lab-gate-receipt/v1";
pub const LAB_GATE_DISPOSITION_SCHEMA: &str = "homeboy/lab-gate-disposition/v1";

/// Inspect the same closure that sealing validates, including shared assets.
pub fn required_environment_features(
    environment: &AgentTaskGateEnvironmentPolicy,
) -> Result<Vec<String>> {
    if !environment.extension_inputs.is_empty() && !environment.isolate_home {
        return Err(extension_inputs_require_isolated_home());
    }
    extension_input_features(&environment.extension_inputs)
}

fn extension_input_features(inputs: &[AgentTaskGateExtensionInput]) -> Result<Vec<String>> {
    let (_, has_relative_symlinks) = inspect_extension_inputs(Path::new("gate-home"), inputs)?;
    Ok(extension_features(has_relative_symlinks))
}

fn extension_features(has_relative_symlinks: bool) -> Vec<String> {
    let mut features = Vec::new();
    if has_relative_symlinks {
        features.push(homeboy_lab_contract::GATE_EXTENSION_RELATIVE_SYMLINKS.to_string());
    }
    features
}

#[derive(Debug, Default)]
pub struct GateRunnerCapabilities {
    pub version: Option<String>,
    pub optional: Vec<homeboy_lab_contract::LabCapabilityVersion>,
}

pub fn require_environment_features(
    runner_id: &str,
    features: &[String],
    advertised: &GateRunnerCapabilities,
) -> Result<()> {
    let missing: std::collections::BTreeSet<_> = features
        .iter()
        .filter(|feature| {
            !advertised
                .optional
                .iter()
                .any(|capability| capability.id == **feature && capability.version >= 1)
        })
        .map(String::as_str)
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let version = advertised.version.as_deref().unwrap_or("version unknown");
    let command = format!(
        "homeboy upgrade --runner-only --upgrade-runner {}",
        homeboy_core::error::posix_quote_arg(runner_id)
    );
    let features = missing.iter().copied().collect::<Vec<_>>().join(", ");
    Err(Error::new(
        homeboy_core::ErrorCode::RunnerVersionSkew,
        format!("runner {runner_id} ({version}) is too old for this gate environment: needs {features}; run {command}"),
        serde_json::json!({
            "stage": "admission",
            "runner_id": runner_id,
            "runner_version": version,
            "missing_features": missing,
            "next_action": command,
        }),
    ).with_retryable(true))
}

pub(super) fn preflight_environment_features(runner_id: &str, features: &[String]) -> Result<()> {
    if features.is_empty() {
        return Ok(());
    }
    let advertised = active_transport().gate_runner_capabilities(runner_id)?;
    require_environment_features(runner_id, features, &advertised)
}

/// The declared extension/shared closure, sealed with the gate owner's existing
/// copy, path, overlap and identity checks. No registry is exported.
pub struct SealedExtensionResources {
    pub inputs: Vec<AgentTaskGateExtensionInput>,
    pub provenance: Vec<AgentTaskGateExtensionInputProvenance>,
    pub required_features: Vec<String>,
}

pub fn seal_extension_resources_with_features(
    root: &Path,
    inputs: &[AgentTaskGateExtensionInput],
) -> Result<SealedExtensionResources> {
    let home = root.join("validated-home");
    fs::create_dir_all(&home).map_err(|error| Error::internal_io(error.to_string(), None))?;
    let mut report = AgentTaskGateEnvironment::default();
    let has_relative_symlinks = materialize_extension_inputs(&mut report, &home, inputs)?;
    let mut sealed = Vec::new();
    for input in &report.extension_inputs {
        let package = root.join("packages").join(&input.id);
        let source = package.join(&input.id);
        copy_extension_input(&home.join(&input.destination), &source)?;
        for asset in &input.shared_assets {
            let destination = homeboy_core::resolve_contained_local_path(
                &package,
                &asset.path,
                "gate.shared_asset",
            )?;
            copy_extension_input(&home.join(&asset.destination), &destination)?;
        }
        fs::write(package.join("homeboy-extension-root.json"), serde_json::json!({"shared_assets": input.shared_assets.iter().map(|asset| &asset.path).collect::<Vec<_>>()}).to_string())
            .map_err(|error| Error::internal_io(error.to_string(), None))?;
        sealed.push(AgentTaskGateExtensionInput {
            id: input.id.clone(),
            source: source.display().to_string(),
            identity: Some(input.identity.clone()),
            sealed_manifest: Some(sealed_extension_manifest(&package)?),
        });
    }
    fs::remove_dir_all(home).map_err(|error| Error::internal_io(error.to_string(), None))?;
    Ok(SealedExtensionResources {
        inputs: sealed,
        provenance: report.extension_inputs,
        required_features: extension_features(has_relative_symlinks),
    })
}

/// Compare canonical materialization evidence while allowing source-path remaps.
/// Extension/shared cardinalities, identities and private destinations all belong
/// to the existing gate resource owner; no separate closure hash is introduced.
pub fn verify_extension_resource_closure(
    expected: &[AgentTaskGateExtensionInputProvenance],
    actual: &[AgentTaskGateExtensionInputProvenance],
) -> Result<()> {
    if expected.len() != actual.len()
        || expected.iter().zip(actual).any(|(expected, actual)| {
            expected.id != actual.id
                || expected.identity != actual.identity
                || expected.destination != actual.destination
                || expected.shared_assets.len() != actual.shared_assets.len()
                || expected
                    .shared_assets
                    .iter()
                    .zip(&actual.shared_assets)
                    .any(|(expected, actual)| {
                        expected.path != actual.path
                            || expected.identity != actual.identity
                            || expected.destination != actual.destination
                    })
        })
    {
        return Err(Error::invalid_argument(
            "gate.resources",
            "materialized extension/shared closure differs from the sealed original",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LabGateRequestSchema {
    #[serde(rename = "homeboy/agent-task-lab-gate-request/v2")]
    V2,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabGateRequest {
    pub schema: LabGateRequestSchema,
    #[serde(default)]
    pub preflight_only: bool,
    #[serde(default)]
    pub toolchains: Vec<AgentTaskGateToolchainRequirement>,
    pub runner_id: String,
    pub candidate: AgentTaskPromotionCandidate,
    pub index: usize,
    pub argv: Vec<String>,
    pub label: String,
    pub visibility: AgentTaskGateVisibility,
    pub reveal_policy: AgentTaskGateRevealPolicy,
    pub environment: AgentTaskGateEnvironmentPolicy,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_environment_features: Vec<String>,
    pub package_artifacts: Vec<AgentTaskGatePackageArtifactRequirement>,
    pub declared_plan: Option<homeboy_engine_primitives::test_execution::TestExecutionPlan>,
    pub timeout_seconds: u64,
    pub no_progress_timeout_seconds: u64,
    /// Repository-relative directory of the gate when the candidate is a
    /// subdirectory component of its Git repository (#17235). The candidate
    /// fingerprint always names the repository-root tree, so the Lab
    /// materializes the repository root and runs the gate from this subpath
    /// inside it. Absent for repository-root candidates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_subpath: Option<String>,
}

/// The repository-relative subpath of a Git candidate's working directory, or
/// `None` when the candidate is the repository root or not a Git workspace.
/// The candidate fingerprint is repository-rooted (`candidate_tree` writes the
/// whole index), so the Lab must materialize that same root (#17235).
pub fn candidate_subpath(
    cwd: &Path,
    candidate: &AgentTaskPromotionCandidate,
) -> Result<Option<String>> {
    if !matches!(candidate, AgentTaskPromotionCandidate::Git { .. }) {
        return Ok(None);
    }
    let prefix = homeboy_core::git::run_git(
        cwd,
        &["rev-parse", "--show-prefix"],
        "resolve Lab gate candidate subpath",
    )?;
    let prefix = prefix.trim().trim_end_matches('/');
    Ok((!prefix.is_empty()).then(|| prefix.to_string()))
}

/// A repository-relative gate subpath, as plain descending components.
fn validated_subpath(subpath: &str) -> Result<&Path> {
    let path = Path::new(subpath);
    if subpath.is_empty()
        || !path
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return Err(Error::invalid_argument(
            "gate.candidate_subpath",
            format!("Lab gate candidate subpath `{subpath}` is not a repository-relative path"),
        ));
    }
    Ok(path)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabGateReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub materialization: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_ref: Option<String>,
    pub schema: String,
    pub request_sha256: String,
    pub candidate: AgentTaskPromotionCandidate,
    pub execution_context: serde_json::Value,
    pub report: AgentTaskGateReport,
    /// Dependency setup the runner performed in the materialized gate
    /// workspace before the gate command ran (#16262).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub setup: Vec<AgentTaskGateSetupEvidence>,
}

/// A materialized gate workspace that is not the admitted candidate. Git
/// workspaces also carry the typed tree difference.
fn bounded_mismatch_paths(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .take(50)
        .map(|path| homeboy_core::transport_json::bounded_redacted(path, 256))
        .collect()
}

#[cfg(test)]
#[test]
fn agent_task_gate_bounded_mismatch_paths() {
    for count in [0, 1, 50, 75] {
        let paths = vec![format!("https://user:password@example.com/{}", "界".repeat(300)); count];
        let bounded = bounded_mismatch_paths(&paths);
        assert_eq!(bounded.len(), count.min(50));
        for path in bounded {
            assert!(path.chars().count() <= 256);
            assert!(!path.contains("password"));
            assert!(!path.contains('�'));
        }
    }
}

struct CandidateMismatch {
    error: Error,
    mutation: Option<AgentTaskGateWorkspaceMutation>,
}

/// A private Git worktree holding exactly an admitted candidate, removed
/// (with its worktree registration) when dropped.
///
/// The checkout holds the controller's candidate bundling step for its whole
/// life, so concurrent gates materialize and bundle one at a time (#20319).
/// Declared last, the step is released only after the checkout is removed.
pub struct PinnedCandidateCheckout {
    repository: PathBuf,
    root: PathBuf,
    _scratch: tempfile::TempDir,
    _bundling: crate::candidate_bundling::CandidateBundlingGuard,
}

impl PinnedCandidateCheckout {
    /// The checkout's repository root, the directory to materialize.
    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl Drop for PinnedCandidateCheckout {
    fn drop(&mut self) {
        let root = self.root.display().to_string();
        if homeboy_core::git::run_git(
            &self.repository,
            &["worktree", "remove", "--force", &root],
            "remove pinned Lab gate candidate checkout",
        )
        .is_err()
        {
            let _ = fs::remove_dir_all(&self.root);
            let _ = homeboy_core::git::run_git(
                &self.repository,
                &["worktree", "prune"],
                "prune pinned Lab gate candidate checkout",
            );
        }
    }
}

/// The Lab gate workspace is not the admitted candidate. The runner never
/// judged the candidate, so this is a retryable materialization fault of the
/// transport, never a validation verdict: Cook keeps the candidate and
/// `agent-task recover --regate` re-gates the same candidate (#20079).
fn candidate_materialization_fault(
    expected: &crate::agent_task_promotion::AgentTaskCandidateFingerprint,
    actual_head: Option<&str>,
    cause: impl std::fmt::Display,
) -> Error {
    let workspace = actual_head.map_or_else(String::new, |head| format!(", workspace HEAD {head}"));
    Error::new(
        homeboy_core::ErrorCode::RunnerLabTransportFailure,
        format!(
            "Lab gate workspace differs from the controller candidate (candidate HEAD {}{workspace}): {cause}",
            expected.head
        ),
        serde_json::json!({
            "field": "gate.candidate",
            "stage": "candidate_materialization",
            "gate_disposition": "unavailable",
            "expected_head": expected.head,
            "actual_head": actual_head,
            "expected_tree": expected.tree,
        }),
    )
    .with_retryable(true)
}

/// Error detail naming the disposition of a non-Git candidate a Lab gate
/// refused. The refusal is a Cook admission/configuration error: the same
/// workspace refuses identically on every replay, so recovery classifies it as
/// not recoverable instead of relaunching into it (#20440).
pub const NON_GIT_GATE_CANDIDATE_DETAIL: &str = "non_git_gate_candidate";

/// The one refusal for a Lab gate whose candidate is not a Git checkout.
pub(crate) fn non_git_gate_candidate(
    candidate: &AgentTaskPromotionCandidate,
    workspace: Option<&Path>,
) -> Error {
    let disposition = match candidate {
        AgentTaskPromotionCandidate::NonGit { disposition } => disposition.as_str(),
        AgentTaskPromotionCandidate::Git { .. } => "git",
    };
    let location = workspace.map_or_else(
        || "the gate workspace".to_string(),
        |path| format!("`{}`", path.display()),
    );
    let mut error = Error::validation_invalid_argument(
        "gate.candidate",
        format!(
            "Lab gates materialize only Git candidates; {location} is not a Git checkout ({disposition}). Run the Cook against the repository's checkout: clone it and pass `--repo <checkout path>`, or register it as a component"
        ),
        workspace.map(|path| path.display().to_string()),
        None,
    )
    .with_retryable(false);
    error.details[NON_GIT_GATE_CANDIDATE_DETAIL] = serde_json::json!(disposition);
    error
}

fn pinned_checkout_fault(
    fingerprint: &crate::agent_task_promotion::AgentTaskCandidateFingerprint,
    error: Error,
) -> Error {
    if error.details["workspace_sync"]["timed_out"] == true {
        return error;
    }
    candidate_materialization_fault(fingerprint, None, error.message)
}

impl LabGateRequest {
    pub fn identity(&self) -> Result<String> {
        serde_json::to_vec(self)
            .map(|bytes| {
                format!(
                    "sha256:{}",
                    homeboy_engine_primitives::content_hash::sha256_hex(&bytes)
                )
            })
            .map_err(|error| {
                Error::internal_json(
                    error.to_string(),
                    Some("encode Lab gate request".to_string()),
                )
            })
    }

    /// Controller side: the directory the Lab materializes for this gate, a
    /// private checkout of exactly the admitted candidate (its recorded HEAD
    /// and content tree), never the controller checkout's current state. A
    /// checkout whose branch or base advances after the candidate was
    /// fingerprinted (for example release commits landing on `main` during a
    /// Cook) therefore cannot change what the gate sees (#20079). The checkout
    /// is the repository root the fingerprint names, so a subdirectory
    /// candidate gates from its subpath inside it (#17235).
    pub fn pinned_candidate_checkout(&self, cwd: &Path) -> Result<PinnedCandidateCheckout> {
        self.pinned_candidate_checkout_with(cwd, None, homeboy_core::git::run_git)
    }

    /// Use the caller's supervised Git command for source materialization.
    pub fn pinned_candidate_checkout_with(
        &self,
        cwd: &Path,
        checkpoint: Option<&dyn Fn() -> Result<()>>,
        git: impl Fn(&Path, &[&str], &str) -> Result<String>,
    ) -> Result<PinnedCandidateCheckout> {
        let checkout = self.pinned_candidate_repository_with(cwd, checkpoint, &git)?;
        let crate::agent_task_promotion::AgentTaskPromotionCandidate::Git { fingerprint } =
            &self.candidate
        else {
            unreachable!("pinned repository requires a Git candidate");
        };
        git(
            &checkout.root,
            &["read-tree", "--reset", "-u", &fingerprint.tree],
            "check out pinned Lab gate candidate tree",
        )
        .map_err(|error| pinned_checkout_fault(fingerprint, error))?;
        Ok(checkout)
    }

    /// Pin HEAD for bundle creation without writing a controller worktree.
    pub fn pinned_candidate_repository_with(
        &self,
        cwd: &Path,
        checkpoint: Option<&dyn Fn() -> Result<()>>,
        git: impl Fn(&Path, &[&str], &str) -> Result<String>,
    ) -> Result<PinnedCandidateCheckout> {
        let AgentTaskPromotionCandidate::Git { fingerprint } = &self.candidate else {
            return Err(non_git_gate_candidate(&self.candidate, None));
        };
        if fingerprint.head.is_empty() || fingerprint.tree.is_empty() {
            return Err(Error::invalid_argument(
                "gate.candidate",
                "Lab gate candidate has no recorded HEAD and tree",
            ));
        }
        let bundling = crate::candidate_bundling::lock_candidate_bundling(checkpoint)?;
        let scratch = tempfile::Builder::new()
            .prefix("homeboy-lab-gate-candidate-")
            .tempdir()
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some("pinned candidate checkout".into()))
            })?;
        let root = scratch.path().join("candidate");
        let root_arg = root.display().to_string();
        git(
            cwd,
            &[
                "worktree",
                "add",
                "--detach",
                "--no-checkout",
                &root_arg,
                &fingerprint.head,
            ],
            "create pinned Lab gate candidate checkout",
        )
        .map_err(|error| pinned_checkout_fault(fingerprint, error))?;
        Ok(PinnedCandidateCheckout {
            repository: cwd.to_path_buf(),
            root,
            _scratch: scratch,
            _bundling: bundling,
        })
    }

    /// Runner side: the gate's working directory inside the materialized
    /// repository root `root`.
    pub fn gate_cwd(&self, root: &Path) -> Result<PathBuf> {
        let Some(subpath) = self.candidate_subpath.as_deref() else {
            return Ok(root.to_path_buf());
        };
        let cwd = root.join(validated_subpath(subpath)?);
        if !cwd.is_dir() {
            return Err(Error::invalid_argument(
                "gate.candidate_subpath",
                format!(
                    "Lab gate candidate subpath `{subpath}` is not a directory of the materialized workspace"
                ),
            ));
        }
        Ok(cwd)
    }

    /// Snapshot materialization may change the index projection and absolute
    /// path, but must retain the recorded HEAD and exact candidate tree.
    /// `cwd` is the materialized repository root (see `candidate_subpath`).
    pub fn verify_materialized_candidate(&self, cwd: &Path) -> Result<()> {
        match self.materialized_candidate_mismatch(cwd, None)? {
            Some(mismatch) => Err(mismatch.error),
            None => Ok(()),
        }
    }

    fn materialized_candidate_mismatch(
        &self,
        cwd: &Path,
        setup: Option<&crate::agent_task_dependency_paths::DependencyPaths>,
    ) -> Result<Option<CandidateMismatch>> {
        let mut actual = candidate_fingerprint(&cwd.display().to_string())?;
        if let (Some(setup), AgentTaskPromotionCandidate::Git { fingerprint }) =
            (setup, &mut actual)
        {
            fingerprint.tree = setup.filter(cwd, &fingerprint.tree)?.0;
        }
        let (expected, actual) = match (&self.candidate, &actual) {
            (
                AgentTaskPromotionCandidate::Git {
                    fingerprint: expected,
                },
                AgentTaskPromotionCandidate::Git {
                    fingerprint: actual,
                },
            ) => {
                if !expected.tree.is_empty()
                    && crate::agent_task_promotion::candidate_identity_differences(
                        &self.candidate,
                        &AgentTaskPromotionCandidate::Git {
                            fingerprint: actual.clone(),
                        },
                    )
                    .is_empty()
                {
                    return Ok(None);
                }
                (expected, actual)
            }
            (AgentTaskPromotionCandidate::Git { fingerprint }, _) => {
                return Ok(Some(CandidateMismatch {
                    error: candidate_materialization_fault(
                        fingerprint,
                        None,
                        "the workspace is not a Git checkout",
                    ),
                    mutation: None,
                }))
            }
            _ => {
                return Ok(Some(CandidateMismatch {
                    error: non_git_gate_candidate(&self.candidate, None),
                    mutation: None,
                }))
            }
        };
        let mut mutation = AgentTaskGateWorkspaceMutation {
            differing_paths: Vec::new(),
            generated_paths_restored: Vec::new(),
            expected_tree: expected.tree.clone(),
            actual_tree: actual.tree.clone(),
            path_comparison_error: None,
        };
        // Canonical candidate commits travel in the Git closure. Do not
        // substitute changed_files: those are relative to HEAD, not to the
        // admitted tree, and can hide missing tracked content.
        match homeboy_core::git::run_git_bytes_with_env(
            cwd,
            &[
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                &expected.tree,
                &actual.tree,
                "--",
            ],
            "compare admitted and materialized gate trees",
            &[],
        ) {
            Ok(bytes) => {
                mutation.differing_paths = bytes
                    .split(|byte| *byte == 0)
                    .filter(|path| !path.is_empty())
                    .map(|path| String::from_utf8_lossy(path).into_owned())
                    .collect();
            }
            Err(cause) => mutation.path_comparison_error = Some(cause.message),
        }
        let diagnostic_paths = bounded_mismatch_paths(&mutation.differing_paths);
        let cause = if diagnostic_paths.is_empty() {
            format!(
                "tree {} became {}",
                mutation.expected_tree, mutation.actual_tree
            )
        } else {
            diagnostic_paths.join(", ")
        };
        let mut error = candidate_materialization_fault(expected, Some(&actual.head), cause);
        error.details["actual_tree"] = serde_json::json!(mutation.actual_tree);
        match &mutation.path_comparison_error {
            Some(cause) => error.details["path_comparison_error"] = serde_json::json!(cause),
            None => error.details["differing_paths"] = serde_json::json!(diagnostic_paths),
        }
        Ok(Some(CandidateMismatch {
            error,
            mutation: Some(mutation),
        }))
    }

    /// The binding is the compatibility check: a runner on another Homeboy
    /// release that binds the receipt to this request ran this gate, so its
    /// evidence counts (#17856). Only when the binding fails is build skew
    /// named as its cause (#17761).
    pub fn verify_receipt(&self, receipt: &LabGateReceipt) -> Result<()> {
        if receipt.schema != LAB_GATE_RECEIPT_SCHEMA
            || receipt.request_sha256 != self.identity()?
            || receipt.candidate != self.candidate
            || receipt.report.id != format!("gate-{}", self.index)
        {
            verify_runner_build(&self.runner_id)?;
            return Err(Error::invalid_argument(
                "gate.receipt",
                "Lab gate receipt is not bound to the admitted candidate and invocation",
            ));
        }
        let context = homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::from_evidence_record(&receipt.execution_context)?;
        if context.runner_id() != self.runner_id
            || receipt
                .execution_context
                .pointer("/context/verification/state")
                .and_then(serde_json::Value::as_str)
                != Some("verified")
        {
            return Err(Error::invalid_argument(
                "gate.receipt",
                "Lab gate receipt has the wrong execution owner",
            ));
        }
        Ok(())
    }

    /// Bind a verified receipt to the exact job and its authoritative outcome.
    pub fn verify_terminal_receipt(
        &self,
        receipt: &LabGateReceipt,
        job: &homeboy_core::api_jobs::Job,
        expected_job_id: &str,
        controller_run_id: &str,
        exit_code: Option<i64>,
    ) -> Result<()> {
        self.verify_receipt(receipt)?;
        if (receipt.report.status == AgentTaskGateStatus::Succeeded
            || receipt
                .readiness
                .as_ref()
                .and_then(|value| value["status"].as_str())
                == Some("ready"))
            && (job.status != homeboy_core::api_jobs::JobStatus::Succeeded || exit_code != Some(0))
        {
            return Err(Error::invalid_argument(
                "gate.receipt",
                "passing gate artifact conflicts with the authoritative terminal job outcome",
            ));
        }
        let context = &receipt.execution_context["context"];
        if job.id.to_string() != expected_job_id
            || context["runner_job_id"].as_str() != Some(expected_job_id)
            || context["controller_run_id"].as_str() != Some(controller_run_id)
        {
            return Err(Error::invalid_argument(
                "gate.receipt",
                "Lab gate receipt belongs to a different accepted runner job",
            ));
        }
        Ok(())
    }
}

/// Controller and runner Homeboy versions that differ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerBuildSkew {
    pub controller: String,
    pub runner: String,
}

impl RunnerBuildSkew {
    /// The typed `runner.version_skew` error naming both versions and the
    /// command that converges them.
    pub fn error(&self, runner_id: &str) -> Error {
        let refresh = format!("homeboy runner refresh-homeboy {runner_id}");
        let next_action = format!(
            "converge controller Homeboy {} and runner `{runner_id}` Homeboy {} with `{refresh}` (runner behind) or `homeboy upgrade` (controller behind), then `homeboy agent-task recover` re-gates the preserved candidate",
            self.controller, self.runner
        );
        Error::new(
            homeboy_core::ErrorCode::RunnerVersionSkew,
            format!(
                "controller Homeboy {} differs from runner `{runner_id}` Homeboy {}; converge them with `{refresh}` (runner behind) or `homeboy upgrade` (controller behind)",
                self.controller, self.runner
            ),
            serde_json::json!({
                "gate_disposition": "unavailable",
                "runner_id": runner_id,
                "controller_version": self.controller,
                "runner_version": self.runner,
                "convergence_commands": [refresh, "homeboy upgrade"],
                "next_action": next_action,
            }),
        )
    }
}

/// Whether `error` is the controller/runner [`RunnerBuildSkew`] a Lab gate
/// placement observed, as opposed to a provenance build skew inside the
/// runner, which keeps its own semantics.
fn is_runner_build_skew(error: &Error) -> bool {
    error.code == homeboy_core::ErrorCode::RunnerVersionSkew
        && error.details.get("controller_version").is_some()
        && error.details.get("runner_version").is_some()
}

/// A skewed runner converges on its own soon after a refresh (#18434,
/// #18448), so the gate waits for it like it waits through pressure instead
/// of failing the Cook (#18376).
fn awaiting_runner_convergence(mut error: Error) -> Error {
    error.details["stage"] = serde_json::json!("runner_convergence");
    error.details["transient"] = serde_json::json!(true);
    error.retryable = Some(true);
    error
}

/// Explain a receipt the runner could not bind with `runner.version_skew`
/// when the transport observes that the runner runs another Homeboy version
/// than this controller. An unavailable observation is not skew; the binding
/// error stands.
fn verify_runner_build(runner_id: &str) -> Result<()> {
    match active_transport().build_skew(runner_id) {
        Ok(Some(skew)) => Err(skew.error(runner_id)),
        _ => Ok(()),
    }
}

/// Report a named Lab gate admission refusal. Freshness is diagnostic;
/// queued gates and steps use the same wait policy for the refusal reason.
pub fn lab_gate_admission_error(
    runner_id: &str,
    reason: &str,
    freshness: &str,
    next_action: Option<&str>,
) -> Error {
    let mut message = format!(
        "Lab gate runner `{runner_id}` cannot accept jobs (reasons: {reason}; daemon freshness: {freshness})"
    );
    if let Some(next_action) = next_action {
        message.push_str(&format!("; next: {next_action}"));
    }
    Error::new(
        homeboy_core::ErrorCode::RunnerLabTransportFailure,
        message,
        serde_json::json!({
            "gate_disposition": "unavailable",
            "stage": "admission",
            "runner_id": runner_id,
            "reasons": [reason],
            "freshness": freshness,
            "transient": homeboy_core::substrate_wait::admitted_work_waits_through(reason),
            "waited_seconds": null,
            "next_action": next_action,
        }),
    )
}

/// A remote runner that can accept a gate now, not merely queue it.
pub struct ReadyLabGateRunner {
    pub runner_id: String,
    pub free_slots: usize,
}

pub(super) struct AutoLabGatePlacement {
    pub runner_id: String,
    pub reason: String,
}

/// Avoid moving gates for short, ordinary waits in the controller queue.
const AUTO_GATE_MAX_LOCAL_ETA_SECONDS: u64 = 300;

pub(super) fn auto_lab_placement(
    observation: homeboy_core::local_gate_admission::LocalGateQueueObservation,
    ready_runner: impl FnOnce() -> Option<ReadyLabGateRunner>,
) -> Option<AutoLabGatePlacement> {
    let trigger = if let Some(load) = observation
        .load
        .filter(|load| *load >= observation.max_load)
    {
        format!(
            "controller CPU demand {load:.1} ≥ {}{}",
            observation.max_load,
            homeboy_core::host_load::cpu_jobs_suffix(&observation.top_cpu_jobs)
        )
    } else {
        let eta = observation
            .eta_seconds
            .filter(|eta| *eta > AUTO_GATE_MAX_LOCAL_ETA_SECONDS)?;
        format!("local queue ETA {eta}s > {AUTO_GATE_MAX_LOCAL_ETA_SECONDS}s")
    };
    let runner = ready_runner().filter(|runner| runner.free_slots > 0)?;
    Some(AutoLabGatePlacement {
        runner_id: runner.runner_id,
        reason: format!("auto: {trigger}, lab free {} → lab", runner.free_slots),
    })
}

pub trait LabGateTransport: Send + Sync {
    /// Find a remote runner eligible for this gate's environment, with free slots.
    fn ready_auto_runner(&self, _features: &[String]) -> Option<ReadyLabGateRunner> {
        None
    }
    /// An admitted runner offered as an alternative to local disk pressure.
    fn recovery_runner(&self) -> Option<String> {
        None
    }
    fn declared_runner(&self, _command: &str) -> Result<Option<String>> {
        Ok(None)
    }
    /// Observe whether the runner runs another Homeboy version than this
    /// controller. Transports without a runner observation report none.
    fn gate_runner_capabilities(&self, _runner_id: &str) -> Result<GateRunnerCapabilities> {
        Ok(GateRunnerCapabilities::default())
    }

    /// Give the runner transport a chance to reconnect before re-observation.
    fn on_admission_wait(&self, _runner_id: &str, _error: &Error) {}

    fn build_skew(&self, _runner_id: &str) -> Result<Option<RunnerBuildSkew>> {
        Ok(None)
    }
    /// Read the executing daemon's record of a submitted gate job. The daemon
    /// stamps a job's start when it admits it out of its capacity queue, so
    /// recovery can tell a gate that ran from one that never left the queue
    /// even when the controller died before it saw the start (#18709).
    /// Transports without a daemon job record report none.
    fn gate_job(&self, _runner_id: &str, _job_id: &str) -> Result<Option<LabGateJobState>> {
        Ok(None)
    }
    /// Read back the receipt of a gate job that already finished, through the
    /// same terminal projection a controller applies when it watched the job
    /// to its end, so recovery can adopt that verdict instead of re-running
    /// the gate (#18727). The caller binds the receipt to `request` before
    /// adopting it. Transports that cannot read a finished job report none.
    fn finished_gate_receipt(
        &self,
        _cwd: &Path,
        _request: &LabGateRequest,
        _job: &LabGateSubmittedJob,
    ) -> Result<Option<LabGateReceipt>> {
        Ok(None)
    }
    /// Own any reusable setup for a synchronous list of candidate gates.
    /// Dropping the guard ends the list, including on early return.
    fn setup_scope(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }

    fn execute(
        &self,
        cwd: &Path,
        request: &LabGateRequest,
        supervision: Option<&GateSupervision>,
    ) -> Result<LabGateReceipt>;
}

/// The executing daemon's record of one submitted gate job (#18709).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LabGateJobState {
    pub status: homeboy_core::api_jobs::JobStatus,
    /// The daemon admitted the job out of its capacity queue: a gate started.
    pub started: bool,
}

/// Read a submitted gate job through the registered transport.
pub(crate) fn gate_job(runner_id: &str, job_id: &str) -> Result<Option<LabGateJobState>> {
    active_transport().gate_job(runner_id, job_id)
}

/// Schema of the submission record a transport attaches to a gate job it
/// hands to a daemon, so a later controller can read the job's receipt back.
pub const LAB_GATE_JOB_SUBMISSION_SCHEMA: &str = "homeboy/lab-gate-job-submission/v1";

/// A gate job a controller handed to a daemon, as recorded at submission
/// (#18727). `submission` carries what the transport needs to read the job's
/// receipt back (its request identity, receipt location, evidence owner).
#[derive(Debug, Clone, PartialEq)]
pub struct LabGateSubmittedJob {
    pub runner_id: String,
    pub job_id: String,
    pub submission: serde_json::Value,
}

struct AdoptableGateJob {
    job: LabGateSubmittedJob,
    /// Why the last gate that read this job's receipt did not adopt it.
    rejection: Option<String>,
}

#[derive(Default)]
struct GateJobAdoption {
    jobs: Vec<AdoptableGateJob>,
    outcomes: Vec<serde_json::Value>,
}

thread_local! {
    static ADOPTABLE_GATE_JOBS: std::cell::RefCell<Option<GateJobAdoption>> =
        std::cell::RefCell::new(None);
}

/// Run `operation` with `jobs`, finished gate jobs a dead controller
/// submitted, offered to the gates it dispatches: a gate whose request the
/// finished job's receipt is bound to adopts that receipt instead of running
/// again (#18727). Returns one outcome per offered job: adopted, or why not.
pub(crate) fn with_adoptable_gate_jobs<T>(
    jobs: Vec<LabGateSubmittedJob>,
    operation: impl FnOnce() -> T,
) -> (T, Vec<serde_json::Value>) {
    if jobs.is_empty() {
        return (operation(), Vec::new());
    }
    struct Restore(Option<Option<GateJobAdoption>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                ADOPTABLE_GATE_JOBS.with(|slot| *slot.borrow_mut() = previous);
            }
        }
    }
    let adoption = GateJobAdoption {
        jobs: jobs
            .into_iter()
            .map(|job| AdoptableGateJob {
                job,
                rejection: None,
            })
            .collect(),
        outcomes: Vec::new(),
    };
    let restore = Restore(Some(
        ADOPTABLE_GATE_JOBS.with(|slot| slot.replace(Some(adoption))),
    ));
    let result = operation();
    let adoption = ADOPTABLE_GATE_JOBS
        .with(|slot| slot.borrow_mut().take())
        .unwrap_or_default();
    drop(restore);
    let mut outcomes = adoption.outcomes;
    outcomes.extend(adoption.jobs.into_iter().map(|pending| {
        adoption_outcome(
            &pending.job,
            false,
            pending.rejection.as_deref().unwrap_or(
                "no gate of this execution has the request the job ran (candidate or gate commands differ)",
            ),
        )
    }));
    (result, outcomes)
}

fn adoption_outcome(job: &LabGateSubmittedJob, adopted: bool, reason: &str) -> serde_json::Value {
    serde_json::json!({
        "runner_id": job.runner_id,
        "job_id": job.job_id,
        "request_sha256": job.submission.get("request_sha256"),
        "adopted": adopted,
        "reason": reason,
    })
}

/// The receipt of an offered finished gate job that ran exactly `request`:
/// the recorded candidate and gate command, bound by the receipt's request
/// identity and candidate (`verify_receipt`). A receipt that cannot be read
/// withdraws the job; one bound to another request leaves it for another gate.
fn adopt_finished_gate_job(cwd: &Path, request: &LabGateRequest) -> Result<Option<LabGateReceipt>> {
    if request.preflight_only {
        return Ok(None);
    }
    let identity = request.identity()?;
    let offered = ADOPTABLE_GATE_JOBS.with(|slot| {
        slot.borrow().as_ref().map(|adoption| {
            adoption
                .jobs
                .iter()
                .map(|pending| pending.job.clone())
                .filter(|job| {
                    job.runner_id == request.runner_id
                        && job
                            .submission
                            .get("request_sha256")
                            .and_then(serde_json::Value::as_str)
                            .is_none_or(|recorded| recorded == identity)
                })
                .collect::<Vec<_>>()
        })
    });
    let Some(offered) = offered else {
        return Ok(None);
    };
    let settle = |job: &LabGateSubmittedJob, adopted: bool, reason: String, withdraw: bool| {
        ADOPTABLE_GATE_JOBS.with(|slot| {
            let mut slot = slot.borrow_mut();
            let Some(adoption) = slot.as_mut() else {
                return;
            };
            let Some(position) = adoption.jobs.iter().position(|pending| &pending.job == job)
            else {
                return;
            };
            if withdraw {
                adoption.jobs.remove(position);
                adoption
                    .outcomes
                    .push(adoption_outcome(job, adopted, &reason));
            } else {
                adoption.jobs[position].rejection = Some(reason);
            }
        });
    };
    for job in offered {
        let receipt = match active_transport().finished_gate_receipt(cwd, request, &job) {
            Ok(Some(receipt)) => receipt,
            Ok(None) => {
                settle(
                    &job,
                    false,
                    "receipt_unavailable: the runner transport cannot read this finished job's receipt".to_string(),
                    true,
                );
                continue;
            }
            Err(error) => {
                settle(
                    &job,
                    false,
                    format!("receipt_unavailable: {}", error.message),
                    true,
                );
                if is_terminal_gate_validation_error(&error) {
                    return Err(error);
                }
                continue;
            }
        };
        if let Err(error) = request.verify_receipt(&receipt) {
            settle(
                &job,
                false,
                format!("receipt_mismatch: {}", error.message),
                false,
            );
            continue;
        }
        settle(
            &job,
            true,
            format!(
                "receipt bound to gate-{} of the recorded candidate ({identity})",
                request.index
            ),
            true,
        );
        return Ok(Some(receipt));
    }
    Ok(None)
}

pub(crate) fn with_local_reserve_recovery(mut error: Error) -> Error {
    if error.details.get("reserve_bytes").is_some() {
        if let Some(runner) = active_transport().recovery_runner() {
            let hint = format!(
                "Use `homeboy cleanup --include shared-cargo-targets --apply` or retry recovery with `--gate-runner {runner}`."
            );
            error = error.with_hint(hint);
        }
    }
    error
}

/// Lab gates always materialize their environment in private directories.
pub(super) fn validate_lab_gate_environment(policy: &AgentTaskGateEnvironmentPolicy) -> Result<()> {
    if !policy.isolate_home || !policy.isolate_xdg {
        return Err(Error::invalid_argument(
            "gate.environment",
            "Lab gates require private HOME and XDG directories",
        )
        .with_hint("Lab gates are always isolated; remove `--isolate-gate-home false`."));
    }
    Ok(())
}

pub(crate) fn declared_runner(command: &str) -> Result<Option<String>> {
    active_transport().declared_runner(command)
}

/// Guard factory for the Lab runner's operation-local identity observations.
pub type RunnerIdentityScope = fn() -> Box<dyn std::any::Any>;
static RUNNER_IDENTITY_SCOPE: std::sync::RwLock<Option<[RunnerIdentityScope; 2]>> =
    std::sync::RwLock::new(None);

pub fn register_runner_identity_scope(enter: RunnerIdentityScope, suspend: RunnerIdentityScope) {
    *RUNNER_IDENTITY_SCOPE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some([enter, suspend]);
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_RUNNER_IDENTITY_SCOPE: std::cell::Cell<Option<RunnerIdentityScope>> = const { std::cell::Cell::new(None) };
}

/// Hold for one gate round, admission pass or promotion attempt: each runner's
/// Homeboy identity is then probed once. Refresh still suspends the scope.
pub(crate) fn runner_identity_scope() -> Option<Box<dyn std::any::Any>> {
    #[cfg(test)]
    if let Some(enter) = TEST_RUNNER_IDENTITY_SCOPE.with(std::cell::Cell::get) {
        return Some(enter());
    }
    let scopes = *RUNNER_IDENTITY_SCOPE
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    scopes.map(|[enter, _]| enter())
}

fn suspend_runner_identity_scope() -> Option<Box<dyn std::any::Any>> {
    let scopes = *RUNNER_IDENTITY_SCOPE
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    scopes.map(|[_, suspend]| suspend())
}

struct Unavailable;
impl LabGateTransport for Unavailable {
    fn execute(
        &self,
        _: &Path,
        _: &LabGateRequest,
        _: Option<&GateSupervision>,
    ) -> Result<LabGateReceipt> {
        Err(Error::new(
            homeboy_core::ErrorCode::RunnerLabTransportFailure,
            "admitted Lab gate execution transport is unavailable",
            serde_json::json!({"gate_disposition":"unavailable", "stage":"transport_registration"}),
        ))
    }
}

homeboy_engine_primitives::provider_registry_arc! {
    provider: dyn LabGateTransport,
    noop: Unavailable,
    register: pub fn register_lab_gate_transport,
    active: pub fn active_transport,
}

/// How many times a gate whose runner job never spawned is re-admitted before
/// the gate is reported unavailable. Each re-admission is a fresh runner job
/// that waits in the daemon's capacity queue again (#18121).
pub const LAB_GATE_PRE_SPAWN_READMISSION_BUDGET: u32 = 3;

/// The stage a runner gate job reports when it terminated before its child
/// process spawned, so it never judged the candidate.
pub const LAB_GATE_PRE_SPAWN_STAGE: &str = "pre_spawn";

/// A runner gate job that terminated before spawning its child. It never ran
/// the gate; a retryable failure (an expired pre-spawn reservation) is
/// re-admitted by [`dispatch`] within [`LAB_GATE_PRE_SPAWN_READMISSION_BUDGET`].
pub fn gate_job_never_spawned(
    job_id: &str,
    failure: &homeboy_core::api_jobs::RemoteRunnerPreSpawnFailure,
) -> Error {
    Error::new(
        homeboy_core::ErrorCode::RunnerLabTransportFailure,
        format!(
            "runner gate job `{job_id}` never spawned: {}",
            failure.reason()
        ),
        serde_json::json!({
            "job_id": job_id,
            "stage": LAB_GATE_PRE_SPAWN_STAGE,
            "gate_disposition": "unavailable",
            "pre_spawn_failure": failure,
        }),
    )
    .with_retryable(failure.retryable())
}

/// Whether `error` is a Lab gate *transport* failure: the runner never judged
/// the candidate (promisor hydration, a lost terminal receipt, a runner that
/// stayed under pressure or disconnected, a runner on another Homeboy build
/// that has not converged yet). It is infrastructure, distinct from
/// a gate that ran and failed, from a runner that answered "not ready" for a
/// missing toolchain, and from a configuration error no retry can fix. A Cook
/// never discards or blocks provider work on it: the gates re-observe the
/// runner and `agent-task recover` re-gates the preserved candidate (#18121).
pub fn is_lab_gate_transport_failure(error: &Error) -> bool {
    let details = &error.details;
    details
        .get("gate_disposition")
        .and_then(serde_json::Value::as_str)
        == Some("unavailable")
        && error.retryable != Some(false)
        && details.get("pre_handoff_configuration_error") != Some(&serde_json::json!(true))
        && details.get("stage").and_then(serde_json::Value::as_str) != Some("readiness")
        && error.code != homeboy_core::ErrorCode::GateRuntimeUnavailable
        && (error.code != homeboy_core::ErrorCode::RunnerVersionSkew || is_runner_build_skew(error))
}

/// A typed refusal from the runner, not a missing or unverifiable receipt.
pub(crate) fn is_terminal_gate_validation_error(error: &Error) -> bool {
    error.retryable == Some(false)
        && error.code.as_str().starts_with("validation.")
        && error.details["stage"] == "terminal_projection"
}

fn is_retryable_pre_spawn_failure(error: &Error) -> bool {
    error
        .details
        .get("stage")
        .and_then(serde_json::Value::as_str)
        == Some(LAB_GATE_PRE_SPAWN_STAGE)
        && error.retryable == Some(true)
}

/// Every Lab gate execution, readiness preflight included, waits through
/// transient substrate refusals such as pressure instead of failing the Cook
/// (#17776, #18058), and re-admits a gate whose runner job never spawned
/// within a bounded budget (#18121). A receipt the runner could not bind
/// because it runs another Homeboy build waits, within the same budget, for
/// the runner to converge and then re-gates; past the budget it is the same
/// candidate-preserving transport non-execution (#18376).
fn execute_through_substrate_waits(
    cwd: &Path,
    request: &LabGateRequest,
    supervision: Option<&GateSupervision>,
) -> Result<LabGateReceipt> {
    execute_through_substrate_waits_within(
        cwd,
        request,
        supervision,
        homeboy_core::substrate_wait::SUBSTRATE_WAIT_DEADLINE,
    )
}

fn execute_through_substrate_waits_within(
    cwd: &Path,
    request: &LabGateRequest,
    supervision: Option<&GateSupervision>,
    deadline: Duration,
) -> Result<LabGateReceipt> {
    let cancelled = || {
        supervision.is_some_and(|policy| {
            (policy.is_cancelled)() || policy.replaces_lab_runner(&request.runner_id)
        })
    };
    const WAIT_LABEL: &str = "Lab gate execution";
    let mut never_spawned = Vec::new();
    let mut skewed = false;
    let accepted_job_unsettled = std::cell::Cell::new(false);
    loop {
        let suspended_identities = std::cell::RefCell::new(None);
        let mut waiting_since = None;
        let error = match homeboy_core::substrate_wait::wait_through(
            WAIT_LABEL,
            deadline,
            || cancelled() || accepted_job_unsettled.get(),
            |error, _, delay| {
                *suspended_identities.borrow_mut() = suspend_runner_identity_scope();
                if let Some(policy) = supervision {
                    let now = chrono::Utc::now();
                    let reason =
                        homeboy_core::foreground_wait::WaitSubject::from_refusal(WAIT_LABEL, error)
                            .reason
                            .unwrap_or_else(|| error.code.as_str().to_owned());
                    policy.before_submission_heartbeat(
                        &super::AgentTaskGateLiveStatus {
                            visibility: request.visibility,
                            reveal_policy: request.reveal_policy,
                            admission_wait: Some(super::GateAdmissionWait {
                                waiting_for: reason,
                                runner_id: Some(request.runner_id.clone()),
                                waiting_since: Some(*waiting_since.get_or_insert(now)),
                                next_check_at: now + delay,
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        "admission",
                    )?;
                }
                if error.details["stage"] == "admission" {
                    active_transport().on_admission_wait(&request.runner_id, error);
                }
                Ok(())
            },
            || {
                drop(suspended_identities.borrow_mut().take());
                // While skewed, re-observe the runner build before spending
                // another gate run on a receipt it cannot bind.
                if skewed {
                    verify_runner_build(&request.runner_id).map_err(awaiting_runner_convergence)?;
                }
                let receipt = active_transport()
                    .execute(cwd, request, supervision)
                    .inspect_err(|error| {
                        accepted_job_unsettled.set(error.details["accepted_job_unsettled"] == true);
                    })?;
                match request.verify_receipt(&receipt) {
                    Err(error) if is_runner_build_skew(&error) => {
                        skewed = true;
                        Err(awaiting_runner_convergence(error))
                    }
                    _ => {
                        skewed = false;
                        Ok(receipt)
                    }
                }
            },
        ) {
            Ok(receipt) => return Ok(receipt),
            Err(error) => error,
        };
        drop(suspended_identities);
        // A job that may still own the gate must settle before we can submit
        // again, even if the operator has requested a different placement.
        if accepted_job_unsettled.get() {
            return Err(error);
        }
        // An operator re-placed the gate while it waited for this runner:
        // nothing started here, so the gate runs at its new placement (#20563).
        if supervision.is_some_and(|policy| policy.replaces_lab_runner(&request.runner_id)) {
            let mut error = error;
            error.details[super::GATE_REPLACED_DETAIL] = serde_json::json!(true);
            return Err(error);
        }
        if !is_retryable_pre_spawn_failure(&error) {
            return Err(error);
        }
        never_spawned.push(error.details.get("job_id").cloned());
        let readmissions = never_spawned.len() as u32 - 1;
        if readmissions >= LAB_GATE_PRE_SPAWN_READMISSION_BUDGET || cancelled() {
            let mut error = error;
            error.message = format!(
                "{}; re-admitted {readmissions} of {LAB_GATE_PRE_SPAWN_READMISSION_BUDGET} times, every runner job expired before spawn",
                error.message
            );
            error.details["pre_spawn_readmissions"] = serde_json::json!(readmissions);
            error.details["pre_spawn_readmission_budget"] =
                serde_json::json!(LAB_GATE_PRE_SPAWN_READMISSION_BUDGET);
            error.details["never_spawned_job_ids"] = serde_json::json!(never_spawned);
            // A new continuation must not reset this gate's readmission budget.
            return Err(error.with_retryable(false));
        }
        homeboy_core::log_status!(
            "wait",
            "Lab gate execution: {} — re-admitting ({} of {})",
            error.message,
            readmissions + 1,
            LAB_GATE_PRE_SPAWN_READMISSION_BUDGET
        );
    }
}

/// Refuse a Lab receipt when the controller candidate it gated no longer holds
/// the admitted identity. Only HEAD and the content tree are identity (one
/// owner: `candidate_identity_differences`); a re-staged index or a different
/// path to the same content is not a changed candidate (#18812). The refusal
/// names each differing field with its expected and actual value.
fn verify_controller_candidate_unchanged(
    cwd: &Path,
    admitted: &AgentTaskPromotionCandidate,
) -> Result<()> {
    let actual = candidate_fingerprint(&cwd.display().to_string())?;
    let differences =
        crate::agent_task_promotion::candidate_identity_differences(admitted, &actual);
    if differences.is_empty() {
        return Ok(());
    }
    let summary = differences
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    let mut error = Error::invalid_argument(
        "gate.candidate",
        format!("controller candidate changed during Lab gate execution: {summary}"),
    );
    error.details["candidate_differences"] = serde_json::json!(differences);
    error.details["workspace"] = serde_json::json!(cwd.display().to_string());
    Err(error)
}

/// Wait before retrying a Lab gate whose dependency setup failed to reach
/// the network.
const LAB_GATE_SETUP_NETWORK_BACKOFF: Duration = if cfg!(test) {
    Duration::from_millis(10)
} else {
    Duration::from_secs(10)
};

pub(super) fn dispatch(
    cwd: &Path,
    request: &LabGateRequest,
    supervision: Option<&GateSupervision>,
) -> Result<AgentTaskGateReport> {
    let mut setup_attempts = Vec::new();
    let mut receipt = None;
    for attempt in 0..2 {
        // A finished job a dead controller submitted for exactly this request
        // already ran the gate: adopt its receipt instead of running it again
        // (#18727). Its verdict goes through the same checks as a fresh one.
        let adopted = if attempt == 0 {
            adopt_finished_gate_job(cwd, request)?
        } else {
            None
        };
        // The daemon queues pressure itself; this waits only through a lease
        // republish or other substrate transient where the gate never ran (#17776).
        let executed = match adopted {
            Some(receipt) => Ok(receipt),
            None => {
                super::execution_start::check_fresh_dispatch()?;
                execute_through_substrate_waits(cwd, request, supervision)
            }
        };
        let mut result = match executed {
            Ok(receipt) => receipt,
            Err(error) if is_terminal_gate_validation_error(&error) => return Err(error),
            // The old job is known terminal, so retrying cannot overlap it.
            // Do not do this for observation gaps on an unsettled job.
            Err(error)
                if attempt == 0
                    && error.code == homeboy_core::ErrorCode::RunnerLabTransportFailure
                    && error.details["stage"] == "terminal_projection"
                    && error.details["job_id"].is_string()
                    && error.details["accepted_job_unsettled"] != true
                    && error.details[super::GATE_REPLACED_DETAIL] != true
                    && is_lab_gate_transport_failure(&error)
                    && !supervision.is_some_and(|policy| {
                        (policy.is_cancelled)() || policy.replaces_lab_runner(&request.runner_id)
                    }) =>
            {
                continue;
            }
            // Withdrawn from the queue for the operator's new placement: the
            // caller runs the gate there (#20563).
            Err(error) if error.details[super::GATE_REPLACED_DETAIL] == true => return Err(error),
            Err(error) => {
                let storage = error.is_storage_exhausted()
                    || homeboy_core::error::message_reports_storage_exhaustion(&error.message);
                if storage
                    && error.details["accepted_job_unsettled"] != true
                    && error.details["gate_disposition"] != "cancelled"
                {
                    if attempt == 0 && !supervision.is_some_and(|policy| (policy.is_cancelled)()) {
                        // Submit a fresh job through admission, never a second child of this job.
                        continue;
                    }
                    return Ok(non_execution_report(
                        request,
                        &gate_execute_unavailable(
                            error.with_retryable(true),
                            "materialization",
                            None,
                        ),
                    ));
                }
                let error = gate_execute_unavailable(error, "transport", None);
                return Ok(non_execution_report(request, &error));
            }
        };
        // A receipt the controller cannot bind is wrapper evidence, not a
        // verdict on the candidate (#17649).
        if let Err(error) = request.verify_receipt(&result) {
            let error = gate_execute_unavailable(
                error,
                "receipt_verification",
                result.artifact_ref.as_deref(),
            );
            return Ok(non_execution_report(request, &error));
        }
        result.report.reclassify_lab_transport_failure();
        let failed_setup = result.setup.iter().find(|outcome| {
            outcome.status == homeboy_core::deps::DependencyHydrationStatus::Failed
        });
        let cancelled = result.setup.iter().any(|outcome| {
            outcome.termination == homeboy_core::deps::DependencyHydrationTermination::Cancelled
        });
        // Retry runner supervision non-verdicts within this bounded gate
        // dispatch, without asking Cook for another provider attempt.
        let execution_unavailable = result.report.status == AgentTaskGateStatus::Unavailable
            && result.report.termination != AgentTaskGateTermination::Cancelled
            && result
                .report
                .lab_receipt
                .as_ref()
                .is_some_and(|receipt| receipt["retryable"] == true);
        let retry = failed_setup.map_or(execution_unavailable, |outcome| {
            outcome.is_transient() || setup_storage_exhausted(outcome)
        });
        let network = failed_setup.is_some_and(|outcome| outcome.network_failure());
        setup_attempts.extend(result.setup.iter().cloned());
        receipt = Some(result);
        let stopped = || supervision.is_some_and(|policy| (policy.is_cancelled)());
        if !retry || cancelled || stopped() || attempt == 1 {
            break;
        }
        // A network outage gets time to clear before the one retry (#20474).
        if network {
            let resume = std::time::Instant::now() + LAB_GATE_SETUP_NETWORK_BACKOFF;
            while std::time::Instant::now() < resume && !stopped() {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
    let receipt = receipt.expect("setup always has an initial attempt");
    // A runner receipt cannot authorize a destination edited during transport.
    verify_controller_candidate_unchanged(cwd, &request.candidate)?;
    // The runner owns dependency setup for its gates: a failed setup never ran
    // the gate, so it is unavailable verification, not candidate code (#16262).
    if let Some(failed) = receipt
        .setup
        .iter()
        .find(|outcome| outcome.status == homeboy_core::deps::DependencyHydrationStatus::Failed)
    {
        let mut error = lab_dependency_setup_error(failed);
        error.details["artifact_ref"] = serde_json::json!(receipt.artifact_ref);
        let mut report = non_execution_report(request, &error);
        report.setup = setup_attempts;
        return Ok(report);
    }
    // `failed` means the declared command ran and returned non-zero (or
    // rewrote the candidate it ran on). Any other failed receipt is the
    // wrapper's own failure, so the gate is unavailable (#17649).
    if receipt.report.status == AgentTaskGateStatus::Failed
        && receipt.report.exit_code == 0
        && receipt.report.workspace_mutation.is_none()
    {
        let mut details = serde_json::json!({});
        if receipt.report.visibility != AgentTaskGateVisibility::Private {
            details["stderr_tail"] = serde_json::json!(text_tail(&receipt.report.stderr, 20));
        }
        let error = gate_execute_unavailable(
            Error::new(
                homeboy_core::ErrorCode::InternalUnexpected,
                "gate-execute reported a failed gate without a non-zero command exit",
                details,
            ),
            "gate_execute",
            receipt.artifact_ref.as_deref(),
        );
        let mut report = non_execution_report(request, &error);
        report.setup = setup_attempts;
        return Ok(report);
    }
    let mut report = receipt.report;
    report.setup = setup_attempts;
    if let Some(evidence) = report.failure_evidence.as_mut() {
        backfill_lint_findings(evidence, &report.stdout);
    }
    // The step is an in-memory compatibility view and is not on the wire.
    // Rebuild it from the verified terminal result, never its serde skip default.
    rebuild_terminal_step(&mut report);
    if let Some(disposition) = report.lab_receipt.as_mut().filter(|value| {
        value.get("schema").and_then(serde_json::Value::as_str) == Some(LAB_GATE_DISPOSITION_SCHEMA)
    }) {
        disposition["artifact_ref"] = serde_json::json!(receipt.artifact_ref);
        return Ok(report);
    }
    report.lab_receipt = Some(serde_json::json!({
        "schema": receipt.schema,
        "request_sha256": receipt.request_sha256,
        "candidate": receipt.candidate,
        "execution_context": receipt.execution_context,
        "artifact_ref": receipt.artifact_ref,
        "materialization": receipt.materialization,
    }));
    Ok(report)
}

/// Type a wrapper/receipt error as the retryable non-execution of its stage.
/// A cancelled disposition stays cancelled; a missing stage is named.
fn gate_execute_unavailable(mut error: Error, stage: &str, artifact_ref: Option<&str>) -> Error {
    if !error.details.is_object() {
        error.details = serde_json::json!({});
    }
    if error
        .details
        .get("stage")
        .is_none_or(serde_json::Value::is_null)
    {
        error.details["stage"] = serde_json::json!(stage);
    }
    if error
        .details
        .get("gate_disposition")
        .is_none_or(serde_json::Value::is_null)
    {
        error.details["gate_disposition"] = serde_json::json!("unavailable");
    }
    if let Some(artifact_ref) = artifact_ref {
        error.details["artifact_ref"] = serde_json::json!(artifact_ref);
    }
    // Losing observation is not permission to replace a job that still owns
    // a queue slot (or may already be executing). Require reconciliation.
    if error.details["accepted_job_unsettled"] == true {
        error.retryable = Some(false);
    } else {
        error.retryable.get_or_insert(true);
    }
    error
}

/// Runner-side execution errors need the same retry contract as transport
/// failures: neither produced a verdict that can reject the candidate.
fn runner_gate_execution_error(mut error: Error) -> Error {
    if error.is_storage_exhausted() {
        error.retryable = Some(true);
    }
    gate_execute_unavailable(error, "gate_execute", None)
}

/// The typed cause `gate-execute` reports with its non-zero exit, so it never
/// exits without one (#17649): the failed command with its exit code and
/// output tail, the non-execution stage and cause, or `internal` with the
/// stderr tail. `None` when the receipt passes.
pub fn gate_execute_failure(receipt: &LabGateReceipt) -> Option<serde_json::Value> {
    let report = &receipt.report;
    let ready = receipt
        .readiness
        .as_ref()
        .and_then(|value| value.get("status"))
        .and_then(serde_json::Value::as_str)
        == Some("ready");
    if report.status == AgentTaskGateStatus::Succeeded || ready {
        return None;
    }
    let visible = report.visibility != AgentTaskGateVisibility::Private;
    let tail = |text: &str| visible.then(|| text_tail(text, 20));
    let command = visible.then(|| report.command.join(" "));
    let disposition = report.lab_receipt.as_ref().filter(|value| {
        value.get("schema").and_then(serde_json::Value::as_str) == Some(LAB_GATE_DISPOSITION_SCHEMA)
    });
    let failure = if report.status == AgentTaskGateStatus::Failed
        && (report.exit_code != 0 || report.workspace_mutation.is_some())
    {
        serde_json::json!({
            "code": "gate.failed",
            "message": format!("deterministic gate {} exited {}", report.id, report.exit_code),
            "details": {"stage": "gate_command", "command": command, "exit_code": report.exit_code},
            "stdout_tail": tail(&report.stdout),
            "stderr_tail": tail(&report.stderr),
            "retryable": false,
        })
    } else if let Some(disposition) = disposition {
        serde_json::json!({
            "code": disposition.get("error_code"),
            "message": disposition.pointer("/diagnostic/message").and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("deterministic gate {} did not execute", report.id)),
            "details": {"stage": disposition.get("stage"), "gate_disposition": disposition.get("disposition"), "command": command},
            "retryable": disposition.get("retryable"),
        })
    } else {
        serde_json::json!({
            "code": homeboy_core::ErrorCode::InternalUnexpected.as_str(),
            "message": format!("gate-execute ended without a gate result (gate status {:?})", report.status),
            "details": {"stage": "gate_execute", "command": command},
            "stderr_tail": tail(&report.stderr),
            "retryable": true,
        })
    };
    Some(homeboy_core::redaction::redact_json(&failure))
}

pub(super) fn rebuild_terminal_step(report: &mut AgentTaskGateReport) {
    report.step = homeboy_core::plan::PlanStepBuilder::new(
        report.id.clone(),
        "agent_task.gate",
        match report.status {
            AgentTaskGateStatus::Succeeded => PlanStepStatus::Success,
            AgentTaskGateStatus::Failed => PlanStepStatus::Failed,
            AgentTaskGateStatus::Skipped
            | AgentTaskGateStatus::Deferred
            | AgentTaskGateStatus::Unavailable => PlanStepStatus::Skipped,
        },
    )
    .gate_result(HomeboyGateResult::from(report.clone()))
    .build();
}

/// A gate that ran but left tracked candidate content changed is a failed
/// gate, never a pass and never a transport failure: the receipt keeps the
/// real exit code, termination and output tails, names the rewritten paths
/// first in stderr and carries the typed mutation record (#16920).
fn fail_for_workspace_mutation(
    report: &mut AgentTaskGateReport,
    command: &str,
    mutation: AgentTaskGateWorkspaceMutation,
) {
    let paths = if mutation.differing_paths.is_empty() {
        match &mutation.path_comparison_error {
            Some(cause) => format!("unnamed paths ({cause})"),
            None => format!(
                "tree {} became {}",
                mutation.expected_tree, mutation.actual_tree
            ),
        }
    } else {
        mutation.differing_paths.join(", ")
    };
    let explanation = format!(
        "the gate modified tracked files: {paths}; Lab gates must leave the candidate tree unchanged (build outputs the repository marks `linguist-generated` in .gitattributes are restored after each gate)"
    );
    report.stderr = if report.stderr.is_empty() {
        explanation.clone()
    } else {
        format!("{explanation}\n{}", report.stderr)
    };
    report.status = AgentTaskGateStatus::Failed;
    if report.test_execution_outcome
        == Some(homeboy_engine_primitives::test_execution::TestExecutionOutcome::Passed)
    {
        report.test_execution_outcome =
            Some(homeboy_engine_primitives::test_execution::TestExecutionOutcome::Failed);
    }
    let feedback = format!(
        "The gate `{command}` rewrote tracked candidate files ({paths}). Lab gates must leave non-generated candidate files unchanged. Change the gate to check those files without rewriting them."
    );
    match report.failure_evidence.as_mut() {
        Some(evidence) => {
            evidence.summary = format!("{explanation}; {}", evidence.summary);
            evidence.stderr_tail = text_tail(&report.stderr, 20);
            evidence.agent_feedback = format!("{feedback} {}", evidence.agent_feedback);
        }
        None => {
            report.failure_evidence = Some(AgentTaskGateFailureEvidence {
                classification: AgentTaskGateFailureClassification::CandidateCode,
                summary: format!("deterministic gate failed: {explanation}: {command}"),
                command: command.to_string(),
                exit_code: report.exit_code,
                stdout_tail: text_tail(&report.stdout, 20),
                stderr_tail: text_tail(&report.stderr, 20),
                failed_tests: Vec::new(),
                agent_feedback: feedback,
                diagnostics: Vec::new(),
            });
        }
    }
    report.workspace_mutation = Some(mutation);
    rebuild_terminal_step(report);
}

fn non_execution_report(request: &LabGateRequest, error: &Error) -> AgentTaskGateReport {
    gate_non_execution_report(
        request.index,
        request.argv.clone(),
        request.visibility,
        request.reveal_policy,
        error,
    )
}

/// A Lab gate that never executed has no verdict on the candidate: it is
/// `Unavailable` (promotion `GateEnvironmentUnavailable`), carries no exit code and no
/// candidate-code failure evidence, and names its typed cause (#16932).
pub(crate) fn gate_non_execution_report(
    index: usize,
    argv: Vec<String>,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    error: &Error,
) -> AgentTaskGateReport {
    let disposition = error
        .details
        .get("gate_disposition")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unavailable");
    let diagnostic = homeboy_core::redaction::redact_json(&serde_json::json!({
        "code": error.code.as_str(),
        "message": error.message,
        "details": error.details,
    }));
    let message = format!(
        "Gate unavailable: setup or execution infrastructure did not execute the gate: [{}] {}",
        error.code.as_str(),
        diagnostic["message"].as_str().unwrap_or("unknown cause"),
    );
    // Exit code 0 is the not-executed representation `Skipped` uses; the
    // status, never the exit code, carries the outcome.
    let mut report = AgentTaskGateReport::new(
        format!("gate-{index}"),
        argv,
        0,
        "",
        &message,
        None,
        visibility,
        reveal_policy,
        AgentTaskGateEnvironment::default(),
    );
    report.status = AgentTaskGateStatus::Unavailable;
    if disposition == "cancelled" {
        report.termination = AgentTaskGateTermination::Cancelled;
    }
    report.lab_receipt = Some(serde_json::json!({
        "schema": LAB_GATE_DISPOSITION_SCHEMA,
        "disposition": disposition,
        "executed": false,
        "error_code": error.code.as_str(),
        "stage": error.details.get("stage"),
        "job_id": error.details.get("job_id"),
        "retryable": error.retryable,
        "artifact_ref": error.details.get("artifact_ref"),
        "diagnostic": diagnostic,
    }));
    rebuild_terminal_step(&mut report);
    report
}

/// A gate its supervisor cancelled before it started: `Unavailable` with a
/// `Cancelled` termination, the shape a cancelled running gate also takes.
/// `stage` names where the cancellation stopped it.
pub(crate) fn gate_cancelled_before_start_report(
    index: usize,
    argv: Vec<String>,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    stage: &str,
) -> AgentTaskGateReport {
    let error = Error::new(
        homeboy_core::ErrorCode::InternalUnexpected,
        format!("gate cancelled before it started ({stage})"),
        serde_json::json!({"gate_disposition": "cancelled", "stage": stage}),
    );
    gate_non_execution_report(index, argv, visibility, reveal_policy, &error)
}

pub(super) fn preflight(
    cwd: &Path,
    runner_id: &str,
    environment: &AgentTaskGateEnvironmentPolicy,
    toolchains: &[AgentTaskGateToolchainRequirement],
    packages: &[AgentTaskGatePackageArtifactRequirement],
    timeout: Duration,
) -> Result<()> {
    let required_environment_features = required_environment_features(environment)?;
    preflight_environment_features(runner_id, &required_environment_features)?;
    // Readiness judges the runner, not the operator's uncommitted work, which may
    // hold entries no candidate can (#20969).
    let candidate = crate::agent_task_promotion::committed_candidate(&cwd.display().to_string())?;
    // A non-Git workspace can never be materialized: refuse it at admission,
    // naming the workspace, before any transport round trip (#20440).
    if !matches!(candidate, AgentTaskPromotionCandidate::Git { .. }) {
        return Err(non_git_gate_candidate(&candidate, Some(cwd)));
    }
    let request = LabGateRequest {
        schema: LabGateRequestSchema::V2,
        preflight_only: true,
        toolchains: toolchains.to_vec(),
        runner_id: runner_id.to_string(),
        candidate_subpath: candidate_subpath(cwd, &candidate)?,
        candidate,
        index: 0,
        argv: vec![],
        label: String::new(),
        visibility: AgentTaskGateVisibility::Visible,
        reveal_policy: AgentTaskGateRevealPolicy::FullEvidence,
        environment: super::with_controller_extension_sources(environment, cwd),
        required_environment_features,
        package_artifacts: packages.to_vec(),
        declared_plan: None,
        timeout_seconds: timeout.as_secs().max(1),
        no_progress_timeout_seconds: timeout.as_secs().max(1),
    };
    // A Cook retrying admission reuses the readiness it already proved (#20123).
    if super::preflight_reuse::reuse(&request)? {
        return Ok(());
    }
    // Anything the transport returns before a receipt exists never judged
    // readiness: type it as the transport's non-execution, exactly as a gate
    // dispatch does, so Cook can tell it from a runner that is not ready.
    let receipt = execute_through_substrate_waits(cwd, &request, None)
        .map_err(|error| gate_execute_unavailable(error, "transport", None))?;
    request.verify_receipt(&receipt)?;
    if receipt
        .readiness
        .as_ref()
        .and_then(|value| value.get("status"))
        .and_then(serde_json::Value::as_str)
        != Some("ready")
        || receipt.report.status != AgentTaskGateStatus::Skipped
    {
        // The runner reports why it is not ready (a failed probe, a missing
        // package artifact) as a redacted diagnostic on the receipt. Carry it
        // so the operator sees the cause rather than only "not ready".
        let diagnostic = receipt
            .report
            .lab_receipt
            .as_ref()
            .and_then(|lab_receipt| lab_receipt.get("diagnostic"))
            .cloned();
        let cause = diagnostic
            .as_ref()
            .and_then(|diagnostic| diagnostic.get("message"))
            .and_then(serde_json::Value::as_str)
            .map(|message| format!(": {message}"))
            .unwrap_or_default();
        if let Some(diagnostic) = diagnostic
            .as_ref()
            .filter(|d| d["code"] == "gate_runtime_unavailable")
        {
            let details = &diagnostic["details"];
            return Err(super::gate_runtime::unavailable(
                details["gate"].as_str().unwrap_or_default(),
                details["executable"].as_str().unwrap_or_default(),
                runner_id,
            ));
        }
        return Err(Error::new(
            homeboy_core::ErrorCode::RunnerLabTransportFailure,
            format!("runner did not return a ready non-execution readiness receipt{cause}"),
            serde_json::json!({"gate_disposition":"unavailable", "stage":"readiness", "artifact_ref":receipt.artifact_ref, "diagnostic":diagnostic}),
        ));
    }
    super::preflight_reuse::record_pass(&request);
    Ok(())
}

/// Called by the admitted runner command while its verified execution context
/// still resolves against the runner-owned job store, before private HOME.
pub fn execute_admitted_with_resources(
    request: LabGateRequest,
    cwd: &Path,
    resources: Option<Vec<AgentTaskGateExtensionInput>>,
) -> Result<LabGateReceipt> {
    let context = homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::from_direct_daemon_child_environment(&request.runner_id)?
        .ok_or_else(|| Error::invalid_argument("gate.admission", "Lab gate requires a live authenticated runner reservation"))?;
    context.verify_integrity()?;
    // The admitted snapshot records the logical workspace path. After an
    // interrupted exchange, getcwd() reports the slot's physical source path.
    let job_id = uuid::Uuid::parse_str(context.runner_job_id())
        .map_err(|error| Error::internal_unexpected(error.to_string()))?;
    let store = homeboy_core::api_jobs::JobStore::open_without_reconciliation(
        homeboy_core::paths::observation_db()?,
    )?;
    let workspace = store
        .get(job_id)?
        .source_snapshot
        .and_then(|snapshot| {
            snapshot.workspace_snapshot_identity?;
            snapshot.remote_path.map(PathBuf::from)
        })
        .filter(|path| path.canonicalize().ok().as_deref() == Some(cwd));
    execute_with_context_and_resources(
        request,
        workspace.as_deref().unwrap_or(cwd),
        &context,
        resources,
        LAB_GATE_SETUP_LIMIT,
        workspace.is_some(),
    )
}

/// Exercise runner gate execution with an authenticated fixture context.
#[cfg(any(test, feature = "test-support"))]
pub fn execute_with_context(
    request: LabGateRequest,
    cwd: &Path,
    context: &homeboy_core::runner_job_execution_context::RunnerJobExecutionContext,
) -> Result<LabGateReceipt> {
    execute_with_context_and_resources(request, cwd, context, None, LAB_GATE_SETUP_LIMIT, false)
}

/// `PATH` for a Lab gate that does not declare one: the Homeboy runtime's
/// directory first, then the runner user's installed tools.
///
/// Installed tools (npm, node, composer, ...) are not credentials. Gate
/// isolation privatizes `HOME`/XDG config and cache, not tool discovery, so
/// the tool `PATH` resolves against the runner's real home (read here, before
/// the gate's `HOME` is isolated) and the runner process `PATH`. A minimal
/// system `PATH` made every Node/Composer gate exit 127 on the candidate and
/// the baseline alike (#15766).
fn lab_gate_path(runtime_id: &str) -> String {
    let runtime = Path::new(runtime_id);
    let runtime_parent = runtime.is_absolute().then(|| runtime.parent()).flatten();
    let home = homeboy_core::paths::home_root().ok();
    let existing_path = std::env::var_os("PATH");
    let tools = homeboy_engine_primitives::command_path::runner_tool_path(
        home.as_deref(),
        existing_path.as_deref(),
    )
    .map(|path| path.to_string_lossy().into_owned())
    .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".to_string());
    match runtime_parent {
        Some(parent) => format!("{}:{tools}", parent.display()),
        None => tools,
    }
}

/// Whether the gate declares `name` itself, as a variable or a preserve mapping.
fn gate_declares(environment: &AgentTaskGateEnvironmentPolicy, name: &str) -> bool {
    environment.variables.contains_key(name) || environment.preserve.contains_key(name)
}

/// Give the gate command the package-manager download caches its dependency
/// setup used. Those caches live on the runner and persist across workspaces,
/// so a verify program that runs its own `npm ci` / `composer install`
/// reinstalls warm instead of from the empty isolated HOME (#20633). A
/// mapping the gate declares itself wins.
fn carry_setup_download_caches(
    environment: &mut AgentTaskGateEnvironmentPolicy,
    setup: &[AgentTaskGateSetupEvidence],
) {
    use super::environment_setup::{
        COMPOSER_CACHE_ENV, NPM_CACHE_ENV, PRIVATE_COMPOSER_CACHE, PRIVATE_NPM_CACHE,
    };

    for (name, directory) in setup.iter().flat_map(|outcome| &outcome.download_cache) {
        // These mappings refer to hydration's private HOME. Let the gate
        // create its own links to the same download stores.
        if (name.eq_ignore_ascii_case(NPM_CACHE_ENV) && directory == PRIVATE_NPM_CACHE)
            || (name == COMPOSER_CACHE_ENV && directory == PRIVATE_COMPOSER_CACHE)
        {
            continue;
        }
        if !gate_declares(environment, name) {
            environment
                .variables
                .insert(name.clone(), directory.clone());
        }
    }
}

/// Separate ceilings for source materialization and runner dependency hydration.
pub const LAB_GATE_SETUP_LIMIT: Duration = Duration::from_secs(60 * 60);
pub const LAB_GATE_SETUP_NO_PROGRESS_LIMIT: Duration = Duration::from_secs(15 * 60);
pub const DEPENDENCY_SETUP_TIMEOUT: &str = "dependency_setup_timeout";

/// Runner job input: the install pairs from a verified shared checkout.
/// Distinct from the declaration projected into the gate command itself.
pub const LAB_GATE_REUSED_DEPENDENCY_ROOTS_ENV: &str = "HOMEBOY_LAB_GATE_REUSED_DEPENDENCY_ROOTS";

/// Enabled by the attempt owner only for a checkout eligible for reuse.
pub const LAB_GATE_CAPTURE_SETUP_PATHS_ENV: &str = "HOMEBOY_LAB_GATE_CAPTURE_SETUP_PATHS";
pub const LAB_GATE_SETUP_PATHS_SCRIPT: &str = include_str!("placement/ignored_setup_paths.py");

pub fn lab_gate_setup_paths_file(root: &str) -> String {
    format!(
        "{}/gate-setup-paths",
        homeboy_lab_contract::lab::handoff::runner_workspace_state_dir(root)
    )
}

fn capture_lab_gate_setup_paths(root: &Path, hydrated: bool) {
    let Some(root_str) = root.to_str() else {
        return;
    };
    let manifest = lab_gate_setup_paths_file(root_str);
    // Invalidate the empty manifest from a previous unhydrated gate first. A
    // capture failure must not change this gate's verdict or allow reuse.
    match fs::remove_file(&manifest) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(_) => return,
    }
    let _ = std::process::Command::new("python3")
        .current_dir(root)
        .args(["-I", "-c", LAB_GATE_SETUP_PATHS_SCRIPT])
        .arg("capture")
        .arg(if hydrated { "hydrated" } else { "empty" })
        .arg(manifest)
        .output();
}

fn is_dependency_setup_timeout(outcome: &AgentTaskGateSetupEvidence) -> bool {
    use homeboy_core::deps::DependencyHydrationTermination;
    matches!(
        outcome.termination,
        DependencyHydrationTermination::TimedOut | DependencyHydrationTermination::NoProgress
    )
}

fn setup_storage_exhausted(outcome: &AgentTaskGateSetupEvidence) -> bool {
    [&outcome.reason, &outcome.stdout, &outcome.stderr]
        .into_iter()
        .any(|text| homeboy_core::error::message_reports_storage_exhaustion(text))
}

fn lab_dependency_setup_error(outcome: &AgentTaskGateSetupEvidence) -> Error {
    if setup_storage_exhausted(outcome) {
        let mut error = Error::storage_exhausted("Lab dependency setup ran out of space", None);
        error.details["stage"] = serde_json::json!("dependency_setup");
        return error.with_retryable(true);
    }
    let mut error =
        crate::agent_task_promotion::gate_setup_outcome_failure("lab_gate_setup", outcome);
    error.details["stage"] = serde_json::json!("dependency_setup");
    if is_dependency_setup_timeout(outcome) {
        error.details["cause"]["classification"] = serde_json::json!(DEPENDENCY_SETUP_TIMEOUT);
        error.message = format!("{}; {}", error.message, outcome.reason);
    }
    error
}

fn execute_with_context_and_resources(
    request: LabGateRequest,
    cwd: &Path,
    context: &homeboy_core::runner_job_execution_context::RunnerJobExecutionContext,
    resources: Option<Vec<AgentTaskGateExtensionInput>>,
    setup_limit: Duration,
    materialized: bool,
) -> Result<LabGateReceipt> {
    context.verify_integrity()?;
    if context.is_local() || context.runner_id() != request.runner_id {
        return Err(Error::invalid_argument(
            "gate.admission",
            "Lab gate requires the selected authenticated runner owner",
        ));
    }
    let writes_before = telemetry::write_bytes();
    // `cwd` is the materialized repository root: the candidate is verified
    // there, and the gate runs from the candidate's subpath inside it.
    request.verify_materialized_candidate(cwd)?;
    let root = cwd;
    let cwd = request.gate_cwd(root)?;
    let cwd = cwd.as_path();
    let mut environment = request.environment.clone();
    let mut playwright_provenance = Vec::new();
    environment.lab_runner = None;
    // Runner credentials and its operator registry are not gate inputs. Lab
    // gates receive declared variables/preserve mappings even when the
    // historical local gate policy inherits the controller environment.
    environment.mode = AgentTaskGateEnvironmentMode::Replace;
    if !environment.variables.contains_key("PATH") && !environment.preserve.contains_key("PATH") {
        environment
            .variables
            .insert("PATH".to_string(), lab_gate_path(context.runtime_id()));
    }
    // Isolated HOME/XDG hides the runner's installed browsers, and Replace
    // mode drops its PLAYWRIGHT_BROWSERS_PATH. Like PATH above, map the
    // runner's existing browser cache when the gate declares none; an explicit
    // declaration wins and an absent cache maps nothing.
    if !gate_declares(&environment, "PLAYWRIGHT_BROWSERS_PATH") {
        let declared_playwright_cache =
            std::env::var_os("PLAYWRIGHT_BROWSERS_PATH").map(PathBuf::from);
        let host_home = homeboy_core::paths::home_root().ok();
        let mut values = BTreeMap::new();
        let mut report = AgentTaskGateEnvironment::default();
        preserve_playwright_cache_mapping(
            declared_playwright_cache.as_deref(),
            host_home.as_deref(),
            &mut values,
            &mut report,
        );
        environment.variables.extend(values);
        playwright_provenance.extend(report.preserved);
        // Resolved paths are variables, not preserve-source mappings.
    }
    // Replace mode also drops the runner's PLAYWRIGHT_HOST_PLATFORM_OVERRIDE,
    // which selects the browser build Playwright's postinstall downloads during
    // dependency hydration (#19953). Same rule: map the runner's value when the
    // gate declares none; an explicit declaration wins; absent maps nothing.
    const PLAYWRIGHT_HOST_PLATFORM: &str = "PLAYWRIGHT_HOST_PLATFORM_OVERRIDE";
    if !gate_declares(&environment, PLAYWRIGHT_HOST_PLATFORM) {
        if let Some(value) = std::env::var_os(PLAYWRIGHT_HOST_PLATFORM) {
            environment.variables.insert(
                PLAYWRIGHT_HOST_PLATFORM.to_string(),
                value.to_string_lossy().into_owned(),
            );
            playwright_provenance.push((
                PLAYWRIGHT_HOST_PLATFORM.to_string(),
                PLAYWRIGHT_HOST_PLATFORM.to_string(),
            ));
        }
    }
    if let Some(resources) = resources {
        if resources.len() != environment.extension_inputs.len()
            || resources.iter().zip(&environment.extension_inputs).any(
                |(materialized, declared)| {
                    materialized.id != declared.id
                        || materialized.identity.is_none()
                        || declared.identity.as_ref().is_some_and(|identity| {
                            materialized.identity.as_ref() != Some(identity)
                        })
                },
            )
        {
            return Err(Error::invalid_argument(
                "gate.resources",
                "materialized gate extensions differ from the declared closure",
            ));
        }
        environment.extension_inputs = resources;
    }
    // The existing subprocess projection is emitted only after authenticating
    // the accepted runner context. Nested Homeboy gates execute in place rather
    // than attempting admission through their deliberately private registry.
    environment.variables.insert(
        homeboy_runner_contract::RUNNER_HOSTED_EXEC_ENV.to_string(),
        "1".to_string(),
    );
    environment.variables.insert(homeboy_core::observation::LAB_OFFLOAD_METADATA_ENV.to_string(),
        serde_json::json!({"schema": "homeboy/lab-offload-subprocess/v1", "runner_id": context.runner_id(), "runner_job_execution_context": context.evidence_record()?}).to_string());
    validate_lab_gate_environment(&environment)?;
    // The gate supervisor starts its own clock at spawn, independent of
    // setup, materialization and pre-spawn waits.
    let budget = LabGateBudget::start(&request);
    let supervision = GateSupervision {
        timeout: budget.limit,
        no_progress_timeout: budget.no_progress_limit,
        heartbeat_interval: Duration::from_secs(5),
        on_spawn: Arc::new(|_, _| {
            emit_lab_gate_phase("gate.lab.command");
            Ok(())
        }),
        on_heartbeat: Arc::new(|_| Ok(())),
        placement_override: Arc::new(|| None),
        is_cancelled: Arc::new(|| false),
    };
    let run_dir = homeboy_core::engine::run_dir::RunDir::create()?;
    let invocation =
        homeboy_core::engine::invocation::InvocationGuard::acquire(&run_dir, &Default::default())?;
    invocation.bind_runner_job(context.runner_job_id())?;
    // Dependency setup runs here, in the exact workspace and environment the
    // gate is about to execute in, so a gate that needs installed dependencies
    // finds them (#16262). The controller never hydrates its own checkout for
    // Lab placement; this receipt carries the setup evidence instead.
    use homeboy_core::deps::{DependencyHydrationRoots, PREPARED_DEPENDENCY_ROOTS_ENV};
    let needs_hydration = !request.preflight_only && environment.hydrate_dependencies;
    let reused_roots = needs_hydration
        .then(|| DependencyHydrationRoots::from_environment(LAB_GATE_REUSED_DEPENDENCY_ROOTS_ENV))
        .flatten();
    let hydrated = needs_hydration && reused_roots.is_none();
    let (setup, download_cache_leases, materialization) = if hydrated {
        let (((setup, leases), error), timing) =
            homeboy_engine_primitives::phase_timing::capture_spans(|| {
                time_lab_gate_hydration(cwd, &environment, setup_limit, &request)
            });
        let materialization = Some(serde_json::json!({"phase_spans": timing}));
        if let Some(error) = error {
            // Failed setup is non-execution evidence, not candidate blame (#16262).
            run_dir.finish(false);
            return failed_lab_gate_setup_receipt(&request, context, setup, error, materialization);
        }
        (setup, leases, materialization)
    } else {
        (Vec::new(), Vec::new(), None)
    };
    let setup_paths = match &request.candidate {
        AgentTaskPromotionCandidate::Git { fingerprint } if !setup.is_empty() => {
            crate::agent_task_dependency_paths::DependencyPaths::capture(
                root,
                fingerprint.tree.clone(),
            )?
        }
        _ => None,
    };
    if reused_roots.is_none() && std::env::var_os(LAB_GATE_CAPTURE_SETUP_PATHS_ENV).is_some() {
        capture_lab_gate_setup_paths(root, hydrated);
    }
    carry_setup_download_caches(&mut environment, &setup);
    environment.variables.remove(PREPARED_DEPENDENCY_ROOTS_ENV);
    environment.preserve.remove(PREPARED_DEPENDENCY_ROOTS_ENV);
    if needs_hydration {
        let roots = reused_roots.unwrap_or_else(|| setup.iter().collect());
        environment.variables.insert(
            PREPARED_DEPENDENCY_ROOTS_ENV.to_string(),
            serde_json::to_string(&roots)?,
        );
    }
    let setup_elapsed = budget.elapsed();
    let result = if request.preflight_only {
        preflight_gate_toolchains_local(
            cwd,
            &environment,
            &request.toolchains,
            &request.package_artifacts,
            Some(&invocation.context().tmp_dir),
            supervision.timeout,
            true,
        )
        .map(|()| {
            AgentTaskGateReport::skipped(
                format!("gate-{}", request.index),
                vec![],
                request.visibility,
                request.reveal_policy,
                "readiness-only",
            )
        })
    } else {
        let started = Instant::now();
        // The runner admitted this gate; it gets a CPU share as a local gate
        // gets its slot's, so its tools do not size to the whole host (#21172).
        let share = homeboy_core::lab_capacity::cpu_share::CpuShare::acquire();
        run_gate_argv_local(
            cwd,
            request.index,
            request.argv.clone(),
            &request.label,
            request.visibility,
            request.reveal_policy,
            GateExecution {
                materialized_workspace: materialized.then_some(root),
                runtime_tmpdir: Some(&invocation.context().tmp_dir),
                timeout: Some(budget.limit),
                supervision: Some(&supervision),
                baseline_timeout_diagnostic: false,
                cpus: share.as_ref().map(|share| share.cpus()),
                queued: setup_elapsed,
            },
            &environment,
            &request.package_artifacts,
            request.declared_plan.as_ref(),
        )
        .map(|mut report| {
            if !report
                .verdict
                .as_ref()
                .is_some_and(|verdict| verdict.reused)
            {
                report.environment.write_bytes = telemetry::writes_since(writes_before);
            }
            budget.name_limit(&mut report, started.elapsed(), setup_elapsed);
            report
        })
    };
    // The setup mappings are live inputs until the gate command is reaped.
    drop(download_cache_leases);
    let result = result.and_then(|report| {
        if report.storage_unavailable() {
            return Err(Error::storage_exhausted("Lab gate ran out of space", None));
        }
        Ok(report)
    });
    run_dir.finish(
        matches!(&result, Ok(report) if report.status == AgentTaskGateStatus::Succeeded
        || (request.preflight_only && report.status == AgentTaskGateStatus::Skipped)),
    );
    let (mut report, readiness) = match result {
        Ok(report) => (report, request.preflight_only.then(|| serde_json::json!({"schema":"homeboy/lab-gate-readiness/v1", "status":"ready", "executed_gate":false, "toolchains":request.toolchains}))),
        Err(error) => {
            // Supervision can fail without a candidate verdict. Preserve the
            // cause, but give Cook the same retry contract as transport errors.
            let setup = runner_gate_execution_error(error.clone());
            let mut report = non_execution_report(&request, &setup);
            report.lab_receipt.as_mut().expect("non-execution receipt")["diagnostic"] = homeboy_core::redaction::redact_json(&serde_json::json!({"code":error.code.as_str(), "message":error.message, "details":error.details}));
            (report, Some(serde_json::json!({"schema":"homeboy/lab-gate-readiness/v1", "status":"unavailable", "executed_gate":false})))
        }
    };
    if let Some(plan) = &request.declared_plan {
        report.invocation = Some(AgentTaskGateInvocation::DeclaredTest { plan: plan.clone() });
    }
    report.environment.lab_runner = Some(request.runner_id.clone());
    report.setup = setup.clone();
    report.environment.preserved.extend(playwright_provenance);
    // The gate already ran: any change left after generated-path restoration
    // fails it with its evidence intact. Without an executed gate the mismatch
    // stays fatal.
    if let Some(mismatch) = request.materialized_candidate_mismatch(root, setup_paths.as_ref())? {
        let Some(mut mutation) = mismatch.mutation.filter(|_| readiness.is_none()) else {
            return Err(mismatch.error);
        };
        // A changed HEAD must still fail, even if its tree differs only in generated output.
        let restored = if mutation.path_comparison_error.is_none()
            && mismatch.error.details["expected_head"] == mismatch.error.details["actual_head"]
        {
            crate::agent_task_generated_paths::restore_gate_generated_paths(
                root,
                &mutation.expected_tree,
                &mutation.actual_tree,
            )?
        } else {
            Vec::new()
        };
        let changed = if restored.is_empty() {
            true
        } else if let Some(remaining) =
            request.materialized_candidate_mismatch(root, setup_paths.as_ref())?
        {
            mutation = remaining.mutation.ok_or(remaining.error)?;
            true
        } else {
            mutation.differing_paths.clear();
            false
        };
        mutation.generated_paths_restored = restored;
        if changed {
            fail_for_workspace_mutation(&mut report, &request.label, mutation);
        } else {
            report.workspace_mutation = Some(mutation);
            rebuild_terminal_step(&mut report);
        }
    }
    Ok(LabGateReceipt {
        readiness,
        materialization,
        artifact_ref: None,
        schema: LAB_GATE_RECEIPT_SCHEMA.to_string(),
        request_sha256: request.identity()?,
        candidate: request.candidate,
        execution_context: context.evidence_record()?,
        report,
        setup,
    })
}

/// The gate command's limits, with pre-spawn timing for diagnostics only.
struct LabGateBudget {
    started: Instant,
    limit: Duration,
    no_progress_limit: Duration,
}

impl LabGateBudget {
    fn start(request: &LabGateRequest) -> Self {
        Self {
            started: Instant::now(),
            limit: Duration::from_secs(request.timeout_seconds.max(1)),
            // Zero disables the no-progress deadline; the gate limit still holds.
            no_progress_limit: Duration::from_secs(request.no_progress_timeout_seconds),
        }
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// One line naming the effective Lab limits on a supervisor-stopped gate.
    fn limit_note(
        &self,
        termination: AgentTaskGateTermination,
        limit: u64,
        gate_elapsed: Duration,
        setup_elapsed: Duration,
    ) -> Option<String> {
        let setup = setup_elapsed.as_secs();
        let elapsed = gate_elapsed.as_secs();
        match termination {
            AgentTaskGateTermination::TimedOut => Some(format!(
                "gate timed out after {elapsed}s (Lab gate limit {limit}s from spawn; {setup}s of dependency setup before spawn not charged)"
            )),
            AgentTaskGateTermination::NoProgress => Some(format!(
                "gate stopped after {elapsed}s without progress (no-progress limit {}s, Lab gate limit {limit}s)",
                self.no_progress_limit.as_secs()
            )),
            _ => None,
        }
    }

    fn name_limit(
        &self,
        report: &mut AgentTaskGateReport,
        gate_elapsed: Duration,
        setup_elapsed: Duration,
    ) {
        let limit = report
            .timeout
            .as_ref()
            .map_or(self.limit.as_secs(), |timeout| timeout.limit_seconds);
        let Some(note) = self.limit_note(report.termination, limit, gate_elapsed, setup_elapsed)
        else {
            return;
        };
        report.stderr = if report.stderr.is_empty() {
            note.clone()
        } else {
            format!("{}\n{note}", report.stderr)
        };
        if let Some(evidence) = report.failure_evidence.as_mut() {
            evidence.summary = format!("{}; {note}", evidence.summary);
        }
    }
}

/// Hydrate the provider-declared dependency roots of the materialized Lab gate
/// workspace, under the runner-resolved gate environment. This is the same
/// primitive the local promotion path uses; the Lab runner merely executes it
/// on the workspace the gate will actually run in (#16262).
fn emit_lab_gate_phase(phase: &str) {
    println!(
        "HOMEBOY_RUNNER_PROGRESS {}",
        serde_json::json!({"schema": "homeboy/runner-progress/v1", "phase": phase})
    );
}

pub use super::dependency_setup::LabGateDependencyPlans;

/// Describe the dependency installs selected by the same root walk as a Lab gate.
pub fn lab_gate_dependency_plan(
    cwd: &Path,
    request: &LabGateRequest,
    cache: &mut LabGateDependencyPlans,
) -> Result<Vec<homeboy_core::deps::DependencyInstallPlanStep>> {
    let commands = lab_gate_hydration_commands(cwd, request);
    super::dependency_setup::gate_dependency_install_plan(
        cwd,
        &request.environment,
        &[commands],
        cache,
    )
}

fn lab_gate_hydration_commands(cwd: &Path, request: &LabGateRequest) -> String {
    super::gate_secret_env::changed_component_hydration_commands(cwd, &request.argv)
        .unwrap_or_else(|| request.argv.join(" "))
}

fn time_lab_gate_hydration(
    cwd: &Path,
    environment: &AgentTaskGateEnvironmentPolicy,
    timeout: Duration,
    request: &LabGateRequest,
) -> (super::dependency_setup::LeasedGateSetup, Option<Error>) {
    const PHASE: &str = "gate.lab.materialize.dependency_hydration";
    emit_lab_gate_phase(PHASE);
    let phase = homeboy_engine_primitives::phase_timing::PhaseTimer::current().into_guard(PHASE);
    let writes_before = telemetry::write_bytes();
    let setup = hydrate_lab_gate_workspace(cwd, environment, timeout, request);
    let mut phase = match telemetry::writes_since(writes_before) {
        Some(bytes) => phase.with_attribute("proc_write_bytes", bytes),
        None => phase,
    };
    let (setup, error) = match setup {
        Ok((setup, leases)) => {
            let error = setup
                .iter()
                .find(|outcome| {
                    outcome.status == homeboy_core::deps::DependencyHydrationStatus::Failed
                })
                .map(lab_dependency_setup_error);
            ((setup, leases), error)
        }
        Err(error) => ((Vec::new(), Vec::new()), Some(error)),
    };
    phase.complete(error.is_some());
    (setup, error)
}

fn hydrate_lab_gate_workspace(
    cwd: &Path,
    environment: &AgentTaskGateEnvironmentPolicy,
    timeout: Duration,
    request: &LabGateRequest,
) -> Result<super::dependency_setup::LeasedGateSetup> {
    let started = Instant::now();
    let hydration = GateHydrationEnvironment::prepare(environment)?;
    let policy = homeboy_core::deps::DependencyHydrationPolicy {
        timeout,
        deadline: Some(started + timeout),
        no_progress_timeout: LAB_GATE_SETUP_NO_PROGRESS_LIMIT,
        environment: hydration.environment(),
        ..Default::default()
    };
    let workspace = "lab_gate_workspace";
    let hydration_commands = lab_gate_hydration_commands(cwd, request);
    let setup = hydrate_gate_dependencies(
        cwd,
        environment.hydrate_dependencies,
        workspace,
        &policy,
        environment,
        &[hydration_commands],
    )
    .map(|(mut outcomes, leases)| {
        use homeboy_core::deps::{DependencyHydrationStatus, DependencyHydrationTermination};
        if started.elapsed() >= timeout
            && !outcomes
                .iter()
                .any(|outcome| outcome.status == DependencyHydrationStatus::Failed)
        {
            outcomes.push(homeboy_core::deps::deadline_hydration_outcome(
                &policy, workspace, ".",
            ));
        }
        for outcome in &mut outcomes {
            match outcome.termination {
                DependencyHydrationTermination::TimedOut => {
                    outcome.reason = format!(
                        "Lab dependency setup exceeded its {}s budget ({}s elapsed)",
                        timeout.as_secs(),
                        started.elapsed().as_secs(),
                    )
                }
                DependencyHydrationTermination::NoProgress => {
                    outcome.reason = format!(
                        "Lab dependency setup made no progress for {}s",
                        policy.no_progress_timeout.as_secs(),
                    )
                }
                _ => {}
            }
        }
        (outcomes, leases)
    });
    hydration.finish(setup.as_ref().is_ok_and(|(setup, _)| {
        setup
            .iter()
            .all(|outcome| outcome.status != homeboy_core::deps::DependencyHydrationStatus::Failed)
    }));
    setup
}

/// Terminal receipt for a gate whose runner-side dependency setup failed
/// before the gate command could run. The gate never executes, so the receipt
/// stays non-execution evidence (never candidate blame); the controller maps
/// the recorded outcome to a promotion gate-setup failure (#16262).
fn failed_lab_gate_setup_receipt(
    request: &LabGateRequest,
    context: &homeboy_core::runner_job_execution_context::RunnerJobExecutionContext,
    setup: Vec<AgentTaskGateSetupEvidence>,
    mut setup_error: Error,
    materialization: Option<serde_json::Value>,
) -> Result<LabGateReceipt> {
    setup_error.details["gate_disposition"] = serde_json::json!("unavailable");
    setup_error.details["stage"] = serde_json::json!("dependency_setup");
    if setup_error.is_storage_exhausted() {
        setup_error.retryable = Some(true);
    }
    let mut report = non_execution_report(request, &setup_error);
    report.environment.lab_runner = Some(request.runner_id.clone());
    report.setup = setup.clone();
    Ok(LabGateReceipt {
        readiness: Some(
            serde_json::json!({"schema":"homeboy/lab-gate-readiness/v1", "status":"unavailable", "executed_gate":false}),
        ),
        materialization,
        artifact_ref: None,
        schema: LAB_GATE_RECEIPT_SCHEMA.to_string(),
        request_sha256: request.identity()?,
        candidate: request.candidate.clone(),
        execution_context: context.evidence_record()?,
        report,
        setup,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A non-executed gate is blocked and exposes its cause without leaking secrets.
    #[test]
    fn every_non_execution_is_unavailable_with_its_typed_cause() {
        for (disposition, private) in [(None, false), (Some("cancelled"), true)] {
            let mut details = serde_json::json!({"stage":"terminal_projection",
                "job_id":"job-7", "artifact_ref":"homeboy://run/r/artifact/a",
                "stdout_bytes":9000000, "password":"do-not-publish"});
            if let Some(disposition) = disposition {
                details["gate_disposition"] = serde_json::json!(disposition);
            }
            let mut error = Error::new(
                homeboy_core::ErrorCode::RunnerLabTransportFailure,
                "runner gate did not return terminal artifact evidence",
                details,
            );
            error.retryable = Some(true);
            let (visibility, reveal_policy) = if private {
                (
                    AgentTaskGateVisibility::Private,
                    AgentTaskGateRevealPolicy::SummaryOnly,
                )
            } else {
                (
                    AgentTaskGateVisibility::Visible,
                    AgentTaskGateRevealPolicy::FullEvidence,
                )
            };
            let report = gate_non_execution_report(
                2,
                vec!["sh".into(), "-c".into(), "secret-check".into()],
                visibility,
                reveal_policy,
                &error,
            );

            assert_eq!(report.status, AgentTaskGateStatus::Unavailable);
            assert_eq!(report.exit_code, 0, "a gate that never ran has no exit");
            assert!(report.failure_evidence.is_none());
            assert_eq!(report.step.status, PlanStepStatus::Skipped);
            assert_eq!(
                report.termination == AgentTaskGateTermination::Cancelled,
                disposition == Some("cancelled")
            );
            let result = HomeboyGateResult::from(report.clone());
            assert_eq!(result.status, HomeboyGateStatus::Blocked);
            assert!(!result.summary.contains("passed"), "{}", result.summary);
            assert!(result.summary.contains(
                "Lab gate did not execute: [runner.lab_transport_failure] stage terminal_projection, job job-7; retryable; diagnostic homeboy://run/r/artifact/a"
            ), "{}", result.summary);
            assert!(result.summary.contains("homeboy agent-task recover"));
            assert!(
                !result.summary.contains("secret-check"),
                "the summary names the cause, never the gate command or output"
            );
            assert!(report.stderr.contains(&error.message));
            assert!(report.stderr.contains(error.code.as_str()));
            let receipt = report.lab_receipt.unwrap();
            assert_eq!(receipt["retryable"], true);
            assert_eq!(receipt["executed"], false);
            assert_eq!(receipt["diagnostic"]["details"]["stdout_bytes"], 9000000);
            assert!(!receipt.to_string().contains("do-not-publish"));
        }
    }

    #[test]
    fn supervision_cleanup_failure_is_retryable_non_execution() {
        let error = Error::internal_io(
            "execution owner cleanup did not complete".to_string(),
            Some("supervise deterministic gate homeboy review test homeboy".to_string()),
        );
        let error = runner_gate_execution_error(error);
        let report = gate_non_execution_report(
            1,
            vec![
                "homeboy".into(),
                "review".into(),
                "test".into(),
                "homeboy".into(),
            ],
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            &error,
        );

        assert_eq!(report.status, AgentTaskGateStatus::Unavailable);
        assert_eq!(report.step.status, PlanStepStatus::Skipped);
        assert!(report.failure_evidence.is_none());
        let receipt = report.lab_receipt.as_ref().unwrap();
        assert_eq!(receipt["retryable"], true);
        assert_eq!(receipt["disposition"], "unavailable");
        assert_eq!(receipt["executed"], false);
        assert_eq!(receipt["stage"], "gate_execute");
        assert_eq!(
            receipt["diagnostic"]["details"]["context"],
            error.details["context"]
        );
    }

    #[test]
    fn canonical_closure_comparison_checks_terminal_shared_evidence_and_destinations() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir_all(source.join("fixture")).unwrap();
        fs::create_dir_all(source.join("shared")).unwrap();
        fs::write(source.join("fixture/fixture.json"), "{}").unwrap();
        fs::write(source.join("shared/declared.txt"), "declared").unwrap();
        fs::write(
            source.join("homeboy-extension-root.json"),
            r#"{"shared_assets":["shared"]}"#,
        )
        .unwrap();
        let expected = seal_extension_resources_with_features(
            &root.path().join("sealed"),
            &[AgentTaskGateExtensionInput {
                id: "fixture".to_string(),
                source: source.join("fixture").display().to_string(),
                identity: None,
                sealed_manifest: None,
            }],
        )
        .unwrap()
        .provenance;
        assert_eq!(expected[0].shared_assets.len(), 1);
        let mut transported = expected.clone();
        transported[0].source = "/runner/package/fixture".to_string();
        transported[0].shared_assets[0].source = "/runner/package/shared".to_string();
        verify_extension_resource_closure(&expected, &transported).unwrap();
        let mut altered = transported.clone();
        altered[0].shared_assets[0].identity = "altered-terminal-shared-tree".to_string();
        assert_eq!(
            altered[0].identity, expected[0].identity,
            "test keeps the extension-level claim unchanged"
        );
        assert!(verify_extension_resource_closure(&expected, &altered).is_err());
        altered = transported.clone();
        altered[0].shared_assets.clear();
        assert!(verify_extension_resource_closure(&expected, &altered).is_err());
        altered = transported.clone();
        altered[0].shared_assets[0].destination = ".config/homeboy/undeclared".to_string();
        assert!(verify_extension_resource_closure(&expected, &altered).is_err());
        altered = transported.clone();
        altered.push(transported[0].clone());
        assert!(verify_extension_resource_closure(&expected, &altered).is_err());
        fs::write(source.join("shared/declared.txt"), "changed on controller").unwrap();
        let changed = seal_extension_resources_with_features(
            &root.path().join("revalidated"),
            &[AgentTaskGateExtensionInput {
                id: "fixture".to_string(),
                source: source.join("fixture").display().to_string(),
                identity: None,
                sealed_manifest: None,
            }],
        )
        .unwrap()
        .provenance;
        assert_eq!(
            fs::read(source.join("fixture/fixture.json")).unwrap(),
            b"{}"
        );
        assert_ne!(
            expected[0].shared_assets[0].identity,
            changed[0].shared_assets[0].identity
        );
        assert!(verify_extension_resource_closure(&expected, &changed).is_err());
    }

    fn repository(root: &Path) {
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.name", "Fixture"],
            vec!["config", "user.email", "fixture@example.invalid"],
        ] {
            homeboy_test_support::git::run(root, &args);
        }
        fs::write(root.join("candidate.txt"), "candidate\n").unwrap();
        homeboy_test_support::git::run(root, &["add", "."]);
        homeboy_test_support::git::run(root, &["commit", "-qm", "candidate"]);
    }

    #[test]
    fn auto_cook_gate_routes_under_controller_pressure_and_records_reason() {
        struct ReadyRunner;
        impl LabGateTransport for ReadyRunner {
            fn ready_auto_runner(&self, _: &[String]) -> Option<ReadyLabGateRunner> {
                Some(ReadyLabGateRunner {
                    runner_id: "pressure-test-lab".into(),
                    free_slots: 31,
                })
            }

            fn execute(
                &self,
                cwd: &Path,
                request: &LabGateRequest,
                _: Option<&GateSupervision>,
            ) -> Result<LabGateReceipt> {
                assert_eq!(request.runner_id, "pressure-test-lab");
                execute_with_context(request.clone(), cwd, &runner_context(&request.runner_id))
            }
        }

        homeboy_core::test_support::with_isolated_home(|_| {
            let previous = active_transport();
            register_lab_gate_transport(Arc::new(ReadyRunner));
            let temp = tempfile::tempdir().unwrap();
            repository(temp.path());
            let policy = AgentTaskGateEnvironmentPolicy {
                auto_offload: true,
                isolate_home: true,
                isolate_xdg: true,
                hydrate_dependencies: false,
                ..Default::default()
            };
            let run = |load, eta_seconds, auto_offload| {
                super::super::admission::TEST_QUEUE_OBSERVATION.set(Some(
                    homeboy_core::local_gate_admission::LocalGateQueueObservation {
                        load: Some(load),
                        max_load: 18.0,
                        eta_seconds,
                        top_cpu_jobs: Vec::new(),
                    },
                ));
                let result = super::super::execution::run_gate_argv(
                    temp.path(),
                    1,
                    legacy_gate_argv("true"),
                    "true",
                    AgentTaskGateVisibility::Visible,
                    AgentTaskGateRevealPolicy::FullEvidence,
                    GateExecution {
                        materialized_workspace: None,
                        runtime_tmpdir: None,
                        timeout: Some(Duration::from_secs(30)),
                        supervision: None,
                        baseline_timeout_diagnostic: false,
                        queued: Duration::ZERO,
                        cpus: None,
                    },
                    &AgentTaskGateEnvironmentPolicy {
                        auto_offload,
                        ..policy.clone()
                    },
                    &[],
                    None,
                );
                super::super::admission::TEST_QUEUE_OBSERVATION.set(None);
                result.unwrap()
            };
            for (load, eta, auto, reason) in [
                (
                    31.66,
                    None,
                    true,
                    Some("auto: controller CPU demand 31.7 ≥ 18, lab free 31 → lab"),
                ),
                (
                    1.0,
                    Some(301),
                    true,
                    Some("auto: local queue ETA 301s > 300s, lab free 31 → lab"),
                ),
                (1.0, Some(300), true, None),
                (31.66, None, false, None),
            ] {
                let report = run(load, eta, auto);
                assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
                assert_eq!(
                    report.environment.lab_runner.as_deref(),
                    reason.map(|_| "pressure-test-lab")
                );
                assert_eq!(report.environment.placement_reason.as_deref(), reason);
            }
            register_lab_gate_transport(previous);
        });
    }

    /// #20319: a parallel batch of gates materializes and bundles its pinned
    /// candidates one at a time per controller, never simultaneously.
    #[test]
    fn parallel_gate_candidate_checkouts_serialize_bundling() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            repository(root);
            let request = request(root);
            let active = AtomicUsize::new(0);
            let peak = AtomicUsize::new(0);
            let start = std::sync::Barrier::new(3);
            std::thread::scope(|scope| {
                let workers: Vec<_> = (0..3)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            let checkout = request.pinned_candidate_checkout(root).unwrap();
                            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(now, Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(100));
                            active.fetch_sub(1, Ordering::SeqCst);
                            drop(checkout);
                        })
                    })
                    .collect();
                for worker in workers {
                    worker.join().unwrap();
                }
            });
            assert_eq!(peak.load(Ordering::SeqCst), 1);
        });
    }

    fn request(root: &Path) -> LabGateRequest {
        LabGateRequest {
            schema: LabGateRequestSchema::V2,
            preflight_only: false,
            toolchains: vec![],
            runner_id: "lab".to_string(),
            candidate: candidate_fingerprint(&root.display().to_string()).unwrap(),
            index: 1,
            argv: vec![
                "sh".to_string(),
                "-c".to_string(),
                "test -f candidate.txt && test ! -e \"$HOME/operator-marker\" && test -z \"${UNDECLARED_OPERATOR_CREDENTIAL:-}\" && printf executed"
                    .to_string(),
            ],
            label: "candidate gate".to_string(),
            visibility: AgentTaskGateVisibility::Visible,
            reveal_policy: AgentTaskGateRevealPolicy::FullEvidence,
            environment: AgentTaskGateEnvironmentPolicy {
                hydrate_rust_cache: false,
                mode: AgentTaskGateEnvironmentMode::Inherit,
                ..Default::default()
            },
            required_environment_features: vec![],
            package_artifacts: vec![],
            declared_plan: None,
            timeout_seconds: 30,
            no_progress_timeout_seconds: 30,
            candidate_subpath: None,
        }
    }

    #[test]
    #[cfg(unix)]
    fn gate_runtime_lab_readiness_uses_declared_sandbox_path() {
        use std::os::unix::fs::PermissionsExt;
        homeboy_core::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().unwrap();
            repository(root.path());
            let bin = tempfile::tempdir().unwrap();
            let mut request = request(root.path());
            request.preflight_only = true;
            request.toolchains = vec![AgentTaskGateToolchainRequirement {
                resolve_only: true,
                command: "php".into(),
                probe_arguments: vec!["php -v".into()],
            }];
            request
                .environment
                .variables
                .insert("PATH".into(), bin.path().display().to_string());
            let context = homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(Some("controller-run"), "lab", "job", "homeboy", "reservation").unwrap();
            let receipt = execute_with_context(request.clone(), root.path(), &context).unwrap();
            let diagnostic = &receipt.report.lab_receipt.as_ref().unwrap()["diagnostic"];
            assert_eq!(diagnostic["code"], "gate_runtime_unavailable");
            assert_eq!(diagnostic["details"]["gate"], "php -v");
            assert_eq!(diagnostic["details"]["executable"], "php");
            let php = bin.path().join("php");
            // A readiness probe must never execute this program.
            let marker = bin.path().join("executed");
            fs::write(
                &php,
                format!("#!/bin/sh\ntouch '{}'\nexit 99\n", marker.display()),
            )
            .unwrap();
            fs::set_permissions(&php, fs::Permissions::from_mode(0o755)).unwrap();
            let receipt = execute_with_context(request, root.path(), &context).unwrap();
            assert_eq!(receipt.readiness.unwrap()["status"], "ready");
            assert!(!marker.exists(), "typed readiness executed the command");
        });
    }

    #[test]
    #[cfg(unix)]
    fn lab_preflight_dispatches_one_handoff_for_all_probes() {
        struct CapturePreflight {
            previous: Arc<dyn LabGateTransport>,
            calls: Arc<std::sync::Mutex<Vec<Vec<AgentTaskGateToolchainRequirement>>>>,
        }
        impl LabGateTransport for CapturePreflight {
            fn declared_runner(&self, command: &str) -> Result<Option<String>> {
                self.previous.declared_runner(command)
            }
            fn execute(
                &self,
                cwd: &Path,
                request: &LabGateRequest,
                supervision: Option<&GateSupervision>,
            ) -> Result<LabGateReceipt> {
                if request.runner_id != "combined-preflight-runner" {
                    return self.previous.execute(cwd, request, supervision);
                }
                assert!(request.preflight_only);
                self.calls.lock().unwrap().push(request.toolchains.clone());
                execute_with_context(request.clone(), cwd, &runner_context(&request.runner_id))
            }
        }
        homeboy_core::test_support::with_isolated_home(|_| {
            let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
            register_lab_gate_transport(Arc::new(CapturePreflight {
                previous: active_transport(),
                calls: calls.clone(),
            }));
            let root = tempfile::tempdir().unwrap();
            repository(root.path());
            let bin = tempfile::tempdir().unwrap();
            for command in ["homeboy", "php"] {
                homeboy_test_support::write_executable(
                    bin.path().join(command),
                    "#!/bin/sh\nexit 0\n",
                    0o755,
                )
                .unwrap();
            }
            let gates = VerifyGateOptions {
                verify: vec!["homeboy review test fixture".to_string()],
                gate_toolchains: vec![AgentTaskGateToolchainRequirement {
                    command: "php".to_string(),
                    resolve_only: false,
                    probe_arguments: vec!["-v".to_string()],
                }],
                gate_environment: AgentTaskGateEnvironmentPolicy {
                    lab_runner: Some("combined-preflight-runner".to_string()),
                    variables: [("PATH".to_string(), bin.path().display().to_string())].into(),
                    hydrate_rust_cache: false,
                    ..Default::default()
                },
                ..Default::default()
            };
            {
                // An admission retry in the same Cook reuses the combined pass.
                let _cook = super::super::preflight_reuse::enter_cook_scope("combined-cook", None);
                for _ in 0..2 {
                    gates
                        .preflight(root.path())
                        .expect("combined readiness receipt");
                }
            }
            let calls = calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            let probes = &calls[0];
            assert_eq!(probes.len(), 3);
            assert!(probes[0].resolve_only);
            assert_eq!(probes[1].command, "php");
            assert!(probes[2]
                .probe_arguments
                .iter()
                .any(|arg| arg == "--preflight-only"));
        });
    }

    #[test]
    fn pressure_refused_preflight_waits_then_reports_ready() {
        struct PressureOnce {
            previous: Arc<dyn LabGateTransport>,
            refused: std::sync::atomic::AtomicBool,
        }
        impl LabGateTransport for PressureOnce {
            fn declared_runner(&self, command: &str) -> Result<Option<String>> {
                self.previous.declared_runner(command)
            }
            fn execute(
                &self,
                cwd: &Path,
                request: &LabGateRequest,
                supervision: Option<&GateSupervision>,
            ) -> Result<LabGateReceipt> {
                if request.runner_id != "pressured-runner" {
                    return self.previous.execute(cwd, request, supervision);
                }
                if !self.refused.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    return Err(lab_gate_admission_error(
                        &request.runner_id,
                        "pressure",
                        "fresh",
                        None,
                    ));
                }
                execute_with_context(request.clone(), cwd, &runner_context("pressured-runner"))
            }
        }
        homeboy_core::test_support::with_isolated_home(|_| {
            let previous = active_transport();
            register_lab_gate_transport(Arc::new(PressureOnce {
                previous,
                refused: std::sync::atomic::AtomicBool::new(false),
            }));
            let root = tempfile::tempdir().unwrap();
            repository(root.path());
            let environment = request(root.path()).environment;

            preflight(
                root.path(),
                "pressured-runner",
                &environment,
                &[],
                &[],
                Duration::from_secs(30),
            )
            .unwrap();
        });
    }

    #[cfg(unix)]
    #[test]
    fn cook_admission_negotiates_relative_symlinks_before_readiness() {
        struct FeatureRunner {
            previous: Arc<dyn LabGateTransport>,
            ready_jobs: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl LabGateTransport for FeatureRunner {
            fn gate_runner_capabilities(&self, runner_id: &str) -> Result<GateRunnerCapabilities> {
                let optional = match runner_id {
                    "legacy-gate-runner" => Vec::new(),
                    "relative-symlink-runner" => {
                        homeboy_lab_contract::runner_optional_capabilities()
                    }
                    _ => return self.previous.gate_runner_capabilities(runner_id),
                };
                Ok(GateRunnerCapabilities {
                    version: Some("0.519.6".to_string()),
                    optional,
                })
            }

            fn execute(
                &self,
                cwd: &Path,
                request: &LabGateRequest,
                supervision: Option<&GateSupervision>,
            ) -> Result<LabGateReceipt> {
                if !matches!(
                    request.runner_id.as_str(),
                    "legacy-gate-runner" | "relative-symlink-runner"
                ) {
                    return self.previous.execute(cwd, request, supervision);
                }
                self.ready_jobs
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                execute_with_context(request.clone(), cwd, &runner_context(&request.runner_id))
            }
        }
        homeboy_core::test_support::with_isolated_home(|_| {
            let ready_jobs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            register_lab_gate_transport(Arc::new(FeatureRunner {
                previous: active_transport(),
                ready_jobs: ready_jobs.clone(),
            }));
            let checkout = tempfile::tempdir().unwrap();
            repository(checkout.path());
            let source = tempfile::tempdir().unwrap();
            fs::write(source.path().join("target"), "extension content").unwrap();
            std::os::unix::fs::symlink("target", source.path().join("link")).unwrap();
            let mut gates = VerifyGateOptions {
                gate_environment: AgentTaskGateEnvironmentPolicy {
                    isolate_home: true,
                    hydrate_dependencies: false,
                    hydrate_rust_cache: false,
                    lab_runner: Some("legacy-gate-runner".into()),
                    extension_inputs: vec![AgentTaskGateExtensionInput {
                        id: "fixture".into(),
                        source: source.path().display().to_string(),
                        identity: None,
                        sealed_manifest: None,
                    }],
                    ..Default::default()
                },
                ..Default::default()
            };
            for error in [
                gates
                    .preflight(checkout.path())
                    .expect_err("admission must refuse before readiness"),
                gates
                    .preflight_gate_environment_features()
                    .expect_err("preview must refuse the runner"),
            ] {
                assert_eq!(error.retryable, Some(true));
                assert!(
                    !is_lab_gate_transport_failure(&error),
                    "Cook must not defer the refusal"
                );
                assert!(error.message.contains("legacy-gate-runner (0.519.6)"));
                assert!(error.message.contains("extension_inputs.relative_symlinks"));
                assert!(error
                    .message
                    .contains("homeboy upgrade --runner-only --upgrade-runner legacy-gate-runner"));
            }
            use std::sync::atomic::Ordering::SeqCst;
            assert_eq!(ready_jobs.load(SeqCst), 0);
            gates.gate_environment.lab_runner = Some("relative-symlink-runner".into());
            gates.preflight_gate_environment_features().unwrap();
            assert_eq!(
                ready_jobs.load(SeqCst),
                0,
                "preview never submits readiness jobs"
            );
            gates.preflight(checkout.path()).unwrap();
            assert_eq!(ready_jobs.load(SeqCst), 1);
        });
    }

    #[test]
    fn declared_base_cook_ignores_untracked_entries_in_the_primary_checkout() {
        // #20969: the readiness preflight fingerprinted the operator's checkout,
        // so its nested worktrees refused every Cook of that repository.
        struct PinnedRunner(Arc<dyn LabGateTransport>);
        impl LabGateTransport for PinnedRunner {
            fn execute(
                &self,
                cwd: &Path,
                request: &LabGateRequest,
                supervision: Option<&GateSupervision>,
            ) -> Result<LabGateReceipt> {
                if request.runner_id != "declared-base-runner" {
                    return self.0.execute(cwd, request, supervision);
                }
                let checkout = request.pinned_candidate_checkout(cwd)?;
                assert!(checkout.root().join("candidate.txt").is_file());
                assert!(!checkout.root().join("scratch.txt").exists());
                assert!(!checkout.root().join("_wt").exists());
                execute_with_context(
                    request.clone(),
                    checkout.root(),
                    &runner_context(&request.runner_id),
                )
            }
        }
        homeboy_core::test_support::with_isolated_home(|_| {
            register_lab_gate_transport(Arc::new(PinnedRunner(active_transport())));
            let primary = tempfile::tempdir().unwrap();
            repository(primary.path());
            homeboy_test_support::git::run(
                primary.path(),
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "other-task",
                    "_wt/other-task",
                ],
            );
            fs::write(primary.path().join("scratch.txt"), "operator notes").unwrap();

            VerifyGateOptions {
                gate_toolchains: vec![AgentTaskGateToolchainRequirement {
                    command: "git".to_string(),
                    resolve_only: false,
                    probe_arguments: vec!["--version".to_string()],
                }],
                gate_environment: AgentTaskGateEnvironmentPolicy {
                    lab_runner: Some("declared-base-runner".to_string()),
                    hydrate_rust_cache: false,
                    ..Default::default()
                },
                ..Default::default()
            }
            .preflight(primary.path())
            .expect("the primary checkout's untracked entries cannot refuse admission");
        });
    }

    #[test]
    fn cook_preflight_reuse_avoids_a_new_lab_job_on_admission_retry() {
        // #20123: one Cook re-admitting with an unchanged requirement set must
        // not queue another readiness job behind full gates on the Lab.
        struct ReadyRunner {
            previous: Arc<dyn LabGateTransport>,
            ready_jobs: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl LabGateTransport for ReadyRunner {
            fn gate_runner_capabilities(&self, runner_id: &str) -> Result<GateRunnerCapabilities> {
                if runner_id != "reuse-runner" {
                    return self.previous.gate_runner_capabilities(runner_id);
                }
                Ok(GateRunnerCapabilities {
                    version: Some("0.519.6".to_string()),
                    optional: homeboy_lab_contract::runner_optional_capabilities(),
                })
            }

            fn execute(
                &self,
                cwd: &Path,
                request: &LabGateRequest,
                supervision: Option<&GateSupervision>,
            ) -> Result<LabGateReceipt> {
                if request.runner_id != "reuse-runner" {
                    return self.previous.execute(cwd, request, supervision);
                }
                assert!(request.preflight_only);
                self.ready_jobs
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                execute_with_context(request.clone(), cwd, &runner_context(&request.runner_id))
            }
        }
        use std::sync::atomic::Ordering::SeqCst;
        homeboy_core::test_support::with_isolated_home(|home| {
            let ready_jobs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            register_lab_gate_transport(Arc::new(ReadyRunner {
                previous: active_transport(),
                ready_jobs: ready_jobs.clone(),
            }));
            let observation = homeboy_core::observation::ObservationStore::open_initialized_at(
                home.path().join("cook-observations.db"),
            )
            .unwrap();
            let run = observation
                .start_run(
                    homeboy_core::observation::NewRunRecordBuilder::new("agent-task").build(),
                )
                .unwrap();
            let checkout = tempfile::tempdir().unwrap();
            repository(checkout.path());
            let source = tempfile::tempdir().unwrap();
            fs::write(source.path().join("target"), "extension content").unwrap();
            let mut gates = VerifyGateOptions {
                gate_environment: AgentTaskGateEnvironmentPolicy {
                    isolate_home: true,
                    hydrate_dependencies: false,
                    hydrate_rust_cache: false,
                    lab_runner: Some("reuse-runner".into()),
                    extension_inputs: vec![AgentTaskGateExtensionInput {
                        id: "fixture".into(),
                        source: source.path().display().to_string(),
                        identity: None,
                        sealed_manifest: None,
                    }],
                    ..Default::default()
                },
                ..Default::default()
            };
            let cook = |cook_id: &str| {
                super::super::preflight_reuse::enter_cook_scope(
                    cook_id,
                    Some((observation.database_path().to_path_buf(), run.id.clone())),
                )
            };

            {
                let _cook = cook("cook-a");
                gates.preflight(checkout.path()).unwrap();
                assert_eq!(ready_jobs.load(SeqCst), 1);
                // The admission retry: same runner and requirement set.
                gates.preflight(checkout.path()).unwrap();
                assert_eq!(ready_jobs.load(SeqCst), 1, "no new Lab job is submitted");
            }
            let artifacts = observation.list_artifacts(&run.id).unwrap();
            assert_eq!(artifacts.len(), 1);
            assert_eq!(
                artifacts[0].kind,
                super::super::preflight_reuse::PREFLIGHT_REUSE_ARTIFACT
            );
            assert_eq!(artifacts[0].mime.as_deref(), Some("application/json"));
            let evidence = &artifacts[0].metadata_json;
            assert_eq!(evidence["cook_id"], "cook-a");
            assert_eq!(evidence["runner_id"], "reuse-runner");
            assert_eq!(evidence["lab_job_submitted"], false);

            // Another Cook, or a changed requirement set, preflights afresh.
            {
                let _cook = cook("cook-b");
                gates.preflight(checkout.path()).unwrap();
            }
            assert_eq!(ready_jobs.load(SeqCst), 2);
            gates
                .gate_environment
                .variables
                .insert("GATE_FLAVOR".into(), "changed".into());
            {
                let _cook = cook("cook-a");
                gates.preflight(checkout.path()).unwrap();
            }
            assert_eq!(ready_jobs.load(SeqCst), 3);
            // Outside a Cook nothing is reused.
            gates.preflight(checkout.path()).unwrap();
            assert_eq!(ready_jobs.load(SeqCst), 4);
        });
    }

    /// A runner transport whose every job fails with `fail()` before a receipt.
    struct FailingBeforeReceipt {
        previous: Arc<dyn LabGateTransport>,
        runner_id: &'static str,
        fail: fn() -> Error,
    }
    impl LabGateTransport for FailingBeforeReceipt {
        fn declared_runner(&self, command: &str) -> Result<Option<String>> {
            self.previous.declared_runner(command)
        }
        fn execute(
            &self,
            cwd: &Path,
            request: &LabGateRequest,
            supervision: Option<&GateSupervision>,
        ) -> Result<LabGateReceipt> {
            if request.runner_id != self.runner_id {
                return self.previous.execute(cwd, request, supervision);
            }
            Err((self.fail)())
        }
    }

    fn preflight_through_failing_runner(runner_id: &'static str, fail: fn() -> Error) -> Error {
        homeboy_core::test_support::with_isolated_home(|_| {
            register_lab_gate_transport(Arc::new(FailingBeforeReceipt {
                previous: active_transport(),
                runner_id,
                fail,
            }));
            let root = tempfile::tempdir().unwrap();
            repository(root.path());
            let environment = request(root.path()).environment;
            preflight(
                root.path(),
                runner_id,
                &environment,
                &[],
                &[],
                Duration::from_secs(30),
            )
            .expect_err("the transport never produced a receipt")
        })
    }

    /// #18121: a readiness preflight the transport never ran (a lost terminal
    /// receipt or a promisor hydration failure) is a
    /// typed transport failure, so Cook does not mistake it for a runner that
    /// is not ready or a broken gate declaration.
    #[test]
    fn preflight_transport_failures_are_typed_as_transport_not_readiness() {
        let cases: [(&'static str, fn() -> Error); 2] = [
            ("lost-receipt-runner", || {
                Error::new(
                    homeboy_core::ErrorCode::RunnerLabTransportFailure,
                    "runner gate did not return terminal artifact evidence",
                    serde_json::json!({"stage": "terminal_projection", "job_id": "job-1", "gate_disposition": "unavailable"}),
                )
                .with_retryable(true)
            }),
            ("promisor-runner", || {
                let mut error = Error::internal_unexpected(
                    "hydrate git bundle objects completed with required promisor objects still unavailable in controller checkout `/tmp/checkout`",
                );
                error.details = serde_json::json!({"reason": "controller_git_object_closure_unavailable", "local_path": "/tmp/checkout"});
                error
            }),
        ];
        for (runner_id, fail) in cases {
            let error = preflight_through_failing_runner(runner_id, fail);
            assert!(
                is_lab_gate_transport_failure(&error),
                "{runner_id}: {error:?}"
            );
            assert_eq!(error.details["gate_disposition"], "unavailable");
            assert_ne!(error.details["stage"], "readiness", "{runner_id}");
        }
    }

    struct OutageRunner {
        previous: Arc<dyn LabGateTransport>,
        returns_on_wait: bool,
        online: std::sync::atomic::AtomicBool,
        executions: std::sync::atomic::AtomicUsize,
    }

    impl LabGateTransport for OutageRunner {
        fn on_admission_wait(&self, runner_id: &str, error: &Error) {
            if runner_id == "outage-runner" {
                assert_eq!(
                    error.details["reasons"],
                    serde_json::json!(["not_connected"])
                );
                self.online
                    .store(self.returns_on_wait, std::sync::atomic::Ordering::SeqCst);
            }
        }

        fn execute(
            &self,
            cwd: &Path,
            request: &LabGateRequest,
            supervision: Option<&GateSupervision>,
        ) -> Result<LabGateReceipt> {
            use std::sync::atomic::Ordering::SeqCst;
            if request.runner_id != "outage-runner" {
                return self.previous.execute(cwd, request, supervision);
            }
            if !self.online.load(SeqCst) {
                return Err(lab_gate_admission_error(
                    &request.runner_id,
                    "not_connected",
                    "not_observed",
                    Some("homeboy runner connect outage-runner"),
                ));
            }
            self.executions.fetch_add(1, SeqCst);
            execute_with_context(request.clone(), cwd, &runner_context(&request.runner_id))
        }
    }

    fn outage_runner(root: &Path, returns_on_wait: bool) -> (Arc<OutageRunner>, LabGateRequest) {
        let transport = Arc::new(OutageRunner {
            previous: active_transport(),
            returns_on_wait,
            online: false.into(),
            executions: 0.into(),
        });
        register_lab_gate_transport(transport.clone());
        repository(root);
        let mut request = request(root);
        request.runner_id = "outage-runner".into();
        request.argv = vec!["true".into()];
        (transport, request)
    }

    #[test]
    fn a_gate_waits_through_a_runner_outage_and_then_runs() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().unwrap();
            let (transport, request) = outage_runner(root.path(), true);
            let report = dispatch(root.path(), &request, None).unwrap();
            assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
            assert_eq!(
                transport
                    .executions
                    .load(std::sync::atomic::Ordering::SeqCst),
                1
            );
        });
    }

    #[test]
    fn a_runner_wait_before_submission_reports_what_it_waits_for() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().unwrap();
            let (transport, request) = outage_runner(root.path(), false);
            let statuses = Arc::new(std::sync::Mutex::new(Vec::<
                super::super::AgentTaskGateLiveStatus,
            >::new()));
            let observed = statuses.clone();
            let mut supervision = super::super::VerifyGateOptions::default().declared_supervision();
            supervision.on_heartbeat = Arc::new(move |status| {
                let mut statuses = observed.lock().unwrap();
                statuses.push(status.clone());
                if statuses.len() == 2 {
                    return Err(Error::internal_unexpected("heartbeat write failed"));
                }
                Ok(())
            });
            let error = execute_through_substrate_waits(root.path(), &request, Some(&supervision))
                .expect_err("the heartbeat failure stops the wait");
            assert_eq!(error.message, "heartbeat write failed");
            assert_eq!(error.details["gate_disposition"], "cancelled");
            assert_eq!(
                transport
                    .executions
                    .load(std::sync::atomic::Ordering::SeqCst),
                0
            );
            let statuses = statuses.lock().unwrap();
            let first = statuses[0].admission_wait.as_ref().unwrap();
            let second = statuses[1].admission_wait.as_ref().unwrap();
            for wait in [first, second] {
                assert_eq!(wait.waiting_for, "not_connected");
                assert_eq!(wait.runner_id.as_deref(), Some("outage-runner"));
                assert!(wait.next_check_at > wait.waiting_since.unwrap());
            }
            assert_eq!(first.waiting_since, second.waiting_since);
            assert!(second.next_check_at > first.next_check_at);
            assert!(statuses.iter().all(|status| status.runner_job_id.is_none()));
        });
    }

    #[test]
    fn runner_outage_wait_stops_on_cancellation_or_replacement() {
        use homeboy_control_plane_contract::ControlPlaneGatePlacement;
        use std::sync::atomic::Ordering::SeqCst;

        homeboy_core::test_support::with_isolated_home(|_| {
            for replaced in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let (transport, request) = outage_runner(root.path(), true);
                let cancelled = transport.clone();
                let replacement = transport.clone();
                let supervision = GateSupervision {
                    timeout: Duration::from_secs(30),
                    no_progress_timeout: Duration::ZERO,
                    heartbeat_interval: Duration::from_secs(1),
                    on_spawn: Arc::new(|_, _| Ok(())),
                    on_heartbeat: Arc::new(|_| Ok(())),
                    placement_override: Arc::new(move || {
                        (replaced && replacement.online.load(SeqCst))
                            .then_some(ControlPlaneGatePlacement::Local)
                    }),
                    is_cancelled: Arc::new(move || !replaced && cancelled.online.load(SeqCst)),
                };
                let error =
                    execute_through_substrate_waits(root.path(), &request, Some(&supervision))
                        .expect_err("the wait stopped before retrying the gate");
                assert!(transport.online.load(SeqCst), "the wait was entered");
                assert_eq!(transport.executions.load(SeqCst), 0);
                assert_ne!(error.details["substrate_wait_exhausted"], true);
                assert_eq!(
                    error.details[crate::agent_task_gate::GATE_REPLACED_DETAIL] == true,
                    replaced
                );
            }
        });
    }

    #[test]
    fn persistent_runner_outage_exhausts_admission_and_keeps_the_candidate_recoverable() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().unwrap();
            let (transport, request) = outage_runner(root.path(), false);
            let error = execute_through_substrate_waits_within(
                root.path(),
                &request,
                None,
                Duration::from_millis(100),
            )
            .expect_err("runner never returned");
            assert_eq!(error.details["substrate_wait_exhausted"], true);
            assert_eq!(
                transport
                    .executions
                    .load(std::sync::atomic::Ordering::SeqCst),
                0
            );
            assert!(is_lab_gate_transport_failure(&error));
            let report = non_execution_report(
                &request,
                &gate_execute_unavailable(error, "transport", None),
            );
            assert_eq!(report.status, AgentTaskGateStatus::Unavailable);
            let receipt = report.lab_receipt.as_ref().unwrap();
            assert_eq!(receipt["executed"], false);
            assert_eq!(
                receipt["diagnostic"]["details"]["runner_id"],
                "outage-runner"
            );

            use crate::agent_task_service::{
                gate_failure_projection, CookDelivery, CookDeliveryArtifacts,
            };
            let promotion = serde_json::json!({
                "status": "gate_environment_unavailable",
                "deterministic_gates": [report],
            });
            let failure = gate_failure_projection(&promotion, None).unwrap();
            assert!(failure["message"]
                .as_str()
                .unwrap()
                .contains("outage-runner"));
            assert_eq!(
                failure["next_action"],
                "homeboy runner connect outage-runner"
            );
            let delivery = CookDelivery::project(
                &CookDeliveryArtifacts {
                    promotion: Some(promotion),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
            assert_eq!(
                delivery.lifecycle().run_state,
                Some(homeboy_core::run_lifecycle_record::RunExecutionState::CandidateRecoverable)
            );
        });
    }

    /// A runner or gate configuration that needs repair is not a transport failure.
    #[test]
    fn configuration_readiness_and_runtime_failures_are_not_transport_failures() {
        let configuration = preflight_through_failing_runner("misconfigured-runner", || {
            let mut error = Error::validation_invalid_argument(
                "secret_env",
                "missing runner secret env ref for WP_CODEBOX_DB_HOST",
                None,
                None,
            );
            error.retryable = Some(false);
            error.details["pre_handoff_configuration_error"] = serde_json::json!(true);
            error
        });
        assert!(!is_lab_gate_transport_failure(&configuration));

        let not_ready = Error::new(
            homeboy_core::ErrorCode::RunnerLabTransportFailure,
            "runner did not return a ready non-execution readiness receipt: php missing",
            serde_json::json!({"gate_disposition": "unavailable", "stage": "readiness"}),
        );
        assert!(!is_lab_gate_transport_failure(&not_ready));

        let provenance =
            homeboy_core::build_identity::ProvenanceBuildSkew::new("homeboy a", "homeboy b")
                .error(Some("skew-runner"));
        let provenance = gate_execute_unavailable(provenance, "transport", None);
        assert!(!is_lab_gate_transport_failure(&provenance));

        let runtime = super::super::gate_runtime::unavailable("php -v", "php", "lab");
        assert!(!is_lab_gate_transport_failure(&runtime));
    }

    /// A runner on another Homeboy build whose receipts do not bind until its
    /// build has been observed skewed `skewed_observations` times.
    struct ConvergingRunner {
        previous: Arc<dyn LabGateTransport>,
        skewed_observations: usize,
        observations: std::sync::atomic::AtomicUsize,
        executions: std::sync::atomic::AtomicUsize,
    }
    impl ConvergingRunner {
        fn converged(&self) -> bool {
            self.observations.load(std::sync::atomic::Ordering::SeqCst) > self.skewed_observations
        }
    }
    impl LabGateTransport for ConvergingRunner {
        fn declared_runner(&self, command: &str) -> Result<Option<String>> {
            self.previous.declared_runner(command)
        }
        fn build_skew(&self, runner_id: &str) -> Result<Option<RunnerBuildSkew>> {
            if runner_id != "converging-runner" {
                return self.previous.build_skew(runner_id);
            }
            let observation = self
                .observations
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(
                (observation < self.skewed_observations).then(|| RunnerBuildSkew {
                    controller: "0.458.0".to_string(),
                    runner: "0.457.2".to_string(),
                }),
            )
        }
        fn execute(
            &self,
            cwd: &Path,
            request: &LabGateRequest,
            supervision: Option<&GateSupervision>,
        ) -> Result<LabGateReceipt> {
            if request.runner_id != "converging-runner" {
                return self.previous.execute(cwd, request, supervision);
            }
            self.executions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut receipt =
                execute_with_context(request.clone(), cwd, &runner_context("converging-runner"))?;
            if !self.converged() {
                receipt.request_sha256 = "another-release-request".to_string();
            }
            Ok(receipt)
        }
    }

    fn converging_runner(skewed_observations: usize) -> Arc<ConvergingRunner> {
        let transport = Arc::new(ConvergingRunner {
            previous: active_transport(),
            skewed_observations,
            observations: std::sync::atomic::AtomicUsize::new(0),
            executions: std::sync::atomic::AtomicUsize::new(0),
        });
        register_lab_gate_transport(transport.clone());
        transport
    }

    fn converging_request(root: &Path) -> LabGateRequest {
        repository(root);
        let mut request = request(root);
        request.runner_id = "converging-runner".to_string();
        request.argv = vec!["true".to_string()];
        request
    }

    /// #18376: a skewed runner is waited out like pressure; once the next
    /// observation is aligned the gate re-runs and its verdict counts.
    #[test]
    fn version_skew_is_waited_out_then_the_gate_runs() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let transport = converging_runner(1);
            let root = tempfile::tempdir().unwrap();
            let request = converging_request(root.path());

            let report = dispatch(root.path(), &request, None).unwrap();

            assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
            assert_eq!(
                transport
                    .executions
                    .load(std::sync::atomic::Ordering::SeqCst),
                2
            );
        });
    }

    /// #18376: a skew that outlasts the wait is the recoverable transport
    /// non-execution, naming both versions and the convergence commands.
    #[test]
    fn persistent_version_skew_ends_recoverable_with_convergence_commands() {
        homeboy_core::test_support::with_isolated_home(|_| {
            converging_runner(usize::MAX);
            let root = tempfile::tempdir().unwrap();
            let request = converging_request(root.path());

            let error = execute_through_substrate_waits_within(
                root.path(),
                &request,
                None,
                Duration::from_millis(100),
            )
            .expect_err("the runner never converged");
            let error = gate_execute_unavailable(error, "transport", None);

            assert_eq!(error.code, homeboy_core::ErrorCode::RunnerVersionSkew);
            assert!(is_lab_gate_transport_failure(&error), "{error:?}");
            assert_eq!(error.retryable, Some(true));
            assert_eq!(error.details["stage"], "runner_convergence");
            assert_eq!(error.details["controller_version"], "0.458.0");
            assert_eq!(error.details["runner_version"], "0.457.2");
            assert_eq!(
                error.details["convergence_commands"],
                serde_json::json!([
                    "homeboy runner refresh-homeboy converging-runner",
                    "homeboy upgrade"
                ])
            );
            let next_action = error.details["next_action"].as_str().unwrap();
            assert!(next_action.contains("homeboy runner refresh-homeboy converging-runner"));
            assert!(next_action.contains("agent-task recover"));

            let report = non_execution_report(&request, &error);
            assert_eq!(report.status, AgentTaskGateStatus::Unavailable);
            let receipt = report.lab_receipt.as_ref().unwrap();
            assert_eq!(receipt["executed"], false);
            assert_eq!(receipt["retryable"], true);
            assert_eq!(
                receipt["diagnostic"]["details"]["convergence_commands"][0],
                "homeboy runner refresh-homeboy converging-runner"
            );
        });
    }

    /// A runner whose gate runs while `during` acts on the controller
    /// candidate workspace.
    struct CandidateTouchingRunner {
        previous: Arc<dyn LabGateTransport>,
        during: fn(&Path),
    }
    impl LabGateTransport for CandidateTouchingRunner {
        fn declared_runner(&self, command: &str) -> Result<Option<String>> {
            self.previous.declared_runner(command)
        }
        fn execute(
            &self,
            cwd: &Path,
            request: &LabGateRequest,
            supervision: Option<&GateSupervision>,
        ) -> Result<LabGateReceipt> {
            if request.runner_id != "touching-runner" {
                return self.previous.execute(cwd, request, supervision);
            }
            let receipt =
                execute_with_context(request.clone(), cwd, &runner_context("touching-runner"))?;
            (self.during)(cwd);
            Ok(receipt)
        }
    }

    fn dispatch_while(during: fn(&Path), prepare: fn(&Path)) -> Result<AgentTaskGateReport> {
        register_lab_gate_transport(Arc::new(CandidateTouchingRunner {
            previous: active_transport(),
            during,
        }));
        let root = tempfile::tempdir().unwrap();
        repository(root.path());
        prepare(root.path());
        let mut request = request(root.path());
        request.runner_id = "touching-runner".to_string();
        request.argv = vec!["true".to_string()];
        dispatch(root.path(), &request, None)
    }

    /// #18812: the gate verdict binds HEAD and the content tree. An index
    /// re-projection of the same content during the gate (a staged change
    /// whose working file already matches HEAD, reset back to HEAD) is not a
    /// changed candidate, so the receipt is accepted.
    #[test]
    fn same_head_and_tree_with_a_reprojected_index_keeps_the_gate_verdict() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let report = dispatch_while(
                |root| homeboy_test_support::git::run(root, &["reset", "-q"]),
                |root| {
                    fs::write(root.join("candidate.txt"), "staged\n").unwrap();
                    homeboy_test_support::git::run(root, &["add", "candidate.txt"]);
                    fs::write(root.join("candidate.txt"), "candidate\n").unwrap();
                },
            )
            .expect("an unchanged HEAD and tree is the admitted candidate");
            assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
        });
    }

    /// #18812: a candidate whose content really changed during the gate is
    /// refused, naming the differing field with its expected and actual value.
    #[test]
    fn candidate_edited_during_the_gate_names_the_differing_field() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let error = dispatch_while(
                |root| fs::write(root.join("candidate.txt"), "edited\n").unwrap(),
                |_| {},
            )
            .expect_err("an edited candidate cannot keep the gate verdict");
            assert_eq!(error.details["field"], "gate.candidate");
            assert!(
                error.message.contains(
                    "controller candidate changed during Lab gate execution: tree expected "
                ),
                "{}",
                error.message
            );
            let differences = error.details["candidate_differences"].as_array().unwrap();
            assert_eq!(differences.len(), 1, "{differences:?}");
            assert_eq!(differences[0]["field"], "tree");
            assert_ne!(differences[0]["expected"], differences[0]["actual"]);
        });
    }

    /// A runner transport whose gate jobs expire before spawn `expiries` times.
    struct ExpiringBeforeSpawn {
        previous: Arc<dyn LabGateTransport>,
        runner_id: &'static str,
        expiries: usize,
        accepted_unsettled: bool,
        submissions: std::sync::atomic::AtomicUsize,
    }
    impl LabGateTransport for ExpiringBeforeSpawn {
        fn declared_runner(&self, command: &str) -> Result<Option<String>> {
            self.previous.declared_runner(command)
        }
        fn execute(
            &self,
            cwd: &Path,
            request: &LabGateRequest,
            supervision: Option<&GateSupervision>,
        ) -> Result<LabGateReceipt> {
            if request.runner_id != self.runner_id {
                return self.previous.execute(cwd, request, supervision);
            }
            let submission = self
                .submissions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if submission < self.expiries {
                let failure =
                    homeboy_core::api_jobs::RemoteRunnerPreSpawnFailure::ReservationExpired {
                        status: homeboy_core::api_jobs::JobStatus::Failed,
                        retryable: true,
                        reservation_id: format!("reservation-{submission}"),
                        reservation_expires_at_ms: 60_000,
                    };
                let mut error = gate_job_never_spawned(&format!("job-{submission}"), &failure);
                if self.accepted_unsettled {
                    error.details["accepted_job_unsettled"] = serde_json::json!(true);
                    error.details["transient"] = serde_json::json!(true);
                }
                return Err(error);
            }
            execute_with_context(request.clone(), cwd, &runner_context(self.runner_id))
        }
    }

    fn dispatch_through_expiring_runner(
        runner_id: &'static str,
        expiries: usize,
        accepted_unsettled: bool,
    ) -> (AgentTaskGateReport, usize) {
        homeboy_core::test_support::with_isolated_home(|_| {
            let transport = Arc::new(ExpiringBeforeSpawn {
                previous: active_transport(),
                runner_id,
                expiries,
                accepted_unsettled,
                submissions: std::sync::atomic::AtomicUsize::new(0),
            });
            register_lab_gate_transport(transport.clone());
            let root = tempfile::tempdir().unwrap();
            repository(root.path());
            let mut request = request(root.path());
            request.runner_id = runner_id.to_string();
            let report = dispatch(root.path(), &request, None).unwrap();
            (
                report,
                transport
                    .submissions
                    .load(std::sync::atomic::Ordering::SeqCst),
            )
        })
    }

    /// #18121: a gate whose runner job expired before spawn never ran, so it
    /// is re-admitted and the next spawned job's verdict is the gate's.
    #[test]
    fn gate_job_that_never_spawned_is_readmitted_and_runs() {
        let (report, submissions) =
            dispatch_through_expiring_runner("expiring-once-runner", 2, false);

        assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
        assert_eq!(report.stdout, "executed");
        assert_eq!(submissions, 3);
    }

    /// #18121: past the re-admission budget the gate is unavailable, and the
    /// diagnostic says every runner job expired before spawn.
    #[test]
    fn gate_jobs_that_never_spawn_past_the_budget_are_unavailable_and_named() {
        let (report, submissions) =
            dispatch_through_expiring_runner("expiring-always-runner", 99, false);

        let budget = LAB_GATE_PRE_SPAWN_READMISSION_BUDGET as usize;
        assert_eq!(submissions, budget + 1);
        assert_eq!(report.status, AgentTaskGateStatus::Unavailable);
        let receipt = report.lab_receipt.as_ref().unwrap();
        assert_eq!(receipt["executed"], false);
        assert_eq!(receipt["stage"], LAB_GATE_PRE_SPAWN_STAGE);
        assert_eq!(receipt["retryable"], false);
        let details = &receipt["diagnostic"]["details"];
        assert_eq!(details["pre_spawn_readmissions"], budget);
        assert_eq!(
            details["never_spawned_job_ids"].as_array().unwrap().len(),
            budget + 1
        );
        assert!(
            report
                .stderr
                .contains("never spawned: local_child_reservation_expired"),
            "{}",
            report.stderr
        );
        assert!(report.stderr.contains(&format!(
            "re-admitted {budget} of {budget} times, every runner job expired before spawn"
        )));
    }

    #[test]
    fn accepted_unsettled_lab_gate_is_not_resubmitted() {
        let (report, submissions) = dispatch_through_expiring_runner("unsettled-runner", 1, true);
        assert_eq!(submissions, 1);
        assert_eq!(report.status, AgentTaskGateStatus::Unavailable);
        assert!(report.non_retryable_lab_failure());
    }

    #[test]
    fn request_schema_rejects_skewed_runners() {
        let temp = tempfile::tempdir().unwrap();
        let mut value = serde_json::to_value(request(temp.path())).unwrap();
        assert_eq!(value["schema"], "homeboy/agent-task-lab-gate-request/v2");
        serde_json::from_value::<LabGateRequest>(value.clone()).unwrap();
        value["schema"] = serde_json::json!("homeboy/agent-task-lab-gate-request/v1");
        assert!(serde_json::from_value::<LabGateRequest>(value).is_err());
    }

    #[test]
    fn terminal_receipt_binds_the_invocation_and_execution_owner() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let _credential = homeboy_core::test_support::EnvVarGuard::set(
                "UNDECLARED_OPERATOR_CREDENTIAL",
                "fixture-secret",
            );
            let temp = tempfile::tempdir().unwrap();
            repository(temp.path());
            let request = request(temp.path());
            let context = homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(Some("controller-run"), "lab", "job", "homeboy", "reservation").unwrap();
            let receipt = execute_with_context(request.clone(), temp.path(), &context).unwrap();
            assert_eq!(receipt.report.status, AgentTaskGateStatus::Succeeded);
            assert_eq!(receipt.report.stdout, "executed");
            assert_eq!(
                receipt.report.environment.mode,
                AgentTaskGateEnvironmentMode::Replace
            );
            assert!(receipt
                .report
                .environment
                .sanitized
                .iter()
                .any(|value| value.name == "HOME"));
            request.verify_receipt(&receipt).unwrap();
            let mut altered = request.clone();
            altered.argv.push("altered".to_string());
            assert!(altered.verify_receipt(&receipt).is_err());
            let mut wrong_owner = receipt.clone();
            wrong_owner.execution_context =
                homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::local(
                    "homeboy",
                )
                .evidence_record()
                .unwrap();
            assert!(request.verify_receipt(&wrong_owner).is_err());
        });
    }

    fn subdirectory_component_repository(root: &Path) -> PathBuf {
        repository(root);
        fs::create_dir_all(root.join(".github/workflows")).unwrap();
        fs::write(root.join(".github/workflows/ci.yml"), "on: push\n").unwrap();
        let component = root.join("plugins/comp");
        fs::create_dir_all(component.join("docs")).unwrap();
        fs::write(component.join("comp.php"), "<?php // component\n").unwrap();
        fs::write(component.join("docs/readme.md"), "docs\n").unwrap();
        homeboy_test_support::git::run(root, &["add", "."]);
        homeboy_test_support::git::run(root, &["commit", "-qm", "component"]);
        component
    }

    /// The Lab materializes the repository at the recorded HEAD: a clone.
    fn lab_materialization(source: &Path, lab: &Path) -> PathBuf {
        homeboy_test_support::git::run(
            lab,
            &["clone", "-q", &source.display().to_string(), "workspace"],
        );
        let workspace = lab.join("workspace");
        for args in [
            vec!["config", "user.name", "Fixture"],
            vec!["config", "user.email", "fixture@example.invalid"],
        ] {
            homeboy_test_support::git::run(&workspace, &args);
        }
        workspace
    }

    fn subdirectory_request(component: &Path) -> LabGateRequest {
        let mut request = request(component);
        request.candidate_subpath = candidate_subpath(component, &request.candidate).unwrap();
        request.argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "test -f comp.php && test -f docs/readme.md && pwd -P".to_string(),
        ];
        request
    }

    #[test]
    fn subdirectory_candidate_materializes_repository_root_and_gates_from_subpath() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let controller = tempfile::tempdir().unwrap();
            let component = subdirectory_component_repository(controller.path());
            let request = subdirectory_request(&component);
            assert_eq!(request.candidate_subpath.as_deref(), Some("plugins/comp"));
            // The controller fingerprint is repository-rooted.
            let AgentTaskPromotionCandidate::Git { fingerprint } = &request.candidate else {
                panic!("subdirectory candidate is a Git candidate");
            };
            let head_tree = homeboy_core::git::run_git(
                controller.path(),
                &["rev-parse", "HEAD^{tree}"],
                "head tree",
            )
            .unwrap();
            assert_eq!(fingerprint.tree, head_tree.trim());
            // The Lab materializes the repository root at the candidate.
            let pinned = request.pinned_candidate_checkout(&component).unwrap();
            request
                .verify_materialized_candidate(pinned.root())
                .unwrap();
            assert!(request
                .gate_cwd(pinned.root())
                .unwrap()
                .join("comp.php")
                .is_file());
            let serialized = serde_json::to_value(&request).unwrap();
            assert_eq!(serialized["candidate_subpath"], "plugins/comp");

            let lab = tempfile::tempdir().unwrap();
            let workspace = lab_materialization(controller.path(), lab.path());
            request.verify_materialized_candidate(&workspace).unwrap();
            let gate_cwd = request.gate_cwd(&workspace).unwrap();
            assert_eq!(gate_cwd, workspace.join("plugins/comp"));

            let receipt =
                execute_with_context(request.clone(), &workspace, &lab_context()).unwrap();
            assert_eq!(receipt.report.status, AgentTaskGateStatus::Succeeded);
            assert_eq!(
                receipt.report.stdout.trim(),
                fs::canonicalize(&gate_cwd).unwrap().display().to_string()
            );
            request.verify_receipt(&receipt).unwrap();

            fs::write(gate_cwd.join("comp.php"), "<?php // altered\n").unwrap();
            let error = execute_with_context(request, &workspace, &lab_context()).unwrap_err();
            assert_eq!(
                error.details["differing_paths"],
                serde_json::json!(["plugins/comp/comp.php"])
            );
        });
    }

    #[test]
    fn candidate_subpath_is_absent_for_root_candidates_and_contained_on_the_runner() {
        let temp = tempfile::tempdir().unwrap();
        repository(temp.path());
        let mut request = request(temp.path());
        assert_eq!(
            candidate_subpath(temp.path(), &request.candidate).unwrap(),
            None
        );
        assert!(serde_json::to_value(&request)
            .unwrap()
            .get("candidate_subpath")
            .is_none());
        assert_eq!(request.gate_cwd(temp.path()).unwrap(), temp.path());
        for subpath in ["../escape", "/absolute", "plugins/../..", "missing"] {
            request.candidate_subpath = Some(subpath.to_string());
            assert!(request.gate_cwd(temp.path()).is_err(), "{subpath}");
        }
    }

    #[test]
    fn materialized_candidate_ignores_nested_gitignored_dependencies() {
        let temp = tempfile::tempdir().unwrap();
        repository(temp.path());
        fs::write(temp.path().join(".gitignore"), "vendor/\n").unwrap();
        let request = request(temp.path());
        fs::create_dir_all(temp.path().join("plugins/example/tools/vendor")).unwrap();
        fs::write(
            temp.path()
                .join("plugins/example/tools/vendor/installed.php"),
            "dependency",
        )
        .unwrap();
        request.verify_materialized_candidate(temp.path()).unwrap();
    }

    fn gate_printing_path_and_home(root: &Path) -> LabGateRequest {
        let mut request = request(root);
        request.argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf '%s\\n%s' \"$PATH\" \"$HOME\"".to_string(),
        ];
        request
    }

    #[test]
    fn lab_gate_without_declared_path_resolves_runner_user_tools() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let local_bin = home.path().join(".local/bin");
            let node_bin = home.path().join(".local/opt/node-v24.13.1-linux-x64/bin");
            fs::create_dir_all(&local_bin).unwrap();
            fs::create_dir_all(&node_bin).unwrap();
            let temp = tempfile::tempdir().unwrap();
            repository(temp.path());
            let request = gate_printing_path_and_home(temp.path());
            let context = homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(Some("controller-run"), "lab", "job", "/runner/binaries/homeboy-build/homeboy", "reservation").unwrap();

            let receipt = execute_with_context(request, temp.path(), &context).unwrap();

            assert_eq!(receipt.report.status, AgentTaskGateStatus::Succeeded);
            let (path, gate_home) = receipt.report.stdout.split_once('\n').unwrap();
            let parts = std::env::split_paths(path).collect::<Vec<_>>();
            assert_eq!(parts[0], Path::new("/runner/binaries/homeboy-build"));
            let position = |entry: &Path| parts.iter().position(|part| part == entry);
            let local = position(&local_bin).expect("runner ~/.local/bin on gate PATH");
            let node = position(&node_bin).expect("runner node bin on gate PATH");
            let system = position(Path::new("/usr/bin")).expect("system bin on gate PATH");
            assert!(local < system && node < system);
            assert_ne!(
                Path::new(gate_home),
                home.path(),
                "gate HOME stays isolated"
            );
        });
    }

    fn printing_playwright_cache(temp: &Path) -> LabGateRequest {
        let mut request = gate_printing_path_and_home(temp);
        request.argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf '%s|%s' \"${PLAYWRIGHT_BROWSERS_PATH-unset}\" \"$HOME\"".to_string(),
        ];
        request
    }

    fn lab_context() -> homeboy_core::runner_job_execution_context::RunnerJobExecutionContext {
        homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(
            Some("controller-run"),
            "lab",
            "job",
            "homeboy",
            "reservation",
        )
        .unwrap()
    }

    /// Runner browser cache resolution for an isolated replace-mode gate: a
    /// request declaration wins (even one absent on the runner), then the
    /// runner process's cache, then the Homeboy-managed cache, then the
    /// default cache under the runner HOME; a missing cache maps nothing.
    #[test]
    fn lab_gate_resolves_the_runner_playwright_browser_cache() {
        const MANAGED: &str = ".cache/homeboy/playwright-browsers";
        enum Env {
            Unset,
            Existing,
            Missing,
        }
        let default_preserved = format!("HOME/{PLAYWRIGHT_CACHE_SUBPATH}");
        let managed_preserved = format!("HOME/{MANAGED}");
        // (case, default cache, managed cache, runner env, declared, expected
        //  browsers relative to HOME, expected preserved provenance)
        let cases: [(
            &str,
            bool,
            bool,
            Env,
            Option<&str>,
            Option<&str>,
            Option<&str>,
        ); 5] = [
            (
                "default",
                true,
                false,
                Env::Unset,
                None,
                Some(PLAYWRIGHT_CACHE_SUBPATH),
                Some(default_preserved.as_str()),
            ),
            (
                "managed",
                true,
                true,
                Env::Unset,
                None,
                Some(MANAGED),
                Some(managed_preserved.as_str()),
            ),
            (
                "runner env",
                true,
                false,
                Env::Existing,
                None,
                None,
                Some("PLAYWRIGHT_BROWSERS_PATH"),
            ),
            (
                "declared",
                true,
                false,
                Env::Existing,
                Some("/declared/browsers"),
                None,
                None,
            ),
            ("missing", false, false, Env::Missing, None, None, None),
        ];
        for (case, default_cache, managed_cache, env, declared, in_home, preserved) in cases {
            homeboy_core::test_support::with_isolated_home(|home| {
                if default_cache {
                    fs::create_dir_all(home.path().join(PLAYWRIGHT_CACHE_SUBPATH)).unwrap();
                }
                if managed_cache {
                    fs::create_dir_all(home.path().join(MANAGED)).unwrap();
                }
                let runner_cache = tempfile::tempdir().unwrap();
                let runner_cache = runner_cache.path().join("runner-playwright-browsers");
                let _cache_env = match env {
                    Env::Unset => {
                        homeboy_core::test_support::EnvVarGuard::unset("PLAYWRIGHT_BROWSERS_PATH")
                    }
                    Env::Existing => {
                        fs::create_dir_all(&runner_cache).unwrap();
                        homeboy_core::test_support::EnvVarGuard::set(
                            "PLAYWRIGHT_BROWSERS_PATH",
                            &runner_cache,
                        )
                    }
                    Env::Missing => homeboy_core::test_support::EnvVarGuard::set(
                        "PLAYWRIGHT_BROWSERS_PATH",
                        runner_cache.join("absent"),
                    ),
                };
                let temp = tempfile::tempdir().unwrap();
                repository(temp.path());
                let mut request = printing_playwright_cache(temp.path());
                if let Some(declared) = declared {
                    request
                        .environment
                        .variables
                        .insert("PLAYWRIGHT_BROWSERS_PATH".to_string(), declared.to_string());
                }

                let receipt = execute_with_context(request, temp.path(), &lab_context()).unwrap();

                assert_eq!(
                    receipt.report.status,
                    AgentTaskGateStatus::Succeeded,
                    "{case}"
                );
                assert_eq!(
                    receipt.report.environment.mode,
                    AgentTaskGateEnvironmentMode::Replace,
                    "{case}"
                );
                let (browsers, gate_home) = receipt.report.stdout.split_once('|').unwrap();
                let expected = match (declared, in_home, &env) {
                    (Some(declared), _, _) => declared.to_string(),
                    (None, Some(relative), _) => home.path().join(relative).display().to_string(),
                    (None, None, Env::Existing) => runner_cache.display().to_string(),
                    (None, None, _) => "unset".to_string(),
                };
                assert_eq!(browsers, expected, "{case}");
                assert_ne!(
                    Path::new(gate_home),
                    home.path(),
                    "gate HOME stays isolated"
                );
                assert_eq!(
                    receipt
                        .report
                        .environment
                        .preserved
                        .get("PLAYWRIGHT_BROWSERS_PATH")
                        .map(String::as_str),
                    preserved,
                    "{case}"
                );
            });
        }
    }

    /// The runner's Playwright host platform override reaches a Lab gate that
    /// declares none, with replayable provenance; a declaration wins (#19953).
    #[test]
    fn lab_gate_carries_the_runner_playwright_host_platform_override() {
        const NAME: &str = "PLAYWRIGHT_HOST_PLATFORM_OVERRIDE";
        // (case, runner value, declared, expected observed, expected provenance)
        let cases = [
            (
                "runner",
                Some("ubuntu24.04-x64"),
                None,
                "ubuntu24.04-x64",
                Some(NAME),
            ),
            (
                "declared",
                Some("ubuntu24.04-x64"),
                Some("ubuntu22.04-x64"),
                "ubuntu22.04-x64",
                None,
            ),
            ("absent", None, None, "unset", None),
        ];
        for (case, runner, declared, expected, provenance) in cases {
            homeboy_core::test_support::with_isolated_home(|_| {
                let _env = match runner {
                    Some(value) => homeboy_core::test_support::EnvVarGuard::set(NAME, value),
                    None => homeboy_core::test_support::EnvVarGuard::unset(NAME),
                };
                let temp = tempfile::tempdir().unwrap();
                repository(temp.path());
                let mut request = gate_printing_path_and_home(temp.path());
                request.argv = vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!("printf '%s' \"${{{NAME}-unset}}\""),
                ];
                if let Some(declared) = declared {
                    request
                        .environment
                        .variables
                        .insert(NAME.to_string(), declared.to_string());
                }

                let receipt = execute_with_context(request, temp.path(), &lab_context()).unwrap();

                assert_eq!(
                    receipt.report.status,
                    AgentTaskGateStatus::Succeeded,
                    "{case}"
                );
                assert_eq!(receipt.report.stdout, expected, "{case}");
                assert_eq!(
                    receipt
                        .report
                        .environment
                        .preserved
                        .get(NAME)
                        .map(String::as_str),
                    provenance,
                    "{case}"
                );
            });
        }
    }

    #[test]
    fn lab_gate_declared_path_is_kept() {
        homeboy_core::test_support::with_isolated_home(|home| {
            fs::create_dir_all(home.path().join(".local/bin")).unwrap();
            let temp = tempfile::tempdir().unwrap();
            repository(temp.path());
            let mut request = gate_printing_path_and_home(temp.path());
            request.environment.variables.insert(
                "PATH".to_string(),
                "/declared/bin:/usr/bin:/bin".to_string(),
            );
            let context = homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(Some("controller-run"), "lab", "job", "/runner/binaries/homeboy-build/homeboy", "reservation").unwrap();

            let receipt = execute_with_context(request, temp.path(), &context).unwrap();

            assert_eq!(receipt.report.status, AgentTaskGateStatus::Succeeded);
            let (path, _) = receipt.report.stdout.split_once('\n').unwrap();
            assert_eq!(path, "/declared/bin:/usr/bin:/bin");
        });
    }

    #[test]
    fn lab_gate_materialization_enospc_is_not_a_candidate_verdict() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().unwrap();
            repository(temp.path());
            let mut request = request(temp.path());
            request.argv = ["sh", "-c", "echo 'materialize_runtime_inputs failed: ENOSPC: no space left on device' >&2; exit 1"]
                .map(String::from).to_vec();
            let receipt = execute_with_context(request, temp.path(), &lab_context()).unwrap();
            assert_eq!(receipt.report.status, AgentTaskGateStatus::Unavailable);
            let disposition = receipt.report.lab_receipt.unwrap();
            assert_eq!(disposition["error_code"], "storage.exhausted");
            assert_eq!(disposition["retryable"], true);
        });
    }

    #[test]
    fn unverified_wire_context_cannot_execute_a_lab_gate() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().unwrap();
            repository(temp.path());
            let context = homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(Some("controller-run"), "lab", "job", "homeboy", "reservation").unwrap();
            let assertion = serde_json::from_value(serde_json::to_value(context).unwrap()).unwrap();
            assert!(execute_with_context(request(temp.path()), temp.path(), &assertion).is_err());
        });
    }

    /// A git workspace whose tracked manifest declares a fixture dependency
    /// provider whose install drops a marker in its package root. The gate
    /// command only passes when that marker is already there, so a green gate
    /// proves setup ran in the gate cwd before the argv.
    fn repository_with_dependency_manifest(root: &Path) {
        repository_with_dependency_install(root, "printf hydrated >> hydration-count");
    }

    fn repository_with_dependency_install(root: &Path, install: &str) {
        repository(root);
        fs::write(
            root.join("homeboy.json"),
            serde_json::json!({"id":"fixture-deps","deps":{"provider":"fixture","commands":{"install":{"argv":["sh","-c",install]}}}}).to_string(),
        )
        .unwrap();
        // Dependency outputs are ignored content, exactly like a real
        // node_modules: the hydrated workspace keeps the candidate fingerprint
        // it was admitted with.
        fs::write(root.join(".gitignore"), "/hydration-count\n").unwrap();
        homeboy_test_support::git::run(root, &["add", "."]);
        homeboy_test_support::git::run(root, &["commit", "-qm", "dependency manifest"]);
    }

    /// #16262: the runner hydrates the materialized Lab gate workspace before
    /// the gate command, and the receipt (and its report) carry setup evidence
    /// naming the runner-side workspace the install ran in.
    #[test]
    fn lab_gate_hydrates_its_runner_workspace_before_the_gate_command() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().unwrap();
            repository_with_dependency_manifest(temp.path());
            // Setup output need not be ignored to stay outside candidate verification.
            homeboy_test_support::git::run(temp.path(), &["rm", ".gitignore"]);
            homeboy_test_support::git::run(
                temp.path(),
                &["commit", "-qm", "track setup output in Git status"],
            );
            let mut request = request(temp.path());
            request.argv = vec![
                "sh".to_string(),
                "-c".to_string(),
                "test -f hydration-count".to_string(),
            ];

            let receipt = execute_with_context(request, temp.path(), &lab_context()).unwrap();

            assert_eq!(receipt.report.status, AgentTaskGateStatus::Succeeded);
            assert!(temp.path().join("hydration-count").is_file());
            assert_eq!(receipt.setup.len(), 1, "{:?}", receipt.setup);
            let setup = &receipt.setup[0];
            assert_eq!(
                setup.status,
                homeboy_core::deps::DependencyHydrationStatus::Succeeded
            );
            assert_eq!(setup.package_root, ".");
            assert_eq!(
                Path::new(&setup.cwd),
                temp.path(),
                "setup evidence names the runner-side gate workspace"
            );
            assert_eq!(receipt.report.setup, receipt.setup);
        });
    }

    #[test]
    fn gate_command_knows_the_dependency_roots_setup_prepared() {
        use homeboy_core::deps::{DependencyHydrationStatus, PREPARED_DEPENDENCY_ROOTS_ENV};
        use homeboy_core::test_support::EnvVarGuard;

        homeboy_core::test_support::with_isolated_home(|_| {
            let _no_reuse = EnvVarGuard::set(LAB_GATE_REUSED_DEPENDENCY_ROOTS_ENV, "");
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            repository_with_dependency_manifest(&root);
            let mut gate = request(&root);
            gate.argv = vec![
                "sh".into(),
                "-c".into(),
                format!("printf '%s' \"${PREPARED_DEPENDENCY_ROOTS_ENV}\""),
            ];
            let fresh = execute_with_context(gate.clone(), &root, &lab_context()).unwrap();
            assert_eq!(fresh.report.status, AgentTaskGateStatus::Succeeded);
            assert_eq!(fresh.setup.len(), 1);
            assert_eq!(fresh.setup[0].status, DependencyHydrationStatus::Succeeded);
            let expected = vec![(root.clone(), "fixture".to_string())];
            let prepared = |receipt: &LabGateReceipt| {
                serde_json::from_str::<Vec<(PathBuf, String)>>(&receipt.report.stdout).unwrap()
            };
            assert_eq!(prepared(&fresh), expected);

            {
                let _reuse = EnvVarGuard::set(
                    LAB_GATE_REUSED_DEPENDENCY_ROOTS_ENV,
                    serde_json::to_string(&expected).unwrap(),
                );
                // Change the argv so this launches a new command, not a reused verdict.
                gate.argv[2].push_str("; test -f hydration-count");
                let reused = execute_with_context(gate, &root, &lab_context()).unwrap();
                assert_eq!(reused.report.status, AgentTaskGateStatus::Succeeded);
                assert!(reused.setup.is_empty());
                assert_eq!(prepared(&reused), expected);
                assert_eq!(
                    fs::read_to_string(root.join("hydration-count")).unwrap(),
                    "hydrated"
                );
            }

            let failed = tempfile::tempdir().unwrap();
            repository_with_dependency_install(failed.path(), "exit 7");
            let mut gate = request(failed.path());
            gate.argv = vec![
                "sh".into(),
                "-c".into(),
                format!("printf '%s' \"${PREPARED_DEPENDENCY_ROOTS_ENV}\" > hydration-count"),
            ];
            let receipt = execute_with_context(gate, failed.path(), &lab_context()).unwrap();
            assert_eq!(receipt.report.status, AgentTaskGateStatus::Unavailable);
            assert_eq!(receipt.setup.len(), 1);
            assert_eq!(receipt.setup[0].status, DependencyHydrationStatus::Failed);
            assert!(!failed.path().join("hydration-count").exists());
        });
    }

    /// With the hydration policy disabled, the runner runs no dependency
    /// setup: no install, no setup evidence, and the gate observes the
    /// unhydrated workspace.
    #[test]
    fn lab_gate_with_hydration_disabled_runs_no_dependency_setup() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().unwrap();
            repository_with_dependency_manifest(temp.path());
            let mut request = request(temp.path());
            request.environment.hydrate_dependencies = false;
            request.argv = vec![
                "sh".to_string(),
                "-c".to_string(),
                "test ! -e hydration-count".to_string(),
            ];

            let receipt = execute_with_context(request, temp.path(), &lab_context()).unwrap();

            assert_eq!(receipt.report.status, AgentTaskGateStatus::Succeeded);
            assert!(!temp.path().join("hydration-count").exists());
            assert!(receipt.setup.is_empty());
            assert!(receipt.report.setup.is_empty());
        });
    }

    /// #20633: two Lab gates of the same lockfile on one runner. The second
    /// restores the dependency tree from the runner's output cache, and both
    /// gate commands see the runner's persistent package-manager download
    /// cache, so a verify program that reinstalls on its own stays warm.
    #[test]
    fn lab_gate_receipt_splits_dependency_setup_time() {
        use homeboy_engine_primitives::phase_timing::{PhaseStatus, PhaseTimingReport};
        homeboy_core::test_support::with_isolated_home(|home| {
            let bin = tempfile::tempdir().unwrap();
            homeboy_test_support::write_executable(
                bin.path().join("fixture-install"),
                "#!/bin/sh\nif test \"$1\" = --version; then echo fixture-1; exit 0; fi\nif test -f deps/marker; then\n  test \"$FAIL_RESTORE\" != 1 && printf replayed > deps/marker\nelse\n  mkdir -p deps && printf installed > deps/marker\nfi\n",
                0o755,
            )
            .unwrap();
            let adapters = home
                .path()
                .join(".config/homeboy/extensions/dependency-adapters");
            fs::create_dir_all(&adapters).unwrap();
            fs::write(adapters.join("index.json"), r#"{"schema":"homeboy-extension/dependency-adapter-index/v1","manifests":[{"id":"fixture","ecosystem":"fixture","path":"fixture.json"}]}"#).unwrap();
            fs::write(adapters.join("fixture.json"), r#"{"schema":"homeboy-extension/dependency-adapter-manifest/v1","id":"fixture","version":1,"ecosystem":"fixture","project_signals":{"root_files":["project.json"]},"lockfile_priority":["fixture.lock"],"package_managers":[{"id":"fixture","after_restore_install":true,"download_cache":{"env":"FIXTURE_DOWNLOAD_CACHE"},"outputs":[{"path":"deps","kind":"directory"}],"selection":{"priority":1,"files":["fixture.lock"],"search":"upward"},"commands":{"install":{"command":"fixture-install","requires_lockfile":true}}}]}"#).unwrap();
            let download_cache = homeboy_core::engine::temp::runtime_tmp_root()
                .unwrap()
                .join("cache-dependency-download-66697874757265");
            let run_gate = |lockfile: &str, marker: &str, fail_restore: bool| {
                let temp = tempfile::tempdir().unwrap();
                repository(temp.path());
                fs::write(temp.path().join("project.json"), "{}").unwrap();
                fs::write(temp.path().join("fixture.lock"), lockfile).unwrap();
                fs::write(temp.path().join(".gitignore"), "/deps/\n").unwrap();
                homeboy_test_support::git::run(temp.path(), &["add", "."]);
                homeboy_test_support::git::run(temp.path(), &["commit", "-qm", "lockfile"]);
                let mut request = request(temp.path());
                request.environment.isolate_home = true;
                request.environment.variables.insert(
                    "PATH".to_string(),
                    format!("{}:/usr/bin:/bin", bin.path().display()),
                );
                if fail_restore {
                    request
                        .environment
                        .variables
                        .insert("FAIL_RESTORE".into(), "1".into());
                }
                request.argv = vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!(
                        "test \"$(cat deps/marker)\" = {marker} && test \"$FIXTURE_DOWNLOAD_CACHE\" = '{}' && \
                         python3 -c 'import os, fcntl, sys
fd = os.open(sys.argv[1], os.O_RDONLY)
try:
    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    sys.exit(0)
sys.exit(1)' \"$FIXTURE_DOWNLOAD_CACHE\" && printf gate-local > deps/marker",
                        download_cache.display()
                    ),
                ];
                execute_with_context(request, temp.path(), &lab_context()).unwrap()
            };

            use homeboy_core::deps::HydrationCacheStatus::{Hit, Miss};
            use PhaseStatus::{Failed, Ok};
            for (lockfile, expected_cache, marker, fail_restore) in [
                ("lock-v1", Miss, "installed", false),
                ("lock-v1", Hit, "replayed", false),
                ("lock-v2", Miss, "installed", false),
                ("lock-v1", Hit, "replayed", true),
            ] {
                let receipt = run_gate(lockfile, marker, fail_restore);
                assert_eq!(receipt.setup.len(), 1, "{:?}", receipt.setup);
                assert_eq!(receipt.setup[0].output_cache, Some(expected_cache));
                assert_eq!(
                    receipt.report.status,
                    if fail_restore {
                        AgentTaskGateStatus::Unavailable
                    } else {
                        AgentTaskGateStatus::Succeeded
                    },
                    "{expected_cache:?}: {}",
                    receipt.report.stderr
                );
                let timing: PhaseTimingReport =
                    serde_json::from_value(receipt.materialization.unwrap()["phase_spans"].clone())
                        .unwrap();
                let assert_phase = |id: &str, expected: Option<PhaseStatus>| {
                    let spans = timing
                        .spans
                        .iter()
                        .filter(|span| span.id == id)
                        .collect::<Vec<_>>();
                    assert_eq!(
                        spans.len(),
                        usize::from(expected.is_some()),
                        "{id}: {timing:?}"
                    );
                    if let Some(status) = expected {
                        assert_eq!(spans[0].status, status, "{id}");
                        assert!(spans[0].duration_ms.is_some(), "{id}");
                    }
                };
                let miss = expected_cache == Miss;
                assert_phase(
                    "gate.lab.materialize.dependency_hydration",
                    Some(if fail_restore { Failed } else { Ok }),
                );
                assert_phase("stage.dependency_hydration.cache_wait", Some(Ok));
                assert_phase("stage.dependency_hydration.install", miss.then_some(Ok));
                assert_phase(
                    "stage.dependency_hydration.cache_publish",
                    miss.then_some(Ok),
                );
                assert_phase(
                    "stage.dependency_hydration.cache_restore",
                    (!miss).then_some(Ok),
                );
                assert_phase(
                    "stage.dependency_hydration.after_restore",
                    (!miss).then_some(if fail_restore { Failed } else { Ok }),
                );
            }
            assert!(
                download_cache.is_dir(),
                "the download cache persists on the runner"
            );
            let idle = fs::File::open(download_cache).unwrap();
            assert!(fs4::fs_std::FileExt::try_lock_exclusive(&idle).unwrap());
        });
    }

    /// #19792: the gate's wall-clock budget starts when its process spawns.
    /// Dependency setup (and every other pre-spawn wait) never consumes it: a
    /// gate behind a setup longer than its whole budget still gets that budget,
    /// and once it runs out names its execution and pre-spawn durations and the
    /// host load at kill time.
    #[test]
    fn lab_gate_budget_starts_at_spawn_not_before_dependency_setup() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().unwrap();
            repository_with_dependency_install(
                temp.path(),
                "sleep 4; printf hydrated >> hydration-count",
            );
            let mut request = request(temp.path());
            request.timeout_seconds = 3;
            request.no_progress_timeout_seconds = 3;
            request.environment.timeout_source = Some(GateTimeoutSource::Component);
            request.argv = [
                "sh",
                "-c",
                "printf started; printf 'gate log' >&2; sleep 1.5; printf ' working'; exec sleep 10",
            ]
            .map(String::from)
            .to_vec();

            let receipt = execute_with_context(request, temp.path(), &lab_context()).unwrap();

            assert_eq!(
                receipt.setup[0].status,
                homeboy_core::deps::DependencyHydrationStatus::Succeeded
            );
            let report = &receipt.report;
            assert_eq!(report.termination, AgentTaskGateTermination::TimedOut);
            assert_eq!(
                report.stdout, "started working",
                "setup time must not shorten the gate budget: {}",
                report.stderr
            );
            assert!(report.stderr.contains("gate log"), "{}", report.stderr);
            assert!(
                report.stderr.contains("(Lab gate limit 3s from spawn; "),
                "{}",
                report.stderr
            );
            let evidence = report.failure_evidence.as_ref().unwrap();
            assert_eq!(
                evidence.classification,
                AgentTaskGateFailureClassification::ExecutionBudget
            );
            assert!(
                evidence.summary.contains("wall-clock limit of 3000 ms")
                    && evidence.summary.contains(" ms queued before spawn")
                    && evidence.summary.contains("host at kill: load"),
                "{}",
                evidence.summary
            );
            assert_eq!(evidence.stdout_tail, "started working");
            let timeout = report.timeout.as_ref().unwrap();
            assert_eq!(timeout.source, GateTimeoutSource::Component);
            assert_eq!(timeout.limit_seconds, 3);
            assert!(timeout.suggested_seconds >= 6);
            assert!(evidence
                .summary
                .contains("component agent_task.gate_timeout_seconds"));
            assert!(evidence.summary.contains(&format!(
                "--gate-timeout-seconds {}",
                timeout.suggested_seconds
            )));
        });
    }

    /// #16938: setup that spends the whole budget is the typed setup failure
    /// (never a gate run), and it names the elapsed time and the limit.
    #[test]
    fn dependency_setup_exceeding_its_own_limit_is_a_typed_setup_failure() {
        struct RunnerTransport {
            previous: Arc<dyn LabGateTransport>,
        }
        impl LabGateTransport for RunnerTransport {
            fn declared_runner(&self, command: &str) -> Result<Option<String>> {
                self.previous.declared_runner(command)
            }
            fn execute(
                &self,
                cwd: &Path,
                request: &LabGateRequest,
                supervision: Option<&GateSupervision>,
            ) -> Result<LabGateReceipt> {
                if request.runner_id != "slow-setup-runner" {
                    return self.previous.execute(cwd, request, supervision);
                }
                execute_with_context_and_resources(
                    request.clone(),
                    cwd,
                    &runner_context("slow-setup-runner"),
                    None,
                    Duration::from_secs(1),
                    false,
                )
            }
        }
        homeboy_core::test_support::with_isolated_home(|_| {
            let previous = active_transport();
            register_lab_gate_transport(Arc::new(RunnerTransport { previous }));
            let temp = tempfile::tempdir().unwrap();
            repository_with_dependency_install(temp.path(), "exec sleep 10");
            let marker = temp.path().join("gate-ran");
            let mut request = request(temp.path());
            request.runner_id = "slow-setup-runner".to_string();
            request.timeout_seconds = 30;
            request.argv = vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("touch '{}'", marker.display()),
            ];

            let report = dispatch(temp.path(), &request, None)
                .expect("a spent setup budget is unavailable, not a candidate verdict");
            assert_eq!(report.status, AgentTaskGateStatus::Unavailable);
            assert_eq!(report.setup.len(), 2);
            for outcome in &report.setup {
                assert_eq!(
                    outcome.termination,
                    homeboy_core::deps::DependencyHydrationTermination::TimedOut
                );
                assert!(
                    outcome
                        .reason
                        .starts_with("Lab dependency setup exceeded its 1s budget ("),
                    "{}",
                    outcome.reason
                );
            }
            assert!(!marker.exists(), "a spent budget never runs the gate");
            assert!(!report.non_retryable_lab_failure());
            let diagnostic = &report.lab_receipt.as_ref().unwrap()["diagnostic"];
            assert_eq!(diagnostic["details"]["step_id"], "promotion.gate_setup");
            assert_eq!(
                diagnostic["details"]["cause"]["retry_action"],
                "retry_dependency_hydration"
            );
            assert_eq!(
                diagnostic["details"]["cause"]["classification"],
                DEPENDENCY_SETUP_TIMEOUT
            );
            assert!(report.timeout.is_none());
        });
    }

    /// Dependency setup gets one warm retry and never supplies a gate verdict.
    #[test]
    fn lab_gate_retries_setup_and_materialization_before_reporting_unavailable() {
        struct FailedSetupTransport {
            previous: Arc<dyn LabGateTransport>,
            calls: Arc<std::sync::atomic::AtomicUsize>,
            clears_on_retry: bool,
            deterministic: bool,
            storage_error: Option<&'static str>,
            before_receipt: bool,
        }
        impl LabGateTransport for FailedSetupTransport {
            fn declared_runner(&self, command: &str) -> Result<Option<String>> {
                self.previous.declared_runner(command)
            }
            fn execute(
                &self,
                cwd: &Path,
                request: &LabGateRequest,
                supervision: Option<&GateSupervision>,
            ) -> Result<LabGateReceipt> {
                if request.runner_id != "setup-failure-runner" {
                    return self.previous.execute(cwd, request, supervision);
                }
                let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let recovered = self.clears_on_retry && call > 0;
                if let Some(message) = self
                    .storage_error
                    .filter(|_| self.before_receipt && !recovered)
                {
                    return Err(Error::internal_io(message.to_string(), None));
                }
                let mut report = non_execution_report(
                    request,
                    &Error::new(
                        homeboy_core::ErrorCode::DependencyStepFailed,
                        "Lab gate dependency setup failed before the gate command could run",
                        serde_json::json!({"gate_disposition":"unavailable", "stage":"dependency_setup"}),
                    ),
                );
                report.environment.lab_runner = Some(request.runner_id.clone());
                if recovered {
                    report.status = AgentTaskGateStatus::Succeeded;
                    report.stdout = "gate ran".to_string();
                }
                Ok(LabGateReceipt {
                    readiness: Some(serde_json::json!({"schema":"homeboy/lab-gate-readiness/v1", "status":"unavailable", "executed_gate":false})),
                    materialization: None,
                    artifact_ref: None,
                    schema: LAB_GATE_RECEIPT_SCHEMA.to_string(),
                    request_sha256: request.identity().unwrap(),
                    candidate: request.candidate.clone(),
                    execution_context: homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(Some("controller-run"), "setup-failure-runner", "job", "homeboy", "reservation").unwrap().evidence_record().unwrap(),
                    report,
                    setup: vec![homeboy_core::deps::DependencyHydrationOutcome {
                        schema: "homeboy/dependency-hydration-outcome/v1".to_string(),
                        workspace: "lab_gate_workspace".to_string(),
                        package_root: ".".to_string(),
                        provider_id: "fixture".to_string(),
                        command: vec!["sh".to_string(), "-c".to_string(), "exit 3".to_string()],
                        cwd: "/runner/workspaces/candidate".to_string(),
                        reason: "install_failed".to_string(),
                        download_cache: Default::default(),
                        download_auth: Default::default(),
                        install_attempts: 1,
            output_cache: None,
                        termination: if recovered { homeboy_core::deps::DependencyHydrationTermination::Completed } else if self.deterministic || self.storage_error.is_some() { homeboy_core::deps::DependencyHydrationTermination::ExitFailure } else { homeboy_core::deps::DependencyHydrationTermination::NoProgress },
                        status: if recovered { homeboy_core::deps::DependencyHydrationStatus::Succeeded } else { homeboy_core::deps::DependencyHydrationStatus::Failed },
                        exit_code: self.deterministic.then_some(3),
                        stdout: String::new(),
                        stderr: self.storage_error.unwrap_or("boom").to_string(),
                        missing_outputs: Vec::new(),
                    }],
                })
            }
        }
        homeboy_core::test_support::with_isolated_home(|_| {
            for (clears_on_retry, deterministic, storage_error, before_receipt) in [
                (false, false, None, false),
                (true, false, None, false),
                (false, true, None, false),
                (true, false, Some("npm ERR! ENOSPC"), false),
                (true, false, Some("no space left on device"), true),
                (false, false, Some("ENOSPC: no space left on device"), false),
                (false, false, Some("ENOSPC"), true),
            ] {
                let previous = active_transport();
                let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                register_lab_gate_transport(Arc::new(FailedSetupTransport {
                    previous,
                    calls: calls.clone(),
                    clears_on_retry,
                    deterministic,
                    storage_error,
                    before_receipt,
                }));
                let temp = tempfile::tempdir().unwrap();
                repository(temp.path());
                let environment = AgentTaskGateEnvironmentPolicy {
                    lab_runner: Some("setup-failure-runner".to_string()),
                    ..Default::default()
                };

                let report = run_gate_command_with_timeout(
                    temp.path(),
                    1,
                    "true",
                    AgentTaskGateVisibility::Visible,
                    AgentTaskGateRevealPolicy::FullEvidence,
                    temp.path(),
                    Duration::from_secs(30),
                    &environment,
                    &[],
                )
                .expect("setup produces a non-execution report, not candidate failure");
                let expected = if deterministic { 1 } else { 2 };
                assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), expected);
                assert_eq!(
                    report.setup.len(),
                    if before_receipt {
                        usize::from(clears_on_retry)
                    } else {
                        expected
                    }
                );
                assert_eq!(
                    report.status,
                    if clears_on_retry {
                        AgentTaskGateStatus::Succeeded
                    } else {
                        AgentTaskGateStatus::Unavailable
                    }
                );
                if clears_on_retry {
                    assert_eq!(report.stdout, "gate ran");
                } else if storage_error.is_some() {
                    assert!(!report.non_retryable_lab_failure());
                    assert_eq!(
                        report.lab_receipt.unwrap()["error_code"],
                        "storage.exhausted"
                    );
                } else {
                    let diagnostic = &report.lab_receipt.as_ref().unwrap()["diagnostic"];
                    assert_eq!(diagnostic["details"]["step_id"], "promotion.gate_setup");
                    assert_eq!(
                        diagnostic["details"]["cause"]["outcome"]["termination"],
                        if deterministic {
                            "exit_failure"
                        } else {
                            "no_progress"
                        }
                    );
                    assert_eq!(report.non_retryable_lab_failure(), deterministic);
                    assert!(report.failure_evidence.is_none());
                }
            }
        });
    }

    /// #20474: a dependency setup that cannot reach the network is retried
    /// once, then defers as retryable, names the network and reports the
    /// errno line instead of npm's leading warnings.
    #[test]
    fn network_dependency_setup_failure_retries_then_defers_as_retryable() {
        struct NetworkSetupTransport {
            previous: Arc<dyn LabGateTransport>,
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl LabGateTransport for NetworkSetupTransport {
            fn declared_runner(&self, command: &str) -> Result<Option<String>> {
                self.previous.declared_runner(command)
            }
            fn execute(
                &self,
                cwd: &Path,
                request: &LabGateRequest,
                supervision: Option<&GateSupervision>,
            ) -> Result<LabGateReceipt> {
                if request.runner_id != "network-setup-runner" {
                    return self.previous.execute(cwd, request, supervision);
                }
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let setup: homeboy_core::deps::DependencyHydrationOutcome =
                    serde_json::from_value(serde_json::json!({
                        "schema": "homeboy/dependency-hydration-outcome/v1",
                        "workspace": "lab_gate_workspace",
                        "package_root": ".",
                        "provider_id": "npm",
                        "command": ["npm", "ci"],
                        "reason": "install exited with code Some(1): npm ci",
                        "termination": "exit_failure",
                        "status": "failed",
                        "install_attempts": 1,
                        "exit_code": 1,
                        "stderr": "npm warn deprecated glob@7.2.3: Old versions of glob are not supported\nnpm error code 1\nnpm error command failed\nnpm error Error: connect ETIMEDOUT 66.6.42.251:443"
                    }))
                    .unwrap();
                let context = runner_context("network-setup-runner");
                failed_lab_gate_setup_receipt(
                    request,
                    &context,
                    vec![setup.clone()],
                    lab_dependency_setup_error(&setup),
                    None,
                )
            }
        }
        homeboy_core::test_support::with_isolated_home(|_| {
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            register_lab_gate_transport(Arc::new(NetworkSetupTransport {
                previous: active_transport(),
                calls: calls.clone(),
            }));
            let temp = tempfile::tempdir().unwrap();
            repository(temp.path());
            let environment = AgentTaskGateEnvironmentPolicy {
                lab_runner: Some("network-setup-runner".to_string()),
                ..Default::default()
            };

            let report = run_gate_command_with_timeout(
                temp.path(),
                1,
                "true",
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
                temp.path(),
                Duration::from_secs(30),
                &environment,
                &[],
            )
            .expect("setup produces a non-execution report, not candidate failure");

            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
            assert_eq!(report.status, AgentTaskGateStatus::Unavailable);
            assert!(!report.non_retryable_lab_failure());
            let cause = report.non_execution_cause().expect("typed cause");
            assert!(
                cause.contains("network failure during dependency setup")
                    && cause.contains("; retryable"),
                "{cause}"
            );
            let message = report.lab_receipt.as_ref().unwrap()["diagnostic"]["message"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(
                message.contains("`npm ci` exited with status 1 after a network failure")
                    && message
                        .ends_with("stderr: npm error Error: connect ETIMEDOUT 66.6.42.251:443"),
                "{message}"
            );
            assert!(!message.contains("npm warn"), "{message}");
        });
    }

    fn mutating_gate(root: &Path, runner_id: &str, script: &str) -> LabGateRequest {
        let mut request = request(root);
        request.runner_id = runner_id.to_string();
        request.argv = vec!["sh".to_string(), "-c".to_string(), script.to_string()];
        request
    }

    fn runner_context(
        runner_id: &str,
    ) -> homeboy_core::runner_job_execution_context::RunnerJobExecutionContext {
        homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(
            Some("controller-run"),
            runner_id,
            "job",
            "homeboy",
            "reservation",
        )
        .unwrap()
    }

    /// A transport whose `skew-runner` runs another Homeboy release.
    struct SkewedRunnerTransport {
        previous: Arc<dyn LabGateTransport>,
    }
    impl LabGateTransport for SkewedRunnerTransport {
        fn build_skew(&self, runner_id: &str) -> Result<Option<RunnerBuildSkew>> {
            if runner_id != "skew-runner" {
                return self.previous.build_skew(runner_id);
            }
            Ok(Some(RunnerBuildSkew {
                controller: "0.458.0".to_string(),
                runner: "0.457.2".to_string(),
            }))
        }
        fn execute(
            &self,
            cwd: &Path,
            request: &LabGateRequest,
            supervision: Option<&GateSupervision>,
        ) -> Result<LabGateReceipt> {
            self.previous.execute(cwd, request, supervision)
        }
    }

    fn assert_version_skew(error: &Error) {
        assert_eq!(error.code, homeboy_core::ErrorCode::RunnerVersionSkew);
        for expected in [
            "0.458.0",
            "0.457.2",
            "homeboy runner refresh-homeboy skew-runner",
            "homeboy upgrade",
        ] {
            assert!(error.message.contains(expected), "{}", error.message);
        }
    }

    /// #17856: a runner on another Homeboy release whose receipt binds the
    /// request ran this gate, and its evidence counts. #17761: when the
    /// binding fails, the skew is named as the cause instead of
    /// `gate.receipt ... not bound`.
    #[test]
    fn skewed_runner_receipt_counts_when_bound_and_names_the_skew_when_not() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().unwrap();
            repository(temp.path());
            let mut request = request(temp.path());
            request.runner_id = "skew-runner".to_string();
            request.argv = vec!["true".to_string()];
            let receipt =
                execute_with_context(request.clone(), temp.path(), &runner_context("skew-runner"))
                    .unwrap();
            let previous = active_transport();
            register_lab_gate_transport(Arc::new(SkewedRunnerTransport { previous }));

            request
                .verify_receipt(&receipt)
                .expect("a bound receipt counts");
            let mut unbound = receipt.clone();
            unbound.request_sha256 = "another-release-request".to_string();
            assert_version_skew(&request.verify_receipt(&unbound).unwrap_err());
        });
    }

    /// #20078: a base branch that receives a release commit after the
    /// candidate was fingerprinted does not change what the gate sees when the
    /// workspace comes from the pinned candidate, and a workspace that is not
    /// the candidate is refused with both commit SHAs named.
    #[test]
    fn materialized_workspace_is_judged_against_the_pinned_candidate() {
        enum Workspace {
            PinnedCheckout,
            AdvancedBase,
            UncommittedEdit,
        }
        let release = |root: &Path| {
            fs::write(root.join("Cargo.toml"), "version = \"0.2.0\"\n").unwrap();
            fs::write(root.join("Cargo.lock"), "lock 0.2.0\n").unwrap();
            homeboy_test_support::git::run(root, &["add", "."]);
            homeboy_test_support::git::run(root, &["commit", "-qm", "release: v0.2.0"]);
        };
        for (workspace, differing_paths, head_moves) in [
            (Workspace::PinnedCheckout, None, false),
            (
                Workspace::AdvancedBase,
                Some(vec!["Cargo.lock", "Cargo.toml"]),
                true,
            ),
            (
                Workspace::UncommittedEdit,
                Some(vec!["candidate.txt"]),
                false,
            ),
        ] {
            homeboy_core::test_support::with_isolated_home(|_| {
                let temp = tempfile::tempdir().unwrap();
                let root = temp.path();
                repository(root);
                let request = request(root);
                let AgentTaskPromotionCandidate::Git { fingerprint } = &request.candidate else {
                    panic!("Git candidate");
                };
                let checkout;
                let gate_root = match workspace {
                    Workspace::PinnedCheckout => {
                        release(root);
                        checkout = request.pinned_candidate_checkout(root).unwrap();
                        checkout.root().to_path_buf()
                    }
                    Workspace::AdvancedBase => {
                        release(root);
                        root.to_path_buf()
                    }
                    Workspace::UncommittedEdit => {
                        fs::write(root.join("candidate.txt"), "edited\n").unwrap();
                        root.to_path_buf()
                    }
                };
                let result = request.verify_materialized_candidate(&gate_root);
                let Some(paths) = differing_paths.clone() else {
                    result.expect("the pinned candidate verifies");
                    return;
                };
                let error = result.expect_err("a workspace that is not the candidate");
                let workspace_head = homeboy_core::git::run_git(
                    &gate_root,
                    &["rev-parse", "HEAD"],
                    "workspace head",
                )
                .unwrap()
                .trim()
                .to_string();
                assert_eq!(workspace_head != fingerprint.head, head_moves);
                for sha in [&fingerprint.head, &workspace_head] {
                    assert!(error.message.contains(sha.as_str()), "{}", error.message);
                }
                assert_eq!(error.details["expected_head"], fingerprint.head.as_str());
                assert_eq!(error.details["actual_head"], workspace_head.as_str());
                assert_eq!(error.details["differing_paths"], serde_json::json!(paths));
                assert_eq!(error.retryable, Some(true));
            });
        }
    }

    #[test]
    fn pre_run_candidate_mismatch_refuses_execution_and_names_changed_paths() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().unwrap();
            repository(temp.path());
            let marker_dir = tempfile::tempdir().unwrap();
            let marker = marker_dir.path().join("gate-ran");
            let request =
                mutating_gate(temp.path(), "lab", &format!("touch '{}'", marker.display()));
            fs::remove_file(temp.path().join("candidate.txt")).unwrap();
            fs::create_dir_all(temp.path().join("plugins/example/tests")).unwrap();
            fs::write(temp.path().join("plugins/example/tests/new.txt"), "new").unwrap();

            let error = execute_with_context(request, temp.path(), &lab_context()).unwrap_err();

            assert_eq!(
                error.details["differing_paths"],
                serde_json::json!(["candidate.txt", "plugins/example/tests/new.txt"])
            );
            assert_ne!(error.details["expected_tree"], error.details["actual_tree"]);
            assert!(error
                .message
                .contains("differs from the controller candidate"));
            // The runner never judged the candidate: a retryable
            // materialization fault, never a validation verdict (#20079).
            assert_eq!(
                error.code,
                homeboy_core::ErrorCode::RunnerLabTransportFailure
            );
            assert_eq!(error.retryable, Some(true));
            assert_eq!(error.details["stage"], "candidate_materialization");
            assert!(is_lab_gate_transport_failure(&error));
            assert!(
                !marker.exists(),
                "a mismatched workspace never runs the gate"
            );
        });
    }

    #[test]
    fn agent_task_gate_restores_generated_paths() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            repository(root);
            fs::create_dir(root.join("dist")).unwrap();
            fs::create_dir(root.join("src")).unwrap();
            fs::write(
                root.join(".gitattributes"),
                "dist/x.mjs linguist-generated\n",
            )
            .unwrap();
            fs::write(root.join("dist/x.mjs"), "committed bundle").unwrap();
            fs::write(root.join("src/a.ts"), "committed source").unwrap();
            homeboy_test_support::git::run(root, &["add", "."]);
            homeboy_test_support::git::run(root, &["commit", "-m", "bundle and source"]);

            for (script, status, differing) in [
                (
                    "printf rebuilt > dist/x.mjs; git add dist/x.mjs",
                    AgentTaskGateStatus::Succeeded,
                    vec![],
                ),
                (
                    "printf rebuilt > dist/x.mjs; exit 3",
                    AgentTaskGateStatus::Failed,
                    vec![],
                ),
                (
                    "printf rebuilt > dist/x.mjs; printf changed > src/a.ts",
                    AgentTaskGateStatus::Failed,
                    vec!["src/a.ts"],
                ),
            ] {
                let mut request = request(root);
                request.argv[2] = script.into();
                let receipt = execute_with_context(request, root, &lab_context()).unwrap();
                assert_eq!(receipt.report.status, status);
                let mutation = receipt.report.workspace_mutation.unwrap();
                assert_eq!(mutation.generated_paths_restored, ["dist/x.mjs"]);
                assert_eq!(mutation.differing_paths, differing);
                assert_eq!(
                    fs::read(root.join("dist/x.mjs")).unwrap(),
                    b"committed bundle"
                );
                assert_eq!(
                    homeboy_core::git::run_git(root, &["show", ":dist/x.mjs"], "read index")
                        .unwrap(),
                    "committed bundle"
                );
                if status == AgentTaskGateStatus::Failed && differing.is_empty() {
                    assert_eq!(receipt.report.exit_code, 3);
                }
                if !differing.is_empty() {
                    let evidence = receipt.report.failure_evidence.unwrap();
                    assert!(evidence.agent_feedback.contains("src/a.ts"));
                    assert!(!evidence.agent_feedback.contains("dist/x.mjs"));
                }
            }
        });
    }

    /// The controller accepts the bound mutation receipt as an executed,
    /// failed gate rather than a transport/non-execution report.
    #[test]
    fn controller_dispatch_reports_workspace_mutation_as_a_failed_gate() {
        homeboy_core::test_support::with_isolated_home(|_| {
            for exit in [0, 3] {
                let (_, report) = tampered_dispatch(
                    &format!("printf executed; printf 'gate log' >&2; printf rebuilt > candidate.txt; exit {exit}"),
                    "ran",
                );

                assert_eq!(report.status, AgentTaskGateStatus::Failed, "exit {exit}");
                assert_eq!(report.exit_code, exit);
                assert_eq!(report.termination, AgentTaskGateTermination::Completed);
                assert_eq!(report.stdout, "executed");
                assert!(report
                    .stderr
                    .starts_with("the gate modified tracked files: candidate.txt"));
                assert!(report.stderr.ends_with("gate log"));
                let mutation = report.workspace_mutation.as_ref().unwrap();
                assert_eq!(mutation.differing_paths, ["candidate.txt"]);
                assert_ne!(mutation.expected_tree, mutation.actual_tree);
                assert!(mutation.path_comparison_error.is_none());
                let evidence = report.failure_evidence.as_ref().unwrap();
                assert_eq!(evidence.exit_code, exit);
                assert_eq!(
                    evidence.classification,
                    AgentTaskGateFailureClassification::CandidateCode
                );
                assert!(evidence.agent_feedback.contains("candidate.txt"));
                assert!(evidence.stderr_tail.contains("modified tracked files"));
                assert_eq!(
                    report.lab_receipt.as_ref().unwrap()["schema"],
                    LAB_GATE_RECEIPT_SCHEMA
                );
                assert_eq!(report.step.status, PlanStepStatus::Failed);
                assert_eq!(
                    HomeboyGateResult::from(report).status,
                    HomeboyGateStatus::Failed
                );
            }
        });
    }

    /// A runner that executes the real gate on its own clone, then lets the
    /// test break the wrapper the way production Lab infrastructure can.
    struct TamperingRunnerTransport {
        previous: Arc<dyn LabGateTransport>,
    }
    impl LabGateTransport for TamperingRunnerTransport {
        fn declared_runner(&self, command: &str) -> Result<Option<String>> {
            self.previous.declared_runner(command)
        }
        fn execute(
            &self,
            cwd: &Path,
            request: &LabGateRequest,
            supervision: Option<&GateSupervision>,
        ) -> Result<LabGateReceipt> {
            let Some(mode) = request.runner_id.strip_prefix("tamper-") else {
                return self.previous.execute(cwd, request, supervision);
            };
            match mode {
                "admission" => {
                    return Err(Error::new(
                        homeboy_core::ErrorCode::RunnerLabTransportFailure,
                        "Lab gate runner admission is stale or unavailable",
                        serde_json::json!({"gate_disposition":"unavailable", "stage":"admission"}),
                    ))
                }
                "terminal-wait" => {
                    return Err(Error::internal_unexpected("daemon job observation ended"))
                }
                _ => {}
            }
            let runner = tempfile::tempdir().unwrap();
            homeboy_test_support::git::run(
                &std::env::current_dir().unwrap(),
                &[
                    "clone",
                    "-q",
                    &cwd.to_string_lossy(),
                    &runner.path().to_string_lossy(),
                ],
            );
            let mut receipt = execute_with_context(
                request.clone(),
                runner.path(),
                &runner_context(&request.runner_id),
            )?;
            match mode {
                // gate-execute exited 1 with a failed report its command never produced.
                "causeless-exit" => receipt.report.status = AgentTaskGateStatus::Failed,
                // A runner that predates structured lint findings.
                "stale-runner" => {
                    let evidence = receipt.report.failure_evidence.as_mut().unwrap();
                    evidence.failed_tests.clear();
                    evidence.agent_feedback = "Fix the gate.".to_string();
                }
                "unbound-receipt" => {
                    receipt.candidate = AgentTaskPromotionCandidate::NonGit {
                        disposition: "foreign".to_string(),
                    }
                }
                _ => {}
            }
            Ok(receipt)
        }
    }

    fn tampered_dispatch(script: &str, mode: &str) -> (LabGateRequest, AgentTaskGateReport) {
        let previous = active_transport();
        register_lab_gate_transport(Arc::new(TamperingRunnerTransport { previous }));
        let temp = tempfile::tempdir().unwrap();
        repository(temp.path());
        let request = mutating_gate(temp.path(), &format!("tamper-{mode}"), script);
        let report = dispatch(temp.path(), &request, None).unwrap();
        (request, report)
    }

    /// #21228: a gate that declares its failure final on the runner is not
    /// dispatched to the Lab a second time.
    #[test]
    fn lab_gate_that_declares_its_failure_final_is_dispatched_once() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let previous = active_transport();
            register_lab_gate_transport(Arc::new(TamperingRunnerTransport { previous }));
            let temp = tempfile::tempdir().unwrap();
            repository(temp.path());
            let runs = tempfile::NamedTempFile::new().unwrap();
            for (declaration, expected_runs) in
                [("true", 2), ("echo homeboy-gate-verdict final", 1)]
            {
                fs::write(runs.path(), "").unwrap();
                let report = run_gate_command_with_supervision(
                    temp.path(),
                    1,
                    &format!(
                        "echo run >> '{}'; {declaration}; exit 1",
                        runs.path().display()
                    ),
                    AgentTaskGateVisibility::Visible,
                    AgentTaskGateRevealPolicy::FullEvidence,
                    None,
                    None,
                    &AgentTaskGateEnvironmentPolicy {
                        lab_runner: Some("tamper-ran".to_string()),
                        ..Default::default()
                    },
                    &[],
                )
                .unwrap();
                assert_eq!(report.status, AgentTaskGateStatus::Failed, "{report:?}");
                assert_eq!(report.verdict_final, expected_runs == 1);
                assert_eq!(
                    report.lab_receipt.as_ref().unwrap()["schema"],
                    LAB_GATE_RECEIPT_SCHEMA
                );
                let ran = fs::read_to_string(runs.path()).unwrap().lines().count();
                assert_eq!(ran, expected_runs, "{declaration}");
            }
        });
    }

    /// #20313: a Lab-offloaded lint gate's findings are retained on the
    /// controller from the runner content the receipt carried back, even when
    /// the runner itself did not parse them, and reach status, evidence and
    /// the gate-fix excerpt with the exit code and output tail.
    #[test]
    fn lab_lint_gate_findings_are_retained_from_runner_content() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let stdout = crate::agent_task_gate::review_lint_failure_stdout();
            let script = format!("printf '%s' '{stdout}'; printf 'lint failed' >&2; exit 1");
            let (request, report) = tampered_dispatch(&script, "stale-runner");
            assert_eq!(report.status, AgentTaskGateStatus::Failed);
            assert_eq!(report.exit_code, 1);
            let evidence = report.failure_evidence.as_ref().unwrap();
            assert_eq!(evidence.exit_code, 1);
            assert_eq!(evidence.command, request.label);
            assert!(evidence.stderr_tail.contains("lint failed"));
            assert_eq!(evidence.failed_tests.len(), 3, "{evidence:?}");
            assert!(evidence
                .agent_feedback
                .contains("inc/Core/Steps.php:141 [phpstan] function.alreadyNarrowedType"));

            let gate = serde_json::to_value(&report).unwrap();
            let promotion = serde_json::json!({"deterministic_gates": [gate.clone()]});
            let failure =
                crate::agent_task_service::gate_failure_projection(&promotion, None).unwrap();
            assert_eq!(failure["exit_code"], 1);
            assert_eq!(
                failure["failed_tests"][0],
                "assets/js/editor.js:12 [eslint] jsdoc/require-param"
            );
            let excerpt =
                super::super::failure_excerpt::gate_failure_excerpt_from_value(&gate).unwrap();
            assert!(excerpt.contains("exit code: 1"), "{excerpt}");
            assert!(excerpt.contains("failed tests (3):"), "{excerpt}");
            assert!(excerpt.contains(
                "inc/Abilities/Flow.php:88 [phpcs] WordPress.Security.EscapeOutput.OutputNotEscaped"
            ));
            assert!(excerpt.contains("All output should be run through an escaping function."));
            assert!(excerpt.contains("output tail:"), "{excerpt}");
        });
    }

    /// #17649: admission, terminal-wait, unbound receipts and a failed report
    /// no command produced are retryable `unavailable`, naming stage and cause.
    #[test]
    fn lab_infrastructure_failures_are_unavailable_with_stage_and_cause() {
        homeboy_core::test_support::with_isolated_home(|_| {
            for (mode, stage, code) in [
                ("admission", "admission", "runner.lab_transport_failure"),
                ("terminal-wait", "transport", "internal.unexpected"),
                (
                    "unbound-receipt",
                    "receipt_verification",
                    "validation.invalid_argument",
                ),
                ("causeless-exit", "gate_execute", "internal.unexpected"),
            ] {
                let (_, report) = tampered_dispatch("printf 'gate passed\\n' >&2", mode);

                assert_eq!(report.status, AgentTaskGateStatus::Unavailable, "{mode}");
                assert!(report.failure_evidence.is_none(), "{mode}");
                let receipt = report.lab_receipt.as_ref().unwrap();
                assert_eq!(receipt["executed"], false, "{mode}");
                assert_eq!(receipt["stage"], stage, "{mode}");
                assert_eq!(receipt["error_code"], code, "{mode}");
                assert_eq!(receipt["retryable"], true, "{mode}");
                assert_eq!(
                    HomeboyGateResult::from(report.clone()).status,
                    HomeboyGateStatus::Blocked,
                    "{mode}"
                );
                if mode == "causeless-exit" {
                    assert!(receipt["diagnostic"]["details"]["stderr_tail"]
                        .as_str()
                        .unwrap()
                        .contains("gate passed"));
                }
            }
        });
    }

    /// #17649: every non-passing receipt gives gate-execute a typed cause for
    /// its non-zero exit: the failed command, the non-execution stage, or
    /// `internal` with the stderr tail.
    #[test]
    fn gate_execute_never_exits_non_zero_without_a_typed_cause() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().unwrap();
            repository(temp.path());
            let passed =
                execute_with_context(request(temp.path()), temp.path(), &lab_context()).unwrap();
            assert_eq!(gate_execute_failure(&passed), None);

            let failing = mutating_gate(temp.path(), "lab", "printf 'boom\\n' >&2; exit 4");
            let failed = execute_with_context(failing, temp.path(), &lab_context()).unwrap();
            let failure = gate_execute_failure(&failed).unwrap();
            assert_eq!(failure["code"], "gate.failed");
            assert_eq!(failure["details"]["exit_code"], 4);
            assert!(failure["details"]["command"]
                .as_str()
                .unwrap()
                .contains("exit 4"));
            assert!(failure["stderr_tail"].as_str().unwrap().contains("boom"));

            let mut causeless = failed.clone();
            causeless.report.exit_code = 0;
            let failure = gate_execute_failure(&causeless).unwrap();
            assert_eq!(failure["code"], "internal.unexpected");
            assert_eq!(failure["details"]["stage"], "gate_execute");
            assert!(failure["stderr_tail"].as_str().unwrap().contains("boom"));

            let setup = tempfile::tempdir().unwrap();
            repository_with_dependency_install(setup.path(), "echo install broke >&2; exit 1");
            let unavailable =
                execute_with_context(request(setup.path()), setup.path(), &lab_context()).unwrap();
            assert_eq!(unavailable.report.status, AgentTaskGateStatus::Unavailable);
            let failure = gate_execute_failure(&unavailable).unwrap();
            assert_eq!(failure["code"], "dependency_step_failed");
            assert_eq!(failure["details"]["stage"], "dependency_setup");
            assert!(!failure["message"].as_str().unwrap().is_empty());
        });
    }

    /// #20440: Lab preflight from a non-Git directory (for example a Cook
    /// whose repository resolved to the controller's invocation directory) is
    /// refused at admission, naming the workspace, and carries the marker
    /// recovery reads to classify it as not recoverable. Neither a transport
    /// round trip nor a runner is needed to reach that verdict.
    #[test]
    fn lab_preflight_refuses_a_non_git_workspace_as_typed_admission_error() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let workspace = tempfile::tempdir().unwrap();
            let error = preflight(
                workspace.path(),
                "unreachable-runner",
                &AgentTaskGateEnvironmentPolicy::default(),
                &[],
                &[],
                Duration::from_secs(30),
            )
            .expect_err("a non-Git workspace cannot be gated in the Lab");
            assert_eq!(error.code.as_str(), "validation.invalid_argument");
            assert_eq!(error.retryable, Some(false));
            assert_eq!(error.details["field"], "gate.candidate");
            assert_eq!(
                error.details[NON_GIT_GATE_CANDIDATE_DETAIL],
                "not_a_git_worktree"
            );
            assert!(error
                .message
                .contains(&workspace.path().display().to_string()));
            assert!(error.message.contains("--repo <checkout path>"));

            let pinned = request(workspace.path())
                .pinned_candidate_checkout(workspace.path())
                .err()
                .expect("a non-Git candidate cannot be pinned");
            assert_eq!(
                pinned.details[NON_GIT_GATE_CANDIDATE_DETAIL],
                "not_a_git_worktree"
            );
        });
    }
}
