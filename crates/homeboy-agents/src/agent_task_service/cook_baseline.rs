//! Agent-task cook follow-up baseline materialization.
//!
//! Extracted from `cook.rs`: the process-local machinery that materializes the
//! git baseline a cook retry runs against. `CookFollowUpBaseline` owns a
//! detached `git worktree` (cleaned up in its `Drop`), `DerivedCookBaselineCapability`
//! is the non-serializable controller-validated authority derived from it, and
//! `materialize_initial_candidate_baseline`/`materialize_follow_up_baseline_in_root`
//! build them from a source root or a prior promotion.

use homeboy_core::git::run_git_trimmed;
use homeboy_core::git::run_git_trimmed_with_env;

use crate::agent_task_gate::{
    AgentTaskGatePackageArtifactProvenance, AgentTaskGateReport, BaselinePolicy, VerifyGateOptions,
};
use homeboy_core::observation::store::{
    coordination::{ExpectedRevision, RecordWrite},
    ObservationStore,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

use crate::agent_task_gate::{
    failure_fingerprint, run_declared_test_with_timeout, run_gate_command_with_timeout,
    AgentTaskGateBaselineComparison, AgentTaskGateDifferentialResult,
    AgentTaskGateFailureAttribution, AgentTaskGateFailureOrigin, AgentTaskGateInvocation,
    AgentTaskGateStatus, AgentTaskGateVisibility,
};
use crate::agent_task_promotion::AgentTaskPromotionReport;
use crate::agent_task_scheduler::AgentTaskPlan;
use homeboy_core::{Error, Result};

/// A cook-owned detached checkout turns the already-promoted dirty candidate
/// into a clean commit before the scheduler creates its normal attempt checkout.
pub(crate) struct CookFollowUpBaseline {
    source_root: Option<PathBuf>,
    _lease: std::fs::File,
    pub(crate) path: PathBuf,
    pub(crate) capability: DerivedCookBaselineCapability,
}

pub(crate) fn cook_attempt_harvest_context(
    harvest_context: &crate::agent_task_scheduler::HarvestExecutionContext,
) -> crate::agent_task_scheduler::HarvestExecutionContext {
    harvest_context.clone()
}

/// Process-local authority for one materialized cook retry baseline. It is not
/// serializable and never enters a request, environment, or durable record.
pub struct DerivedCookBaselineCapability {
    canonical_path: PathBuf,
    commit: String,
    tree: String,
    source_run_id: String,
    source_task_id: String,
    bound_task_id: String,
    parent_snapshot: Option<Value>,
    preexisting_candidate: bool,
    baseline_admission: Option<Value>,
}

impl DerivedCookBaselineCapability {
    pub fn canonical_path(&self) -> &std::path::Path {
        &self.canonical_path
    }

    pub(crate) fn commit(&self) -> &str {
        &self.commit
    }

    pub(crate) fn tree(&self) -> &str {
        &self.tree
    }

    pub(crate) fn bound_task_id(&self) -> &str {
        &self.bound_task_id
    }

    pub(crate) fn parent_snapshot(&self) -> Option<&Value> {
        self.parent_snapshot.as_ref()
    }

    /// Evidence derived from the controller-validated capability. It is not
    /// authorization for remote workspace or snapshot verification.
    pub fn verified_baseline_provenance(&self) -> Value {
        serde_json::json!({
            "source_run_id": self.source_run_id,
            "source_task_id": self.source_task_id,
            "bound_task_id": self.bound_task_id,
            "baseline_commit": self.commit,
            "baseline_tree": self.tree,
            "parent_snapshot_identity": self.parent_snapshot.as_ref().and_then(|snapshot| {
                snapshot
                    .get("workspace_snapshot_identity")
                    .cloned()
                    .or_else(|| snapshot.get("identity").cloned())
            }),
            "preexisting_candidate": self.preexisting_candidate,
            "baseline_admission": self.baseline_admission,
        })
    }
}

impl CookFollowUpBaseline {
    pub(crate) fn capability(&self) -> &DerivedCookBaselineCapability {
        &self.capability
    }

    /// Transfer cleanup to the lifecycle that owns the persisted plan.
    pub(crate) fn preserve_for_retry(mut self) {
        self.source_root.take();
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn test_derived_cook_baseline_capability(
    path: PathBuf,
    commit: String,
    tree: String,
    task_id: &str,
    parent_snapshot: Option<Value>,
) -> DerivedCookBaselineCapability {
    DerivedCookBaselineCapability {
        canonical_path: path
            .canonicalize()
            .expect("test baseline path canonicalizes"),
        commit,
        tree,
        source_run_id: "test-source-run".to_string(),
        source_task_id: task_id.to_string(),
        bound_task_id: task_id.to_string(),
        parent_snapshot,
        preexisting_candidate: false,
        baseline_admission: None,
    }
}

/// Materialize a Cook-declared dirty candidate in a detached checkout before
/// provider dispatch. The caller workspace is never staged, reset, or edited.
pub(crate) fn materialize_initial_candidate_baseline(
    plan: &AgentTaskPlan,
    source_root: Option<&std::path::Path>,
    source_run_id: &str,
) -> Result<Option<CookFollowUpBaseline>> {
    let Some(source_root) = source_root else {
        return Ok(None);
    };
    let status = run_git_trimmed(
        source_root,
        &["status", "--porcelain", "--untracked-files=all"],
    )?;
    if status.is_empty() {
        return Ok(None);
    }
    let task_id = plan
        .tasks
        .first()
        .map(|task| task.task_id.as_str())
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "plan.tasks",
                "Cook cannot adopt a dirty candidate without a provider task",
                None,
                None,
            )
        })?;
    if plan.tasks.len() != 1 {
        return Err(Error::validation_invalid_argument(
            "plan.tasks",
            "Cook can adopt a pre-existing candidate only for a single provider task",
            None,
            Some(vec![
                "Run one Cook task per dirty candidate workspace.".to_string()
            ]),
        ));
    }
    let gate_feedback =
        plan.tasks[0].metadata["cook_loop"]["kind"] == "deterministic-gate-feedback";
    if gate_feedback {
        crate::agent_task_candidate_tree::validate_gate_feedback_candidate_baseline(
            source_root,
            &plan.tasks[0].inputs["cook_loop"],
        )?;
    }
    let base = run_git_trimmed(source_root, &["rev-parse", "HEAD"])?;
    let index = homeboy_core::git::private_index(source_root)?;
    let index_path = index.path().display().to_string();
    run_git_trimmed_with_env(
        source_root,
        &["read-tree", &base],
        &[("GIT_INDEX_FILE".into(), index_path.clone())],
    )?;
    run_git_trimmed_with_env(
        source_root,
        &["add", "--all"],
        &[("GIT_INDEX_FILE".into(), index_path.clone())],
    )?;
    let tree = run_git_trimmed_with_env(
        source_root,
        &["write-tree"],
        &[("GIT_INDEX_FILE".into(), index_path.clone())],
    )?;
    let commit = run_git_trimmed_with_env(
        source_root,
        &[
            "-c",
            "user.name=Homeboy",
            "-c",
            "user.email=homeboy@localhost",
            "commit-tree",
            &tree,
            "-p",
            &base,
            "-m",
            "homeboy: Cook pre-existing candidate baseline",
        ],
        &[("GIT_INDEX_FILE".into(), index_path.clone())],
    )?;
    // A Cook baseline is a full `git worktree` checkout of the candidate tree.
    // Placing it in `std::env::temp_dir()` put a whole working tree outside
    // every cleanup surface -- no owner record, no pin, no run binding, and
    // invisible to the retained-storage report -- and broke outright on a
    // `noexec` `/tmp` (#11128). The artifact root is the volume the operator
    // already sized for run bytes.
    let parent = homeboy_core::artifacts::root()?.join("cook-baseline");
    std::fs::create_dir_all(&parent).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("create Cook candidate baseline directory".to_string()),
        )
    })?;
    let path = parent.join(format!("baseline-{}", uuid::Uuid::new_v4()));
    let path_string = path.display().to_string();
    run_git_trimmed(
        source_root,
        &["worktree", "add", "--detach", &path_string, &commit],
    )?;
    let canonical_path = path.canonicalize().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("canonicalize Cook candidate baseline".to_string()),
        )
    })?;
    Ok(Some(CookFollowUpBaseline {
        source_root: Some(source_root.to_path_buf()),
        _lease: homeboy_core::worktree::cook_baselines::hold_cook_baseline(&path)?,
        path,
        capability: DerivedCookBaselineCapability {
            canonical_path,
            commit,
            tree,
            source_run_id: source_run_id.to_string(),
            source_task_id: task_id.to_string(),
            bound_task_id: task_id.to_string(),
            parent_snapshot: None,
            // A gate retry adopts an authenticated failed candidate, not an
            // initial user-supplied dirty workspace. Lab uses this distinction
            // to admit the clean derived checkout for the bound retry task.
            preexisting_candidate: !gate_feedback,
            baseline_admission: None,
        },
    }))
}

impl Drop for CookFollowUpBaseline {
    fn drop(&mut self) {
        if let Some(source) = &self.source_root {
            let _ = homeboy_core::worktree::remove_linked_checkout(source, &self.path, true, None);
        }
    }
}

pub(crate) fn materialize_follow_up_baseline_in_root(
    promotion: &AgentTaskPromotionReport,
    artifact_root: &std::path::Path,
    source_run_id: &str,
    bound_task_id: &str,
) -> Result<CookFollowUpBaseline> {
    materialize_follow_up_baseline_at(
        promotion,
        Some(artifact_root),
        None,
        source_run_id,
        bound_task_id,
    )
}

/// Replay unresolved failed gates against the immutable verified base. This is
/// controller work, not provider remediation: callers persist the resulting
/// promotion before evaluating Cook feedback.
fn replay_gate_policy(
    environment: &crate::agent_task_gate::AgentTaskGateEnvironment,
    component_id: Option<&str>,
) -> crate::agent_task_gate::AgentTaskGateEnvironmentPolicy {
    let mut policy = environment.replay_policy();
    policy.admitted_component_id = component_id.map(str::to_string);
    policy
}

// Older observations lack structured test completeness and stable identities.
const BASELINE_RECORDS: &str = "cook-gate-baseline-v3";

#[derive(Serialize, Deserialize)]
struct BaselineFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    exit_code: i32,
    status: AgentTaskGateStatus,
    failure_fingerprint: String,
    #[serde(default)]
    failure_records: Vec<String>,
    #[serde(default)]
    incomplete_test_failures: bool,
    #[serde(default)]
    complete_test_failures: bool,
    package_artifacts: Vec<AgentTaskGatePackageArtifactProvenance>,
    #[serde(default)]
    output_tail: String,
    #[serde(default)]
    mutation_summary: Option<String>,
    #[serde(default)]
    invalid_declaration: bool,
}

impl BaselineFacts {
    fn from_gate(gate: &AgentTaskGateReport) -> Self {
        let complete_test_failures = gate.complete_structured_test_failures();
        Self {
            run_id: None,
            exit_code: gate.exit_code,
            status: gate.status,
            failure_fingerprint: failure_fingerprint(
                gate.exit_code,
                &gate.stdout,
                &gate.stderr,
                gate.failure_evidence
                    .as_ref()
                    .map(|e| e.diagnostics.as_slice())
                    .unwrap_or_default(),
            ),
            incomplete_test_failures: gate.status == AgentTaskGateStatus::Failed
                && gate.structured_test_failure_count().is_some()
                && !complete_test_failures,
            complete_test_failures,
            failure_records: if complete_test_failures {
                let mut records = homeboy_core::extension::test::failure_digest::parse_test_failure_digest(&gate.stderr)
                    .into_iter()
                    .map(|test| format!("test:{}", test.id))
                    .collect::<Vec<_>>();
                records.sort();
                records
            } else {
                let mut records =
                    crate::agent_task_gate::failure_records(&gate.stdout, &gate.stderr);
                if let Some(evidence) = &gate.failure_evidence {
                    // Output parsing already records libtest failures as
                    // `test:<id>`; structured evidence for the same test must
                    // not count it twice.
                    let structured = evidence
                        .failed_tests
                        .iter()
                        .filter(|test| !records.contains(&format!("test:{}", test.id)))
                        .map(|test| format!("{test:?}"))
                        .collect::<Vec<_>>();
                    records.extend(structured);
                }
                records.sort();
                records.dedup();
                records
            },
            package_artifacts: gate.environment.package_artifacts.clone(),
            mutation_summary: super::gate_failure::workspace_mutation_summary(&serde_json::json!({
                "id": gate.id,
                "visibility": gate.visibility,
                "workspace_mutation": gate.workspace_mutation,
            })),
            invalid_declaration: gate.failure_evidence.as_ref().is_some_and(|evidence| {
                evidence.classification == crate::agent_task_gate::AgentTaskGateFailureClassification::GateDeclaration
            }),
            output_tail: {
                let tail: String = format!("{}\n{}", gate.stdout, gate.stderr)
                    .chars()
                    .rev()
                    .take(4096)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                match &gate.failure_evidence {
                    Some(evidence) if gate.exit_code == 124 => format!("{}\n{tail}", evidence.summary),
                    _ => tail,
                }
            },
        }
    }

    fn failure_identities(&self) -> Vec<String> {
        if self.failure_records.is_empty() {
            vec![self.failure_fingerprint.clone()]
        } else {
            self.failure_records.clone()
        }
    }

    fn comparable(&self) -> bool {
        self.exit_code != 124
            && matches!(
                self.status,
                AgentTaskGateStatus::Succeeded | AgentTaskGateStatus::Failed
            )
    }

    fn apply(&self, gate: &mut AgentTaskGateReport, base_sha: &str, diagnostic: Option<String>) {
        self.apply_candidate(
            gate,
            base_sha,
            diagnostic,
            &Self::from_gate(gate),
            Vec::new(),
            false,
        );
    }

    fn apply_candidate(
        &self,
        gate: &mut AgentTaskGateReport,
        base_sha: &str,
        diagnostic: Option<String>,
        candidate: &Self,
        flaky: Vec<String>,
        reproduced_named: bool,
    ) {
        let inherited: Vec<_> = candidate
            .failure_records
            .iter()
            .filter(|record| self.failure_records.contains(record))
            .cloned()
            .collect();
        let new: Vec<_> = candidate
            .failure_records
            .iter()
            .filter(|record| !self.failure_records.contains(record))
            .cloned()
            .collect();
        // Opaque gates have only an exit-status contract. Do not attribute an
        // already-red host or toolchain to the candidate based on output text.
        // That excuse applies only when neither run named its failures: a
        // candidate that names failures the baseline cannot account for (or
        // a baseline that names failures the candidate replaced with opaque
        // output) is not a reproduction of the baseline breakage. The base
        // and head fingerprints are still recorded as inheritance evidence.
        let opaque = self.failure_records.is_empty() && candidate.failure_records.is_empty();
        let base_failures = self.failure_identities();
        let head_failures = candidate.failure_identities();
        let inherited = if opaque {
            head_failures.clone()
        } else {
            inherited
        };
        let new = if candidate.failure_records.is_empty() && !opaque {
            head_failures.clone()
        } else {
            new
        };
        let comparable_records =
            !self.failure_records.is_empty() && !candidate.failure_records.is_empty();
        let matches = gate.status == AgentTaskGateStatus::Failed
            && !self.incomplete_test_failures
            && !candidate.incomplete_test_failures
            && (!candidate.complete_test_failures || self.complete_test_failures)
            && !candidate.invalid_declaration
            && !self.invalid_declaration
            && ((self.status == AgentTaskGateStatus::Failed
                && (opaque || (comparable_records && new.is_empty())))
                || (reproduced_named && new.is_empty()));
        let mutation = self
            .mutation_summary
            .as_ref()
            .map(|summary| format!("workspace mutation: {summary}\n"))
            .unwrap_or_default();
        let diagnostic = Some(format!("{mutation}{}; inherited failures: {:?}; new failures: {:?}; flaky failures: {:?}; base failures: {:?}; base output tail: {}",
            diagnostic.unwrap_or_default(), inherited, new, flaky, self.failure_records, self.output_tail));
        gate.baseline_comparison = Some(AgentTaskGateBaselineComparison {
            base_ref: base_sha.to_string(),
            exit_code: self.exit_code,
            failure_fingerprint: self.failure_fingerprint.clone(),
            matches_candidate_failure: matches,
            result: if matches {
                AgentTaskGateDifferentialResult::BaselineRed
            } else {
                AgentTaskGateDifferentialResult::CandidateRegression
            },
            diagnostic,
            failure_attribution: (gate.status == AgentTaskGateStatus::Failed).then(|| {
                AgentTaskGateFailureAttribution {
                    classification: if matches {
                        AgentTaskGateFailureOrigin::GateAlreadyRedOnBaseline
                    } else {
                        AgentTaskGateFailureOrigin::CandidateBrokeGate
                    },
                    base_failures,
                    head_failures,
                    inherited_failures: inherited,
                    new_failures: new,
                    flaky_failures: flaky,
                }
            }),
        });
        if matches {
            gate.accept_inherited_failure();
        }
    }
}

