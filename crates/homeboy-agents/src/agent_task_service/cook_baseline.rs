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

use crate::agent_task::VerifiedCookBaseline;
use crate::agent_task_promotion::AgentTaskPromotionReport;
use crate::agent_task_scheduler::AgentTaskPlan;
use homeboy_core::{Error, Result};
use serde_json::Value;
use std::path::PathBuf;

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
    pub fn verified_baseline_provenance(&self) -> VerifiedCookBaseline {
        VerifiedCookBaseline {
            source_run_id: self.source_run_id.clone(),
            source_task_id: self.source_task_id.clone(),
            bound_task_id: self.bound_task_id.clone(),
            baseline_commit: self.commit.clone(),
            baseline_tree: self.tree.clone(),
            parent_snapshot_identity: self.parent_snapshot.as_ref().and_then(|snapshot| {
                snapshot
                    .get("workspace_snapshot_identity")
                    .cloned()
                    .or_else(|| snapshot.get("identity").cloned())
            }),
            preexisting_candidate: self.preexisting_candidate,
            baseline_admission: self.baseline_admission.clone(),
        }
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
    let task = &plan.tasks[0];
    let continues_candidate = crate::agent_task_candidate_tree::continues_from_recorded_candidate(
        &task.metadata,
        &task.inputs,
    );
    if continues_candidate {
        crate::agent_task_candidate_tree::validate_gate_feedback_candidate_baseline(
            source_root,
            crate::agent_task_candidate_tree::cook_loop_candidate(task).as_ref(),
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
            // A feedback continuation adopts an authenticated candidate, not
            // an initial user-supplied dirty workspace. Lab uses this distinction
            // to admit the clean derived checkout for the bound retry task.
            preexisting_candidate: !continues_candidate,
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
    use super::*;
    use sha2::{Digest, Sha256};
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
}
