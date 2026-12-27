//! Fresh provider attempts start from the Cook base, never from a pre-patched
//! destination (#16292).
//!
//! A recovery step that reserves a new provider attempt (`retry`, `fork
//! replacement`) used to hand the agent the destination exactly as the
//! previous attempt left it: the candidate commit or its uncommitted diff
//! already applied. The agent then saw its fix "already on the starting
//! commit" and declared the task incomplete. Before such a step runs, the
//! destination is snapshotted to a durable ref and reset to the recorded Cook
//! base, and [`assert_attempt_workspace_at_base`] refuses to start the attempt
//! with a typed [`AttemptWorkspaceNotAtBase`] failure otherwise.
//!
//! Gate-guided retries are the exception (#18916). A gate-fix attempt is told
//! to repair the previous candidate's deterministic gate failure, so its
//! workspace starts from that candidate: [`checkout_candidate_on_base`] checks
//! the candidate's tree out on top of its recorded base, which can differ
//! from the Cook's launch base when the attempt ran from a moved PR head.

use homeboy_core::git::run_git_trimmed;
use homeboy_core::git::run_git_trimmed_with_env;

use std::path::{Path, PathBuf};

use homeboy_core::{Error, Result};
use serde::Serialize;
use serde_json::Value;

use crate::agent_task_lifecycle;

/// Typed failure: an attempt would start from a workspace whose HEAD is not
/// the recorded Cook base or whose tree is not clean.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttemptWorkspaceNotAtBase {
    pub workspace: PathBuf,
    pub base: String,
    pub head: String,
    pub dirty_paths: Vec<String>,
}

impl AttemptWorkspaceNotAtBase {
    pub const CODE: &'static str = "attempt_workspace_not_at_base";
}

impl std::fmt::Display for AttemptWorkspaceNotAtBase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Cook attempt workspace {} is not at its recorded base {} (HEAD {}, {} dirty path(s)); refusing to start a provider attempt from a pre-patched tree",
            self.workspace.display(),
            self.base,
            self.head,
            self.dirty_paths.len()
        )
    }
}

impl std::error::Error for AttemptWorkspaceNotAtBase {}

impl From<AttemptWorkspaceNotAtBase> for Error {
    fn from(failure: AttemptWorkspaceNotAtBase) -> Self {
        let mut error = Error::validation_invalid_argument(
            "attempt_workspace",
            failure.to_string(),
            Some(failure.workspace.display().to_string()),
            None,
        );
        error.details["failure"] = Value::String(AttemptWorkspaceNotAtBase::CODE.into());
        error.details["attempt_workspace"] = serde_json::to_value(&failure).unwrap_or(Value::Null);
        error.with_source(failure).with_retryable(false)
    }
}

