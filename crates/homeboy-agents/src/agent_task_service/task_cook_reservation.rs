//! Durable slice-head reservations per task URL (#20565).
//!
//! `agent-task cook --detach` returns before the detached Cook persists any
//! record, so the persisted history cannot show a sibling launched seconds
//! earlier. Task-URL admission therefore runs under one exclusive per-task-URL
//! file lock, and every admitted Cook writes its slice identity here before the
//! lock is released. A second admission for the same task URL waits for the
//! lock and sees the first Cook's head and prompt identity.
//!
//! A reservation stops counting once its Cook is terminal. A Cook that has not
//! written a lifecycle record yet holds the task URL while the launcher that
//! reserved it is alive (or, when its liveness cannot be observed, for
//! [`UNRECORDED_RESERVATION_TTL_SECS`]). `status` and `history` report that
//! launching Cook from its reservation, so the Cook a duplicate launch follows
//! is never "not found" (#20791).
//!
//! A launcher that exits or is killed before recording its Cook (a client
//! timeout during admission) abandons it. The next admission for the task URL,
//! or the reconcile sweep, leaves a terminal lifecycle record naming the
//! machine-readable reason before pruning the reservation, so the dropped
//! admission is diagnosable and its completion notification fires.

use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::cook_recipe::CookRecipeStore;
use crate::agent_task_lifecycle::run_owner::OwnerLiveness;
use crate::agent_task_lifecycle::{
    AgentTaskLifecycleStore, CookRunPhase, CookRunStatus, ProcessOwner,
};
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
    /// The task URL the Cook was admitted for.
    #[serde(default)]
    pub task_url: Option<String>,
    /// The process that admitted the Cook and must record it.
    #[serde(default)]
    pub launcher: Option<ProcessOwner>,
}

/// Why a reserved Cook released its task URL without ever writing a
/// lifecycle record (#20791).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AbandonedAdmission {
    /// The launcher exited or was killed (for example by a client timeout)
    /// before it recorded the Cook.
    LauncherExited,
    /// The launcher's liveness is unobservable and the reservation outlived
    /// [`UNRECORDED_RESERVATION_TTL_SECS`].
    ReservationExpired,
}

impl AbandonedAdmission {
    /// The machine-readable reason the terminal record and status carry.
    pub fn code(self) -> &'static str {
        match self {
            Self::LauncherExited => "admission_launcher_exited",
            Self::ReservationExpired => "admission_reservation_expired",
        }
    }

    fn message(self, reservation: &TaskCookReservation) -> String {
        let pid = reservation
            .launcher
            .as_ref()
            .map(|launcher| format!(" (pid {})", launcher.pid))
            .unwrap_or_default();
        let detail = match self {
            Self::LauncherExited => format!(
                "the launcher{pid} that admitted this Cook exited before recording it; no provider ran"
            ),
            Self::ReservationExpired => format!(
                "the launcher{pid} did not record this Cook within {} seconds of admission; no provider ran",
                UNRECORDED_RESERVATION_TTL_SECS
            ),
        };
        format!("{}: {detail}", self.code())
    }
}

/// What a reservation says about its Cook. The one answer admission dedupe,
/// `status`, `history` and the reconcile sweep read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReservationState {
    /// The Cook has a lifecycle record; the record decides.
    Recorded,
    /// The Cook has no record yet and its launcher is still admitting it.
    Launching,
    /// The Cook has no record and never will from this launcher.
    Abandoned(AbandonedAdmission),
}

fn reservation_state(
    lifecycle: &AgentTaskLifecycleStore,
    reservation: &TaskCookReservation,
    now: u64,
) -> ReservationState {
    if super::cook_observation_in_store(lifecycle, &reservation.cook_id).is_ok() {
        return ReservationState::Recorded;
    }
    let liveness = reservation
        .launcher
        .as_ref()
        .filter(|launcher| launcher.start_identity.is_some())
        .map(ProcessOwner::liveness);
    match liveness {
        Some(OwnerLiveness::Dead) => {
            ReservationState::Abandoned(AbandonedAdmission::LauncherExited)
        }
        Some(OwnerLiveness::Live) => ReservationState::Launching,
        _ if now.saturating_sub(reservation.reserved_at) < UNRECORDED_RESERVATION_TTL_SECS => {
            ReservationState::Launching
        }
        _ => ReservationState::Abandoned(AbandonedAdmission::ReservationExpired),
    }
}