/// Execute exactly one comparison probe under the recorded invocation contract.
fn replay_comparison_gate(
    gate: &AgentTaskGateReport,
    workspace: &std::path::Path,
    index: usize,
    timeout: std::time::Duration,
    component_id: Option<&str>,
) -> Result<AgentTaskGateReport> {
    let run_dir = homeboy_core::engine::run_dir::RunDir::create()?;
    let result = (|| {
        let runtime = homeboy_core::engine::invocation::InvocationGuard::acquire(
            &run_dir,
            &homeboy_core::engine::invocation::InvocationRequirements::default(),
        )?;
        let artifacts = gate
            .environment
            .package_artifact_replay_requirements()
            .ok_or_else(|| {
                Error::internal_unexpected("comparison probe has no package artifact contract")
            })?;
        let policy = replay_gate_policy(&gate.environment, component_id);
        let replay = match gate.invocation()? {
            AgentTaskGateInvocation::LegacyShell { command, .. } => run_gate_command_with_timeout(
                workspace,
                index,
                &command,
                gate.visibility,
                gate.reveal_policy,
                &runtime.context().tmp_dir,
                timeout,
                &policy,
                &artifacts,
            ),
            AgentTaskGateInvocation::DeclaredTest { plan } => run_declared_test_with_timeout(
                workspace,
                index,
                &plan,
                gate.visibility,
                gate.reveal_policy,
                &runtime.context().tmp_dir,
                &policy,
                &artifacts,
            ),
        }?;
        if replay.invocation()?.identity_digest()? != gate.invocation()?.identity_digest()?
            || replay.environment.package_artifacts != gate.environment.package_artifacts
        {
            return Err(Error::internal_unexpected(
                "comparison probe changed gate inputs",
            ));
        }
        Ok(replay)
    })();
    run_dir.finish(result.is_ok());
    result
}

/// Only retry verification for observed flakes, not failures that merely
/// occurred alongside a flaky test or have no comparable failure identity.
pub(crate) fn promotion_blocked_only_by_known_flakes(report: &AgentTaskPromotionReport) -> bool {
    let mut blocking = report.finalization_blocking_gates().peekable();
    blocking.peek().is_some() && blocking.all(gate_failed_only_on_known_flakes)
}

fn gate_failed_only_on_known_flakes(gate: &AgentTaskGateReport) -> bool {
    if gate.status != AgentTaskGateStatus::Failed
        || gate.termination != crate::agent_task_gate::AgentTaskGateTermination::Completed
    {
        return false;
    }
    let Some(attribution) = gate
        .baseline_comparison
        .as_ref()
        .and_then(|comparison| comparison.failure_attribution.as_ref())
        .filter(|attribution| !attribution.flaky_failures.is_empty())
    else {
        return false;
    };
    let observed = BaselineFacts::from_gate(gate).failure_records;
    !observed.is_empty()
        && observed.iter().all(|failure| {
            failure.starts_with("test:") && attribution.flaky_failures.contains(failure)
        })
}

fn refine_gate_comparison(
    baseline: &BaselineFacts,
    gate: &mut AgentTaskGateReport,
    candidate_retry: &AgentTaskGateReport,
    mut baseline_second: BaselineFacts,
    base_sha: &str,
) {
    let candidate = BaselineFacts::from_gate(gate);
    let candidate_second = BaselineFacts::from_gate(candidate_retry);
    if !candidate_second.comparable() || !baseline_second.comparable() {
        if let Some(comparison) = &mut gate.baseline_comparison {
            comparison.result = AgentTaskGateDifferentialResult::Inconclusive;
            comparison.failure_attribution = None;
            comparison.diagnostic =
                Some("bounded flake replay did not produce comparable results".to_string());
        }
        return;
    }
    let mut flaky = Vec::new();
    for (first, second) in [
        (
            &candidate.failure_records,
            &candidate_second.failure_records,
        ),
        (&baseline.failure_records, &baseline_second.failure_records),
    ] {
        flaky.extend(
            first
                .iter()
                .filter(|failure| !second.contains(failure))
                .cloned(),
        );
        flaky.extend(
            second
                .iter()
                .filter(|failure| !first.contains(failure))
                .cloned(),
        );
    }
    flaky.sort();
    flaky.dedup();
    // An outright recovery is a passing gate, but retain the original failure
    // evidence and an explicit receipt: never silently turn red into green.
    if candidate_retry.status == AgentTaskGateStatus::Succeeded {
        let evidence = gate.failure_evidence.clone();
        let mut recovered = candidate_retry.clone();
        recovered.flaky = evidence;
        recovered.baseline_comparison = Some(AgentTaskGateBaselineComparison {
            base_ref: base_sha.to_string(),
            exit_code: baseline.exit_code,
            failure_fingerprint: baseline.failure_fingerprint.clone(),
            matches_candidate_failure: false,
            result: AgentTaskGateDifferentialResult::CandidateImprovement,
            diagnostic: Some(
                "candidate passed bounded comparison replay; flaky-passing gate".to_string(),
            ),
            failure_attribution: Some(AgentTaskGateFailureAttribution {
                classification: AgentTaskGateFailureOrigin::GateAlreadyRedOnBaseline,
                base_failures: baseline.failure_identities(),
                head_failures: Vec::new(),
                inherited_failures: Vec::new(),
                new_failures: Vec::new(),
                flaky_failures: flaky,
            }),
        });
        *gate = recovered;
        return;
    }
    // Do not excuse a named/opaque mismatch. A failed run with no identities
    // cannot establish that a named failure disappeared.
    let named = !candidate.incomplete_test_failures
        && !candidate_second.incomplete_test_failures
        && !baseline.incomplete_test_failures
        && !baseline_second.incomplete_test_failures
        && !candidate.failure_records.is_empty()
        && !candidate_second.failure_records.is_empty()
        && (!baseline.failure_records.is_empty()
            || !baseline_second.failure_records.is_empty()
            || (baseline.status == AgentTaskGateStatus::Succeeded
                && baseline_second.status == AgentTaskGateStatus::Succeeded));
    if !named {
        if let Some(attribution) = gate
            .baseline_comparison
            .as_mut()
            .and_then(|comparison| comparison.failure_attribution.as_mut())
        {
            attribution.flaky_failures = flaky;
        }
        return;
    }
    let mut stable_candidate = candidate;
    stable_candidate
        .failure_records
        .retain(|failure| candidate_second.failure_records.contains(failure));
    baseline_second
        .failure_records
        .extend(baseline.failure_records.iter().cloned());
    baseline_second.failure_records.sort();
    baseline_second.failure_records.dedup();
    baseline_second.complete_test_failures |= baseline.complete_test_failures;
    baseline_second.apply_candidate(
        gate,
        base_sha,
        Some("bounded two-sided flake comparison".to_string()),
        &stable_candidate,
        flaky,
        true,
    );
}

/// Repository identity for base observation cache keys. The Cook's source
/// worktree path is unique per Cook on a Lab host, so keying on it made every
/// concurrent Cook on the same base pay for its own full base run (#18833).
/// The admitted component, else the repository's origin, names the code under
/// test; the component's repository-relative path keeps package roots apart.
fn base_observation_identity(
    root: &std::path::Path,
    workspace: &std::path::Path,
    component: Option<&str>,
) -> Value {
    let repository = match component {
        Some(component) => serde_json::json!({ "component": component }),
        None => match run_git_trimmed(root, &["config", "--get", "remote.origin.url"]) {
            Ok(origin) if !origin.is_empty() => serde_json::json!({ "origin": origin }),
            _ => {
                serde_json::json!({ "root": homeboy_core::git::git_common_dir(root, None).unwrap_or_else(|_| root.to_path_buf()) })
            }
        },
    };
    let relative = workspace
        .strip_prefix(root)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| workspace.display().to_string());
    serde_json::json!({ "repository": repository, "workspace": relative })
}

/// Cache key for one base admission. Gate input sources are keyed on content
/// identity: each Cook snapshots its inputs under its own admission directory,
/// so the snapshot path would give identical gates a different key per Cook
/// and rerun the whole base observation (#19670). A gate's label names it for
/// reviewers and never changes its verdict.
fn base_admission_key(
    identity: &Value,
    base_sha: &str,
    gates: &crate::agent_task_gate::VerifyGateOptions,
) -> String {
    let mut gates = gates.clone();
    for source in &mut gates.input_sources {
        source.path = None;
        source.label = None;
    }
    // An admission that ran an empty gate is not evidence of a skip.
    let empty_gates = admission_commands(&gates)
        .enumerate()
        .filter_map(|(index, (command, visibility))| {
            gates
                .gate_empty_on_base(command, visibility, Some(base_sha))
                .then_some(index)
        })
        .collect::<Vec<_>>();
    let inputs = if empty_gates.is_empty() {
        serde_json::json!([identity, base_sha, gates])
    } else {
        serde_json::json!([identity, base_sha, gates, empty_gates])
    };
    format!(
        "admission-{:x}",
        Sha256::digest(inputs.to_string().as_bytes())
    )
}

/// Observe declared gates on the base, recording empty differential gates
/// without executing them. The cache includes placement and
/// gate inputs, not just the SHA, so hosts never share verdicts. It keys on
/// repository identity rather than the per-Cook worktree path, so concurrent
/// Cooks on one component and base share a single base run under the
/// admission lock.
///
/// A red base stops provider work unless the admission policy can defer its
/// named failures to candidate comparison.
#[cfg(test)]
pub(crate) fn admit_base_gates(
    options: &super::cook::CookRequest,
    store: &ObservationStore,
    base_sha: &str,
) -> Result<Value> {
    let Some(root) = options.workspace.source_worktree_path.as_deref() else {
        return Ok(serde_json::json!([]));
    };
    admit_base_gates_observed(options, root, store, base_sha, std::sync::Arc::new(|_| {}))
}

/// Check the Cook's base and report what admission is doing to `progress`:
/// which gate runs on which runner, or which Cook holds the base-gate lock
/// this admission is waiting on (#19554). A running gate's live status adds
/// its `lab-gate-…` run and whether Lab admission still queues it (#20225).
/// Progress is observation only; it never changes which gates run or how the
/// locks are taken.
pub(super) fn admit_base_gates_observed(
    options: &super::cook::CookRequest,
    root: &std::path::Path,
    store: &ObservationStore,
    base_sha: &str,
    progress: std::sync::Arc<dyn Fn(Value) + Send + Sync>,
) -> Result<Value> {
    let gates = &options.gates;
    observe_base_gates(
        root,
        gates,
        &options.finalization.base,
        base_sha,
        store,
        BaseGateLockHolder {
            cook_id: &options.identity.cook_id,
            run_id: &options.identity.initial_run_id,
        },
        progress,
        true,
    )
}

pub(super) fn has_base_gates(gates: &VerifyGateOptions) -> bool {
    gates.test_execution_plan.is_some() || admission_commands(gates).next().is_some()
}

fn admission_commands(
    gates: &VerifyGateOptions,
) -> impl Iterator<Item = (&String, AgentTaskGateVisibility)> {
    gates
        .verify
        .iter()
        // Repros already ran before dispatch; benches compare base and candidate themselves.
        .filter(|command| crate::agent_task_gate::base_explainable(command, &gates.repro))
        .map(|command| (command, AgentTaskGateVisibility::Visible))
        .chain(
            gates
                .private_verify
                .iter()
                .map(|command| (command, AgentTaskGateVisibility::Private)),
        )
}

pub(super) fn base_admission_commands(gates: &VerifyGateOptions) -> impl Iterator<Item = &String> {
    admission_commands(gates).filter_map(|(command, visibility)| {
        (!gates.gate_empty_on_base(command, visibility, None)).then_some(command)
    })
}

/// Red base evidence for a gate that has a base prerequisite.
pub(crate) fn red_base_prerequisite(gate: &Value) -> bool {
    gate["status"] == "baseline_red" && gate["baseline_policy"] != "require-pass"
}

pub(super) fn baseline_red_reason(
    gate: &Value,
    base_sha: &str,
    policy: BaselinePolicy,
) -> Option<String> {
    if !red_base_prerequisite(gate)
        || (policy == BaselinePolicy::NewFailuresOnly && gate["complete_test_failures"] == true)
    {
        return None;
    }
    let command = baseline_failure_name(gate);
    let error = baseline_failure_error(gate);
    let exit_code = gate["facts"]["exit_code"].as_i64().unwrap_or(1);
    Some(format!(
        "baseline red: {command} on {base_sha} (exit {exit_code}): {}",
        error.as_deref().unwrap_or("no output available")
    ))
}

fn first_output_line(output: &str) -> Option<&str> {
    output.lines().map(str::trim).find(|line| !line.is_empty())
}

pub(crate) fn baseline_failure_name(gate: &Value) -> &str {
    gate["failing_statement"]
        .as_str()
        .or_else(|| gate["command"].as_str())
        .or_else(|| gate["label"].as_str())
        .or_else(|| gate["gate"].as_str())
        .unwrap_or("gate")
}

pub(crate) fn baseline_failure_error(gate: &Value) -> Option<String> {
    let ids = gate["failing_tests"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    let error = if ids.is_empty() {
        gate["first_error_line"]
            .as_str()
            .or_else(|| gate["summary_line"].as_str())
            .map(str::to_owned)
    } else {
        Some(format!("failing tests: {}", ids.join(", ")))
    };
    if gate["incomplete_test_failures"] == true {
        let missing = "could not identify all failing tests from structured results";
        return Some(
            error.map_or_else(|| missing.to_owned(), |error| format!("{missing}; {error}")),
        );
    }
    error.or_else(|| {
        let tail = gate["facts"]["output_tail"].as_str()?;
        super::gate_failure::gate_notification_error(tail)
            .or_else(|| first_output_line(tail).map(str::to_owned))
    })
}

fn admission_identity(
    root: &std::path::Path,
    component: Option<&str>,
    cook_id: &str,
    base_branch: &str,
) -> Value {
    serde_json::json!([
        crate::agent_task_gate::preflight_reuse::baseline_scope(cook_id),
        base_observation_identity(root, root, component),
        base_branch,
    ])
}

fn admission_environment(
    gates: &VerifyGateOptions,
    base_branch: &str,
    base_sha: &str,
) -> crate::agent_task_gate::AgentTaskGateEnvironmentPolicy {
    let mut environment = gates.gate_environment.clone();
    environment.base_ref = Some(crate::agent_task_gate::AgentTaskGateBaseRef {
        branch: base_branch.to_string(),
        sha: base_sha.to_string(),
    })
    .filter(|base| !base.branch.trim().is_empty());
    environment
}

fn admission_gate_key(
    identity: &Value,
    base_sha: &str,
    gates: &VerifyGateOptions,
    environment: &crate::agent_task_gate::AgentTaskGateEnvironmentPolicy,
    command: Option<&String>,
    visible: bool,
) -> String {
    let mut input = serde_json::json!([
        identity,
        base_sha,
        command,
        gates.linked_components,
        if command.is_none() {
            gates.test_execution_plan.as_ref()
        } else {
            None
        },
        environment,
        gates.gate_package_artifacts,
        gates.gate_diagnostic_sidecars,
        gates.gate_timeout_seconds,
        gates.gate_no_progress_timeout_seconds,
        gates.gate_heartbeat_interval_seconds,
        visible,
        gates.private_gate_reveal,
    ]);
    if let Some(policy) =
        gates.gate_baseline_override(command.filter(|_| visible).map(String::as_str))
    {
        input
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!(policy));
    }
    if command.is_some_and(|command| crate::agent_task_gate::is_component_review_test(command)) {
        // Fixed-budget test observations cannot admit or refuse a gate with
        // the new derived deadline, even when its outer budget is unchanged.
        input
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!("derived-review-test-budget"));
    }
    format!(
        "gate-admission-{:x}",
        Sha256::digest(input.to_string().as_bytes())
    )
}