fn head_and_dirty_paths(workspace: &Path) -> Result<(String, Vec<String>)> {
    let head = run_git_trimmed(workspace, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let status = run_git_trimmed(
        workspace,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    let dirty = status
        .split('\0')
        .filter(|entry| entry.len() > 3)
        .map(|entry| entry[3..].to_string())
        .collect();
    Ok((head, dirty))
}

/// Refuse to start an attempt unless the workspace HEAD is exactly `base` and
/// the tree is clean (ignored files excepted).
pub(crate) fn assert_attempt_workspace_at_base(workspace: &Path, base: &str) -> Result<()> {
    let base_sha = run_git_trimmed(
        workspace,
        &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
    )?;
    let (head, dirty_paths) = head_and_dirty_paths(workspace)?;
    if head == base_sha && dirty_paths.is_empty() {
        return Ok(());
    }
    Err(AttemptWorkspaceNotAtBase {
        workspace: workspace.to_path_buf(),
        base: base_sha,
        head,
        dirty_paths,
    }
    .into())
}

/// Snapshot whatever the previous attempt left in `workspace` (commits ahead
/// of base and uncommitted, including untracked, changes) to
/// `refs/homeboy/attempt-reset/<label>`, reset the workspace to `base`, and
/// assert the attempt starts from that clean base. The snapshot uses a
/// private index, so neither the shared stash stack nor the destination index
/// is touched before the reset. Returns whether it was reset: a workspace
/// already at a clean base is left alone.
pub(crate) fn reset_attempt_workspace_to_base(
    workspace: &Path,
    base: &str,
    label: &str,
) -> Result<bool> {
    let base_sha = run_git_trimmed(
        workspace,
        &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
    )?;
    let (head, dirty_paths) = head_and_dirty_paths(workspace)?;
    if head == base_sha && dirty_paths.is_empty() {
        return Ok(false);
    }
    snapshot_workspace(workspace, &head, label, "fresh")?;
    run_git_trimmed(workspace, &["reset", "--hard", &base_sha])?;
    run_git_trimmed(workspace, &["clean", "-fd"])?;
    assert_attempt_workspace_at_base(workspace, &base_sha)?;
    Ok(true)
}

/// The full workspace tree (tracked and untracked changes), written through a
/// private index so the destination index is never touched.
fn workspace_tree(workspace: &Path) -> Result<String> {
    let index_file = homeboy_core::git::private_index(workspace)?;
    let index = index_file.path().to_path_buf();
    let index_env = [(
        "GIT_INDEX_FILE".into(),
        index.to_string_lossy().into_owned(),
    )];
    run_git_trimmed_with_env(workspace, &["read-tree", "HEAD"], &index_env)?;
    run_git_trimmed_with_env(workspace, &["add", "--all"], &index_env)?;
    run_git_trimmed_with_env(workspace, &["write-tree"], &index_env)
}

/// Preserve whatever `workspace` holds (commits ahead of base plus
/// uncommitted, including untracked, changes) at
/// `refs/homeboy/attempt-reset/<label>`.
fn snapshot_workspace(workspace: &Path, head: &str, label: &str, purpose: &str) -> Result<()> {
    let reference = format!("refs/homeboy/attempt-reset/{label}");
    run_git_trimmed(workspace, &["check-ref-format", &reference])?;
    let tree = workspace_tree(workspace)?;
    let message = format!("homeboy: snapshot before {purpose} Cook attempt ({label})");
    let snapshot = run_git_trimmed(
        workspace,
        &[
            "-c",
            "user.name=Homeboy",
            "-c",
            "user.email=homeboy@localhost",
            "commit-tree",
            &tree,
            "-p",
            head,
            "-m",
            &message,
        ],
    )?;
    run_git_trimmed(workspace, &["update-ref", &reference, &snapshot])?;
    Ok(())
}

/// The tree of `candidate_sha` when that commit is present in `workspace`.
pub(crate) fn resolve_candidate_tree(workspace: &Path, candidate_sha: &str) -> Option<String> {
    let candidate_sha = candidate_sha.trim();
    if candidate_sha.is_empty() {
        return None;
    }
    run_git_trimmed(
        workspace,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{candidate_sha}^{{tree}}"),
        ],
    )
    .ok()
    .filter(|tree| !tree.is_empty())
}

/// Start a gate-guided attempt from the previous candidate (#18916): the
/// workspace HEAD is the Cook `base` and its tree is `candidate_sha`'s tree
/// (or, when the candidate's history carries upstream commits above the base,
/// the base plus only the candidate's own delta, #19697), left as uncommitted
/// changes so the attempt's candidate is still measured
/// against the Cook base. Commits on `own_remote_ref`, the branch the Cook
/// continues, are its own change, not upstream (#20678). Upstream the candidate
/// merged itself (#17346) is recorded as the workspace's pending merge, so its
/// content is not taken for the candidate's change. A workspace already on
/// the base with the intended tree keeps its index and returns `false`.
/// Anything else in the workspace is snapshotted to
/// `refs/homeboy/attempt-reset/<label>` first.
pub(crate) fn checkout_candidate_on_base(
    workspace: &Path,
    base: &str,
    candidate_sha: &str,
    own_remote_ref: Option<&str>,
    label: &str,
) -> Result<bool> {
    let base_sha = run_git_trimmed(
        workspace,
        &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
    )?;
    let candidate_tree = resolve_candidate_tree(workspace, candidate_sha).ok_or_else(|| {
        Error::validation_invalid_argument(
            "attempt_workspace",
            format!(
                "gate-guided attempt candidate {candidate_sha} is not present in the workspace"
            ),
            Some(workspace.display().to_string()),
            None,
        )
    })?;
    let candidate_commit = run_git_trimmed(
        workspace,
        &[
            "rev-parse",
            "--verify",
            &format!("{candidate_sha}^{{commit}}"),
        ],
    )?;
    // A candidate whose history carries upstream commits above the base
    // (#19697) contributes only its own delta, replayed onto the base.
    let advance = crate::agent_task_scheduler::upstream_advance(
        workspace,
        &base_sha,
        &candidate_commit,
        own_remote_ref,
    )
    .map_err(|error| candidate_base_advanced(workspace, error))?;
    let target_tree = match advance.as_ref() {
        Some(advance) => crate::agent_task_scheduler::replay_agent_delta(
            workspace,
            advance,
            &base_sha,
            &candidate_commit,
        )
        .map_err(|error| candidate_base_advanced(workspace, error))?,
        None => candidate_tree,
    };
    let keep_merges = |head: &str| -> Result<()> {
        if advance.is_some() {
            return Ok(());
        }
        let merged = homeboy_core::git::merged_parents(workspace, head, &candidate_commit)?;
        if merged.is_empty() {
            return Ok(());
        }
        homeboy_core::git::record_pending_merge(workspace, &merged)
    };
    let head = run_git_trimmed(workspace, &["rev-parse", "HEAD"])?;
    if head == base_sha && workspace_tree(workspace)? == target_tree {
        keep_merges(&base_sha)?;
        return Ok(false);
    }
    snapshot_workspace(workspace, &head, label, "gate-guided")?;
    run_git_trimmed(workspace, &["reset", "--hard", &base_sha])?;
    run_git_trimmed(workspace, &["clean", "-fd"])?;
    run_git_trimmed(workspace, &["read-tree", "--reset", "-u", &target_tree])?;
    // Unstage: HEAD and the index stay at the base, the candidate is the
    // working tree's uncommitted change.
    run_git_trimmed(workspace, &["reset", "-q"])?;
    let (head_after, _) = head_and_dirty_paths(workspace)?;
    if head_after != base_sha || workspace_tree(workspace)? != target_tree {
        return Err(Error::validation_invalid_argument(
            "attempt_workspace",
            format!(
                "gate-guided attempt workspace did not converge on candidate {candidate_sha} over base {base_sha}"
            ),
            Some(workspace.display().to_string()),
            None,
        ));
    }
    keep_merges(&base_sha)?;
    Ok(true)
}

/// Typed refusal: the candidate's own delta cannot be isolated from upstream
/// commits above the base, or does not apply onto it (#19697).
fn candidate_base_advanced(
    workspace: &Path,
    error: crate::agent_task_scheduler::HarvestError,
) -> Error {
    let mut details = serde_json::json!({ "error": format!("{error:?}") });
    if let crate::agent_task_scheduler::HarvestError::CandidateBaseAdvanced {
        base,
        head,
        upstream_commits,
        reason,
    } = error
    {
        details = serde_json::json!({
            "base": base,
            "candidate": head,
            "upstream_commits": upstream_commits,
            "reason": reason,
        });
    } else if let crate::agent_task_scheduler::HarvestError::CandidateReplayConflict {
        onto,
        upstream_commits,
        paths,
        candidate,
    } = error
    {
        details = serde_json::json!({
            "base": onto,
            "candidate": candidate.candidate_sha,
            "upstream_commits": upstream_commits,
            "paths": paths,
        });
    }
    let mut failure = Error::validation_invalid_argument(
        "attempt_workspace",
        format!("gate-guided attempt cannot isolate the candidate's own change from upstream commits above the Cook base: {details}"),
        Some(workspace.display().to_string()),
        None,
    );
    failure.details["failure"] = Value::String(CANDIDATE_BASE_ADVANCED.into());
    failure.details["candidate_base_advanced"] = details;
    failure.with_retryable(false)
}

/// Failure code for [`candidate_base_advanced`].
pub(crate) const CANDIDATE_BASE_ADVANCED: &str = "candidate_base_advanced";

/// Turn a verified fast-forward of the destination into the same durable
/// repair input used for a moved publication target. Never pin dirty or
/// unrelated checkouts and never reset the destination to the stale base.
pub(super) fn record_moved_destination(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    options: &super::CookRequest,
    run_id: &str,
    error: &Error,
) -> Result<()> {
    let Some(path) = error.details["destination"].as_str().map(Path::new) else {
        return Ok(());
    };
    let record = store.read_record_bounded(run_id)?;
    let Some(candidate) = record.candidate() else {
        return Ok(());
    };
    let (head, dirty) = head_and_dirty_paths(path)?;
    if !dirty.is_empty()
        || error.details["actual"] != head
        || error.details["expected"] != candidate.base_sha
        || !run_git_trimmed(
            path,
            &["merge-base", "--is-ancestor", &candidate.base_sha, &head],
        )
        .is_ok()
    {
        return Ok(());
    }
    let branch = run_git_trimmed(path, &["symbolic-ref", "--short", "HEAD"])
        .unwrap_or_else(|_| options.finalization.base.clone());
    let verdict = crate::agent_task_finalization::TargetMoveRefusal {
        cause: "target_move.destination_advanced".into(),
        branch,
        tip: head.clone(),
        paths: Vec::new(),
        candidate_sha: candidate.candidate_sha.clone(),
    };
    store.record_cook_delivery_blocker(run_id, super::CookDeliveryBlocker {
        code: super::CookDeliveryBlockerCode::BaseConflict,
        message: format!("The Cook destination advanced from {} to {head}; rework the retained candidate on the new base", candidate.base_sha),
        paths: Vec::new(),
        next_action: Some(format!("homeboy agent-task recover {}", homeboy_core::error::posix_quote_arg(run_id))),
        cause: Some(verdict.cause.clone()),
        target_move: Some(verdict),
        evidence: super::cook_delivery::RECORDED_BLOCKER_EVIDENCE.into(),
        output: None,
    })?;
    Ok(())
}

/// Select the base for the successor's submission, not for the mission.
/// A true conflict cannot be replayed automatically; the provider gets the
/// retained candidate and conflict context as feedback, on a clean base.
pub(super) fn pin_delivery_repair_base(
    plan: &mut super::AgentTaskPlan,
    recipe: &super::AgentTaskCookRecipe,
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    blocker: &super::CookDeliveryBlocker,
) -> Result<()> {
    let (base, branch) = if let Some(verdict) = &blocker.target_move {
        (Some(verdict.tip.clone()), verdict.branch.as_str())
    } else {
        blocker.require_target_tip(&recipe.cook_id)?;
        // A replay conflict retains the candidate on the conflicting upstream
        // commit. Its diagnostic records the base the replay actually targeted.
        let outcome = super::cook_promotion::selected_outcome_for_attempt_in_store(store, run_id)?;
        let base = outcome
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.class == "agent_task.candidate_replay_conflict")
            .and_then(|diagnostic| diagnostic.data["base"].as_str())
            .map(str::to_owned);
        (base, recipe.finalization["base"].as_str().unwrap_or("HEAD"))
    };
    let base = base.filter(|base| !base.is_empty()).ok_or_else(|| {
        Error::invalid_argument("attempt_workspace", "delivery repair has no recorded base")
    })?;
    plan.delivery_repair_base = Some(crate::agent_task_schedule::DeliveryRepairBase {
        sha: base,
        branch: branch.to_string(),
    });
    Ok(())
}

