//! Input errors a Cook recorded as its failure (#20075).
//!
//! An unresolvable base, a pull request that is no longer open, a visible gate
//! that cannot produce a reviewer-safe command, or another Cook that already
//! owns the work fails the same way however often it is
//! replayed. [`recorded_cook_input_error`] is the one classifier of those
//! recorded failures; the recovery planner turns its answer into
//! [`super::CookRecoveryStep::NotRecoverable`] with the operator step that
//! changes the input, instead of offering `recover`.

use homeboy_core::error::posix_quote_arg;
use serde_json::Value;

use crate::agent_task_lifecycle::AgentTaskRunRecord;

use super::cook_admission_key::ADMITTED_COOK_DETAIL;
use crate::agent_task_gate::placement::NON_GIT_GATE_CANDIDATE_DETAIL;

/// Error detail naming the observed GitHub state of a pull request that is
/// not open.
const PULL_REQUEST_STATE_DETAIL: &str = "pull_request_state";

/// Error detail listing the tokens that keep every visible gate from producing
/// a reviewer-safe command (#20235).
pub(super) const REVIEWER_UNSAFE_GATE_DETAIL: &str = "reviewer_unsafe_gate_tokens";

/// Build the refusal when GitHub confirms the PR is no longer open: a merged
/// PR is `pr_already_merged`, a closed one `pr_closed` (#20067).
pub fn closed_cook_pull_request(
    url: &str,
    state: &str,
    merged_at: Option<&str>,
) -> Option<homeboy_core::Error> {
    let merged_at = merged_at.filter(|at| !at.is_empty());
    let (code, observed) = match state {
        "MERGED" => (
            homeboy_core::ErrorCode::PrAlreadyMerged,
            merged_at.map_or_else(|| "merged".to_string(), |at| format!("merged at {at}")),
        ),
        "CLOSED" => (homeboy_core::ErrorCode::PrClosed, "is closed".to_string()),
        _ => return None,
    };
    let number = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let message = format!("PR #{number} {observed}; nothing to cook");
    Some(homeboy_core::Error::new(
        code,
        message.clone(),
        serde_json::json!({
            "field": "task_url",
            "problem": message,
            "id": url,
            PULL_REQUEST_STATE_DETAIL: state,
            "merged_at": merged_at,
        }),
    ))
}

/// A recorded Cook failure caused by its input rather than its execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CookInputError {
    /// The Cook's base (or its pull request's base) cannot be resolved.
    UnresolvableBase {
        problem: String,
        pull_request: Option<String>,
        correction: Option<String>,
    },
    /// The pull request the Cook works on is merged or closed.
    PullRequestNotOpen { pull_request: String, state: String },
    /// Another Cook already owns the same work.
    DuplicateCook { cook_id: String },
    /// No visible gate can produce a reviewer-safe command.
    ReviewerUnsafeGate { rejected_tokens: Vec<String> },
    /// The Lab gate's candidate workspace is not a Git checkout (#20440).
    NonGitGateCandidate { problem: String },
}

