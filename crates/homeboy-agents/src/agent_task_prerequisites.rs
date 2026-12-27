//! Cook prerequisites (`agent-task cook --after <ref>`, #20593).
//!
//! A Cook may name work that must land before it starts: a pull request that
//! must merge, an issue that must close as completed, or a Homeboy run/Cook
//! that must succeed. The Cook is admitted at once with its durable id and
//! waits in its supervising step, before it resolves its base or asks for any
//! capacity, so when it starts it builds on the current base tip.
//!
//! This module is the one owner of three decisions:
//! - what a `--after` reference means ([`CookPrerequisite::parse`]);
//! - whether one prerequisite is satisfied, pending, or failed terminally
//!   ([`PrerequisiteResolver`], with GitHub as the first provider behind it);
//! - the durable wait state `status` reports ([`CookPrerequisiteWait`]).

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::agent_task_lifecycle::{AgentTaskLifecycleStore, AgentTaskRunRecord, CookRunState};
use homeboy_core::{Error, Result};
use homeboy_lifecycle_contract::RunExecutionState;

pub const COOK_PREREQUISITES_SCHEMA: &str = "homeboy/agent-task-cook-prerequisites/v1";

/// Default interval between prerequisite checks.
pub const DEFAULT_PREREQUISITE_POLL: Duration = Duration::from_secs(60);

/// Operator/test override for the poll interval, in seconds.
pub const PREREQUISITE_POLL_SECONDS_ENV: &str = "HOMEBOY_COOK_PREREQUISITE_POLL_SECONDS";

const PREREQUISITES_FILE: &str = "prerequisites.json";

/// One `--after` reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CookPrerequisite {
    /// Satisfied when the pull request merges; failed when it closes unmerged.
    PullRequest { url: String },
    /// Satisfied when the issue closes as completed; failed when it closes
    /// for any other reason (not planned, duplicate).
    Issue { url: String },
    /// Satisfied when the Homeboy run or Cook succeeds; failed when it stops
    /// any other way.
    Run { id: String },
}

impl CookPrerequisite {
    /// Parse one reference: a GitHub pull request or issue URL, or a Homeboy
    /// run/Cook id.
    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("prerequisite reference must not be empty".to_string());
        }
        if let Some(rest) = raw
            .strip_prefix("https://")
            .or_else(|| raw.strip_prefix("http://"))
        {
            let path = rest.split(['?', '#']).next().unwrap_or_default();
            let parts: Vec<&str> = path.split('/').collect();
            if let [host, owner, repo, kind, number, ..] = parts.as_slice() {
                let valid = !host.is_empty()
                    && !owner.is_empty()
                    && !repo.is_empty()
                    && !number.is_empty()
                    && number.bytes().all(|byte| byte.is_ascii_digit());
                let url = format!("https://{host}/{owner}/{repo}/{kind}/{number}");
                match *kind {
                    "pull" if valid => return Ok(Self::PullRequest { url }),
                    "issues" if valid => return Ok(Self::Issue { url }),
                    _ => {}
                }
            }
            return Err(format!(
                "`{raw}` is not a pull request or issue URL (expected https://<host>/<owner>/<repo>/pull/<n> or /issues/<n>)"
            ));
        }
        if raw.contains("://") || raw.chars().any(char::is_whitespace) || raw.contains('/') {
            return Err(format!(
                "`{raw}` is neither a pull request URL, an issue URL, nor a Homeboy run or Cook id"
            ));
        }
        Ok(Self::Run {
            id: raw.to_string(),
        })
    }

    /// The reference as the operator wrote it, normalized.
    pub fn reference(&self) -> &str {
        match self {
            Self::PullRequest { url } | Self::Issue { url } => url,
            Self::Run { id } => id,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::PullRequest { .. } => "pull_request",
            Self::Issue { .. } => "issue",
            Self::Run { .. } => "run",
        }
    }
}

impl std::str::FromStr for CookPrerequisite {
    type Err = String;

    fn from_str(raw: &str) -> std::result::Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

/// One prerequisite's current standing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrerequisiteStatus {
    Satisfied(String),
    Pending(String),
    /// Terminal: the prerequisite can no longer be satisfied.
    Failed(String),
}

/// Answers whether one prerequisite is satisfied. Providers live behind this
/// interface; GitHub is the first.
pub trait PrerequisiteResolver {
    fn resolve(&self, prerequisite: &CookPrerequisite) -> PrerequisiteStatus;
}

/// The production resolver: Homeboy runs from the lifecycle store, pull
/// requests and issues from GitHub.
pub struct DefaultPrerequisiteResolver {
    store: AgentTaskLifecycleStore,
}

impl DefaultPrerequisiteResolver {
    pub fn new(store: AgentTaskLifecycleStore) -> Self {
        Self { store }
    }
}

