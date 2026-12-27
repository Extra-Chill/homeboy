//! `agent-task list`: one row per Cook. `--active` uses the indexed active
//! set; scoped historical queries include settled Cooks. Attempts fold into
//! the Cook that owns them.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use homeboy_core::observation::RunCursor;
use homeboy_core::{EntityRows, Result};
use serde::Serialize;

use super::cook_pre_provider_wait_at;
use super::discovery::{
    discovery_identity, is_fixture_runner_record, matches_task_url, published_pr_url,
};
use crate::agent_task_lifecycle::cook_run_state::classify_liveness;
use crate::agent_task_lifecycle::run_owner::SupervisorJobs;
use crate::agent_task_lifecycle::{
    cook_live_phase_at, AgentTaskLifecycleStore, AgentTaskRunRecord, CookRunPhase,
    UnmaterializedAdmissionState,
};

pub const COOK_LIST_SCHEMA: &str = "homeboy/agent-task-cook-list/v1";

/// Filters for [`list_cooks`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CookListOptions {
    pub active: bool,
    pub repo: Option<String>,
    pub task_url: Option<String>,
    pub limit: Option<usize>,
    pub after: Option<RunCursor>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CookList {
    pub schema: &'static str,
    pub count: usize,
    /// Resume the physical run window, even when no Cook matched its filters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<RunCursor>,
    /// One row per Cook, under `data.entities` (#14876).
    #[serde(flatten)]
    pub cooks: EntityRows<CookListRow>,
}

/// One Cook with its attempts folded in.
#[derive(Debug, Clone, Serialize)]
pub struct CookListRow {
    pub cook_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_url: Option<String>,
    /// The Cook phase (`setup`, `gating`, `publishing`, …), not the
    /// lifecycle `state`.
    pub phase: String,
    pub state: homeboy_control_plane_contract::ControlPlaneState,
    pub placement: serde_json::Value,
    pub elapsed_seconds: Option<u64>,
    pub pr_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_blocked_next_action: Option<String>,
    /// Stable token naming what a held Cook waits on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission_wait: Option<serde_json::Value>,
    /// Liveness of the record that carries the Cook (active/stale/...).
    pub liveness: &'static str,
    /// Attempt run ids folded into this Cook, newest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<String>,
    pub submitted_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_update: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_update_age_seconds: Option<u64>,
}

/// Matching Cooks, newest first.
pub fn list_cooks(options: CookListOptions) -> Result<CookList> {
    let store = AgentTaskLifecycleStore::from_environment()?;
    let limit = options.limit.unwrap_or(50).clamp(1, 100);
    let (records, _, _, next_cursor) =
        store.read_filtered_record_keyset_page(options.after.clone(), limit, options.active)?;
    let records = records
        .into_iter()
        .map(|entry| entry.record)
        .filter(|record| !options.active || !record.state().is_terminal())
        .collect();
    let mut page = fold_cooks(
        &store,
        records,
        &options,
        Utc::now(),
        &SupervisorJobs::read(),
    );
    page.next_cursor = next_cursor;
    Ok(page)
}

fn fold_cooks(
    store: &AgentTaskLifecycleStore,
    records: Vec<AgentTaskRunRecord>,
    options: &CookListOptions,
    now: DateTime<Utc>,
    live: &SupervisorJobs,
) -> CookList {
    let mut seen = BTreeSet::new();
    let mut groups: BTreeMap<String, Vec<AgentTaskRunRecord>> = BTreeMap::new();
    for record in records {
        if !seen.insert(record.run_id.clone()) || is_fixture_runner_record(&record) {
            continue;
        }
        let cook_id = record
            .cook_id()
            .filter(|cook| !cook.is_empty())
            .unwrap_or(&record.run_id)
            .to_string();
        groups.entry(cook_id).or_default().push(record);
    }
    let local = homeboy_core::local_gate_admission::snapshot().unwrap_or_default();
    let mut cooks = groups
        .into_iter()
        .filter_map(|(cook_id, records)| {
            cook_row(store, cook_id, records, options, now, live, &local)
        })
        .collect::<Vec<_>>();
    cooks.sort_by(|a, b| {
        b.submitted_at
            .cmp(&a.submitted_at)
            .then_with(|| a.cook_id.cmp(&b.cook_id))
    });
    CookList {
        schema: COOK_LIST_SCHEMA,
        count: cooks.len(),
        next_cursor: None,
        cooks: EntityRows::new(cooks),
    }
}