pub(super) fn workflow_red_base(
    options: &super::cook::CookRequest,
    lifecycle: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    resolve_base: impl FnOnce(&super::cook::CookRequest) -> Option<String>,
) -> Result<Option<(Value, String)>> {
    if crate::agent_task_gate::preflight_reuse::workflow_instance(&options.identity.cook_id)
        .is_none()
        || !has_base_gates(&options.gates)
    {
        return Ok(None);
    }
    let (Some(root), Some(base_sha)) = (
        options.workspace.source_worktree_path.as_deref(),
        resolve_base(options),
    ) else {
        return Ok(None);
    };
    let gates = &options.gates;
    let branch = &options.finalization.base;
    let environment = admission_environment(gates, branch, &base_sha);
    let identity = admission_identity(
        root,
        environment.admitted_component_id.as_deref(),
        &options.identity.cook_id,
        branch,
    );
    let store = lifecycle.open_observation_initialized()?;
    let commands = admission_commands(gates)
        .filter(|(command, visibility)| {
            !gates.gate_empty_on_base(command, *visibility, Some(&base_sha))
        })
        .map(|(command, visibility)| {
            (
                Some(command),
                visibility == AgentTaskGateVisibility::Visible,
            )
        })
        .chain(gates.test_execution_plan.iter().map(|_| (None, true)));
    for (command, visible) in commands {
        let key = admission_gate_key(&identity, &base_sha, gates, &environment, command, visible);
        if let Some(record) = store.coordination_record(BASELINE_RECORDS, &key)? {
            if let Some(reason) =
                baseline_red_reason(&record.payload, &base_sha, gates.baseline_policy)
            {
                return Ok(Some((record.payload, reason)));
            }
        }
    }
    Ok(None)
}

fn observe_base_gates(
    root: &std::path::Path,
    gates: &VerifyGateOptions,
    base_branch: &str,
    base_sha: &str,
    store: &ObservationStore,
    holder: BaseGateLockHolder<'_>,
    progress_handle: std::sync::Arc<dyn Fn(Value) + Send + Sync>,
    stop_on_red: bool,
) -> Result<Value> {
    let live_gate = std::sync::Arc::new(std::sync::Mutex::new(None::<(Value, Value)>));
    let progress = progress_handle.as_ref();
    if !has_base_gates(gates) {
        return Ok(serde_json::json!([]));
    }
    let environment = admission_environment(gates, base_branch, base_sha);
    let component = environment.admitted_component_id.as_deref();
    let identity = admission_identity(root, component, holder.cook_id, base_branch);
    let key = base_admission_key(&identity, base_sha, gates);
    let declared: Vec<_> = admission_commands(gates).collect();
    let gate_count = declared.len() + usize::from(gates.test_execution_plan.is_some());
    let report_skip = |gate: &Value| {
        progress(serde_json::json!({
            "scope": "gate", "gate_index": gate["gate_index"], "gate_count": gate_count,
            "command": gate["label"].as_str().or_else(|| gate["command"].as_str()),
            "state": "skipped", "reason": gate["reason"],
        }));
    };
    let report_cached_skips = |results: &Value| {
        for gate in results.as_array().into_iter().flatten() {
            if gate["status"] == "skipped" {
                report_skip(gate);
            }
        }
    };
    // Completed admissions are immutable. A warm hit needs neither a lock nor
    // a base checkout. On a miss, recheck after taking the lock so concurrent
    // Cooks don't both pay for the same base observation.
    if let Some(record) = store.coordination_record(BASELINE_RECORDS, &key)? {
        report_cached_skips(&record.payload);
        return Ok(record.payload);
    }
    let lock_root = baseline_lock_root(store)?;
    std::fs::create_dir_all(&lock_root)
        .map_err(|error| Error::internal_unexpected(error.to_string()))?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_root.join(&key))
        .map_err(|error| Error::internal_unexpected(error.to_string()))?;
    lock_base_gate_observed(
        &lock,
        &lock_root.join(&key),
        &holder,
        serde_json::json!({"scope": "admission"}),
        progress,
    )?;
    if let Some(record) = store.coordination_record(BASELINE_RECORDS, &key)? {
        report_cached_skips(&record.payload);
        return Ok(record.payload);
    }
    let mut supervision = gates.declared_supervision();
    supervision.on_spawn = std::sync::Arc::new({
        let live_gate = live_gate.clone();
        let progress = progress_handle.clone();
        let on_spawn = supervision.on_spawn.clone();
        move |pid, command| {
            on_spawn(pid, command)?;
            if let Some((gate, reported)) = live_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
            {
                reported["state"] = serde_json::json!("running");
                let mut update = gate.clone();
                update["state"] = serde_json::json!("running");
                progress(update);
            }
            Ok(())
        }
    });
    supervision.on_heartbeat = std::sync::Arc::new({
        let live_gate = live_gate.clone();
        let progress = progress_handle.clone();
        move |status| {
            let mut slot = live_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((gate, reported)) = slot.as_mut() {
                let observed = serde_json::json!({
                    "state": if status.admission_wait.is_some() { "queued" } else if status.command_started { "running" } else { "preparing" },
                    "lab_run_id": status.lab_run_id,
                    "runner_job_id": status.runner_job_id,
                    "waiting_for": status.admission_wait.as_ref().map(|wait| &wait.waiting_for),
                });
                if observed != *reported {
                    let mut update = gate.clone();
                    for (key, value) in observed.as_object().into_iter().flatten() {
                        update[key] = value.clone();
                    }
                    *reported = observed;
                    progress(update);
                }
            }
            Ok(())
        }
    });
    let empty: Vec<_> = declared
        .iter()
        .map(|(command, visibility)| gates.gate_empty_on_base(command, *visibility, Some(base_sha)))
        .collect();
    let needs_checkout = gates.test_execution_plan.is_some() || empty.contains(&false);
    let results = crate::agent_task_promotion::with_gate_supervision(supervision, || {
        let observe = |base: &std::path::Path| {
            // Linked worktrees still sit at their base before dispatch, so
            // their candidate paths are the base paths too (#20274).
            let commands: Vec<_> = declared
                .iter()
                .zip(&empty)
                .map(|((command, _), empty)| {
                    (!empty).then(|| {
                        let command = command.replace(
                            crate::agent_task_gate::lint_scope::COOK_BASE_SHA_PLACEHOLDER,
                            base_sha,
                        );
                        match gates.linked_components.as_ref() {
                            Some(linked) => linked.bind_placeholders(&command, base),
                            None => command,
                        }
                    })
                })
                .collect();
            let mut timing = homeboy_engine_primitives::phase_timing::PhaseTimer::current();
            if needs_checkout {
                let hydration_commands: Vec<_> = commands.iter().flatten().cloned().collect();
                timing.time_live("stage.baseline_gate_admission.hydration", || {
                    hydrate_base_gate_workspace(
                        base,
                        &environment,
                        component,
                        &hydration_commands,
                        gates.gate_timeout(),
                    )
                })?;
            }
            let mut results = Vec::new();
            let mut stopped = false;
            for index in 0..gate_count {
                let declaration = declared.get(index).map(|(command, _)| *command);
                let visible = declared
                    .get(index)
                    .is_none_or(|(_, visibility)| *visibility == AgentTaskGateVisibility::Visible);
                let display_command = if visible {
                    declaration
                        .map(String::as_str)
                        .unwrap_or("declared test execution plan")
                } else {
                    "private gate"
                };
                let label = visible
                    .then(|| {
                        crate::agent_task_gate::gate_label(display_command, &gates.input_sources)
                    })
                    .flatten();
                let gate_id = format!("gate-{}", index + 1);
                if empty.get(index) == Some(&true) {
                    let observation = serde_json::json!({
                        "gate": gate_id, "gate_index": index + 1,
                        "label": label, "base_sha": base_sha,
                        "command": display_command, "status": "skipped", "reason": "empty_on_base",
                    });
                    report_skip(&observation);
                    results.push(observation);
                    continue;
                }
                if stopped {
                    continue;
                }
                let observation_key = admission_gate_key(
                    &identity,
                    base_sha,
                    gates,
                    &environment,
                    declaration,
                    visible,
                );
                let gate_lock = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(lock_root.join(&observation_key))
                    .map_err(|error| Error::internal_unexpected(error.to_string()))?;
                let command = commands.get(index).and_then(Option::as_ref);
                let runner_id = environment.lab_runner.clone().or_else(|| {
                    command.and_then(|command| {
                        crate::agent_task_gate::placement::declared_runner(command)
                            .ok()
                            .flatten()
                            .filter(|runner| !runner.is_empty())
                    })
                });
                let gate = serde_json::json!({
                    "scope": "gate",
                    "gate_index": index + 1,
                    "gate_count": gate_count,
                    "command": display_command,
                    "runner_id": runner_id,
                });
                lock_base_gate_observed(
                    &gate_lock,
                    &lock_root.join(&observation_key),
                    &holder,
                    gate.clone(),
                    progress,
                )?;
                if let Some(record) =
                    store.coordination_record(BASELINE_RECORDS, &observation_key)?
                {
                    let mut reused = gate;
                    reused["state"] = serde_json::json!("reused");
                    progress(reused);
                    stopped = stop_on_red
                        && baseline_red_reason(&record.payload, base_sha, gates.baseline_policy)
                            .is_some();
                    results.push(record.payload);
                    continue;
                }
                let mut preparing = gate;
                preparing["state"] = serde_json::json!("preparing");
                preparing["since"] = serde_json::json!(base_gate_now());
                progress(preparing.clone());
                *live_gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((
                    preparing,
                    serde_json::json!({
                        "state": "preparing", "lab_run_id": null,
                        "runner_job_id": null, "waiting_for": null,
                    }),
                ));
                let run_dir = homeboy_core::engine::run_dir::RunDir::create()?;
                let started = std::time::Instant::now();
                let result = timing.time(
                    format!("stage.baseline_gate_admission.gate.{}", index + 1),
                    || {
                        let runtime = homeboy_core::engine::invocation::InvocationGuard::acquire(
                            &run_dir,
                            &homeboy_core::engine::invocation::InvocationRequirements::default(),
                        )?;
                        let visibility = if visible {
                            crate::agent_task_gate::AgentTaskGateVisibility::Visible
                        } else {
                            crate::agent_task_gate::AgentTaskGateVisibility::Private
                        };
                        if let Some(command) = command {
                            run_gate_command_with_timeout(
                                base,
                                index + 1,
                                command,
                                visibility,
                                gates.private_gate_reveal,
                                &runtime.context().tmp_dir,
                                gates.gate_timeout(),
                                &environment,
                                &gates.gate_package_artifacts,
                            )
                        } else {
                            run_declared_test_with_timeout(
                                base,
                                index + 1,
                                gates.test_execution_plan.as_ref().unwrap(),
                                visibility,
                                gates.private_gate_reveal,
                                &runtime.context().tmp_dir,
                                &environment,
                                &gates.gate_package_artifacts,
                            )
                        }
                    },
                );
                run_dir.finish(result.is_ok());
                *live_gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                let gate = result?;
                if let Some(error) = gate.lab_dependency_hydration_error() {
                    return Err(error);
                }
                let mut facts = BaselineFacts::from_gate(&gate);
                facts.run_id = Some(format!("baseline-{}", uuid::Uuid::new_v4()));
                let payload = serde_json::to_value(&facts)
                    .map_err(|error| Error::internal_unexpected(error.to_string()))?;
                if facts.comparable() {
                    let gate_key = baseline_record_key(&gate, base_sha)?;
                    store.put_coordination_record(
                        BASELINE_RECORDS,
                        &gate_key,
                        ExpectedRevision::Absent,
                        RecordWrite {
                            state: "comparable",
                            payload: &payload,
                            expires_at_ms: None,
                        },
                    )?;
                }
                let red = gate.status == AgentTaskGateStatus::Failed
                    && !gate.environment_unavailable()
                    && gate.termination
                        == crate::agent_task_gate::AgentTaskGateTermination::Completed;
                let reveal_output = visible
                    || gates.private_gate_reveal
                        == crate::agent_task_gate::AgentTaskGateRevealPolicy::FullEvidence;
                let mut observation = serde_json::json!({
                    "gate": gate_id,
                    "label": label,
                    "base_sha": base_sha,
                    "command": if declaration.is_none() { gate.command.join(" ") } else { display_command.to_owned() },
                    "status": if red { "baseline_red" } else if gate.status == AgentTaskGateStatus::Succeeded { "passed" } else { "inconclusive" },
                    "duration_ms": started.elapsed().as_millis(),
                    "summary_line": if reveal_output && gate.status != AgentTaskGateStatus::Succeeded {
                        first_output_line(&gate.stderr).or_else(|| first_output_line(&gate.stdout))
                    } else { None },
                    "facts": if reveal_output { payload } else { serde_json::json!({"exit_code": gate.exit_code}) },
                });
                if let Some(policy) = gates
                    .gate_baseline_override(declaration.filter(|_| visible).map(String::as_str))
                {
                    observation["baseline_policy"] = serde_json::json!(policy);
                }
                if red {
                    observation["complete_test_failures"] = serde_json::json!(
                        !facts.invalid_declaration
                            && facts.mutation_summary.is_none()
                            && facts.complete_test_failures
                    );
                    observation["incomplete_test_failures"] = serde_json::json!(
                        facts.incomplete_test_failures
                            || (facts.failure_records.is_empty()
                                && (command.is_none()
                                    || command.map(String::as_str).is_some_and(
                                        crate::agent_task_gate::is_component_review_test
                                    )))
                    );
                }
                if red && reveal_output {
                    observation["failing_tests"] = serde_json::json!(gate
                        .failure_evidence
                        .iter()
                        .flat_map(|evidence| &evidence.failed_tests)
                        .map(|test| &test.id)
                        .collect::<Vec<_>>());
                    observation["failing_statement"] = serde_json::json!(gate.failing_statement);
                    observation["first_error_line"] =
                        serde_json::json!(super::gate_failure::recognized_gate_error(&format!(
                            "{}\n{}",
                            gate.stdout, gate.stderr
                        )));
                }
                // Cache the reference with the verdict so sibling Cooks can
                // inspect the original execution without rerunning the gate.
                if reveal_output && store.get_run(holder.run_id)?.is_some() {
                    match crate::agent_task_lifecycle::gate_logs::retain_log(
                        store,
                        holder.run_id,
                        "baseline_gate_admission",
                        index,
                        &gate_id,
                        [&gate.stdout, &gate.stderr],
                        gate.capture.stdout.truncated || gate.capture.stderr.truncated,
                    ) {
                        Ok(reference) => {
                            observation["log_artifact_ref"] = serde_json::json!(reference)
                        }
                        Err(error) => homeboy_core::log_status!(
                            "agent-task",
                            "could not retain base gate log: {error}"
                        ),
                    }
                }
                if observation["status"] == "inconclusive" {
                    results.push(observation);
                    continue;
                }
                store.put_coordination_record(
                    BASELINE_RECORDS,
                    &observation_key,
                    ExpectedRevision::Absent,
                    RecordWrite {
                        state: "observed",
                        payload: &observation,
                        expires_at_ms: None,
                    },
                )?;
                stopped = stop_on_red
                    && baseline_red_reason(&observation, base_sha, gates.baseline_policy).is_some();
                results.push(observation);
            }
            Ok(Value::Array(results))
        };
        if needs_checkout {
            with_detached_base_checkout(root, base_sha, observe)
        } else {
            observe(root)
        }
    })?;
    if results
        .as_array()
        .is_some_and(|gates| gates.iter().all(|gate| gate["status"] != "inconclusive"))
    {
        store.put_coordination_record(
            BASELINE_RECORDS,
            &key,
            ExpectedRevision::Absent,
            RecordWrite {
                state: "observed",
                payload: &results,
                expires_at_ms: None,
            },
        )?;
    }
    Ok(results)
}

