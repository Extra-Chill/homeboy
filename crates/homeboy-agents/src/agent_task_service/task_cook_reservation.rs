//! Durable slice-head reservations per task URL (#20565).
//!
//! `agent-task cook --detach` returns before the detached Cook persists any
//! record, so the persisted history cannot show a sibling launched seconds
//! earlier. Task-URL admission therefore runs under one exclusive per-task-URL
//! file lock, and every admitted Cook writes its slice identity here before the
//! lock is released. A second admission for the same task URL waits for the
//! lock and sees the first Cook's head and prompt identity.
//!
//! A reservation stops counting once its Cook is terminal. A Cook that never
//! wrote a lifecycle record (its launch died before the handoff) frees the
//! task URL after [`UNRECORDED_RESERVATION_TTL_SECS`]. Released entries are
//! pruned on the next admission for the task URL.

use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::cook_recipe::CookRecipeStore;
use crate::agent_task_lifecycle::{AgentTaskLifecycleStore, CookRunPhase, CookRunStatus};
use homeboy_core::cook_status::CookStatus;
use homeboy_core::{Error, Result};

/// How long a reservation whose Cook never wrote a lifecycle record holds its
/// task URL. A live launch writes its handoff record within seconds.
const UNRECORDED_RESERVATION_TTL_SECS: u64 = 15 * 60;

/// The slice identity one admitted Cook holds for its task URL.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct TaskCookReservation {
    pub cook_id: String,
    #[serde(default)]
    pub head: Option<String>,
    #[serde(default)]
    pub prompt_ref: Option<String>,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub gates: Vec<String>,
    pub reserved_at: u64,
}

/// Exclusive admission for one task URL. The OS releases the lock if the
/// admitting process dies.
pub(super) struct TaskCookReservationLock {
    _lock: File,
    path: PathBuf,
}

impl TaskCookReservationLock {
    /// Take the task URL's admission lock, blocking until a concurrent
    /// admission for the same task URL has recorded its reservation.
    pub fn acquire(task_key: &str) -> Result<Self> {
        use fs4::fs_std::FileExt;

        let digest = format!("{:x}", Sha256::digest(task_key.as_bytes()));
        let root = CookRecipeStore::from_current_data_root()?
            .data_root()
            .join("agent-task-task-reservations");
        fs::create_dir_all(&root).map_err(|error| {
            Error::internal_io(error.to_string(), Some(root.display().to_string()))
        })?;
        let path = root.join(format!("{digest}.json"));
        let lock_path = path.with_extension("lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(lock_path.display().to_string()))
            })?;
        lock.lock_exclusive().map_err(|error| {
            Error::internal_io(error.to_string(), Some(lock_path.display().to_string()))
        })?;
        Ok(Self { _lock: lock, path })
    }

    /// The reservations still holding the task URL, each with the in-flight
    /// status a refusal or follow reports. Released reservations are dropped.
    pub fn held(&self, lifecycle: &AgentTaskLifecycleStore) -> Vec<(TaskCookReservation, Value)> {
        let now = now_secs();
        self.read()
            .into_iter()
            .filter_map(|reservation| {
                let status = reservation_status(lifecycle, &reservation, now)?;
                Some((reservation, status))
            })
            .collect()
    }

    /// Record `reservation`, replacing the Cook's earlier one and pruning
    /// reservations that no longer hold the task URL.
    pub fn record(
        &self,
        lifecycle: &AgentTaskLifecycleStore,
        reservation: TaskCookReservation,
    ) -> Result<()> {
        let mut held: Vec<TaskCookReservation> = self
            .held(lifecycle)
            .into_iter()
            .map(|(held, _)| held)
            .filter(|held| held.cook_id != reservation.cook_id)
            .collect();
        held.push(reservation);
        homeboy_core::engine::local_files::write_json_file_owner_only(&self.path, &held)
    }

    fn read(&self) -> Vec<TaskCookReservation> {
        fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }
}

/// The in-flight status of a reserved Cook, or `None` once it released the
/// task URL. A Cook with a lifecycle record holds it while
/// [`super::cook_admission_key::in_flight_cook`] says so; one without a record
/// is still launching until the reservation expires.
fn reservation_status(
    lifecycle: &AgentTaskLifecycleStore,
    reservation: &TaskCookReservation,
    now: u64,
) -> Option<Value> {
    let cook = reservation.cook_id.as_str();
    if super::cook_observation_in_store(lifecycle, cook).is_ok() {
        return super::cook_admission_key::in_flight_cook(lifecycle, cook);
    }
    (now.saturating_sub(reservation.reserved_at) < UNRECORDED_RESERVATION_TTL_SECS).then(|| {
        json!({
            "cook_id": cook,
            "run_id": cook,
            "status": CookRunStatus::Cook(CookStatus::InFlight),
            "phase": CookRunPhase::Queued,
        })
    })
}

pub(super) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}
