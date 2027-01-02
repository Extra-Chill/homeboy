use homeboy_core::cook_status::GateVerdict;
use homeboy_core::git::run_git_trimmed;
#[cfg(test)]
use homeboy_engine_primitives::content_hash;
use std::cell::RefCell;
#[cfg(test)]
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::agent_task::{
    AgentTaskArtifact, AgentTaskOutcome, AgentTaskOutcomeStatus, AGENT_TASK_OUTCOME_SCHEMA,
};

/// How long a base preflight Git command may stay silent before it counts as
/// stalled. A fetch that keeps reporting progress is not bounded by this.
const DEFAULT_DECLARED_BASE_GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Overall ceiling for one base preflight Git command that keeps progressing,
/// so a slow but live fetch of a large repository under load still finishes.
const DECLARED_BASE_GIT_CEILING: Duration = Duration::from_secs(10 * 60);
const DECLARED_BASE_GIT_TIMEOUT_ENV: &str = "HOMEBOY_GIT_BASE_PREFLIGHT_TIMEOUT_SECS";
/// Overrides the in-place transport retry window, in milliseconds, in unit
/// tests about what follows an outage rather than about riding one out.
#[cfg(test)]
pub(crate) const TEST_DECLARED_BASE_RETRY_WINDOW_MS_ENV: &str =
    "HOMEBOY_TEST_DECLARED_BASE_RETRY_WINDOW_MS";
const DECLARED_BASE_GIT_HEARTBEAT: Duration = Duration::from_secs(1);
const PROXY_ENV_KEYS: [&str; 6] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];
use crate::agent_task_gate::{
    lint_scope::is_lint_gate, AgentTaskGateCandidateCheckout, AgentTaskGateExecutionPolicy,
    AgentTaskGateReport, AgentTaskGateRevealPolicy, AgentTaskGateStatus, AgentTaskGateVisibility,
};
use crate::agent_task_scheduler::{AgentTaskAggregate, AGENT_TASK_AGGREGATE_SCHEMA};
use homeboy_core::gate::HomeboyGateResult;
use homeboy_core::git::GitPushTransportClass;
use homeboy_core::{Error, Result};

use super::apply::{verify_with_runtime_tmpdir, TrustedUnpushedCandidateDestination};
use super::committed_changes::{adopted_commit, AdoptionAdmission};
#[cfg(test)]
#[cfg(test)]
pub(crate) use super::tests::patch_fixture::{normalize_fixture_diff, validate_artifact_content};
#[cfg(test)]
use super::tests::FakePromotionWorkspaceProvider;
use super::types::{
    AgentTaskPromotionCommandReport, AgentTaskPromotionNotification, AgentTaskPromotionReport,
    AgentTaskPromotionRequest, AgentTaskPromotionSource, AgentTaskPromotionStatus,
    AgentTaskPromotionTarget, AgentTaskPromotionVerifiedBase, AGENT_TASK_PROMOTION_REPORT_SCHEMA,
};

mod gate_run;
mod lint_fix;

use gate_run::PromotionGateRun;

thread_local! {
    static GATE_SUPERVISION: RefCell<Option<Arc<crate::agent_task_gate::GateSupervision>>> = const { RefCell::new(None) };
    static PROMOTION_PROGRESS: RefCell<Option<PromotionProgressCallback>> = const { RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static TEST_PROMOTION_OPERATIONS: RefCell<Option<FakePromotionWorkspaceProvider>> = const { RefCell::new(None) };
}

pub type PromotionProgressCallback = Arc<dyn Fn(&PromotionProgress) -> Result<()> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct PromotionProgress {
    pub phase: &'static str,
    pub gate: Option<String>,
    pub last_progress: Option<String>,
    pub output_tail: Option<String>,
}

pub fn with_promotion_progress<T>(
    progress: PromotionProgressCallback,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    PROMOTION_PROGRESS.with(|slot| {
        assert!(
            slot.borrow().is_none(),
            "promotion progress scopes cannot nest"
        );
        *slot.borrow_mut() = Some(progress);
        let result = operation();
        *slot.borrow_mut() = None;
        result
    })
}

pub(crate) fn emit_promotion_progress(
    phase: &'static str,
    gate: Option<String>,
    last_progress: Option<String>,
) {
    emit_promotion_progress_with_output(phase, gate, last_progress, None);
}

pub(crate) fn emit_promotion_progress_with_output(
    phase: &'static str,
    gate: Option<String>,
    last_progress: Option<String>,
    output_tail: Option<String>,
) {
    PROMOTION_PROGRESS.with(|slot| {
        if let Some(progress) = slot.borrow().as_ref() {
            let _ = progress(&PromotionProgress {
                phase,
                gate,
                last_progress,
                output_tail,
            });
        }
    });
}

/// The stage a gate the promotion's cancellation stopped before launch names.
const GATE_LAUNCH_CANCELLED_STAGE: &str = "before_gate_launch";

pub(crate) fn promotion_cancellation() -> Arc<dyn Fn() -> bool + Send + Sync> {
    GATE_SUPERVISION.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|supervision| Arc::clone(&supervision.is_cancelled))
            .unwrap_or_else(|| Arc::new(|| false))
    })
}

/// The gate supervision scope the innermost `with_gate_supervision` opened on
/// this thread, if any. The shared gate runner consults it when a call site
/// did not thread explicit supervision, so a Lab gate request never silently
/// replaces the operator's declared budgets with built-in defaults (#15856).
pub(crate) fn active_gate_supervision() -> Option<Arc<crate::agent_task_gate::GateSupervision>> {
    GATE_SUPERVISION.with(|slot| slot.borrow().clone())
}

pub(crate) fn with_gate_supervision<T>(
    supervision: crate::agent_task_gate::GateSupervision,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    GATE_SUPERVISION.with(|slot| {
        assert!(
            slot.borrow().is_none(),
            "promotion gate supervision scopes cannot nest"
        );
        *slot.borrow_mut() = Some(Arc::new(supervision));
        let result = operation();
        *slot.borrow_mut() = None;
        result
    })
}

pub fn promote(options: AgentTaskPromotionRequest) -> Result<AgentTaskPromotionReport> {
    promote_with_checkpoint(options, |_| Ok(()))
}

/// Promote a patch while recording the recoverable post-apply boundary before
/// dependency materialization or verification is attempted.
pub fn promote_with_checkpoint(
    options: AgentTaskPromotionRequest,
    mut checkpoint: impl FnMut(&AgentTaskPromotionReport) -> Result<()>,
) -> Result<AgentTaskPromotionReport> {
    // One promotion is one unit of work, so the store it records against
    // resolves once here and is passed down; the interior never re-resolves
    // the environment (#7505).
    let observation_store = homeboy_core::observation::ObservationStore::open_initialized()?;
    promote_with_checkpoint_in_observation_store(options, &observation_store, &mut checkpoint)
}

pub(crate) fn promote_with_checkpoint_in_observation_store(
    options: AgentTaskPromotionRequest,
    observation_store: &homeboy_core::observation::ObservationStore,
    mut checkpoint: impl FnMut(&AgentTaskPromotionReport) -> Result<()>,
) -> Result<AgentTaskPromotionReport> {
    let mut report = if let Some(run_id) = options.source_run_id.clone() {
        observation_store
            .phase_timer(&run_id)
            .time_with_outcome::<_, homeboy_core::Error>(
                "promote",
                || {
                    promote_with_provider_and_checkpoint_internal(
                        options,
                        &mut checkpoint,
                        observation_store,
                    )
                },
                |report| report.status.gate_failed(),
            )?
    } else {
        promote_with_provider_and_checkpoint_internal(options, &mut checkpoint, observation_store)?
    };
    if let Some(runner_id) = crate::agent_task_lifecycle::execution_runner_id() {
        report.provenance["lab_offload"] = json!({
            "runner_id": runner_id,
            "source_aggregate": report.source.path,
            "candidate": report.candidate,
            "target_worktree": report.to_worktree,
            "target_workspace": report.target.path,
        });
    }
    Ok(report)
}

/// Rebuild a full proof for a clean candidate from a durable post-apply report.
/// The reverse apply check proves the original artifact remains in the candidate
/// before any gate result is trusted.
pub fn resume_promoted_patch(
    options: AgentTaskPromotionRequest,
    target_path: &Path,
    previous: &Value,
) -> Result<AgentTaskPromotionReport> {
    // One promotion is one unit of work, so the store it records against
    // resolves once here and is passed down; the interior never re-resolves
    // the environment (#7505).
    let observation_store = homeboy_core::observation::ObservationStore::open_initialized()?;
    resume_promoted_patch_in_observation_store(options, target_path, previous, &observation_store)
}

pub(crate) fn resume_promoted_patch_in_observation_store(
    options: AgentTaskPromotionRequest,
    target_path: &Path,
    previous: &Value,
    observation_store: &homeboy_core::observation::ObservationStore,
) -> Result<AgentTaskPromotionReport> {
    let run_id = options.source_run_id.clone();
    let operation = || {
        resume_promoted_patch_internal(
            options,
            target_path,
            previous,
            observation_store,
            false,
            None,
        )
    };
    if let Some(run_id) = run_id {
        observation_store
            .phase_timer(&run_id)
            .time_with_outcome::<_, homeboy_core::Error>("gate.replay", operation, |report| {
                report.status.gate_failed()
            })
    } else {
        operation()
    }
}

/// Re-run corrected gates against an already-applied candidate while preserving
/// all candidate, base, target, source, and artifact resume validation.
pub(crate) fn resume_promoted_patch_replacement_gates_in_observation_store(
    options: AgentTaskPromotionRequest,
    target_path: &Path,
    previous: &Value,
    observation_store: &homeboy_core::observation::ObservationStore,
    before_gates: impl FnOnce() -> Result<()> + 'static,
) -> Result<AgentTaskPromotionReport> {
    let _timing = options.source_run_id.as_deref().map(|run_id| {
        observation_store
            .phase_timer(run_id)
            .into_guard("promote.recover.replacement_gates")
    });
    resume_promoted_patch_internal(
        options,
        target_path,
        previous,
        observation_store,
        true,
        Some(Box::new(before_gates)),
    )
}

fn resume_promoted_patch_internal(
    options: AgentTaskPromotionRequest,
    target_path: &Path,
    previous: &Value,
    observation_store: &homeboy_core::observation::ObservationStore,
    replacement_gates: bool,
    before_gates: Option<Box<dyn FnOnce() -> Result<()>>>,
) -> Result<AgentTaskPromotionReport> {
    let _git = homeboy_core::git::fixed_read_scope();
    let ResumePromotedPatchAdmission {
        source_kind,
        outcome,
        changed_files,
    } = resume_promoted_patch_admission(
        &options,
        target_path,
        previous,
        observation_store,
        replacement_gates,
    )?;
    // A resumed checkpoint verifies the already-applied candidate. Its base is
    // the immutable observation made before apply, not a new moving origin read.
    let verified_base = previous
        .get("verified_base")
        .filter(|base| !base.is_null())
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| {
            Error::validation_invalid_argument(
                "promotion",
                "promotion resume durable resolved base is invalid",
                None,
                None,
            )
        })?;
    let verified_base = match verified_base {
        Some(verified_base) => Some(verified_base),
        None => capture_gate_verified_base(target_path, options.base_ref.as_deref())?,
    };
    let commit = outcome.candidate.as_ref().expect("admitted candidate");
    prepare_resume_destination(&options, target_path, previous, commit)?;
    // Reuse prior passes only for the exact checkpoint and gate contract.
    // Replacement commands or placement require fresh evidence.
    let passes = if previous
        .pointer("/provenance/resume_contract/gates")
        .map(|recorded| proves_same_gates(recorded, &options.gates))
        .transpose()?
        .unwrap_or(false)
    {
        previous
            .get("deterministic_gates")
            .cloned()
            .and_then(|gates| serde_json::from_value::<Vec<AgentTaskGateReport>>(gates).ok())
            .filter(|gates| {
                gates
                    .iter()
                    .any(|gate| crate::agent_task_cook_loop::gate_environment_block(gate).is_some())
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let run = || {
        run_promotion_gate_round(
            &options,
            target_path,
            (None, Some(commit)),
            observation_store,
            &passes,
            None,
        )
    };
    let gates = match before_gates {
        Some(start) => crate::agent_task_gate::execution_start::with_command_start(start, run),
        None => run(),
    }?;
    let target =
        AgentTaskPromotionTarget::from_worktree(options.to_worktree.clone(), Some(target_path));
    let candidate = if gates.status.patch_promoted() {
        Some(crate::agent_task_promotion::candidate_fingerprint(
            &target_path.display().to_string(),
        )?)
    } else {
        None
    };
    let operator_notification =
        promotion_notification_with_gate_summary(gates.status, &target, &gates.deterministic_gates);
    let mut operator_notification = operator_notification;
    attach_setup_retry_command(
        &mut operator_notification,
        gates.status,
        options.source_run_id.as_deref(),
    );
    let mut resume_contract = previous
        .pointer("/provenance/resume_contract")
        .cloned()
        .unwrap_or_default();
    resume_contract["gates"] = serde_json::to_value(&options.gates)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    let report = AgentTaskPromotionReport {
        candidate_ref: None,
        schema: AGENT_TASK_PROMOTION_REPORT_SCHEMA.to_string(),
        status: gates.status,
        source: promotion_source(&source_kind, &outcome, &options),
        to_worktree: options.to_worktree.clone(),
        target: target.clone(),
        candidate: Some(commit.clone()),
        changed_files,
        command_evidence: Vec::new(),
        deterministic_gates: gates.deterministic_gates,
        gate_results: gates.gate_results,
        verified_base,
        repository_integrity_evidence: options.repository_integrity_evidence.clone(),
        gate_feedback_baseline: None,
        provenance: json!({
            "source_schema": outcome.schema,
            "candidate_commit": commit,
            "worktree_path": target_path,
            "dependencies_materialized": gates.dependencies_materialized,
            "candidate_checkout_setup": gates.candidate_setup,
            "destination_gate_setup": gates.destination_gate_setup,
            "candidate_checkout": gates.candidate_checkout,
            "candidate": candidate,
            "resumed_post_apply_promotion": true,
            "destination_head_alignment": previous.pointer("/provenance/destination_head_alignment"),
            "resume_contract": resume_contract,
        }),
        operator_notification,
    };
    Ok(report)
}

/// Whether `gates` prove what the recorded gate contract proves. How long a
/// gate may run and how often it reports are supervision, not proof: a re-gate
/// with a scaled budget still resumes its checkpoint (#21270).
fn proves_same_gates(
    recorded: &Value,
    gates: &crate::agent_task_gate::VerifyGateOptions,
) -> Result<bool> {
    let proof = |mut contract: Value| {
        if let Some(fields) = contract.as_object_mut() {
            for supervision in [
                "gate_timeout_seconds",
                "gate_no_progress_timeout_seconds",
                "gate_heartbeat_interval_seconds",
            ] {
                fields.remove(supervision);
            }
        }
        if let Some(environment) = contract
            .get_mut("gate_environment")
            .and_then(Value::as_object_mut)
        {
            environment.remove("timeout_source");
        }
        contract
    };
    let gates = serde_json::to_value(gates)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    Ok(proof(recorded.clone()) == proof(gates))
}

struct ResumePromotedPatchAdmission {
    source_kind: String,
    outcome: AgentTaskOutcome,
    changed_files: Vec<String>,
}

pub(crate) fn validate_candidate_commit(
    path: &Path,
    candidate: &crate::agent_task::AgentTaskCandidate,
) -> Result<()> {
    if ![
        &candidate.base_sha,
        &candidate.candidate_sha,
        &candidate.tree_sha,
    ]
    .into_iter()
    .all(|sha| valid_git_object_id(sha))
    {
        return Err(Error::validation_invalid_argument(
            "source.candidate",
            "candidate identity requires full Git object ids",
            None,
            None,
        ));
    }
    let tree = run_git_trimmed(
        path,
        &[
            "rev-parse",
            "--verify",
            &format!("{}^{{commit}}^{{tree}}", candidate.candidate_sha),
        ],
    )?;
    if tree != candidate.tree_sha {
        return Err(CandidateTreeMismatch {
            candidate_sha: candidate.candidate_sha.clone(),
            candidate_tree: tree,
            destination_tree: candidate.tree_sha.clone(),
            left_by: None,
        }
        .into());
    }
    run_git_trimmed(
        path,
        &[
            "merge-base",
            "--is-ancestor",
            &candidate.base_sha,
            &candidate.candidate_sha,
        ],
    )
    .map_err(|_| {
        Error::validation_invalid_argument(
            "promotion.candidate.base_sha",
            "candidate base is not an ancestor of candidate commit",
            Some(candidate.base_sha.clone()),
            None,
        )
    })?;
    Ok(())
}

/// The destination HEAD is neither the candidate's base nor the candidate
/// commit. It names both commits rather than asserting the destination moved:
/// the base may equally have been pinned somewhere the destination never was.
#[derive(Debug)]
pub struct CandidateDestinationBaseMismatch {
    pub expected: String,
    pub actual: String,
}

impl std::fmt::Display for CandidateDestinationBaseMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "candidate destination HEAD {} differs from the candidate base {}: the destination is checked out at neither the expected base nor the candidate commit",
            self.actual, self.expected
        )
    }
}
impl std::error::Error for CandidateDestinationBaseMismatch {}
impl From<CandidateDestinationBaseMismatch> for Error {
    fn from(error: CandidateDestinationBaseMismatch) -> Self {
        Error::new(homeboy_core::ErrorCode::ValidationInvalidArgument, error.to_string(),
            json!({"field": "promotion.candidate.base_sha", "expected": error.expected, "actual": error.actual}))
            .with_source(error)
    }
}

fn resume_promoted_patch_admission(
    options: &AgentTaskPromotionRequest,
    target_path: &Path,
    previous: &Value,
    observation_store: &homeboy_core::observation::ObservationStore,
    replacement_gates: bool,
) -> Result<ResumePromotedPatchAdmission> {
    validate_resume_provenance(options, target_path, previous)?;
    let source_value: Value = serde_json::from_str(&options.source).map_err(|error| {
        Error::validation_invalid_json(
            error,
            Some("agent-task promotion source".to_string()),
            Some(options.source.clone()),
        )
    })?;
    let (source_kind, outcome) = select_outcome(source_value, options.task_id.as_deref())?;
    let _ = observation_store;
    if !replacement_gates {
        if let Some(recorded) = previous.pointer("/provenance/resume_contract/gates") {
            if !proves_same_gates(recorded, &options.gates)? {
                return Err(Error::validation_invalid_argument(
                    "promotion",
                    "promotion resume deterministic gate contract does not match checkpoint",
                    None,
                    None,
                ));
            }
        }
    }
    let commit = outcome.candidate.as_ref().ok_or_else(|| {
        Error::validation_invalid_argument(
            "source.candidate",
            "non-recoverable: checkpoint has no immutable candidate; run a new Cook",
            None,
            None,
        )
        .with_retryable(false)
    })?;
    if previous.get("candidate")
        != Some(
            &serde_json::to_value(commit).map_err(|e| Error::internal_json(e.to_string(), None))?,
        )
    {
        return Err(Error::validation_invalid_argument(
            "source.candidate",
            "resume candidate differs from the recorded candidate commit",
            None,
            None,
        ));
    }
    let run_id = options.source_run_id.as_deref().unwrap_or(&outcome.task_id);
    let reference = format!("refs/homeboy/candidates/{run_id}");
    if run_git_trimmed(target_path, &["rev-parse", "--verify", &reference])
        .ok()
        .as_deref()
        != Some(commit.candidate_sha.as_str())
    {
        return Err(Error::new(homeboy_core::ErrorCode::ValidationInvalidArgument,
            format!("candidate ref missing or changed for run {run_id}: {}", commit.candidate_sha),
            json!({"field":"source.candidate", "kind":"missing_candidate_ref", "run_id":run_id, "candidate_sha":commit.candidate_sha}))
            .with_retryable(false));
    }
    validate_candidate_commit(target_path, commit)?;
    let changed_files = run_git_trimmed(
        target_path,
        &[
            "diff",
            "--name-only",
            &commit.base_sha,
            &commit.candidate_sha,
        ],
    )?
    .lines()
    .map(str::to_string)
    .collect();
    Ok(ResumePromotedPatchAdmission {
        source_kind,
        outcome,
        changed_files,
    })
}

fn prepare_resume_destination(
    options: &AgentTaskPromotionRequest,
    target_path: &Path,
    previous: &Value,
    commit: &crate::agent_task::AgentTaskCandidate,
) -> Result<()> {
    // An applied checkpoint normally needs no materialization. A destination
    // can instead be back at the clean branch head the candidate was staged
    // on: a rebased PR continuation restarts from it, and a Cook that ended
    // without publishing restores it (#20458). Reapply only from that exact
    // recorded base, not from a destination that contains edits or moved to
    // another branch.
    let mut destination_tree = crate::agent_task_candidate_tree::workspace_tree(target_path)?;
    if destination_tree != commit.tree_sha
        && can_reapply_candidate_at_base(options, target_path, previous, commit)
        && run_git_trimmed(target_path, &["rev-parse", "HEAD^{tree}"])? == destination_tree
    {
        super::destination::check_run(target_path, options.source_run_id.as_deref())?;
        super::candidate_bundle::materialize_candidate_tree_with_feedback(
            target_path,
            commit,
            None,
        )?;
        destination_tree = crate::agent_task_candidate_tree::workspace_tree(target_path)?;
    }
    if destination_tree != commit.tree_sha {
        let left_by = super::residue::destination_left_by(target_path, &destination_tree);
        return Err(CandidateTreeMismatch {
            candidate_sha: commit.candidate_sha.clone(),
            candidate_tree: commit.tree_sha.clone(),
            destination_tree,
            left_by,
        }
        .into_resume_error());
    }
    Ok(())
}

fn can_reapply_candidate_at_base(
    options: &AgentTaskPromotionRequest,
    path: &Path,
    previous: &Value,
    candidate: &crate::agent_task::AgentTaskCandidate,
) -> bool {
    let base = candidate.base_sha.as_str();
    if options.dry_run
        || previous.pointer("/target/head").and_then(Value::as_str) != Some(base)
        || previous
            .pointer("/provenance/candidate/fingerprint/tree")
            .and_then(Value::as_str)
            != Some(candidate.tree_sha.as_str())
    {
        return false;
    }
    let target = AgentTaskPromotionTarget::from_worktree(options.to_worktree.clone(), Some(path));
    target.head.as_deref() == Some(base)
        && target.branch.as_deref() == previous.pointer("/target/branch").and_then(Value::as_str)
        && run_git_trimmed(path, &["status", "--porcelain", "--untracked-files=all"])
            .is_ok_and(|status| status.is_empty())
        && homeboy_core::git::pending_merge(path).is_ok_and(|parents| parents.is_empty())
}

pub fn promotion_is_resumable(previous: &Value, rerun_completed_gates: bool) -> bool {
    let status = previous
        .get("status")
        .and_then(|status| AgentTaskPromotionStatus::deserialize(status).ok());
    status.is_some_and(AgentTaskPromotionStatus::applied_without_passing_verdict)
        || (rerun_completed_gates && status == Some(AgentTaskPromotionStatus::Applied))
}

fn validate_resume_provenance(
    options: &AgentTaskPromotionRequest,
    target_path: &Path,
    previous: &Value,
) -> Result<()> {
    if !promotion_is_resumable(previous, options.gates.rerun_completed_gates) {
        return Err(Error::validation_invalid_argument(
            "promotion",
            "promotion resume requires a durable post-apply promotion or an explicit completed-gate rerun for an applied promotion",
            None,
            None,
        ));
    }
    let previous_run = previous
        .get("source_run_id")
        .and_then(Value::as_str)
        .or_else(|| previous.pointer("/source/run_id").and_then(Value::as_str));
    if previous_run != options.source_run_id.as_deref() {
        return Err(Error::validation_invalid_argument(
            "promotion",
            "promotion resume source run does not match the durable post-apply promotion",
            None,
            None,
        ));
    }
    let recorded_worktree = previous.pointer("/target/worktree").and_then(Value::as_str);
    let recorded_path = previous.pointer("/target/path").and_then(Value::as_str);
    if previous.get("to_worktree").and_then(Value::as_str) != Some(options.to_worktree.as_str())
        || recorded_worktree != Some(options.to_worktree.as_str())
        || recorded_path != Some(target_path.to_string_lossy().as_ref())
    {
        // The candidate is already applied in the recorded worktree; name it so
        // the operator can resume there instead of guessing.
        let mut error = Error::validation_invalid_argument(
            "promotion",
            format!(
                "promotion resume target `{}` does not match the durable post-apply promotion, which applied the candidate in `{}` ({})",
                options.to_worktree,
                recorded_worktree.unwrap_or("unknown"),
                recorded_path.unwrap_or("no recorded path"),
            ),
            Some(options.to_worktree.clone()),
            recorded_worktree.map(|worktree| {
                vec![format!(
                    "Resume with --to-worktree {worktree}; the candidate is already applied there."
                )]
            }),
        );
        error.details["recorded_target"] = previous.get("target").cloned().unwrap_or(Value::Null);
        error.details["requested_worktree"] = Value::String(options.to_worktree.clone());
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn promote_with_provider_and_checkpoint_in_observation_store(
    options: AgentTaskPromotionRequest,
    provider: &mut FakePromotionWorkspaceProvider,
    checkpoint: &mut impl FnMut(&AgentTaskPromotionReport) -> Result<()>,
    observation_store: &homeboy_core::observation::ObservationStore,
) -> Result<AgentTaskPromotionReport> {
    with_test_promotion_operations(provider, || {
        promote_with_checkpoint_in_observation_store(options, observation_store, checkpoint)
    })
}

#[cfg(test)]
fn with_test_promotion_operations<T>(
    provider: &mut FakePromotionWorkspaceProvider,
    operation: impl FnOnce() -> T,
) -> T {
    TEST_PROMOTION_OPERATIONS.with(|slot| {
        assert!(slot.borrow().is_none(), "promotion test scopes cannot nest");
        *slot.borrow_mut() = Some(std::mem::take(provider));
        let result = operation();
        *provider = slot.borrow_mut().take().expect("promotion test provider");
        result
    })
}

fn materialized_promotion_workspace() -> Result<Option<PathBuf>> {
    materialized_promotion_workspace_in_context(
        crate::agent_task_lifecycle::execution_runner_id().as_deref(),
    )
}

fn materialized_promotion_workspace_in_context(runner_id: Option<&str>) -> Result<Option<PathBuf>> {
    if runner_id.is_none_or(|runner_id| runner_id.trim().is_empty()) {
        return Ok(None);
    }
    std::fs::canonicalize(std::env::current_dir().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("resolve promotion execution directory".to_string()),
        )
    })?)
    .map(Some)
    .map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("resolve promotion execution directory".to_string()),
        )
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "gate execution requires explicit runtime isolation inputs"
)]
fn verify_promotion_gate(
    cwd: &Path,
    index: usize,
    command: &str,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    runtime_tmpdir: &Path,
    gate_environment: &crate::agent_task_gate::AgentTaskGateEnvironmentPolicy,
    package_artifacts: &[crate::agent_task_gate::AgentTaskGatePackageArtifactRequirement],
) -> Result<crate::agent_task_gate::AgentTaskGateReport> {
    #[cfg(test)]
    if TEST_PROMOTION_OPERATIONS.with(|slot| slot.borrow().is_some()) {
        return TEST_PROMOTION_OPERATIONS.with(|slot| {
            slot.borrow_mut()
                .as_mut()
                .expect("promotion test provider")
                .verify_with_runtime_tmpdir(
                    cwd,
                    index,
                    command,
                    visibility,
                    reveal_policy,
                    runtime_tmpdir,
                    gate_environment,
                    package_artifacts,
                )
        });
    }
    verify_with_runtime_tmpdir(
        cwd,
        index,
        command,
        visibility,
        reveal_policy,
        runtime_tmpdir,
        gate_environment,
        package_artifacts,
    )
}