/// Run the declared gate set once on `base_sha` in a throwaway checkout,
/// before any provider work (#16888). The checkout carries
/// `origin/<base_branch>` at the base, as every gate checkout does. Repro and
/// bench gates are excluded, as in base admission: they are expected to
/// differ on base. A blocking red gate returns an error naming the gate and
/// its last output line; otherwise each observation retains its own verdict
/// and duration.
pub fn check_gates_on_base(
    repository_root: &std::path::Path,
    gates: &VerifyGateOptions,
    base_branch: &str,
    base_sha: &str,
) -> Result<Value> {
    let check_id = format!("base-check-{}", uuid::Uuid::new_v4());
    let observations = observe_base_gates(
        repository_root,
        gates,
        base_branch,
        base_sha,
        &ObservationStore::open_initialized_for_lifecycle()?,
        BaseGateLockHolder {
            cook_id: &check_id,
            run_id: &check_id,
        },
        std::sync::Arc::new(|_| {}),
        true,
    )?;
    let mut results = Vec::new();
    for gate in observations.as_array().into_iter().flatten() {
        let id = gate["gate"].as_str().unwrap_or("gate");
        let refusal = if baseline_red_reason(gate, base_sha, gates.baseline_policy).is_some() {
            let last_line = gate["facts"]["output_tail"]
                .as_str()
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .rfind(|line| !line.is_empty())
                .unwrap_or("no output");
            Some(format!("gate {id} is red on base {base_sha}: {last_line}"))
        } else if gate["status"] == "inconclusive" {
            Some(format!(
                "gate {id} did not produce a verdict on base {base_sha}"
            ))
        } else {
            None
        };
        if let Some(message) = refusal {
            let mut error = Error::validation_invalid_argument("verify", message, None, None)
                .with_hint("Fix the gate so it passes on base, or declare an acceptance gate with --verify-require-pass (or --repro when it must fail on base).");
            error.details["base_gate"] = serde_json::json!({
                "gate": id, "base": base_branch, "base_sha": base_sha,
                "exit_code": gate["facts"]["exit_code"], "duration_ms": gate["duration_ms"],
            });
            return Err(error);
        }
        let mut result = serde_json::json!({
            "gate": gate["gate"], "status": gate["status"], "duration_ms": gate["duration_ms"],
            "failing_tests": gate["failing_tests"], "baseline_policy": gate["baseline_policy"],
        });
        if let Some(reason) = gate.get("reason") {
            result["reason"] = reason.clone();
        }
        results.push(result);
    }
    Ok(serde_json::json!({ "base": base_branch, "base_sha": base_sha, "gates": results }))
}

/// Preview all base-comparable gates without writing to Cook's lifecycle store.
pub fn preview_gates_on_base(
    root: &std::path::Path,
    gates: &VerifyGateOptions,
    branch: &str,
    prepared_sha: Option<&str>,
    local_sha: impl FnOnce() -> Result<String>,
) -> Result<Value> {
    let scratch =
        tempfile::tempdir().map_err(|error| Error::internal_io(error.to_string(), None))?;
    let origin = homeboy_core::git::output_optional(root, &["remote", "get-url", "origin"]);
    let (repository, sha) = if let Some(origin) = origin {
        let graph = super::cook_workspace::isolated_cook_base_repository(root, origin.trim())?;
        let sha = match prepared_sha {
            Some(sha) => {
                super::cook_workspace::materialize_prepared_cook_base(graph.path(), branch, sha)?
            }
            None => homeboy_core::worktree::convergence::retry_fetch(|| {
                crate::agent_task_promotion::capture_declared_base(graph.path(), Some(branch))
            })?
            .map(|base| base.sha)
            .map_or_else(local_sha, Ok)?,
        };
        (Some(graph), sha)
    } else {
        (
            None,
            prepared_sha.map(str::to_owned).map_or_else(local_sha, Ok)?,
        )
    };
    let observations = observe_base_gates(
        repository.as_ref().map_or(root, |graph| graph.path()),
        gates,
        branch,
        &sha,
        &ObservationStore::open_initialized_at(scratch.path().join("observations.sqlite"))?,
        BaseGateLockHolder {
            cook_id: "base-preview",
            run_id: "base-preview",
        },
        std::sync::Arc::new(|_| {}),
        false,
    )?;
    let results: Vec<_> = observations
        .as_array()
        .into_iter()
        .flatten()
        .map(|gate| {
            let mut result = serde_json::json!({
                "gate": gate["gate"], "command": gate["command"],
                "status": gate["status"], "duration_ms": gate["duration_ms"],
                "summary_line": gate["summary_line"], "exit_code": gate["facts"]["exit_code"],
                "failing_tests": gate["failing_tests"], "baseline_policy": gate["baseline_policy"],
            });
            if let Some(reason) = gate.get("reason") {
                result["reason"] = reason.clone();
            }
            result
        })
        .collect();
    Ok(serde_json::json!({ "base": branch, "base_sha": sha, "gates": results }))
}

/// The Cook that owns a base-gate admission lock, recorded beside the lock so
/// a Cook blocked on it can name its holder.
struct BaseGateLockHolder<'a> {
    cook_id: &'a str,
    run_id: &'a str,
}

fn base_gate_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn base_gate_holder_path(lock_path: &std::path::Path) -> PathBuf {
    let mut path = lock_path.as_os_str().to_owned();
    path.push(".holder.json");
    PathBuf::from(path)
}

/// Take `lock` exactly as before (a blocking exclusive lock), reporting a
/// `waiting_for_lock` observation naming the recorded holder when another
/// process already holds it. Holder files are best-effort observation.
fn lock_base_gate_observed(
    lock: &std::fs::File,
    lock_path: &std::path::Path,
    holder: &BaseGateLockHolder<'_>,
    subject: Value,
    progress: &dyn Fn(Value),
) -> Result<()> {
    let holder_path = base_gate_holder_path(lock_path);
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            let mut waiting = subject.clone();
            waiting["state"] = serde_json::json!("waiting_for_lock");
            waiting["since"] = serde_json::json!(base_gate_now());
            waiting["holder"] = std::fs::read(&holder_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .unwrap_or(Value::Null);
            progress(waiting);
            homeboy_engine_primitives::phase_timing::PhaseTimer::current().time(
                "stage.baseline_gate_admission.lock_wait",
                || {
                    lock.lock()
                        .map_err(|error| Error::internal_unexpected(error.to_string()))
                },
            )?;
        }
        Err(std::fs::TryLockError::Error(error)) => {
            return Err(Error::internal_unexpected(error.to_string()));
        }
    }
    let mut record = subject;
    record["cook_id"] = serde_json::json!(holder.cook_id);
    record["run_id"] = serde_json::json!(holder.run_id);
    record["pid"] = serde_json::json!(std::process::id());
    record["since"] = serde_json::json!(base_gate_now());
    let _ = std::fs::write(&holder_path, record.to_string());
    Ok(())
}

/// Variables the executing placement resolves for every gate rather than the
/// gate declaring them: Lab offload metadata, the runner-hosted marker, and the
/// runner's tool `PATH` and browser cache. They differ between the admission
/// run and the candidate run of one gate (another runner, another runtime),
/// so they are observation context, not gate inputs (#16604, #19672).
const PLACEMENT_RESOLVED_VARIABLES: &[&str] = &[
    homeboy_core::observation::context::LAB_OFFLOAD_METADATA_ENV,
    homeboy_runner_contract::RUNNER_HOSTED_EXEC_ENV,
    "PATH",
    "PLAYWRIGHT_BROWSERS_PATH",
];

/// The one key a base observation of a gate is recorded and looked up under.
/// Admission writes it from its base run and candidate comparison reads it
/// from the candidate run, so it holds only what both runs share: the gate
/// invocation, the base, and the gate's declared inputs. Placement (runner,
/// environment mode, cache and scratch evidence) and per-run context are
/// excluded, or no admission record is ever reused (#19672).
fn baseline_record_key(gate: &AgentTaskGateReport, base_sha: &str) -> Result<String> {
    let environment = &gate.environment;
    let variables: std::collections::BTreeMap<_, _> = environment
        .inherited
        .iter()
        .filter(|variable| !PLACEMENT_RESOLVED_VARIABLES.contains(&variable.name.as_str()))
        .map(|variable| (variable.name.as_str(), variable.value.as_str()))
        .collect();
    let mut secrets = environment.declared_secret_env.clone();
    secrets.sort();
    let extension_inputs: Vec<_> = environment
        .extension_inputs
        .iter()
        .map(|input| (&input.id, &input.identity))
        .collect();
    let inputs = serde_json::json!({
        "base_sha": base_sha,
        "invocation": gate.invocation()?.identity_digest()?,
        "component_cwd": environment.component_cwd,
        "variables": variables,
        "secrets": secrets,
        "extension_inputs": extension_inputs,
        "data_inputs": environment.data_inputs,
        "package_artifacts": environment.package_artifacts,
    });
    Ok(format!(
        "{:x}",
        Sha256::digest(inputs.to_string().as_bytes())
    ))
}

/// The comparable base observation recorded under this gate sample key.
fn recorded_baseline(
    store: &ObservationStore,
    gate: &AgentTaskGateReport,
    key: &str,
) -> Result<Option<BaselineFacts>> {
    let Some(record) = store.coordination_record(BASELINE_RECORDS, key)? else {
        return Ok(None);
    };
    Ok(serde_json::from_value::<BaselineFacts>(record.payload)
        .ok()
        .filter(|facts| {
            facts.comparable() && facts.package_artifacts == gate.environment.package_artifacts
        }))
}

/// Whether a recorded red base observation of `gate` fully explains its
/// failure, so re-running the candidate cannot change the verdict.
pub(crate) fn recorded_base_explains_failure(
    store: &ObservationStore,
    gate: &AgentTaskGateReport,
    base_sha: &str,
    declared: &VerifyGateOptions,
) -> bool {
    if comparison_policy(gate, declared) == BaselinePolicy::RequirePass
        || !awaits_base_comparison(gate, declared)
    {
        return false;
    }
    let Ok(key) = baseline_record_key(gate, base_sha) else {
        return false;
    };
    let Ok(Some(facts)) = recorded_baseline(store, gate, &key) else {
        return false;
    };
    if facts.status != AgentTaskGateStatus::Failed {
        return false;
    }
    let mut comparison = gate.clone();
    facts.apply(&mut comparison, base_sha, Some(key));
    comparison.status == AgentTaskGateStatus::AcceptedInheritedFailure
}

/// A failed gate the immutable base may explain. A repro gate is declared to
/// fail on base and pass on the fix, so a base failure never excuses it: a
/// repro still red on the candidate is the candidate's failure, and the Cook
/// retries with it as feedback. A bench gate already compared the base with
/// the candidate, so its verdict is never an inherited failure either.
pub(crate) fn awaits_base_comparison(
    gate: &AgentTaskGateReport,
    declared: &VerifyGateOptions,
) -> bool {
    gate.status == AgentTaskGateStatus::Failed
        && !gate.repro_candidate
        && gate.baseline_comparison.is_none()
        && gate.bench_compare.is_none()
        && !gate.invocation().is_ok_and(|invocation| {
            let repro = if gate.visibility == AgentTaskGateVisibility::Visible
                && matches!(invocation, AgentTaskGateInvocation::LegacyShell { .. })
            {
                declared.repro.as_slice()
            } else {
                &[]
            };
            !crate::agent_task_gate::base_explainable(&invocation.reviewer_command(), repro)
        })
}

fn comparison_policy(gate: &AgentTaskGateReport, declared: &VerifyGateOptions) -> BaselinePolicy {
    gate.baseline_policy.unwrap_or_else(|| {
        let program = gate
            .invocation()
            .ok()
            .and_then(|invocation| match invocation {
                AgentTaskGateInvocation::LegacyShell { .. }
                    if gate.visibility == AgentTaskGateVisibility::Visible =>
                {
                    Some(invocation.reviewer_command())
                }
                _ => None,
            });
        declared.gate_baseline_policy(program.as_deref())
    })
}

/// Under `require-pass` the base comparison still runs and stays
/// on the gate as evidence, but a base that fails the same way never excuses
/// the candidate. The gate stays failed and is attributed to the candidate,
/// so the Cook spends its attempt budget repairing it like any regression.
fn withhold_inherited_acceptance(
    declared: &VerifyGateOptions,
    before: Vec<AgentTaskGateReport>,
    gates: &mut [AgentTaskGateReport],
) {
    for (gate, failed) in gates.iter_mut().zip(before) {
        let policy = comparison_policy(&failed, declared);
        gate.baseline_policy = Some(policy);
        if policy != BaselinePolicy::RequirePass
            || gate.status != AgentTaskGateStatus::AcceptedInheritedFailure
        {
            continue;
        }
        let mut comparison = gate.baseline_comparison.take();
        if let Some(comparison) = &mut comparison {
            comparison.result = AgentTaskGateDifferentialResult::CandidateRegression;
            comparison.diagnostic = Some(format!(
                "baseline policy require-pass: the base fails this gate too, which does not excuse the candidate; {}",
                comparison.diagnostic.as_deref().unwrap_or_default()
            ));
        }
        *gate = failed;
        gate.baseline_policy = Some(policy);
        gate.baseline_comparison = comparison;
    }
}

pub(crate) fn compare_gate_failures_to_verified_base(
    store: &ObservationStore,
    promotion: &mut AgentTaskPromotionReport,
    declared: &VerifyGateOptions,
    repository_root: &std::path::Path,
    base_sha: &str,
    timeout: std::time::Duration,
    component_id: Option<&str>,
    checkpoint: impl FnMut(usize, usize) -> Result<()>,
) -> Result<()> {
    // Base runs only classify failures; a passing candidate gate never needs one.
    for gate in &mut promotion.deterministic_gates {
        if gate.status == AgentTaskGateStatus::Succeeded && gate.baseline_comparison.is_none() {
            gate.baseline_status = Some("skipped: candidate passed".to_string());
        }
    }
    if !promotion.status.gate_failed() {
        return Ok(());
    }
    if !promotion
        .deterministic_gates
        .iter()
        .any(|gate| awaits_base_comparison(gate, declared))
    {
        return Ok(());
    }
    compare_gate_failures(
        store,
        &mut promotion.deterministic_gates,
        1,
        declared,
        repository_root,
        base_sha,
        timeout,
        component_id,
        checkpoint,
    )?;
    promotion.normalize_gate_outcome();
    Ok(())
}