impl CookInputError {
    /// Why recovery cannot help, followed by what the operator must change.
    pub(crate) fn reason(&self) -> String {
        let cause = match self {
            Self::UnresolvableBase { problem, .. } => {
                format!("The Cook's base cannot be resolved: {problem}.")
            }
            Self::PullRequestNotOpen {
                pull_request,
                state,
            } => format!(
                "Pull request {pull_request} is {}.",
                state.to_ascii_lowercase()
            ),
            Self::DuplicateCook { cook_id } => {
                format!("Cook `{cook_id}` already owns this work.")
            }
            Self::ReviewerUnsafeGate { rejected_tokens } if rejected_tokens.is_empty() => {
                "The Cook's visible gate command is empty.".to_string()
            }
            Self::ReviewerUnsafeGate { rejected_tokens } => format!(
                "No visible gate can produce a reviewer-safe command; rejected tokens: {}.",
                rejected_tokens.join(", ")
            ),
            Self::NonGitGateCandidate { problem } => {
                format!("The Cook's gate candidate is not a Git checkout: {problem}.")
            }
        };
        let step = match self {
            Self::UnresolvableBase {
                correction: Some(_),
                ..
            } => "Re-run the Cook with the repository's resolvable base.",
            Self::UnresolvableBase {
                pull_request: Some(_),
                ..
            } => "Retarget the pull request to an existing base branch, then re-run the Cook.",
            Self::UnresolvableBase { .. } => "Re-run the Cook with a resolvable `--base`.",
            Self::PullRequestNotOpen { state, .. } if state == "MERGED" => {
                "Review the merged PR and start a new Cook for any follow-up."
            }
            Self::PullRequestNotOpen { .. } => {
                "Reopen it and re-run the Cook, or start a new Cook for the work."
            }
            Self::DuplicateCook { .. } => "Follow that Cook instead of this one.",
            Self::ReviewerUnsafeGate { .. } => {
                "Change the gate to a reviewer-safe command, then start a new Cook."
            }
            Self::NonGitGateCandidate { .. } => {
                "Clone the repository and start a new Cook with `--repo <checkout path>`, or register it as a component."
            }
        };
        format!("Not recoverable: the failure is an input error that `recover` would replay unchanged. {cause} {step}")
    }

    /// The operator command to address the input failure.
    pub(crate) fn operator_step(&self) -> String {
        match self {
            Self::UnresolvableBase {
                correction: Some(command),
                ..
            } => command.clone(),
            Self::UnresolvableBase {
                pull_request: Some(pr),
                ..
            } => format!("gh pr edit {} --base <BRANCH>", posix_quote_arg(pr)),
            Self::UnresolvableBase { .. } => "homeboy agent-task cook --base <BRANCH>".to_string(),
            Self::PullRequestNotOpen {
                pull_request,
                state,
            } if state == "MERGED" => format!("gh pr view {}", posix_quote_arg(pull_request)),
            Self::PullRequestNotOpen { pull_request, .. } => {
                format!("gh pr reopen {}", posix_quote_arg(pull_request))
            }
            Self::DuplicateCook { cook_id } => format!(
                "homeboy agent-task status {} --watch",
                posix_quote_arg(cook_id)
            ),
            Self::ReviewerUnsafeGate { .. } => {
                "homeboy agent-task cook --gate-env NAME=<path> --verify '<command using $NAME>'"
                    .to_string()
            }
            Self::NonGitGateCandidate { .. } => {
                "homeboy agent-task cook --repo <checkout path>".to_string()
            }
        }
    }
}

/// Classify the failure `record` recorded, when it is an input error.
pub(crate) fn recorded_cook_input_error(record: &AgentTaskRunRecord) -> Option<CookInputError> {
    if record.state() != homeboy_lifecycle_contract::RunExecutionState::Failed {
        return None;
    }
    recorded_errors(record).find_map(|(code, details)| classify(code, details))
}

/// The structured errors a failed Cook record carries: its pre-execution
/// failure and its execution-step (admission) failure.
fn recorded_errors(record: &AgentTaskRunRecord) -> impl Iterator<Item = (&str, &Value)> {
    let pre_execution = &record.metadata["pre_execution_failure"];
    static NO_FAILURE: Value = Value::Null;
    let step = record.execution_step_failure().unwrap_or(&NO_FAILURE);
    let step_diagnostic = &step["diagnostic"];
    [
        (&pre_execution["error_code"], &pre_execution["details"]),
        (&step["code"], &step["details"]),
        (&step_diagnostic["code"], &step_diagnostic["details"]),
        (&step_diagnostic["code"], &step_diagnostic["data"]),
    ]
    .into_iter()
    .filter_map(|(code, details)| Some((code.as_str()?, details)).filter(|_| details.is_object()))
}