pub(crate) fn promotion_accepts_outcome_status(status: AgentTaskOutcomeStatus) -> bool {
    matches!(
        status,
        AgentTaskOutcomeStatus::Succeeded
            | AgentTaskOutcomeStatus::CandidateRecoverable
            | AgentTaskOutcomeStatus::NoOp
    )
}

fn promote_with_provider_and_checkpoint_internal(
    options: AgentTaskPromotionRequest,
    checkpoint: &mut impl FnMut(&AgentTaskPromotionReport) -> Result<()>,
    observation_store: &homeboy_core::observation::ObservationStore,
) -> Result<AgentTaskPromotionReport> {
    let _git = homeboy_core::git::fixed_read_scope();
    emit_promotion_progress(
        "apply",
        None,
        Some("validating promotion input".to_string()),
    );
    validate_workspace_handle(&options.to_worktree)?;
    let source_value: Value = serde_json::from_str(&options.source).map_err(|error| {
        Error::validation_invalid_json(
            error,
            Some("agent-task promotion source".to_string()),
            Some(options.source.clone()),
        )
    })?;
    let (source_kind, outcome) = select_outcome(source_value, options.task_id.as_deref())?;

    let failed_candidate_adoption = options.candidate_ref.is_some()
        && outcome.status == AgentTaskOutcomeStatus::Failed
        && has_candidate_adoption_recovery_eligibility(&outcome);
    if !promotion_accepts_outcome_status(outcome.status) && !failed_candidate_adoption {
        let problem = if options.candidate_ref.is_some()
            && outcome.status == AgentTaskOutcomeStatus::Failed
        {
            "immutable candidate adoption requires explicit durable pre-provider recovery eligibility; legacy or provider/test failures remain ineligible. Retry the cook or record a new eligible pre-provider failure through Homeboy."
                .to_string()
        } else {
            format!(
                "promotion requires a succeeded, recoverable-candidate, or no-op outcome; task {} has status {:?}",
                outcome.task_id, outcome.status
            )
        };
        return Err(Error::validation_invalid_argument(
            "source", problem, None, None,
        ));
    }

    if options.candidate_ref.is_none() {
        return promote_candidate(
            &options,
            checkpoint,
            observation_store,
            &source_kind,
            &outcome,
        );
    }

    let mut options = options;
    let harvested_base = release_destination_for_own_candidate(&options, &outcome)?;
    if harvested_base.is_some() {
        options.task_base_sha.clone_from(&harvested_base);
    }
    // Adoption supplies an immutable commit candidate. It intentionally bypasses
    // provider artifact selection, but still uses the ordinary promotion/gates
    // implementation and durable checkpoint.
    let committed_patch =
        adopted_commit(&options, harvested_base.as_deref())?.ok_or_else(|| {
            Error::validation_invalid_argument(
                "candidate_ref",
                "candidate revision contains no changes after the recorded task base",
                options.candidate_ref.clone(),
                None,
            )
        })?;
    promote_committed_changes(
        &options,
        checkpoint,
        observation_store,
        &source_kind,
        &outcome,
        None,
        committed_patch,
    )
}

/// The base of the adopted commit when this attempt itself harvested it. The
/// outcome records that base, so adoption needs no other base evidence, and a
/// superseded attempt's candidate still on the checkout is released exactly as
/// ordinary promotion releases it. Any other commit is the operator's own.
fn release_destination_for_own_candidate(
    options: &AgentTaskPromotionRequest,
    outcome: &AgentTaskOutcome,
) -> Result<Option<String>> {
    let (Some(candidate), Some(path)) = (
        outcome.candidate.as_ref().filter(|candidate| {
            options.candidate_ref.as_deref() == Some(candidate.candidate_sha.as_str())
        }),
        options.source_worktree_path.as_deref(),
    ) else {
        return Ok(None);
    };
    super::destination::check_run(path, options.source_run_id.as_deref())?;
    if align_superseded_head(path, options, outcome, candidate, None)?.is_none() {
        release_base_residue(path, options, outcome, candidate)?;
    }
    Ok(Some(candidate.base_sha.clone()))
}

fn promote_candidate(
    options: &AgentTaskPromotionRequest,
    checkpoint: &mut impl FnMut(&AgentTaskPromotionReport) -> Result<()>,
    observation_store: &homeboy_core::observation::ObservationStore,
    source_kind: &str,
    outcome: &AgentTaskOutcome,
) -> Result<AgentTaskPromotionReport> {
    let candidate = outcome.candidate.as_ref();
    if candidate.is_none()
        && !outcome.is_verified_unchanged_attempt()
        && outcome.status != AgentTaskOutcomeStatus::NoOp
    {
        return Err(Error::validation_invalid_argument(
            "source.candidate",
            "non-recoverable: outcome has changes but no immutable candidate; run a new Cook",
            None,
            None,
        )
        .with_retryable(false));
    }
    let materialized = materialized_promotion_workspace()?;
    let path =
        resolve_promotion_target_path(&options.to_worktree, materialized.as_deref(), None, None)?;
    let Some(commit) = candidate else {
        let target =
            AgentTaskPromotionTarget::from_worktree(options.to_worktree.clone(), path.as_deref());
        let status = AgentTaskPromotionStatus::Gate(GateVerdict::NoChanges);
        return Ok(AgentTaskPromotionReport {
            candidate_ref: None,
            schema: AGENT_TASK_PROMOTION_REPORT_SCHEMA.to_string(),
            status,
            source: promotion_source(source_kind, outcome, options),
            to_worktree: options.to_worktree.clone(),
            operator_notification: promotion_notification_with_gate_summary(status, &target, &[]),
            target,
            candidate: None,
            changed_files: Vec::new(),
            command_evidence: Vec::new(),
            deterministic_gates: Vec::new(),
            gate_results: Vec::new(),
            verified_base: None,
            repository_integrity_evidence: options.repository_integrity_evidence.clone(),
            gate_feedback_baseline: None,
            provenance: json!({"worktree_path": path}),
        });
    };
    let path = path.ok_or_else(|| {
        Error::validation_invalid_argument(
            "to_worktree",
            "candidate destination could not be resolved",
            None,
            None,
        )
    })?;
    super::destination::check_run(&path, options.source_run_id.as_deref())?;
    crate::agent_task_lifecycle::reject_retired_gate_feedback_evidence(
        &outcome.metadata,
        options.source_run_id.as_deref().unwrap_or(&outcome.task_id),
    )?;
    let feedback = outcome.gate_feedback_baseline.as_ref();
    let destination_head_alignment =
        align_superseded_head(&path, options, outcome, commit, feedback)?;
    let destination_residue = if feedback.is_none() && destination_head_alignment.is_none() {
        release_base_residue(&path, options, outcome, commit).map_err(|mut error| {
            error.details["promotion_pre_apply_refusal"] = json!(true);
            error
        })?
    } else {
        None
    };
    let skip_validation =
        options.dry_run && (destination_head_alignment.is_some() || destination_residue.is_some());
    if !skip_validation {
        super::candidate_bundle::validate_destination(&path, commit, feedback).map_err(
            |mut error| {
                error.details["promotion_pre_apply_refusal"] = json!(true);
                if error.details["field"] == "promotion.candidate.base_sha"
                    && error.details["actual"].is_string()
                {
                    error.details["destination"] = json!(path);
                }
                let paths =
                    run_git_trimmed(&path, &["status", "--porcelain", "--untracked-files=all"])
                        .unwrap_or_default();
                if !paths.is_empty() {
                    error.message = format!("{}; destination paths: {paths}", error.message);
                }
                error
            },
        )?;
    }
    let base_tree = run_git_trimmed(
        &path,
        &["rev-parse", &format!("{}^{{tree}}", commit.base_sha)],
    )?;
    let mut changed_files = candidate_changed_files(&path, commit)?;
    let pre_apply_verified_base = Some(AgentTaskPromotionVerifiedBase {
        base: options
            .base_ref
            .clone()
            .unwrap_or_else(|| commit.base_sha.clone()),
        sha: commit.base_sha.clone(),
    });
    if !options.dry_run {
        capture_gate_verified_base(&path, options.base_ref.as_deref())?;
        super::candidate_bundle::materialize_candidate_tree_with_feedback(&path, commit, feedback)?;
    }
    let applied_worktree_path = (!options.dry_run).then_some(path);
    let command_evidence = Vec::new();

    let target = AgentTaskPromotionTarget::from_worktree(
        options.to_worktree.clone(),
        applied_worktree_path.as_deref(),
    );
    let post_apply = if let Some(worktree_path) = applied_worktree_path.as_deref() {
        let report = post_apply_report(
            options,
            source_kind,
            outcome,
            changed_files.clone(),
            command_evidence.clone(),
            target.clone(),
            worktree_path,
            &outcome.schema,
            json!({"candidate_commit": commit, "safety_baseline": {"head": commit.base_sha, "tree": base_tree}, "destination_head_alignment": destination_head_alignment, "destination_residue": destination_residue}),
            pre_apply_verified_base.clone(),
        )?;
        checkpoint(&report)?;
        Some(report)
    } else {
        None
    };
    let mut formatted = None;
    let (gates, verified_base) = if let Some(worktree_path) = applied_worktree_path.as_deref() {
        let verified_base = pre_apply_verified_base;
        (
            run_promotion_gate_round(
                options,
                worktree_path,
                (
                    post_apply
                        .as_ref()
                        .and_then(|report| report.provenance.get("candidate"))
                        .filter(|candidate| !candidate.is_null())
                        .cloned()
                        .map(serde_json::from_value)
                        .transpose()
                        .map_err(|_| {
                            Error::validation_invalid_argument(
                                "promotion.provenance.candidate",
                                "post-apply promotion candidate fingerprint is invalid",
                                None,
                                None,
                            )
                        })?
                        .as_ref(),
                    outcome.candidate.as_ref(),
                ),
                observation_store,
                &[],
                Some(&mut formatted),
            )?,
            verified_base,
        )
    } else {
        (PromotionGateRun::without_gates(options.dry_run), None)
    };
    let (commit, candidate, gate_feedback_baseline, formatting) = if let Some(formatted) = formatted
    {
        changed_files = formatted.changed_files;
        (
            formatted.candidate,
            Some(formatted.fingerprint),
            None,
            Some(formatted.files),
        )
    } else {
        // Gate feedback retains the original pre-gate identity.
        let candidate = post_apply
            .as_ref()
            .and_then(|report| report.provenance.get("candidate").cloned())
            .and_then(|value| serde_json::from_value(value).ok());
        let baseline = match &post_apply {
            Some(report) => report.recorded_gate_feedback_baseline()?.cloned(),
            None => None,
        };
        (commit.clone(), candidate, baseline, None)
    };
    let operator_notification =
        promotion_notification_with_gate_summary(gates.status, &target, &gates.deterministic_gates);
    let mut operator_notification = operator_notification;
    attach_setup_retry_command(
        &mut operator_notification,
        gates.status,
        options.source_run_id.as_deref(),
    );
    Ok(AgentTaskPromotionReport {
        candidate_ref: None,
        schema: AGENT_TASK_PROMOTION_REPORT_SCHEMA.to_string(),
        status: gates.status,
        source: promotion_source(source_kind, outcome, options),
        to_worktree: options.to_worktree.clone(),
        target,
        candidate: Some(commit.clone()),
        changed_files,
        command_evidence,
        deterministic_gates: gates.deterministic_gates,
        gate_results: gates.gate_results,
        verified_base,
        repository_integrity_evidence: options.repository_integrity_evidence.clone(),
        gate_feedback_baseline,
        provenance: json!({
            "source_schema": outcome.schema,
            "candidate_commit": commit,
            "lint_formatting_files": formatting,
            "safety_baseline": {"head": commit.base_sha, "tree": base_tree},
            "destination_head_alignment": destination_head_alignment,
            "destination_residue": destination_residue,
            "resume_contract": post_apply.as_ref().and_then(|report| report.provenance.get("resume_contract")),
            "worktree_path": applied_worktree_path,
            "dependencies_materialized": gates.dependencies_materialized,
            "candidate_checkout_setup": gates.candidate_setup,
            "destination_gate_setup": gates.destination_gate_setup,
            "candidate_checkout": gates.candidate_checkout,
            "candidate": candidate,
            "destination_baseline": candidate,
        }),
        operator_notification,
    })
}

fn candidate_changed_files(
    path: &Path,
    candidate: &crate::agent_task::AgentTaskCandidate,
) -> Result<Vec<String>> {
    Ok(run_git_trimmed(
        path,
        &[
            "diff",
            "--name-only",
            &candidate.base_sha,
            &candidate.candidate_sha,
        ],
    )?
    .lines()
    .map(str::to_owned)
    .collect())
}

/// Supersede a destination head that a newer candidate replaces: the exact
/// local head PR resolution ignored, or an earlier attempt's recorded Homeboy
/// candidate on the same base. A retry builds its candidate from the base, so
/// the earlier candidate a prior promotion left at HEAD is not unrelated work.
/// A head the candidate itself advanced is rewound the same way (see
/// [`candidate_advanced_destination_ref`]). Any other movement stays refused
/// by `validate_destination`.
///
/// When gate feedback names the superseded head as its baseline, the head
/// moves back to the base with that candidate's tree kept staged: the shape
/// feedback layers the new candidate onto.
fn align_superseded_head(
    path: &Path,
    options: &AgentTaskPromotionRequest,
    outcome: &AgentTaskOutcome,
    candidate: &crate::agent_task::AgentTaskCandidate,
    feedback: Option<&crate::agent_task::AgentTaskCandidate>,
) -> Result<Option<Value>> {
    let head = run_git_trimmed(path, &["rev-parse", "HEAD"])?;
    if head == candidate.base_sha || head == candidate.candidate_sha {
        return Ok(None);
    }
    let resolution = &outcome.metadata["source_provenance"]["cook_pr_head_resolution"];
    let ignored_pr_head = resolution["local_head_ignored"].as_bool() == Some(true)
        && resolution["remote_head"].as_str() == Some(candidate.base_sha.as_str())
        && resolution["local_head"].as_str() == Some(head.as_str());
    let run_id = options.source_run_id.as_deref().unwrap_or(&outcome.task_id);
    let reference = format!(
        "refs/homeboy/superseded/{}",
        homeboy_core::paths::sanitize_path_segment(run_id)
    );
    if feedback.is_none() && candidate_advanced_destination_ref(path, &head, candidate)? {
        validate_candidate_commit(path, candidate)?;
        let mut alignment = json!({"from": head, "to": candidate.base_sha, "ref": reference});
        if options.dry_run {
            alignment["dry_run"] = json!(true);
            return Ok(Some(alignment));
        }
        run_git_trimmed(path, &["update-ref", &reference, &head, ""])?;
        // Ref-only: the index and working tree already hold the base.
        run_git_trimmed(
            path,
            &[
                "update-ref",
                "-m",
                "homeboy: rewind destination to candidate base",
                "HEAD",
                &candidate.base_sha,
                &head,
            ],
        )?;
        return Ok(Some(alignment));
    }
    if !ignored_pr_head && !is_superseded_candidate(path, &head, &candidate.base_sha)? {
        return Ok(None);
    }
    validate_candidate_commit(path, candidate)?;
    // Never discard edits: residue is snapshotted first, and only state that
    // is exactly a recorded Homeboy candidate is released.
    let residue = super::residue::release_homeboy_residue(path, run_id, options.dry_run)?;
    if options.dry_run {
        let mut alignment =
            json!({"from": head, "to": candidate.base_sha, "ref": reference, "dry_run": true});
        if let Some(residue) = residue {
            alignment["residue"] = residue;
        }
        return Ok(Some(alignment));
    }
    // Create-only: never overwrite an earlier saved head.
    run_git_trimmed(path, &["update-ref", &reference, &head, ""])?;
    let feedback_baseline = feedback.is_some_and(|baseline| baseline.candidate_sha == head);
    let mode = if feedback_baseline {
        "--soft"
    } else {
        "--keep"
    };
    run_git_trimmed(path, &["reset", mode, &candidate.base_sha])?;
    let mut alignment = json!({"from": head, "to": candidate.base_sha, "ref": reference});
    if let Some(residue) = residue {
        alignment["residue"] = residue;
    }
    Ok(Some(alignment))
}

/// A destination on the candidate base that still holds an earlier Homeboy
/// candidate staged (a superseded attempt's promotion or alignment) is
/// snapshotted and released before the newer candidate lands. A destination
/// that already holds this candidate's tree is left to candidate recovery.
fn release_base_residue(
    path: &Path,
    options: &AgentTaskPromotionRequest,
    outcome: &AgentTaskOutcome,
    candidate: &crate::agent_task::AgentTaskCandidate,
) -> Result<Option<Value>> {
    if run_git_trimmed(path, &["rev-parse", "HEAD"])? != candidate.base_sha
        || run_git_trimmed(path, &["status", "--porcelain", "--untracked-files=all"])?.is_empty()
    {
        return Ok(None);
    }
    validate_candidate_commit(path, candidate)?;
    if super::committed_changes::recover_candidate_destination(
        path,
        &candidate.candidate_sha,
        Some(&candidate.base_sha),
        true,
    )? {
        return Ok(None);
    }
    let run_id = options.source_run_id.as_deref().unwrap_or(&outcome.task_id);
    super::residue::release_homeboy_residue(path, run_id, options.dry_run)
}

/// The attempt workspace is a linked worktree of the destination repository,
/// so it shares the destination's branches: an attempt that checks out the
/// destination branch and commits there (for example merging the default
/// branch in) advances the destination ref, not just its own workspace. The
/// destination checkout still holds the base tree, and HEAD names a commit on
/// the candidate's own history. That movement is the candidate, not
/// concurrent work; every commit it added stays reachable through the
/// candidate once the base is restored.
fn candidate_advanced_destination_ref(
    path: &Path,
    head: &str,
    candidate: &crate::agent_task::AgentTaskCandidate,
) -> Result<bool> {
    let on_candidate_history = run_git_trimmed(
        path,
        &["merge-base", "--is-ancestor", &candidate.base_sha, head],
    )
    .is_ok()
        && run_git_trimmed(
            path,
            &[
                "merge-base",
                "--is-ancestor",
                head,
                &candidate.candidate_sha,
            ],
        )
        .is_ok();
    Ok(on_candidate_history
        && run_git_trimmed(path, &["write-tree"])?
            == run_git_trimmed(
                path,
                &["rev-parse", &format!("{}^{{tree}}", candidate.base_sha)],
            )?
        && run_git_trimmed(path, &["diff", "--name-only"])?.is_empty()
        && run_git_trimmed(path, &["ls-files", "--others", "--exclude-standard"])?.is_empty())
}

/// An earlier Homeboy candidate on `base`: a recorded candidate ref points at
/// `head`, and `head` descends from `base`.
fn is_superseded_candidate(path: &Path, head: &str, base: &str) -> Result<bool> {
    let recorded = run_git_trimmed(
        path,
        &[
            "for-each-ref",
            "--points-at",
            head,
            "--format=%(refname)",
            "refs/homeboy/candidates/",
        ],
    )?;
    Ok(!recorded.is_empty()
        && run_git_trimmed(path, &["merge-base", "--is-ancestor", base, head]).is_ok())
}

fn valid_git_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn has_candidate_adoption_recovery_eligibility(outcome: &AgentTaskOutcome) -> bool {
    let eligibility = outcome
        .metadata
        .get("candidate_adoption_recovery")
        .or_else(|| outcome.outputs.get("candidate_adoption_recovery"));
    eligibility
        .filter(|value| {
            crate::agent_task_lifecycle::candidate_adoption_recovery_eligibility(value).is_some()
        })
        .is_some()
}

#[cfg(test)]
mod declared_base_tests {
    use super::*;

    #[test]
    fn promotion_gate_run_dir_disposes_success_and_failure_explicitly() {
        let _guard = homeboy_core::test_support::home_env_guard();
        let root = tempfile::tempdir().expect("runtime root");
        std::env::set_var("HOMEBOY_RUNTIME_TMPDIR", root.path());

        let success = homeboy_core::engine::run_dir::RunDir::create().expect("success run");
        let success_path = success.path().to_path_buf();
        finish_promotion_gate_run_dir(&success, true);
        assert!(!success_path.exists());

        let failure = homeboy_core::engine::run_dir::RunDir::create().expect("failure run");
        let failure_path = failure.path().to_path_buf();
        finish_promotion_gate_run_dir(&failure, false);
        assert!(failure_path.exists());
        std::env::remove_var("HOMEBOY_RUNTIME_TMPDIR");
    }

    use homeboy_test_support::git::run as git;