pub(crate) fn compare_gate_failures(
    store: &ObservationStore,
    gates: &mut [AgentTaskGateReport],
    first_gate_index: usize,
    declared: &VerifyGateOptions,
    repository_root: &std::path::Path,
    base_sha: &str,
    timeout: std::time::Duration,
    component_id: Option<&str>,
    checkpoint: impl FnMut(usize, usize) -> Result<()>,
) -> Result<()> {
    let before = gates.to_vec();
    // Every gate started here replays on base; durable progress names it.
    crate::agent_task_gate::execution_start::with_base_replay(|| {
        replay_gate_failures_on_base(
            store,
            gates,
            first_gate_index,
            declared,
            repository_root,
            base_sha,
            timeout,
            component_id,
            checkpoint,
        )
    })?;
    withhold_inherited_acceptance(declared, before, gates);
    Ok(())
}

fn replay_gate_failures_on_base(
    store: &ObservationStore,
    gates: &mut [AgentTaskGateReport],
    first_gate_index: usize,
    declared: &VerifyGateOptions,
    repository_root: &std::path::Path,
    base_sha: &str,
    timeout: std::time::Duration,
    component_id: Option<&str>,
    mut checkpoint: impl FnMut(usize, usize) -> Result<()>,
) -> Result<()> {
    let unresolved = gates
        .iter()
        .filter(|gate| awaits_base_comparison(gate, declared))
        .count();
    let mut compared = 0;
    for (offset, gate) in gates.iter_mut().enumerate() {
        if !awaits_base_comparison(gate, declared) {
            continue;
        }
        compared += 1;
        checkpoint(compared, unresolved)?;
        let index = first_gate_index + offset;
        let key = baseline_record_key(gate, base_sha)?;
        let probe = |gate: &AgentTaskGateReport| {
            with_detached_base_checkout(repository_root, base_sha, |workspace| {
                hydrate_base_gate_workspace(
                    workspace,
                    &replay_gate_policy(&gate.environment, component_id),
                    component_id,
                    &[gate.invocation()?.reviewer_command()],
                    timeout,
                )?;
                replay_comparison_gate(gate, workspace, index, timeout, component_id)
                    .map(|report| BaselineFacts::from_gate(&report))
            })
        };
        if gate
            .environment
            .package_artifact_replay_requirements()
            .is_none()
        {
            inconclusive_baseline(
                gate,
                base_sha,
                124,
                "candidate gate declares package artifacts without recorded digests".into(),
            );
            continue;
        }
        // A recorded baseline needs no repository. On a miss, a repository
        // root this host cannot reach (e.g. a runner-only path) is a
        // controller failure, not per-gate evidence: surface it before the
        // probe can record it as an inconclusive comparison.
        if recorded_baseline(store, gate, &key)?.is_none() {
            repository_root.canonicalize().map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some("canonicalize Cook gate repository root".to_string()),
                )
            })?;
        }
        let (facts, reused) = match observe_baseline(store, gate, &key, &probe)? {
            Ok(observation) => observation,
            Err(error) => {
                inconclusive_baseline(
                    gate,
                    base_sha,
                    124,
                    format!("baseline replay failed: {error}"),
                );
                continue;
            }
        };
        if !facts.comparable() {
            inconclusive_baseline(
                gate,
                base_sha,
                facts.exit_code,
                format!(
                    "baseline replay did not produce a comparable result: {}",
                    facts.output_tail
                ),
            );
            continue;
        }
        facts.apply(
            gate,
            base_sha,
            reused.then(|| format!("reused recorded baseline {key}")),
        );
        if gate.baseline_comparison.as_ref().is_some_and(|comparison| {
            comparison.result == AgentTaskGateDifferentialResult::CandidateRegression
        }) {
            // Preserve the bounded two-sided flake check, but share its base
            // sample too. Each candidate must still reproduce its own failure.
            let candidate_retry =
                replay_comparison_gate(gate, repository_root, index, timeout, component_id);
            let retry_key = format!("retry-{key}");
            let baseline_retry = if candidate_retry.is_ok() {
                observe_baseline(store, gate, &retry_key, &probe)?.map(|(facts, _)| facts)
            } else {
                Err(Error::internal_unexpected(
                    "candidate comparison probe failed",
                ))
            };
            match (candidate_retry, baseline_retry) {
                (Ok(candidate), Ok(base)) => {
                    refine_gate_comparison(&facts, gate, &candidate, base, base_sha)
                }
                (Err(error), _) | (_, Err(error)) => {
                    inconclusive_baseline(
                        gate,
                        base_sha,
                        facts.exit_code,
                        format!("bounded flake replay failed: {error}"),
                    );
                }
            }
        }
        if reused {
            gate.baseline_status = Some(format!(
                "reused: {}",
                facts.run_id.as_deref().unwrap_or(&key)
            ));
        }
    }
    Ok(())
}

/// Baseline locks live beside the observation store whose records they guard:
/// sibling Cooks sharing a store share the lock, and an injected store never
/// resolves the ambient Homeboy data root.
pub(crate) fn baseline_lock_root(store: &ObservationStore) -> Result<std::path::PathBuf> {
    store
        .database_path()
        .parent()
        .map(|parent| parent.join("cook-baseline-locks"))
        .ok_or_else(|| {
            Error::internal_unexpected("observation store database has no parent directory")
        })
}

fn inconclusive_baseline(
    gate: &mut AgentTaskGateReport,
    base_sha: &str,
    exit_code: i32,
    diagnostic: String,
) {
    gate.baseline_comparison = Some(AgentTaskGateBaselineComparison {
        base_ref: base_sha.to_string(),
        exit_code,
        failure_fingerprint: String::new(),
        matches_candidate_failure: false,
        result: AgentTaskGateDifferentialResult::Inconclusive,
        diagnostic: Some(diagnostic),
        failure_attribution: None,
    });
}

/// Warm reads avoid even the lock; cold reads double-check under the per-gate
/// lock so sibling processes share a completed observation, not just a key.
/// Probe errors are evidence, while cache I/O errors propagate to the caller.
fn observe_baseline(
    store: &ObservationStore,
    gate: &AgentTaskGateReport,
    key: &str,
    probe: impl FnOnce(&AgentTaskGateReport) -> Result<BaselineFacts>,
) -> Result<Result<(BaselineFacts, bool)>> {
    let started = std::time::Instant::now();
    let reuse = |facts| {
        homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .record_ok("gate.baseline_reuse", started.elapsed());
        Ok(Ok((facts, true)))
    };
    if let Some(facts) = recorded_baseline(store, gate, key)? {
        return reuse(facts);
    }
    let lock_root = baseline_lock_root(store)?;
    std::fs::create_dir_all(&lock_root)
        .map_err(|error| Error::internal_unexpected(error.to_string()))?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_root.join(key))
        .map_err(|error| Error::internal_unexpected(error.to_string()))?;
    lock.lock()
        .map_err(|error| Error::internal_unexpected(error.to_string()))?;
    if let Some(facts) = recorded_baseline(store, gate, key)? {
        return reuse(facts);
    }
    let mut facts = match probe(gate) {
        Ok(facts) => facts,
        Err(error) => return Ok(Err(error)),
    };
    facts.run_id = Some(format!("baseline-{}", uuid::Uuid::new_v4()));
    if facts.comparable() {
        let payload = serde_json::to_value(&facts)
            .map_err(|error| Error::internal_unexpected(error.to_string()))?;
        store.put_coordination_record(
            BASELINE_RECORDS,
            key,
            ExpectedRevision::Absent,
            RecordWrite {
                state: "comparable",
                payload: &payload,
                expires_at_ms: None,
            },
        )?;
    }
    Ok(Ok((facts, false)))
}

/// Hydrate the base copy of a gate workspace exactly as candidate gate setup
/// does: the checkout root plus every descendant root a gate names, such as
/// `cd php-transformer && composer test` (#16109), under the gates' own
/// environment. A failed install is an error, never a base to compare against.
pub(crate) fn hydrate_base_gate_workspace(
    workspace: &std::path::Path,
    environment: &crate::agent_task_gate::AgentTaskGateEnvironmentPolicy,
    component_id: Option<&str>,
    gate_commands: &[String],
    timeout: std::time::Duration,
) -> Result<()> {
    // Lab execution hydrates on the runner before running the command. Its
    // recorded extension/data input paths need not exist on this controller.
    if environment.lab_runner.is_some() {
        return Ok(());
    }
    let hydration = crate::agent_task_gate::GateHydrationEnvironment::prepare(environment)?;
    let policy = homeboy_core::deps::DependencyHydrationPolicy {
        timeout,
        environment: hydration.environment(),
        ..Default::default()
    };
    let mut environment = environment.clone();
    environment.admitted_component_id = component_id.map(str::to_owned);
    let setup = crate::agent_task_gate::hydrate_gate_dependencies(
        workspace,
        environment.hydrate_dependencies,
        "baseline_gate_workspace",
        &policy,
        &environment,
        gate_commands,
    );
    let failed = setup.as_ref().ok().and_then(|setup| {
        setup
            .iter()
            .find(|outcome| outcome.status == homeboy_core::deps::DependencyHydrationStatus::Failed)
            .cloned()
    });
    hydration.finish(setup.is_ok() && failed.is_none());
    setup?;
    match failed {
        Some(failed) => Err(Error::internal_io(
            format!(
                "provider {} on package root {} ({}): {}",
                failed.provider_id,
                failed.package_root,
                failed.reason,
                failed.stderr.trim()
            ),
            Some("hydrate Cook gate baseline dependencies".to_string()),
        )),
        None => Ok(()),
    }
}

/// Materialize the immutable `base_sha` as a detached checkout next to the
/// repository and run `run` in the detached repository root. `run`
/// hydrates the dependencies its gates need ([`hydrate_base_gate_workspace`]).
/// The checkout is removed before this returns.
pub(crate) fn with_detached_base_checkout<T>(
    repository_root: &std::path::Path,
    base_sha: &str,
    run: impl FnOnce(&std::path::Path) -> Result<T>,
) -> Result<T> {
    let repository_root = repository_root.canonicalize().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("canonicalize Cook gate repository root".to_string()),
        )
    })?;
    // A gate baseline is a full checkout plus hydrated dependencies. It
    // belongs on the artifact volume beside the candidate baseline, not in the
    // process temp dir, which is often a small tmpfs (#11128, #17737).
    // Under test isolation the ambient artifact root is off limits; use the
    // isolation's runtime root, as engine temp does.
    let baseline_parent = match homeboy_core::paths::hermetic_runtime_root() {
        Some(root) => root,
        None => homeboy_core::artifacts::root()?,
    }
    .join("cook-baseline");
    std::fs::create_dir_all(&baseline_parent).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("create Cook gate baseline directory".to_string()),
        )
    })?;
    let baseline_root = tempfile::Builder::new()
        .prefix("gate-baseline-")
        .tempdir_in(&baseline_parent)
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("create Cook gate baseline".to_string()),
            )
        })?;
    let baseline_path = baseline_root.path().join("base");
    let output = homeboy_core::git::run_git_output(
        &repository_root,
        &[
            "worktree",
            "add",
            "--detach",
            &&baseline_path.to_string_lossy(),
            base_sha,
        ],
        "manage Cook baseline worktree",
    )
    .map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("materialize Cook gate baseline".to_string()),
        )
    })?;
    if !output.status.success() {
        return Err(Error::internal_io(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
            Some("materialize immutable Cook gate baseline".to_string()),
        ));
    }
    let _lease = homeboy_core::worktree::cook_baselines::hold_cook_baseline(&baseline_path)?;
    let result = run(&baseline_path);
    homeboy_core::worktree::remove_linked_checkout(&repository_root, &baseline_path, true, None)?;
    result
}

/// Re-materialize a follow-up baseline worktree at a specific path that was
/// previously created by [`materialize_follow_up_baseline_in_root`] but has since been
/// reaped (e.g. by tmp cleanup, disk-pressure cleanup, or `git worktree prune`).
///
/// This reuses the same durable promotion data and worktree/patch logic as
/// [`materialize_follow_up_baseline_in_root`] to admit the retry baseline at the
/// original path. Historical identity is retained as drift evidence; the new
/// capability binds provider preflight to the newly admitted immutable tree.
pub(crate) fn re_materialize_follow_up_baseline(
    promotion: &AgentTaskPromotionReport,
    target_path: &std::path::Path,
    source_run_id: &str,
    bound_task_id: &str,
) -> Result<CookFollowUpBaseline> {
    materialize_follow_up_baseline_at(
        promotion,
        None,
        Some(target_path),
        source_run_id,
        bound_task_id,
    )
}

/// Shared worktree/patch materialization logic. When `target_path` is `None` a
/// fresh UUID path is generated under the follow-up baselines temp directory;
/// when `Some(path)` the worktree is created at the exact given path (used by
/// recovery to re-materialize a reaped baseline at its original location).
fn materialize_follow_up_baseline_at(
    promotion: &AgentTaskPromotionReport,
    artifact_root: Option<&std::path::Path>,
    target_path: Option<&std::path::Path>,
    source_run_id: &str,
    bound_task_id: &str,
) -> Result<CookFollowUpBaseline> {
    let source_root = promotion
        .provenance
        .get("worktree_path")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "promotion.provenance.worktree_path",
                "gate-failed promotion did not report its managed target workspace",
                None,
                None,
            )
        })?;
    let expected_head = promotion.target.head.as_deref();
    let parent_snapshot = parent_snapshot_from_current_process()?;
    let recorded_candidate = promotion.provenance.get("candidate_commit");
    let immutable = match recorded_candidate.filter(|candidate| !candidate.is_null()) {
        Some(candidate)
            if run_git_trimmed(
                &source_root,
                &["status", "--porcelain", "--untracked-files=all"],
            )?
            .is_empty() =>
        {
            // A clean destination may have moved independently. Use the failed
            // candidate, not the unrelated clean tree, for provider remediation.
            let candidate = serde_json::from_value(candidate.clone())
                .map_err(|error| Error::internal_json(error.to_string(), None))?;
            crate::agent_task_promotion::validate_candidate_commit(&source_root, &candidate)?;
            candidate
        }
        // An adopted dirty target retains its existing admission policy.
        _ => crate::agent_task_candidate_tree::current_workspace_candidate(&source_root)?,
    };
    let drift = serde_json::json!({
        "recorded_target_head": expected_head,
        "recorded_candidate": recorded_candidate,
        "admitted_candidate": immutable,
    });
    let path = match target_path {
        Some(p) => p.to_path_buf(),
        None => {
            // Same reasoning as the initial-candidate baseline above: a whole
            // working-tree checkout belongs under the artifact root, not in
            // the process temp dir where nothing can see or reap it (#11128).
            let root = match artifact_root {
                Some(root) => root.to_path_buf(),
                None => homeboy_core::artifacts::root()?,
            };
            let parent = root.join("cook-baseline");
            std::fs::create_dir_all(&parent).map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some("create cook baseline directory".to_string()),
                )
            })?;
            parent.join(format!("baseline-{}", uuid::Uuid::new_v4()))
        }
    };
    let path_string = path.display().to_string();
    run_git_trimmed(
        &source_root,
        &[
            "worktree",
            "add",
            "--detach",
            &path_string,
            &immutable.candidate_sha,
        ],
    )?;
    let baseline = CookFollowUpBaseline {
        source_root: Some(source_root),
        _lease: homeboy_core::worktree::cook_baselines::hold_cook_baseline(&path)?,
        path: path.clone(),
        // The capability is completed only after the committed baseline's
        // identity has been verified below.
        capability: DerivedCookBaselineCapability {
            canonical_path: path,
            commit: String::new(),
            tree: String::new(),
            source_run_id: source_run_id.to_string(),
            source_task_id: promotion.source.task_id.clone(),
            bound_task_id: bound_task_id.to_string(),
            parent_snapshot,
            preexisting_candidate: false,
            baseline_admission: Some(drift),
        },
    };
    let (commit, tree) = (immutable.candidate_sha, immutable.tree_sha);
    let mut baseline = baseline;
    baseline.capability.canonical_path = baseline.path.canonicalize().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("canonicalize cook retry baseline".to_string()),
        )
    })?;
    baseline.capability.commit = commit;
    baseline.capability.tree = tree;
    Ok(baseline)
}