fn cook_row(
    store: &AgentTaskLifecycleStore,
    cook_id: String,
    mut records: Vec<AgentTaskRunRecord>,
    options: &CookListOptions,
    now: DateTime<Utc>,
    live: &SupervisorJobs,
    local: &serde_json::Value,
) -> Option<CookListRow> {
    // The Cook's own record first, then its attempts newest first.
    records.sort_by(|a, b| {
        (b.run_id == cook_id)
            .cmp(&(a.run_id == cook_id))
            .then_with(|| b.submitted_at.cmp(&a.submitted_at))
    });
    let owner = records.first()?;
    let mut identity = discovery_identity(owner);
    for attempt in &records[1..] {
        if identity.repo.is_some() && identity.task_url.is_some() {
            break;
        }
        let attempt = discovery_identity(attempt);
        identity.repo = identity.repo.or(attempt.repo);
        identity.task_url = identity.task_url.or(attempt.task_url);
    }
    if options
        .repo
        .as_ref()
        .is_some_and(|repo| identity.repo.as_ref() != Some(repo))
        || options.task_url.as_deref().is_some_and(|url| {
            !matches_task_url(identity.task_url.as_deref(), url)
                && !records
                    .iter()
                    .any(|record| matches_task_url(published_pr_url(record).as_deref(), url))
        })
    {
        return None;
    }
    let (phase, waiting_for, waiting_detail) = cook_phase(&records, now);
    let submitted_at = records
        .iter()
        .map(|record| record.submitted_at.as_str())
        .min()
        .unwrap_or_default()
        .to_string();
    let last_update = records
        .iter()
        .filter_map(|record| record.updated_at.clone())
        .max_by_key(|at| parse(at));
    let admission_wait =
        homeboy_core::local_gate_admission::waiting_cook(local, &[&cook_id, &owner.run_id])
            .or_else(|| records.iter().find_map(super::admission_queue_blocker));
    // A detached Cook's root stores the settled state, not the declaration.
    // Follow the durable alias: its current attempt may be outside this page.
    let agent_blocked_next_action = if owner.state().is_terminal() && owner.run_id == cook_id {
        store
            .read_cook_status_record(&cook_id)
            .ok()
            .as_ref()
            .unwrap_or(owner)
            .agent_blocked_next_action()
            .map(str::to_owned)
    } else {
        owner.agent_blocked_next_action().map(str::to_owned)
    };
    Some(CookListRow {
        agent_blocked_next_action,
        repo: identity.repo,
        task_url: identity.task_url,
        phase,
        state: crate::orchestration::run_state(owner),
        placement: serde_json::to_value(crate::orchestration::placement(owner)).unwrap_or_default(),
        elapsed_seconds: cook_elapsed_seconds(owner, now),
        pr_url: records.iter().find_map(published_pr_url),
        waiting_for,
        waiting_detail,
        admission_wait,
        liveness: classify_liveness(owner, now, live).as_str(),
        attempts: records
            .iter()
            .filter(|record| record.run_id != cook_id)
            .map(|record| record.run_id.clone())
            .collect(),
        age_seconds: seconds_since(&submitted_at, now),
        last_update_age_seconds: last_update.as_deref().and_then(|at| seconds_since(at, now)),
        last_update,
        submitted_at,
        cook_id,
    })
}