/// The status of a reserved Cook that has no lifecycle record, as a duplicate
/// launch follows it and `status` reports it.
fn unrecorded_status(reservation: &TaskCookReservation, state: ReservationState) -> Value {
    let cook = reservation.cook_id.as_str();
    let mut status = json!({
        "schema": "homeboy/agent-task-cook/v1",
        "cook_id": cook,
        "run_id": cook,
        "task_url": reservation.task_url,
        "status_command": format!("homeboy agent-task status {cook}"),
    });
    let admission = json!({
        "reserved_at": reservation.reserved_at,
        "launcher_pid": reservation.launcher.as_ref().map(|launcher| launcher.pid),
        "head": reservation.head,
    });
    match state {
        ReservationState::Abandoned(reason) => {
            status["status"] = json!("failed");
            status["phase"] = json!("admission_abandoned");
            status["lifecycle_state"] = json!("admission_abandoned");
            status["failure_class"] = json!(reason.code());
            status["summary"] = json!(reason.message(reservation));
            status["admission"] = admission;
            status["admission"]["state"] = json!("abandoned");
            status["admission"]["reason"] = json!(reason.code());
        }
        _ => {
            status["status"] = json!(CookRunStatus::Cook(CookStatus::InFlight));
            status["phase"] = json!(CookRunPhase::Queued);
            status["lifecycle_state"] = json!("admission_reserved_without_lifecycle_record");
            status["summary"] = json!(format!(
                "Cook {cook} is admitted for its task and its launcher is recording it; no lifecycle record yet"
            ));
            status["admission"] = admission;
            status["admission"]["state"] = json!("launching");
        }
    }
    status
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

        let root = reservations_root()?;
        fs::create_dir_all(&root).map_err(|error| {
            Error::internal_io(error.to_string(), Some(root.display().to_string()))
        })?;
        let path = reservation_path(&root, task_key);
        let lock = Self::open_lock(&path)?;
        lock.lock_exclusive().map_err(|error| {
            Error::internal_io(error.to_string(), Some(path.display().to_string()))
        })?;
        Ok(Self { _lock: lock, path })
    }

    /// Take the admission lock of an existing reservation file without
    /// waiting, or `None` while an admission holds it.
    fn try_acquire_path(path: PathBuf) -> Result<Option<Self>> {
        use fs4::fs_std::FileExt;

        let lock = Self::open_lock(&path)?;
        match lock.try_lock_exclusive() {
            Ok(true) => Ok(Some(Self { _lock: lock, path })),
            Ok(false) => Ok(None),
            Err(error) => Err(Error::internal_io(
                error.to_string(),
                Some(path.display().to_string()),
            )),
        }
    }

    fn open_lock(path: &std::path::Path) -> Result<File> {
        let lock_path = path.with_extension("lock");
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(lock_path.display().to_string()))
            })
    }

    /// The reservations still holding the task URL, each with the in-flight
    /// status a refusal or follow reports. Released reservations are dropped;
    /// an abandoned one first leaves its Cook's terminal record.
    pub fn held(&self, lifecycle: &AgentTaskLifecycleStore) -> Vec<(TaskCookReservation, Value)> {
        let now = now_secs();
        let mut held = Vec::new();
        for reservation in read_reservations(&self.path) {
            let cook = reservation.cook_id.as_str();
            match reservation_state(lifecycle, &reservation, now) {
                ReservationState::Recorded => {
                    if let Some(status) = super::cook_admission_key::in_flight_cook(lifecycle, cook)
                    {
                        held.push((reservation, status));
                    }
                }
                state @ ReservationState::Launching => {
                    let status = unrecorded_status(&reservation, state);
                    held.push((reservation, status));
                }
                ReservationState::Abandoned(reason) => {
                    if let Err(error) = record_abandoned(lifecycle, &reservation, reason) {
                        // The task URL is released either way; a later sweep
                        // retries the record only while the entry remains.
                        eprintln!(
                            "homeboy: could not record abandoned Cook admission {cook}: {}",
                            error.message
                        );
                    }
                }
            }
        }
        held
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

    /// Rewrite the file with only the reservations still holding the task URL.
    fn prune(&self, lifecycle: &AgentTaskLifecycleStore) -> Result<()> {
        let held: Vec<TaskCookReservation> = self
            .held(lifecycle)
            .into_iter()
            .map(|(held, _)| held)
            .collect();
        homeboy_core::engine::local_files::write_json_file_owner_only(&self.path, &held)
    }
}

fn reservations_root() -> Result<PathBuf> {
    Ok(CookRecipeStore::from_current_data_root()?
        .data_root()
        .join("agent-task-task-reservations"))
}

fn reservation_path(root: &std::path::Path, task_key: &str) -> PathBuf {
    let digest = format!("{:x}", Sha256::digest(task_key.as_bytes()));
    root.join(format!("{digest}.json"))
}

