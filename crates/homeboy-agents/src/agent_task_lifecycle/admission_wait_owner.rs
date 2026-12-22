//! A live owner that is only waiting for admission does not own its run
//! (#20094).
//!
//! A Cook driver blocked in Lab admission holds its Cook while doing no work.
//! Its [`AdmissionWait`] records the waiting process; [`admission_waiting_owner_at`]
//! is the one decision that such an owner has waited past
//! [`ADMISSION_WAIT_TAKEOVER_SECONDS`]: the run classification reads it so
//! `recover` becomes legal, and [`take_over_admission_waiting_owner_in_store`]
//! is the one takeover every `recover` path performs before it claims the run,
//! committing an [`AdmissionWaitTakeover`] receipt through the typed
//! [`AgentTaskAdvance::AdmissionWaitTakeover`] transition.
//!
//! [`AgentTaskAdvance::AdmissionWaitTakeover`]: super::AgentTaskAdvance::AdmissionWaitTakeover

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::run_owner::{OwnerLiveness, ProcessOwner};
use super::AgentTaskRunRecord;

pub const ADMISSION_WAITING_OWNER_SCHEMA: &str = "homeboy/agent-task-admission-waiting-owner/v1";

/// How long a live owner may sit in admission before `recover` may take the
/// run over from it.
pub const ADMISSION_WAIT_TAKEOVER_SECONDS: u64 = 15 * 60;

/// A queued attempt's wait for Lab admission. Written only by
/// [`AgentTaskLifecycleStore::record_admission_wait`].
///
/// [`AgentTaskLifecycleStore::record_admission_wait`]: super::AgentTaskLifecycleStore::record_admission_wait
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionWait {
    pub started_at: String,
    /// The admission refusal last observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<String>,
    /// The Cook driver that only waits. A Lab handoff records none: its step
    /// already owns the attempt, so `recover` cannot take the wait over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<ProcessOwner>,
}

impl AdmissionWait {
    /// A wait since `started_at` that this process owns.
    pub(crate) fn owned(started_at: &str, blocker: &str) -> Self {
        Self {
            started_at: started_at.to_string(),
            blocker: Some(blocker.to_string()),
            owner: Some(ProcessOwner::current()),
        }
    }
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
    let wait = record.admission_wait()?;
    let owner = wait.owner.as_ref()?;
    let started = DateTime::parse_from_rfc3339(&wait.started_at)
        .ok()?
        .with_timezone(&Utc);
    let waited_seconds = (now - started).num_seconds().max(0) as u64;
    if waited_seconds < ADMISSION_WAIT_TAKEOVER_SECONDS {
        return None;
    }
    if owner.liveness() != OwnerLiveness::Live {
        return None;
    }
    let owner_pid = owner.pid;
    Some(AdmissionWaitingOwner {
        schema: ADMISSION_WAITING_OWNER_SCHEMA.to_string(),
        owner_pid,
        waiting_since: wait.started_at.clone(),
        waited_seconds,
        threshold_seconds: ADMISSION_WAIT_TAKEOVER_SECONDS,
        blocker: wait.blocker.clone(),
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
            record.set_admission_wait(write, None);
            record.set_admission_wait_takeover(write, receipt.clone());
            record.updated_at = Some(super::now_timestamp());
            true
        },
    )?;
    Ok(Some(owner))
}
