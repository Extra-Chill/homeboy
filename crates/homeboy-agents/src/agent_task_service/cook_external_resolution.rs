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
//! Finalization asks the same question of the live target when it re-verifies
//! a moved base: a target that already contains the candidate settles the Cook
//! as superseded instead of failing its publication (#20302).

use super::cook::*;
use homeboy_core::git::run_git_trimmed;
use std::path::Path;

/// Evidence that a Cook's task was resolved outside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExternalResolution {
    /// The tracker at `url` is closed as completed, merged, or closed.
    TrackerResolved { url: String },
    /// The candidate's changes are already in `base` at `base_sha`.
    CandidateOnBase {
        base: String,
        base_sha: String,
        candidate_sha: String,
    },
}

impl ExternalResolution {
    fn reason(&self) -> String {
        match self {
            Self::TrackerResolved { url } => {
                format!(
                    "task resolved outside Homeboy: {url} is closed as completed, merged, or closed without merging"
                )
            }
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
    if let Some(resolution) =
        crate::agent_task_notify::tracker::resolved_tracker(lifecycle_store, cook_id)
    {
        return Some(ExternalResolution::TrackerResolved {
            url: resolution.url().to_string(),
        });
    }
    candidate_on_base(promotion?, base)
}

/// The candidate's changes are contained in the live tip of `base`: a merge
/// of the candidate into that tip writes the tip's own tree.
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
    let base_tree = run_git_trimmed(path, &["rev-parse", &format!("{base_sha}^{{tree}}")]).ok()?;
    let merged = run_git_trimmed(
        path,
        &[
            "merge-tree",
            "--write-tree",
            &base_sha,
            &candidate.candidate_sha,
        ],
    )
    .ok()?;
    (merged.lines().next() == Some(base_tree.as_str())).then(|| {
        ExternalResolution::CandidateOnBase {
            base: base.to_string(),
            base_sha,
            candidate_sha: candidate.candidate_sha.clone(),
        }
    })
}

/// The resolution a finalization error carries when re-verification found the
/// live tip of `base` already containing the candidate (#20302).
pub(super) fn target_contains_candidate(error: &Error, base: &str) -> Option<ExternalResolution> {
    let evidence = error
        .details
        .get(crate::agent_task_finalization::TARGET_CONTAINS_CANDIDATE_KEY)?;
    Some(ExternalResolution::CandidateOnBase {
        base: base.to_string(),
        base_sha: evidence["base_sha"].as_str()?.to_string(),
        candidate_sha: evidence["candidate_sha"].as_str()?.to_string(),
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

/// Record the `resolved_externally` blocker that projects the run as
/// superseded, returning its reason.
fn record_resolution(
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
            output: None,
        },
    )?;
    Ok(reason)
}