pub(super) fn classify(code: &str, details: &Value) -> Option<CookInputError> {
    let owner = details[ADMITTED_COOK_DETAIL]["cook_id"]
        .as_str()
        .or_else(|| {
            (details["queue_state"] == "duplicate_cook_admission_refused")
                .then(|| details["cook_id"].as_str())
                .flatten()
        });
    if let Some(cook_id) = owner {
        return Some(CookInputError::DuplicateCook {
            cook_id: cook_id.to_string(),
        });
    }
    if let (Some(state), Some(pr)) = (
        details[PULL_REQUEST_STATE_DETAIL].as_str(),
        details["id"].as_str(),
    ) {
        if matches!(state, "MERGED" | "CLOSED") {
            return Some(CookInputError::PullRequestNotOpen {
                pull_request: pr.to_string(),
                state: state.to_string(),
            });
        }
    }
    if code != homeboy_core::ErrorCode::ValidationInvalidArgument.as_str() {
        return None;
    }
    // The Lab gate transport wraps the refusal, keeping its cause under
    // `diagnostic`; either shape is the same admission error.
    let non_git = [details, &details["diagnostic"]["details"]]
        .into_iter()
        .find(|details| details.get(NON_GIT_GATE_CANDIDATE_DETAIL).is_some());
    if let Some(non_git) = non_git {
        return Some(CookInputError::NonGitGateCandidate {
            problem: non_git["problem"]
                .as_str()
                .unwrap_or("Lab gates materialize only Git candidates")
                .to_string(),
        });
    }
    if details.get(REVIEWER_UNSAFE_GATE_DETAIL).is_some() {
        return Some(CookInputError::ReviewerUnsafeGate {
            rejected_tokens: details[REVIEWER_UNSAFE_GATE_DETAIL]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
        });
    }
    let problem = details["problem"].as_str().unwrap_or("base is unavailable");
    let base_error = match details["field"].as_str() {
        Some("base") => problem.starts_with("resolved Cook base "),
        Some("base_ref") => {
            problem.starts_with("could not resolve declared base ")
                || (problem.starts_with("declared base ")
                    && problem.contains("was not found on origin"))
        }
        Some("task_url") => problem.contains("base/head refs"),
        _ => false,
    };
    base_error.then(|| CookInputError::UnresolvableBase {
        problem: problem.to_string(),
        pull_request: details["pull_request"]
            .as_str()
            .or_else(|| details["id"].as_str())
            .filter(|id| super::is_github_pull_request_url(id))
            .map(str::to_string),
        correction: details["correction_argv"].as_array().map(|argv| {
            argv.iter()
                .filter_map(Value::as_str)
                .map(posix_quote_arg)
                .collect::<Vec<_>>()
                .join(" ")
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #20440: a Lab gate refusing a non-Git candidate replays identically, so
    /// recovery reads it as an input error in both the direct shape and the
    /// shape the Lab gate transport wraps it in, instead of offering `recover`.
    #[test]
    fn non_git_gate_candidate_is_a_non_recoverable_input_error() {
        let candidate = crate::agent_task_promotion::AgentTaskPromotionCandidate::NonGit {
            disposition: "not_a_git_worktree".to_string(),
        };
        let direct = crate::agent_task_gate::placement::non_git_gate_candidate(
            &candidate,
            Some(std::path::Path::new("/tmp/not-a-checkout")),
        );
        let wrapped = serde_json::json!({
            "stage": null,
            "diagnostic": {"code": direct.code.as_str(), "details": direct.details.clone()},
        });
        for details in [&direct.details, &wrapped] {
            let input = classify(direct.code.as_str(), details).expect("input error");
            assert!(matches!(input, CookInputError::NonGitGateCandidate { .. }));
            assert!(input.reason().starts_with("Not recoverable"));
            assert!(input.reason().contains("/tmp/not-a-checkout"));
            assert!(input.operator_step().contains("--repo <checkout path>"));
        }
        let step = super::super::CookRecoveryStep::not_recoverable(
            &classify(direct.code.as_str(), &direct.details).unwrap(),
        );
        assert!(step.action_name().is_none());
    }
}
