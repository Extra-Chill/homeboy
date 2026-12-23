//! Whether a Cook's task was resolved outside it (#20209).
//!
//! An operator can land a Cook's work by hand while the Cook is still
//! iterating: push its candidate, open and merge the pull request. Another
//! attempt, or a "needs attention" page about the red gate, is then wasted
//! work. Before the attempt loop admits a follow-up attempt or reports a final
//! gate failure, and before a terminal continuation resumes the Cook (whose
//! workspace may already be gone, #20239), it asks, cheapest signal first:
//!
//! 1. the task tracker: every tracked issue closed as completed, every tracked
//!    pull request merged or closed
//!    ([`crate::agent_task_notify::tracker::resolved_tracker`]);
//! 2. the base branch: merging the candidate into the base tip changes nothing,
//!    so its changes already landed.
//!
//! Each probe fails open: an unanswerable question keeps the Cook going.
//!
//! Finalization asks the same question of the live publication target when it
//! moved: a target that already contains the candidate settles the Cook as
//! superseded instead of failing its publication (#20302, #20389).

use super::cook::*;
use homeboy_core::git::run_git_trimmed;
use std::path::Path;

/// Evidence that a Cook's task was resolved outside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExternalResolution {
    /// The tracker at `url` is closed as completed, merged, or closed.
    TrackerResolved { url: String },
    /// Admission or dispatch refused the Cook because its task's pull request
    /// already merged or closed; `refusal` says which and when (#20363).
    TaskPullRequestEnded { refusal: String },
    /// The candidate's changes are already in `base` at `base_sha`.
    CandidateOnBase {
        base: String,
        base_sha: String,
        candidate_sha: String,
    },
}

impl ExternalResolution {
    /// The resolution an [`super::closed_cook_pull_request`] refusal proves.
    pub(super) fn from_refusal(error: &Error) -> Option<Self> {
        matches!(
            error.code,
            homeboy_core::ErrorCode::PrAlreadyMerged | homeboy_core::ErrorCode::PrClosed
        )
        .then(|| Self::TaskPullRequestEnded {
            refusal: error.message.clone(),
        })
    }

    pub(crate) fn reason(&self) -> String {
        match self {
            Self::TrackerResolved { url } => {
                format!(
                    "task resolved outside Homeboy: {url} is closed as completed, merged, or closed without merging"
                )
            }
            Self::TaskPullRequestEnded { refusal } => refusal.clone(),
            Self::CandidateOnBase {
                base,
                base_sha,
                candidate_sha,
            } => format!(
                "task resolved outside Homeboy: candidate {candidate_sha} is already contained in {base} at {base_sha}"
            ),
        }
    }
}

/// Whether the Cook's task was resolved outside it, asking the tracker first
/// and the candidate's base second.
pub(super) fn external_resolution(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    base: &str,
    promotion: Option<&AgentTaskPromotionReport>,
) -> Option<ExternalResolution> {
    if let Some(url) = crate::agent_task_notify::tracker::resolved_tracker(lifecycle_store, cook_id)
    {
        return Some(ExternalResolution::TrackerResolved { url });
    }
    candidate_on_base(promotion?, base)
}

/// The candidate's changes are contained in the live tip of `base`: a
/// replay of the candidate onto that tip writes the tip's own tree.
fn candidate_on_base(
    promotion: &AgentTaskPromotionReport,
    base: &str,
) -> Option<ExternalResolution> {
    let candidate = promotion.candidate.as_ref()?;
    let path = Path::new(promotion.target.path.as_deref()?);
    if promotion.changed_files.is_empty() || base.trim().is_empty() {
        return None;
    }
    // Only a candidate this worktree holds can be compared, and only one
    // that changes its own base: an empty candidate is contained anywhere.
    let candidate_tree = run_git_trimmed(
        path,
        &[
            "rev-parse",
            "--verify",
            &format!("{}^{{tree}}", candidate.candidate_sha),
        ],
    )
    .ok()?;
    let candidate_base_tree = run_git_trimmed(
        path,
        &[
            "rev-parse",
            "--verify",
            &format!("{}^{{tree}}", candidate.base_sha),
        ],
    )
    .ok()?;
    if candidate_tree == candidate_base_tree {
        return None;
    }
    let base_sha = crate::agent_task_promotion::capture_declared_base(path, Some(base))
        .ok()??
        .sha;
    let replay =
        homeboy_core::git::replay_onto(path, None, &base_sha, &candidate.candidate_sha).ok()?;
    replay
        .is_contained_in(path, &base_sha)
        .ok()?
        .then(|| ExternalResolution::CandidateOnBase {
            base: base.to_string(),
            base_sha,
            candidate_sha: candidate.candidate_sha.clone(),
        })
}