    #[test]
    fn declared_base_capture_is_immune_to_unrelated_fetch_head_activity() {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-b", "main"]);
        git(repo.path(), &["config", "user.email", "test@example.com"]);
        git(repo.path(), &["config", "user.name", "Test"]);
        std::fs::write(repo.path().join("base"), "base").unwrap();
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-m", "main"]);
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare"]);
        git(
            repo.path(),
            &["remote", "add", "origin", remote.path().to_str().unwrap()],
        );
        git(repo.path(), &["push", "-u", "origin", "main"]);
        let main_sha = homeboy_test_support::git::head(repo.path());
        git(repo.path(), &["checkout", "-b", "other"]);
        std::fs::write(repo.path().join("other"), "other").unwrap();
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-m", "other"]);
        git(repo.path(), &["push", "origin", "other"]);
        git(repo.path(), &["checkout", "main"]);

        let captured = capture_declared_base(repo.path(), Some("main"))
            .expect("capture main")
            .expect("declared base");
        git(repo.path(), &["fetch", "origin", "refs/heads/other"]);

        assert_eq!(captured.base, "main");
        assert_eq!(captured.sha, main_sha);
        assert!(homeboy_test_support::git::output(
            repo.path(),
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/homeboy/promotion/base"
            ]
        )
        .is_empty());
    }

    /// #15017: a PR branch ahead of a base that advanced during the Cook runs
    /// its gates on the fork point, not on the live tip promotion observed.
    #[test]
    fn gate_verified_base_is_where_the_destination_meets_the_moved_base() {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-b", "main"]);
        git(repo.path(), &["config", "user.email", "test@example.com"]);
        git(repo.path(), &["config", "user.name", "Test"]);
        std::fs::write(repo.path().join("shared"), "base").unwrap();
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-m", "main"]);
        let fork = homeboy_test_support::git::output(repo.path(), &["rev-parse", "HEAD"]);
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare"]);
        git(
            repo.path(),
            &["remote", "add", "origin", remote.path().to_str().unwrap()],
        );
        git(repo.path(), &["checkout", "-b", "pr"]);
        std::fs::write(repo.path().join("shared"), "pr").unwrap();
        git(repo.path(), &["commit", "-am", "existing PR commit"]);
        git(repo.path(), &["checkout", "main"]);
        std::fs::write(repo.path().join("shared"), "advanced").unwrap();
        git(repo.path(), &["commit", "-am", "advance main"]);
        git(repo.path(), &["push", "origin", "main"]);
        git(repo.path(), &["checkout", "pr"]);

        let verified = capture_gate_verified_base(repo.path(), Some("main"))
            .expect("capture main")
            .expect("declared base");

        assert_eq!(verified.base, "main");
        assert_eq!(verified.sha, fork);
    }

    #[cfg(unix)]
    fn write_git_fixture(dir: &Path, script: &str) -> PathBuf {
        let git = dir.join("git");
        homeboy_test_support::write_executable(&git, script, 0o755).expect("write Git fixture");

        git
    }

    #[cfg(unix)]
    #[test]
    fn declared_base_transport_failure_is_retryable_and_preserves_redacted_proxy_requirements() {
        let fixture_dir = tempfile::tempdir().expect("fixture directory");
        let git = write_git_fixture(
            fixture_dir.path(),
            "#!/bin/sh\ntest \"$HTTPS_PROXY\" = socks5://proxy.example.test:8080 || exit 91\nprintf '%s\\n' 'fatal: unable to access https://git-user:git-secret@proxy.example.test/repository: Failed to connect to proxy' >&2\nexit 1\n",
        );

        let error = capture_declared_base_with_git_and_timeout(
            fixture_dir.path(),
            Some("main"),
            git.to_str().expect("utf8 fixture path"),
            &[(
                "HTTPS_PROXY".to_string(),
                "socks5://proxy.example.test:8080".to_string(),
            )],
            Duration::from_secs(1),
        )
        .expect_err("transport failure");

        assert_eq!(error.retryable, Some(true));
        assert_eq!(error.code.as_str(), "git.transient_transport");
        assert_eq!(
            error.details["git_base_preflight"]["retry_disposition"],
            "retryable_transport_failure"
        );
        assert_eq!(error.details["git_base_preflight"]["subphase"], "ls-remote");
        assert_eq!(
            error.details["git_base_preflight"]["required_environment"],
            json!(["HTTPS_PROXY"])
        );
        assert_eq!(error.details["git_base_preflight"]["proxy_detected"], true);
        assert_eq!(error.details["git_base_preflight"]["proxy_forwarded"], true);
        let stderr = error.details["git_base_preflight"]["git_stderr"]
            .as_str()
            .expect("sanitized git stderr");
        assert!(stderr.contains("Failed to connect to proxy"));
        assert!(error.message.contains("Failed to connect to proxy"));
        assert!(!error.message.contains("git-secret"));
        assert!(!error.message.contains("git-user"));
        assert!(!stderr.contains("git-secret"));
        assert!(!stderr.contains("git-user"));
        assert!(!error.details.to_string().contains("git-secret"));
        assert!(!error.message.contains("resolveing"));
    }

    /// An origin with one commit, a repo whose `origin` points at it, and the
    /// real git binary a wrapper fixture can delegate to.
    #[cfg(unix)]
    fn origin_with_clone_and_real_git() -> (tempfile::TempDir, tempfile::TempDir, String) {
        let origin = tempfile::tempdir().expect("origin");
        git(origin.path(), &["init", "-b", "main"]);
        git(
            origin.path(),
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--allow-empty",
                "-m",
                "base",
            ],
        );
        let repo = tempfile::tempdir().expect("repo");
        git(repo.path(), &["init", "-b", "main"]);
        git(
            repo.path(),
            &["remote", "add", "origin", origin.path().to_str().unwrap()],
        );
        let real_git = String::from_utf8(
            Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        (origin, repo, real_git)
    }

    /// A resolver outage outlasts a sub-second retry burst. The preflight keeps
    /// retrying within its window, so the Cook resolves its base once DNS is
    /// back instead of failing the terminal continuation.
    #[cfg(unix)]
    #[test]
    fn declared_base_rides_out_a_resolver_outage() {
        let (origin, repo, real_git) = origin_with_clone_and_real_git();
        let fixture_dir = tempfile::tempdir().expect("fixture directory");
        let failures = fixture_dir.path().join("failures");
        let git_bin = write_git_fixture(
            fixture_dir.path(),
            &format!(
                "#!/bin/sh
if [ \"$1\" = ls-remote ] && [ $(wc -c < {failures} 2>/dev/null || echo 0) -lt 3 ]; then printf x >> {failures}; echo \"fatal: unable to access 'https://github.com/acme/repo.git/': Could not resolve host: github.com\" >&2; exit 128; fi\nexec {real_git} \"$@\"\n",
                failures = failures.display(),
                real_git = real_git.trim(),
            ),
        );

        let base = capture_declared_base_with_git_and_timeout(
            repo.path(),
            Some("main"),
            git_bin.to_str().expect("utf8 fixture path"),
            &[],
            Duration::from_secs(2),
        )
        .expect("the base resolves once the resolver recovers")
        .expect("declared base");

        assert_eq!(std::fs::read_to_string(&failures).unwrap(), "xxx");
        assert_eq!(
            base.sha,
            homeboy_test_support::git::output(origin.path(), &["rev-parse", "HEAD"])
        );
    }

    /// A single `ls-remote` that exceeds its deadline is retried in place, so
    /// one slow transport round trip does not end the terminal continuation.
    #[cfg(unix)]
    #[test]
    fn declared_base_ls_remote_deadline_is_retried_in_place() {
        let (origin, repo, real_git) = origin_with_clone_and_real_git();
        let fixture_dir = tempfile::tempdir().expect("fixture directory");
        let stalled = fixture_dir.path().join("stalled");
        let git_bin = write_git_fixture(
            fixture_dir.path(),
            &format!(
                "#!/bin/sh\nif [ \"$1\" = ls-remote ] && [ ! -e {stalled} ]; then touch {stalled}; exec sleep 10; fi\nexec {real_git} \"$@\"\n",
                stalled = stalled.display(),
                real_git = real_git.trim(),
            ),
        );

        let base = capture_declared_base_with_git_and_timeout(
            repo.path(),
            Some("main"),
            git_bin.to_str().expect("utf8 fixture path"),
            &[],
            Duration::from_millis(800),
        )
        .expect("the retried ls-remote resolves the base")
        .expect("declared base");

        assert!(stalled.exists(), "the first ls-remote must have stalled");
        assert_eq!(
            base.sha,
            homeboy_test_support::git::output(origin.path(), &["rev-parse", "HEAD"])
        );
    }

    /// #20574: the base fetch is bounded by a stall deadline, not a wall clock.
    /// A fetch that keeps reporting progress for longer than the stall budget
    /// succeeds; one that goes silent fails with the retryable transport error.
    #[cfg(unix)]
    #[test]
    fn declared_base_fetch_survives_slow_progress_and_fails_on_stall() {
        let fixture_dir = tempfile::tempdir().expect("fixture directory");
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let fake_git = |name: &str, fetch: &str| {
            let dir = fixture_dir.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            write_git_fixture(
                &dir,
                &format!(
                    "#!/bin/sh\ncase \"$1\" in\nls-remote) printf '%s\\trefs/heads/main\\n' {sha} ;;\nfetch) {fetch} ;;\nrev-parse) case \"$*\" in *--quiet*) exit 1 ;; esac; printf '%s\\n' {sha} ;;\n*) exit 2 ;;\nesac\n"
                ),
            )
        };
        let progressing = fake_git(
            "progressing",
            "for i in 1 2 3 4 5 6 7 8 9 10; do echo \"Receiving objects: ${i}0%\" >&2; sleep 0.2; done",
        );
        let stalled = fake_git(
            "stalled",
            "echo 'Receiving objects: 10%' >&2; exec sleep 30",
        );
        let repo = tempfile::tempdir().expect("repo");
        git(repo.path(), &["init", "-b", "main"]);
        let stall_budget = Duration::from_millis(1000);

        let started = Instant::now();
        let base = capture_declared_base_with_git_and_timeout(
            repo.path(),
            Some("main"),
            progressing.to_str().unwrap(),
            &[],
            stall_budget,
        )
        .expect("a progressing fetch outlives the stall budget")
        .expect("declared base");
        assert!(started.elapsed() > stall_budget);
        assert_eq!(base.sha, sha);

        let error = capture_declared_base_with_git_and_timeout(
            repo.path(),
            Some("main"),
            stalled.to_str().unwrap(),
            &[],
            stall_budget,
        )
        .expect_err("a silent fetch stalls");
        assert_eq!(error.retryable, Some(true));
        let preflight = &error.details["git_base_preflight"];
        assert_eq!(
            preflight["retry_disposition"],
            "retryable_transport_failure"
        );
        assert_eq!(preflight["subphase"], "fetch");
        assert!(error.message.contains("no progress"), "{}", error.message);
    }

    /// #20063: Cooks finishing together on one repository coalesce their base
    /// fetch, and a waiter queued behind a live sibling's authority keeps a
    /// full fetch budget instead of the remainder of a shared deadline.
    #[cfg(unix)]
    #[test]
    fn concurrent_declared_base_fetches_coalesce_behind_a_live_sibling() {
        let (origin, repo, real_git) = origin_with_clone_and_real_git();
        let fixture_dir = tempfile::tempdir().expect("fixture directory");
        let fetches = fixture_dir.path().join("fetches");
        let git_bin = write_git_fixture(
            fixture_dir.path(),
            &format!(
                "#!/bin/sh\nif [ \"$1\" = fetch ]; then printf x >> {fetches}; sleep 0.2; fi\nexec {real_git} \"$@\"\n",
                fetches = fetches.display(),
                real_git = real_git.trim(),
            ),
        );
        let git_bin = git_bin.to_str().expect("utf8 fixture path").to_string();
        let timeout = Duration::from_secs(2);

        // A live sibling holds remote-tracking authority longer than one
        // fetch deadline, then releases it.
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let sibling_repo = repo.path().to_path_buf();
        let sibling = std::thread::spawn(move || {
            homeboy_core::git::with_remote_tracking_authority_until(
                &sibling_repo,
                "sibling Cook fetch",
                Instant::now() + Duration::from_secs(30),
                |_| {
                    held_tx.send(()).expect("held");
                    std::thread::sleep(timeout + Duration::from_millis(500));
                    Ok(())
                },
            )
        });
        held_rx.recv().expect("sibling holds authority");

        let waiters = (0..4)
            .map(|_| {
                let repo = repo.path().to_path_buf();
                let git_bin = git_bin.clone();
                std::thread::spawn(move || {
                    capture_declared_base_with_git_and_timeout(
                        &repo,
                        Some("main"),
                        &git_bin,
                        &[],
                        timeout,
                    )
                })
            })
            .collect::<Vec<_>>();
        let tip = homeboy_test_support::git::output(origin.path(), &["rev-parse", "HEAD"]);
        for waiter in waiters {
            let base = waiter
                .join()
                .expect("waiter thread")
                .expect("waiter succeeds once the live sibling releases")
                .expect("declared base");
            assert_eq!(base.sha, tip);
        }
        sibling
            .join()
            .expect("sibling thread")
            .expect("sibling authority");
        assert_eq!(
            std::fs::read_to_string(&fetches).unwrap(),
            "x",
            "concurrent fetches of one verified base must coalesce into one"
        );
        assert_eq!(
            homeboy_test_support::git::output(
                repo.path(),
                &["rev-parse", "refs/remotes/origin/main"]
            ),
            tip
        );
    }

    #[cfg(unix)]
    #[test]
    fn declared_base_timeout_surfaces_subphase_stderr_and_budget() {
        let repo = tempfile::tempdir().expect("repo");
        let store = homeboy_core::observation::ObservationStore::open_initialized_at(
            repo.path().join("observe.db"),
        )
        .unwrap();
        let run_id = store
            .start_run(homeboy_core::observation::NewRunRecordBuilder::new("agent-task").build())
            .unwrap()
            .id;
        let _timing = homeboy_core::observation::phase_context::for_run(&store, &run_id);
        git(repo.path(), &["init", "-b", "main"]);
        git(
            repo.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://git-user:git-secret@github.example.com/acme/repo.git",
            ],
        );
        let fixture_dir = tempfile::tempdir().expect("fixture directory");
        let git_bin = write_git_fixture(
            fixture_dir.path(),
            "#!/bin/sh\necho 'fatal: unable to access https://git-user:git-secret@github.example.com/acme/repo.git: Connection timed out' >&2\nsleep 0.3\nexec sleep 10\n",
        );

        let started = Instant::now();
        let error = capture_declared_base_with_git_and_timeout(
            repo.path(),
            Some("main"),
            git_bin.to_str().expect("utf8 fixture path"),
            &[],
            Duration::from_millis(800),
        )
        .expect_err("bounded transport timeout");

        // Three bounded attempts, then the transport failure surfaces.
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(error.retryable, Some(true));
        let preflight = &error.details["git_base_preflight"];
        assert_eq!(preflight["phase"], "resolve");
        assert_eq!(preflight["subphase"], "ls-remote");
        assert_eq!(preflight["timeout_ms"], 800);
        let spans = store.phase_spans(&run_id).unwrap();
        assert_eq!(spans.spans[0].id, "resolve.git_base.resolve");
        assert_eq!(
            spans.spans[0].status,
            homeboy_engine_primitives::phase_timing::PhaseStatus::Failed
        );
        assert!(spans.spans[0].duration_ms.unwrap() >= 800.0);
        assert_eq!(preflight["base_ref"], "main");
        assert_eq!(preflight["proxy_detected"], false);
        assert_eq!(preflight["proxy_forwarded"], false);
        let remote = preflight["remote"].as_str().expect("remote");
        assert!(remote.contains("github.example.com/acme/repo.git"));
        assert!(!remote.contains("git-secret"));
        assert!(!remote.contains("git-user"));
        let stderr = preflight["git_stderr"]
            .as_str()
            .expect("sanitized git stderr");
        assert!(stderr.contains("Connection timed out"));
        assert!(error.message.contains("Connection timed out"));
        assert!(!stderr.contains("git-secret"));
        assert!(!stderr.contains("git-user"));
        assert!(error.message.contains("ls-remote"));
        assert!(error.message.contains("800ms"));
        assert!(!error.message.contains("resolveing"));
        assert!(!error.message.contains("git-secret"));
    }

    #[cfg(unix)]
    #[test]
    fn declared_base_configured_deadline_allows_slower_healthy_resolve() {
        let repo = tempfile::tempdir().expect("repo");
        git(repo.path(), &["init", "-b", "main"]);
        let fixture_dir = tempfile::tempdir().expect("fixture directory");
        let git_bin = write_git_fixture(
            fixture_dir.path(),
            "#!/bin/sh\ncase \"$1\" in\nls-remote)\n  sleep 0.2\n  printf '%s\\n' '0123456789abcdef0123456789abcdef01234567\trefs/heads/main'\n  ;;\nfetch) ;;\nrev-parse) printf '%s\\n' '0123456789abcdef0123456789abcdef01234567' ;;\n*) exit 2 ;;\nesac\n",
        );

        let captured = capture_declared_base_with_git_and_timeout(
            repo.path(),
            Some("main"),
            git_bin.to_str().expect("utf8 fixture path"),
            &[],
            // Generous enough for three forked fixtures under a loaded parallel
            // suite; `declared_base_timeout_surfaces_subphase_stderr_and_budget`
            // owns expiry.
            Duration::from_secs(10),
        )
        .expect("healthy resolve within configured budget")
        .expect("declared base");

        assert_eq!(captured.base, "main");
        assert_eq!(captured.sha, "0123456789abcdef0123456789abcdef01234567");
    }

    #[test]
    fn declared_base_git_timeout_honours_operator_override() {
        let _guard =
            homeboy_core::test_support::EnvVarGuard::set(DECLARED_BASE_GIT_TIMEOUT_ENV, "45");
        assert_eq!(declared_base_git_timeout(), Duration::from_secs(45));
        drop(_guard);
        let _zero =
            homeboy_core::test_support::EnvVarGuard::set(DECLARED_BASE_GIT_TIMEOUT_ENV, "0");
        assert_eq!(
            declared_base_git_timeout(),
            DEFAULT_DECLARED_BASE_GIT_TIMEOUT
        );
    }

    #[cfg(unix)]
    #[test]
    fn declared_base_github_host_proxy_is_forwarded_to_spawned_git() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let _https = homeboy_core::test_support::EnvVarGuard::unset("HTTPS_PROXY");
            let _https_lc = homeboy_core::test_support::EnvVarGuard::unset("https_proxy");
            let _http = homeboy_core::test_support::EnvVarGuard::unset("HTTP_PROXY");
            let _http_lc = homeboy_core::test_support::EnvVarGuard::unset("http_proxy");
            let _all = homeboy_core::test_support::EnvVarGuard::unset("ALL_PROXY");
            let _all_lc = homeboy_core::test_support::EnvVarGuard::unset("all_proxy");

            let config_dir = home.path().join(".config/homeboy");
            std::fs::create_dir_all(&config_dir).expect("config dir");
            std::fs::write(
                config_dir.join("homeboy.json"),
                r#"{"github_hosts":{"github.example.com":{"proxy":"socks5://127.0.0.1:8080"}}}"#,
            )
            .expect("write host proxy config");
            homeboy_core::defaults::reset_config_cache_for_test();

            let repo = tempfile::tempdir().expect("repo");
            git(repo.path(), &["init", "-b", "main"]);
            git(
                repo.path(),
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.example.com/acme/repo.git",
                ],
            );

            let env = transport_environment(repo.path());
            assert!(
                env.contains(&(
                    "HTTPS_PROXY".to_string(),
                    "socks5://127.0.0.1:8080".to_string()
                )),
                "host proxy must be collected for git: {env:?}"
            );

            let fixture_dir = tempfile::tempdir().expect("fixture directory");
            let git_bin = write_git_fixture(
                fixture_dir.path(),
                "#!/bin/sh\ntest \"$HTTPS_PROXY\" = socks5://127.0.0.1:8080 || exit 91\nprintf '%s\\n' 'fatal: unable to access https://github.example.com/acme/repo.git: Failed to connect to proxy' >&2\nexit 1\n",
            );

            let error = capture_declared_base_with_git_and_timeout(
                repo.path(),
                Some("main"),
                git_bin.to_str().expect("utf8 fixture path"),
                &env,
                Duration::from_millis(250),
            )
            .expect_err("proxy-aware transport failure");

            assert_eq!(error.details["git_base_preflight"]["proxy_detected"], true);
            assert_eq!(error.details["git_base_preflight"]["proxy_forwarded"], true);
            assert_ne!(
                error.details["git_base_preflight"]["required_environment"],
                json!([])
            );
        });
    }

    /// SSH credential failures are transport evidence whatever the remote is
    /// called; a hostname alone is not, so an invalid ref on a host named
    /// `proxy.example.test` stays a validation failure.
    #[test]
    fn git_transport_failure_is_classified_by_evidence_not_hostname() {
        for (stderr, transport) in [
            (
                "git@github.example: Permission denied (publickey).\nfatal: Could not read from remote repository.",
                true,
            ),
            (
                "sign_and_send_pubkey: signing failed for ECDSA from agent: agent refused operation",
                true,
            ),
            ("Host key verification failed.", true),
            (
                "fatal: couldn't find remote ref refs/heads/nope on proxy.example.test",
                false,
            ),
        ] {
            assert_eq!(is_git_transport_failure(stderr), transport, "{stderr}");
        }
    }

    #[test]
    fn materialized_workspace_is_the_lab_execution_checkout() {
        assert!(materialized_promotion_workspace_in_context(None)
            .expect("local native promotion")
            .is_none());

        let workspace =
            materialized_promotion_workspace_in_context(Some("runner-1")).expect("runner checkout");
        assert_eq!(
            workspace,
            std::env::current_dir().and_then(std::fs::canonicalize).ok()
        );
    }
}

fn promote_committed_changes(
    options: &AgentTaskPromotionRequest,
    checkpoint: &mut impl FnMut(&AgentTaskPromotionReport) -> Result<()>,
    observation_store: &homeboy_core::observation::ObservationStore,
    source_kind: &str,
    outcome: &AgentTaskOutcome,
    artifact: Option<&AgentTaskArtifact>,
    committed_patch: AdoptionAdmission,
) -> Result<AgentTaskPromotionReport> {
    let mut outcome = outcome.clone();
    outcome.candidate = Some(crate::agent_task::AgentTaskCandidate {
        excluded_dependency_paths: outcome
            .candidate
            .as_ref()
            .filter(|candidate| candidate.candidate_sha == committed_patch.candidate)
            .map_or(0, |candidate| candidate.excluded_dependency_paths),
        base_sha: committed_patch.base_ref.clone(),
        candidate_sha: committed_patch.candidate.clone(),
        tree_sha: committed_patch.tree_sha.clone(),
    });
    let _ = artifact;
    let changed_files: Vec<String> = run_git_trimmed(
        options
            .source_worktree_path
            .as_deref()
            .expect("validated source"),
        &[
            "diff",
            "--name-only",
            &committed_patch.base_ref,
            &committed_patch.candidate,
        ],
    )?
    .lines()
    .map(str::to_string)
    .collect();
    let materialized_workspace = materialized_promotion_workspace()?;
    // The committed delta was read from the source workspace at its candidate
    // HEAD. When that workspace is also the promotion destination (adoption,
    // or a candidate committed directly on the declared destination), the
    // destination already holds the candidate: re-applying it onto itself can
    // never succeed, so let apply verify it is already present instead.
    let source_is_destination = || {
        let source = options.source_worktree_path.as_deref()?;
        let source = std::fs::canonicalize(source).ok()?;
        let destination = resolve_promotion_target_path(
            &options.to_worktree,
            materialized_workspace.as_deref(),
            None,
            None,
        )
        .ok()??;
        (source == destination).then_some(source)
    };
    let trusted_unpushed_candidate_destination = if options.candidate_ref.is_some() {
        options.source_worktree_path.clone()
    } else {
        source_is_destination()
    }
    .map(|path| TrustedUnpushedCandidateDestination {
        path,
        head: committed_patch.candidate.clone(),
    });
    // Keep committed-change promotion on the same atomic base-validation
    // boundary as artifact promotion: no apply or checkpoint may precede a
    // failed declared base lookup.
    let pre_apply_verified_base = if !options.dry_run {
        capture_declared_base_before_apply(
            &options.to_worktree,
            materialized_workspace.as_deref(),
            trusted_unpushed_candidate_destination.as_ref(),
            None,
            options.base_ref.as_deref(),
        )?
    } else {
        None
    };
    let base_verified_before_apply = pre_apply_verified_base.is_some()
        || options
            .base_ref
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty);
    let path = resolve_promotion_target_path(
        &options.to_worktree,
        materialized_workspace.as_deref(),
        trusted_unpushed_candidate_destination.as_ref(),
        None,
    )?
    .ok_or_else(|| {
        Error::validation_invalid_argument(
            "to_worktree",
            "candidate destination unavailable",
            None,
            None,
        )
    })?;
    super::destination::check_run(&path, options.source_run_id.as_deref())?;
    validate_candidate_commit(
        &path,
        outcome.candidate.as_ref().expect("adopted candidate"),
    )?;
    if !options.dry_run {
        run_git_trimmed(&path, &["reset", "--hard", &committed_patch.candidate])?;
        if let Some(run_id) = options.source_run_id.as_deref() {
            run_git_trimmed(
                &path,
                &[
                    "update-ref",
                    &format!("refs/homeboy/candidates/{run_id}"),
                    &committed_patch.candidate,
                ],
            )?;
        }
    }
    let command_evidence = Vec::new();
    let applied_worktree_path = (!options.dry_run).then_some(path);
    let target = AgentTaskPromotionTarget::from_worktree(
        options.to_worktree.clone(),
        applied_worktree_path.as_deref(),
    );
    let post_apply = if let Some(path) = applied_worktree_path.as_deref() {
        let report = post_apply_report(
            options,
            source_kind,
            &outcome,
            changed_files.clone(),
            command_evidence.clone(),
            target.clone(),
            path,
            &outcome.schema,
            artifact
                .map(|artifact| artifact.metadata.clone())
                .unwrap_or(Value::Null),
            pre_apply_verified_base.clone(),
        )?;
        checkpoint(&report)?;
        Some(report)
    } else {
        None
    };
    let verified_base = if let Some(path) = applied_worktree_path.as_deref() {
        let verified_base = if base_verified_before_apply {
            pre_apply_verified_base
        } else {
            capture_gate_verified_base(path, options.base_ref.as_deref())?
        };
        (
            run_promotion_gates(
                options,
                path,
                post_apply
                    .as_ref()
                    .and_then(|report| report.provenance.get("candidate"))
                    .filter(|candidate| !candidate.is_null())
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|_| {
                        Error::validation_invalid_argument(
                            "promotion.provenance.candidate",
                            "post-apply promotion candidate fingerprint is invalid",
                            None,
                            None,
                        )
                    })?
                    .as_ref(),
                outcome.candidate.as_ref(),
                observation_store,
            )?,
            verified_base,
        )
    } else {
        (PromotionGateRun::without_gates(options.dry_run), None)
    };
    let (gates, verified_base) = verified_base;
    let operator_notification =
        promotion_notification_with_gate_summary(gates.status, &target, &gates.deterministic_gates);
    let candidate: Option<super::AgentTaskPromotionCandidate> = post_apply
        .as_ref()
        .and_then(|report| report.provenance.get("candidate").cloned())
        .and_then(|value| serde_json::from_value(value).ok());
    let gate_feedback_baseline = match &post_apply {
        Some(report) => report.recorded_gate_feedback_baseline()?.cloned(),
        None => None,
    };
    let mut operator_notification = operator_notification;
    attach_setup_retry_command(
        &mut operator_notification,
        gates.status,
        options.source_run_id.as_deref(),
    );
    let adoption_merge = committed_patch.adoption_merge.as_ref().map(|proof| {
        json!({
            "candidate_parent": &proof.candidate_parent,
            "resolved_base_parent": &proof.resolved_base_parent,
            "candidate_tree": &proof.candidate_tree,
            "resolved_base_tree": &proof.resolved_base_tree,
            "candidate": &committed_patch.candidate,
            "changed_files": &changed_files,
            "tree_sha": &committed_patch.tree_sha,
        })
    });

    Ok(AgentTaskPromotionReport {
        candidate_ref: None,
        schema: AGENT_TASK_PROMOTION_REPORT_SCHEMA.to_string(),
        status: gates.status,
        source: promotion_source(source_kind, &outcome, options),
        to_worktree: options.to_worktree.clone(),
        target,
        candidate: outcome.candidate.clone(),
        changed_files,
        command_evidence,
        deterministic_gates: gates.deterministic_gates,
        gate_results: gates.gate_results,
        verified_base,
        repository_integrity_evidence: options.repository_integrity_evidence.clone(),
        gate_feedback_baseline,
        provenance: json!({
            "source_schema": outcome.schema,
            "artifact_metadata": artifact.map(|artifact| artifact.metadata.clone()).unwrap_or(Value::Null),
            "worktree_path": applied_worktree_path,
            "dependencies_materialized": gates.dependencies_materialized,
            "candidate_checkout_setup": gates.candidate_setup,
            "destination_gate_setup": gates.destination_gate_setup,
            "candidate_checkout": gates.candidate_checkout,
            "candidate_commit": outcome.candidate,
            "change_source": "local_commits",
            "base_ref": committed_patch.base_ref,
            "commit_range": committed_patch.commit_range,
            "commits": committed_patch.commits,
            "historical_task_base": committed_patch.historical_task_base,
            "adoption_merge": adoption_merge,
            "resume_contract": post_apply.as_ref().and_then(|report| report.provenance.get("resume_contract")),
            "candidate": candidate,
            "destination_baseline": candidate,
        }),
        operator_notification,
    })
}

/// Test evidence fixture; candidate publication never retains or reads patches.
#[cfg(test)]
pub(super) fn retain_committed_changes_artifact(
    options: &AgentTaskPromotionRequest,
    outcome: &AgentTaskOutcome,
    patch: &str,
    sha256: &str,
    // The caller resolves one store for the whole promotion; this projection
    // is written against that store rather than re-resolving the environment
    // partway through a promotion already in flight (#7505).
    store: &homeboy_core::observation::ObservationStore,
) -> Result<Option<PathBuf>> {
    let Some(run_id) = options.source_run_id.as_deref() else {
        return Ok(None);
    };
    if store.get_run(run_id)?.is_none() {
        return Ok(None);
    }
    let mut snapshot = tempfile::NamedTempFile::new().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("create committed changes artifact snapshot".to_string()),
        )
    })?;
    snapshot
        .as_file_mut()
        .write_all(patch.as_bytes())
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("write committed changes artifact snapshot".to_string()),
            )
        })?;
    snapshot
        .as_file_mut()
        .seek(SeekFrom::Start(0))
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("rewind committed changes artifact snapshot".to_string()),
            )
        })?;
    let record_id = format!(
        "agent-task-committed-changes-{}",
        content_hash::sha256_hex(format!("{run_id}\0{}\0{sha256}", outcome.task_id).as_bytes())
    );
    let projection = store.record_verified_artifact_from_open_file_with_id(
        run_id,
        "patch",
        snapshot.as_file_mut(),
        &record_id,
        i64::try_from(patch.len()).unwrap_or(i64::MAX),
        sha256,
        json!({
            "agent_task": {
                "task_id": outcome.task_id,
                "logical_artifact_id": "committed-changes",
                "projection": "committed_changes"
            }
        }),
    )?;
    Ok(Some(PathBuf::from(projection.path)))
}