/// Use the ordinary isolated-attempt transport to carry the pin to the
/// scheduler (including on Lab). Never reset the selected destination here.
pub(super) fn delivery_repair_snapshot(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    plan: &super::AgentTaskPlan,
) -> Result<Option<agent_task_lifecycle::CookWorkspaceBaseSnapshot>> {
    let Some(pin) = record.delivery_repair_base() else {
        return Ok(None);
    };
    let base = pin.sha.as_str();
    let branch = pin.branch.as_str();
    let root = plan
        .tasks
        .first()
        .and_then(|task| task.workspace.root.as_deref())
        .map(Path::new)
        .ok_or_else(|| {
            Error::invalid_argument("attempt_workspace", "delivery repair has no Git workspace")
        })?;
    if run_git_trimmed(
        root,
        &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
    )
    .is_err()
    {
        super::cook_workspace::materialize_prepared_cook_base(root, branch, base)?;
    }
    let head = run_git_trimmed(root, &["rev-parse", "HEAD"])?;
    Ok(Some(agent_task_lifecycle::CookWorkspaceBaseSnapshot {
        base: branch.to_owned(),
        resolved_base: base.to_owned(),
        destination_head: head,
        base_only_commits: None,
        candidate_only_commits: None,
        delivery_repair: true,
    }))
}