/// Whether a terminal continuation of `run_id` resumes a Cook whose task was
/// already resolved outside it. A resolved task is recorded as superseded,
/// before the pass touches its (possibly removed) workspace (#20239).
pub(super) fn supersede_resolved_continuation(
    lifecycle_store: &AgentTaskLifecycleStore,
    recipe: &super::AgentTaskCookRecipe,
    run_id: &str,
) -> Result<bool> {
    let promotion =
        super::cook_promotion::persisted_promotion_for_attempt_in_store(lifecycle_store, run_id)
            .ok()
            .flatten();
    let base = recipe.finalization["base"].as_str().unwrap_or_default();
    let Some(resolution) =
        external_resolution(lifecycle_store, &recipe.cook_id, base, promotion.as_ref())
    else {
        return Ok(false);
    };
    record_resolution(lifecycle_store, run_id, &resolution)?;
    Ok(true)
}

/// End the Cook as [`CookStatus::Superseded`]: the delivery record names the
/// evidence, so no attempt is admitted and no failure is announced.
pub(super) fn supersede(
    stores: CookStores<'_>,
    cook_id: String,
    run_id: &str,
    attempts: Vec<AgentTaskCookAttemptReport>,
    resolution: &ExternalResolution,
) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
    let reason = record_resolution(stores.lifecycle, run_id, resolution)?;
    Ok(stores.report(CookReportInput {
        cook_id,
        status: CookStatus::Superseded,
        disposition: CookDisposition::Terminal,
        attempts,
        finalization: None,
        stop_reason: Some(reason),
        exit_code: 0,
        invocation_latest_run_id: Some(run_id),
    }))
}

/// Settle a daemon-step Cook refused before its first attempt because its
/// task's pull request already merged or closed. The refusal still reaches the
/// caller; the Cook's own record is what its workflow and status read (#20363).
pub fn supersede_refused_cook(cook_id: &str, refusal: &Error) -> Result<()> {
    let Some(resolution) = ExternalResolution::from_refusal(refusal) else {
        return Ok(());
    };
    let store = AgentTaskLifecycleStore::from_environment()?;
    let latest = agent_task_lifecycle::resolve_run_id_in_store(&store, cook_id)?;
    let record = if store.record_exists(&latest)? {
        store.read_record(&latest)?
    } else {
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&store, cook_id)?
    };
    if record.state().is_terminal() {
        return Ok(());
    }
    let mut report = crate::agent_task_notify::terminal_attempt_report(
        cook_id,
        &record.run_id,
        CookStatus::Superseded,
    );
    report.stop_reason = Some(record_resolution(&store, &record.run_id, &resolution)?);
    crate::agent_task_notify::cook_terminal_in_store(&store, &report, None, 0);
    Ok(())
}

/// Record the `resolved_externally` blocker and settle the run as superseded,
/// returning its reason.
pub(crate) fn record_resolution(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    resolution: &ExternalResolution,
) -> Result<String> {
    let reason = resolution.reason();
    lifecycle_store.record_cook_delivery_blocker(
        run_id,
        super::cook_delivery::CookDeliveryBlocker {
            code: super::cook_delivery::CookDeliveryBlockerCode::ResolvedExternally,
            message: reason.clone(),
            paths: Vec::new(),
            next_action: None,
            cause: None,
            evidence: super::cook_delivery::RECORDED_BLOCKER_EVIDENCE.to_string(),
            target_move: None,
            output: None,
        },
    )?;
    agent_task_lifecycle::record_cook_terminal_result_with_reason_in_store(
        lifecycle_store,
        run_id,
        CookStatus::Superseded,
        0,
        Some(&reason),
    )?;
    Ok(reason)
}