/// Run the recorded gate contract on a materialized publication commit.
pub(crate) fn verify_publication_candidate(
    promotion: &AgentTaskPromotionReport,
    gates: crate::agent_task_gate::VerifyGateOptions,
    path: &Path,
    candidate: &crate::agent_task::AgentTaskCandidate,
    store: &homeboy_core::observation::ObservationStore,
    lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskPromotionReport> {
    let options = AgentTaskPromotionRequest {
        source: String::new(),
        source_run_id: promotion.source.run_id.clone(),
        source_path: None,
        source_worktree_path: None,
        to_worktree: promotion.to_worktree.clone(),
        base_ref: None,
        task_base_sha: Some(candidate.base_sha.clone()),
        candidate_ref: None,
        task_id: None,
        artifact_id: None,
        dry_run: false,
        gates,
        provider_invocation: None,
        repository_integrity_evidence: promotion.repository_integrity_evidence.clone(),
    };
    // Re-verification reports gate progress and admission waits like the
    // promotion it replays, so a queued gate is not read as a stall (#20300),
    // and `recover`'s signal and admission bound cancel it (#20304).
    let mut supervision = crate::agent_task_gate::foreground_cancellable(
        crate::agent_task_lifecycle::durable_progress_gate_supervision(
            lifecycle_store,
            &options.gates,
            run_id,
        ),
    );
    use crate::agent_task_feedback::{publication_cook, refuse_unconsumed_feedback};
    let cook_id = publication_cook(lifecycle_store, run_id)?;
    let refusal = Arc::new(std::sync::OnceLock::new());
    if let Some(cook_id) = cook_id {
        let cancelled = supervision.is_cancelled;
        let refusal = Arc::clone(&refusal);
        let store = lifecycle_store.clone();
        let run_id = run_id.to_owned();
        supervision.is_cancelled = Arc::new(move || {
            if refusal.get().is_some() {
                return true;
            }
            if let Err(error) = refuse_unconsumed_feedback(&store, &cook_id, &run_id) {
                // Preserve the reason for cancelling, rather than reporting
                // the interrupted gate as a failed verification.
                let _ = refusal.set(error);
                return true;
            }
            cancelled()
        });
    }
    let gates = crate::agent_task_lifecycle::with_durable_promotion_progress(
        lifecycle_store,
        run_id,
        supervision,
        || {
            crate::agent_task_gate::verdict::without_reuse(|| {
                promotion_cancellation()();
                if let Some(error) = refusal.get() {
                    return Err(error.clone());
                }
                let result = run_promotion_gates(&options, path, None, Some(candidate), store);
                // Also check after the last gate, even if it finished between
                // cancellation polls or returned a failure.
                promotion_cancellation()();
                match refusal.get() {
                    Some(error) => Err(error.clone()),
                    None => result,
                }
            })
        },
    )?;
    let mut report = promotion.clone();
    report.candidate = Some(candidate.clone());
    report.deterministic_gates = gates.deterministic_gates;
    report.gate_results = gates.gate_results;
    report.status = gates.status;
    report.provenance["candidate_checkout"] = serde_json::to_value(gates.candidate_checkout)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    Ok(report)
}

fn run_promotion_gates(
    options: &AgentTaskPromotionRequest,
    worktree_path: &Path,
    expected_candidate: Option<&crate::agent_task_promotion::AgentTaskPromotionCandidate>,
    committed_candidate: Option<&crate::agent_task::AgentTaskCandidate>,
    observation_store: &homeboy_core::observation::ObservationStore,
) -> Result<PromotionGateRun> {
    run_promotion_gate_round(
        options,
        worktree_path,
        (expected_candidate, committed_candidate),
        observation_store,
        &[],
        None,
    )
}

fn run_promotion_gate_round(
    options: &AgentTaskPromotionRequest,
    worktree_path: &Path,
    (expected_candidate, committed_candidate): (
        Option<&crate::agent_task_promotion::AgentTaskPromotionCandidate>,
        Option<&crate::agent_task::AgentTaskCandidate>,
    ),
    observation_store: &homeboy_core::observation::ObservationStore,
    passes: &[AgentTaskGateReport],
    mut formatted: Option<&mut Option<lint_fix::FormattedCandidate>>,
) -> Result<PromotionGateRun> {
    // One gate round: toolchain admission and every gate command share it.
    let _git = homeboy_core::git::fixed_read_scope();
    // Gate paths are relative to the destination repository, not the source
    // checkout or the admitted package directory.
    let root = homeboy_core::git::repo_root(worktree_path);
    let worktree_path = root.as_deref().unwrap_or(worktree_path);
    let _identities = crate::agent_task_gate::placement::runner_identity_scope();
    let mut operation = || {
        // Gates and their dependency setup run in the destination, but their
        // writes belong to the gate round, not the candidate. Every round,
        // passing or failing, leaves the destination as it found it so a
        // later Cook reusing this worktree is not refused at admission
        // (#20217).
        let snapshot = if !options.dry_run && worktree_path.is_dir() {
            Some(GateWorkspaceSnapshot::capture(worktree_path)?)
        } else {
            None
        };
        let result =
            crate::agent_task_gate::verdict::with_data_root(observation_store.data_root(), || {
                run_promotion_gates_inner(
                    options,
                    worktree_path,
                    (expected_candidate, committed_candidate),
                    observation_store,
                    passes,
                    snapshot.as_ref().zip(formatted.as_deref_mut()),
                )
            });
        if let Some(snapshot) =
            snapshot.filter(|_| !formatted.as_deref().is_some_and(Option::is_some))
        {
            snapshot.restore(worktree_path)?;
        }
        result
    };
    let result = if let Some(run_id) = options.source_run_id.as_deref() {
        observation_store
            .phase_timer(run_id)
            .time_with_outcome::<_, homeboy_core::Error>("gate", operation, |gates| {
                gates.status.gate_failed()
            })
    } else {
        operation()
    };
    // The claim protects the checkout location, not its remote configuration
    // while gates run or wait for Lab. Promotion must resolve URLs again.
    homeboy_core::git::forget_remote_urls();
    result
}

/// The destination as a gate round found it: its working tree and its index.
struct GateWorkspaceSnapshot {
    tree: String,
    index: Option<String>,
}

impl GateWorkspaceSnapshot {
    fn capture(root: &Path) -> Result<Self> {
        Ok(Self {
            tree: crate::agent_task_candidate_tree::workspace_tree(root)?,
            // An index Git cannot write as a tree (unmerged entries) was not
            // staged by a gate round; leave it alone.
            index: run_git_trimmed(root, &["write-tree"]).ok(),
        })
    }

    /// Undo every gate-written change, including paths a gate staged.
    fn restore(&self, root: &Path) -> Result<()> {
        restore_gate_workspace(root, &self.tree)?;
        let Some(index) = self.index.as_deref() else {
            return Ok(());
        };
        if run_git_trimmed(root, &["write-tree"]).ok().as_deref() != Some(index) {
            homeboy_core::git::run_git(
                root,
                &["read-tree", index],
                "restore promotion gate destination index",
            )?;
        }
        Ok(())
    }
}

/// Undo only gate-written workspace changes, including newly created paths.
/// A private index keeps the destination's staged candidate untouched, while
/// read-tree restores deletions, file modes and symlinks from the snapshot.
fn restore_gate_workspace(root: &Path, snapshot: &str) -> Result<()> {
    let current = crate::agent_task_candidate_tree::workspace_tree(root)?;
    let index = homeboy_core::git::private_index(root)?;
    let env = vec![(
        "GIT_INDEX_FILE".to_string(),
        index.path().display().to_string(),
    )];
    homeboy_core::git::run_git_with_env(
        root,
        &["read-tree", &current],
        "snapshot failed promotion gate workspace",
        &env,
    )?;
    homeboy_core::git::run_git_with_env(
        root,
        &["read-tree", "--reset", "-u", snapshot],
        "restore failed promotion gate workspace",
        &env,
    )?;
    Ok(())
}

#[cfg(test)]
mod failed_gate_workspace_tests {
    use super::*;

    /// #19427: a gate whose Lab dispatch failed after the candidate was
    /// applied is projected as unavailable, so promotion persists the
    /// candidate instead of aborting; a candidate identity refusal still
    /// propagates.
    #[test]
    fn gate_dispatch_transport_error_projects_unavailable_gate() {
        let mut transport =
            Error::validation_invalid_argument("at_file", "failed to upload file", None, None);
        transport.message = format!(
            "Lab gate transport did not produce verified passing evidence: {}",
            transport.message
        );
        transport.retryable = Some(false);
        let report = gate_dispatch_outcome(
            Err(transport),
            2,
            vec!["cargo".into(), "test".into()],
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
        )
        .expect("a gate that never dispatched is not a promotion error");
        assert_eq!(report.id, "gate-2");
        assert_eq!(report.status, AgentTaskGateStatus::Unavailable);
        assert!(report.failure_evidence.is_none());
        assert_eq!(report.lab_receipt.as_ref().unwrap()["executed"], false);

        let validation =
            Error::invalid_argument("gate.environment", "runner refused the environment")
                .with_retryable(false);
        let mut validation = validation;
        validation.details["stage"] = serde_json::json!("terminal_projection");
        validation.message = format!(
            "Lab gate transport did not produce verified passing evidence: {}",
            validation.message
        );
        let error = gate_dispatch_outcome(
            Err(validation),
            1,
            vec!["true".into()],
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
        )
        .expect_err("a terminal validation refusal must fail promotion rather than re-gate");
        assert_eq!(error.code.as_str(), "validation.invalid_argument");
        assert!(error.message.contains("runner refused the environment"));

        let identity = Error::invalid_argument(
            "gate.candidate",
            "controller candidate changed during Lab gate execution",
        );
        assert!(gate_dispatch_outcome(
            Err(identity),
            1,
            vec!["true".into()],
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
        )
        .is_err());
    }

    #[test]
    fn gate_feedback_restore_preserves_preexisting_untracked_bytes_and_index() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        run_git_trimmed(root, &["init", "-b", "main"]).unwrap();
        run_git_trimmed(root, &["config", "user.name", "Test"]).unwrap();
        run_git_trimmed(root, &["config", "user.email", "test@example.test"]).unwrap();
        std::fs::write(root.join("tracked"), "base\n").unwrap();
        run_git_trimmed(root, &["add", "."]).unwrap();
        run_git_trimmed(root, &["commit", "-m", "base"]).unwrap();
        std::fs::write(root.join("tracked"), "staged candidate\n").unwrap();
        run_git_trimmed(root, &["add", "."]).unwrap();
        let index = run_git_trimmed(root, &["write-tree"]).unwrap();
        std::fs::write(root.join("user-file"), "user bytes\n").unwrap();
        let snapshot = crate::agent_task_candidate_tree::workspace_tree(root).unwrap();
        std::fs::write(root.join("user-file"), "gate output\n").unwrap();
        std::fs::remove_file(root.join("tracked")).unwrap();
        std::fs::write(root.join("generated"), "gate output\n").unwrap();
        restore_gate_workspace(root, &snapshot).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("user-file")).unwrap(),
            "user bytes\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("tracked")).unwrap(),
            "staged candidate\n"
        );
        assert!(!root.join("generated").exists());
        assert_eq!(run_git_trimmed(root, &["write-tree"]).unwrap(), index);
    }
}

/// The text of every gate a promotion runs, so destination setup hydrates only
/// the dependency roots those gates name (#16857).
pub(crate) fn promotion_gate_commands(
    gates: &crate::agent_task_gate::VerifyGateOptions,
) -> Vec<String> {
    gates
        .test_execution_plan
        .iter()
        .filter_map(|plan| plan.declared_command().ok())
        .map(|argv| argv.join(" "))
        .chain(gates.verify.iter().cloned())
        .chain(gates.private_verify.iter().cloned())
        .collect()
}

