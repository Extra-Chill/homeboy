//! Live admission policy for a Cook whose task is a GitHub pull request.

use homeboy_core::git::{parse_pr_view, GhClient};
use homeboy_core::Result;

use crate::agent_task_schedule::AgentTaskPlan;

/// The destination lookup already reads the PR, so it checks the same state
/// without making a separate admission request.
pub const COOK_TASK_PR_FIELDS: &str = "state,mergedAt,baseRefName,headRefName";

/// Use the task identity in the plan, never the destination branch or the
/// frozen prompt snapshot. A PR can close while the Cook is queued.
pub(super) fn recheck_cook_task_pr(
    plan: &AgentTaskPlan,
    lifecycle: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
) -> Result<()> {
    let Some(url) = plan
        .tasks
        .first()
        .and_then(|task| {
            task.workspace.task_url.as_deref().or_else(|| {
                task.source_refs
                    .iter()
                    .find(|source| source.kind == "task")
                    .map(|source| source.uri.as_str())
            })
        })
        .filter(|url| super::is_github_pull_request_url(url))
    else {
        return Ok(());
    };
    let url = url
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim_end_matches('/');
    let check = || {
        let args = ["pr", "view", url, "--json", COOK_TASK_PR_FIELDS].map(str::to_string);
        let pr = parse_pr_view(&GhClient::for_url(url)?.run(&args)?)?;
        match super::closed_cook_pull_request(url, &pr.state, pr.merged_at.as_deref()) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    };
    super::cook_credentials::wait_through_controller_credentials(
        lifecycle,
        run_id,
        homeboy_core::substrate_wait::SUBSTRATE_WAIT_DEADLINE,
        || super::cook_spine::provider_lookup_cancelled(lifecycle, cook_id, run_id),
        |_, _| {},
        check,
        |_| false,
    )
    .map_err(|error| super::cook_pre_execution::with_pre_execution_phase(error, "task_pr_state"))
}