/// Align the owned promotion destination, not the provider's checkout. Only
/// the source attempt's recorded HEAD or candidate may be displaced; unrelated
/// commits and operator edits are left to the ordinary promotion refusal.
pub(super) fn align_delivery_repair_destination(
    store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    options: &super::CookRequest,
    run_id: &str,
) -> Result<()> {
    let plan = &options.identity.initial_plan;
    let record = store.read_record_bounded(run_id)?;
    let Some(pin) = record.delivery_repair_base() else {
        return Ok(());
    };
    let base = pin.sha.as_str();
    if !record
        .candidate()
        .is_some_and(|candidate| candidate.base_sha == base)
    {
        return Ok(());
    }
    let Some(source) = plan
        .tasks
        .first()
        .and_then(|task| task.inputs["cook_loop"]["source_run_id"].as_str())
    else {
        return Ok(());
    };
    let Some(promotion) =
        super::cook_promotion::persisted_promotion_for_attempt_in_store(store, source)?
    else {
        return Ok(());
    };
    let Some(path) = promotion.target.path.as_deref().map(Path::new) else {
        return Ok(());
    };
    let destination = if Path::new(&options.workspace.to_worktree).is_dir() {
        PathBuf::from(&options.workspace.to_worktree)
    } else if let Some(target) =
        homeboy_core::worktree_provider::resolve_native_worktree_mutation_target(
            &options.workspace.to_worktree,
        )?
    {
        target.path
    } else {
        return Ok(());
    };
    if !path.canonicalize().is_ok_and(|path| {
        destination
            .canonicalize()
            .is_ok_and(|destination| destination == path)
    }) {
        return Ok(());
    }
    let path = homeboy_core::worktree_provider::require_linked_worktree_mutation_path(
        path,
        &options.workspace.to_worktree,
    )?;
    let head = run_git_trimmed(&path, &["rev-parse", "HEAD"])?;
    if head == base
        || (promotion.target.head.as_deref() != Some(head.as_str())
            && !promotion
                .candidate
                .as_ref()
                .is_some_and(|candidate| candidate.candidate_sha == head))
    {
        return Ok(());
    }
    crate::agent_task_promotion::destination::check_run(&path, Some(run_id))?;
    // Keep an exact source HEAD even when it is not an ancestor of the tip.
    let reference = format!(
        "refs/homeboy/superseded/{}",
        homeboy_core::paths::sanitize_path_segment(run_id)
    );
    if run_git_trimmed(&path, &["rev-parse", "--verify", &reference])
        .ok()
        .as_deref()
        != Some(head.as_str())
    {
        run_git_trimmed(&path, &["update-ref", &reference, &head, ""])?;
    }
    crate::agent_task_promotion::residue::release_homeboy_residue(&path, run_id, false)?;
    run_git_trimmed(&path, &["reset", "--keep", base])?;
    Ok(())
}

/// The Cook's launch base, not necessarily the base used by a harvested
/// candidate (for example, when the scheduler fetched a rewritten PR head).
pub(crate) fn recorded_cook_base(recipe: &super::AgentTaskCookRecipe) -> Option<String> {
    recipe
        .finalization
        .get("task_base_sha")
        .and_then(Value::as_str)
        .filter(|base| !base.trim().is_empty())
        .or_else(|| {
            recipe
                .attempts
                .first()
                .and_then(|attempt| attempt.plan.pinned_workspace_base_sha())
                .filter(|base| !base.trim().is_empty())
        })
        .map(|base| base.trim().to_string())
}

/// The base for a manually re-run gate: the latest substantive candidate's
/// base, or the Cook's admission base before there is a candidate (#18388).
pub fn gate_cook_base(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &super::AgentTaskCookRecipe,
) -> Option<String> {
    store
        .read_cook_index(&recipe.cook_id)
        .ok()
        .and_then(|index| index.latest_substantive_candidate)
        .map(|entry| entry.candidate.base_sha)
        .or_else(|| recorded_cook_base(recipe))
        .or_else(|| {
            recipe
                .attempts
                .first()
                .and_then(|attempt| attempt.plan.metadata.pointer("/cook_base_resolution/sha"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|base| !base.is_empty())
                .map(str::to_string)
        })
}

/// The target branch a Cook's candidate is delivered onto (`--base`).
pub fn gate_cook_target_branch(recipe: &super::AgentTaskCookRecipe) -> Option<String> {
    recipe
        .finalization
        .get("base")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|base| !base.is_empty())
        .map(str::to_string)
}