fn run_promotion_gates_inner(
    options: &AgentTaskPromotionRequest,
    worktree_path: &Path,
    (expected_candidate, committed_candidate): (
        Option<&crate::agent_task_promotion::AgentTaskPromotionCandidate>,
        Option<&crate::agent_task::AgentTaskCandidate>,
    ),
    observation_store: &homeboy_core::observation::ObservationStore,
    passes: &[AgentTaskGateReport],
    formatting: Option<(
        &GateWorkspaceSnapshot,
        &mut Option<lint_fix::FormattedCandidate>,
    )>,
) -> Result<PromotionGateRun> {
    let mut formatting = formatting.and_then(|(snapshot, output)| {
        let (program, _) =
            crate::agent_task_gate::lint_scope::generated_component_lint(&options.gates)?;
        let offset = options
            .gates
            .verify
            .iter()
            .position(|gate| gate == program)?;
        Some((offset, snapshot, output))
    });
    // Generated gates are templates until the immutable candidate is harvested.
    // Never resolve a moving remote branch in the executable gate.
    let mut bound_options = options.clone();
    if let Some(candidate) = committed_candidate {
        // Changed-since gates must scope against the committed candidate, not
        // union in files the gate's own setup wrote to the worktree.
        bound_options.gates.gate_environment.variables.insert(
            "HOMEBOY_GATE_DIFF_HEAD".into(),
            candidate.candidate_sha.clone(),
        );
    }
    let base_branch = options
        .base_ref
        .as_deref()
        .map(str::trim)
        .filter(|branch| !branch.is_empty());
    let binds_placeholder = options
        .gates
        .verify
        .iter()
        .chain(&options.gates.private_verify)
        .any(|command| command.contains("__HOMEBOY_COOK_BASE_SHA__"));
    // A candidate rebased onto a newer target tip diffs from its current
    // merge base, so picked-up trunk commits are not candidate edits
    // (#18861). The placeholder and `origin/<base>` name this one commit.
    let gate_base = committed_candidate
        .filter(|_| binds_placeholder || base_branch.is_some())
        .map(|candidate| {
            crate::agent_task_service::rebased_gate_base(
                worktree_path,
                &candidate.base_sha,
                &candidate.candidate_sha,
                options.base_ref.as_deref(),
            )
        });
    if let (Some(branch), Some(sha)) = (base_branch, gate_base.as_ref()) {
        bound_options.gates.gate_environment.base_ref =
            Some(crate::agent_task_gate::AgentTaskGateBaseRef {
                branch: branch.to_string(),
                sha: sha.clone(),
            });
    }
    if binds_placeholder {
        let base = gate_base
            .clone()
            .unwrap_or_else(|| "unresolved-cook-base".to_string());
        bound_options
            .gates
            .bind_programs(|command| command.replace("__HOMEBOY_COOK_BASE_SHA__", &base));
    }
    // A multi-component Cook's gates name each candidate by component; the
    // primary candidate is this gate root (#20274).
    if let Some(linked) = options.gates.linked_components.as_ref() {
        bound_options
            .gates
            .bind_programs(|command| linked.bind_placeholders(command, worktree_path));
    }
    let unbound_options = options;
    let options = &bound_options;
    // Only Cook-owned runs opt into baseline comparison. A standalone
    // promotion still requires a clean command exit.
    let cook_test_base = options.task_base_sha.as_deref().filter(|_| {
        options.source_run_id.as_deref().is_some_and(|run_id| {
            observation_store.data_root().is_some_and(|root| {
                crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_data_root(
                    root.to_path_buf(),
                )
                .read_record_bounded(run_id)
                .is_ok_and(|record| record.cook_id().is_some())
            })
        })
    });
    emit_promotion_progress(
        "hydration",
        None,
        Some("preparing candidate and dependencies".to_string()),
    );
    if let Some(candidate) = committed_candidate {
        // Applying the candidate can leave HEAD at the base with the candidate
        // in the index. Verify the recorded Git objects, not that checkout ref.
        homeboy_core::repository_integrity::verify_candidate_symlink_portability(
            worktree_path,
            &candidate.base_sha,
            &candidate.candidate_sha,
            options.repository_integrity_evidence.as_ref(),
        )?;
    } else if worktree_path.is_dir() {
        homeboy_core::repository_integrity::verify_tracked_symlink_portability(
            worktree_path,
            "HEAD",
            options.repository_integrity_evidence.as_ref(),
        )?;
    }
    if options.dry_run
        || (options.gates.verify.is_empty()
            && options.gates.private_verify.is_empty()
            && options.gates.test_execution_plan.is_none())
    {
        return Ok(PromotionGateRun::without_gates(options.dry_run));
    }

    // Resolve exact passes at the candidate tree before materialization or
    // dependency hydration. Retain reports so partial retries set up only misses.
    let mut cached = passes
        .iter()
        .filter(|gate| gate.status == AgentTaskGateStatus::Succeeded && gate.exit_code == 0)
        .filter_map(|gate| {
            Some((
                gate.id.strip_prefix("gate-")?.parse::<usize>().ok()?,
                gate.clone(),
            ))
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let offset = usize::from(options.gates.test_execution_plan.is_some());
    if let Some(plan) = &options.gates.test_execution_plan {
        if let Ok(argv) = plan.declared_command() {
            if let Some(report) = crate::agent_task_gate::cached_gate(
                worktree_path,
                1,
                argv,
                Some(plan),
                &options.gates,
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
            ) {
                cached.insert(1, report);
            }
        }
    }
    for (i, (command, visibility, reveal)) in options
        .gates
        .verify
        .iter()
        .map(|c| {
            (
                c,
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
            )
        })
        .chain(options.gates.private_verify.iter().map(|c| {
            (
                c,
                AgentTaskGateVisibility::Private,
                options.gates.private_gate_reveal,
            )
        }))
        .enumerate()
    {
        let index = i + offset + 1;
        if let Some(report) = crate::agent_task_gate::cached_gate(
            worktree_path,
            index,
            &crate::agent_task_gate::legacy_gate_argv(command),
            None,
            &options.gates,
            visibility,
            reveal,
        ) {
            cached.insert(index, report);
        }
    }
    if cached.len() == offset + options.gates.verify.len() + options.gates.private_verify.len() {
        let deterministic_gates: Vec<_> = cached.into_values().collect();
        let mut run = PromotionGateRun {
            deterministic_gates,
            ..PromotionGateRun::without_gates(false)
        };
        run.apply_input_source_labels(&options.gates.input_sources);
        return Ok(run);
    }
    let setup_commands: Vec<_> = promotion_gate_commands(&options.gates)
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !cached.contains_key(&(i + 1)))
        .map(|(_, command)| command)
        .collect();
    emit_promotion_progress(
        "gate_materialization",
        None,
        Some("materializing gate workspace".to_string()),
    );
    let candidate_checkout = CandidateGateCheckout::materialize(
        worktree_path,
        options
            .source_run_id
            .as_deref()
            .unwrap_or("unrecorded-promotion"),
        expected_candidate,
        committed_candidate,
        observation_store,
    )?;
    // The immutable candidate establishes source identity only. Dependency
    // setup is intentionally destination-only: gates must consume the exact
    // executable projection this report describes.
    let candidate_setup = Vec::new();
    let lab_placement = options.gates.gate_environment.lab_runner.is_some();
    // A Lab gate hydrates its own workspace, so it materializes the immutable
    // candidate commit rather than the destination. Its HEAD is then the
    // candidate, and `--changed-since <base>` sees base..candidate instead of
    // a rebased candidate staged on top of the old PR head.
    let gate_root = candidate_checkout
        .as_ref()
        .filter(|_| lab_placement)
        .map_or(worktree_path, |checkout| checkout.path.as_path());
    let mut setup_attempts = Vec::new();
    let mut run_setup = || {
        homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .time::<_, homeboy_core::Error>("gate.destination_setup", || {
                Ok(if lab_placement {
                    // A Lab gate runs in the runner's materialized workspace, so the
                    // controller checkout is never hydrated for Lab placement: the runner
                    // hydrates that workspace before the gate command, and its receipts
                    // carry the setup evidence that this report projects (#16262).
                    Vec::new()
                } else if worktree_path.is_dir() {
                    // Local setup runs under the gates' environment (#16024).
                    let gate_hydration =
                        Some(crate::agent_task_gate::GateHydrationEnvironment::prepare(
                            &options.gates.gate_environment,
                        ))
                        .transpose()?;
                    let hydration_policy = homeboy_core::deps::DependencyHydrationPolicy {
                        timeout: options.gates.gate_timeout(),
                        no_progress_timeout: options.gates.gate_no_progress_timeout(),
                        heartbeat_interval: options.gates.gate_heartbeat_interval(),
                        is_cancelled: promotion_cancellation(),
                        on_progress: Arc::new(|progress| {
                            emit_promotion_progress(
                                "hydration",
                                None,
                                Some(format!(
                                    "provider={} phase={} last-progress={}ms",
                                    progress.provider_id,
                                    progress.phase,
                                    progress.last_progress_ms_ago.unwrap_or_default(),
                                )),
                            );
                        }),
                        environment: gate_hydration
                            .as_ref()
                            .map(|hydration| hydration.environment())
                            .unwrap_or_default(),
                        ..Default::default()
                    };
                    // Detached gate workspaces have no submodules until initialized
                    // (#15355). Recorded with the setup evidence; a failure here does not
                    // fail setup on its own, since gates that need a missing submodule
                    // fail with their own diagnostics.
                    let submodule_setup = options
                        .gates
                        .hydrate_dependencies
                        .then(|| {
                            homeboy_core::deps::hydrate_git_submodules(
                                worktree_path,
                                None,
                                "destination_gate_workspace",
                                homeboy_core::deps::SUBMODULE_HYDRATION_TIMEOUT,
                            )
                        })
                        .flatten();
                    let setup = crate::agent_task_gate::hydrate_gate_dependencies(
                        worktree_path,
                        options.gates.hydrate_dependencies,
                        "destination_gate_workspace",
                        &hydration_policy,
                        &options.gates.gate_environment,
                        &setup_commands,
                    )
                    .map_err(|error| {
                        gate_setup_failure(
                            "destination_gate_setup",
                            "destination_gate_workspace",
                            error,
                        )
                    });
                    if let Some(gate_hydration) = gate_hydration {
                        gate_hydration.finish(setup.as_ref().is_ok_and(|(setup, _)| {
                            setup.iter().all(|outcome| {
                                outcome.status
                                    != homeboy_core::deps::DependencyHydrationStatus::Failed
                            })
                        }));
                    }
                    let (setup, _leases) = setup?;
                    setup_attempts.extend(setup.iter().cloned());
                    if let Some(failed) = setup.iter().find(|outcome| {
                        outcome.status == homeboy_core::deps::DependencyHydrationStatus::Failed
                    }) {
                        return Err(gate_setup_outcome_failure("destination_gate_setup", failed));
                    }
                    submodule_setup.into_iter().chain(setup).collect()
                } else {
                    // An opaque provider destination cannot be hydrated locally. Its gate
                    // provider remains the authority, and the report makes no local
                    // materialization claim.
                    Vec::new()
                })
            })
    };
    // Setup has no candidate verdict. Give transient infrastructure one warm
    // retry in this attempt, then project non-execution through the same gate
    // status used for an unavailable runner (never differential baseline red).
    let setup_result = match run_setup() {
        Err(error) if error.retryable != Some(false) && !promotion_cancellation()() => run_setup(),
        result => result,
    };
    let (destination_gate_setup, setup_error) = match setup_result {
        Ok(setup) => (setup, None),
        Err(error) => (setup_attempts, Some(error)),
    };
    let _execution = homeboy_engine_primitives::phase_timing::PhaseTimer::current().into_guard(
        if lab_placement {
            "gate.lab_wait"
        } else {
            "gate.destination_execute"
        },
    );
    let declared_gates = options
        .gates
        .verify
        .iter()
        .map(|command| {
            (
                command,
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
            )
        })
        .chain(options.gates.private_verify.iter().map(|command| {
            (
                command,
                AgentTaskGateVisibility::Private,
                options.gates.private_gate_reveal,
            )
        }));
    let policy = options.gates.execution_policy;
    let blocks_successors = |gate: &mut AgentTaskGateReport, lint: bool| {
        if policy == AgentTaskGateExecutionPolicy::ContinueAll {
            return false;
        }
        gate.reclassify_setup_stall();
        // An unavailable gate never blocks later gates, including when it is lint (#19718).
        match gate.status {
            AgentTaskGateStatus::Failed => {
                policy != AgentTaskGateExecutionPolicy::OrderedFailFast
                    || !lint
                    || !gate.candidate_code_failure()
            }
            AgentTaskGateStatus::Deferred => true,
            _ => false,
        }
    };
    let _lab_setup = crate::agent_task_gate::placement::active_transport().setup_scope();
    let mut deterministic_gates = Vec::new();
    let mut blocking_gate_id = None;
    if let Some(plan) = options.gates.test_execution_plan.as_ref() {
        emit_promotion_progress(
            "gate",
            Some("gate-1".to_string()),
            Some("starting declared test plan".to_string()),
        );
        let mut gate = if let Some(report) = cached.remove(&1) {
            report
        } else if let Some(error) = setup_error.as_ref() {
            crate::agent_task_gate::placement::gate_non_execution_report(
                1,
                vec!["declared-test-plan".to_string()],
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
                error,
            )
        } else if promotion_cancellation()() {
            crate::agent_task_gate::placement::gate_cancelled_before_start_report(
                1,
                vec!["declared-test-plan".to_string()],
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
                GATE_LAUNCH_CANCELLED_STAGE,
            )
        } else {
            gate_dispatch_outcome(
                run_declared_promotion_test(options, gate_root, 1, plan),
                1,
                vec!["declared-test-plan".to_string()],
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
            )?
        };
        if setup_error.is_some() {
            gate.setup = destination_gate_setup.clone();
        }
        if blocks_successors(&mut gate, false) {
            blocking_gate_id = Some(gate.id.clone());
        }
        deterministic_gates.push(gate);
    }
    let legacy_gate_offset = deterministic_gates.len();
    for (offset, (command, visibility, reveal_policy)) in declared_gates.enumerate() {
        let index = offset + legacy_gate_offset + 1;
        let lint = is_lint_gate(command);
        let mut gate = if let Some(report) = cached.remove(&index) {
            report
        } else if let Some(error) = setup_error.as_ref() {
            crate::agent_task_gate::placement::gate_non_execution_report(
                index,
                crate::agent_task_gate::legacy_gate_argv(command),
                visibility,
                reveal_policy,
                error,
            )
        } else if let Some(blocking_gate_id) = blocking_gate_id
            .as_deref()
            .filter(|_| policy != AgentTaskGateExecutionPolicy::OrderedFailFast || !lint)
        {
            crate::agent_task_gate::AgentTaskGateReport::skipped(
                format!("gate-{index}"),
                crate::agent_task_gate::legacy_gate_argv(command),
                visibility,
                reveal_policy,
                blocking_gate_id,
            )
        } else if promotion_cancellation()() {
            // A cancellation that stopped an earlier gate (a fenced Cook
            // mission, a signalled worker) launches no further gate (#19844).
            crate::agent_task_gate::placement::gate_cancelled_before_start_report(
                index,
                crate::agent_task_gate::legacy_gate_argv(command),
                visibility,
                reveal_policy,
                GATE_LAUNCH_CANCELLED_STAGE,
            )
        } else {
            emit_promotion_progress(
                "gate",
                Some(format!("gate-{index}")),
                Some("starting deterministic gate".to_string()),
            );
            let run = || {
                run_promotion_gate(
                    options,
                    gate_root,
                    index,
                    command,
                    visibility,
                    reveal_policy,
                    observation_store,
                )
            };
            use crate::agent_task_service::cook_test_baseline as test_base;
            let result = match (cook_test_base, test_base::runner(&options.gates, command)) {
                (Some(base), Some(runner)) => {
                    let repo = options
                        .source_worktree_path
                        .as_deref()
                        .unwrap_or(worktree_path);
                    crate::agent_task_gate::test_delta::compare(
                        base,
                        || {
                            test_base::measure(
                                observation_store,
                                repo,
                                base,
                                &options.gates,
                                (index, command, runner),
                                (visibility, reveal_policy),
                            )
                        },
                        runner,
                        run,
                        || promotion_cancellation()(),
                    )
                }
                _ => run(),
            };
            gate_dispatch_outcome(
                result,
                index,
                crate::agent_task_gate::legacy_gate_argv(command),
                visibility,
                reveal_policy,
            )?
        };
        if setup_error.is_some() {
            gate.setup = destination_gate_setup.clone();
        }
        if formatting
            .as_ref()
            .is_some_and(|(lint_offset, ..)| *lint_offset == offset)
        {
            if let (Some((_, snapshot, output)), Some(original)) =
                (formatting.take(), committed_candidate)
            {
                if let Some((candidate, gates)) = lint_fix::fix_and_verify(
                    unbound_options,
                    worktree_path,
                    original,
                    &gate,
                    snapshot,
                    observation_store,
                )? {
                    *output = Some(candidate);
                    return Ok(gates);
                }
            }
        }
        if blocks_successors(&mut gate, lint) && blocking_gate_id.is_none() {
            blocking_gate_id = Some(gate.id.clone());
        }
        gate.cwd = Some(crate::agent_task_gate::AgentTaskGateCwdEvidence {
            requested: worktree_path.display().to_string(),
            effective: gate_root.display().to_string(),
        });
        deterministic_gates.push(gate);
    }
    emit_promotion_progress(
        "cleanup",
        None,
        Some("cleaning promotion gate resources".to_string()),
    );
    let gate_results = deterministic_gates
        .iter()
        .cloned()
        .map(HomeboyGateResult::from)
        .collect();
    // The runner owns dependency setup for Lab placement: project the setup
    // evidence its gate receipts recorded so the promotion report still names
    // where dependencies were materialized — the runner workspace (#16262).
    let destination_gate_setup = if lab_placement {
        deterministic_gates
            .iter()
            .flat_map(|gate| gate.setup.iter().cloned())
            .collect()
    } else {
        destination_gate_setup
    };

    let candidate_checkout = candidate_checkout.map(|checkout| checkout.identity());
    if let Some(candidate_checkout) = &candidate_checkout {
        for gate in &mut deterministic_gates {
            bind_lab_gate_candidate_checkout(gate, candidate_checkout)?;
        }
    }
    let mut run = PromotionGateRun {
        status: status_for_report(options.dry_run, &deterministic_gates),
        deterministic_gates,
        gate_results,
        dependencies_materialized: destination_gate_setup
            .iter()
            .any(|setup| setup.status == homeboy_core::deps::DependencyHydrationStatus::Succeeded),
        candidate_setup,
        destination_gate_setup,
        candidate_checkout,
    };
    // Label against the bound programs the gates actually ran.
    run.apply_input_source_labels(&options.gates.input_sources);
    Ok(run)
}

/// Whether a gate execution error is a dispatch, transport or setup failure
/// that never judged the candidate: a Lab transport failure (for example a
/// private file upload the runner never received) or a gate typed unavailable.
/// Controller-side `promotion.gate_setup` failures keep their bounded Cook
/// promotion retry (#15364); a cancelled gate and a candidate identity refusal
/// are not non-executions. All of those keep propagating (#19427).
pub(crate) fn gate_error_did_not_execute(error: &Error) -> bool {
    let disposition = error
        .details
        .get("gate_disposition")
        .and_then(serde_json::Value::as_str);
    if disposition == Some("cancelled")
        || promotion_cancellation()()
        || crate::agent_task_gate::placement::is_terminal_gate_validation_error(error)
    {
        return false;
    }
    error.code == homeboy_core::ErrorCode::RunnerLabTransportFailure
        || error
            .message
            .starts_with("Lab gate transport did not produce verified passing evidence")
        || disposition == Some("unavailable")
}

/// The candidate is already applied and checkpointed when a gate dispatches,
/// so a gate that could not be dispatched is projected as `Unavailable`
/// instead of aborting promotion. The promotion then persists with the
/// candidate and `gate_environment_unavailable`, the shape `recover --regate`
/// re-verifies without provider work (#19427).
fn gate_dispatch_outcome(
    result: Result<crate::agent_task_gate::AgentTaskGateReport>,
    index: usize,
    argv: Vec<String>,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
) -> Result<crate::agent_task_gate::AgentTaskGateReport> {
    match result {
        Err(error) if gate_error_did_not_execute(&error) => {
            homeboy_core::log_status!(
                "warn",
                "gate-{} did not execute ({}); preserving the applied candidate with the gate unavailable",
                index,
                error.message
            );
            Ok(
                crate::agent_task_gate::placement::gate_non_execution_report(
                    index,
                    argv,
                    visibility,
                    reveal_policy,
                    &error,
                ),
            )
        }
        result => result,
    }
}

fn bind_lab_gate_candidate_checkout(
    gate: &mut crate::agent_task_gate::AgentTaskGateReport,
    candidate: &crate::agent_task_gate::AgentTaskGateCandidateCheckout,
) -> Result<()> {
    use crate::agent_task_gate::placement::{LAB_GATE_DISPOSITION_SCHEMA, LAB_GATE_RECEIPT_SCHEMA};
    if let Some(receipt) = &gate.lab_receipt {
        match receipt.get("schema").and_then(Value::as_str) {
            Some(LAB_GATE_RECEIPT_SCHEMA) => {
                if receipt.pointer("/candidate/fingerprint/tree").and_then(Value::as_str) != Some(candidate.tree.as_str()) {
                    return Err(Error::invalid_argument("gate.candidate", "Lab gate terminal proof differs from the canonical promotion destination tree"));
                }
            }
            Some(LAB_GATE_DISPOSITION_SCHEMA) if receipt.get("executed").and_then(Value::as_bool) == Some(false)
                && gate.status != AgentTaskGateStatus::Succeeded => {}
            _ => return Err(Error::invalid_argument("gate.receipt", "Lab gate evidence has no recognized non-passing disposition or admitted candidate receipt")),
        }
    }
    gate.candidate_checkout = Some(candidate.clone());
    Ok(())
}

#[cfg(test)]
mod lab_gate_binding_tests {
    use super::*;

    fn with_git_candidate(test: impl FnOnce(&Path, &homeboy_core::observation::ObservationStore)) {
        homeboy_core::test_support::with_isolated_home(|home| {
            // Root all four owners explicitly. `with_isolated_home` already
            // clears inherited roots; these fixtures pin them deliberately.
            let _config = homeboy_core::test_support::EnvVarGuard::set(
                "HOMEBOY_CONFIG_ROOT",
                home.path().join(".config/homeboy"),
            );
            let _data = homeboy_core::test_support::EnvVarGuard::set(
                "HOMEBOY_DATA_DIR",
                home.path().join("data"),
            );
            let _runtime = homeboy_core::test_support::EnvVarGuard::set(
                "HOMEBOY_RUNTIME_TMPDIR",
                home.path().join("runtime"),
            );
            let _artifacts = homeboy_core::test_support::EnvVarGuard::set(
                "HOMEBOY_ARTIFACT_ROOT",
                home.path().join("artifacts"),
            );
            let repo = home.path().join("candidate");
            std::fs::create_dir_all(&repo).unwrap();
            for args in [
                vec!["init", "-q"],
                vec!["config", "user.name", "Fixture"],
                vec!["config", "user.email", "fixture@example.invalid"],
            ] {
                homeboy_core::test_support::run_git_fixture_command(&repo, &args);
            }
            std::fs::write(repo.join("candidate.txt"), "candidate\n").unwrap();
            homeboy_core::test_support::run_git_fixture_command(&repo, &["add", "."]);
            homeboy_core::test_support::run_git_fixture_command(
                &repo,
                &["commit", "-qm", "candidate"],
            );
            let store = homeboy_core::observation::ObservationStore::open_initialized().unwrap();
            test(&repo, &store);
        });
    }

    #[cfg(unix)]
    #[test]
    fn promotion_checks_symlink_changes_in_the_candidate_not_head() {
        use std::os::unix::fs::symlink;

        with_git_candidate(|repo, store| {
            symlink("../../../.github/build.sh", repo.join("build.sh")).unwrap();
            symlink("/legacy", repo.join("legacy-link")).unwrap();
            run_git_trimmed(repo, &["add", "."]).unwrap();
            run_git_trimmed(repo, &["commit", "-qm", "base with nonportable links"]).unwrap();
            let base = run_git_trimmed(repo, &["rev-parse", "HEAD"]).unwrap();
            let options: AgentTaskPromotionRequest = serde_json::from_value(json!({
                "source": "{}", "to_worktree": "fixture"
            }))
            .unwrap();
            let verify = || {
                let candidate = crate::agent_task_promotion::tests::candidate_snapshot::snapshot(
                    repo,
                    &base,
                    "symlink-test",
                );
                run_promotion_gates(&options, repo, None, Some(&candidate), store)
            };

            std::fs::write(repo.join("candidate.txt"), "unrelated edit\n").unwrap();
            verify().expect("unchanged links do not block unrelated edits");
            std::fs::remove_file(repo.join("build.sh")).unwrap();
            verify().expect("candidate can delete the escaping link while HEAD still tracks it");

            symlink("/new", repo.join("build.sh")).unwrap();
            let error = verify().err().expect("retargeted link is rejected");
            assert!(error.message.contains("absolute symlink at `build.sh`"));
            std::fs::remove_file(repo.join("build.sh")).unwrap();
            std::fs::rename(repo.join("legacy-link"), repo.join("renamed-link")).unwrap();
            let error = verify().err().expect("moved link is checked as a new path");
            assert!(error.message.contains("absolute symlink at `renamed-link`"));
        });
    }

    #[test]
    fn a_failed_test_gate_still_skips_later_gates() {
        with_git_candidate(|repo, store| {
            let base = run_git_trimmed(repo, &["rev-parse", "HEAD"]).unwrap();
            let candidate = hand_commit_candidate(repo);
            let bin = tempfile::tempdir().unwrap();
            homeboy_test_support::write_executable(
                bin.path().join("homeboy"),
                "#!/bin/sh\nprintf 'lint actually ran\\n'\nexit 1\n",
                0o755,
            )
            .unwrap();
            let path = format!(
                "{}:{}",
                bin.path().display(),
                std::env::var("PATH").unwrap()
            );
            for (policy, lint_status) in [
                ("ordered_fail_fast", AgentTaskGateStatus::Failed),
                ("declared_order", AgentTaskGateStatus::Skipped),
            ] {
                let options: AgentTaskPromotionRequest = serde_json::from_value(json!({
                    "source": "{}", "to_worktree": "fixture", "gates": {
                        "verify": ["exit 1", "printf 'test must not run'", "HOMEBOY_LINT_BASE=__HOMEBOY_COOK_BASE_SHA__ homeboy review lint fixture --changed-since __HOMEBOY_COOK_BASE_SHA__", "printf 'another test must not run'"],
                        "hydrate_dependencies": false,
                        "gate_environment": {"variables": {"PATH": path}},
                        "execution_policy": policy
                    }
                })).unwrap();
                let round =
                    run_promotion_gates(&options, repo, None, Some(&candidate), store).unwrap();
                let gates = &round.deterministic_gates;
                assert_eq!(gates[0].status, AgentTaskGateStatus::Failed);
                for gate in [&gates[1], &gates[3]] {
                    assert_eq!(gate.status, AgentTaskGateStatus::Skipped);
                    assert_eq!(
                        gate.skip_reason.as_ref().unwrap().blocking_gate_id,
                        "gate-1"
                    );
                }
                assert_eq!(gates[2].status, lint_status);
                if lint_status == AgentTaskGateStatus::Failed {
                    assert!(gates[2].stdout.contains("lint actually ran"));
                    assert!(gates[2].command[2].contains(&base));
                } else {
                    assert_eq!(
                        gates[2].skip_reason.as_ref().unwrap().blocking_gate_id,
                        "gate-1"
                    );
                }
            }
        });
    }

    #[test]
    fn bound_repro_failure_refutes_candidate_without_baseline_replay() {
        with_git_candidate(|repo, store| {
            let base = run_git_trimmed(repo, &["rev-parse", "HEAD"]).unwrap();
            let counter = tempfile::NamedTempFile::new().unwrap();
            let counter_path = homeboy_engine_primitives::shell::quote_args(&[counter
                .path()
                .display()
                .to_string()]);
            let template = format!(
                "if grep -qx candidate candidate.txt; then echo base >> {counter_path}; fi; \
                 printf '%s' __HOMEBOY_COOK_BASE_SHA__; exit 1"
            );
            let bound = template.replace("__HOMEBOY_COOK_BASE_SHA__", &base);
            let base_run = std::process::Command::new("sh")
                .args(["-c", &bound])
                .current_dir(repo)
                .output()
                .unwrap();
            assert_eq!(base_run.status.code(), Some(1));
            assert_eq!(base_run.stdout, base.as_bytes());

            let candidate = hand_commit_candidate(repo);
            let mut options: AgentTaskPromotionRequest = serde_json::from_value(json!({
                "source": "{}", "to_worktree": "fixture", "gates": {
                    "repro": [template], "hydrate_dependencies": false,
                    "execution_policy": "ordered_fail_fast"
                }
            }))
            .unwrap();
            options.gates.include_repro_in_candidate_gates();
            let round = run_promotion_gates(&options, repo, None, Some(&candidate), store)
                .expect("run the candidate repro");
            let promotion: AgentTaskPromotionReport = serde_json::from_value(json!({
                "schema": "homeboy/agent-task-promotion-report/v1",
                "status": round.status,
                "source": {"kind": "aggregate", "task_id": "task"},
                "to_worktree": "fixture",
                "target": {"worktree": "fixture", "path": repo},
                "deterministic_gates": round.deterministic_gates,
                "operator_notification": {"status": "blocked", "message": "red"}
            }))
            .unwrap();
            let gate = &promotion.deterministic_gates[0];
            assert_eq!(gate.stdout, base);
            assert_eq!(gate.status, AgentTaskGateStatus::Failed);
            assert_eq!(
                promotion.status,
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
            );
            assert!(!promotion.finalization_eligible());
            assert_eq!(std::fs::read_to_string(counter.path()).unwrap(), "base\n");
        });
    }

    #[test]
    fn an_unavailable_lint_gate_does_not_skip_the_tests() {
        for command in ["printf must-not-run", "homeboy review lint fixture"] {
            assert_unavailable_lab_gate_does_not_skip_successor(command);
        }
    }

    fn assert_unavailable_lab_gate_does_not_skip_successor(command: &str) {
        with_git_candidate(|repo, store| {
            let candidate =
                crate::agent_task_promotion::candidate_fingerprint(&repo.display().to_string())
                    .unwrap();
            let options: AgentTaskPromotionRequest = serde_json::from_value(json!({
                "source":"{}", "to_worktree":"fixture", "gates":{
                    "verify":[command, "printf successor-still-dispatched"], "hydrate_dependencies":false,
                    "execution_policy":"ordered_fail_fast",
                    "gate_environment":{"lab_runner":"absent-fixture-runner", "hydrate_rust_cache":false}
                }
            })).unwrap();
            let report = run_promotion_gates(
                &options,
                repo,
                Some(&candidate),
                Some(
                    &crate::agent_task_promotion::tests::candidate_snapshot::snapshot(
                        repo,
                        &run_git_trimmed(repo, &["rev-parse", "HEAD"]).unwrap(),
                        "gate-test",
                    ),
                ),
                store,
            )
            .expect("non-execution is retained, not a fabricated candidate mismatch");
            assert_eq!(
                report.status,
                AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
            );
            assert_eq!(report.deterministic_gates.len(), 2);
            let unavailable = &report.deterministic_gates[0];
            assert_eq!(unavailable.status, AgentTaskGateStatus::Unavailable);
            assert!(unavailable.stdout.is_empty());
            assert_eq!(
                unavailable.exit_code, 0,
                "a gate that never ran has no exit"
            );
            assert!(unavailable.failure_evidence.is_none());
            assert_eq!(unavailable.lab_receipt.as_ref().unwrap()["executed"], false);
            assert!(
                report.gate_results[0]
                    .summary
                    .starts_with("Lab gate did not execute: ["),
                "{}",
                report.gate_results[0].summary
            );
            assert!(unavailable.candidate_checkout.is_some());
            // The Lab materializes the candidate commit, so `--changed-since`
            // diffs base..candidate rather than the old HEAD plus the index.
            let cwd = unavailable.cwd.as_ref().unwrap();
            assert_eq!(cwd.requested, repo.display().to_string());
            assert_ne!(cwd.effective, cwd.requested);
            assert_eq!(
                report.gate_results[0].status,
                homeboy_core::gate::HomeboyGateStatus::Blocked
            );
            // An unavailable gate never judged the candidate, so the ordered
            // successor is still dispatched rather than skipped (#19718).
            let successor = &report.deterministic_gates[1];
            assert_eq!(successor.status, AgentTaskGateStatus::Unavailable);
            assert!(successor.skip_reason.is_none());
            assert_eq!(successor.lab_receipt.as_ref().unwrap()["executed"], false);
            assert_eq!(
                report.candidate_checkout.as_ref().unwrap().tree,
                unavailable.candidate_checkout.as_ref().unwrap().tree
            );
        });
    }

    /// #16262: with Lab placement, the controller checkout is never hydrated
    /// for gate setup — the runner hydrates its own gate workspace, and this
    /// report carries the runner's setup evidence instead.
    #[test]
    fn lab_placement_performs_no_controller_side_dependency_setup() {
        with_git_candidate(|repo, store| {
            std::fs::write(
                repo.join("homeboy.json"),
                r#"{"id":"fixture-deps","deps":{"provider":"fixture","commands":{"install":{"argv":["sh","-c","printf hydrated >> hydration-count"]}}}}"#,
            )
            .unwrap();
            homeboy_core::test_support::run_git_fixture_command(repo, &["add", "."]);
            homeboy_core::test_support::run_git_fixture_command(
                repo,
                &["commit", "-qm", "dependency manifest"],
            );
            let candidate =
                crate::agent_task_promotion::candidate_fingerprint(&repo.display().to_string())
                    .unwrap();
            let options: AgentTaskPromotionRequest = serde_json::from_value(json!({
                "source":"{}", "to_worktree":"fixture", "gates":{
                    "verify":["printf must-not-run"],
                    "gate_environment":{"lab_runner":"absent-fixture-runner", "hydrate_rust_cache":false}
                }
            }))
            .unwrap();

            let report = run_promotion_gates(
                &options,
                repo,
                Some(&candidate),
                Some(
                    &crate::agent_task_promotion::tests::candidate_snapshot::snapshot(
                        repo,
                        &run_git_trimmed(repo, &["rev-parse", "HEAD"]).unwrap(),
                        "gate-test",
                    ),
                ),
                store,
            )
            .expect("an absent runner defers the gate; it is not a setup error");

            assert_eq!(
                report.status,
                AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
            );
            assert!(
                !repo.join("hydration-count").exists(),
                "controller-side dependency setup must not touch the controller checkout for Lab placement"
            );
            assert!(
                report.destination_gate_setup.is_empty(),
                "controller setup evidence stays empty; the runner reports its own"
            );
            assert_eq!(
                report.deterministic_gates[0].status,
                AgentTaskGateStatus::Unavailable
            );
        });
    }

    /// The control for `lab_placement_performs_no_controller_side_dependency_setup`:
    /// the same manifest under local placement is hydrated in the destination
    /// gate workspace and recorded as its setup evidence.
    #[test]
    fn local_placement_hydrates_the_package_but_runs_gates_from_root() {
        with_git_candidate(|repo, store| {
            let package = repo.join("plugins/fixture");
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(
                package.join("homeboy.json"),
                r#"{"id":"fixture-deps","deps":{"provider":"fixture","commands":{"install":{"argv":["sh","-c","printf hydrated >> hydration-count"]}}}}"#,
            )
            .unwrap();
            homeboy_core::test_support::run_git_fixture_command(repo, &["add", "."]);
            homeboy_core::test_support::run_git_fixture_command(
                repo,
                &["commit", "-qm", "dependency manifest"],
            );
            let candidate =
                crate::agent_task_promotion::candidate_fingerprint(&repo.display().to_string())
                    .unwrap();
            let run = store
                .start_run(
                    homeboy_core::observation::NewRunRecordBuilder::new("agent-task").build(),
                )
                .unwrap();
            let options: AgentTaskPromotionRequest = serde_json::from_value(json!({
                "source":"{}", "source_run_id":run.id, "to_worktree":"fixture", "gates":{
                    "verify":["test -f plugins/fixture/hydration-count"],
                    "gate_environment":{"hydrate_rust_cache":false,"component_cwd":"plugins/fixture"}
                }
            }))
            .unwrap();

            let report = run_promotion_gates(
                &options,
                repo,
                Some(&candidate),
                Some(
                    &crate::agent_task_promotion::tests::candidate_snapshot::snapshot(
                        repo,
                        &run_git_trimmed(repo, &["rev-parse", "HEAD"]).unwrap(),
                        "gate-test",
                    ),
                ),
                store,
            )
            .expect("local gates run against the destination workspace");

            let spans = store.phase_spans(&run.id).unwrap();
            for phase in ["gate", "gate.destination_setup", "gate.destination_execute"] {
                assert!(spans.span(phase).is_some(), "missing {phase}");
            }
            // The gate saw the package's hydration output; the round then
            // leaves the destination as it found it (#20217).
            assert!(!package.join("hydration-count").exists());
            assert!(!repo.join("hydration-count").exists());
            assert_eq!(
                report.deterministic_gates[0].status,
                AgentTaskGateStatus::Succeeded
            );
            assert!(report
                .destination_gate_setup
                .iter()
                .any(|setup| setup.status
                    == homeboy_core::deps::DependencyHydrationStatus::Succeeded));
            assert!(report.dependencies_materialized);
        });
    }

    /// Commit the destination's dirty tree on HEAD the way harvest does, so
    /// the candidate exists in the destination repository before promotion.
    fn harvested_candidate(repo: &Path) -> crate::agent_task::AgentTaskCandidate {
        let index = tempfile::NamedTempFile::new().unwrap();
        let git_with_index = |args: &[&str]| {
            let output = homeboy_core::git::run_git_output_with_env(
                repo,
                args,
                "inspect promotion worktree",
                &[(
                    "GIT_INDEX_FILE".into(),
                    index.path().to_string_lossy().into_owned(),
                )],
            )
            .unwrap();
            assert!(output.status.success(), "{args:?}");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        git_with_index(&["read-tree", "HEAD"]);
        git_with_index(&["add", "--all"]);
        let tree_sha = git_with_index(&["write-tree"]);
        let base_sha = run_git_trimmed(repo, &["rev-parse", "HEAD"]).unwrap();
        let candidate_sha = run_git_trimmed(
            repo,
            &["commit-tree", &tree_sha, "-p", &base_sha, "-m", "harvested"],
        )
        .unwrap();
        run_git_trimmed(
            repo,
            &[
                "update-ref",
                "refs/homeboy/candidates/fixture",
                &candidate_sha,
            ],
        )
        .unwrap();
        crate::agent_task::AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha,
            candidate_sha,
            tree_sha,
        }
    }

    fn commit_objects(repo: &Path) -> std::collections::BTreeSet<String> {
        run_git_trimmed(
            repo,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objecttype) %(objectname)",
            ],
        )
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("commit ").map(str::to_string))
        .collect()
    }

    #[test]
    fn matching_harvested_candidate_is_the_gate_checkout_without_a_new_commit() {
        with_git_candidate(|repo, store| {
            std::fs::write(repo.join("candidate.txt"), "changed\n").unwrap();
            std::fs::write(repo.join("new.txt"), "untracked\n").unwrap();
            let candidate = harvested_candidate(repo);
            let commits_before = commit_objects(repo);

            let checkout = CandidateGateCheckout::materialize(
                repo,
                "candidate-fixture",
                None,
                Some(&candidate),
                store,
            )
            .unwrap()
            .expect("Git destination materializes a gate checkout");

            assert_eq!(
                run_git_trimmed(&checkout.path, &["rev-parse", "HEAD"]).unwrap(),
                candidate.candidate_sha
            );
            assert_eq!(checkout.identity().commit, candidate.candidate_sha);
            assert_eq!(checkout.identity().tree, candidate.tree_sha);
            assert_eq!(commit_objects(repo), commits_before);
        });
    }

    /// The operator commits the staged candidate by hand: HEAD leaves the
    /// base, but the tree is still the candidate's (#16441).
    fn hand_commit_candidate(repo: &Path) -> crate::agent_task::AgentTaskCandidate {
        std::fs::write(repo.join("candidate.txt"), "changed\n").unwrap();
        homeboy_core::test_support::run_git_fixture_command(repo, &["add", "."]);
        let candidate = harvested_candidate(repo);
        homeboy_core::test_support::run_git_fixture_command(repo, &["commit", "-qm", "hand"]);
        assert_ne!(
            run_git_trimmed(repo, &["rev-parse", "HEAD"]).unwrap(),
            candidate.base_sha
        );
        candidate
    }

    #[test]
    fn hand_committed_candidate_tree_resolves_to_the_candidate_and_runs_gates() {
        with_git_candidate(|repo, store| {
            let candidate = hand_commit_candidate(repo);
            let fingerprint =
                crate::agent_task_promotion::candidate_fingerprint(&repo.display().to_string())
                    .unwrap();
            let run = store
                .start_run(
                    homeboy_core::observation::NewRunRecordBuilder::new("agent-task").build(),
                )
                .unwrap();
            let options: AgentTaskPromotionRequest = serde_json::from_value(json!({
                "source":"{}", "source_run_id":run.id, "to_worktree":"fixture", "gates":{
                    "verify":["git config remote.origin.url ../after-gate && printf gated"], "hydrate_dependencies":false,
                    "gate_environment":{"hydrate_rust_cache":false}
                }
            }))
            .unwrap();

            run_git_trimmed(repo, &["remote", "add", "origin", "../before-gate"]).unwrap();
            let _git = homeboy_core::git::fixed_read_scope();
            let origin = || run_git_trimmed(repo, &["remote", "get-url", "origin"]).unwrap();
            assert_eq!(origin(), "../before-gate");
            let report =
                run_promotion_gates(&options, repo, Some(&fingerprint), Some(&candidate), store)
                    .expect("a hand commit of the candidate tree is the candidate");
            assert_eq!(origin(), "../after-gate");

            let checkout = report.candidate_checkout.as_ref().unwrap();
            assert_eq!(checkout.commit, candidate.candidate_sha);
            assert_eq!(checkout.tree, candidate.tree_sha);
            assert_eq!(report.deterministic_gates.len(), 1);
            assert_eq!(
                report.deterministic_gates[0].status,
                AgentTaskGateStatus::Succeeded
            );
            assert_eq!(report.deterministic_gates[0].stdout, "gated");
        });
    }

    /// A destination tree that diverged from the recorded candidate is never
    /// gated, whether the candidate is still staged on the base or was
    /// committed by hand.
    #[test]
    fn diverged_destination_tree_is_a_typed_candidate_tree_mismatch() {
        for hand_committed in [false, true] {
            with_git_candidate(|repo, store| {
                let candidate = if hand_committed {
                    hand_commit_candidate(repo)
                } else {
                    std::fs::write(repo.join("candidate.txt"), "changed\n").unwrap();
                    harvested_candidate(repo)
                };
                std::fs::write(repo.join("candidate.txt"), "diverged\n").unwrap();

                let error = CandidateGateCheckout::materialize(
                    repo,
                    "candidate-fixture",
                    None,
                    Some(&candidate),
                    store,
                )
                .err()
                .expect("a diverged destination tree must not be gated");

                let mismatch = std::error::Error::source(&error)
                    .and_then(|source| source.downcast_ref::<CandidateTreeMismatch>())
                    .expect("typed candidate tree mismatch");
                assert_eq!(mismatch.candidate_sha, candidate.candidate_sha);
                assert_eq!(mismatch.candidate_tree, candidate.tree_sha);
                assert_ne!(mismatch.destination_tree, candidate.tree_sha);
                assert!(error.message.contains(&candidate.tree_sha));
                assert!(error.message.contains(&mismatch.destination_tree));
            });
        }
    }

    #[test]
    fn missing_candidate_commit_names_it_and_the_recover_command() {
        with_git_candidate(|repo, store| {
            let mut candidate = hand_commit_candidate(repo);
            candidate.candidate_sha = "0".repeat(40);

            let error =
                CandidateGateCheckout::materialize(repo, "run-7", None, Some(&candidate), store)
                    .err()
                    .expect("an absent candidate commit cannot be gated");

            assert!(error.message.contains(&candidate.candidate_sha));
            assert!(error.message.contains("homeboy agent-task recover run-7"));
            assert!(!error.message.contains("run a new Cook"));
        });
    }

    #[test]
    fn executed_lab_tree_mismatch_is_rejected_at_real_checkout_binding_boundary() {
        with_git_candidate(|repo, store| {
            let checkout = CandidateGateCheckout::materialize(
                repo,
                "lab-binding-fixture",
                None,
                Some(
                    &crate::agent_task_promotion::tests::candidate_snapshot::snapshot(
                        repo,
                        &run_git_trimmed(repo, &["rev-parse", "HEAD"]).unwrap(),
                        "gate-test",
                    ),
                ),
                store,
            )
            .unwrap()
            .unwrap();
            let environment = crate::agent_task_gate::AgentTaskGateEnvironmentPolicy {
                hydrate_rust_cache: false,
                ..Default::default()
            };
            let mut gate = crate::agent_task_gate::run_gate_command_with_supervision(
                repo,
                1,
                "printf executed",
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
                None,
                None,
                &environment,
                &[],
            )
            .unwrap();
            assert_eq!(gate.stdout, "executed");
            // Deliberately corrupt proof at this consumer boundary. This test
            // does not claim synthetic admitted receipts as transport evidence.
            gate.lab_receipt = Some(
                json!({"schema":crate::agent_task_gate::placement::LAB_GATE_RECEIPT_SCHEMA,
                "candidate":{"fingerprint":{"tree":"mismatched-executed-tree"}}}),
            );
            let error =
                bind_lab_gate_candidate_checkout(&mut gate, &checkout.identity()).unwrap_err();
            assert_eq!(error.details["field"], "gate.candidate");
            gate.lab_receipt = Some(
                json!({"schema":crate::agent_task_gate::placement::LAB_GATE_DISPOSITION_SCHEMA, "executed":false}),
            );
            assert!(
                bind_lab_gate_candidate_checkout(&mut gate, &checkout.identity()).is_err(),
                "non-execution evidence cannot make an executed passing gate green"
            );
        });
    }

    const IDENTITY_PROBE: &str = "resolve.readonly_probe.runner_homeboy_identity";

    thread_local! {
        // Mirrors the Lab runner's staging scope: successful observations live
        // only while the outermost guard is held on this thread.
        static OBSERVED: std::cell::RefCell<Option<std::collections::BTreeSet<String>>> =
            const { std::cell::RefCell::new(None) };
    }

    struct ObservedScope(bool);
    impl Drop for ObservedScope {
        fn drop(&mut self) {
            if self.0 {
                OBSERVED.with(|slot| *slot.borrow_mut() = None);
            }
        }
    }

    /// A Lab runner whose admission observes the runner identity, as the
    /// native transport does for each preflight and gate command.
    struct IdentityProbingTransport {
        previous: Arc<dyn crate::agent_task_gate::placement::LabGateTransport>,
    }

    impl crate::agent_task_gate::placement::LabGateTransport for IdentityProbingTransport {
        fn declared_runner(&self, command: &str) -> Result<Option<String>> {
            self.previous.declared_runner(command)
        }
        fn execute(
            &self,
            cwd: &Path,
            request: &crate::agent_task_gate::placement::LabGateRequest,
            supervision: Option<&crate::agent_task_gate::GateSupervision>,
        ) -> Result<crate::agent_task_gate::placement::LabGateReceipt> {
            if !request.runner_id.starts_with("identity-round-") {
                return self.previous.execute(cwd, request, supervision);
            }
            let cached = OBSERVED.with(|slot| {
                let mut slot = slot.borrow_mut();
                let cached = slot
                    .as_ref()
                    .is_some_and(|observed| observed.contains(&request.runner_id));
                if let Some(observed) = slot.as_mut() {
                    observed.insert(request.runner_id.clone());
                }
                cached
            });
            if !cached {
                homeboy_engine_primitives::phase_timing::PhaseTimer::current().finish(
                    IDENTITY_PROBE,
                    std::time::Instant::now(),
                    false,
                );
            }
            local_lab_receipt(cwd, request, supervision)
        }
    }

    /// Run a Lab gate request in `cwd` and return the receipt the runner
    /// would have returned for it.
    fn local_lab_receipt(
        cwd: &Path,
        request: &crate::agent_task_gate::placement::LabGateRequest,
        supervision: Option<&crate::agent_task_gate::GateSupervision>,
    ) -> Result<crate::agent_task_gate::placement::LabGateReceipt> {
        let mut environment = request.environment.clone();
        environment.lab_runner = None;
        let mut report = crate::agent_task_gate::run_gate_command_with_supervision(
            cwd,
            request.index,
            if request.preflight_only {
                "true"
            } else {
                &request.label
            },
            request.visibility,
            request.reveal_policy,
            None,
            supervision,
            &environment,
            &[],
        )?;
        report.environment.lab_runner = Some(request.runner_id.clone());
        if request.preflight_only {
            report.status = AgentTaskGateStatus::Skipped;
        }
        Ok(crate::agent_task_gate::placement::LabGateReceipt {
            schema: crate::agent_task_gate::placement::LAB_GATE_RECEIPT_SCHEMA.to_string(),
            request_sha256: request.identity()?,
            candidate: request.candidate.clone(),
            execution_context:
                homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(
                    Some("controller-run"),
                    &request.runner_id,
                    "job",
                    "homeboy",
                    "reservation",
                )?
                .evidence_record()?,
            report,
            setup: vec![],
            readiness: request
                .preflight_only
                .then(|| json!({"status":"ready"})),
            materialization: None,
            artifact_ref: None,
        })
    }

    /// #16503: a gate round observes each runner's Homeboy identity once,
    /// across its toolchain admission and every gate command; the next round
    /// observes it again.
    #[test]
    fn one_gate_round_probes_each_runner_identity_once() {
        use crate::agent_task_gate::placement;
        with_git_candidate(|repo, store| {
            placement::register_lab_gate_transport(Arc::new(IdentityProbingTransport {
                previous: placement::active_transport(),
            }));
            placement::TEST_RUNNER_IDENTITY_SCOPE.with(|scope| {
                scope.set(Some(|| {
                    Box::new(ObservedScope(OBSERVED.with(|slot| {
                        let mut slot = slot.borrow_mut();
                        let owner = slot.is_none();
                        slot.get_or_insert_with(Default::default);
                        owner
                    })))
                }))
            });
            let candidate =
                crate::agent_task_promotion::candidate_fingerprint(&repo.display().to_string())
                    .unwrap();
            let snapshot = crate::agent_task_promotion::tests::candidate_snapshot::snapshot(
                repo,
                &run_git_trimmed(repo, &["rev-parse", "HEAD"]).unwrap(),
                "gate-test",
            );
            for (round, runner) in ["identity-round-a", "identity-round-b"]
                .into_iter()
                .cycle()
                .take(4)
                .enumerate()
            {
                let run = store
                    .start_run(
                        homeboy_core::observation::NewRunRecordBuilder::new("agent-task").build(),
                    )
                    .unwrap();
                let _timing = homeboy_core::observation::phase_context::for_run(store, &run.id);
                let options: AgentTaskPromotionRequest = serde_json::from_value(json!({
                    "source":"{}", "source_run_id":run.id, "to_worktree":"fixture", "gates":{
                        "verify":["true", "true", "true"], "hydrate_dependencies":false,
                        "gate_environment":{"lab_runner":runner, "hydrate_rust_cache":false}
                    }
                }))
                .unwrap();
                let report =
                    run_promotion_gates(&options, repo, Some(&candidate), Some(&snapshot), store)
                        .unwrap();
                assert_eq!(report.deterministic_gates.len(), 3, "round {round}");
                assert!(report
                    .deterministic_gates
                    .iter()
                    .all(|gate| gate.status == AgentTaskGateStatus::Succeeded));
                let spans = store.phase_spans(&run.id).unwrap().spans;
                let admission = spans
                    .iter()
                    .filter(|span| span.id == "admit.gate_toolchains")
                    .count();
                assert_eq!(admission, 0, "round {round} sends no readiness handoff");
                assert_eq!(
                    spans
                        .iter()
                        .filter(|span| span.id == IDENTITY_PROBE)
                        .count(),
                    1,
                    "round {round} probes runner `{runner}` once"
                );
            }
        });
    }

    const ADMISSION_WAIT_RUNNER: &str = "identity-round-admission-wait";
    const ADMISSION_WAIT_RUN: &str = "reverify-admission-wait";
    static WAITING_RECORD: std::sync::Mutex<
        Option<crate::agent_task_lifecycle::AgentTaskRunRecord>,
    > = std::sync::Mutex::new(None);

    /// A Lab runner that holds the gate in its capacity queue, reporting the
    /// structured admission wait as the native transport does, then runs it.
    struct AdmissionWaitingTransport(IdentityProbingTransport);

    impl crate::agent_task_gate::placement::LabGateTransport for AdmissionWaitingTransport {
        fn declared_runner(&self, command: &str) -> Result<Option<String>> {
            self.0.declared_runner(command)
        }
        fn execute(
            &self,
            cwd: &Path,
            request: &crate::agent_task_gate::placement::LabGateRequest,
            supervision: Option<&crate::agent_task_gate::GateSupervision>,
        ) -> Result<crate::agent_task_gate::placement::LabGateReceipt> {
            if request.runner_id == ADMISSION_WAIT_RUNNER && !request.preflight_only {
                let supervision = supervision.expect("Lab gates run supervised");
                (supervision.on_heartbeat)(&crate::agent_task_gate::AgentTaskGateLiveStatus {
                    admission_wait: Some(crate::agent_task_gate::GateAdmissionWait {
                        waiting_for: "queued_for_runner_capacity".to_string(),
                        next_check_at: chrono::Utc::now() + chrono::Duration::seconds(30),
                        cpu_weight: None,
                        weight_source: None,
                        runner_id: None,
                        detail: None,
                        ..Default::default()
                    }),
                    runner_job_id: Some("job-queued".to_string()),
                    ..Default::default()
                })?;
                // What status reads while the gate waits in the queue.
                *WAITING_RECORD.lock().unwrap() = Some(
                    crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?
                        .read_record(ADMISSION_WAIT_RUN)?,
                );
                // The runner, not this controller, spawns the admitted gate.
                return self.0.execute(cwd, request, None);
            }
            self.0.execute(cwd, request, supervision)
        }
    }

    /// A re-verification of the fixture repository's HEAD on `runner`, with
    /// the attempt record its gate progress is written to.
    struct ReverificationFixture {
        lifecycle_store: crate::agent_task_lifecycle::AgentTaskLifecycleStore,
        run_id: &'static str,
        candidate: crate::agent_task::AgentTaskCandidate,
        promotion: AgentTaskPromotionReport,
    }

    impl ReverificationFixture {
        fn new(repo: &Path, run_id: &'static str, runner: &str) -> Self {
            let lifecycle_store =
                crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            lifecycle_store
                .submit_plan_with_runtime_admission(
                    &crate::agent_task_scheduler::AgentTaskPlan::new("reverify", Vec::new()),
                    run_id,
                    |_| Ok(json!({})),
                )
                .unwrap();
            let candidate = crate::agent_task_promotion::tests::candidate_snapshot::snapshot(
                repo,
                &run_git_trimmed(repo, &["rev-parse", "HEAD"]).unwrap(),
                run_id,
            );
            let promotion = serde_json::from_value(json!({
                "status": "applied",
                "source": { "kind": "fixture", "task_id": "task" },
                "to_worktree": "fixture",
                "target": { "worktree": "fixture" },
                "candidate": null,
                "provenance": { "resume_contract": { "gates": {
                    "verify": ["true"], "hydrate_dependencies": false,
                    "gate_environment": { "lab_runner": runner, "hydrate_rust_cache": false }
                } } },
                "operator_notification": { "status": "completed", "message": "fixture" }
            }))
            .unwrap();
            Self {
                lifecycle_store,
                run_id,
                candidate,
                promotion,
            }
        }

        fn verify(
            &self,
            repo: &Path,
            store: &homeboy_core::observation::ObservationStore,
        ) -> Result<AgentTaskPromotionReport> {
            let gates = serde_json::from_value(
                self.promotion.provenance["resume_contract"]["gates"].clone(),
            )
            .unwrap();
            verify_publication_candidate(
                &self.promotion,
                gates,
                repo,
                &self.candidate,
                store,
                &self.lifecycle_store,
                self.run_id,
            )
        }
    }

    /// #20300: publication re-verification gates report progress and Lab
    /// admission waits on the attempt, so a queued re-verification is a live
    /// wait status can name, not a stall `recover` restarts.
    #[test]
    fn publication_reverification_records_gate_admission_wait() {
        use crate::agent_task_gate::placement;
        with_git_candidate(|repo, store| {
            placement::register_lab_gate_transport(Arc::new(AdmissionWaitingTransport(
                IdentityProbingTransport {
                    previous: placement::active_transport(),
                },
            )));
            let fixture =
                ReverificationFixture::new(repo, ADMISSION_WAIT_RUN, ADMISSION_WAIT_RUNNER);
            fixture.verify(repo, store).unwrap();

            // Re-verification ended, so its progress no longer reads live
            // (#20411); the wait it recorded stays as evidence.
            let ended = fixture.lifecycle_store.read_record(fixture.run_id).unwrap();
            let progress = ended.promotion_progress().unwrap();
            assert!(!progress.active, "{progress:?}");
            assert_eq!(
                progress.admission_wait.as_ref().unwrap().waiting_for,
                "queued_for_runner_capacity"
            );

            let record = WAITING_RECORD.lock().unwrap().take().expect("queued gate");
            let progress = record.promotion_progress().unwrap();
            assert_eq!(
                progress.admission_wait.as_ref().unwrap().waiting_for,
                "queued_for_runner_capacity",
                "{progress:?}"
            );
            let heartbeat_at = chrono::DateTime::parse_from_rfc3339(
                progress.updated_at.as_deref().expect("progress timestamp"),
            )
            .unwrap()
            .with_timezone(&chrono::Utc);
            let now = heartbeat_at + chrono::Duration::seconds(30);
            assert!(
                crate::agent_task_lifecycle::cook_continuation_stall_at(&record, now).is_none()
            );
            let live = crate::agent_task_lifecycle::cook_live_phase_at(&record, now)
                .expect("live phase while re-verifying");
            assert!(
                live.summary
                    .contains("gate queued=unknown (queued_for_runner_capacity) ran=0s"),
                "{}",
                live.summary
            );
        });
    }

    // Not an `identity-round-` runner: transports other tests register pass it
    // through to this one.
    const HELD_IN_QUEUE_RUNNER: &str = "reverify-held-in-queue";

    /// How long the queue-held transport waits for a stop before declaring
    /// the hang reproduced; the reported hang lasted 15+ minutes (#20304).
    const HELD_IN_QUEUE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

    /// A Lab runner whose capacity queue never admits the gate: it reports the
    /// queued job and admission wait until its supervision cancels it, which
    /// is the only way the controller can withdraw a queued Lab job.
    struct HeldInQueueTransport {
        previous: Arc<dyn crate::agent_task_gate::placement::LabGateTransport>,
        /// Notify the stopper once the first queued heartbeat has been recorded.
        queued: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        withdrawn: Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::agent_task_gate::placement::LabGateTransport for HeldInQueueTransport {
        fn declared_runner(&self, command: &str) -> Result<Option<String>> {
            self.previous.declared_runner(command)
        }
        fn execute(
            &self,
            cwd: &Path,
            request: &crate::agent_task_gate::placement::LabGateRequest,
            supervision: Option<&crate::agent_task_gate::GateSupervision>,
        ) -> Result<crate::agent_task_gate::placement::LabGateReceipt> {
            if request.runner_id != HELD_IN_QUEUE_RUNNER {
                return self.previous.execute(cwd, request, supervision);
            }
            if request.preflight_only {
                return local_lab_receipt(cwd, request, supervision);
            }
            let supervision = supervision.expect("Lab gates run supervised");
            let started = std::time::Instant::now();
            loop {
                (supervision.on_heartbeat)(&crate::agent_task_gate::AgentTaskGateLiveStatus {
                    admission_wait: Some(crate::agent_task_gate::GateAdmissionWait {
                        waiting_for: "queued_for_runner_capacity".to_string(),
                        next_check_at: chrono::Utc::now() + chrono::Duration::seconds(30),
                        cpu_weight: None,
                        weight_source: None,
                        runner_id: None,
                        detail: None,
                        ..Default::default()
                    }),
                    runner_job_id: Some("job-held".to_string()),
                    ..Default::default()
                })?;
                if let Some(queued) = self.queued.lock().unwrap().take() {
                    queued
                        .send(())
                        .expect("stopper is waiting for the queued job");
                }
                if (supervision.is_cancelled)() {
                    self.withdrawn
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    return Err(Error::internal_unexpected(
                        "queued gate job withdrawn before admission",
                    ));
                }
                assert!(
                    started.elapsed() < HELD_IN_QUEUE_DEADLINE,
                    "re-verification stayed queued on the Lab after recover stopped: \
                     its supervision never cancels the queued job, so the wait is unbounded (#20304)"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    /// #20304: a re-verification gate held in a Lab capacity queue is
    /// withdrawn when `recover`, the foreground client running it, is stopped
    /// by its admission bound or a signal. Under plain declared supervision
    /// nothing cancelled the queued job, so `recover` hung for 15+ minutes;
    /// this test reproduces that as a deadline failure.
    #[test]
    fn publication_reverification_queued_on_the_lab_stops_with_recover() {
        use crate::agent_task_gate::placement;
        use homeboy_core::foreground_wait;
        with_git_candidate(|repo, store| {
            let (queued_tx, queued_rx) = std::sync::mpsc::channel();
            let withdrawn = Arc::new(std::sync::atomic::AtomicBool::new(false));
            placement::register_lab_gate_transport(Arc::new(HeldInQueueTransport {
                previous: placement::active_transport(),
                queued: std::sync::Mutex::new(Some(queued_tx)),
                withdrawn: withdrawn.clone(),
            }));
            let fixture =
                ReverificationFixture::new(repo, "reverify-held-in-queue", HELD_IN_QUEUE_RUNNER);
            let started = std::time::Instant::now();
            let result = foreground_wait::with_foreground_wait_reporting(
                foreground_wait::ForegroundWaitPolicy::default(),
                Arc::new(|_: &str| {}),
                || {
                    // Deliver the simulated timeout from outside the gate
                    // thread, only after the job is queued and can be withdrawn.
                    let scope = foreground_wait::current().expect("recover's scope");
                    let stopper = std::thread::spawn(move || {
                        queued_rx
                            .recv_timeout(HELD_IN_QUEUE_DEADLINE)
                            .expect("Lab gate job was registered as queued");
                        scope.request_stop(foreground_wait::WaitStop::AdmissionTimeout {
                            waited: std::time::Duration::from_millis(200),
                            limit: std::time::Duration::from_millis(100),
                        });
                    });
                    let result = fixture.verify(repo, store);
                    stopper.join().unwrap();
                    result
                },
            );
            assert!(
                withdrawn.load(std::sync::atomic::Ordering::SeqCst),
                "the queued gate job was withdrawn"
            );
            assert!(started.elapsed() < HELD_IN_QUEUE_DEADLINE);
            // A withdrawn gate never judged the candidate: re-verification
            // does not come back green.
            if let Ok(report) = &result {
                assert!(!report.finalization_eligible(), "{report:#?}");
                // Nor is it a red verdict: delivery keeps it retryable for
                // `recover` instead of ending the Cook `gate_failed` (#20241).
                let refusal = crate::agent_task_finalization::validate_finalization_gates(
                    &report.gate_results,
                )
                .expect_err("a withdrawn gate is not green");
                assert!(refusal.retryable.unwrap_or(false), "{refusal:?}");
                assert_ne!(
                    crate::agent_task_service::CookDeliveryBlockerCode::of_error(&refusal),
                    Some(crate::agent_task_service::CookDeliveryBlockerCode::Gate(
                        GateVerdict::GateFailed
                    )),
                    "{refusal:?}"
                );
            }
            // The wait was recorded while it lasted, so status named it.
            let record = fixture.lifecycle_store.read_record(fixture.run_id).unwrap();
            assert_eq!(
                record
                    .promotion_progress()
                    .unwrap()
                    .admission_wait
                    .as_ref()
                    .unwrap()
                    .waiting_for,
                "queued_for_runner_capacity"
            );
        });
    }
}

fn run_declared_promotion_test(
    options: &AgentTaskPromotionRequest,
    worktree_path: &Path,
    index: usize,
    plan: &homeboy_engine_primitives::test_execution::TestExecutionPlan,
) -> Result<crate::agent_task_gate::AgentTaskGateReport> {
    let run_dir = homeboy_core::engine::run_dir::RunDir::create()?;
    let runtime_tmpdir = homeboy_core::engine::invocation::InvocationGuard::acquire(
        &run_dir,
        &homeboy_core::engine::invocation::InvocationRequirements::default(),
    )?;
    let mut gate_environment = options.gates.gate_environment.clone();
    gate_environment.hydrate_rust_cache &= options.gates.hydrate_dependencies;
    gate_environment.hydrate_dependencies &= options.gates.hydrate_dependencies;
    let supervision = GATE_SUPERVISION.with(|slot| slot.borrow().clone());
    let timeout = plan.suite_timeout();
    let supervision = supervision.map(|supervision| crate::agent_task_gate::GateSupervision {
        timeout,
        no_progress_timeout: supervision.no_progress_timeout,
        heartbeat_interval: supervision.heartbeat_interval,
        on_spawn: supervision.on_spawn.clone(),
        on_heartbeat: supervision.on_heartbeat.clone(),
        placement_override: supervision.placement_override.clone(),
        is_cancelled: supervision.is_cancelled.clone(),
    });
    let fallback_supervision = crate::agent_task_gate::GateSupervision {
        timeout,
        no_progress_timeout: timeout,
        heartbeat_interval: Duration::from_secs(5),
        on_spawn: Arc::new(|_, _| Ok(())),
        on_heartbeat: Arc::new(|_| Ok(())),
        placement_override: Arc::new(|| None),
        is_cancelled: Arc::new(|| false),
    };
    let result = crate::agent_task_gate::run_declared_test_with_supervision(
        worktree_path,
        index,
        plan,
        AgentTaskGateVisibility::Visible,
        AgentTaskGateRevealPolicy::FullEvidence,
        Some(&runtime_tmpdir.context().tmp_dir),
        supervision.as_ref().or(Some(&fallback_supervision)),
        &gate_environment,
        &options.gates.gate_package_artifacts,
    );
    finish_promotion_gate_run_dir(&run_dir, result.is_ok());
    result
}

fn bounded_setup_error_text(value: &str) -> String {
    const MAX_BYTES: usize = 4096;
    let mut result = String::new();
    for character in value.chars() {
        if result.len() + character.len_utf8() > MAX_BYTES {
            break;
        }
        result.push(character);
    }
    result
}

/// Retry action for a gate setup failure whose cause cannot change between
/// attempts: a validation error the cause itself marked non-retryable, such as a
/// Lab gate rejected in preflight for a missing runner `secret_env` ref (#16121).
pub(crate) const GATE_SETUP_FIX_CONFIGURATION: &str = "fix_configuration";

fn gate_setup_failure_is_deterministic(error: &Error) -> bool {
    error.retryable == Some(false) && error.code.as_str().starts_with("validation.")
}

fn gate_setup_failure(classification: &str, component: &str, error: Error) -> Error {
    let deterministic = gate_setup_failure_is_deterministic(&error);
    let retry_action = if deterministic {
        GATE_SETUP_FIX_CONFIGURATION
    } else {
        "retry_dependency_hydration"
    };
    let mut failure = Error::dependency_step_failed(
        "promotion.gate_setup",
        component.to_string(),
        None,
        Vec::new(),
        Vec::new(),
        None,
        Some(serde_json::json!({
            "classification": classification,
            "code": error.code.as_str(),
            "message": bounded_setup_error_text(&homeboy_core::redaction::redact_string(&error.message)),
            "details": bounded_setup_error_text(&homeboy_core::redaction::redact_string(&error.details.to_string())),
            "retry_action": retry_action,
        })),
    );
    if deterministic {
        failure.retryable = Some(false);
    }
    failure
}

pub(crate) fn gate_setup_outcome_failure(
    classification: &str,
    outcome: &homeboy_core::deps::DependencyHydrationOutcome,
) -> Error {
    let mut bounded_outcome = outcome.clone();
    bounded_outcome.cwd = bounded_setup_error_text(&bounded_outcome.cwd);
    // The full streams stay in the gate's setup evidence; the diagnostic keeps
    // the excerpt that names the cause, not the install's first bytes.
    bounded_outcome.stdout = homeboy_core::deps::failure_output_excerpt(&bounded_outcome.stdout);
    bounded_outcome.stderr = homeboy_core::deps::failure_output_excerpt(&bounded_outcome.stderr);
    let logs = [
        (!bounded_outcome.stdout.is_empty()).then(|| format!("stdout: {}", bounded_outcome.stdout)),
        (!bounded_outcome.stderr.is_empty()).then(|| format!("stderr: {}", bounded_outcome.stderr)),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut error = Error::dependency_step_failed(
        "promotion.gate_setup",
        outcome.provider_id.clone(),
        outcome.exit_code,
        logs,
        Vec::new(),
        Some(outcome.command.join(" ")),
        Some(serde_json::json!({
            "classification": classification,
            "outcome": bounded_outcome,
            "retry_action": "retry_dependency_hydration",
        })),
    );
    // The generic message names only the dependency provider ("component
    // 'pnpm'"), which reads like a missing Homeboy component rather than a
    // missing tool or failed install (#15338). Say what actually happened.
    error.message = format!("{}: {}", error.message, gate_setup_outcome_summary(outcome));
    if outcome.network_failure() {
        error.details["problem"] = serde_json::json!("network failure during dependency setup");
    }
    if classification == "lab_gate_setup" {
        error.retryable = Some(outcome.is_transient());
        if error.retryable == Some(false) {
            error.details["cause"]["retry_action"] =
                serde_json::json!(GATE_SETUP_FIX_CONFIGURATION);
        }
    }
    error
}

/// One-line operator explanation of a failed dependency hydration outcome.
fn gate_setup_outcome_summary(outcome: &homeboy_core::deps::DependencyHydrationOutcome) -> String {
    use homeboy_core::deps::DependencyHydrationTermination as Termination;
    let command = outcome.command.join(" ");
    let program = outcome
        .command
        .first()
        .map(String::as_str)
        .unwrap_or("the dependency command");
    let summary = match outcome.termination {
        Termination::SpawnFailed => format!(
            "`{command}` could not be started; install `{program}` where the Homeboy controller runs gates (or make it available on PATH)"
        ),
        Termination::TimedOut => format!("`{command}` timed out"),
        Termination::NoProgress => format!("`{command}` stopped making progress"),
        Termination::Cancelled => format!("`{command}` was cancelled"),
        Termination::OutputValidationFailed => format!(
            "`{command}` finished but did not produce its declared outputs"
        ),
        Termination::ExitFailure | Termination::Completed | Termination::NotStarted => {
            match outcome.exit_code {
                Some(code) => format!("`{command}` exited with status {code}"),
                None => format!("`{command}` failed ({})", outcome.reason),
            }
        }
    };
    let summary = if outcome.network_failure() {
        format!("{summary} after a network failure")
    } else {
        summary
    };
    let last_output = outcome
        .failure_line()
        .map(|(stream, line)| format!("{stream}: {line}"));
    let cwd = bounded_setup_error_text(&homeboy_core::redaction::redact_string(&outcome.cwd));
    match last_output {
        Some(output) => format!(
            "{summary}; cwd: {cwd}; last output: {}",
            bounded_setup_error_text(&homeboy_core::redaction::redact_string(&output))
        ),
        None => format!("{summary}; cwd: {cwd}"),
    }
}

/// The harvested candidate commit's tree is not the destination's candidate
/// tree, so gating either would not gate the other (#16303).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateTreeMismatch {
    pub candidate_sha: String,
    pub candidate_tree: String,
    pub destination_tree: String,
    /// The Homeboy candidate the destination holds instead, when its tree is
    /// one (#20458).
    pub left_by: Option<CandidateLeftBy>,
}

/// The candidate ref whose tree a mismatched destination holds, and the Cook
/// that ref belongs to when it is a Cook's own candidate ref.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CandidateLeftBy {
    pub cook_id: Option<String>,
    pub candidate_ref: String,
}

impl std::fmt::Display for CandidateTreeMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "harvested candidate {} has tree {}, but the promotion destination tree is {}",
            self.candidate_sha, self.candidate_tree, self.destination_tree
        )?;
        if let Some(left_by) = &self.left_by {
            match &left_by.cook_id {
                Some(cook) => write!(
                    formatter,
                    "; the destination holds Cook {cook}'s changes, kept at {}",
                    left_by.candidate_ref
                )?,
                None => write!(
                    formatter,
                    "; the destination holds the Homeboy candidate kept at {}",
                    left_by.candidate_ref
                )?,
            }
        }
        Ok(())
    }
}