impl PrerequisiteResolver for DefaultPrerequisiteResolver {
    fn resolve(&self, prerequisite: &CookPrerequisite) -> PrerequisiteStatus {
        match prerequisite {
            CookPrerequisite::Run { id } => {
                let record = self
                    .store
                    .read_cook_status_record(id)
                    .map(|(record, _)| record)
                    .or_else(|_| self.store.read_record_bounded(id))
                    .ok();
                run_status(id, record.as_ref())
            }
            CookPrerequisite::PullRequest { url } => {
                match github_view(url, &["pr", "view", url, "--json", "state,mergedAt"]) {
                    Ok(view) => pull_request_status(
                        view["state"].as_str().unwrap_or_default(),
                        view["mergedAt"].as_str(),
                    ),
                    Err(error) => PrerequisiteStatus::Pending(format!("check failed: {error}")),
                }
            }
            CookPrerequisite::Issue { url } => {
                match github_view(url, &["issue", "view", url, "--json", "state,stateReason"]) {
                    Ok(view) => issue_status(
                        view["state"].as_str().unwrap_or_default(),
                        view["stateReason"].as_str(),
                    ),
                    Err(error) => PrerequisiteStatus::Pending(format!("check failed: {error}")),
                }
            }
        }
    }
}

fn github_view(url: &str, args: &[&str]) -> Result<serde_json::Value> {
    let output = homeboy_core::git::GhClient::for_url(url)?.output(args)?;
    if !output.status.success() {
        return Err(Error::internal_unexpected(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| Error::internal_json(error.to_string(), Some(url.to_string())))
}

/// A pull request's standing from its `gh pr view` state.
pub fn pull_request_status(state: &str, merged_at: Option<&str>) -> PrerequisiteStatus {
    match state.to_ascii_uppercase().as_str() {
        "MERGED" => PrerequisiteStatus::Satisfied("merged".to_string()),
        _ if merged_at.is_some_and(|at| !at.is_empty()) => {
            PrerequisiteStatus::Satisfied("merged".to_string())
        }
        "CLOSED" => PrerequisiteStatus::Failed("pull request closed without merging".to_string()),
        other => PrerequisiteStatus::Pending(format!(
            "pull request is {}",
            if other.is_empty() { "open" } else { state }.to_ascii_lowercase()
        )),
    }
}

/// An issue's standing from its `gh issue view` state and close reason.
pub fn issue_status(state: &str, state_reason: Option<&str>) -> PrerequisiteStatus {
    if !state.eq_ignore_ascii_case("CLOSED") {
        return PrerequisiteStatus::Pending("issue is open".to_string());
    }
    match state_reason.map(str::to_ascii_uppercase).as_deref() {
        None | Some("") | Some("COMPLETED") => {
            PrerequisiteStatus::Satisfied("closed as completed".to_string())
        }
        Some(reason) => PrerequisiteStatus::Failed(format!(
            "issue closed as {}",
            reason.to_ascii_lowercase().replace('_', " ")
        )),
    }
}

/// A Homeboy run's or Cook's standing from its current record.
pub fn run_status(id: &str, record: Option<&AgentTaskRunRecord>) -> PrerequisiteStatus {
    let Some(record) = record else {
        return PrerequisiteStatus::Failed(format!("no Homeboy run or Cook named `{id}`"));
    };
    let state = CookRunState::of(record);
    if state.is_provisional() || !record.state().is_terminal() {
        return PrerequisiteStatus::Pending(format!("run is {}", state.status));
    }
    if record.state() == RunExecutionState::Succeeded && state.unsettled_success.is_none() {
        return PrerequisiteStatus::Satisfied("run succeeded".to_string());
    }
    PrerequisiteStatus::Failed(format!("run ended {}", state.status))
}

/// Where a Cook's prerequisite wait stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrerequisiteWaitState {
    Waiting,
    Satisfied,
    Blocked,
}

/// One prerequisite as the wait last observed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrerequisiteCheck {
    pub reference: String,
    pub kind: String,
    /// `satisfied`, `pending`, or `failed`.
    pub status: String,
    pub detail: String,
}

/// The durable wait state of one Cook's prerequisites, read by `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookPrerequisiteWait {
    pub schema: String,
    pub cook_id: String,
    pub state: PrerequisiteWaitState,
    pub prerequisites: Vec<PrerequisiteCheck>,
    /// References not yet satisfied.
    pub unmet: Vec<String>,
    /// Why the Cook is blocked, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub since: String,
    pub checked_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
}

