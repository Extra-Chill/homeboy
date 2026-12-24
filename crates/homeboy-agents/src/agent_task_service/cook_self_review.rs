//! Cook placement of the opt-in self-review (#19588): which candidate is
//! reviewed, against what task, and where the evidence is recorded.

use serde_json::Value;

use super::CookRequest;
use crate::agent_task_feedback::{CookFeedbackStore, FeedbackState};
use crate::agent_task_lifecycle::{AgentTaskAdvance, AgentTaskLifecycleStore};
use crate::agent_task_promotion::AgentTaskPromotionReport;
use crate::agent_task_self_review::{review_candidate, AgentTaskSelfReview};
use homeboy_core::Result;

/// Review a green candidate before it publishes, when the Cook opted in, and
/// record the evidence on `run_id`. Returns `None` when self-review is off or
/// the promotion has no committed candidate to review.
pub(super) fn review_green_candidate(
    options: &CookRequest,
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    promotion: &AgentTaskPromotionReport,
) -> Result<Option<AgentTaskSelfReview>> {
    let Some(policy) = options.gates.self_review.as_ref() else {
        return Ok(None);
    };
    let Some(candidate_sha) = promotion
        .candidate
        .as_ref()
        .map(|candidate| candidate.candidate_sha.trim())
        .filter(|sha| !sha.is_empty())
    else {
        return Ok(None);
    };
    let repository = promotion
        .target
        .path
        .clone()
        .unwrap_or_else(|| options.workspace.to_worktree.clone());
    let base = promotion
        .verified_base
        .as_ref()
        .map(|base| base.sha.clone())
        .or_else(|| options.workspace.task_base_sha.clone())
        .unwrap_or_else(|| format!("{candidate_sha}^"));
    let task = task_text(options, lifecycle_store);
    homeboy_core::log_status!(
        "self-review",
        "reviewing candidate {candidate_sha} with {}",
        policy.extension
    );
    let review = review_candidate(
        policy,
        &options.gates,
        super::cook_workspace::admitted_registration_id(options).as_deref(),
        std::path::Path::new(&repository),
        (candidate_sha, &base),
        task.as_deref(),
    );
    homeboy_core::log_status!(
        "self-review",
        "{:?}: {:?}; {} finding(s){}",
        review.execution,
        review.verdict,
        review.findings.len(),
        review
            .reason
            .as_deref()
            .map(|reason| format!("; {reason}"))
            .unwrap_or_default()
    );
    let kind = AgentTaskAdvance::CookDelivery;
    lifecycle_store.advance_when(run_id, kind, |record, write| {
        *record.self_review_mut(write) = Some(review.clone());
        true
    })?;
    Ok(Some(review))
}

/// The task a reviewer judges the candidate against: the operator's task
/// instructions, then any operator feedback recorded on the Cook.
fn task_text(options: &CookRequest, lifecycle_store: &AgentTaskLifecycleStore) -> Option<String> {
    let request = options.identity.initial_plan.tasks.first()?;
    let instructions = request
        .metadata
        .get(crate::agent_task_prompt_template::BASE_INSTRUCTIONS_METADATA_KEY)
        .and_then(Value::as_str)
        .unwrap_or(&request.instructions);
    let feedback = CookFeedbackStore::new(lifecycle_store.data_root())
        .list(&options.identity.cook_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|item| matches!(item.state, FeedbackState::Pending | FeedbackState::Consumed))
        .map(|item| item.text);
    let parts = std::iter::once(instructions.to_string())
        .chain(feedback)
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}