/// The base a candidate's changed-since gates must diff against (#18861).
///
/// Gates diff `base...head`, i.e. from `merge-base(base, head)`. When a
/// candidate rebases (or merges) onto a newer target branch tip, that merge
/// base is older than the candidate's current merge base with the target, so
/// trunk commits the candidate merely picked up (release commits, the
/// generated changelog) would count as candidate edits. In that case the
/// candidate's current merge base with the target branch is returned instead.
/// Otherwise — or when anything cannot be resolved — `base` is returned
/// unchanged.
pub fn rebased_gate_base(
    workspace: &Path,
    base: &str,
    head: &str,
    target_branch: Option<&str>,
) -> String {
    let resolve = || -> Option<String> {
        let target = target_branch.map(str::trim).filter(|t| !t.is_empty())?;
        let target_sha = newest_merged_target_tip(
            workspace,
            base,
            head,
            resolve_target_branch(workspace, target)?,
        );
        let current = run_git_trimmed(workspace, &["merge-base", &target_sha, head]).ok()?;
        // The candidate carries target commits `base` lacks: diffing from
        // `base` would count them. `base` is not necessarily on the target
        // branch (a review rework's base is the old PR head, which a
        // history-preserving candidate keeps as a parent), so ask whether the
        // current merge base is behind `base`, not whether `base` is on trunk.
        let behind_base = homeboy_core::git::run_git_output(
            workspace,
            &["merge-base", "--is-ancestor", &current, base],
            "inspect attempt ancestry",
        )
        .map(|output| output.status)
        .ok()?
        .code()?;
        // Exit 1 is "not an ancestor"; anything else keeps `base`.
        (behind_base == 1).then_some(current)
    };
    resolve().unwrap_or_else(|| base.to_string())
}

/// The target tip a candidate is measured against: the resolved target ref,
/// or a newer commit on that line the candidate merged itself (#16527). A
/// rework that merged a freshly fetched target must not be diffed from this
/// checkout's stale target ref, or the target commits between the two (its
/// release changelog) count as candidate edits.
///
/// A merged line counts as the target only when it lacks `base`'s own work:
/// every file `base` changed since their fork still differs in the candidate.
/// A rebased head the candidate keeps as a parent already carries that work,
/// and diffing from it would hide the candidate's own changes.
fn newest_merged_target_tip(workspace: &Path, base: &str, head: &str, target: String) -> String {
    let merged = homeboy_core::git::merged_parents(workspace, base, head).unwrap_or_default();
    merged.into_iter().fold(target, |tip, merged| {
        let is_target_line = || -> Option<bool> {
            let newer = homeboy_core::git::run_git_output(
                workspace,
                &["merge-base", "--is-ancestor", &tip, &merged],
                "inspect attempt ancestry",
            )
            .map(|output| output.status)
            .ok()?
            .success();
            if !newer {
                return Some(false);
            }
            let fork = run_git_trimmed(workspace, &["merge-base", &merged, base]).ok()?;
            let own = run_git_trimmed(workspace, &["diff", "--name-only", &fork, base]).ok()?;
            let kept = run_git_trimmed(workspace, &["diff", "--name-only", &merged, head]).ok()?;
            let kept: Vec<&str> = kept.lines().collect();
            Some(!own.is_empty() && own.lines().all(|file| kept.contains(&file)))
        };
        if is_target_line().unwrap_or(false) {
            merged
        } else {
            tip
        }
    })
}

/// Resolve a target branch name, preferring the authoritative remote-tracking
/// ref over a possibly stale local branch.
fn resolve_target_branch(workspace: &Path, target: &str) -> Option<String> {
    let mut candidates = Vec::new();
    if !target.starts_with("origin/") && !target.starts_with("refs/") {
        candidates.push(format!("origin/{target}"));
    }
    candidates.push(target.to_string());
    candidates.into_iter().find_map(|candidate| {
        run_git_trimmed(
            workspace,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{candidate}^{{commit}}"),
            ],
        )
        .ok()
        .filter(|sha| !sha.is_empty())
    })
}

/// The Homeboy-owned destination worktree of a Cook. Caller-owned `--cwd`
/// checkouts are never reset, so they resolve to `None`.
fn owned_attempt_workspace(recipe: &super::AgentTaskCookRecipe) -> Option<PathBuf> {
    let explicit_cwd = recipe
        .finalization
        .get("source_worktree_path")
        .is_some_and(|path| !path.is_null())
        || recipe.attempts.iter().any(|attempt| {
            attempt.plan.tasks.iter().any(|task| {
                task.metadata
                    .pointer("/worktree_provision/kind")
                    .and_then(Value::as_str)
                    == Some("explicit_cwd")
            })
        });
    if explicit_cwd {
        return None;
    }
    let handle = recipe.finalization.get("to_worktree")?.as_str()?;
    if Path::new(handle).is_dir() {
        return Some(PathBuf::from(handle));
    }
    homeboy_core::worktree_provider::resolve_native_worktree_mutation_target(handle)
        .ok()
        .flatten()
        .map(|target| target.path)
        .filter(|path| path.is_dir())
}