impl CookPrerequisiteWait {
    /// One line naming why the Cook has not started, or why it stopped.
    pub fn describe(&self) -> String {
        match self.state {
            PrerequisiteWaitState::Waiting => {
                format!("waiting for prerequisites: {}", self.unmet.join(", "))
            }
            PrerequisiteWaitState::Satisfied => "prerequisites satisfied".to_string(),
            PrerequisiteWaitState::Blocked => format!(
                "blocked: {}",
                self.reason.as_deref().unwrap_or("a prerequisite failed")
            ),
        }
    }
}

/// How a prerequisite wait polls and when it gives up.
#[derive(Debug, Clone, Copy)]
pub struct PrerequisiteWaitPolicy {
    pub poll: Duration,
    pub timeout: Option<Duration>,
}

impl PrerequisiteWaitPolicy {
    /// The poll interval from [`PREREQUISITE_POLL_SECONDS_ENV`] or the default.
    pub fn from_environment(timeout_seconds: Option<u64>) -> Self {
        let poll = std::env::var(PREREQUISITE_POLL_SECONDS_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_PREREQUISITE_POLL);
        Self {
            poll,
            timeout: timeout_seconds.map(Duration::from_secs),
        }
    }
}

/// How a prerequisite wait ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrerequisiteWaitOutcome {
    Satisfied,
    Blocked(String),
}

/// The persisted wait state of `cook_id`, when it declared prerequisites.
pub fn read_cook_prerequisites(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Option<CookPrerequisiteWait> {
    let raw = std::fs::read_to_string(store.cook_dir(cook_id).join(PREREQUISITES_FILE)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_cook_prerequisites(
    store: &AgentTaskLifecycleStore,
    wait: &CookPrerequisiteWait,
) -> Result<()> {
    homeboy_engine_primitives::local_files::write_json_file_owner_only(
        &store.cook_dir(&wait.cook_id).join(PREREQUISITES_FILE),
        wait,
    )
}

/// Wait until every prerequisite is satisfied, one fails terminally, or the
/// policy's timeout passes. Every check is persisted so `status` names the
/// unmet prerequisites while the Cook waits. `sleep` is the pause between
/// checks.
pub fn wait_for_prerequisites(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    prerequisites: &[CookPrerequisite],
    resolver: &dyn PrerequisiteResolver,
    policy: PrerequisiteWaitPolicy,
    sleep: &mut dyn FnMut(Duration),
) -> Result<PrerequisiteWaitOutcome> {
    let started = Instant::now();
    let since = chrono::Utc::now().to_rfc3339();
    loop {
        let mut checks = Vec::with_capacity(prerequisites.len());
        let mut unmet = Vec::new();
        let mut failure = None;
        for prerequisite in prerequisites {
            let (status, detail) = match resolver.resolve(prerequisite) {
                PrerequisiteStatus::Satisfied(detail) => ("satisfied", detail),
                PrerequisiteStatus::Pending(detail) => {
                    unmet.push(prerequisite.reference().to_string());
                    ("pending", detail)
                }
                PrerequisiteStatus::Failed(detail) => {
                    unmet.push(prerequisite.reference().to_string());
                    failure.get_or_insert_with(|| {
                        format!("prerequisite {} failed: {detail}", prerequisite.reference())
                    });
                    ("failed", detail)
                }
            };
            checks.push(PrerequisiteCheck {
                reference: prerequisite.reference().to_string(),
                kind: prerequisite.kind().to_string(),
                status: status.to_string(),
                detail,
            });
        }
        if failure.is_none() && !unmet.is_empty() {
            if let Some(timeout) = policy.timeout {
                if started.elapsed() >= timeout {
                    failure = Some(format!(
                        "prerequisites not satisfied within {}s: {}",
                        timeout.as_secs(),
                        unmet.join(", ")
                    ));
                }
            }
        }
        let state = if failure.is_some() {
            PrerequisiteWaitState::Blocked
        } else if unmet.is_empty() {
            PrerequisiteWaitState::Satisfied
        } else {
            PrerequisiteWaitState::Waiting
        };
        write_cook_prerequisites(
            store,
            &CookPrerequisiteWait {
                schema: COOK_PREREQUISITES_SCHEMA.to_string(),
                cook_id: cook_id.to_string(),
                state,
                prerequisites: checks,
                unmet,
                reason: failure.clone(),
                since: since.clone(),
                checked_at: chrono::Utc::now().to_rfc3339(),
                timeout_seconds: policy.timeout.map(|timeout| timeout.as_secs()),
            },
        )?;
        match state {
            PrerequisiteWaitState::Satisfied => return Ok(PrerequisiteWaitOutcome::Satisfied),
            PrerequisiteWaitState::Blocked => {
                return Ok(PrerequisiteWaitOutcome::Blocked(
                    failure.expect("blocked wait names its failure"),
                ))
            }
            PrerequisiteWaitState::Waiting => sleep(policy.poll),
        }
    }
}

#[cfg(test)]
#[path = "agent_task_prerequisites_tests.rs"]
mod tests;
