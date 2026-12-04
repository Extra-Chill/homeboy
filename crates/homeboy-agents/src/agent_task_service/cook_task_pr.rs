//! Live admission policy for a Cook whose task is a GitHub pull request.

use homeboy_core::git::{parse_pr_view, GhClient, PrViewRecord};
use homeboy_core::{Error, ErrorCode, Result};
use serde_json::json;

use crate::agent_task_schedule::AgentTaskPlan;

/// The destination lookup already reads the PR, so it checks the same state
/// without making a separate admission request.
pub const COOK_TASK_PR_FIELDS: &str = "number,state,mergedAt,baseRefName,headRefName";

pub fn require_cook_task_pr_open(url: &str, pr: &PrViewRecord) -> Result<()> {
    let number = pr.number;
    let (code, state) = match pr.state.as_str() {
        "OPEN" => return Ok(()),
        "MERGED" => (
            ErrorCode::PrAlreadyMerged,
            match pr.merged_at.as_deref().filter(|at| !at.is_empty()) {
                Some(at) => format!("merged at {at}"),
                None => "merged".into(),
            },
        ),
        "CLOSED" => (ErrorCode::PrClosed, "is closed".into()),
        _ => {
            return Err(Error::internal_json(
                "PR lookup returned no recognized state",
                Some(url.into()),
            ))
        }
    };
    Err(Error::new(
        code,
        format!("PR #{number} {state}; nothing to cook"),
        json!({"task_url": url, "number": number, "merged_at": pr.merged_at}),
    ))
}

/// Use the task identity in the plan, never the destination branch or the
/// frozen prompt snapshot. A PR can close while the Cook is queued.
pub(super) fn recheck_cook_task_pr(plan: &AgentTaskPlan) -> Result<()> {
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
        let raw = GhClient::for_url(url)?.run(&args)?;
        require_cook_task_pr_open(url, &parse_pr_view(&raw)?)
    };
    check().map_err(|error| {
        super::cook_pre_execution::with_pre_execution_phase(error, "task_pr_state")
    })
}