fn parent_snapshot_from_current_process() -> Result<Option<Value>> {
    let Some(raw) = std::env::var(homeboy_core::observation::SOURCE_SNAPSHOT_METADATA_ENV).ok()
    else {
        return Ok(None);
    };
    parent_snapshot_from_transport(&raw).map(Some)
}

fn parent_snapshot_from_transport(raw: &str) -> Result<Value> {
    homeboy_core::observation::resolve_json_value(raw).ok_or_else(|| {
        Error::validation_invalid_argument(
            "source_snapshot",
            "invalid inline or referenced source snapshot JSON",
            None,
            None,
        )
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn base_admission_key_ignores_per_cook_input_paths_but_not_content() {
        use crate::agent_task_gate::{
            AgentTaskGateInputSource, AgentTaskGateRevealPolicy, AgentTaskGateVisibility,
            VerifyGateOptions,
        };
        let program = "cargo test";
        let mut first: VerifyGateOptions =
            serde_json::from_value(serde_json::json!({})).expect("default gate options");
        first.verify = vec![program.into()];
        first.input_sources = vec![AgentTaskGateInputSource {
            require_pass: false,
            cook_base_diff_only: false,
            label: None,
            visibility: AgentTaskGateVisibility::Visible,
            source_kind: "file".into(),
            path: Some("/data/agent-task-cook-admissions/cook-a/inputs/1-verify.txt".into()),
            sha256: format!("sha256:{:x}", Sha256::digest(program.as_bytes())),
            size_bytes: program.len() as u64,
            redaction_policy: AgentTaskGateRevealPolicy::FullEvidence,
        }];
        let identity = serde_json::json!({"repository": {"component": "demo"}});
        let key = |gates: &VerifyGateOptions| super::base_admission_key(&identity, "base", gates);
        let mut second = first.clone();
        second.input_sources[0].path =
            Some("/data/agent-task-cook-admissions/cook-b/inputs/1-verify.txt".into());
        assert_eq!(key(&first), key(&second));

        // Hold the executable command fixed to isolate the provenance fields.
        second.input_sources[0].sha256 = format!("sha256:{:x}", Sha256::digest(b"cargo lint"));
        assert_ne!(key(&first), key(&second), "input digest must be keyed");

        second.input_sources[0].sha256 = first.input_sources[0].sha256.clone();
        second.input_sources[0].size_bytes += 1;
        assert_ne!(key(&first), key(&second), "input size must be keyed");
    }

    #[test]
    fn lab_baseline_hydration_does_not_resolve_runner_environment_on_controller() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let workspace = tempfile::tempdir().unwrap();
            let mut environment = crate::agent_task_gate::AgentTaskGateEnvironmentPolicy::default();
            environment.preserve.insert(
                "RUNNER_TOOL_HOME".into(),
                "HOMEBOY_TEST_RUNNER_ONLY_TOOL_18243/toolchain".into(),
            );
            // This mapping is available only on the runner. Local preparation
            // fails; Lab replay must leave its resolution to Lab execution.
            assert!(hydrate_base_gate_workspace(
                workspace.path(),
                &environment,
                None,
                &[],
                std::time::Duration::from_secs(1),
            )
            .is_err());
            environment.lab_runner = Some("lab".into());
            hydrate_base_gate_workspace(
                workspace.path(),
                &environment,
                None,
                &[],
                std::time::Duration::from_secs(1),
            )
            .unwrap();
        });
    }

    use super::*;
    use crate::agent_task_gate::{
        AgentTaskGateEnvironment, AgentTaskGateFailureClassification, AgentTaskGateFailureEvidence,
        AgentTaskGateRevealPolicy, AgentTaskGateStatus,
    };
    use homeboy_core::cook_status::GateVerdict;
    use homeboy_core::gate::HomeboyGateVisibility;
    use sha2::{Digest, Sha256};

    #[test]
    fn baseline_fixture_gate_attributes_only_new_test_failures() {
        let workspace = tempfile::tempdir().unwrap();
        let run = |failures: &str| {
            run_gate_command_with_timeout(
                workspace.path(),
                1,
                &format!("printf '{failures}'; exit 1"),
                HomeboyGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
                workspace.path(),
                std::time::Duration::from_secs(10),
                &Default::default(),
                &[],
            )
            .unwrap()
        };
        let base = BaselineFacts::from_gate(&run("test A ... FAILED\\n"));
        let mut inherited = run("test A ... FAILED\\n");
        base.apply(&mut inherited, "base", None);
        assert_eq!(
            inherited.status,
            AgentTaskGateStatus::AcceptedInheritedFailure
        );
        let attribution = inherited
            .baseline_comparison
            .as_ref()
            .and_then(|comparison| comparison.failure_attribution.clone())
            .expect("inherited failure carries attribution");
        assert_eq!(
            attribution.classification,
            AgentTaskGateFailureOrigin::GateAlreadyRedOnBaseline
        );
        assert_eq!(attribution.base_failures, vec!["test:A"]);
        assert_eq!(attribution.head_failures, vec!["test:A"]);
        assert_eq!(attribution.inherited_failures.len(), 1);
        assert!(attribution.new_failures.is_empty());
        let mut regression = run("test A ... FAILED\\ntest B ... FAILED\\n");
        base.apply(&mut regression, "base", None);
        assert_eq!(regression.status, AgentTaskGateStatus::Failed);
        let comparison = regression.baseline_comparison.unwrap();
        assert_eq!(
            comparison.result,
            AgentTaskGateDifferentialResult::CandidateRegression
        );
        assert!(comparison.diagnostic.unwrap().contains("B"));
        let attribution = comparison
            .failure_attribution
            .expect("regression attribution");
        assert_eq!(
            attribution.classification,
            AgentTaskGateFailureOrigin::CandidateBrokeGate
        );
        assert_eq!(attribution.inherited_failures.len(), 1);
        assert_eq!(attribution.new_failures.len(), 1);
        assert!(attribution.new_failures[0].contains('B'));
        assert_eq!(attribution.base_failures, vec!["test:A"]);
        assert_eq!(attribution.head_failures, vec!["test:A", "test:B"]);
        let opaque = BaselineFacts::from_gate(&run("host unavailable"));
        let mut candidate = run("different host error");
        opaque.apply(&mut candidate, "base", None);
        // Opaque gates keep an exit-status contract: differing output on a
        // red base is still inherited, with both fingerprints as evidence.
        assert_eq!(
            candidate.status,
            AgentTaskGateStatus::AcceptedInheritedFailure
        );
        let proof = candidate
            .baseline_comparison
            .unwrap()
            .failure_attribution
            .unwrap();
        assert!(proof.base_failures[0].starts_with("sha256:"));
        assert!(proof.head_failures[0].starts_with("sha256:"));
        assert_eq!(proof.inherited_failures, proof.head_failures);
        assert!(proof.new_failures.is_empty());
        // An opaque baseline cannot excuse a candidate that names failures:
        // nothing on the baseline accounts for them.
        let mut named = run("test C ... FAILED\\n");
        opaque.apply(&mut named, "base", None);
        assert_eq!(named.status, AgentTaskGateStatus::Failed);
        let attribution = named
            .baseline_comparison
            .unwrap()
            .failure_attribution
            .expect("named regression attribution");
        assert_eq!(
            attribution.classification,
            AgentTaskGateFailureOrigin::CandidateBrokeGate
        );
        assert_eq!(attribution.new_failures.len(), 1);
        // A baseline with named failures cannot excuse an opaque candidate
        // failure, which may be a new compile or harness break.
        let mut unnamed = run("compile error");
        base.apply(&mut unnamed, "base", None);
        assert_eq!(unnamed.status, AgentTaskGateStatus::Failed);
    }

    #[test]
    fn bounded_comparison_separates_stable_new_inherited_and_flaky_failures() {
        let gate = |names: &[&str], exit_code| {
            let mut gate = AgentTaskGateReport::new(
                "probe",
                crate::agent_task_gate::legacy_gate_argv("tests"),
                exit_code,
                names
                    .iter()
                    .map(|name| format!("test {name} ... FAILED\n"))
                    .collect::<String>(),
                "",
                None,
                HomeboyGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
                AgentTaskGateEnvironment::default(),
            );
            if exit_code != 0 {
                gate.failure_evidence = Some(AgentTaskGateFailureEvidence {
                    classification: AgentTaskGateFailureClassification::CandidateCode,
                    summary: "tests failed".into(),
                    command: "tests".into(),
                    exit_code,
                    stdout_tail: gate.stdout.clone(),
                    stderr_tail: String::new(),
                    failed_tests: Vec::new(),
                    agent_feedback: String::new(),
                    diagnostics: Vec::new(),
                });
            }
            gate
        };
        let base = BaselineFacts::from_gate(&gate(&["a", "b"], 1));
        let mut candidate = gate(&["a", "b", "c"], 1);
        base.apply(&mut candidate, "base", None);
        refine_gate_comparison(
            &base,
            &mut candidate,
            &gate(&["a", "c"], 1),
            BaselineFacts::from_gate(&gate(&["a"], 1)),
            "base",
        );
        let attribution = candidate
            .baseline_comparison
            .as_ref()
            .unwrap()
            .failure_attribution
            .as_ref()
            .unwrap();
        assert_eq!(attribution.new_failures, vec!["test:c"]);
        assert_eq!(attribution.inherited_failures, vec!["test:a"]);
        assert_eq!(attribution.flaky_failures, vec!["test:b"]);
        assert_eq!(candidate.status, AgentTaskGateStatus::Failed);

        // A candidate-only intermittent failure does not block promotion.
        let mut candidate = gate(&["a", "c"], 1);
        base.apply(&mut candidate, "base", None);
        refine_gate_comparison(
            &base,
            &mut candidate,
            &gate(&["a"], 1),
            BaselineFacts::from_gate(&gate(&["a"], 1)),
            "base",
        );
        assert_eq!(
            candidate.status,
            AgentTaskGateStatus::AcceptedInheritedFailure
        );
        assert!(candidate
            .baseline_comparison
            .unwrap()
            .failure_attribution
            .unwrap()
            .new_failures
            .is_empty());

        // A failure first observed on the baseline's second run belongs to
        // the baseline union, even if it reproduces on the candidate.
        let mut candidate = gate(&["a", "c"], 1);
        base.apply(&mut candidate, "base", None);
        refine_gate_comparison(
            &base,
            &mut candidate,
            &gate(&["a", "c"], 1),
            BaselineFacts::from_gate(&gate(&["a", "c"], 1)),
            "base",
        );
        assert_eq!(
            candidate.status,
            AgentTaskGateStatus::AcceptedInheritedFailure
        );
        let attribution = candidate
            .baseline_comparison
            .unwrap()
            .failure_attribution
            .unwrap();
        assert!(attribution.new_failures.is_empty());
        assert!(attribution.flaky_failures.contains(&"test:c".to_string()));

        // Opaque failures that recover are visibly flaky-passing.
        let mut candidate = gate(&[], 1);
        base.apply(&mut candidate, "base", None);
        refine_gate_comparison(
            &base,
            &mut candidate,
            &gate(&[], 0),
            BaselineFacts::from_gate(&gate(&["a"], 1)),
            "base",
        );
        assert_eq!(candidate.status, AgentTaskGateStatus::Succeeded);
        assert!(candidate.flaky.is_some());
        assert!(candidate
            .baseline_comparison
            .unwrap()
            .diagnostic
            .unwrap()
            .contains("flaky-passing"));

        // A timeout cannot erase a real regression.
        let mut candidate = gate(&["a", "c"], 1);
        base.apply(&mut candidate, "base", None);
        refine_gate_comparison(
            &base,
            &mut candidate,
            &gate(&["a"], 124),
            BaselineFacts::from_gate(&gate(&["a"], 1)),
            "base",
        );
        assert_eq!(candidate.status, AgentTaskGateStatus::Failed);
        assert_eq!(
            candidate.baseline_comparison.unwrap().result,
            AgentTaskGateDifferentialResult::Inconclusive
        );
    }

    #[test]
    fn vitest_failure_attribution_uses_base_failure_subset() {
        let failures = [
            " × fluid readiness > keeps hero fluid 12ms\n FAIL  src/lib/fluid-readiness.test.ts > fluid readiness > keeps hero fluid\nAssertionError: expected true to be false\n",
            " ✕ viewport class states > preserves disclosure baseline (8 ms)\n FAIL  src/lib/viewport-class-states.test.ts > viewport class states > preserves disclosure baseline\nAssertionError: expected hidden to be visible\n",
            " × selectable set > captures selection 3ms\n FAIL  src/lib/selectable-set-capture.test.ts > selectable set > captures selection\nAssertionError: missing selection\n",
        ];
        let output = |indices: &[usize], extra_pass: bool| {
            let mut output = String::from(" RUN  v3.2.4 /workspace/data-liberation-agent\n");
            for index in indices {
                output.push_str(failures[*index]);
            }
            if extra_pass {
                output.push_str(" ✓ src/lib/new-passing.test.ts (1 test) 5ms\n");
            }
            output.push_str(&format!(
                " Test Files  {} failed | {} passed ({})\n      Tests  {} failed | {} passed ({})\n Duration  2.34s\n",
                indices.len(), 81 + usize::from(extra_pass), 81 + indices.len() + usize::from(extra_pass),
                indices.len(), 1204 + usize::from(extra_pass), 1204 + indices.len() + usize::from(extra_pass),
            ));
            output
        };
        let gate = |output: String| {
            AgentTaskGateReport::new(
                "vitest",
                crate::agent_task_gate::legacy_gate_argv("npx vitest run"),
                1,
                output,
                "",
                None,
                HomeboyGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
                AgentTaskGateEnvironment::default(),
            )
        };
        let base = BaselineFacts::from_gate(&gate(output(&[0, 1], false)));
        // Exercise the durable cache as well as a freshly captured baseline.
        let base: BaselineFacts =
            serde_json::from_value(serde_json::to_value(base).unwrap()).unwrap();
        for (name, indices, expected) in [
            (
                "extra passing file",
                vec![0, 1],
                AgentTaskGateDifferentialResult::BaselineRed,
            ),
            (
                "new failure",
                vec![0, 1, 2],
                AgentTaskGateDifferentialResult::CandidateRegression,
            ),
            (
                "fixed one failure",
                vec![0],
                AgentTaskGateDifferentialResult::BaselineRed,
            ),
        ] {
            let mut candidate = gate(output(&indices, true).replace("12ms", "99ms"));
            if indices == [0, 1] {
                assert_eq!(
                    base.failure_fingerprint,
                    BaselineFacts::from_gate(&candidate).failure_fingerprint,
                    "{name}"
                );
            }
            candidate.failure_evidence = Some(AgentTaskGateFailureEvidence {
                classification: AgentTaskGateFailureClassification::CandidateCode,
                summary: "vitest failed".into(),
                command: "npx vitest run".into(),
                exit_code: 1,
                stdout_tail: candidate.stdout.clone(),
                stderr_tail: String::new(),
                failed_tests: Vec::new(),
                agent_feedback: "Repair the candidate failure.".into(),
                diagnostics: Vec::new(),
            });
            base.apply(&mut candidate, "base", None);
            assert_eq!(
                candidate.baseline_comparison.as_ref().unwrap().result,
                expected,
                "{name}"
            );
            assert_eq!(
                candidate.status == AgentTaskGateStatus::AcceptedInheritedFailure,
                expected == AgentTaskGateDifferentialResult::BaselineRed,
                "{name}"
            );
        }
    }

    /// A no-change retry (#17960) builds on the unchanged target HEAD: the
    /// attempt it follows recorded no candidate commit because it made none.
    #[test]
    fn no_change_promotion_materializes_its_target_head_as_the_retry_baseline() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let temp = tempfile::tempdir().expect("repository");
            let root = temp.path();
            run_git_trimmed(root, &["init", "-b", "main"]).expect("init");
            run_git_trimmed(root, &["config", "user.name", "Homeboy Test"]).expect("name");
            run_git_trimmed(root, &["config", "user.email", "test@example.test"]).expect("email");
            std::fs::write(root.join("README"), "base\n").expect("base file");
            run_git_trimmed(root, &["add", "README"]).expect("add");
            run_git_trimmed(root, &["commit", "-m", "base"]).expect("commit");
            let head = run_git_trimmed(root, &["rev-parse", "HEAD"]).expect("head");
            let promotion: AgentTaskPromotionReport = serde_json::from_value(serde_json::json!({
                "schema": "homeboy/agent-task-promotion-report/v1",
                "status": "no_changes",
                "source": {"kind": "aggregate", "task_id": "task", "run_id": "run-a"},
                "to_worktree": "repo@fix",
                "target": {"worktree": "repo@fix", "path": root, "head": head},
                "changed_files": [],
                "operator_notification": {"status": "completed", "message": "no changes"},
                "provenance": {"worktree_path": root},
            }))
            .expect("promotion");

            let baseline =
                materialize_follow_up_baseline_in_root(&promotion, home.path(), "run-a", "task-2")
                    .expect("a no-change promotion yields a retry baseline");
            assert_eq!(baseline.capability.commit, head);
            assert_eq!(
                std::fs::read_to_string(baseline.path.join("README")).unwrap(),
                "base\n"
            );
        });
    }

    /// A follow-up baseline handed to a detached dispatcher must outlive the
    /// dispatch call: Lab staging materializes it from a separate controller
    /// job after `dispatch_attempt` returns. `preserve_for_retry` keeps the
    /// checkout; dropping it removes the checkout.
    #[test]
    fn preserved_baseline_outlives_its_owner_and_dropped_baseline_is_removed() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().expect("repository");
            let root = temp.path();
            run_git_trimmed(root, &["init", "-b", "main"]).expect("init");
            run_git_trimmed(root, &["config", "user.name", "Homeboy Test"]).expect("name");
            run_git_trimmed(root, &["config", "user.email", "test@example.test"]).expect("email");
            std::fs::write(root.join("README"), "base\n").expect("base file");
            run_git_trimmed(root, &["add", "README"]).expect("add");
            run_git_trimmed(root, &["commit", "-m", "base"]).expect("commit");

            std::fs::write(root.join("README"), "candidate\n").expect("candidate");
            let plan: AgentTaskPlan = serde_json::from_value(serde_json::json!({
                "schema": "homeboy/agent-task-plan/v1",
                "plan_id": "baseline-lifetime",
                "tasks": [{
                    "schema": crate::agent_task::AGENT_TASK_REQUEST_SCHEMA,
                    "task_id": "task",
                    "executor": {"backend": "test"},
                    "instructions": "fixture",
                }],
            }))
            .expect("plan");
            let preserved = materialize_initial_candidate_baseline(&plan, Some(root), "run-a")
                .expect("materialize")
                .expect("dirty candidate");
            let preserved_path = preserved.path.clone();
            preserved.preserve_for_retry();
            assert!(
                preserved_path.join("README").is_file(),
                "a preserved baseline stays on disk for the dispatched attempt"
            );

            let dropped = materialize_initial_candidate_baseline(&plan, Some(root), "run-b")
                .expect("materialize")
                .expect("dirty candidate");
            let dropped_path = dropped.path.clone();
            drop(dropped);
            assert!(
                !dropped_path.exists(),
                "an owned baseline is removed on drop"
            );
        });
    }

    #[test]
    fn cook_baseline_resolves_referenced_parent_snapshot() {
        let directory = tempfile::tempdir().expect("transport directory");
        let path = directory.path().join("source.json");
        let payload = br#"{"schema":"fixture/source/v1","snapshot_hash":"abc"}"#;
        std::fs::write(&path, payload).expect("write source snapshot");
        let reference = serde_json::json!({
            "schema": homeboy_core::observation::PROVENANCE_REFERENCE_SCHEMA,
            "path": path,
            "sha256": format!("{:x}", Sha256::digest(payload)),
        })
        .to_string();

        assert_eq!(
            parent_snapshot_from_transport(&reference).expect("referenced parent snapshot")
                ["snapshot_hash"],
            "abc"
        );
    }

    #[test]
    fn differential_gate_comparison_classifies_inherited_regression_and_inconclusive() {
        homeboy_core::test_support::with_isolated_home(|_| {
            for (name, command, candidate_output, timeout, expected, accepted) in [
                (
                    "inherited",
                    "printf 'same\\n' >&2; exit 1",
                    "same\n",
                    std::time::Duration::from_secs(1),
                    AgentTaskGateDifferentialResult::BaselineRed,
                    true,
                ),
                (
                    "opaque_red",
                    "cat state >&2; exit 1",
                    "candidate\n",
                    std::time::Duration::from_secs(1),
                    AgentTaskGateDifferentialResult::BaselineRed,
                    true,
                ),
                // The counter assertion needs the shell to record its run
                // before the timeout kills it. A 10ms timeout could fire
                // before the `echo` on a loaded runner (#17410).
                (
                    "inconclusive",
                    "sleep 5; exit 1",
                    "candidate\n",
                    std::time::Duration::from_secs(1),
                    AgentTaskGateDifferentialResult::Inconclusive,
                    false,
                ),
            ] {
                let temp = tempfile::tempdir().expect("repository");
                run_git_trimmed(temp.path(), &["init", "-b", "main"]).expect("init");
                run_git_trimmed(temp.path(), &["config", "user.name", "Homeboy Test"])
                    .expect("name");
                run_git_trimmed(temp.path(), &["config", "user.email", "test@example.test"])
                    .expect("email");
                std::fs::write(temp.path().join("state"), "base\n").expect("base state");
                run_git_trimmed(temp.path(), &["add", "state"]).expect("add");
                run_git_trimmed(temp.path(), &["commit", "-m", "base"]).expect("commit");
                let base = run_git_trimmed(temp.path(), &["rev-parse", "HEAD"]).expect("base sha");
                std::fs::write(temp.path().join("state"), "candidate\n").expect("candidate state");
                let mut promotion: AgentTaskPromotionReport =
                    serde_json::from_value(serde_json::json!({
                        "schema": "homeboy/agent-task-promotion-report/v1",
                        "status": "gate_failed",
                        "source": {"kind": "aggregate", "task_id": "task"},
                        "to_worktree": "fixture",
                        "target": {"worktree": "fixture", "path": temp.path()},
                        "candidate": {"base_sha": "base", "candidate_sha": "patch", "tree_sha": "tree"},
                        "deterministic_gates": [],
                        "operator_notification": {"status": "blocked", "message": "red"}
                    }))
                    .expect("promotion");
                let counter = temp.path().join("baseline-count");
                let command = format!("echo run >> '{}'; {command}", counter.display());
                let mut gate = crate::agent_task_gate::AgentTaskGateReport::new(
                    name,
                    crate::agent_task_gate::legacy_gate_argv(&command),
                    1,
                    "",
                    candidate_output,
                    None,
                    HomeboyGateVisibility::Visible,
                    AgentTaskGateRevealPolicy::FullEvidence,
                    AgentTaskGateEnvironment::default(),
                );
                gate.status = AgentTaskGateStatus::Failed;
                gate.failure_evidence = Some(AgentTaskGateFailureEvidence {
                    classification: AgentTaskGateFailureClassification::CandidateCode,
                    summary: "candidate gate failed".to_string(),
                    command: command.to_string(),
                    exit_code: 1,
                    stdout_tail: String::new(),
                    stderr_tail: candidate_output.to_string(),
                    failed_tests: Vec::new(),
                    agent_feedback: "Repair the candidate gate failure.".to_string(),
                    diagnostics: Vec::new(),
                });
                promotion.deterministic_gates.push(gate);

                let store =
                    ObservationStore::open_initialized_at(temp.path().join("observations.sqlite"))
                        .expect("store");
                let original = promotion.clone();
                let result = compare_gate_failures_to_verified_base(
                    &store,
                    &mut promotion,
                    &VerifyGateOptions::default(),
                    temp.path(),
                    &base,
                    timeout,
                    None,
                    |_compared, _total| Ok(()),
                );

                result.expect("baseline comparison");
                drop(store);
                let store =
                    ObservationStore::open_initialized_at(temp.path().join("observations.sqlite"))
                        .expect("reopen durable store");
                let mut second = original.clone();
                // A hit needs neither a valid repository nor a workspace: lookup
                // precedes worktree creation and dependency materialization.
                let replay_root = if accepted {
                    temp.path().join("absent")
                } else {
                    temp.path().to_path_buf()
                };
                compare_gate_failures_to_verified_base(
                    &store,
                    &mut second,
                    &VerifyGateOptions::default(),
                    &replay_root,
                    &base,
                    timeout,
                    None,
                    |_, _| Ok(()),
                )
                .expect("second comparison");
                assert_eq!(
                    second.deterministic_gates[0].status,
                    promotion.deterministic_gates[0].status
                );
                assert_eq!(
                    second.deterministic_gates[0]
                        .baseline_comparison
                        .as_ref()
                        .unwrap()
                        .result,
                    expected
                );
                let runs = || {
                    std::fs::read_to_string(&counter)
                        .expect("counter")
                        .lines()
                        .count()
                };
                assert_eq!(runs(), if accepted { 1 } else { 2 });
                if accepted {
                    assert!(second.deterministic_gates[0]
                        .baseline_comparison
                        .as_ref()
                        .unwrap()
                        .diagnostic
                        .as_ref()
                        .unwrap()
                        .contains("reused"));
                    let mut different_failure = original.clone();
                    different_failure.deterministic_gates[0].stderr =
                        "different candidate failure\n".to_string();
                    compare_gate_failures_to_verified_base(
                        &store,
                        &mut different_failure,
                        &VerifyGateOptions::default(),
                        &replay_root,
                        &base,
                        timeout,
                        None,
                        |_, _| Ok(()),
                    )
                    .expect("reuse with different candidate failure");
                    assert_eq!(
                        different_failure.deterministic_gates[0]
                            .baseline_comparison
                            .as_ref()
                            .unwrap()
                            .result,
                        AgentTaskGateDifferentialResult::BaselineRed
                    );
                    assert_eq!(runs(), 1);
                    let mut changed = original.clone();
                    changed.deterministic_gates[0].command =
                        crate::agent_task_gate::legacy_gate_argv(&format!("{command}; # changed"));
                    changed.deterministic_gates[0].invocation = None;
                    compare_gate_failures_to_verified_base(
                        &store,
                        &mut changed,
                        &VerifyGateOptions::default(),
                        temp.path(),
                        &base,
                        timeout,
                        None,
                        |_, _| Ok(()),
                    )
                    .expect("changed command");
                    assert_eq!(runs(), 2);
                    run_git_trimmed(temp.path(), &["add", "state"]).expect("add changed state");
                    run_git_trimmed(temp.path(), &["commit", "-m", "new base"]).expect("new base");
                    let new_base =
                        run_git_trimmed(temp.path(), &["rev-parse", "HEAD"]).expect("new sha");
                    let mut changed = original.clone();
                    compare_gate_failures_to_verified_base(
                        &store,
                        &mut changed,
                        &VerifyGateOptions::default(),
                        temp.path(),
                        &new_base,
                        timeout,
                        None,
                        |_, _| Ok(()),
                    )
                    .expect("changed base");
                    assert_eq!(runs(), 3);

                    // The same invocation/base with new package bytes must not
                    // borrow the earlier result. Both paths are committed files.
                    let mut packaged = original.clone();
                    packaged.deterministic_gates[0]
                        .environment
                        .package_artifacts = vec![AgentTaskGatePackageArtifactProvenance {
                        id: "fixture".to_string(),
                        environment: "FIXTURE_PACKAGE".to_string(),
                        value: "fixture".to_string(),
                        source: None,
                        artifacts: vec![
                            crate::agent_task_gate::AgentTaskGateArtifactPathProvenance {
                                path: "state".to_string(),
                                sha256: Some(format!("sha256:{:x}", Sha256::digest(b"base\n"))),
                            },
                        ],
                        remediation: serde_json::json!({"action": "restore fixture"}),
                    }];
                    compare_gate_failures_to_verified_base(
                        &store,
                        &mut packaged,
                        &VerifyGateOptions::default(),
                        temp.path(),
                        &base,
                        timeout,
                        None,
                        |_, _| Ok(()),
                    )
                    .expect("package comparison");
                    assert_eq!(runs(), 4);
                    let mut changed = original.clone();
                    changed.deterministic_gates[0].environment.package_artifacts = packaged
                        .deterministic_gates[0]
                        .environment
                        .package_artifacts
                        .clone();
                    changed.deterministic_gates[0].environment.package_artifacts[0].artifacts[0]
                        .sha256 = Some("sha256:changed".to_string());
                    compare_gate_failures_to_verified_base(
                        &store,
                        &mut changed,
                        &VerifyGateOptions::default(),
                        temp.path(),
                        &base,
                        timeout,
                        None,
                        |_, _| Ok(()),
                    )
                    .expect("changed package digest");
                    let comparison = changed.deterministic_gates[0]
                        .baseline_comparison
                        .as_ref()
                        .unwrap();
                    assert_eq!(
                        comparison.result,
                        AgentTaskGateDifferentialResult::Inconclusive
                    );
                    assert!(!comparison.diagnostic.as_ref().unwrap().contains("reused"));
                }
                assert_eq!(
                    promotion.deterministic_gates[0]
                        .baseline_comparison
                        .as_ref()
                        .expect("comparison")
                        .result,
                    expected
                );
                assert_eq!(
                    promotion.deterministic_gates[0].status
                        == AgentTaskGateStatus::AcceptedInheritedFailure,
                    accepted
                );
                // A gate the base also fails does not verify the candidate
                // (#19943): the promotion stays gate-failed either way.
                assert_eq!(
                    promotion.status,
                    crate::agent_task_promotion::AgentTaskPromotionStatus::Gate(
                        GateVerdict::GateFailed,
                    )
                );
            }
        });
    }

    /// Concurrent Cooks on one component and base have unique source worktree
    /// paths; base admission must key on the repository, not the path (#18833).
    #[test]
    fn base_observation_identity_ignores_the_per_cook_worktree_path() {
        let first = std::path::Path::new("/lab/_lab_workspaces/base-abc-1111");
        let second = std::path::Path::new("/lab/_lab_workspaces/base-abc-2222");
        let identity = |root: &std::path::Path, package: &str| {
            base_observation_identity(root, &root.join(package), Some("blocks-engine"))
        };
        assert_eq!(identity(first, "php"), identity(second, "php"));
        assert_ne!(identity(first, "php"), identity(second, "js"));
        assert_ne!(
            identity(first, "php"),
            base_observation_identity(first, &first.join("php"), Some("other"))
        );
    }

    /// Admission and the candidate run one gate on different runners, with
    /// unique Lab offload context and runner-resolved `PATH`; the record key
    /// must ignore that placement, or no baseline record is ever reused
    /// (#16604, #19672). Declared gate inputs still separate records.
    #[test]
    fn baseline_record_key_ignores_placement_context_but_not_gate_inputs() {
        let gate = |offload: &str, path: &str, runner: &str, declared: &str| {
            let variable = |name: &str, value: &str| {
                crate::agent_task_gate::AgentTaskGateEnvironmentVariable {
                    name: name.to_string(),
                    value: value.to_string(),
                }
            };
            let environment = AgentTaskGateEnvironment {
                lab_runner: Some(runner.to_string()),
                inherited: vec![
                    variable(
                        homeboy_core::observation::context::LAB_OFFLOAD_METADATA_ENV,
                        offload,
                    ),
                    variable("PATH", path),
                    variable("RUST_LOG", declared),
                ],
                ..AgentTaskGateEnvironment::default()
            };
            crate::agent_task_gate::AgentTaskGateReport::new(
                "gate",
                crate::agent_task_gate::legacy_gate_argv("exit 1"),
                1,
                "",
                "",
                None,
                HomeboyGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
                environment,
            )
        };
        let key = |gate: &crate::agent_task_gate::AgentTaskGateReport, base: &str| {
            baseline_record_key(gate, base).expect("key")
        };
        let first = gate("{\"run\":1}", "/usr/bin", "runner-a", "info");
        assert_eq!(
            key(&first, "base"),
            key(&gate("{\"run\":2}", "/opt/bin", "runner-b", "info"), "base")
        );
        assert_ne!(
            key(&first, "base"),
            key(
                &gate("{\"run\":1}", "/usr/bin", "runner-a", "debug"),
                "base"
            )
        );
        assert_ne!(key(&first, "base"), key(&first, "moved"));
    }

    /// An identical base failure excuses an ordinary gate, but never a repro
    /// or bench gate. A missing feature on base cannot excuse a bench verdict.
    /// Under `require-pass` the base is still compared, and its red result is
    /// kept as evidence, but the gate stays the candidate's to repair.
    #[test]
    fn differential_gate_comparison_accepts_an_identical_failure_except_for_comparison_gates() {
        let ordinary = "cd packages/missing-component && cargo test";
        let bench = "cd packages/missing-component && homeboy workload compare --kind bench --cook-gate --base base --head WORKTREE";
        let (excuse, require_pass) = (BaselinePolicy::NewFailuresOnly, BaselinePolicy::RequirePass);
        // (command, repro, policy, must_pass, compared, inherited)
        for (command, repro, policy, must_pass, compared, inherited) in [
            (ordinary, Vec::new(), excuse, false, true, true),
            (ordinary, Vec::new(), require_pass, false, true, false),
            (ordinary, Vec::new(), excuse, true, true, false),
            (
                ordinary,
                vec![ordinary.to_string()],
                excuse,
                false,
                false,
                false,
            ),
            (bench, Vec::new(), excuse, false, false, false),
        ] {
            let declared = VerifyGateOptions {
                repro,
                baseline_policy: policy,
                input_sources: must_pass
                    .then(|| crate::agent_task_gate::must_pass_source(command))
                    .into_iter()
                    .collect(),
                ..VerifyGateOptions::default()
            };
            homeboy_core::test_support::with_isolated_home(|_| {
                let temp = tempfile::tempdir().expect("repository");
                run_git_trimmed(temp.path(), &["init", "-b", "main"]).expect("init");
                run_git_trimmed(temp.path(), &["config", "user.name", "Homeboy Test"])
                    .expect("name");
                run_git_trimmed(temp.path(), &["config", "user.email", "test@example.test"])
                    .expect("email");
                std::fs::write(temp.path().join("README"), "base\n").expect("base file");
                run_git_trimmed(temp.path(), &["add", "README"]).expect("add");
                run_git_trimmed(temp.path(), &["commit", "-m", "base"]).expect("commit");
                let base = run_git_trimmed(temp.path(), &["rev-parse", "HEAD"]).expect("base sha");

                let candidate = std::process::Command::new("sh")
                    .args(&crate::agent_task_gate::legacy_gate_argv(command)[1..])
                    .current_dir(temp.path())
                    .output()
                    .expect("run candidate gate");
                assert!(!candidate.status.success());
                let mut promotion: AgentTaskPromotionReport =
                serde_json::from_value(serde_json::json!({
                    "schema": "homeboy/agent-task-promotion-report/v1",
                    "status": "gate_failed",
                    "source": {"kind": "aggregate", "task_id": "task"},
                    "to_worktree": "fixture",
                    "target": {"worktree": "fixture", "path": temp.path()},
                    "candidate": {"base_sha": "base", "candidate_sha": "patch", "tree_sha": "tree"},
                    "deterministic_gates": [],
                    "operator_notification": {"status": "blocked", "message": "red"}
                }))
                .expect("promotion");
                let stdout = String::from_utf8_lossy(&candidate.stdout).to_string();
                let stderr = String::from_utf8_lossy(&candidate.stderr).to_string();
                let exit_code = candidate.status.code().unwrap_or(1);
                let mut gate = crate::agent_task_gate::AgentTaskGateReport::new(
                    "monorepo-gate",
                    crate::agent_task_gate::legacy_gate_argv(command),
                    exit_code,
                    &stdout,
                    &stderr,
                    None,
                    HomeboyGateVisibility::Visible,
                    AgentTaskGateRevealPolicy::FullEvidence,
                    AgentTaskGateEnvironment::default(),
                );
                gate.failure_evidence = Some(AgentTaskGateFailureEvidence {
                    classification: AgentTaskGateFailureClassification::CandidateCode,
                    summary: "monorepo gate failed from its requested path".to_string(),
                    command: command.to_string(),
                    exit_code,
                    stdout_tail: stdout,
                    stderr_tail: stderr,
                    failed_tests: Vec::new(),
                    agent_feedback: "Repair the candidate gate failure.".to_string(),
                    diagnostics: Vec::new(),
                });
                promotion.deterministic_gates.push(gate);

                compare_gate_failures_to_verified_base(
                    &ObservationStore::open_initialized_at(temp.path().join("observations.sqlite"))
                        .expect("store"),
                    &mut promotion,
                    &declared,
                    temp.path(),
                    &base,
                    std::time::Duration::from_secs(1),
                    None,
                    |_compared, _total| Ok(()),
                )
                .expect("baseline comparison");

                let gate = &promotion.deterministic_gates[0];
                if compared && !inherited {
                    assert_eq!(gate.baseline_policy, Some(require_pass));
                    assert_eq!(gate.status, AgentTaskGateStatus::Failed, "{gate:#?}");
                    let comparison = gate.baseline_comparison.as_ref().expect("comparison");
                    assert_eq!(
                        comparison.result,
                        AgentTaskGateDifferentialResult::CandidateRegression
                    );
                    assert_eq!(
                        comparison
                            .failure_attribution
                            .as_ref()
                            .expect("attribution")
                            .classification,
                        AgentTaskGateFailureOrigin::GateAlreadyRedOnBaseline
                    );
                    assert!(promotion.status.gate_failed());
                } else if inherited {
                    assert_eq!(
                        gate.status,
                        AgentTaskGateStatus::AcceptedInheritedFailure,
                        "{gate:#?}"
                    );
                    assert_eq!(
                        gate.baseline_comparison
                            .as_ref()
                            .expect("comparison")
                            .result,
                        AgentTaskGateDifferentialResult::BaselineRed
                    );
                } else {
                    assert_eq!(gate.status, AgentTaskGateStatus::Failed, "{gate:#?}");
                    assert!(gate.baseline_comparison.is_none(), "{gate:#?}");
                    assert!(promotion.status.gate_failed());
                }
            });
        }
    }

    /// The base copy of the gate workspace gets the same dependency setup as
    /// the candidate: a gate that runs inside a nested dependency root
    /// (`cd tool && ...`) replays on the base with that root hydrated, so an
    /// inherited failure compares as inherited rather than as a missing
    /// install.
    #[test]
    fn differential_gate_comparison_hydrates_the_dependency_roots_its_gates_name() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let adapters = home
                .path()
                .join(".config/homeboy/extensions/dependency-adapters");
            std::fs::create_dir_all(&adapters).expect("adapter directory");
            std::fs::write(
                adapters.join("index.json"),
                r#"{"schema":"homeboy-extension/dependency-adapter-index/v1","manifests":[{"id":"fixture","ecosystem":"fixture","path":"fixture.json"}]}"#,
            )
            .expect("adapter index");
            std::fs::write(
                adapters.join("fixture.json"),
                r#"{"schema":"homeboy-extension/dependency-adapter-manifest/v1","id":"fixture","version":1,"ecosystem":"fixture","project_signals":{"root_files":["project.json"]},"package_managers":[{"id":"fixture","selection":{"priority":1,"files":["workspace.lock"],"search":"upward"},"commands":{"install":{"command":"mkdir -p deps && printf installed > deps/installed"}},"outputs":[{"path":"deps","kind":"directory"}]}]}"#,
            )
            .expect("adapter manifest");
            let temp = tempfile::tempdir().expect("repository");
            run_git_trimmed(temp.path(), &["init", "-b", "main"]).expect("init");
            run_git_trimmed(temp.path(), &["config", "user.name", "Homeboy Test"]).expect("name");
            run_git_trimmed(temp.path(), &["config", "user.email", "test@example.test"])
                .expect("email");
            let tool = temp.path().join("tool");
            std::fs::create_dir(&tool).expect("tool");
            std::fs::write(tool.join("project.json"), "{}").expect("project signal");
            std::fs::write(tool.join("workspace.lock"), "").expect("lockfile");
            std::fs::write(temp.path().join(".gitignore"), "deps/\n").expect("ignore");
            run_git_trimmed(temp.path(), &["add", "."]).expect("add");
            run_git_trimmed(temp.path(), &["commit", "-m", "base"]).expect("commit");
            let base = run_git_trimmed(temp.path(), &["rev-parse", "HEAD"]).expect("base sha");
            // The candidate workspace was hydrated before its gate ran.
            std::fs::create_dir(tool.join("deps")).expect("deps");
            std::fs::write(tool.join("deps/installed"), "installed").expect("installed");

            let command = "cd tool && cat deps/installed && false";
            let candidate = std::process::Command::new("sh")
                .args(&crate::agent_task_gate::legacy_gate_argv(command)[1..])
                .current_dir(temp.path())
                .output()
                .expect("run candidate gate");
            assert!(!candidate.status.success());
            let mut promotion: AgentTaskPromotionReport =
                serde_json::from_value(serde_json::json!({
                    "schema": "homeboy/agent-task-promotion-report/v1",
                    "status": "gate_failed",
                    "source": {"kind": "aggregate", "task_id": "task"},
                    "to_worktree": "fixture",
                    "target": {"worktree": "fixture", "path": temp.path()},
                    "candidate": {"base_sha": "base", "candidate_sha": "patch", "tree_sha": "tree"},
                    "deterministic_gates": [],
                    "operator_notification": {"status": "blocked", "message": "red"}
                }))
                .expect("promotion");
            let stdout = String::from_utf8_lossy(&candidate.stdout).to_string();
            let stderr = String::from_utf8_lossy(&candidate.stderr).to_string();
            let exit_code = candidate.status.code().unwrap_or(1);
            promotion
                .deterministic_gates
                .push(crate::agent_task_gate::AgentTaskGateReport::new(
                    "nested-root-gate",
                    crate::agent_task_gate::legacy_gate_argv(command),
                    exit_code,
                    &stdout,
                    &stderr,
                    None,
                    HomeboyGateVisibility::Visible,
                    AgentTaskGateRevealPolicy::FullEvidence,
                    AgentTaskGateEnvironment::default(),
                ));

            compare_gate_failures_to_verified_base(
                &ObservationStore::open_initialized_at(temp.path().join("observations.sqlite"))
                    .expect("store"),
                &mut promotion,
                &VerifyGateOptions::default(),
                temp.path(),
                &base,
                std::time::Duration::from_secs(30),
                None,
                |_compared, _total| Ok(()),
            )
            .expect("baseline comparison");

            let comparison = promotion.deterministic_gates[0]
                .baseline_comparison
                .as_ref()
                .expect("comparison");
            assert_eq!(
                comparison.result,
                AgentTaskGateDifferentialResult::BaselineRed,
                "{comparison:#?}"
            );
            assert!(comparison.matches_candidate_failure, "{comparison:#?}");
        });
    }

    #[test]
    fn differential_gate_comparison_replays_a_declared_plan_without_shell_projection() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().expect("repository");
            run_git_trimmed(temp.path(), &["init", "-b", "main"]).expect("init");
            run_git_trimmed(temp.path(), &["config", "user.name", "Homeboy Test"]).expect("name");
            run_git_trimmed(temp.path(), &["config", "user.email", "test@example.test"])
                .expect("email");
            std::fs::write(temp.path().join("marker"), "base\n").expect("base marker");
            run_git_trimmed(temp.path(), &["add", "marker"]).expect("add");
            run_git_trimmed(temp.path(), &["commit", "-m", "base"]).expect("commit");
            let base = run_git_trimmed(temp.path(), &["rev-parse", "HEAD"]).expect("base sha");
            std::fs::write(temp.path().join("marker"), "candidate\n").expect("candidate marker");

            let bin = temp.path().join("bin");
            std::fs::create_dir(&bin).expect("bin");
            let homeboy = bin.join("homeboy");
            homeboy_test_support::write_executable(&homeboy, "#!/bin/sh\ntest \"$1\" = review && test \"$2\" = test || exit 97\n/bin/cat marker >&2\nexit 1\n", 0o755)
        .expect("homeboy adapter");

            let plan = homeboy_engine_primitives::test_execution::TestExecutionPlan::declared_homeboy_review_test(
            vec!["homeboy".to_string(), "review".to_string(), "test".to_string()],
            1,
        )
        .expect("plan");
            let mut promotion: AgentTaskPromotionReport =
                serde_json::from_value(serde_json::json!({
                    "schema": "homeboy/agent-task-promotion-report/v1",
                    "status": "gate_failed",
                    "source": {"kind": "aggregate", "task_id": "task"},
                    "to_worktree": "fixture",
                    "target": {"worktree": "fixture", "path": temp.path()},
                    "candidate": {"base_sha": "base", "candidate_sha": "patch", "tree_sha": "tree"},
                    "deterministic_gates": [],
                    "operator_notification": {"status": "blocked", "message": "red"}
                }))
                .expect("promotion");
            let mut gate = crate::agent_task_gate::AgentTaskGateReport::new(
                "declared",
                vec![
                    "homeboy".to_string(),
                    "review".to_string(),
                    "test".to_string(),
                ],
                1,
                "",
                "candidate\n",
                None,
                HomeboyGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
                crate::agent_task_gate::AgentTaskGateEnvironment {
                    inherited: vec![crate::agent_task_gate::AgentTaskGateEnvironmentVariable {
                        name: "PATH".to_string(),
                        value: bin.display().to_string(),
                    }],
                    ..Default::default()
                },
            );
            gate.invocation = Some(AgentTaskGateInvocation::DeclaredTest { plan: plan.clone() });
            gate.test_execution_outcome =
                Some(homeboy_engine_primitives::test_execution::TestExecutionOutcome::Failed);
            promotion.deterministic_gates.push(gate);

            compare_gate_failures_to_verified_base(
                &ObservationStore::open_initialized_at(temp.path().join("observations.sqlite"))
                    .expect("store"),
                &mut promotion,
                &VerifyGateOptions::default(),
                temp.path(),
                &base,
                std::time::Duration::from_secs(5),
                None,
                |_compared, _total| Ok(()),
            )
            .expect("typed baseline replay");

            let gate = &promotion.deterministic_gates[0];
            assert_eq!(
                gate.invocation().expect("typed invocation"),
                AgentTaskGateInvocation::DeclaredTest { plan }
            );
            assert_eq!(
                gate.baseline_comparison.as_ref().unwrap().result,
                AgentTaskGateDifferentialResult::BaselineRed
            );
        });
    }
}
