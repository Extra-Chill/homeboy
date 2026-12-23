//! Whether a Cook's tracked work was already resolved elsewhere (#15984).
//!
//! A Cook can reach a failed terminal long after its issue was fixed by other
//! means: an operator merges the same change by hand while the controller is
//! still promoting the candidate. Paging the operator about that Cook is noise —
//! the work it was asked to do is done. The tracker is the authority on that,
//! so a needs-attention announcement first asks it, and so does the Cook
//! attempt loop before it admits another attempt (#20209).
//!
//! The probe fails open. Anything short of a definite "closed as completed"
//! (issue) or "merged or closed" (pull request) answer — no recipe, no GitHub issue ref, `gh` missing, unauthenticated,
//! slow, or malformed output — leaves the announcement exactly as it was.

use serde_json::Value;
use std::time::Duration;

/// Upper bound on one tracker probe. A terminal announcement must not wait on a
/// hung network call.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// A GitHub issue named by a Cook source ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GithubIssueRef {
    pub owner: String,
    pub repo: String,
    pub number: u64,
}

/// Parse `https://github.com/<owner>/<repo>/issues/<number>`.
///
/// Owner and repo are restricted to GitHub's name charset, so the parsed parts
/// are safe to place in a probe command line.
pub(crate) fn github_issue_ref(url: &str) -> Option<GithubIssueRef> {
    github_thread_ref(url, &["issues"])
}

/// Parse a GitHub issue or pull request URL. Both share one comment thread,
/// so a draft PR used as a Cook's tracker receives its notes too.
pub(crate) fn github_issue_or_pull_ref(url: &str) -> Option<GithubIssueRef> {
    github_thread_ref(url, &["issues", "pull"])
}

fn github_thread_ref(url: &str, kinds: &[&str]) -> Option<GithubIssueRef> {
    let path = url.trim().strip_prefix("https://github.com/")?;
    let path = path.split(['#', '?']).next()?.trim_end_matches('/');
    let mut parts = path.split('/');
    let (owner, repo, kind, number) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if !kinds.contains(&kind) || parts.next().is_some() {
        return None;
    }
    let valid = |name: &str| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if !valid(owner) || !valid(repo) {
        return None;
    }
    Some(GithubIssueRef {
        owner: owner.to_string(),
        repo: repo.to_string(),
        number: number.parse().ok()?,
    })
}

/// `gh issue view --json state,stateReason` says the issue is closed as
/// completed. Closed as not planned is not resolution of the work.
pub(super) fn closed_as_completed(view: &Value) -> bool {
    view["state"].as_str() == Some("CLOSED")
        && view["stateReason"]
            .as_str()
            .is_some_and(|reason| reason.eq_ignore_ascii_case("completed"))
}

/// `gh pr view --json state` says the pull request merged or was closed
/// without merging. Either way nothing is left for the Cook to deliver to it
/// (#20239).
pub(super) fn merged_or_closed(view: &Value) -> bool {
    matches!(view["state"].as_str(), Some("MERGED" | "CLOSED"))
}

/// The kind of GitHub thread a tracker names, which decides what resolves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrackerKind {
    /// Resolved when closed as completed.
    Issue,
    /// Resolved when merged or closed.
    PullRequest,
}

/// The tracker that resolves `source_refs`, when every GitHub issue among them
/// is closed as completed and every GitHub pull request is merged or closed. `None` when
/// there is no GitHub thread to ask or any of them is still open, closed
/// without resolution, or unknown.
pub(super) fn resolved_tracker_in(
    source_refs: &[String],
    resolved: impl Fn(&GithubIssueRef, TrackerKind) -> bool,
) -> Option<String> {
    let threads: Vec<(&String, GithubIssueRef, TrackerKind)> = source_refs
        .iter()
        .filter_map(|source| {
            let kind = if github_thread_ref(source, &["pull"]).is_some() {
                TrackerKind::PullRequest
            } else {
                TrackerKind::Issue
            };
            github_issue_or_pull_ref(source).map(|thread| (source, thread, kind))
        })
        .collect();
    let (first, _, _) = threads.first()?;
    threads
        .iter()
        .all(|(_, thread, kind)| resolved(thread, *kind))
        .then(|| (*first).clone())
}