/// Before a recovery step reserves a fresh provider attempt for `cook_id`,
/// reset its owned destination to the source attempt's base (snapshotting
/// first). Before a candidate was harvested, use the Cook's launch base.
pub(crate) fn prepare_fresh_attempt_workspace_for_cook(
    recipe: &super::AgentTaskCookRecipe,
    source: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Result<()> {
    let Some(workspace) = owned_attempt_workspace(recipe) else {
        return Ok(());
    };
    let Some(base) = source
        .candidate()
        .map(|candidate| candidate.base_sha.clone())
        .or_else(|| recorded_cook_base(recipe))
    else {
        return Ok(());
    };
    let run_id = &source.run_id;
    crate::agent_task_promotion::destination::check(&workspace, Some(&recipe.cook_id))?;
    let label = run_id.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-");
    reset_attempt_workspace_to_base(&workspace, &base, &label)?;
    Ok(())
}

/// The previous candidate a gate-guided follow-up request starts from
/// (`inputs.cook_loop.gate_guided_candidate`, #18916), if any.
pub(crate) fn gate_guided_candidate(
    request: &crate::agent_task::AgentTaskRequest,
) -> Option<crate::agent_task::AgentTaskCandidate> {
    request
        .inputs
        .pointer("/cook_loop/gate_guided_candidate")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .filter(|candidate: &crate::agent_task::AgentTaskCandidate| {
            !candidate.candidate_sha.trim().is_empty()
        })
}

/// Before a gate-guided attempt's baseline is materialized from `workspace`,
/// make that workspace contain the previous candidate on its recorded base
/// (#18916). Requests that are not gate-guided, and workspaces that do
/// not hold the candidate commit, are left untouched.
pub(crate) fn prepare_gate_guided_attempt_workspace(
    recipe: &super::AgentTaskCookRecipe,
    request: &crate::agent_task::AgentTaskRequest,
    workspace: &Path,
    run_id: &str,
) -> Result<bool> {
    let Some(candidate) = gate_guided_candidate(request) else {
        return Ok(false);
    };
    if !workspace.is_dir() || resolve_candidate_tree(workspace, &candidate.candidate_sha).is_none()
    {
        return Ok(false);
    }
    let base = candidate.base_sha.trim();
    if base.is_empty() {
        return Ok(false);
    }
    let label = format!(
        "{}-gate-guided",
        run_id.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-")
    );
    let own_remote_ref = crate::agent_task_finalization::own_remote_ref(
        &workspace.to_string_lossy(),
        recipe.finalization["head"].as_str(),
    )?;
    checkout_candidate_on_base(
        workspace,
        base,
        &candidate.candidate_sha,
        own_remote_ref.as_deref(),
        &label,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> (tempfile::TempDir, impl Fn(&[&str]) -> String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_path_buf();
        let run = move |args: &[&str]| {
            let output = homeboy_test_support::git::GitFixture::new(&path).execute(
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
        (dir, run)
    }

    /// A PR branch cut from `main`, then `main` gains a release commit that
    /// rewrites the changelog. Returns (dir, git, old_pr_head).
    fn pr_repo_with_release_on_main() -> (tempfile::TempDir, impl Fn(&[&str]) -> String, String) {
        let (dir, git) = repo();
        git(&["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("docs/changelog.md"), "# v1\n").unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn a() {}\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "base"]);
        git(&["checkout", "-q", "-b", "pr"]);
        std::fs::write(dir.path().join("feature.rs"), "fn f() {}\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "feat: pr"]);
        let old_pr_head = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "main"]);
        std::fs::write(dir.path().join("docs/changelog.md"), "# v2\n# v1\n").unwrap();
        git(&["commit", "-q", "-am", "release: v2"]);
        git(&["checkout", "-q", "pr"]);
        (dir, git, old_pr_head)
    }

    fn changed_since(git: &impl Fn(&[&str]) -> String, base: &str) -> Vec<String> {
        git(&["diff", "--name-only", &format!("{base}...HEAD")])
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn rework_rebased_over_a_release_commit_diffs_against_the_current_merge_base() {
        let (dir, git, old_pr_head) = pr_repo_with_release_on_main();
        git(&["rebase", "-q", "main"]);
        std::fs::write(dir.path().join("feature.rs"), "fn g() {}\n").unwrap();
        git(&["commit", "-q", "-am", "fix: rework"]);
        let head = git(&["rev-parse", "HEAD"]);
        assert!(changed_since(&git, &old_pr_head).contains(&"docs/changelog.md".to_string()));

        let base = rebased_gate_base(dir.path(), &old_pr_head, &head, Some("main"));
        assert_eq!(base, git(&["rev-parse", "main"]));
        assert_eq!(changed_since(&git, &base), vec!["feature.rs".to_string()]);

        // The published candidate keeps the old PR head as a parent so its
        // push stays a fast-forward; the trunk commits it picks up through the
        // rebased parent are still not candidate edits.
        let tree = git(&["rev-parse", "HEAD^{tree}"]);
        let published = git(&[
            "commit-tree",
            &tree,
            "-p",
            &old_pr_head,
            "-p",
            &head,
            "-m",
            "homeboy: cook candidate",
        ]);
        git(&["reset", "-q", "--hard", &published]);
        let base = rebased_gate_base(dir.path(), &old_pr_head, &published, Some("main"));
        assert_eq!(base, git(&["rev-parse", "main"]));
        assert_eq!(changed_since(&git, &base), vec!["feature.rs".to_string()]);
    }

    #[test]
    fn rework_that_edits_the_changelog_itself_still_reports_it() {
        let (dir, git, old_pr_head) = pr_repo_with_release_on_main();
        git(&["rebase", "-q", "main"]);
        std::fs::write(dir.path().join("docs/changelog.md"), "# hand edit\n").unwrap();
        git(&["commit", "-q", "-am", "docs: hand edit"]);
        let head = git(&["rev-parse", "HEAD"]);

        let base = rebased_gate_base(dir.path(), &old_pr_head, &head, Some("main"));
        assert!(changed_since(&git, &base).contains(&"docs/changelog.md".to_string()));
    }

    #[test]
    fn rework_without_rebase_keeps_the_recorded_base() {
        let (dir, git, old_pr_head) = pr_repo_with_release_on_main();
        std::fs::write(dir.path().join("feature.rs"), "fn g() {}\n").unwrap();
        git(&["commit", "-q", "-am", "fix: rework"]);
        let head = git(&["rev-parse", "HEAD"]);

        assert_eq!(
            rebased_gate_base(dir.path(), &old_pr_head, &head, Some("main")),
            old_pr_head
        );
        assert_eq!(
            rebased_gate_base(dir.path(), &old_pr_head, &head, None),
            old_pr_head
        );
        assert_eq!(
            rebased_gate_base(dir.path(), &old_pr_head, &head, Some("missing-branch")),
            old_pr_head
        );
    }

    /// #19697: a candidate committed on a newer origin/main than the Cook base
    /// seeds a gate-guided attempt with only its own change, not the upstream
    /// commits between the base and its parent.
    #[test]
    fn gate_guided_attempt_over_a_candidate_on_a_moved_upstream_holds_only_its_own_change() {
        let (dir, git) = repo();
        let remote = tempfile::tempdir().expect("remote");
        let remote_path = remote.path().to_str().unwrap();
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("lib.rs"), "fn buggy() {}\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        git(&["init", "-q", "--bare", remote_path]);
        git(&["remote", "add", "origin", remote_path]);
        // Upstream releases after the Cook base; the candidate sits on it.
        std::fs::write(dir.path().join("CHANGELOG.md"), "v2\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "release: v2"]);
        git(&["push", "-q", "origin", "main"]);
        std::fs::write(dir.path().join("lib.rs"), "fn fixed() {}\n").unwrap();
        git(&["commit", "-q", "-am", "fix: candidate"]);
        let candidate = git(&["rev-parse", "HEAD"]);
        git(&["reset", "-q", "--hard", &base]);

        assert!(
            checkout_candidate_on_base(dir.path(), &base, &candidate, None, "gate-1").unwrap(),
            "the candidate is checked out"
        );

        assert_eq!(git(&["rev-parse", "HEAD"]), base);
        git(&["add", "--all"]);
        assert_eq!(git(&["diff", "--cached", "--name-only", &base]), "lib.rs");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("lib.rs")).unwrap(),
            "fn fixed() {}\n"
        );
        assert!(!dir.path().join("CHANGELOG.md").exists());

        // A candidate whose change cannot be separated from upstream is refused.
        git(&["reset", "-q", "--hard", "origin/main"]);
        std::fs::write(dir.path().join("CHANGELOG.md"), "v2 edited\n").unwrap();
        git(&["commit", "-q", "-am", "docs: edit release notes"]);
        let entangled = git(&["rev-parse", "HEAD"]);
        git(&["reset", "-q", "--hard", &base]);
        let error =
            checkout_candidate_on_base(dir.path(), &base, &entangled, None, "gate-2").unwrap_err();
        assert_eq!(error.details["failure"], CANDIDATE_BASE_ADVANCED);
        assert_eq!(git(&["rev-parse", "HEAD"]), base);
    }

    /// #20678: a Cook continuing a pull request (two published commits on an
    /// older base) retries over whatever its agent did with the moved target.
    /// The published commits are the Cook's own change; the target's are not.
    /// An unrelated fetched branch is still upstream.
    #[test]
    fn gate_guided_attempt_of_a_continued_pr_holds_the_pr_and_agent_changes_only() {
        homeboy_core::test_support::with_isolated_home(|_| {
            for (case, steps, expected) in [
                ("commits", &["commit"][..], "agent.rs\npr1.rs\npr2.rs"),
                (
                    "merges then commits",
                    &["merge", "commit"],
                    "agent.rs\npr1.rs\npr2.rs",
                ),
                (
                    "commits then merges",
                    &["commit", "merge"],
                    "agent.rs\npr1.rs\npr2.rs",
                ),
                (
                    "commits on an unrelated branch",
                    &["unrelated", "commit"],
                    "agent.rs",
                ),
            ] {
                let (dir, git) = repo();
                let remote = tempfile::tempdir().expect("remote");
                let remote_path = remote.path().to_str().unwrap();
                let commit = |file: &str| {
                    std::fs::write(dir.path().join(file), file).unwrap();
                    git(&["add", "."]);
                    git(&["commit", "-q", "-m", file]);
                };
                git(&["init", "-q", "-b", "main"]);
                git(&["init", "-q", "--bare", remote_path]);
                git(&["remote", "add", "origin", remote_path]);
                commit("base.rs");
                let base = git(&["rev-parse", "HEAD"]);
                commit("target.rs");
                git(&["checkout", "-q", "-b", "unrelated", &base]);
                commit("unrelated.rs");
                git(&["checkout", "-q", "-b", "fix/pr", &base]);
                commit("pr1.rs");
                commit("pr2.rs");
                git(&["push", "-q", "origin", "main", "unrelated", "fix/pr"]);
                for step in steps {
                    match *step {
                        "commit" => commit("agent.rs"),
                        "merge" => {
                            git(&["merge", "-q", "--no-edit", "origin/main"]);
                        }
                        _ => {
                            git(&["reset", "-q", "--hard", "origin/unrelated"]);
                        }
                    }
                }
                let candidate = git(&["rev-parse", "HEAD"]);
                let tree = git(&["rev-parse", "HEAD^{tree}"]);
                git(&["reset", "-q", "--hard", &base]);

                let recipe = serde_json::from_value(serde_json::json!({
                    "schema": "homeboy/agent-task-cook-recipe/v1",
                    "cook_id": "cook-1",
                    "attempts": [],
                    "promotion_transport": null,
                    "gate_policy": null,
                    "retry_budget": null,
                    "finalization": { "task_base_sha": base, "head": "fix/pr" },
                    "source_refs": [],
                    "runtime_generation": "test",
                    "sensitive_mappings": [],
                    "harvest_context": {},
                }))
                .expect("recipe");
                let request = serde_json::from_value(serde_json::json!({
                    "task_id": "cook-1",
                    "executor": { "backend": "test" },
                    "instructions": "fix the gates",
                    "inputs": { "cook_loop": { "gate_guided_candidate": {
                        "base_sha": base, "candidate_sha": candidate, "tree_sha": tree,
                    }}},
                }))
                .expect("request");
                let prepared =
                    prepare_gate_guided_attempt_workspace(&recipe, &request, dir.path(), "run-2");
                assert!(prepared.expect(case), "{case}");

                // The candidate the retry hands on, measured as its gates are.
                assert_eq!(git(&["rev-parse", "HEAD"]), base, "{case}");
                let retry =
                    crate::agent_task_candidate_tree::current_workspace_candidate(dir.path())
                        .expect(case);
                let from = rebased_gate_base(dir.path(), &base, &retry.candidate_sha, Some("main"));
                assert_eq!(
                    git(&["diff", "--name-only", &from, &retry.candidate_sha]),
                    expected,
                    "{case}"
                );
            }
        });
    }

    #[test]
    fn gate_guided_attempt_keeps_the_base_its_candidate_records() {
        let (dir, git, launch_base) = pr_repo_with_release_on_main();
        git(&["rebase", "main"]);
        let base = git(&["rev-parse", "HEAD"]);
        assert_ne!(base, launch_base);
        std::fs::write(dir.path().join("feature.rs"), "fn repaired() {}\n").unwrap();
        git(&["commit", "-am", "candidate"]);
        let candidate = git(&["rev-parse", "HEAD"]);
        let tree = git(&["rev-parse", "HEAD^{tree}"]);
        git(&["reset", "--hard", &base]);
        let recipe = serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-cook-recipe/v1",
            "cook_id": "cook-1",
            "attempts": [],
            "promotion_transport": null,
            "gate_policy": null,
            "retry_budget": null,
            "finalization": { "task_base_sha": launch_base },
            "source_refs": [],
            "runtime_generation": "test",
            "sensitive_mappings": [],
            "harvest_context": {},
        }))
        .unwrap();
        let request = serde_json::from_value(serde_json::json!({
            "task_id": "cook-1",
            "executor": { "backend": "test" },
            "instructions": "fix the gates",
            "inputs": { "cook_loop": { "gate_guided_candidate": {
                "base_sha": base, "candidate_sha": candidate, "tree_sha": tree,
            }}},
        }))
        .unwrap();

        assert!(
            prepare_gate_guided_attempt_workspace(&recipe, &request, dir.path(), "run-2").unwrap()
        );
        assert_eq!(git(&["rev-parse", "HEAD"]), base);
        assert_eq!(workspace_tree(dir.path()).unwrap(), tree);
    }

    #[test]
    fn cook_fresh_attempt_starts_from_a_clean_base_tree_even_with_the_previous_diff_present() {
        let (dir, git) = repo();
        git(&["init", "-q"]);
        std::fs::write(dir.path().join("lib.rs"), "fn buggy() {}\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        // Attempt 1 left its candidate commit plus uncommitted work behind.
        std::fs::write(dir.path().join("lib.rs"), "fn fixed() {}\n").unwrap();
        git(&["commit", "-q", "-am", "homeboy: cook candidate"]);
        let candidate = git(&["rev-parse", "HEAD"]);
        std::fs::write(dir.path().join("regression_test.rs"), "#[test] fn t() {}\n").unwrap();

        let error = assert_attempt_workspace_at_base(dir.path(), &base).unwrap_err();
        assert_eq!(error.details["failure"], AttemptWorkspaceNotAtBase::CODE);
        assert_eq!(error.details["attempt_workspace"]["head"], candidate);

        assert!(
            reset_attempt_workspace_to_base(dir.path(), &base, "cook-1-attempt-2").unwrap(),
            "a pre-patched workspace is reset"
        );
        assert_attempt_workspace_at_base(dir.path(), &base).unwrap();
        assert_eq!(git(&["rev-parse", "HEAD"]), base);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("lib.rs")).unwrap(),
            "fn buggy() {}\n"
        );
        assert!(!dir.path().join("regression_test.rs").exists());
        // The previous attempt's work is preserved, not discarded.
        let snapshot = "refs/homeboy/attempt-reset/cook-1-attempt-2";
        assert_eq!(git(&["rev-parse", &format!("{snapshot}^")]), candidate);
        assert_eq!(
            git(&["show", &format!("{snapshot}:regression_test.rs")]),
            "#[test] fn t() {}"
        );
        assert!(
            !reset_attempt_workspace_to_base(dir.path(), &base, "cook-1-attempt-3").unwrap(),
            "a clean base tree is left alone"
        );
    }
}
