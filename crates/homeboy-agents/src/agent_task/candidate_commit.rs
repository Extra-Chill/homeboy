//! The author and message a Cook candidate commit is written under.
//!
//! The controller resolves them once, in the destination checkout, and the
//! durable task request carries them to wherever harvest runs (a Lab runner
//! included), so a candidate published outside Homeboy needs no rewrite.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Identity used only when the destination checkout configures none.
const FALLBACK_NAME: &str = "Homeboy";
const FALLBACK_EMAIL: &str = "homeboy@localhost";
/// Subject used only when the task names neither a goal nor a titled tracker.
const FALLBACK_MESSAGE: &str = "homeboy: cook candidate";
/// A goal line longer than this reads as a prompt, not a subject.
const MAX_SUBJECT_CHARS: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskCandidateCommit {
    pub author_name: String,
    pub author_email: String,
    pub message: String,
    /// The operator's `--commit-message` supplied `message`; publication keeps
    /// it, so the agent's title never replaces it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit_message: bool,
}

impl Default for AgentTaskCandidateCommit {
    fn default() -> Self {
        Self::from_parts(None, None, None)
    }
}

impl AgentTaskCandidateCommit {
    /// The configured `user.name`/`user.email` of `checkout` and a subject
    /// derived from the task: an explicit commit message, the goal's
    /// headline, then the task URL's tracker title.
    pub fn resolve(
        checkout: &Path,
        explicit_message: Option<&str>,
        goal: Option<&str>,
        task_url: Option<&str>,
    ) -> Self {
        let explicit = explicit_message
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(str::to_string);
        let explicit_message = explicit.is_some();
        let message = explicit
            .or_else(|| goal.and_then(goal_headline).map(str::to_string))
            .or_else(|| task_url.and_then(tracker_issue_title));
        Self {
            explicit_message,
            ..Self::from_parts(
                git_config(checkout, "user.name"),
                git_config(checkout, "user.email"),
                message,
            )
        }
    }

    /// The commit a harvested attempt is written under. Publication titles the
    /// commit with the agent's review-form title when the title policy accepts
    /// it, so the candidate takes the same subject and is publishable as-is
    /// (#19717). An explicit `--commit-message` still wins, as it does there.
    pub fn for_review_form(
        &self,
        outputs: &serde_json::Value,
        title_policy: crate::agent_task_review_dossier::PrTitlePolicy,
    ) -> Self {
        let form =
            crate::agent_task_review_dossier::AiFilledReviewForm::from_outcome_outputs(outputs)
                .ok()
                .flatten();
        let title = form
            .as_ref()
            .and_then(|form| form.specific_title())
            .filter(|title| !self.explicit_message && title_policy.accepts(title));
        Self {
            message: title.map_or_else(|| self.message.clone(), str::to_string),
            ..self.clone()
        }
    }

    /// A configured identity needs both a name and an email; otherwise the
    /// commit keeps Homeboy's own identity.
    pub fn from_parts(
        name: Option<String>,
        email: Option<String>,
        message: Option<String>,
    ) -> Self {
        let (author_name, author_email) = match (name, email) {
            (Some(name), Some(email)) => (name, email),
            _ => (FALLBACK_NAME.to_string(), FALLBACK_EMAIL.to_string()),
        };
        Self {
            author_name,
            author_email,
            explicit_message: false,
            message: message
                .map(|message| message.trim().to_string())
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| FALLBACK_MESSAGE.to_string()),
        }
    }

    /// Author and committer environment for `git commit-tree`.
    pub fn identity_env(&self) -> [(&'static str, &str); 4] {
        [
            ("GIT_AUTHOR_NAME", self.author_name.as_str()),
            ("GIT_AUTHOR_EMAIL", self.author_email.as_str()),
            ("GIT_COMMITTER_NAME", self.author_name.as_str()),
            ("GIT_COMMITTER_EMAIL", self.author_email.as_str()),
        ]
    }
}

/// The goal's first non-empty line, stripped of Markdown heading marks, when it
/// is short enough to read as a title. A `--goal` is often a full prompt.
pub fn goal_headline(goal: &str) -> Option<&str> {
    goal.lines()
        .map(|line| line.trim().trim_start_matches('#').trim())
        .find(|line| !line.is_empty())
        .filter(|line| line.chars().count() <= MAX_SUBJECT_CHARS)
}

/// The tracker title of a task URL. A tracker outage yields `None`; it never
/// blocks the caller.
pub fn tracker_issue_title(url: &str) -> Option<String> {
    let output = homeboy_core::git::GhClient::for_url(url)
        .ok()?
        .output(&["issue", "view", url, "--json", "title"])
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    value["title"]
        .as_str()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_owned)
}

fn git_config(checkout: &Path, key: &str) -> Option<String> {
    let output = homeboy_core::git::run_git_output(
        checkout,
        &["config", "--get", key],
        "read candidate commit config",
    )
    .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_falls_back_only_when_unconfigured() {
        let fallback = AgentTaskCandidateCommit::from_parts(Some("Op".into()), None, None);
        assert_eq!(fallback.author_name, FALLBACK_NAME);
        assert_eq!(fallback.author_email, FALLBACK_EMAIL);
        assert_eq!(fallback.message, FALLBACK_MESSAGE);
        let configured = AgentTaskCandidateCommit::from_parts(
            Some("Op".into()),
            Some("op@example.test".into()),
            Some("  fix: thing  ".into()),
        );
        assert_eq!(configured.author_name, "Op");
        assert_eq!(configured.author_email, "op@example.test");
        assert_eq!(configured.message, "fix: thing");
    }

    #[test]
    fn message_prefers_explicit_then_goal_headline() {
        let dir = tempfile::tempdir().unwrap();
        let explicit = AgentTaskCandidateCommit::resolve(
            dir.path(),
            Some("fix: explicit"),
            Some("# Goal"),
            None,
        );
        assert_eq!(explicit.message, "fix: explicit");
        let goal =
            AgentTaskCandidateCommit::resolve(dir.path(), None, Some("# Goal\n\nbody"), None);
        assert_eq!(goal.message, "Goal");
        let long = "x".repeat(MAX_SUBJECT_CHARS + 1);
        assert_eq!(
            AgentTaskCandidateCommit::resolve(dir.path(), None, Some(&long), None).message,
            FALLBACK_MESSAGE
        );
    }
}