/// Production probe: the Cook's durable recipe names its trackers and the pull
/// request it published, and `gh` answers their state. The Cook's own pull
/// request resolves it alone: once merged or closed, nothing is left to
/// deliver, whatever its issue says (#20363). The one answer to "was this Cook's task resolved
/// outside it" that notifications and the attempt loop both ask (#20209).
pub(crate) fn resolved_tracker(
    store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
) -> Option<String> {
    let recipe = crate::agent_task_service::CookRecipeStore::new(store.roots().clone())
        .load_recipe(cook_id)
        .ok()?;
    let published = crate::agent_task_service::published_cook_pull_request(store, &recipe);
    resolved_tracker_in(published.as_slice(), gh_thread_resolved)
        .or_else(|| resolved_tracker_in(&recipe.source_refs, gh_thread_resolved))
}

fn gh_thread_resolved(thread: &GithubIssueRef, kind: TrackerKind) -> bool {
    let (command, fields, resolved): (&str, &str, fn(&Value) -> bool) = match kind {
        TrackerKind::Issue => ("issue view", "state,stateReason", closed_as_completed),
        TrackerKind::PullRequest => ("pr view", "state", merged_or_closed),
    };
    let command = format!(
        "gh {command} {} -R {}/{} --json {fields}",
        thread.number, thread.owner, thread.repo
    );
    let output = homeboy_core::server::execute_local_command_in_dir_with_timeout(
        &command,
        None,
        None,
        PROBE_TIMEOUT,
    );
    output.success
        && serde_json::from_str::<Value>(&output.stdout).is_ok_and(|view| resolved(&view))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_only_github_issue_urls_with_safe_names() {
        assert_eq!(
            github_issue_ref("https://github.com/Extra-Chill/wp-coding-agents/issues/628"),
            Some(GithubIssueRef {
                owner: "Extra-Chill".into(),
                repo: "wp-coding-agents".into(),
                number: 628,
            })
        );
        assert_eq!(
            github_issue_ref("https://github.com/o/r/issues/7#issuecomment-1")
                .map(|issue| issue.number),
            Some(7)
        );
        for rejected in [
            "https://github.com/o/r/pull/7",
            "https://github.com/o/r/issues/7/timeline",
            "https://github.com/o/r/issues/x",
            "https://github.com/o;rm/r/issues/7",
            "https://example.com/o/r/issues/7",
            "fix the bug",
        ] {
            assert_eq!(github_issue_ref(rejected), None, "{rejected}");
        }
    }

    #[test]
    fn only_closed_as_completed_counts_as_resolution() {
        assert!(closed_as_completed(
            &json!({"state": "CLOSED", "stateReason": "COMPLETED"})
        ));
        assert!(!closed_as_completed(
            &json!({"state": "CLOSED", "stateReason": "NOT_PLANNED"})
        ));
        assert!(!closed_as_completed(
            &json!({"state": "OPEN", "stateReason": ""})
        ));
        assert!(!closed_as_completed(&json!({})));
    }

    #[test]
    fn every_tracked_issue_must_be_resolved() {
        let refs = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let a = "https://github.com/o/r/issues/1";
        let b = "https://github.com/o/r/issues/2";
        let pr = "https://github.com/o/r/pull/3";

        assert_eq!(
            resolved_tracker_in(&refs(&[a, "notes.md"]), |_, _| true),
            Some(a.to_string())
        );
        assert_eq!(
            resolved_tracker_in(&refs(&[a, b]), |issue, _| issue.number == 1),
            None
        );
        // A pull request tracker is asked whether it merged.
        assert_eq!(
            resolved_tracker_in(&refs(&[pr]), |_, kind| kind == TrackerKind::PullRequest),
            Some(pr.to_string())
        );
        assert_eq!(resolved_tracker_in(&refs(&["notes.md"]), |_, _| true), None);
        assert_eq!(resolved_tracker_in(&[], |_, _| true), None);
    }

    #[test]
    fn a_merged_or_closed_pull_request_counts_as_resolution() {
        assert!(merged_or_closed(&json!({"state": "MERGED"})));
        assert!(merged_or_closed(&json!({"state": "CLOSED"})));
        assert!(!merged_or_closed(&json!({"state": "OPEN"})));
    }
}
