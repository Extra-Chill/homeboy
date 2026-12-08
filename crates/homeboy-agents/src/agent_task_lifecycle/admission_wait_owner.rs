//! A live owner that is only waiting for admission does not own its run
//! (#20094).
//!
//! A Cook driver blocked in Lab admission holds its Cook while doing no work.
//! [`pending_admission_wait`] is the one writer of that wait
//! (`lab_admission_wait`), recording the waiting process; [`admission_waiting_owner_at`]
//! is the one decision that such an owner has waited past
//! [`ADMISSION_WAIT_TAKEOVER_SECONDS`]: the run classification reads it so
//! `recover` becomes legal, and [`take_over_admission_waiting_owner_in_store`]
//! is the one takeover every `recover` path performs before it claims the run,
//! committing an [`AdmissionWaitTakeover`] receipt through the typed
//! [`AgentTaskAdvance::AdmissionWaitTakeover`] transition.
//!
//! [`AgentTaskAdvance::AdmissionWaitTakeover`]: super::AgentTaskAdvance::AdmissionWaitTakeover

use chrono::{DateTime, Utc};
use homeboy_core::pending_admission::PendingAdmission;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::run_owner::{OwnerLiveness, ProcessOwner};
use super::AgentTaskRunRecord;

pub const ADMISSION_WAITING_OWNER_SCHEMA: &str = "homeboy/agent-task-admission-waiting-owner/v1";

/// How long a live owner may sit in admission before `recover` may take the
/// run over from it.
pub const ADMISSION_WAIT_TAKEOVER_SECONDS: u64 = 15 * 60;

/// The `lab_admission_wait` entry the current process records while it waits
/// for admission since `started_at`, refused with `blocker`.
pub(crate) fn pending_admission_wait(started_at: &str, blocker: &str) -> serde_json::Value {
    PendingAdmission {
        since: Some(started_at.to_string()),
        ..PendingAdmission::held(Some(blocker))
    }
    .record(json!({ "owner": ProcessOwner::current() }))
}

/// A live run owner that has only been waiting for admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionWaitingOwner {
    pub schema: String,
    pub owner_pid: u32,
    /// When the owner started waiting.
    pub waiting_since: String,
    pub waited_seconds: u64,
    pub threshold_seconds: u64,
    /// The admission refusal the owner last observed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocker: Option<String>,
}

impl AdmissionWaitingOwner {
    /// `owner pid 42 has only waited for admission for 75.0m (threshold 15.0m): …`
    pub fn describe(&self) -> String {
        let mut line = format!(
            "owner pid {} has only waited for admission for {:.1}m (threshold {:.1}m)",
            self.owner_pid,
            self.waited_seconds as f64 / 60.0,
            self.threshold_seconds as f64 / 60.0
        );
        if let Some(blocker) = &self.blocker {
            line.push_str(&format!(": {blocker}"));
        }
        line
    }
}

/// Durable receipt that `recover` took the run over from an owner that was
/// only waiting for admission. Written only by
/// [`take_over_admission_waiting_owner_in_store`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionWaitTakeover {
    pub owner: AdmissionWaitingOwner,
    pub taken_over_at: String,
}

/// The run's live waiting process when it has only waited for admission past the
/// takeover threshold.
pub fn admission_waiting_owner(record: &AgentTaskRunRecord) -> Option<AdmissionWaitingOwner> {
    admission_waiting_owner_at(record, Utc::now())
}

