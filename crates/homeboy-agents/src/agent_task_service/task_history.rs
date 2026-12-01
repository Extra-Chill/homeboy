//! `agent-task history --task-url`: every Cook and attempt for one task, read
//! from the durable run store rather than tracker comments (#18451).

use super::{
    decode_page_cursor, discovery_identity, discovery_task_source, encode_page_cursor,
    is_fixture_runner_record, AgentTaskDiscoveryPageScope, AgentTaskDiscoverySearchStatus,
    FILTERED_DISCOVERY_PHYSICAL_LIMIT, MAX_AGENT_TASK_DISCOVERY_PAGE_LIMIT,
};
use crate::agent_task_lifecycle::{
    AgentTaskLifecycleStore, AgentTaskRunRecord, CookTerminalOutcome,
};
use crate::agent_task_service::{CookDelivery, CookRecipeStore};
use homeboy_core::observation::RunCursor;
use homeboy_core::{Error, Result};
use serde_json::Value;

pub const AGENT_TASK_HISTORY_SCHEMA: &str = "homeboy/agent-task-history/v1";
const HISTORY_SUMMARY_MAX_CHARS: usize = 280;

/// One bounded page of a task's attempt history.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentTaskHistoryOptions {
    pub task_url: String,
    pub limit: usize,
    /// Opaque continuation returned by the previous page.
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentTaskHistoryPage {
    pub schema: &'static str,
    pub task_url: String,
    pub count: usize,
    pub limit: usize,
    /// `complete` means no more matching records; otherwise follow `next_cursor`.
    pub search_status: AgentTaskDiscoverySearchStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Newest first.
    pub entries: Vec<AgentTaskHistoryEntry>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentTaskHistoryEntry {
    pub cook_id: String,
    pub run_id: String,
    /// `cook` for a Cook's own record, `attempt` for a run it owns.
    pub kind: &'static str,
    /// The task URL this run was admitted for: the queried URL, or the PR
    /// a PR-task rework targeted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_url: Option<String>,
    pub admitted_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    pub state: homeboy_lifecycle_contract::RunExecutionState,
    /// The Cook's terminal outcome kind, else its lifecycle state.
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_head_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    pub summary: String,
}

/// A run belongs to a task's history when it was admitted for that task URL
/// or published the PR at that URL, so `--task-url <PR>` returns the Cook
/// that opened the PR and every PR-task rework of it.
pub fn task_history(options: AgentTaskHistoryOptions) -> Result<AgentTaskHistoryPage> {
    let task_url = options.task_url.trim().to_string();
    if task_url.is_empty() {
        return Err(Error::validation_invalid_argument(
            "task_url",
            "must name the task URL whose history is read",
            None,
            None,
        ));
    }
    let scope = AgentTaskDiscoveryPageScope {
        filter: "history".to_string(),
        repo: None,
        workspace: None,
        task_url: Some(task_url.clone()),
        submitted_after: None,
        resolved_submitted_after: None,
        state: None,
        placement: None,
        parent_id: None,
        branch: None,
    };
    let after = options
        .cursor
        .as_deref()
        .map(|cursor| decode_page_cursor(cursor, &scope))
        .transpose()?;
    let limit = options.limit.clamp(1, MAX_AGENT_TASK_DISCOVERY_PAGE_LIMIT);
    let recipes = CookRecipeStore::from_current_data_root()?;
    let mut entries = Vec::new();
    let mut boundary = None;
    let has_more = walk_history(after, |record, cursor| {
        let source = history_task_url(&record, &recipes);
        let is_match = matches_task_url(source.as_deref(), &task_url)
            || matches_task_url(published_pr_url(&record).as_deref(), &task_url)
            || (is_github_pull_request_url(&task_url)
                && is_detached_root(&record)
                && matches_task_url(
                    published_pr_url(&discovery_task_source(&record)).as_deref(),
                    &task_url,
                ));
        if !is_match || is_fixture_runner_record(&record) {
            return false;
        }
        // Probe one extra match so the last page never promises an empty page.
        if entries.len() == limit {
            return true;
        }
        entries.push(history_entry(record, source));
        boundary = Some(cursor);
        false
    })?;
    Ok(AgentTaskHistoryPage {
        schema: AGENT_TASK_HISTORY_SCHEMA,
        task_url,
        count: entries.len(),
        limit,
        search_status: if has_more {
            AgentTaskDiscoverySearchStatus::MatchingLimitReached
        } else {
            AgentTaskDiscoverySearchStatus::Complete
        },
        next_cursor: boundary
            .filter(|_| has_more)
            .map(|key| encode_page_cursor(key, scope)),
        entries,
    })
}

/// Resolve the newest admitted run with a durable publication for the PR.
/// Work that merely targets the PR does not qualify.
pub fn resolve_published_cook_id(pr_url: &str) -> Result<Option<String>> {
    let mut cook = None;
    walk_history(None, |record, _| {
        if matches_task_url(published_pr_url(&record).as_deref(), pr_url)
            && !is_fixture_runner_record(&record)
        {
            cook = Some(cook_id(&record).to_owned());
            return true;
        }
        false
    })?;
    Ok(cook)
}

/// Error detail naming the in-flight Cook that already owns a task URL.
pub const CONCURRENT_TASK_COOK_DETAIL: &str = "concurrent_task_cook";
/// The Cook flag that admits an intentional second Cook for one task URL.
pub const ALLOW_CONCURRENT_TASK_FLAG: &str = "--allow-concurrent-task";

/// The newest in-flight Cook admitted for `task_url`, other than
/// `own_cook_id`. Terminal Cooks, including a `candidate_recoverable` Cook
/// with no live owner, do not count (#19372). When both Cooks name an explicit
/// head branch and the heads differ, they are separate slices of one task and
/// do not conflict (#19715).
pub fn in_flight_cook_for_task_url(
    task_url: &str,
    head: Option<&str>,
    own_cook_id: Option<&str>,
) -> Result<Option<Value>> {
    let query = task_url.trim();
    if query.is_empty() {
        return Ok(None);
    }
    let recipes = CookRecipeStore::from_current_data_root()?;
    let lifecycle = AgentTaskLifecycleStore::from_environment()?;
    let mut seen = std::collections::BTreeSet::new();
    let mut found = None;
    walk_history(None, |record, _| {
        let cook = cook_id(&record).to_owned();
        if own_cook_id == Some(cook.as_str())
            || seen.contains(&cook)
            || is_fixture_runner_record(&record)
            || !same_task_url(history_task_url(&record, &recipes).as_deref(), query)
            || distinct_slice(&recipes, &cook, head)
        {
            return false;
        }
        found = super::super::cook_admission_key::in_flight_cook(&recipes, &lifecycle, &cook);
        seen.insert(cook);
        found.is_some()
    })?;
    Ok(found)
}

/// Whether `cook` pushes to an explicit head branch other than `head`. A Cook
/// without an explicit head may rework the task's linked PR, so it always
/// conflicts.
fn distinct_slice(recipes: &CookRecipeStore, cook: &str, head: Option<&str>) -> bool {
    let Some(head) = head.map(str::trim).filter(|head| !head.is_empty()) else {
        return false;
    };
    recipes
        .load_recipe(cook)
        .ok()
        .and_then(|recipe| recipe.finalization["head"].as_str().map(str::to_string))
        .is_some_and(|existing| existing.trim() != head)
}

/// Refuse a fresh Cook while another Cook for the same task URL and head is
/// in flight. The error names the in-flight Cook and how to follow or cancel it.
pub fn refuse_concurrent_task_cook(
    task_url: &str,
    head: Option<&str>,
    own_cook_id: Option<&str>,
) -> Result<()> {
    let Some(mut existing) = in_flight_cook_for_task_url(task_url, head, own_cook_id)? else {
        return Ok(());
    };
    let cook = existing["cook_id"].as_str().unwrap_or_default().to_string();
    existing["task_url"] = Value::String(task_url.trim().to_string());
    existing["status_command"] = Value::String(format!("homeboy agent-task status {cook}"));
    existing["cancel_command"] = Value::String(format!("homeboy agent-task cancel {cook}"));
    existing["override_flag"] = Value::String(ALLOW_CONCURRENT_TASK_FLAG.to_string());
    let mut error = Error::validation_invalid_argument(
        "task_url",
        format!(
            "Cook `{cook}` is already in flight for this task URL and head; follow it with `homeboy agent-task status {cook}`, cancel it with `homeboy agent-task cancel {cook}`, or pass {ALLOW_CONCURRENT_TASK_FLAG} to admit a second Cook"
        ),
        Some(task_url.trim().to_string()),
        None,
    );
    error.details[CONCURRENT_TASK_COOK_DETAIL] = existing;
    Err(error)
}

/// Task URLs name the same task when their paths match, ignoring query,
/// fragment, trailing slash and case.
fn same_task_url(recorded: Option<&str>, query: &str) -> bool {
    recorded.is_some_and(|recorded| pr_url_path(recorded).eq_ignore_ascii_case(pr_url_path(query)))
}

pub fn is_github_pull_request_url(url: &str) -> bool {
    use crate::agent_task_source_snapshot::{task_source_kind, TaskSourceKind};
    task_source_kind(url) == Some(TaskSourceKind::PullRequest)
}

fn matches_task_url(recorded: Option<&str>, query: &str) -> bool {
    recorded.is_some_and(|recorded| {
        recorded == query
            || (is_github_pull_request_url(query)
                && is_github_pull_request_url(recorded)
                && pr_url_path(recorded).eq_ignore_ascii_case(pr_url_path(query)))
    })
}

fn pr_url_path(url: &str) -> &str {
    url.trim()
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim_end_matches('/')
}

/// Walk physical pages in newest-first order with bounded memory. The visit
/// closure stops the walk at the first match or once a logical page is full.
fn walk_history(
    mut after: Option<RunCursor>,
    mut visit: impl FnMut(AgentTaskRunRecord, RunCursor) -> bool,
) -> Result<bool> {
    let store = AgentTaskLifecycleStore::from_environment()?;
    loop {
        let (rows, _, truncated, next) =
            store.read_record_keyset_page(after, FILTERED_DISCOVERY_PHYSICAL_LIMIT)?;
        for row in rows {
            if visit(row.record, row.cursor) {
                return Ok(true);
            }
        }
        if !truncated {
            return Ok(false);
        }
        after = next;
    }
}

fn cook_id(record: &AgentTaskRunRecord) -> &str {
    record.metadata["cook_id"]
        .as_str()
        .unwrap_or(&record.run_id)
}

/// Only a detached Cook root carries the typed handoff; its attempts do not.
fn is_detached_root(record: &AgentTaskRunRecord) -> bool {
    record.detached_handoff().is_some()
}

fn history_task_url(record: &AgentTaskRunRecord, recipes: &CookRecipeStore) -> Option<String> {
    discovery_identity(record).task_url.or_else(|| {
        // A detached Cook's own plan is a placeholder with no tasks. Follow
        // its indexed attempt for older Cooks without a retained recipe.
        if is_detached_root(record) {
            let attempt = discovery_task_source(record);
            if attempt.run_id != record.run_id {
                if let Some(source) = discovery_identity(&attempt).task_url {
                    return Some(source);
                }
            }
        }
        let recipe = recipes.load_recipe(cook_id(record)).ok()?;
        recipe
            .attempts
            .first()
            .and_then(|attempt| attempt.plan.tasks.first())
            .and_then(|task| {
                task.workspace
                    .task_url
                    .clone()
                    .or_else(|| super::task_source_url(task))
            })
            .or_else(|| recipe.source_refs.first().cloned())
    })
}

fn published_pr_url(record: &AgentTaskRunRecord) -> Option<String> {
    CookDelivery::from_run_metadata(&record.metadata)
        .and_then(|delivery| delivery.publication)
        .filter(|publication| publication.published)
        .and_then(|publication| publication.pr_url)
}

/// Project one durable record using its current execution and delivery facts.
fn history_entry(record: AgentTaskRunRecord, task_url: Option<String>) -> AgentTaskHistoryEntry {
    let projected = discovery_task_source(&record);
    let state = projected.state();
    // A Cook mission record can stay non-terminal while its projected attempt
    // is terminal, so the projection answers when the record does not.
    let terminal = record
        .terminal_outcome()
        .or_else(|| projected.terminal_outcome());
    let outcome = terminal
        .as_ref()
        .and_then(|outcome| serde_json::to_value(outcome).ok())
        .and_then(|outcome| outcome["kind"].as_str().map(str::to_string))
        .or_else(|| {
            serde_json::to_value(state)
                .ok()?
                .as_str()
                .map(str::to_string)
        })
        .unwrap_or_default();
    let failure_class = match &terminal {
        Some(CookTerminalOutcome::Infrastructure { error_code }) => Some(error_code.clone()),
        Some(CookTerminalOutcome::GateRefused { .. })
        | Some(CookTerminalOutcome::Published {
            refused_gate: Some(_),
            ..
        }) => Some("gate_refused".to_string()),
        Some(CookTerminalOutcome::AgentDeclined) => Some("agent_declined".to_string()),
        _ => None,
    };
    let delivery = CookDelivery::from_run_metadata(&record.metadata);
    let failure_message = delivery
        .as_ref()
        .and_then(|delivery| Some(delivery.blocker.as_ref()?.message.clone()))
        .or_else(|| {
            ["cook_controller_failure", "pre_execution_failure"]
                .iter()
                .find_map(|key| record.metadata.pointer(&format!("/{key}/message")))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let pr_url = published_pr_url(&record).or_else(|| published_pr_url(&projected));
    let candidate_head_sha = record
        .candidate
        .as_ref()
        .map(|candidate| candidate.candidate_sha.clone())
        .or_else(|| {
            let delivery = delivery.as_ref()?;
            delivery
                .candidate
                .as_ref()
                .and_then(|candidate| Some(candidate.candidate.as_ref()?.candidate_sha.clone()))
                .or_else(|| delivery.publication.as_ref()?.pushed_sha.clone())
        });
    let summary = match (&terminal, &failure_message, &pr_url) {
        (Some(CookTerminalOutcome::GateRefused { gate }), message, _) => match message {
            Some(message) => format!("{gate} refused: {message}"),
            None => format!("{gate} refused"),
        },
        (_, Some(message), _) => message.clone(),
        (_, None, Some(pr)) => format!("{outcome}: {pr}"),
        _ => outcome.clone(),
    };
    let cook_id = cook_id(&record).to_owned();
    AgentTaskHistoryEntry {
        kind: if cook_id == record.run_id {
            "cook"
        } else {
            "attempt"
        },
        cook_id,
        task_url,
        admitted_at: record.submitted_at.clone(),
        finished_at: record
            .lifecycle
            .execution
            .finished_at
            .clone()
            .or_else(|| projected.lifecycle.execution.finished_at.clone()),
        state,
        outcome,
        failure_class,
        candidate_head_sha,
        pr_url,
        summary: summary.chars().take(HISTORY_SUMMARY_MAX_CHARS).collect(),
        run_id: record.run_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_task_lifecycle::{DetachedAdmission, DetachedHandoff};

    const ROLL_UP: &str = "https://github.com/Extra-Chill/homeboy/issues/19715";

    fn in_flight_slice(cook_id: &str, head: Option<&str>) {
        let request = serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-request/v1",
            "task_id": "task",
            "executor": { "backend": "test" },
            "instructions": "test",
            "workspace": { "task_url": ROLL_UP }
        }))
        .expect("task request");
        let plan = crate::agent_task_service::AgentTaskPlan::new("slice-plan", vec![request]);
        crate::agent_task_lifecycle::submit_plan(&plan, Some(cook_id)).expect("submit");
        CookRecipeStore::from_current_data_root()
            .unwrap()
            .persist_recipe(
                &crate::agent_task_service::cook_recipe::AgentTaskCookRecipe {
                    schema: "homeboy/agent-task-cook-recipe/v1".to_string(),
                    cook_id: cook_id.to_string(),
                    attempts: vec![
                        crate::agent_task_service::cook_recipe::AgentTaskCookRecipeAttempt {
                            attempt: 1,
                            run_id: cook_id.to_string(),
                            plan,
                            lineage: None,
                        },
                    ],
                    promotion_transport: serde_json::json!({}),
                    gate_policy: serde_json::json!({}),
                    retry_budget: serde_json::json!({"max_attempts": 1}),
                    finalization: serde_json::json!({ "head": head }),
                    source_refs: Vec::new(),
                    runtime_generation: homeboy_core::build_identity::current().display,
                    sensitive_mappings: Vec::new(),
                    harvest_context: Default::default(),
                    defaulted_gate_runner: false,
                    preacceptance_fallback: None,
                },
            )
            .expect("persist recipe");
    }

    /// Slices of one roll-up issue on different heads run in parallel; the
    /// same head, or a Cook without an explicit head, still conflicts (#19715).
    #[test]
    fn concurrent_task_cook_is_keyed_on_task_url_and_head() {
        homeboy_core::test_support::with_isolated_home(|_| {
            in_flight_slice("slice-a", Some("slice/a"));
            refuse_concurrent_task_cook(ROLL_UP, Some("slice/b"), None)
                .expect("a different head is a separate slice");
            let error = refuse_concurrent_task_cook(ROLL_UP, Some("slice/a"), None)
                .expect_err("the same head is a duplicate");
            assert_eq!(
                error.details[CONCURRENT_TASK_COOK_DETAIL]["cook_id"],
                "slice-a"
            );
            assert!(refuse_concurrent_task_cook(ROLL_UP, None, None).is_err());

            in_flight_slice("unsliced", None);
            assert!(refuse_concurrent_task_cook(ROLL_UP, Some("slice/b"), None).is_err());
        });
    }

    /// One cancel is terminal: a `candidate_recoverable` Cook whose
    /// continuation is claimed by a live owner stops holding its task URL
    /// once its mission is fenced, and the claim is retired (#19738).
    #[test]
    fn fenced_continuing_cook_frees_its_task_url() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook = "continuing-cook";
            in_flight_slice(cook, None);
            let store = AgentTaskLifecycleStore::from_environment().unwrap();
            store.record_cook_attempt(cook, 1, cook).unwrap();
            store
                .mutate_record(cook, |record| {
                    record.set_state_for_test(
                        homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
                    );
                    record.set_cook_continuation_for_test(Some(
                        crate::agent_task_lifecycle::CookContinuation::claimed_by_this_process_for_test(cook),
                    ));
                    true
                })
                .unwrap();
            let error = refuse_concurrent_task_cook(ROLL_UP, None, None)
                .expect_err("a live continuation keeps the Cook in flight");
            assert_eq!(
                error.details[CONCURRENT_TASK_COOK_DETAIL]["phase"],
                "continuing"
            );

            crate::agent_task_lifecycle::fence_cook_mission_in_store(&store, cook, None).unwrap();

            refuse_concurrent_task_cook(ROLL_UP, None, None)
                .expect("a fenced Cook no longer holds its task URL");
            let record = store.read_record(cook).unwrap();
            assert!(crate::agent_task_service::live_cook_continuation(&record).is_none());
        });
    }

    /// The typed handoff is the only root marker; the retired metadata key
    /// is not authority (#19364).
    #[test]
    fn detached_root_is_recognized_only_by_its_typed_handoff() {
        let typed = DetachedHandoff::new(DetachedAdmission::PreSupervisor);
        let legacy = serde_json::json!({"cook_id": "cook"});
        let rows: [(Option<DetachedHandoff>, Option<Value>, bool); 3] = [
            (Some(typed), None, true),
            (None, Some(legacy), false),
            (None, None, false),
        ];
        for (handoff, legacy_metadata, expected) in rows {
            let mut record =
                AgentTaskRunRecord::new_queued("cook", "plan", "/plan", "now".to_string());
            record.set_detached_handoff_for_test(handoff);
            if let Some(legacy) = legacy_metadata {
                record.metadata["detached_cook_handoff"] = legacy;
            }
            assert_eq!(is_detached_root(&record), expected);
        }
    }
}