impl std::error::Error for CandidateTreeMismatch {}

impl CandidateTreeMismatch {
    /// A post-apply resume whose destination no longer holds the checkpointed
    /// candidate tree. The checkpoint cannot be resumed until the destination
    /// is the candidate again; the legal recovery is a replacement fork.
    pub(crate) fn into_resume_error(self) -> Error {
        Error::new(
            homeboy_core::ErrorCode::ValidationInvalidArgument,
            format!("promotion resume refused: {self}"),
            json!({
                "field": "promotion.candidate.tree_sha",
                "kind": "candidate_tree_mismatch",
                "candidate_sha": self.candidate_sha,
                "candidate_tree": self.candidate_tree,
                "destination_tree": self.destination_tree,
                "left_by": self.left_by,
                "recovery": { "action": "replace_checkpoint" },
            }),
        )
        .with_retryable(false)
        .with_source(self)
    }
}

impl From<CandidateTreeMismatch> for Error {
    fn from(mismatch: CandidateTreeMismatch) -> Self {
        Error::new(
            homeboy_core::ErrorCode::ValidationInvalidArgument,
            mismatch.to_string(),
            json!({
                "field": "promotion.candidate.tree_sha",
                "candidate_sha": mismatch.candidate_sha,
                "candidate_tree": mismatch.candidate_tree,
                "destination_tree": mismatch.destination_tree,
                "left_by": mismatch.left_by,
            }),
        )
        .with_source(mismatch)
    }
}