pub(crate) fn admission_waiting_owner_at(
    record: &AgentTaskRunRecord,
    now: DateTime<Utc>,
) -> Option<AdmissionWaitingOwner> {
    if record.state().is_terminal() {
        return None;
    }
    let wait = record.metadata.get("lab_admission_wait")?;
    let pending = PendingAdmission::read(wait)?;
    let waiting_since = pending.since?;
    let started = DateTime::parse_from_rfc3339(&waiting_since)
        .ok()?
        .with_timezone(&Utc);
    let waited_seconds = (now - started).num_seconds().max(0) as u64;
    if waited_seconds < ADMISSION_WAIT_TAKEOVER_SECONDS {
        return None;
    }
    let owner = serde_json::from_value::<ProcessOwner>(wait["owner"].clone()).ok()?;
    if owner.liveness() != OwnerLiveness::Live {
        return None;
    }
    let owner_pid = owner.pid;
    Some(AdmissionWaitingOwner {
        schema: ADMISSION_WAITING_OWNER_SCHEMA.to_string(),
        owner_pid,
        waiting_since,
        waited_seconds,
        threshold_seconds: ADMISSION_WAIT_TAKEOVER_SECONDS,
        blocker: pending.reason,
    })
}

/// Take `run_id` over from an owner that is only waiting for admission.
/// Re-reads the record (a missing record has no owner) and, only while the owner still qualifies, terminates
/// its process tree within the bounded SIGTERM grace, then records the
/// takeover and clears the wait so the caller can claim the run.
pub fn take_over_admission_waiting_owner_in_store(
    lifecycle_store: &super::AgentTaskLifecycleStore,
    run_id: &str,
) -> homeboy_core::Result<Option<AdmissionWaitingOwner>> {
    let Ok(record) = lifecycle_store.read_record(run_id) else {
        return Ok(None);
    };
    let Some(owner) = admission_waiting_owner(&record) else {
        return Ok(None);
    };
    if owner.owner_pid != std::process::id() {
        let termination = homeboy_core::process::terminate_process_tree(
            owner.owner_pid,
            homeboy_core::process::PROCESS_TREE_SIGTERM_GRACE,
        )?;
        if !termination.surviving_pids.is_empty() {
            return Err(homeboy_core::Error::validation_invalid_argument(
                "run_id",
                format!(
                    "admission-waiting owner pid {} survived termination: {:?}",
                    owner.owner_pid, termination.surviving_pids
                ),
                Some(run_id.to_string()),
                None,
            ));
        }
    }
    let receipt = AdmissionWaitTakeover {
        owner: owner.clone(),
        taken_over_at: Utc::now().to_rfc3339(),
    };
    lifecycle_store.advance_when(
        run_id,
        super::AgentTaskAdvance::AdmissionWaitTakeover,
        |record, write| {
            if let Some(metadata) = record.metadata.as_object_mut() {
                metadata.remove("lab_admission_wait");
            }
            record.set_admission_wait_takeover(write, receipt.clone());
            record.updated_at = Some(super::now_timestamp());
            true
        },
    )?;
    Ok(Some(owner))
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_lifecycle_contract::RunExecutionState;

    #[test]
    fn waiting_owner_reads_the_written_and_the_legacy_wait_record() {
        let started = "2026-01-01T00:00:00Z";
        let blocker = "runner homeboy-lab cannot accept jobs (capacity_reached)";
        let legacy = json!({
            "status": homeboy_core::pending_admission::PENDING_RESOURCE_ADMISSION,
            "started_at": started, "blocker": blocker, "owner": ProcessOwner::current(),
        });
        let now = DateTime::parse_from_rfc3339("2026-01-01T01:15:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let owners = [pending_admission_wait(started, blocker), legacy].map(|wait| {
            let mut record: AgentTaskRunRecord = serde_json::from_value(json!({
                "schema": "homeboy/agent-task-run/v1", "run_id": "run", "plan_id": "plan",
                "state": RunExecutionState::Queued, "submitted_at": started,
                "plan_path": "/plan",
            }))
            .expect("record");
            record.metadata = json!({ "lab_admission_wait": wait });
            admission_waiting_owner_at(&record, now).expect("waiting owner")
        });
        assert_eq!(owners[0], owners[1]);
        assert_eq!(owners[0].blocker.as_deref(), Some(blocker));
        assert_eq!(owners[0].waiting_since, started);
    }
}
