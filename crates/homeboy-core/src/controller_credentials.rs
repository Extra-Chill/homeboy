//! Controller credential failures are environment failures, not runner
//! admission refusals or candidate failures. Use this only around operations
//! whose credentials are resolved on the controller.

use std::time::Duration;

use crate::{Error, Result};

pub const BLOCKED_PHASE: &str = "blocked_credentials";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControllerCredential {
    GitHubCli,
    GitHubApp,
    Keychain,
    Git,
}

impl ControllerCredential {
    pub fn for_error(error: &Error) -> Option<Self> {
        Self::classify(&error.message)
            .or_else(|| Self::classify(&error.attributed_message()))
            .or_else(|| {
                error
                    .source
                    .as_deref()?
                    .downcast_ref::<Error>()
                    .and_then(Self::for_error)
            })
    }

    fn classify(message: &str) -> Option<Self> {
        let text = message.to_ascii_lowercase();
        if text.contains("rate limit") {
            return None;
        }
        if text.contains("keychain error:")
            || (text.contains("keychain") && (text.contains("failed") || text.contains("locked")))
        {
            Some(Self::Keychain)
        } else if text.contains("github app authentication failed") {
            Some(Self::GitHubApp)
        } else if [
            "http 401",
            "http 403",
            "bad credentials",
            "`gh` is not authenticated",
            "gh auth login",
            "resolve github token",
            "resolve github auth token",
            "resolve gh token",
            "github token resolution",
            "gh auth token failed",
            "gh_token environment variable",
            "no github authentication token is available",
        ]
        .iter()
        .any(|needle| text.contains(needle))
        {
            Some(Self::GitHubCli)
        } else if matches!(
            crate::git::classify_git_push_failure(message),
            crate::git::GitPushTransportClass::AuthRejected
                | crate::git::GitPushTransportClass::SshAgentRefused
                | crate::git::GitPushTransportClass::SshAgentUnavailable
        ) {
            Some(Self::Git)
        } else {
            None
        }
    }

    fn label_and_repair(self) -> (&'static str, &'static str) {
        match self {
            Self::GitHubCli => ("GitHub CLI", "`gh auth login` or refresh `GH_TOKEN`"),
            Self::GitHubApp => ("GitHub App token", "repair the GitHub App configuration"),
            Self::Keychain => ("keychain", "unlock or repair the OS keychain"),
            Self::Git => (
                "Git remote",
                "restore the SSH agent or HTTPS credential helper",
            ),
        }
    }

    fn normalize(self, mut error: Error) -> Error {
        if is_blocked(&error) {
            return error;
        }
        let (label, repair) = self.label_and_repair();
        let reason: String = crate::redaction::redact_string(&error.message)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(240)
            .collect();
        error.message = format!(
            "credentials broken on controller: {label} ({reason}); run `gh auth status` / {repair}"
        );
        if !error.details.is_object() {
            error.details = serde_json::json!({});
        }
        error.details["controller_credential"] = serde_json::json!(label);
        error
    }
}

/// Repeat the credential-dependent operation itself so the re-probe checks the
/// same credential, repository and permissions. Call only at replay-safe
/// boundaries. Other waitable errors remain the caller's decision.
pub fn wait_through<T>(
    label: &str,
    deadline: Duration,
    cancelled: impl Fn() -> bool,
    on_wait: impl FnMut(&Error, Duration),
    mut attempt: impl FnMut() -> Result<T>,
    other_wait: impl Fn(&Error) -> bool,
) -> Result<T> {
    crate::substrate_wait::wait_through_if(
        label,
        deadline,
        cancelled,
        on_wait,
        || attempt().map_err(describe_failure),
        |error| is_blocked(error) || other_wait(error),
    )
}

pub fn describe_failure(error: Error) -> Error {
    match ControllerCredential::for_error(&error) {
        Some(credential) => {
            crate::git::release_download::invalidate_github_auth_tokens();
            credential.normalize(error)
        }
        None => error,
    }
}

pub fn is_blocked(error: &Error) -> bool {
    error.details["controller_credential"].is_string()
}