/// A run-scoped detached worktree whose commit tree is exactly the promoted
/// candidate. The source destination stays dirty for final commit/push/PR.
struct CandidateGateCheckout {
    source_root: PathBuf,
    path: PathBuf,
    allocation: crate::controller_scratch::ControllerScratchAllocation,
    identity: AgentTaskGateCandidateCheckout,
}

impl CandidateGateCheckout {
    fn materialize(
        source_root: &Path,
        run_id: &str,
        expected_candidate: Option<&crate::agent_task_promotion::AgentTaskPromotionCandidate>,
        committed_candidate: Option<&crate::agent_task::AgentTaskCandidate>,
        observation_store: &homeboy_core::observation::ObservationStore,
    ) -> Result<Option<Self>> {
        if !source_root.is_dir() {
            // An external provider can report an opaque or not-yet-mounted
            // destination. Preserve its existing direct verification path.
            return Ok(None);
        }
        let head = homeboy_core::git::run_git_output(
            source_root,
            &["rev-parse", "--verify", "HEAD^{commit}"],
            "inspect promotion worktree",
        )
        .map_err(|error| Error::git_command_failed(error.to_string()))?;
        if !head.status.success() {
            // Provider-owned and bootstrap destinations can still be verified,
            // but have no committed Git candidate to materialize.
            return Ok(None);
        }
        let candidate =
            crate::agent_task_promotion::candidate_fingerprint(&source_root.display().to_string())?;
        if let Some(expected_candidate) = expected_candidate {
            if &candidate != expected_candidate {
                return Err(Error::validation_invalid_argument(
                    "promotion.provenance.candidate",
                    "promotion destination differs from the checkpointed candidate before deterministic verification",
                    Some(source_root.display().to_string()),
                    None,
                ));
            }
        }
        let crate::agent_task_promotion::AgentTaskPromotionCandidate::Git { fingerprint } =
            candidate
        else {
            return Ok(None);
        };
        // The candidate's identity is its tree: the harvested commit is this
        // destination's candidate whenever its tree is the destination tree,
        // whether HEAD is the base or an operator's commit of that tree.
        let reachable = committed_candidate.filter(|committed| {
            run_git_trimmed(
                source_root,
                &[
                    "cat-file",
                    "-e",
                    &format!("{}^{{commit}}", committed.candidate_sha),
                ],
            )
            .is_ok()
        });
        let commit = match reachable {
            // The harvested candidate commit is the gated identity (#16303).
            Some(committed) if committed.tree_sha == fingerprint.tree => {
                committed.candidate_sha.clone()
            }
            Some(committed) => {
                return Err(CandidateTreeMismatch {
                    candidate_sha: committed.candidate_sha.clone(),
                    candidate_tree: committed.tree_sha.clone(),
                    destination_tree: fingerprint.tree.clone(),
                    left_by: None,
                }
                .into())
            }
            None => {
                let missing = committed_candidate.map_or_else(
                    || format!("candidate ref refs/homeboy/candidates/{run_id}"),
                    |committed| format!("candidate commit {}", committed.candidate_sha),
                );
                return Err(Error::validation_invalid_argument(
                    "candidate",
                    format!("{missing} is missing from the destination repository; restore it, then run `homeboy agent-task recover {run_id}`"),
                    Some(source_root.display().to_string()),
                    None,
                ));
            }
        };
        let data_root = observation_store.data_root().ok_or_else(|| {
            Error::internal_unexpected("promotion observation store has no data root")
        })?;
        let allocation = crate::controller_scratch::allocate_attempt_at(
            data_root,
            run_id,
            "promotion-candidate-checkout",
            "candidate",
            1,
        )?;
        crate::controller_scratch::mark_attempt_ephemeral(&allocation)?;
        let path = allocation.path.clone();
        run_git_trimmed(
            source_root,
            &[
                "worktree",
                "add",
                "--detach",
                &path.display().to_string(),
                &commit,
            ],
        )?;
        let checkout = Self {
            source_root: source_root.to_path_buf(),
            path,
            allocation,
            identity: AgentTaskGateCandidateCheckout {
                schema: "homeboy/agent-task-gate-candidate-checkout/v2".to_string(),
                commit,
                tree: fingerprint.tree,
            },
        };
        let status = run_git_trimmed(
            &checkout.path,
            &["status", "--porcelain", "--untracked-files=all"],
        )?;
        if !status.is_empty() {
            return Err(Error::validation_invalid_argument(
                "promotion",
                "immutable candidate checkout is unexpectedly dirty",
                Some(checkout.path.display().to_string()),
                None,
            ));
        }
        Ok(Some(checkout))
    }

    fn identity(&self) -> AgentTaskGateCandidateCheckout {
        self.identity.clone()
    }
}

impl Drop for CandidateGateCheckout {
    fn drop(&mut self) {
        let _ = homeboy_core::git::run_git_output(
            &self.source_root,
            &[
                "worktree",
                "remove",
                "--force",
                &&self.path.to_string_lossy(),
            ],
            "inspect promotion worktree",
        )
        .map(|output| output.status);
        let _ = crate::controller_scratch::release_attempt(
            &self.allocation,
            "candidate_checkout_removed",
            serde_json::json!({ "commit": self.identity.commit, "tree": self.identity.tree }),
        );
        let _ = homeboy_core::git::run_git_output(
            &self.source_root,
            &["worktree", "prune"],
            "inspect promotion worktree",
        )
        .map(|output| output.status);
    }
}

fn run_promotion_gate(
    options: &AgentTaskPromotionRequest,
    worktree_path: &Path,
    index: usize,
    command: &str,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    observation_store: &homeboy_core::observation::ObservationStore,
) -> Result<crate::agent_task_gate::AgentTaskGateReport> {
    let run_id = options
        .source_run_id
        .as_deref()
        .unwrap_or("unrecorded-promotion");
    let data_root = observation_store.data_root().ok_or_else(|| {
        Error::internal_unexpected("promotion observation store has no data root")
    })?;
    let allocation = crate::controller_scratch::allocate_attempt_at(
        data_root,
        run_id,
        "promotion-verification",
        &format!("gate-{index}"),
        1,
    )?;
    let run_dir = match homeboy_core::engine::run_dir::RunDir::create() {
        Ok(run_dir) => run_dir,
        Err(error) => {
            crate::controller_scratch::release_attempt(
                &allocation,
                "verification_runtime_setup_failed",
                serde_json::json!({ "error": error.message }),
            )?;
            return Err(error);
        }
    };
    let runtime_tmpdir = match homeboy_core::engine::invocation::InvocationGuard::acquire(
        &run_dir,
        &homeboy_core::engine::invocation::InvocationRequirements::default(),
    ) {
        Ok(runtime_tmpdir) => runtime_tmpdir,
        Err(error) => {
            finish_promotion_gate_run_dir(&run_dir, false);
            crate::controller_scratch::release_attempt(
                &allocation,
                "verification_runtime_setup_failed",
                serde_json::json!({ "error": error.message }),
            )?;
            return Err(error);
        }
    };
    let supervision = GATE_SUPERVISION.with(|slot| slot.borrow().clone());
    let mut gate_environment = options.gates.gate_environment.clone();
    // A dependency-hydration opt-out also opts out of controller Rust cache
    // hydration, and of the runner-side hydration a Lab gate performs; the
    // verification then runs solely with its isolated gate state.
    gate_environment.hydrate_rust_cache &= options.gates.hydrate_dependencies;
    gate_environment.hydrate_dependencies &= options.gates.hydrate_dependencies;
    if gate_environment.lab_runner.is_none() {
        gate_environment.lab_runner = crate::agent_task_gate::placement::declared_runner(command)?;
    }
    // Local gates recheck toolchains in their own isolated HOME/XDG. A Lab
    // placement's toolchains were admitted once for the Cook
    // (`preflight_verify_gate_options`); a per-gate readiness handoff would
    // double every gate's Lab round trips (#16583).
    let preflight = if gate_environment.lab_runner.is_some() {
        Ok(())
    } else {
        crate::agent_task_gate::preflight_gate_toolchains(
            worktree_path,
            &gate_environment,
            &options.gates.required_toolchains(),
            &options.gates.gate_package_artifacts,
            Some(&runtime_tmpdir.context().tmp_dir),
            options.gates.gate_timeout(),
        )
    };
    let result = if let Err(error) = preflight {
        Err(gate_setup_failure(
            "destination_gate_toolchain",
            "destination_gate_workspace",
            error,
        ))
    } else if let Some(supervision) = supervision.as_deref() {
        crate::agent_task_gate::run_gate_command_with_supervision(
            worktree_path,
            index,
            command,
            visibility,
            reveal_policy,
            Some(&runtime_tmpdir.context().tmp_dir),
            Some(supervision),
            &gate_environment,
            &options.gates.gate_package_artifacts,
        )
    } else {
        verify_promotion_gate(
            worktree_path,
            index,
            command,
            visibility,
            reveal_policy,
            &runtime_tmpdir.context().tmp_dir,
            &gate_environment,
            &options.gates.gate_package_artifacts,
        )
    };
    let mut result = result;
    if let Ok(report) = &mut result {
        let full_evidence_ref = format!(
            "homeboy://agent-task/run/{run_id}/promotion/gates/{}",
            report.id
        );
        crate::agent_task_gate::ingest_gate_diagnostic_sidecars(
            worktree_path,
            &options.gates.gate_diagnostic_sidecars,
            report,
            &full_evidence_ref,
        );
    }
    let evidence = match &result {
        Ok(report) => serde_json::json!({
            "gate_id": report.id,
            "status": report.status,
            "exit_code": report.exit_code,
        }),
        Err(error) => serde_json::json!({ "error": error.message }),
    };
    let reason = match &result {
        Ok(report) if report.status == AgentTaskGateStatus::Succeeded => "verification_succeeded",
        Ok(_) => "verification_failed",
        Err(_) => "verification_execution_failed",
    };
    crate::controller_scratch::release_attempt(&allocation, reason, evidence)?;
    finish_promotion_gate_run_dir(
        &run_dir,
        matches!(&result, Ok(report) if report.status == AgentTaskGateStatus::Succeeded),
    );
    result
}

fn finish_promotion_gate_run_dir(run_dir: &homeboy_core::engine::run_dir::RunDir, success: bool) {
    run_dir.finish(success);
}

fn promotion_source(
    source_kind: &str,
    outcome: &AgentTaskOutcome,
    options: &AgentTaskPromotionRequest,
) -> AgentTaskPromotionSource {
    AgentTaskPromotionSource {
        kind: source_kind.to_string(),
        task_id: outcome.task_id.clone(),
        run_id: options.source_run_id.clone(),
        path: options
            .source_path
            .as_ref()
            .map(|path| path.display().to_string()),
    }
}

/// Resolve the target before applying a patch so a declared base can be
/// validated without mutating the working tree (#9400).
fn resolve_promotion_target_path(
    to_worktree: &str,
    materialized_workspace: Option<&Path>,
    trusted_unpushed_candidate_destination: Option<&TrustedUnpushedCandidateDestination>,
    _safety_baseline: Option<&Value>,
) -> Result<Option<PathBuf>> {
    #[cfg(test)]
    if let Some(path) = TEST_PROMOTION_OPERATIONS.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|provider| provider.workspace_path.clone())
    }) {
        return Ok(Some(path));
    }
    // Direct paths do not need provider resolution, but must participate in
    // the same pre-apply declared-base contract as provider-owned targets.
    if let Some(target) = materialized_workspace.or_else(|| {
        Path::new(to_worktree)
            .is_dir()
            .then(|| Path::new(to_worktree))
    }) {
        let path = std::fs::canonicalize(target).map_err(|error| {
            Error::internal_io(error.to_string(), Some(target.display().to_string()))
        })?;
        if homeboy_core::git::output_allow_empty(&path, &["rev-parse", "--is-inside-work-tree"])
            .as_deref()
            != Some("true")
        {
            return Err(Error::validation_invalid_argument(
                "to_worktree",
                "promotion target path is not a Git worktree",
                Some(to_worktree.to_string()),
                None,
            ));
        }
        return Ok(Some(path));
    }
    if let Some(trusted) = trusted_unpushed_candidate_destination {
        if trusted.path.is_dir() {
            let path = std::fs::canonicalize(&trusted.path).map_err(|error| {
                Error::internal_io(error.to_string(), Some(trusted.path.display().to_string()))
            })?;
            if homeboy_core::git::output_allow_empty(&path, &["rev-parse", "--is-inside-work-tree"])
                .as_deref()
                == Some("true")
            {
                return Ok(Some(path));
            }
        }
    }
    match homeboy_core::worktree_provider::resolve_native_worktree_mutation_target(to_worktree) {
        Ok(Some(target)) => Ok(target.path.is_dir().then_some(target.path)),
        Ok(None) => Ok(None),
        Err(error) => Err(error),
    }
}

/// A declared base is part of the pre-mutation promotion contract. Do not let
/// an opaque provider apply before Homeboy can authenticate that contract.
fn capture_declared_base_before_apply(
    to_worktree: &str,
    materialized_workspace: Option<&Path>,
    trusted_unpushed_candidate_destination: Option<&TrustedUnpushedCandidateDestination>,
    safety_baseline: Option<&Value>,
    base_ref: Option<&str>,
) -> Result<Option<AgentTaskPromotionVerifiedBase>> {
    if base_ref.is_none_or(|base| base.trim().is_empty()) {
        return Ok(None);
    }
    let target_path = resolve_promotion_target_path(
        to_worktree,
        materialized_workspace,
        trusted_unpushed_candidate_destination,
        safety_baseline,
    )?
    .ok_or_else(|| {
        Error::validation_invalid_argument(
            "base_ref",
            "declared base requires a resolvable target worktree before promotion apply",
            Some(to_worktree.to_string()),
            None,
        )
    })?;
    capture_gate_verified_base(&target_path, base_ref)
}

/// The base a promotion records as verified: the commit its gates actually
/// ran on, where the destination HEAD meets the declared base observed on
/// origin. A destination created before the base advanced, or a PR branch
/// carrying its own commits, sits on an older ancestor of the live tip; the
/// tip itself was never under the gates (#15017).
fn capture_gate_verified_base(
    worktree_path: &Path,
    base_ref: Option<&str>,
) -> Result<Option<AgentTaskPromotionVerifiedBase>> {
    let Some(mut observed) = capture_declared_base(worktree_path, base_ref)? else {
        return Ok(None);
    };
    observed.sha = run_git_trimmed(worktree_path, &["merge-base", &observed.sha, "HEAD"])?;
    Ok(Some(observed))
}

pub(crate) fn capture_declared_base(
    worktree_path: &Path,
    base_ref: Option<&str>,
) -> Result<Option<AgentTaskPromotionVerifiedBase>> {
    capture_declared_base_with_git_and_timeout(
        worktree_path,
        base_ref,
        "git",
        &transport_environment(worktree_path),
        declared_base_git_timeout(),
    )
}

fn declared_base_git_timeout() -> Duration {
    std::env::var(DECLARED_BASE_GIT_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_DECLARED_BASE_GIT_TIMEOUT)
}

fn capture_declared_base_with_git_and_timeout(
    worktree_path: &Path,
    base_ref: Option<&str>,
    git: &str,
    environment: &[(String, String)],
    timeout: Duration,
) -> Result<Option<AgentTaskPromotionVerifiedBase>> {
    let Some(base_ref) = base_ref.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let observed = run_declared_base_git(
        worktree_path,
        git,
        &[
            "ls-remote",
            "--heads",
            "origin",
            &format!("refs/heads/{base_ref}"),
        ],
        environment,
        base_ref,
        "resolve",
        timeout,
    )?;
    if !observed.status.success() {
        return Err(declared_base_git_failure(
            worktree_path,
            base_ref,
            "resolve",
            "ls-remote",
            &observed.stderr,
            environment,
            timeout,
        ));
    }
    let reference = format!("refs/heads/{base_ref}");
    let sha = String::from_utf8_lossy(&observed.stdout)
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find_map(|(sha, name)| (name == reference && !sha.is_empty()).then_some(sha))
        .ok_or_else(|| {
            let mut error = Error::validation_invalid_argument(
                "base_ref",
                format!(
                    "declared base `{base_ref}` was not found on origin before promotion gates"
                ),
                None,
                None,
            );
            error.details["reason"] = serde_json::json!("origin_branch_missing");
            error
        })?
        .to_string();
    fetch_declared_base_sha(worktree_path, base_ref, &sha, git, environment, timeout)?;
    let output = run_declared_base_git(
        worktree_path,
        git,
        &["rev-parse", "--verify", &format!("{sha}^{{commit}}")],
        environment,
        base_ref,
        "verify",
        timeout,
    )?;
    if !output.status.success() {
        return Err(Error::validation_invalid_argument(
            "base_ref",
            format!("could not resolve declared base `{base_ref}` before promotion gates"),
            None,
            None,
        ));
    }
    Ok(Some(AgentTaskPromotionVerifiedBase {
        base: base_ref.to_string(),
        sha: String::from_utf8_lossy(&output.stdout).trim().to_string(),
    }))
}

/// Materialize the pinned base and return the upstream tip used to verify it.
pub(crate) fn materialize_declared_base_sha(
    worktree_path: &Path,
    base_ref: &str,
    sha: &str,
) -> Result<String> {
    fetch_declared_base_sha(
        worktree_path,
        base_ref,
        sha,
        "git",
        &transport_environment(worktree_path),
        declared_base_git_timeout(),
    )
}

fn fetch_declared_base_sha(
    worktree_path: &Path,
    base_ref: &str,
    sha: &str,
    git: &str,
    environment: &[(String, String)],
    timeout: Duration,
) -> Result<String> {
    // Never let a destination/diff boundary masquerade as origin's base tip.
    // Validate before any fetch can mutate the shared remote-tracking ref.
    let observed = run_declared_base_git(
        worktree_path,
        git,
        &[
            "ls-remote",
            "--heads",
            "origin",
            &format!("refs/heads/{base_ref}"),
        ],
        environment,
        base_ref,
        "resolve",
        timeout,
    )?;
    if !observed.status.success() {
        return Err(declared_base_git_failure(
            worktree_path,
            base_ref,
            "resolve",
            "ls-remote",
            &observed.stderr,
            environment,
            timeout,
        ));
    }
    let remote_ref = format!("refs/heads/{base_ref}");
    let advertised = String::from_utf8_lossy(&observed.stdout);
    let advertised_sha = advertised
        .lines()
        .find_map(|line| {
            let (value, reference) = line.split_once('\t')?;
            (reference == remote_ref).then_some(value)
        })
        .unwrap_or("<not advertised>");
    if advertised_sha != sha {
        // Preserve the immutable prepared boundary when origin fast-forwards.
        // Delivery owns rebasing and re-verifying the candidate; never write
        // the old SHA into the remote-tracking ref here.
        if advertised_sha != "<not advertised>" {
            let fetched = run_declared_base_git(
                worktree_path,
                git,
                &[
                    "fetch",
                    "--progress",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "origin",
                    advertised_sha,
                ],
                environment,
                base_ref,
                "fetch",
                timeout,
            )?;
            if !fetched.status.success()
                && is_git_transport_failure(&String::from_utf8_lossy(&fetched.stderr))
            {
                return Err(declared_base_git_failure(
                    worktree_path,
                    base_ref,
                    "fetch",
                    "fetch",
                    &fetched.stderr,
                    environment,
                    timeout,
                ));
            }
            if fetched.status.success() {
                let ancestor = run_declared_base_git(
                    worktree_path,
                    git,
                    &["merge-base", "--is-ancestor", sha, advertised_sha],
                    environment,
                    base_ref,
                    "verify",
                    timeout,
                )?;
                if ancestor.status.success() {
                    return Ok(advertised_sha.to_string());
                }
            }
        }
        return Err(Error::validation_invalid_argument(
            "base_ref",
            format!("refusing to write declared base `{base_ref}` SHA {sha}: origin advertises {advertised_sha} for {remote_ref}; recorded base is not an ancestor of the advertised tip; start a fresh Cook"),
            None,
            None,
        ));
    }
    // Materializing a verified remote tip must also advance its tracking ref.
    // Otherwise a later Cook transport retry can pin an older tracking commit
    // and mistake this already-converged base for unique destination work.
    //
    // Sibling Cooks finishing together all fetch the same verified tip. The
    // authority wait has its own budget, sized for a sibling's full fetch with
    // its in-place retries, so queueing never shrinks this fetch's deadline.
    // Whoever holds the authority first fetches; each waiter then finds the
    // tracking ref already at the verified tip and reuses that result.
    let tracking_ref = format!("refs/remotes/origin/{base_ref}");
    let refspec = format!("+{sha}:{tracking_ref}");
    let fetch = homeboy_core::git::with_remote_tracking_authority_until(
        worktree_path,
        "fetch declared promotion base",
        Instant::now() + declared_base_authority_wait(timeout),
        |_| {
            if tracking_ref_at(worktree_path, git, environment, &tracking_ref, sha) {
                return Ok(None);
            }
            run_declared_base_git(
                worktree_path,
                git,
                &[
                    "fetch",
                    "--progress",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "origin",
                    &refspec,
                ],
                environment,
                base_ref,
                "fetch",
                timeout,
            )
            .map(Some)
        },
    )?;
    let Some(fetch) = fetch else {
        return Ok(sha.to_string());
    };
    if !fetch.status.success() {
        return Err(declared_base_git_failure(
            worktree_path,
            base_ref,
            "fetch",
            "fetch",
            &fetch.stderr,
            environment,
            timeout,
        ));
    }
    Ok(sha.to_string())
}

/// How long a base fetch waits for remote-tracking authority held by a live
/// sibling: one sibling fetch including its in-place transport retries
/// (`run_declared_base_git` retries within three stall deadlines, and a
/// progressing attempt runs up to the overall ceiling).
fn declared_base_authority_wait(timeout: Duration) -> Duration {
    declared_base_git_ceiling(timeout) + declared_base_retry_window(timeout)
}

/// The wall-clock ceiling for one preflight Git command; never shorter than
/// its stall deadline.
fn declared_base_git_ceiling(stall_timeout: Duration) -> Duration {
    DECLARED_BASE_GIT_CEILING.max(stall_timeout)
}

/// Whether the remote-tracking ref already names the verified commit and that
/// commit is present locally, so a fetch would change nothing.
fn tracking_ref_at(
    worktree_path: &Path,
    git: &str,
    environment: &[(String, String)],
    tracking_ref: &str,
    sha: &str,
) -> bool {
    Command::new(git)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{tracking_ref}^{{commit}}"),
        ])
        .current_dir(worktree_path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .envs(environment.iter().map(|(key, value)| (key, value)))
        .output()
        .is_ok_and(|output| {
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == sha
        })
}

fn transport_environment(worktree_path: &Path) -> Vec<(String, String)> {
    let mut env = homeboy_core::git::remote_origin_url(worktree_path)
        .as_deref()
        .and_then(git_remote_host)
        .map(|host| {
            homeboy_core::git::github_cli_env(
                &host,
                &homeboy_core::component::GithubConfig::default(),
            )
        })
        .unwrap_or_default();
    for key in PROXY_ENV_KEYS {
        if env
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(key))
        {
            continue;
        }
        if let Ok(value) = std::env::var(key).map(|value| value.trim().to_string()) {
            if !value.is_empty() {
                env.push(((*key).to_string(), value));
            }
        }
    }
    env
}

fn git_remote_host(remote: &str) -> Option<String> {
    let remote = remote.trim();
    let authority = remote
        .strip_prefix("https://")
        .or_else(|| remote.strip_prefix("http://"))
        .or_else(|| remote.strip_prefix("ssh://"))
        .or_else(|| remote.split_once('@').map(|(_, value)| value))?;
    let host = authority
        .split('@')
        .next_back()?
        .split('/')
        .next()?
        .split(':')
        .next()?
        .trim();
    (!host.is_empty()).then(|| host.to_string())
}

fn origin_remote_diagnostic(worktree_path: &Path) -> Option<String> {
    homeboy_core::git::remote_origin_url(worktree_path)
        .map(|url| redact_declared_base_git_diagnostic(&url))
        .filter(|url| !url.is_empty())
}

fn proxy_env_keys(environment: &[(String, String)]) -> Vec<String> {
    environment
        .iter()
        .filter(|(key, value)| {
            !value.is_empty()
                && PROXY_ENV_KEYS
                    .iter()
                    .any(|proxy| key.eq_ignore_ascii_case(proxy))
        })
        .map(|(key, _)| key.clone())
        .collect()
}

fn phase_gerund(phase: &str) -> &'static str {
    match phase {
        "fetch" => "fetching",
        "verify" => "verifying",
        _ => "resolving",
    }
}

/// How long transient transport failures of one preflight Git command are
/// retried in place: three stall deadlines.
fn declared_base_retry_window(timeout: Duration) -> Duration {
    #[cfg(test)]
    if let Some(window) = std::env::var(TEST_DECLARED_BASE_RETRY_WINDOW_MS_ENV)
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return Duration::from_millis(window);
    }
    timeout * 3
}

/// `timeout` is a no-progress deadline: an attempt fails once Git stays silent
/// that long (fetches run with `--progress`), and otherwise runs up to the
/// overall ceiling. A transient transport failure (stall, ceiling, spawn,
/// supervision, resolver) is retried in place for up to three stall deadlines, so a DNS or network
/// blip does not end the Cook's terminal continuation and wait for an operator.
fn run_declared_base_git(
    worktree_path: &Path,
    git: &str,
    args: &[&str],
    environment: &[(String, String)],
    base_ref: &str,
    phase: &str,
    timeout: Duration,
) -> Result<Output> {
    // A completed command whose stderr shows an unreachable remote is retried
    // too. Rejected credentials or agent refusals are not healed by waiting,
    // so they reach the caller's classification at once.
    let mut transport_failure = None;
    let window = declared_base_retry_window(timeout);
    homeboy_core::worktree::convergence::retry_fetch_within(window, || {
        let output = run_declared_base_git_once(
            worktree_path,
            git,
            args,
            environment,
            base_ref,
            phase,
            timeout,
        )?;
        if !output.status.success()
            && homeboy_core::git::classify_git_push_failure(&String::from_utf8_lossy(
                &output.stderr,
            )) == GitPushTransportClass::TransportUnreachable
        {
            transport_failure = Some(output);
            return Err(Error::new(
                homeboy_core::ErrorCode::GitTransientTransport,
                "transient Git transport failure",
                json!({}),
            )
            .with_retryable(true));
        }
        transport_failure = None;
        Ok(output)
    })
    .or_else(|error| transport_failure.take().ok_or(error))
}

