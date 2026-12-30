//! `agent-task history --task-url`: every Cook and attempt for one task, read
//! from the durable run store rather than tracker comments (#18451).

use super::super::task_cook_reservation::{self, TaskCookReservation, TaskCookReservationLock};
use super::{
    decode_page_cursor, encode_page_cursor, identity_with_plan, indexed_attempt,
    AgentTaskDiscoveryPageScope, AgentTaskDiscoverySearchStatus, FILTERED_DISCOVERY_PHYSICAL_LIMIT,
    MAX_AGENT_TASK_DISCOVERY_PAGE_LIMIT,
};
use crate::agent_task::AgentTaskRequest;
use crate::agent_task_lifecycle::{
    self, AgentTaskLifecycleStore, AgentTaskRunRecord, CookTerminalOutcome, TaskCookSlice,
};
use crate::agent_task_scheduler::AgentTaskPlan;
use crate::agent_task_service::CookRecipeStore;
use homeboy_core::observation::{ObservationStore, RunCursor};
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steers: Vec<Value>,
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
    let reader = HistoryReader::from_environment()?;
    let mut entries = Vec::new();
    // A Cook admitted for this task that has not written its lifecycle record
    // yet is the newest attempt; a duplicate launch follows it (#20791).
    if after.is_none() {
        let key = task_cook_reservation_key(&task_url);
        for (reservation, state) in
            task_cook_reservation::unrecorded_task_cooks(&reader.lifecycle, &key)?
        {
            entries.push(unrecorded_history_entry(reservation, state));
        }
        entries.truncate(limit);
    }
    let mut boundary = None;
    let has_more = reader.walk(after, |record, cursor| {
        let admitted = reader.admitted_for(&record, |url| matches_task_url(Some(url), &task_url));
        let is_match = admitted.is_some()
            || matches_task_url(published_pr_url(&record).as_deref(), &task_url)
            || (is_github_pull_request_url(&task_url)
                && is_detached_root(&record)
                && matches_task_url(
                    indexed_attempt(&reader.observations, &record)
                        .and_then(|attempt| published_pr_url(&attempt))
                        .as_deref(),
                    &task_url,
                ));
        if !is_match || reader.is_fixture(&record) {
            return false;
        }
        // Probe one extra match so the last page never promises an empty page.
        if entries.len() == limit {
            return true;
        }
        let source = admitted.or_else(|| reader.task_url(&record));
        entries.push(reader.entry(record, source));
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

fn unrecorded_history_entry(
    reservation: TaskCookReservation,
    state: task_cook_reservation::ReservationState,
) -> AgentTaskHistoryEntry {
    use homeboy_lifecycle_contract::RunExecutionState;
    let admitted_at = chrono::DateTime::<chrono::Utc>::from_timestamp(
        i64::try_from(reservation.reserved_at).unwrap_or_default(),
        0,
    )
    .unwrap_or_default()
    .to_rfc3339();
    let (state, outcome, failure_class, summary) = match state {
        task_cook_reservation::ReservationState::Abandoned(reason) => (
            RunExecutionState::Failed,
            "admission_abandoned".to_string(),
            Some(reason.code().to_string()),
            format!(
                "admission abandoned before a lifecycle record: {}",
                reason.code()
            ),
        ),
        _ => (
            RunExecutionState::Queued,
            "admission_launching".to_string(),
            None,
            "admitted; its launcher has not recorded it yet".to_string(),
        ),
    };
    AgentTaskHistoryEntry {
        run_id: reservation.cook_id.clone(),
        cook_id: reservation.cook_id,
        kind: "cook",
        task_url: reservation.task_url,
        admitted_at,
        finished_at: None,
        state,
        outcome,
        failure_class,
        candidate_head_sha: None,
        pr_url: None,
        summary,
        steers: Vec::new(),
    }
}

/// Resolve the newest admitted run with a durable publication for the PR.
/// Work that merely targets the PR does not qualify.
pub fn resolve_published_cook_id(pr_url: &str) -> Result<Option<String>> {
    let mut cook = None;
    let reader = HistoryReader::from_environment()?;
    reader.walk(None, |record, _| {
        if matches_task_url(published_pr_url(&record).as_deref(), pr_url)
            && !reader.is_fixture(&record)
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

/// Identity of a Cook's prompt: the digest of the resolved prompt text the
/// provider receives. Concurrent-slice decisions compare it (#19799).
pub fn task_prompt_ref(prompt: &str) -> String {
    format!(
        "sha256:{}",
        homeboy_engine_primitives::content_hash::sha256_hex(prompt.as_bytes())
    )
}

/// A fresh Cook asking to run for one task URL.
#[derive(Debug, Clone, Copy, Default)]
pub struct TaskCookAdmission<'a> {
    pub task_url: &'a str,
    /// The operator's explicit `--head`, if any.
    pub head: Option<&'a str>,
    /// [`task_prompt_ref`] of the Cook's prompt, when known.
    pub prompt_ref: Option<&'a str>,
    /// The operator's explicit `--base`, if any.
    pub base: Option<&'a str>,
    /// The operator's explicit public and private verification commands.
    pub gates: &'a [String],
    /// The task's default branch, from which a distinct slice head derives.
    pub slice_base: Option<&'a str>,
    /// Admit intentionally, deriving a fresh slice when no head was supplied.
    pub allow_concurrent_task: bool,
    pub own_cook_id: Option<&'a str>,
}

/// What a fresh Cook for a task URL does beside the Cooks in flight for it.
#[derive(Debug, Clone, PartialEq)]
pub enum TaskCookAdmissionDecision {
    /// Run, on the derived slice head when one is named.
    Admit(Option<String>),
    /// An identical Cook is already in flight: follow it instead of running a
    /// second one. Carries its identity, `status_command`, `watch_command`, a
    /// summary and `"deduplicated": true` (#20476).
    AlreadyRunning(Value),
}

/// Decide whether a fresh Cook may run beside the in-flight Cooks for its task
/// URL (#19372, #19715, #19799, #20476). Refusals carry
/// [`CONCURRENT_TASK_COOK_DETAIL`] naming the in-flight Cook.
///
/// - An in-flight Cook on the same task URL and head conflicts. Cooks that push
///   different heads are separate slices; a Cook without `--head` conflicts
///   with every in-flight Cook for the URL.
/// - A conflicting Cook with the same prompt and no differing explicit base or
///   gates is the same Cook launched again: the decision follows it.
/// - A conflicting Cook without `--head` whose prompt differs from every
///   conflicting Cook gets `<slice_base>-<prompt hash>` as its head.
/// - An intentional concurrent launch does not follow or refuse a sibling. If
///   no head was supplied and a slice base is available, it derives a fresh
///   head even if no sibling is visible yet.
/// - Otherwise the Cook is refused, naming the input that differs.
/// - A Cook whose submission was already admitted (a pending resource
///   admission being replayed) passed this decision at submit and is not
///   re-judged, so a sibling cannot fail it later.
///
/// Admissions for one task URL serialize on its reservation lock, and an
/// admitted Cook records its slice identity before the lock is released, so a
/// launch that races a detached sibling with no history record yet still
/// sees it (#20565).
pub fn admit_task_cook(request: TaskCookAdmission<'_>) -> Result<TaskCookAdmissionDecision> {
    let query = request.task_url.trim();
    if query.is_empty() {
        return Ok(TaskCookAdmissionDecision::Admit(None));
    }
    let lifecycle = AgentTaskLifecycleStore::from_environment()?;
    let lock = TaskCookReservationLock::acquire(&task_cook_reservation_key(query))?;
    let observations = lifecycle.open_observation_readonly()?;
    let reservations = lock.settle(&lifecycle, &observations)?;
    let decision = decide_task_cook(&lifecycle, &reservations, request)?;
    if let (TaskCookAdmissionDecision::Admit(derived), Some(cook)) =
        (&decision, request.own_cook_id)
    {
        lock.record(
            reservations,
            TaskCookReservation {
                cook_id: cook.to_string(),
                // A Cook without a head starts on the task's default branch.
                head: derived
                    .clone()
                    .or_else(|| request.head.or(request.slice_base).map(str::to_string)),
                prompt_ref: request.prompt_ref.map(str::to_string),
                base: request.base.map(str::to_string),
                gates: request.gates.to_vec(),
                reserved_at: task_cook_reservation::now_secs(),
                task_url: Some(query.to_string()),
                launcher: Some(crate::agent_task_lifecycle::ProcessOwner::current()),
            },
        )?;
    }
    Ok(decision)
}

/// Withdraw a refused Cook without settling other admissions for the task.
pub fn withdraw_task_cook_reservation(task_url: &str, cook_id: &str) -> Result<()> {
    TaskCookReservationLock::acquire(&task_cook_reservation_key(task_url))?.remove(cook_id)
}

fn task_cook_reservation_key(task_url: &str) -> String {
    pr_url_path(task_url.trim()).to_ascii_lowercase()
}

fn decide_task_cook(
    lifecycle: &AgentTaskLifecycleStore,
    reservations: &[TaskCookReservation],
    request: TaskCookAdmission<'_>,
) -> Result<TaskCookAdmissionDecision> {
    if request.allow_concurrent_task && (request.head.is_some() || request.slice_base.is_none()) {
        return Ok(TaskCookAdmissionDecision::Admit(None));
    }
    if request.own_cook_id.is_some_and(|own| {
        lifecycle
            .read_record(own)
            .is_ok_and(|record| record.unmaterialized_admission().is_some())
    }) {
        return Ok(TaskCookAdmissionDecision::Admit(None));
    }
    let conflicts = in_flight_task_cooks(lifecycle, reservations, &request)?;
    if !request.allow_concurrent_task {
        if conflicts.is_empty() {
            return Ok(TaskCookAdmissionDecision::Admit(None));
        }
        if let Some(same) = conflicts
            .iter()
            .find(|cook| differing_input(cook, &request).is_none())
        {
            return Ok(TaskCookAdmissionDecision::AlreadyRunning(
                already_running_cook(request.task_url, same.status.clone()),
            ));
        }
    }
    if let (None, Some(base)) = (request.head, request.slice_base) {
        let slice_head = |suffix: &str| format!("{base}-{suffix}");
        let head = if request.allow_concurrent_task {
            // Launches can race before either is recorded, even with the same
            // prompt. Give each an independent identity.
            Some(loop {
                let head = slice_head(&uuid::Uuid::new_v4().simple().to_string()[..8]);
                if !conflicts
                    .iter()
                    .any(|cook| cook.slice.head.as_deref().map(str::trim) == Some(head.as_str()))
                {
                    break head;
                }
            })
        } else {
            request
                .prompt_ref
                .filter(|prompt| {
                    conflicts.iter().all(|cook| {
                        cook.slice
                            .prompt_ref
                            .as_deref()
                            .is_some_and(|existing| existing != *prompt)
                    })
                })
                .map(|prompt| {
                    let hash = prompt.strip_prefix("sha256:").unwrap_or(prompt);
                    slice_head(&hash[..hash.len().min(8)])
                })
        };
        if let Some(head) = head {
            return match decide_task_cook(
                lifecycle,
                reservations,
                TaskCookAdmission {
                    head: Some(&head),
                    ..request
                },
            )? {
                TaskCookAdmissionDecision::Admit(_) => {
                    Ok(TaskCookAdmissionDecision::Admit(Some(head)))
                }
                existing => Ok(existing),
            };
        }
    }
    let Some(first) = conflicts.first() else {
        return Ok(TaskCookAdmissionDecision::Admit(None));
    };
    let existing = conflicts
        .iter()
        .find(|cook| cook.slice.prompt_ref.as_deref() == request.prompt_ref)
        .unwrap_or(first);
    let differs = differing_input(existing, &request).unwrap_or("prompt");
    Err(concurrent_task_cook_error(
        request.task_url,
        existing.status.clone(),
        differs,
    ))
}

/// The material input a fresh Cook does not share with an in-flight Cook, or
/// `None` when it is the same Cook launched again. A prompt that is unknown on
/// either side cannot be proven identical. An explicit base or gate the
/// in-flight Cook did not record differs.
fn differing_input(
    cook: &InFlightTaskCook,
    request: &TaskCookAdmission<'_>,
) -> Option<&'static str> {
    match (cook.slice.prompt_ref.as_deref(), request.prompt_ref) {
        (Some(existing), Some(requested)) if existing == requested => {}
        _ => return Some("prompt"),
    }
    let branch = |base: &str| {
        let base = base.trim();
        base.strip_prefix("origin/").unwrap_or(base).to_string()
    };
    if let (Some(existing), Some(requested)) = (cook.slice.base.as_deref(), request.base) {
        if branch(existing) != branch(requested) {
            return Some("base");
        }
    }
    if let Some(existing) = &cook.slice.gates {
        if request
            .gates
            .iter()
            .any(|gate| !existing.contains(&task_cook_reservation::gate_ref(gate)))
        {
            return Some("gates");
        }
    }
    None
}

/// The response for a launch that follows the identical in-flight Cook.
fn already_running_cook(task_url: &str, mut existing: Value) -> Value {
    let cook = existing["cook_id"].as_str().unwrap_or_default().to_string();
    existing["task_url"] = Value::String(task_url.trim().to_string());
    existing["deduplicated"] = Value::Bool(true);
    existing["status_command"] = Value::String(format!("homeboy agent-task status {cook}"));
    existing["watch_command"] = Value::String(format!("homeboy agent-task status {cook} --watch"));
    existing["cancel_command"] = Value::String(format!("homeboy agent-task cancel {cook}"));
    existing["summary"] = Value::String(format!(
        "Cook {cook} is already running for this task; following it: homeboy agent-task status {cook}"
    ));
    existing
}

struct InFlightTaskCook {
    status: Value,
    slice: SliceIdentity,
}

/// Every in-flight Cook admitted for the request's task URL whose head
/// conflicts with the request's: the held reservations, which cover Cooks
/// with no history record yet (#20565), then the rest of the history, newest
/// first. Terminal Cooks, including a `candidate_recoverable` Cook with no
/// live owner, do not count (#19372). A Cook still pending resource admission
/// does (#19799).
fn in_flight_task_cooks(
    lifecycle: &AgentTaskLifecycleStore,
    reservations: &[TaskCookReservation],
    request: &TaskCookAdmission<'_>,
) -> Result<Vec<InFlightTaskCook>> {
    let query = request.task_url.trim();
    let reader = HistoryReader::from_environment()?;
    let mut seen = std::collections::BTreeSet::new();
    let mut found = Vec::new();
    for reservation in reservations {
        if request.own_cook_id == Some(reservation.cook_id.as_str())
            || !seen.insert(reservation.cook_id.clone())
            || distinct_slice(reservation.head.as_deref(), request.head)
        {
            continue;
        }
        found.push(InFlightTaskCook {
            status: reservation.launching_status(),
            slice: SliceIdentity {
                head: reservation.head.clone(),
                prompt_ref: reservation.prompt_ref.clone(),
                base: reservation.base.clone(),
                gates: Some(
                    reservation
                        .gates
                        .iter()
                        .map(|gate| task_cook_reservation::gate_ref(gate))
                        .collect(),
                ),
            },
        });
    }
    reader.walk(None, |record, _| {
        let cook = cook_id(&record).to_owned();
        if request.own_cook_id == Some(cook.as_str())
            || seen.contains(&cook)
            || reader
                .admitted_for(&record, |url| same_task_url(url, query))
                .is_none()
            || reader.is_fixture(&record)
        {
            return false;
        }
        seen.insert(cook.clone());
        let slice = slice_identity(&reader.recipes, lifecycle, &cook);
        if distinct_slice(slice.head.as_deref(), request.head) {
            return false;
        }
        if let Some(status) = super::super::cook_admission_key::in_flight_cook(lifecycle, &cook) {
            found.push(InFlightTaskCook { status, slice });
        }
        false
    })?;
    Ok(found)
}

/// The head a Cook pushes and the material inputs a relaunch is compared on,
/// from its recipe or, while it is still pending resource admission, from its
/// admission binding (which records gates only as a digest).
struct SliceIdentity {
    head: Option<String>,
    prompt_ref: Option<String>,
    base: Option<String>,
    gates: Option<Vec<String>>,
}

fn handoff_slice(record: &AgentTaskRunRecord) -> Option<TaskCookSlice> {
    record.detached_handoff()?.task_slice.as_deref().cloned()
}

fn slice_identity(
    recipes: &CookRecipeStore,
    lifecycle: &AgentTaskLifecycleStore,
    cook: &str,
) -> SliceIdentity {
    if let Ok(recipe) = recipes.load_recipe(cook) {
        return SliceIdentity {
            head: recipe.finalization["head"].as_str().map(str::to_string),
            prompt_ref: recipe
                .attempts
                .first()
                .and_then(|attempt| attempt.plan.tasks.first())
                .map(|task| task_prompt_ref(&task.instructions)),
            base: recipe.finalization["base"].as_str().map(str::to_string),
            gates: Some(
                ["verify", "private_verify"]
                    .iter()
                    .flat_map(|field| {
                        recipe.gate_policy[*field]
                            .as_array()
                            .cloned()
                            .unwrap_or_default()
                    })
                    .filter_map(|gate| gate.as_str().map(task_cook_reservation::gate_ref))
                    .collect(),
            ),
        };
    }
    let record = lifecycle.read_record(cook).ok();
    if let Some(slice) = record.as_ref().and_then(handoff_slice) {
        return SliceIdentity {
            head: slice.head,
            prompt_ref: slice.prompt_ref,
            base: slice.base,
            gates: Some(slice.gate_refs),
        };
    }
    let binding = record
        .as_ref()
        .and_then(|record| record.unmaterialized_admission())
        .map(|admission| &admission.binding);
    let field = |pointer: &str| {
        binding
            .and_then(|binding| binding.pointer(pointer))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    SliceIdentity {
        head: field("/head"),
        prompt_ref: field("/task/prompt_ref"),
        base: field("/base"),
        gates: None,
    }
}

/// Whether an in-flight Cook pushing `existing` is a separate slice from a
/// Cook asking for `head`. A Cook without an explicit head may rework the
/// task's linked PR, so it always conflicts.
fn distinct_slice(existing: Option<&str>, head: Option<&str>) -> bool {
    let Some(head) = head.map(str::trim).filter(|head| !head.is_empty()) else {
        return false;
    };
    existing.is_some_and(|existing| existing.trim() != head)
}

/// The refusal naming the in-flight Cook that already owns a task URL and
/// head, the input this launch differs in, and how to follow or cancel it.
fn concurrent_task_cook_error(task_url: &str, mut existing: Value, differs: &str) -> Error {
    let cook = existing["cook_id"].as_str().unwrap_or_default().to_string();
    existing["task_url"] = Value::String(task_url.trim().to_string());
    existing["status_command"] = Value::String(format!("homeboy agent-task status {cook}"));
    existing["cancel_command"] = Value::String(format!("homeboy agent-task cancel {cook}"));
    existing["override_flag"] = Value::String(ALLOW_CONCURRENT_TASK_FLAG.to_string());
    existing["differing_input"] = Value::String(differs.to_string());
    let mut error = Error::validation_invalid_argument(
        "task_url",
        format!(
            "Cook `{cook}` is already in flight for this task URL and head with a different {differs}; follow it with `homeboy agent-task status {cook}`, cancel it with `homeboy agent-task cancel {cook}`, or pass {ALLOW_CONCURRENT_TASK_FLAG} to admit a second Cook"
        ),
        Some(task_url.trim().to_string()),
        None,
    );
    error.details[CONCURRENT_TASK_COOK_DETAIL] = existing;
    error
}

/// Task URLs name the same task when their paths match, ignoring query,
/// fragment, trailing slash and case.
fn same_task_url(recorded: &str, query: &str) -> bool {
    pr_url_path(recorded).eq_ignore_ascii_case(pr_url_path(query))
}

pub fn is_github_pull_request_url(url: &str) -> bool {
    use crate::agent_task_source_snapshot::{task_source_kind, TaskSourceKind};
    task_source_kind(url) == Some(TaskSourceKind::PullRequest)
}

pub(in crate::agent_task_service) fn matches_task_url(recorded: Option<&str>, query: &str) -> bool {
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

/// The durable stores one history walk reads. The observation store is opened
/// once for the whole walk, not per record (#21262).
struct HistoryReader {
    lifecycle: AgentTaskLifecycleStore,
    observations: ObservationStore,
    recipes: CookRecipeStore,
}

impl HistoryReader {
    fn from_environment() -> Result<Self> {
        let lifecycle = AgentTaskLifecycleStore::from_environment()?;
        Ok(Self {
            observations: lifecycle.open_observation_readonly()?,
            recipes: CookRecipeStore::for_lifecycle_store(&lifecycle),
            lifecycle,
        })
    }

    /// Walk physical pages in newest-first order with bounded memory. The visit
    /// closure stops the walk at the first match or once a logical page is full.
    fn walk(
        &self,
        mut after: Option<RunCursor>,
        mut visit: impl FnMut(AgentTaskRunRecord, RunCursor) -> bool,
    ) -> Result<bool> {
        loop {
            let (rows, _, truncated, next) =
                agent_task_lifecycle::record_keyset_page_from_observations(
                    &self.observations,
                    after,
                    FILTERED_DISCOVERY_PHYSICAL_LIMIT,
                    false,
                )?;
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

    /// The task URL `record` was admitted for, when `matches` accepts it.
    ///
    /// The URL the row recorded at submission only rules a run out. A run it
    /// does not rule out, or a row that recorded none, is answered by
    /// [`Self::task_url`].
    fn admitted_for(
        &self,
        record: &AgentTaskRunRecord,
        matches: impl Fn(&str) -> bool,
    ) -> Option<String> {
        let current = agent_task_lifecycle::resolve_run_id_in_observations(
            &self.observations,
            &record.run_id,
        );
        let recorded = match current {
            Ok(run_id) if run_id == record.run_id => {
                record.submitted_task_url().map(str::to_string)
            }
            Ok(run_id) => self
                .observations
                .agent_task_submitted_task_url(&run_id)
                .unwrap_or_default(),
            Err(_) => None,
        };
        if recorded.is_some_and(|url| !matches(&url)) {
            return None;
        }
        self.task_url(record).filter(|url| matches(url))
    }

    /// The controller plan of the run `record` stands for.
    fn plan(&self, record: &AgentTaskRunRecord) -> Option<AgentTaskPlan> {
        agent_task_lifecycle::resolve_run_id_in_observations(&self.observations, &record.run_id)
            .and_then(|run_id| self.lifecycle.read_controller_plan(&run_id))
            .ok()
    }

    fn is_fixture(&self, record: &AgentTaskRunRecord) -> bool {
        self.plan(record)
            .and_then(|plan| agent_task_lifecycle::fixture_runner_provenance(record, &plan))
            .is_some()
    }

    fn task_url(&self, record: &AgentTaskRunRecord) -> Option<String> {
        let planned = |record: &AgentTaskRunRecord| {
            identity_with_plan(record, self.plan(record).as_ref()).task_url
        };
        planned(record).or_else(|| {
            if let Some(slice) = handoff_slice(record) {
                return Some(slice.task_url);
            }
            // A detached Cook's own plan is a placeholder with no tasks. Follow
            // its indexed attempt for older Cooks without a retained recipe.
            if is_detached_root(record) {
                let attempt = indexed_attempt(&self.observations, record);
                if let Some(source) = attempt.as_ref().and_then(planned) {
                    return Some(source);
                }
            }
            let recipe = self.recipes.load_recipe(cook_id(record)).ok()?;
            recipe
                .attempts
                .first()
                .and_then(|attempt| attempt.plan.tasks.first())
                .and_then(AgentTaskRequest::task_url)
                .map(str::to_string)
                .or_else(|| recipe.source_refs.first().cloned())
        })
    }

    /// Project one durable record using its current execution and delivery facts.
    fn entry(&self, record: AgentTaskRunRecord, task_url: Option<String>) -> AgentTaskHistoryEntry {
        let attempt = indexed_attempt(&self.observations, &record);
        let projected = attempt.as_ref().unwrap_or(&record);
        let state = projected.state();
        // A Cook mission record can stay non-terminal while its projected attempt
        // is terminal, so the projection answers when the record does not.
        let terminal = record.terminal_outcome();
        let terminal = match terminal {
            // The detached root records the settled execution state, but
            // only its indexed attempt carries the verified declaration.
            Some(CookTerminalOutcome::Infrastructure { .. })
                if projected.agent_blocked_next_action().is_some() =>
            {
                projected.terminal_outcome()
            }
            Some(_) => terminal,
            None => projected.terminal_outcome(),
        };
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
        let delivery = record.cook_delivery().delivery();
        let failure_message = delivery
            .as_ref()
            .and_then(|delivery| Some(delivery.blocker.as_ref()?.message.clone()))
            .or_else(|| {
                record
                    .controller_failure()
                    .map(|failure| failure.message.as_str())
                    .or_else(|| record.runner_phase().failure()["message"].as_str())
                    .map(str::to_string)
            });
        let pr_url = published_pr_url(&record).or_else(|| published_pr_url(projected));
        let candidate_head_sha = record
            .candidate()
            .map(|candidate| candidate.candidate_sha.clone())
            .or_else(|| {
                let delivery = delivery.as_ref()?;
                delivery
                    .candidate
                    .as_ref()
                    .and_then(|candidate| Some(candidate.candidate.as_ref()?.candidate_sha.clone()))
                    .or_else(|| delivery.publication.as_ref()?.pushed_sha.clone())
            });
        let summary = match (
            &terminal,
            &failure_message,
            &pr_url,
            projected.agent_blocked_next_action(),
        ) {
            (Some(CookTerminalOutcome::AgentDeclined), _, _, Some(next_action)) => {
                if next_action.trim().is_empty() {
                    "blocked by agent".to_string()
                } else {
                    format!("blocked by agent; next action: {next_action}")
                }
            }
            (Some(CookTerminalOutcome::GateRefused { gate }), message, _, _) => match message {
                Some(message) => format!("{gate} refused: {message}"),
                None => format!("{gate} refused"),
            },
            (_, Some(message), _, _) => message.clone(),
            (_, None, Some(pr), _) => format!("{outcome}: {pr}"),
            _ => outcome.clone(),
        };
        let cook_id = cook_id(&record).to_owned();
        AgentTaskHistoryEntry {
            steers: record.steers.clone(),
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
}

fn cook_id(record: &AgentTaskRunRecord) -> &str {
    record.cook_id().unwrap_or(&record.run_id)
}

/// Only a detached Cook root carries the typed handoff; its attempts do not.
fn is_detached_root(record: &AgentTaskRunRecord) -> bool {
    record.detached_handoff().is_some()
}

pub(in crate::agent_task_service) fn published_pr_url(
    record: &AgentTaskRunRecord,
) -> Option<String> {
    record
        .cook_delivery()
        .delivery()
        .and_then(|delivery| delivery.publication)
        .filter(|publication| publication.published)
        .and_then(|publication| publication.pr_url)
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

    fn admit(head: Option<&str>) -> Result<TaskCookAdmissionDecision> {
        admit_task_cook(TaskCookAdmission {
            task_url: ROLL_UP,
            head,
            ..Default::default()
        })
    }

    /// Slices of one roll-up issue on different heads run in parallel; the
    /// same head, or a Cook without an explicit head, still conflicts (#19715).
    #[test]
    fn concurrent_task_cook_is_keyed_on_task_url_and_head() {
        homeboy_core::test_support::with_isolated_home(|_| {
            in_flight_slice("slice-a", Some("slice/a"));
            admit(Some("slice/b")).expect("a different head is a separate slice");
            let error = admit(Some("slice/a")).expect_err("the same head is a duplicate");
            assert_eq!(
                error.details[CONCURRENT_TASK_COOK_DETAIL]["cook_id"],
                "slice-a"
            );
            assert!(admit(None).is_err());

            in_flight_slice("unsliced", None);
            assert!(admit(Some("slice/b")).is_err());
        });
    }

    /// A Cook still pending resource admission holds its task URL. A second
    /// Cook without `--head` and a different prompt runs on its own derived
    /// slice head; the same prompt follows the pending Cook; the pending
    /// Cook's own replay is never refused (#19799, #20476).
    #[test]
    fn pending_admission_sibling_admits_distinct_prompts_on_derived_heads() {
        homeboy_core::test_support::with_isolated_home(|_| {
            const BASE: &str = "fix/issue-19715-homeboy";
            let first_prompt = task_prompt_ref("slice the lint gate");
            crate::agent_task_lifecycle::prepare_unmaterialized_cook_admission(
                "pending-cook",
                serde_json::json!({
                    "source": { "task_refs": [ROLL_UP] },
                    "head": BASE,
                    "task": { "prompt_ref": first_prompt },
                }),
                "queued",
                "waiting for runner",
            )
            .expect("pending admission");
            let submit = |prompt: &str, head: Option<&str>| {
                let prompt = task_prompt_ref(prompt);
                admit_task_cook(TaskCookAdmission {
                    task_url: ROLL_UP,
                    head,
                    prompt_ref: Some(&prompt),
                    slice_base: Some(BASE),
                    ..Default::default()
                })
            };

            let TaskCookAdmissionDecision::Admit(Some(head)) =
                submit("slice the test gate", None).expect("a different prompt is its own slice")
            else {
                panic!("derived slice head");
            };
            assert!(head.starts_with(&format!("{BASE}-")), "{head}");
            assert_ne!(head, BASE);

            let TaskCookAdmissionDecision::AlreadyRunning(existing) =
                submit("slice the lint gate", None).expect("the same prompt follows the Cook")
            else {
                panic!("the same prompt is the pending Cook");
            };
            assert_eq!(existing["cook_id"], "pending-cook");
            let error = submit("slice the test gate", Some(BASE)).expect_err("prompt differs");
            assert_eq!(
                error.details[CONCURRENT_TASK_COOK_DETAIL]["differing_input"],
                "prompt"
            );

            in_flight_slice("lint-sibling", Some("other/head"));
            let replay = admit_task_cook(TaskCookAdmission {
                task_url: ROLL_UP,
                own_cook_id: Some("pending-cook"),
                ..Default::default()
            });
            assert_eq!(
                replay.expect("submit already admitted it"),
                TaskCookAdmissionDecision::Admit(None)
            );
        });
    }

    /// A launch returns before the Cook writes any history record. A second
    /// launch for the task URL in that window still sees the first Cook's
    /// reservation and takes its own slice head; once the first Cook is
    /// terminal its reservation no longer holds the task URL (#20565).
    #[test]
    fn admit_task_cook_reserves_slice_heads_before_history_exists() {
        homeboy_core::test_support::with_isolated_home(|_| {
            const BASE: &str = "fix/issue-19715-homeboy";
            let submit = |cook: &str, prompt: &str| {
                let prompt = task_prompt_ref(prompt);
                match admit_task_cook(TaskCookAdmission {
                    task_url: ROLL_UP,
                    prompt_ref: Some(&prompt),
                    slice_base: Some(BASE),
                    own_cook_id: Some(cook),
                    ..Default::default()
                })
                .expect("admitted")
                {
                    TaskCookAdmissionDecision::Admit(head) => head,
                    other => panic!("{cook} was not admitted: {other:?}"),
                }
            };

            let first = submit("detached-a", "slice the lint gate");
            let second = submit("detached-b", "slice the test gate");
            assert_ne!(first, second, "racing launches share a slice head");
            assert!(second.is_some_and(|head| head.starts_with(&format!("{BASE}-"))));

            in_flight_slice("detached-a", None);
            AgentTaskLifecycleStore::from_environment()
                .unwrap()
                .mutate_record("detached-a", |record| {
                    record.set_state_for_test(
                        homeboy_lifecycle_contract::RunExecutionState::Cancelled,
                    );
                    true
                })
                .unwrap();
            let relaunch = submit("detached-c", "slice the lint gate");
            assert!(
                relaunch.is_some(),
                "a terminal Cook's reservation is not followed"
            );
        });
    }

    /// One cancel is terminal: a `candidate_recoverable` Cook whose
    /// continuation is claimed by a live owner stops holding its task URL
    /// once its mission is fenced. The live claim remains until gate cleanup.
    #[test]
    fn fenced_continuing_cook_frees_its_task_url() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook = "continuing-cook";
            in_flight_slice(cook, None);
            let store = AgentTaskLifecycleStore::from_environment().unwrap();
            store.record_cook_attempt(cook, 1, cook).unwrap();
            store
                .rewrite_record_for_test(cook, |record| {
                    record.set_state_for_test(
                        homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
                    );
                    record.set_cook_continuation_for_test(Some(
                        crate::agent_task_lifecycle::CookContinuation::claimed_by_this_process_for_test(cook),
                    ));
                })
                .unwrap();
            let error = admit(None).expect_err("a live continuation keeps the Cook in flight");
            assert_eq!(
                error.details[CONCURRENT_TASK_COOK_DETAIL]["phase"],
                "continuing"
            );

            crate::agent_task_lifecycle::persist_cook_cancellation_fence(
                &store,
                cook,
                "controller",
                None,
            )
            .unwrap();
            assert!(
                crate::agent_task_lifecycle::stop_cook_processes_in_store(&store, cook).is_empty()
            );

            admit(None).expect("a fenced Cook no longer holds its task URL");
            let record = store.read_record(cook).unwrap();
            let owner = crate::agent_task_service::live_cook_continuation(&record).unwrap();
            assert!(owner.cancel_requested());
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
                record.metadata_for_test()["detached_cook_handoff"] = legacy;
            }
            assert_eq!(is_detached_root(&record), expected);
        }
    }

    const TASK_18812: &str = "https://github.com/Extra-Chill/homeboy/issues/18812";

    fn launch(cook: &str) -> Result<TaskCookAdmissionDecision> {
        let prompt = task_prompt_ref("fix the dedupe");
        admit_task_cook(TaskCookAdmission {
            task_url: TASK_18812,
            prompt_ref: Some(&prompt),
            own_cook_id: Some(cook),
            ..Default::default()
        })
    }

    fn history_18812() -> AgentTaskHistoryPage {
        task_history(AgentTaskHistoryOptions {
            task_url: TASK_18812.to_string(),
            limit: 10,
            cursor: None,
        })
        .expect("history")
    }

    /// A launcher killed by a client timeout before it recorded its Cook.
    fn killed_launcher() -> crate::agent_task_lifecycle::ProcessOwner {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn launcher stand-in");
        let pid = child.id();
        let start_identity = homeboy_core::process::process_start_identity(pid)
            .ok()
            .flatten();
        assert!(start_identity.is_some(), "launcher identity observable");
        child.kill().unwrap();
        child.wait().unwrap();
        crate::agent_task_lifecycle::ProcessOwner {
            pid,
            start_identity,
            boot_id: homeboy_core::process::boot_id(),
        }
    }

    /// The Cook a duplicate launch follows is visible to `status` and
    /// `history` before its launcher writes any lifecycle record (#20791).
    #[test]
    fn followed_cook_without_a_record_is_visible_to_status_and_history() {
        homeboy_core::test_support::with_isolated_home(|_| {
            assert_eq!(
                launch("cook-first").unwrap(),
                TaskCookAdmissionDecision::Admit(None)
            );
            let TaskCookAdmissionDecision::AlreadyRunning(existing) =
                launch("cook-second").unwrap()
            else {
                panic!("the same launch follows the admitted Cook");
            };
            assert_eq!(existing["cook_id"], "cook-first");

            let status = super::super::super::unrecorded_cook_admission_status("cook-first")
                .unwrap()
                .expect("status names the followed Cook");
            assert_eq!(status["admission"]["state"], "launching");
            assert_eq!(status["task_url"], TASK_18812);

            let history = history_18812();
            assert_eq!(history.count, 1);
            assert_eq!(history.entries[0].cook_id, "cook-first");
            assert_eq!(history.entries[0].outcome, "admission_launching");
        });
    }

    /// A client timeout kills the launcher before it records its Cook. The
    /// task URL is not held by a Cook that will never run: status says why it
    /// was dropped, the next launch leaves its terminal record and is
    /// admitted, and history keeps the dropped attempt (#20791).
    #[test]
    fn killed_launcher_leaves_a_terminal_record_instead_of_an_orphan() {
        homeboy_core::test_support::with_isolated_home(|_| {
            launch("cook-orphan").unwrap();
            let key = pr_url_path(TASK_18812).to_ascii_lowercase();
            task_cook_reservation::set_reservation_launcher_for_test(
                &key,
                "cook-orphan",
                killed_launcher(),
            );

            let status = super::super::super::unrecorded_cook_admission_status("cook-orphan")
                .unwrap()
                .expect("status explains the dropped admission");
            assert_eq!(status["admission"]["state"], "abandoned");
            assert_eq!(status["failure_class"], "admission_launcher_exited");

            assert_eq!(
                launch("cook-fresh").unwrap(),
                TaskCookAdmissionDecision::Admit(None),
                "a dead launcher's admission is not followed"
            );
            let lifecycle = AgentTaskLifecycleStore::from_environment().unwrap();
            let record = lifecycle
                .read_record("cook-orphan")
                .expect("terminal record");
            assert!(record.state().is_terminal());
            let Some(DetachedAdmission::Failed { reason, .. }) = record.detached_admission() else {
                panic!("the dropped admission is a failed handoff");
            };
            assert!(reason.starts_with("admission_launcher_exited"), "{reason}");
            assert!(
                super::super::super::unrecorded_cook_admission_status("cook-orphan")
                    .unwrap()
                    .is_none()
            );

            let history = history_18812();
            let orphan = history
                .entries
                .iter()
                .find(|entry| entry.cook_id == "cook-orphan")
                .expect("history keeps the dropped admission");
            assert!(orphan.state.is_terminal());
            assert!(history
                .entries
                .iter()
                .any(|entry| entry.cook_id == "cook-fresh"));
        });
    }

    #[test]
    fn recorded_detached_handoff_still_deduplicates_after_reservation_release() {
        homeboy_core::test_support::with_isolated_home(|_| {
            launch("cook-first").unwrap();
            let lifecycle = AgentTaskLifecycleStore::from_environment().unwrap();
            crate::agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
                &lifecycle,
                "cook-first",
            )
            .unwrap();
            crate::agent_task_service::reconcile_stale_active_runs(false).unwrap();
            let TaskCookAdmissionDecision::AlreadyRunning(existing) =
                launch("cook-second").unwrap()
            else {
                panic!(
                    "history must still deduplicate the recorded handoff before its recipe exists"
                );
            };
            assert_eq!(existing["cook_id"], "cook-first");
            assert!(history_18812()
                .entries
                .iter()
                .any(|entry| entry.cook_id == "cook-first"));
        });
    }

    /// The reconcile sweep records an abandoned admission without waiting for
    /// another launch for its task URL.
    #[test]
    fn reconcile_sweep_records_abandoned_admissions() {
        homeboy_core::test_support::with_isolated_home(|_| {
            launch("cook-swept").unwrap();
            let key = pr_url_path(TASK_18812).to_ascii_lowercase();
            task_cook_reservation::set_reservation_launcher_for_test(
                &key,
                "cook-swept",
                killed_launcher(),
            );
            crate::agent_task_service::reconcile_stale_active_runs(false).unwrap();
            let lifecycle = AgentTaskLifecycleStore::from_environment().unwrap();
            assert!(lifecycle
                .read_record("cook-swept")
                .unwrap()
                .state()
                .is_terminal());
            assert!(
                super::super::super::unrecorded_cook_admission_status("cook-swept")
                    .unwrap()
                    .is_none()
            );
        });
    }

    fn submit_task_run(run_id: &str, task_url: &str) {
        let request = serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-request/v1",
            "task_id": "task",
            "executor": { "backend": "test" },
            "instructions": "test",
            "workspace": { "task_url": task_url }
        }))
        .expect("task request");
        let plan = AgentTaskPlan::new("history-plan", vec![request]);
        crate::agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit");
    }

    /// A detached Cook root, whose own plan has no task, and its attempt.
    fn detached_cook(cook: &str, task_url: &str) {
        let store = AgentTaskLifecycleStore::from_environment().unwrap();
        crate::agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&store, cook)
            .unwrap();
        let attempt = format!("{cook}-attempt-1");
        submit_task_run(&attempt, task_url);
        store.record_cook_attempt(cook, 1, &attempt).unwrap();
    }

    /// Unrelated runs cost a history query no store open and no plan read,
    /// also past the first physical page; a row that records no task URL is
    /// still answered from its plan (#21262).
    #[test]
    fn history_reads_the_store_once_and_plans_only_for_possible_matches() {
        homeboy_core::test_support::with_isolated_home(|_| {
            detached_cook("wanted-cook", TASK_18812);
            submit_task_run("older-run", TASK_18812);
            AgentTaskLifecycleStore::from_environment()
                .unwrap()
                .rewrite_record_for_test("older-run", |record| {
                    let metadata = record.metadata_for_test().as_object_mut().unwrap();
                    metadata.remove("activity_context").expect("recorded");
                    metadata.remove("activity_contexts").expect("recorded");
                })
                .unwrap();
            let measure = |url: &str| {
                let reads = || {
                    (
                        crate::agent_task_lifecycle::observation_opens_for_test(),
                        crate::agent_task_lifecycle::plan_reads_for_test(),
                    )
                };
                let before = reads();
                let page = task_history(AgentTaskHistoryOptions {
                    task_url: url.to_string(),
                    limit: 10,
                    cursor: None,
                })
                .expect("history");
                let after = reads();
                let runs: Vec<_> = page.entries.into_iter().map(|entry| entry.run_id).collect();
                (runs, after.0 - before.0, after.1 - before.1)
            };
            let alone = measure(TASK_18812);
            assert_eq!(
                alone.0,
                ["older-run", "wanted-cook-attempt-1", "wanted-cook"]
            );

            for n in 0..55 {
                detached_cook(
                    &format!("unrelated-{n}"),
                    &format!(
                        "https://github.com/Extra-Chill/homeboy/issues/{}",
                        30000 + n
                    ),
                );
            }
            assert_eq!(measure(TASK_18812), alone, "unrelated runs add no reads");
            let (runs, opens, plans) = measure("https://github.com/Extra-Chill/homeboy/issues/1");
            assert!(runs.is_empty());
            assert_eq!(opens, alone.1);
            assert_eq!(plans, 1, "only the row that records no task URL");
        });
    }
}