fn read_reservations(path: &std::path::Path) -> Vec<TaskCookReservation> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn reservation_files() -> Result<Vec<PathBuf>> {
    let root = reservations_root()?;
    let Ok(entries) = fs::read_dir(&root) else {
        return Ok(Vec::new());
    };
    Ok(entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect())
}

/// Leave the terminal lifecycle record of a Cook whose admission was abandoned
/// before it wrote one, carrying the task URL `history` matches on.
fn record_abandoned(
    lifecycle: &AgentTaskLifecycleStore,
    reservation: &TaskCookReservation,
    reason: AbandonedAdmission,
) -> Result<()> {
    let binding = json!({
        "request_ref": format!("abandoned-task-cook-admission:{}", reservation.cook_id),
        "source": { "task_refs": reservation.task_url.iter().collect::<Vec<_>>() },
        "head": reservation.head,
        "base": reservation.base,
        "task": { "prompt_ref": reservation.prompt_ref },
        "abandoned_admission": {
            "reason": reason.code(),
            "reserved_at": reservation.reserved_at,
            "launcher_pid": reservation.launcher.as_ref().map(|launcher| launcher.pid),
        },
    });
    crate::agent_task_lifecycle::record_abandoned_cook_admission_in_store(
        lifecycle,
        &reservation.cook_id,
        binding,
        &reason.message(reservation),
    )
    .map(|_| ())
}

/// The status of an admitted Cook that has no lifecycle record yet, read from
/// its task reservation without taking any lock: launching while its launcher
/// is admitting it, or abandoned with the machine-readable reason the next
/// sweep records durably. `None` when no reservation names the Cook or the
/// Cook has a record (#20791).
pub fn unrecorded_cook_admission_status(cook_id: &str) -> Result<Option<Value>> {
    let lifecycle = AgentTaskLifecycleStore::from_environment()?;
    let now = now_secs();
    for path in reservation_files()? {
        if let Some(reservation) = read_reservations(&path)
            .into_iter()
            .find(|reservation| reservation.cook_id == cook_id)
        {
            return Ok(match reservation_state(&lifecycle, &reservation, now) {
                ReservationState::Recorded => None,
                state => Some(unrecorded_status(&reservation, state)),
            });
        }
    }
    Ok(None)
}

/// The reserved Cooks for one task URL that have no lifecycle record yet,
/// each with its state, read without taking the admission lock.
pub(super) fn unrecorded_task_cooks(
    lifecycle: &AgentTaskLifecycleStore,
    task_key: &str,
) -> Result<Vec<(TaskCookReservation, ReservationState)>> {
    let now = now_secs();
    let path = reservation_path(&reservations_root()?, task_key);
    Ok(read_reservations(&path)
        .into_iter()
        .filter_map(
            |reservation| match reservation_state(lifecycle, &reservation, now) {
                ReservationState::Recorded => None,
                state => Some((reservation, state)),
            },
        )
        .collect())
}

/// Record every abandoned admission and prune released reservations across
/// all task URLs. A task URL whose admission lock is held is skipped; its
/// admission prunes it. Returns the Cooks newly recorded as abandoned.
pub(crate) fn settle_abandoned_task_cook_reservations(
    lifecycle: &AgentTaskLifecycleStore,
) -> Result<Vec<String>> {
    let now = now_secs();
    let mut settled = Vec::new();
    for path in reservation_files()? {
        let abandoned: Vec<String> = read_reservations(&path)
            .into_iter()
            .filter(|reservation| {
                matches!(
                    reservation_state(lifecycle, reservation, now),
                    ReservationState::Abandoned(_)
                )
            })
            .map(|reservation| reservation.cook_id)
            .collect();
        if abandoned.is_empty() {
            continue;
        }
        let Some(lock) = TaskCookReservationLock::try_acquire_path(path)? else {
            continue;
        };
        lock.prune(lifecycle)?;
        settled.extend(
            abandoned
                .into_iter()
                .filter(|cook| lifecycle.read_record(cook).is_ok()),
        );
    }
    Ok(settled)
}

#[cfg(test)]
pub(super) fn set_reservation_launcher_for_test(
    task_key: &str,
    cook_id: &str,
    launcher: ProcessOwner,
) {
    let path = reservation_path(&reservations_root().unwrap(), task_key);
    let mut reservations = read_reservations(&path);
    for reservation in &mut reservations {
        if reservation.cook_id == cook_id {
            reservation.launcher = Some(launcher.clone());
        }
    }
    homeboy_core::engine::local_files::write_json_file_owner_only(&path, &reservations).unwrap();
}

pub(super) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}