fn run_declared_base_git_once(
    worktree_path: &Path,
    git: &str,
    args: &[&str],
    environment: &[(String, String)],
    base_ref: &str,
    phase: &str,
    timeout: Duration,
) -> Result<Output> {
    homeboy_engine_primitives::phase_timing::PhaseTimer::current()
        .time_with_outcome::<_, homeboy_core::Error>(
            &format!("resolve.git_base.{phase}"),
            || {
                let subphase = args.first().copied().unwrap_or(phase);
                let mut command = Command::new(git);
                command
                    .args(args)
                    .current_dir(worktree_path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .envs(environment.iter().map(|(key, value)| (key, value)));
                homeboy_core::engine::command::isolate_process_tree(&mut command);
                let mut child = command.spawn().map_err(|error| {
                    declared_base_transport_error(
                        worktree_path,
                        base_ref,
                        phase,
                        subphase,
                        format!("could not start Git base preflight: {error}"),
                        environment,
                        timeout,
                        None,
                    )
                })?;
                let ceiling = declared_base_git_ceiling(timeout);
                let supervised =
                    homeboy_core::engine::command::wait_with_bounded_output_supervised_with_progress(
                        &mut child,
                        homeboy_core::engine::command::DEFAULT_CAPTURE_LIMIT_BYTES,
                        ceiling,
                        Some(timeout),
                        DECLARED_BASE_GIT_HEARTBEAT,
                        || false,
                        |_| Ok(()),
                    )
                    .map_err(|error| {
                        declared_base_transport_error(
                            worktree_path,
                            base_ref,
                            phase,
                            subphase,
                            format!("could not supervise Git base preflight: {error}"),
                            environment,
                            timeout,
                            None,
                        )
                    })?;
                if supervised.termination
                    != homeboy_core::engine::command::SupervisedCommandTermination::Completed
                {
                    let stderr = redact_declared_base_git_diagnostic(&String::from_utf8_lossy(
                        &supervised.output.stderr,
                    ));
                    let mut problem = if supervised.termination
                        == homeboy_core::engine::command::SupervisedCommandTermination::NoProgress
                    {
                        format!(
                            "Git base preflight `{subphase}` made no progress within its stall deadline (budget {}ms)",
                            timeout.as_millis()
                        )
                    } else {
                        format!(
                            "Git base preflight `{subphase}` exceeded its overall ceiling of {}ms (stall budget {}ms)",
                            ceiling.as_millis(),
                            timeout.as_millis()
                        )
                    };
                    if !stderr.is_empty() {
                        problem = format!("{problem}: {stderr}");
                    }
                    return Err(declared_base_transport_error(
                        worktree_path,
                        base_ref,
                        phase,
                        subphase,
                        problem,
                        environment,
                        timeout,
                        Some(stderr.as_str()).filter(|value| !value.is_empty()),
                    ));
                }
                Ok(supervised.output.into_output())
            },
            |output| !output.status.success(),
        )
}

fn declared_base_git_failure(
    worktree_path: &Path,
    base_ref: &str,
    phase: &str,
    subphase: &str,
    stderr: &[u8],
    environment: &[(String, String)],
    timeout: Duration,
) -> Error {
    let stderr = redact_declared_base_git_diagnostic(&String::from_utf8_lossy(stderr));
    if is_git_transport_failure(&stderr) {
        let mut error = declared_base_transport_error(
            worktree_path,
            base_ref,
            phase,
            subphase,
            format!("Git base preflight `{subphase}` failed: {stderr}"),
            environment,
            timeout,
            Some(stderr.as_str()).filter(|value| !value.is_empty()),
        );
        if homeboy_core::git::classify_git_push_failure(&stderr)
            != GitPushTransportClass::TransportUnreachable
        {
            error.code = homeboy_core::ErrorCode::GitCommandFailed;
            error.retryable = Some(false);
            error.message =
                format!("Git base preflight `{subphase}` failed for `{base_ref}`: {stderr}");
            error.details["git_base_preflight"]["retry_disposition"] =
                json!("non_retryable_transport_failure");
            error.hints.clear();
        }
        return error;
    }
    Error::validation_invalid_argument(
        "base_ref",
        format!("could not capture declared base `{base_ref}` before promotion gates: {stderr}"),
        None,
        None,
    )
}

fn redact_declared_base_git_diagnostic(value: &str) -> String {
    let policy = homeboy_core::redaction::RedactionPolicy::default();
    policy.redact_embedded_urls(value).trim().to_string()
}

fn declared_base_transport_error(
    worktree_path: &Path,
    base_ref: &str,
    phase: &str,
    subphase: &str,
    problem: String,
    environment: &[(String, String)],
    timeout: Duration,
    stderr: Option<&str>,
) -> Error {
    let names = environment.iter().map(|(key, _)| key).collect::<Vec<_>>();
    let proxy_keys = proxy_env_keys(environment);
    let proxy_present = !proxy_keys.is_empty();
    let gerund = phase_gerund(phase);
    let mut error = Error::new(
        homeboy_core::ErrorCode::GitTransientTransport,
        format!(
            "transient Git transport failure while {gerund} declared base `{base_ref}`: {problem}"
        ),
        json!({}),
    )
    .with_retryable(true);
    error.details["field"] = Value::String("base_ref".to_string());
    let git_stderr = stderr.unwrap_or("").to_string();
    let mut preflight = json!({
        "schema": "homeboy/git-base-preflight/v1",
        "base_ref": base_ref,
        "phase": phase,
        "subphase": subphase,
        "timeout_ms": timeout.as_millis() as u64,
        "retry_disposition": "retryable_transport_failure",
        "required_environment": names,
        "proxy_detected": proxy_present,
        "proxy_forwarded": proxy_present,
        "git_stderr": git_stderr,
    });
    if let Some(remote) = origin_remote_diagnostic(worktree_path) {
        preflight["remote"] = Value::String(remote);
    }
    error.details["git_base_preflight"] = preflight;
    error.hints.push(homeboy_error::Hint {
        message: if proxy_present {
            "Retry Cook after restoring the controller's network/proxy environment; provider execution has not started.".to_string()
        } else {
            "Retry Cook after restoring the controller's network/proxy environment (HTTPS_PROXY/HTTP_PROXY/ALL_PROXY or github_hosts.<host>.proxy); provider execution has not started.".to_string()
        },
    });
    error
}

/// Classify a base-preflight failure as transport rather than a bad ref.
///
/// Delegates to the shared core classifier (`classify_git_push_failure`) so
/// promotion's base preflight and finalization's publication push report one
/// consistent transport taxonomy: every typed outcome except `Other` is
/// transport evidence. Every needle names diagnostic evidence emitted by Git,
/// SSH, or the TLS stack; a remote host that merely contains the word
/// `proxy` is not evidence.
fn is_git_transport_failure(stderr: &str) -> bool {
    homeboy_core::git::classify_git_push_failure(stderr) != GitPushTransportClass::Other
}

fn status_for_report(
    dry_run: bool,
    gates: &[crate::agent_task_gate::AgentTaskGateReport],
) -> AgentTaskPromotionStatus {
    // A gate whose environment failed before reaching a verdict (a missing
    // tool, failed setup) is unavailable verification, not a candidate
    // rejection (#20167). Cook test deltas are settled before this projection.
    let has_gate_failure = gates.iter().any(|gate| gate.rejected_candidate());
    let has_gate_deferral = gates.iter().any(|gate| {
        gate.environment_unavailable()
            || matches!(
                gate.status,
                AgentTaskGateStatus::Deferred | AgentTaskGateStatus::Unavailable
            )
    });
    if dry_run {
        AgentTaskPromotionStatus::DryRun
    } else if has_gate_failure {
        // A failure is decisive evidence even alongside a deferral elsewhere:
        // the candidate is rejected regardless of what else could not run.
        AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
    } else if has_gate_deferral {
        AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
    } else {
        AgentTaskPromotionStatus::Applied
    }
}

fn promotion_notification(
    status: AgentTaskPromotionStatus,
    target: &AgentTaskPromotionTarget,
) -> AgentTaskPromotionNotification {
    let target_path = target.path.as_deref().unwrap_or(target.worktree.as_str());
    match status {
        AgentTaskPromotionStatus::VerificationPending => AgentTaskPromotionNotification {
            status: "blocked".to_string(),
            message: "patch promoted; deterministic verification is pending".to_string(),
            resumable_blocker: Some("rerun promotion to resume verification without reapplying the patch".to_string()),
            next_command: None,
        },
        AgentTaskPromotionStatus::Applied => AgentTaskPromotionNotification {
            status: "completed".to_string(),
            message: format!(
                "patch promoted into {}; finalize from {} using the verified_base_sha recorded in this promotion report",
                target.worktree, target_path
            ),
            resumable_blocker: None,
            next_command: None,
        },
        AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed) => AgentTaskPromotionNotification {
            status: "blocked".to_string(),
            message: "patch promoted, but deterministic gates failed".to_string(),
            resumable_blocker: Some(
                "run `homeboy agent-task recover <cook-id>` to continue the Cook with the gate feedback".to_string(),
            ),
            next_command: None,
        },
        AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable) => AgentTaskPromotionNotification {
            status: "blocked".to_string(),
            message: "patch promoted, but at least one deterministic gate did not execute (deferred, runner unavailable or Lab transport failure; see each gate result for its cause); the candidate is unverified, not rejected".to_string(),
            resumable_blocker: Some(
                "re-run verification once the required environment (e.g. a ready Lab runner) is available, or re-verify with `homeboy agent-task recover <cook-id>`; the existing candidate does not need to be regenerated".to_string(),
            ),
            next_command: None,
        },
        AgentTaskPromotionStatus::VerifiedNoChanges => AgentTaskPromotionNotification {
            status: "completed".to_string(),
            message: "provider produced no patch; the pinned candidate workspace passed deterministic verification".to_string(),
            resumable_blocker: None,
            next_command: None,
        },
        AgentTaskPromotionStatus::Gate(GateVerdict::NoChangesGateFailed) => AgentTaskPromotionNotification {
            status: "blocked".to_string(),
            message: "provider produced no patch, but deterministic verification failed in the pinned candidate workspace".to_string(),
            resumable_blocker: Some("repair the candidate and rerun Cook so the declared verification gates pass".to_string()),
            next_command: None,
        },
        AgentTaskPromotionStatus::DryRun => AgentTaskPromotionNotification {
            status: "blocked".to_string(),
            message: "dry run validated a patch artifact but did not apply it".to_string(),
            resumable_blocker: Some("run `homeboy agent-task recover <cook-id>` to apply the patch".to_string()),
            next_command: Some("homeboy agent-task recover <cook-id>".to_string()),
        },
        AgentTaskPromotionStatus::Gate(GateVerdict::NoChanges) => AgentTaskPromotionNotification {
            status: "completed".to_string(),
            message: "provider completed successfully but produced an empty patch; nothing was promoted".to_string(),
            resumable_blocker: None,
            next_command: None,
        },
    }
}

fn attach_setup_retry_command(
    notification: &mut AgentTaskPromotionNotification,
    status: AgentTaskPromotionStatus,
    run_id: Option<&str>,
) {
    if status == AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable) {
        if let Some(run_id) = run_id {
            notification.next_command = Some(format!("homeboy agent-task recover {run_id}"));
        }
    }
}

pub(super) fn promotion_notification_with_gate_summary(
    status: AgentTaskPromotionStatus,
    target: &AgentTaskPromotionTarget,
    gates: &[crate::agent_task_gate::AgentTaskGateReport],
) -> AgentTaskPromotionNotification {
    let mut notification = promotion_notification(status, target);
    if !gates.is_empty() {
        let gate_ids = |statuses: &[AgentTaskGateStatus]| {
            gates
                .iter()
                .filter(|gate| statuses.contains(&gate.status))
                .map(|gate| gate.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let passed = gate_ids(&[AgentTaskGateStatus::Succeeded]);
        let failed = gate_ids(&[AgentTaskGateStatus::Failed]);
        let skipped = gate_ids(&[AgentTaskGateStatus::Skipped]);
        let deferred = gate_ids(&[AgentTaskGateStatus::Deferred]);
        let unavailable = gate_ids(&[AgentTaskGateStatus::Unavailable]);
        notification.message.push_str(&format!(
            "; deterministic gates: passed=[{passed}], failed=[{failed}], skipped=[{skipped}], deferred=[{deferred}], unavailable=[{unavailable}]"
        ));
        if status == AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
            && !unavailable.is_empty()
        {
            if let Some(gate) = gates
                .iter()
                .find(|gate| gate.status == AgentTaskGateStatus::Unavailable)
            {
                notification
                    .message
                    .push_str(&format!("; infrastructure fault: {}", gate.stderr));
            }
        }
    }
    notification
}

#[expect(
    clippy::too_many_arguments,
    reason = "report construction keeps durable promotion evidence explicit"
)]
fn post_apply_report(
    options: &AgentTaskPromotionRequest,
    source_kind: &str,
    outcome: &AgentTaskOutcome,
    changed_files: Vec<String>,
    command_evidence: Vec<AgentTaskPromotionCommandReport>,
    target: AgentTaskPromotionTarget,
    worktree_path: &Path,
    source_schema: &str,
    artifact_metadata: Value,
    verified_base: Option<AgentTaskPromotionVerifiedBase>,
) -> Result<AgentTaskPromotionReport> {
    let status = AgentTaskPromotionStatus::VerificationPending;
    let operator_notification = promotion_notification(status, &target);
    let candidate =
        crate::agent_task_promotion::candidate_fingerprint(&worktree_path.display().to_string())
            .ok();
    let gate_feedback_baseline = match candidate.as_ref() {
        Some(crate::agent_task_promotion::AgentTaskPromotionCandidate::Git { .. }) => {
            Some(super::GateFeedbackBaseline {
                current_diff: candidate_current_diff(
                    worktree_path,
                    outcome.candidate.as_ref(),
                    options.base_ref.as_deref(),
                )?,
            })
        }
        _ => None,
    };
    // Managed targets pass their pre-apply snapshot. Unmanaged targets may not
    // expose a path until apply, so retain the established best-effort read.
    let verified_base = verified_base.or_else(|| {
        capture_gate_verified_base(worktree_path, options.base_ref.as_deref())
            .ok()
            .flatten()
    });
    Ok(AgentTaskPromotionReport {
        candidate_ref: None,
        schema: AGENT_TASK_PROMOTION_REPORT_SCHEMA.to_string(),
        status,
        source: promotion_source(source_kind, outcome, options),
        to_worktree: options.to_worktree.clone(),
        target: target.clone(),
        candidate: outcome.candidate.clone(),
        changed_files,
        command_evidence,
        deterministic_gates: Vec::new(),
        gate_results: Vec::new(),
        verified_base: verified_base.clone(),
        repository_integrity_evidence: options.repository_integrity_evidence.clone(),
        gate_feedback_baseline,
        provenance: json!({
            "source_schema": source_schema,
            "destination_head_alignment": artifact_metadata.get("destination_head_alignment"),
            "artifact_metadata": artifact_metadata,
            "worktree_path": worktree_path,
            "dependencies_materialized": false,
            "post_apply": true,
            "candidate_commit": outcome.candidate,
            "candidate": candidate,
            "destination_baseline": candidate,
            "resume_contract": {
                "inputs": {
                    "base_ref": options.base_ref,
                    "task_base_sha": options.task_base_sha,
                    "candidate_ref": options.candidate_ref,
                },
                "gates": options.gates,
            },
        }),
        operator_notification,
    })
}

/// Capture the complete candidate delta without changing the destination index.
/// A candidate that merged the moved target is diffed from the target it merged,
/// as its gates are, so the target's commits are not its change (#20678).
fn candidate_current_diff(
    worktree_path: &Path,
    candidate: Option<&crate::agent_task::AgentTaskCandidate>,
    target_branch: Option<&str>,
) -> Result<String> {
    let merged_target = candidate
        .map(|candidate| {
            crate::agent_task_service::rebased_gate_base(
                worktree_path,
                &candidate.base_sha,
                &candidate.candidate_sha,
                target_branch,
            )
        })
        .filter(|base| candidate.is_some_and(|candidate| *base != candidate.base_sha));
    let diff_base = merged_target.as_deref().unwrap_or("HEAD");
    let index = homeboy_core::git::private_index(worktree_path)?;
    let index_path = index.path().display().to_string();
    for arguments in [vec!["read-tree", "HEAD"], vec!["add", "--all"]] {
        let output = homeboy_core::git::run_git_output_with_env(
            worktree_path,
            &arguments,
            "inspect promotion worktree",
            &[("GIT_INDEX_FILE".into(), index_path.clone())],
        )
        .map_err(|error| Error::git_command_failed(error.to_string()))?;
        if !output.status.success() {
            return Err(Error::git_command_failed(
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }
    }
    let output = homeboy_core::git::run_git_output_with_env(
        worktree_path,
        &["diff", "--cached", "--binary", "--full-index", diff_base],
        "inspect promotion worktree",
        &[("GIT_INDEX_FILE".into(), index_path.clone())],
    )
    .map_err(|error| Error::git_command_failed(error.to_string()))?;
    if !output.status.success() {
        return Err(Error::git_command_failed(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn select_outcome(source: Value, task_id: Option<&str>) -> Result<(String, AgentTaskOutcome)> {
    if source.get("schema").and_then(Value::as_str) == Some(AGENT_TASK_OUTCOME_SCHEMA) {
        let outcome: AgentTaskOutcome = serde_json::from_value(source).map_err(|error| {
            Error::validation_invalid_json(error, Some("agent-task outcome".to_string()), None)
        })?;
        if let Some(expected) = task_id {
            if outcome.task_id != expected {
                return Err(Error::validation_invalid_argument(
                    "task_id",
                    format!(
                        "source outcome task_id is {}, not {expected}",
                        outcome.task_id
                    ),
                    None,
                    None,
                ));
            }
        }
        return Ok(("outcome".to_string(), outcome));
    }

    if source.get("schema").and_then(Value::as_str) == Some(AGENT_TASK_AGGREGATE_SCHEMA) {
        let aggregate: AgentTaskAggregate = serde_json::from_value(source).map_err(|error| {
            Error::validation_invalid_json(error, Some("agent-task aggregate".to_string()), None)
        })?;
        let candidates: Vec<AgentTaskOutcome> = aggregate
            .outcomes
            .into_iter()
            .filter(|outcome| task_id.is_none_or(|expected| outcome.task_id == expected))
            .collect();
        return match candidates.len() {
            1 => Ok((
                "aggregate".to_string(),
                candidates.into_iter().next().unwrap(),
            )),
            0 => Err(Error::validation_invalid_argument(
                "task_id",
                "aggregate did not contain a matching outcome",
                None,
                None,
            )),
            _ => Err(Error::validation_invalid_argument(
                "task_id",
                "aggregate contains multiple outcomes; pass --task-id to select one",
                None,
                None,
            )),
        };
    }

    Err(Error::validation_invalid_argument(
        "source",
        "promotion source must be an agent-task outcome or aggregate JSON object",
        None,
        None,
    ))
}

fn validate_workspace_handle(handle: &str) -> Result<()> {
    if handle.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "to_worktree",
            "target workspace handle must not be empty",
            None,
            None,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod gate_setup_message_tests {
    use super::*;

    /// A gate that exited because its environment could not run the tool is
    /// unavailable verification; only a candidate verdict rejects (#20167).
    #[test]
    fn environment_failures_roll_up_as_unavailable_not_failed() {
        use crate::agent_task_gate::{
            AgentTaskGateEnvironment, AgentTaskGateFailureEvidence, AgentTaskGateReport,
            AgentTaskGateRevealPolicy, AgentTaskGateVisibility,
        };
        let gate = |command: &str, exit_code: i32, stderr: &str| {
            let evidence =
                crate::agent_task_gate::gate_failure_evidence(command, exit_code, "", stderr, None);
            AgentTaskGateReport::new(
                "gate-1",
                vec!["sh".to_string(), "-c".to_string(), command.to_string()],
                exit_code,
                "",
                stderr,
                Some::<AgentTaskGateFailureEvidence>(evidence),
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
                AgentTaskGateEnvironment::default(),
            )
        };
        let missing_tool = gate("composer lint", 127, "sh: 1: phpcs: not found");
        let failing_test = gate("composer test", 1, "FAILURES! Tests: 3, Failures: 1.");
        assert_eq!(
            status_for_report(false, std::slice::from_ref(&missing_tool)),
            AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
        );
        assert_eq!(
            status_for_report(false, &[missing_tool, failing_test]),
            AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
        );
    }
    use homeboy_core::deps::{
        DependencyHydrationOutcome, DependencyHydrationStatus, DependencyHydrationTermination,
    };

    fn outcome(
        termination: DependencyHydrationTermination,
        exit_code: Option<i32>,
        stderr: &str,
    ) -> DependencyHydrationOutcome {
        DependencyHydrationOutcome {
            schema: "homeboy/dependency-hydration-outcome/v1".to_string(),
            workspace: "destination_gate_workspace".to_string(),
            package_root: ".".to_string(),
            provider_id: "pnpm".to_string(),
            command: vec![
                "pnpm".to_string(),
                "install".to_string(),
                "--frozen-lockfile".to_string(),
            ],
            cwd: String::new(),
            reason: "lockfile present".to_string(),
            download_cache: Default::default(),
            download_auth: Default::default(),
            install_attempts: 1,
            output_cache: None,
            termination,
            status: DependencyHydrationStatus::Failed,
            exit_code,
            stdout: String::new(),
            stderr: stderr.to_string(),
            missing_outputs: Vec::new(),
        }
    }

    /// #15338: a missing package manager must read as a missing tool, not as
    /// an unknown Homeboy component named after the provider.
    #[test]
    fn missing_package_manager_names_the_tool_to_install() {
        let error = gate_setup_outcome_failure(
            "destination_gate_setup",
            &outcome(
                DependencyHydrationTermination::SpawnFailed,
                None,
                "No such file or directory (os error 2)",
            ),
        );
        assert!(error
            .message
            .starts_with("Dependency step 'promotion.gate_setup' failed for component 'pnpm': "));
        assert!(error
            .message
            .contains("`pnpm install --frozen-lockfile` could not be started"));
        assert!(error.message.contains("install `pnpm`"));
        assert!(error.message.contains("stderr: No such file or directory"));
        // Structured details are unchanged.
        assert_eq!(error.details["component_id"], "pnpm");
    }

    /// A long install's cause sits between kilobytes of progress and a closing
    /// summary line. The diagnostic keeps the error lines with what follows
    /// them and the closing lines, never just the first bytes.
    #[test]
    fn failed_long_install_diagnostic_keeps_the_mid_log_cause_and_the_tail() {
        let mut failed = outcome(DependencyHydrationTermination::ExitFailure, Some(1), "");
        failed.stdout = format!(
            "{}pkg STDERR Error:\npkg STDERR ║ An active lockfile is found at: /cache/__dirlock ║\n{}Failed with errors in 11m 46s\n",
            "resolving packages, fetching, linking\n".repeat(500),
            "pkg STDOUT downloading browser 50%\n".repeat(100),
        );
        let error = gate_setup_outcome_failure("destination_gate_setup", &failed);
        let retained = error.details["cause"]["outcome"]["stdout"]
            .as_str()
            .expect("retained stdout excerpt");
        assert!(
            retained.contains("An active lockfile is found at: /cache/__dirlock"),
            "{retained}"
        );
        assert!(
            retained.ends_with("Failed with errors in 11m 46s"),
            "{retained}"
        );
        assert!(!retained.starts_with("resolving packages"), "{retained}");
        assert!(error.details.to_string().len() <= 20 * 1024);
    }

    #[test]
    fn stalled_dependency_diagnostic_includes_command_cwd_and_last_output() {
        let mut stalled = outcome(DependencyHydrationTermination::NoProgress, None, "");
        stalled.cwd = "/workspace/packages/api".to_string();
        stalled.stdout = "installing packages\nwaiting for input".to_string();
        let error = gate_setup_outcome_failure("destination_gate_setup", &stalled);
        assert!(error.message.contains("`pnpm install --frozen-lockfile`"));
        assert!(error.message.contains("cwd: /workspace/packages/api"));
        assert!(error
            .message
            .contains("last output: stdout: waiting for input"));
    }

    #[test]
    fn resume_to_another_worktree_names_where_the_candidate_is_applied() {
        let options = AgentTaskPromotionRequest {
            source: String::new(),
            source_run_id: None,
            source_path: None,
            source_worktree_path: None,
            to_worktree: "repo@scratch".to_string(),
            base_ref: None,
            task_base_sha: None,
            candidate_ref: None,
            task_id: None,
            artifact_id: None,
            dry_run: false,
            gates: Default::default(),
            provider_invocation: None,
            repository_integrity_evidence: None,
        };
        let previous = serde_json::json!({
            "status": "gate_environment_unavailable",
            "to_worktree": "repo@fix-issue",
            "target": { "worktree": "repo@fix-issue", "path": "/work/repo@fix-issue" },
        });
        let error = validate_resume_provenance(&options, Path::new("/tmp/scratch"), &previous)
            .expect_err("a different target is refused");
        assert!(
            error
                .message
                .contains("`repo@fix-issue` (/work/repo@fix-issue)"),
            "{}",
            error.message
        );
        assert_eq!(
            error.details["recorded_target"]["worktree"],
            "repo@fix-issue"
        );
    }

    #[test]
    fn failed_install_reports_exit_status_and_first_stderr_line() {
        let error = gate_setup_outcome_failure(
            "destination_gate_setup",
            &outcome(
                DependencyHydrationTermination::ExitFailure,
                Some(1),
                "\n ERR_PNPM_OUTDATED_LOCKFILE  Cannot install with frozen-lockfile\nmore detail",
            ),
        );
        assert!(error.message.contains("exited with status 1"));
        let noisy = gate_setup_outcome_failure(
            "destination_gate_setup",
            &outcome(
                DependencyHydrationTermination::ExitFailure,
                Some(1),
                "(node:1) [DEP0169] DeprecationWarning: `url.parse()` behavior is not standardized\n(Use `node --trace-deprecation ...` to show where the warning was created)\nScope: all 5 workspace projects\n ERR_PNPM_LOCKFILE_CONFIG_MISMATCH  Cannot proceed with the frozen installation.\n\nUpdate your lockfile",
            ),
        );
        assert!(
            noisy
                .message
                .ends_with("stderr: ERR_PNPM_LOCKFILE_CONFIG_MISMATCH  Cannot proceed with the frozen installation."),
            "{}",
            noisy.message
        );
        assert!(error
            .message
            .ends_with("stderr: ERR_PNPM_OUTDATED_LOCKFILE  Cannot install with frozen-lockfile"));
    }
}

#[cfg(test)]
mod gate_setup_failure_retry_tests {
    use super::*;

    /// A non-retryable validation cause asks for a configuration fix; an
    /// environmental cause keeps the dependency hydration retry.
    #[test]
    fn gate_setup_failure_retry_action_follows_the_cause() {
        let mut configuration = Error::validation_invalid_argument(
            "secret_env",
            "missing runner secret env ref for WP_CODEBOX_DB_HOST",
            None,
            None,
        );
        configuration.retryable = Some(false);
        let environmental = Error::new(
            homeboy_core::ErrorCode::RunnerLabTransportFailure,
            "ssh: connection reset",
            serde_json::json!({}),
        );

        for (cause, retryable, retry_action, message) in [
            (
                configuration,
                Some(false),
                GATE_SETUP_FIX_CONFIGURATION,
                "WP_CODEBOX_DB_HOST",
            ),
            (
                environmental,
                None,
                "retry_dependency_hydration",
                "connection reset",
            ),
        ] {
            let failure = gate_setup_failure(
                "destination_gate_toolchain",
                "destination_gate_workspace",
                cause,
            );
            assert_eq!(failure.retryable == Some(false), retryable == Some(false));
            assert_eq!(failure.details["cause"]["retry_action"], retry_action);
            assert!(failure.details["cause"]["message"]
                .as_str()
                .is_some_and(|text| text.contains(message)));
        }
    }
}
