//! `agent-task list --active`: one row per in-flight Cook (#19802).
//!
//! A thin view over the indexed active set `runs list --kind agent-task
//! --active` reads. Attempt records fold into the Cook that owns them, and
//! each row reads its phase and wait reason from the projections status
//! already owns ([`cook_pre_provider_wait_at`], [`cook_live_phase_at`]). One
//! pass over the store; nothing here recomputes a per-Cook status.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use homeboy_core::{EntityRows, Result};
use serde::Serialize;

use super::cook_pre_provider_wait_at;
use super::discovery::{discovery_identity, is_fixture_runner_record};
use crate::agent_task_lifecycle::cook_run_state::classify_liveness;
use crate::agent_task_lifecycle::run_owner::SupervisorJobs;
use crate::agent_task_lifecycle::{
    cook_live_phase_at, AgentTaskLifecycleStore, AgentTaskRunRecord, CookRunPhase,
    UnmaterializedAdmissionState,
};

pub const IN_FLIGHT_COOK_LIST_SCHEMA: &str = "homeboy/agent-task-cook-list/v1";

/// Filters for [`list_in_flight_cooks`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InFlightCookListOptions {
    pub repo: Option<String>,
    pub task_url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InFlightCookList {
    pub schema: &'static str,
    pub count: usize,
    /// One row per Cook, under `data.entities` (#14876).
    #[serde(flatten)]
    pub cooks: EntityRows<InFlightCook>,
}

/// One in-flight Cook with its attempts folded in.
#[derive(Debug, Clone, Serialize)]
pub struct InFlightCook {
    pub cook_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_url: Option<String>,
    /// The Cook phase (`setup`, `gating`, `publishing`, …), not the
    /// lifecycle `state`.
    pub phase: String,
    /// Stable token naming what a held Cook waits on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_detail: Option<String>,
    /// Liveness of the record that carries the Cook (active/stale/...).
    pub liveness: &'static str,
    /// In-flight attempt run ids folded into this Cook, newest first.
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

/// In-flight Cooks across every repo, newest first.
pub fn list_in_flight_cooks(options: InFlightCookListOptions) -> Result<InFlightCookList> {
    let store = AgentTaskLifecycleStore::from_environment()?;
    let (records, _) = store.read_active_records()?;
    Ok(in_flight_cooks(
        records,
        &options,
        Utc::now(),
        &SupervisorJobs::read(),
    ))
}

fn in_flight_cooks(
    records: Vec<AgentTaskRunRecord>,
    options: &InFlightCookListOptions,
    now: DateTime<Utc>,
    live: &SupervisorJobs,
) -> InFlightCookList {
    let mut seen = BTreeSet::new();
    let mut groups: BTreeMap<String, Vec<AgentTaskRunRecord>> = BTreeMap::new();
    for record in records {
        if !seen.insert(record.run_id.clone()) || is_fixture_runner_record(&record) {
            continue;
        }
        let cook_id = record.metadata["cook_id"]
            .as_str()
            .filter(|cook| !cook.is_empty())
            .unwrap_or(&record.run_id)
            .to_string();
        groups.entry(cook_id).or_default().push(record);
    }
    let mut cooks = groups
        .into_iter()
        .filter_map(|(cook_id, records)| cook_row(cook_id, records, options, now, live))
        .collect::<Vec<_>>();
    cooks.sort_by(|a, b| {
        b.submitted_at
            .cmp(&a.submitted_at)
            .then_with(|| a.cook_id.cmp(&b.cook_id))
    });
    InFlightCookList {
        schema: IN_FLIGHT_COOK_LIST_SCHEMA,
        count: cooks.len(),
        cooks: EntityRows::new(cooks),
    }
}

fn cook_row(
    cook_id: String,
    mut records: Vec<AgentTaskRunRecord>,
    options: &InFlightCookListOptions,
    now: DateTime<Utc>,
    live: &SupervisorJobs,
) -> Option<InFlightCook> {
    // The Cook's own record first, then its attempts newest first.
    records.sort_by(|a, b| {
        (b.run_id == cook_id)
            .cmp(&(a.run_id == cook_id))
            .then_with(|| b.submitted_at.cmp(&a.submitted_at))
    });
    let owner = records.first()?;
    let identity = discovery_identity(owner);
    if options
        .repo
        .as_deref()
        .is_some_and(|repo| identity.repo.as_deref() != Some(repo))
        || options
            .task_url
            .as_deref()
            .is_some_and(|url| identity.task_url.as_deref() != Some(url))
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
    Some(InFlightCook {
        repo: identity.repo,
        task_url: identity.task_url,
        phase,
        waiting_for,
        waiting_detail,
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
    }
    let phase = records
        .iter()
        .map(|record| CookRunPhase::of_execution(record.state()))
        .find(|phase| *phase == CookRunPhase::Running)
        .unwrap_or(CookRunPhase::Queued);
    (phase.as_str().to_string(), None, None)
}

fn parse(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn seconds_since(at: &str, now: DateTime<Utc>) -> Option<u64> {
    u64::try_from(now.signed_duration_since(parse(at)?).num_seconds()).ok()
}