/// The Cook phase and, when it is held, what it waits on. The first record
/// (Cook, then attempts) that names a wait or a live phase decides.
fn cook_phase(
    records: &[AgentTaskRunRecord],
    now: DateTime<Utc>,
) -> (String, Option<String>, Option<String>) {
    for record in records {
        if let Some(admission) = record.unmaterialized_admission() {
            if let Some(wait) = claimed_admission_step(record, admission.state) {
                return wait;
            }
            let held = matches!(
                admission.state,
                UnmaterializedAdmissionState::BlockedRunnerUnavailable
                    | UnmaterializedAdmissionState::BlockedRunnerStale
            );
            return (
                "admission".to_string(),
                Some(admission.state.as_str().to_string()),
                held.then(|| admission.reason.clone())
                    .filter(|reason| !reason.is_empty()),
            );
        }
        if let Some(wait) = cook_pre_provider_wait_at(record, now) {
            let text = |key: &str| wait[key].as_str().map(str::to_string);
            return (
                text("phase").unwrap_or_else(|| "setup".to_string()),
                text("waiting_for"),
                text("detail"),
            );
        }
        if let Some(live) = cook_live_phase_at(record, now) {
            return (live.phase, None, None);
        }
        if let Some(phase) = crate::orchestration::phase(record) {
            return (phase, None, None);
        }
    }
    let mut phase = CookRunPhase::of_execution(records[0].state());
    for record in records {
        match CookRunPhase::of_execution(record.state()) {
            CookRunPhase::Running => {
                phase = CookRunPhase::Running;
                break;
            }
            CookRunPhase::Queued => phase = CookRunPhase::Queued,
            _ => {}
        }
    }
    (phase.as_str().to_string(), None, None)
}

/// A queued admission that a live execution step has already claimed is not
/// waiting in the daemon's queue: the step is running the Cook's pre-attempt
/// work (destination resolution, Lab placement, readiness probes, source
/// materialization). Reporting it as `queued` made a Cook blocked on Lab gate
/// capacity or a slow source push look like it was never admitted.
fn claimed_admission_step(
    record: &AgentTaskRunRecord,
    state: UnmaterializedAdmissionState,
) -> Option<(String, Option<String>, Option<String>)> {
    if state != UnmaterializedAdmissionState::Queued
        || record.state() != homeboy_lifecycle_contract::RunExecutionState::Running
        || !record.has_live_execution_step_owner()
    {
        return None;
    }
    let detail = record
        .current_execution_step_process()
        .and_then(|step| step.job_id.as_deref())
        .map(|job| format!("admission step running pre-attempt setup (step job {job})"))
        .unwrap_or_else(|| "admission step running pre-attempt setup".to_string());
    Some((
        "admission".to_string(),
        Some("admission_step".to_string()),
        Some(detail),
    ))
}

pub fn cook_elapsed_seconds(record: &AgentTaskRunRecord, now: DateTime<Utc>) -> Option<u64> {
    let end = record
        .lifecycle
        .execution
        .finished_at
        .as_deref()
        .and_then(parse)
        .unwrap_or(now);
    seconds_since(&record.submitted_at, end)
}

fn parse(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn seconds_since(at: &str, now: DateTime<Utc>) -> Option<u64> {
    u64::try_from(now.signed_duration_since(parse(at)?).num_seconds()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_task_lifecycle;
    use homeboy_lifecycle_contract::RunExecutionState;

    fn admission_root(state: RunExecutionState, step: bool) -> AgentTaskRunRecord {
        let mut record = AgentTaskRunRecord::new_queued(
            "claimed-admission",
            "plan",
            "/tmp/plan.json",
            "2026-12-04T00:00:00Z",
        );
        record.set_unmaterialized_admission_for_test(
            UnmaterializedAdmissionState::Queued,
            "admitted to homeboy-lab; waiting for execution scheduling",
            serde_json::json!({}),
        );
        if step {
            agent_task_lifecycle::record_execution_step_fixture(&mut record, "claimed-admission");
        }
        record.set_state_for_test(state);
        record
    }

    #[test]
    fn queued_admission_claimed_by_a_live_step_is_not_reported_as_queued() {
        let record = admission_root(RunExecutionState::Running, true);
        let (phase, waiting_for, detail) = cook_phase(&[record], Utc::now());
        assert_eq!(phase, "admission");
        assert_eq!(waiting_for.as_deref(), Some("admission_step"));
        assert!(detail.unwrap().contains("fixture-job"));
    }

    #[test]
    fn unclaimed_queued_admission_still_reports_queued() {
        let record = admission_root(RunExecutionState::Queued, false);
        let (phase, waiting_for, _) = cook_phase(&[record], Utc::now());
        assert_eq!(phase, "admission");
        assert_eq!(waiting_for.as_deref(), Some("queued"));
    }
}
