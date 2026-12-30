//! Durable slice-head reservations per task URL (#20565).
//!
//! `agent-task cook` returns before the detached Cook persists any
//! record, so the persisted history cannot show a sibling launched seconds
//! earlier. Task-URL admission therefore runs under one exclusive per-task-URL
//! file lock, and every admitted Cook writes its slice identity here before the
//! lock is released. A second admission for the same task URL waits for the
//! lock and sees the first Cook's head and prompt identity.
//!
//! Once a Cook has a lifecycle record, history owns its admission identity and
//! the next sweep removes the reservation. Until then, it holds the task URL
//! while the launcher that
//! reserved it is alive (or, when its liveness cannot be observed, for
//! [`UNRECORDED_RESERVATION_TTL_SECS`]). `status` and `history` report that
//! launching Cook from its reservation, so the Cook a duplicate launch follows
//! is never "not found" (#20791).
//!
//! A refused launch removes its own reservation without recording a Cook.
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
    sanitize_run_id, AgentTaskLifecycleStore, CookRunPhase, CookRunStatus, ProcessOwner,
    TaskCookSlice,
};
use homeboy_core::cook_status::CookStatus;
use homeboy_core::observation::ObservationStore;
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

pub(super) fn gate_ref(gate: &str) -> String {
    homeboy_engine_primitives::content_hash::sha256_hex(gate.as_bytes())
}

impl TaskCookReservation {
    pub fn launching_status(&self) -> Value {
        unrecorded_status(self, ReservationState::Launching)
    }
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
    observations: &ObservationStore,
    reservation: &TaskCookReservation,
    now: u64,
) -> Result<ReservationState> {
    if AgentTaskLifecycleStore::record_exists_in_observations(
        observations,
        &sanitize_run_id(&reservation.cook_id),
        true,
    )? {
        return Ok(ReservationState::Recorded);
    }
    let liveness = reservation
        .launcher
        .as_ref()
        .filter(|launcher| launcher.start_identity.is_some())
        .map(ProcessOwner::liveness);
    Ok(match liveness {
        Some(OwnerLiveness::Dead) => {
            ReservationState::Abandoned(AbandonedAdmission::LauncherExited)
        }
        Some(OwnerLiveness::Live) => ReservationState::Launching,
        _ if now.saturating_sub(reservation.reserved_at) < UNRECORDED_RESERVATION_TTL_SECS => {
            ReservationState::Launching
        }
        _ => ReservationState::Abandoned(AbandonedAdmission::ReservationExpired),
    })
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
        loop {
            let lock = Self::open_lock(&path)?;
            lock.lock_exclusive().map_err(|error| {
                Error::internal_io(error.to_string(), Some(path.display().to_string()))
            })?;
            if Self::is_current_lock(&path, &lock)? {
                return Ok(Self { _lock: lock, path });
            }
        }
    }

    /// Take the admission lock of an existing reservation file without
    /// waiting, or `None` while an admission holds it.
    fn try_acquire_path(path: PathBuf) -> Result<Option<Self>> {
        use fs4::fs_std::FileExt;

        let lock = Self::open_lock(&path)?;
        match lock.try_lock_exclusive() {
            Ok(true) if Self::is_current_lock(&path, &lock)? => {
                Ok(Some(Self { _lock: lock, path }))
            }
            Ok(_) => Ok(None),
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

    // The sweep can unlink an idle lock while an admission waits on it.
    // Check the inode after acquiring so a waiter never uses a retired lock.
    #[cfg(unix)]
    fn is_current_lock(path: &std::path::Path, lock: &File) -> Result<bool> {
        use std::os::unix::fs::MetadataExt;

        let lock_path = path.with_extension("lock");
        let result = (|| -> std::io::Result<bool> {
            let opened = lock.metadata()?;
            let current = fs::metadata(&lock_path)?;
            Ok(opened.dev() == current.dev() && opened.ino() == current.ino())
        })();
        match result {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            other => other.map_err(|error| {
                Error::internal_io(error.to_string(), Some(lock_path.display().to_string()))
            }),
        }
    }

    #[cfg(not(unix))]
    fn is_current_lock(_path: &std::path::Path, _lock: &File) -> Result<bool> {
        Ok(true)
    }

    /// Release recorded and abandoned entries under the admission lock. Only
    /// unrecorded Cooks still launching are returned to admission dedupe.
    pub fn settle(
        &self,
        lifecycle: &AgentTaskLifecycleStore,
        observations: &ObservationStore,
    ) -> Result<Vec<TaskCookReservation>> {
        let now = now_secs();
        let reservations = read_reservations(&self.path)?;
        let count = reservations.len();
        let mut held = Vec::new();
        for reservation in reservations {
            match reservation_state(observations, &reservation, now)? {
                ReservationState::Recorded => {}
                ReservationState::Launching => held.push(reservation),
                ReservationState::Abandoned(reason) => {
                    record_abandoned(lifecycle, &reservation, reason)?;
                }
            }
        }
        if held.is_empty() {
            remove_reservation_file(&self.path)?;
        } else if held.len() != count {
            homeboy_core::engine::local_files::write_json_file_owner_only(&self.path, &held)?;
        }
        Ok(held)
    }

    /// Remove only the refused Cook, without settling any of the other entries.
    pub fn remove(&self, cook_id: &str) -> Result<()> {
        let mut held = read_reservations(&self.path)?;
        let count = held.len();
        held.retain(|entry| entry.cook_id != cook_id);
        if held.len() == count {
            Ok(())
        } else if held.is_empty() {
            remove_reservation_file(&self.path)
        } else {
            homeboy_core::engine::local_files::write_json_file_owner_only(&self.path, &held)
        }
    }

    /// Record a new admission alongside the still-launching Cooks.
    pub fn record(
        &self,
        mut held: Vec<TaskCookReservation>,
        reservation: TaskCookReservation,
    ) -> Result<()> {
        held.retain(|entry| entry.cook_id != reservation.cook_id);
        held.push(reservation);
        homeboy_core::engine::local_files::write_json_file_owner_only(&self.path, &held)
    }
}

#[cfg(unix)]
impl Drop for TaskCookReservationLock {
    fn drop(&mut self) {
        // Unlink only while we own the lock, after removing the entries.
        if matches!(self.path.try_exists(), Ok(false)) {
            let _ = fs::remove_file(self.path.with_extension("lock"));
        }
    }
}

fn remove_reservation_file(path: &std::path::Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::internal_io(
            error.to_string(),
            Some(path.display().to_string()),
        )),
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

fn read_reservations(path: &std::path::Path) -> Result<Vec<TaskCookReservation>> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| {
            Error::internal_json(error.to_string(), Some(path.display().to_string()))
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(Error::internal_io(
            error.to_string(),
            Some(path.display().to_string()),
        )),
    }
}

fn reservation_files(root: &std::path::Path, include_idle_locks: bool) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(Error::internal_io(
                error.to_string(),
                Some(root.display().to_string()),
            ))
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(root.display().to_string()))
            })?
            .path();
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("json") => files.push(path),
            // Retire old sidecars left by admissions or interrupted sweeps.
            Some("lock")
                if cfg!(unix) && include_idle_locks && !path.with_extension("json").exists() =>
            {
                files.push(path.with_extension("json"));
            }
            _ => {}
        }
    }
    Ok(files)
}

/// Capture the reservation identity in a detached handoff's initial row, so
/// task history can dedupe it as soon as that row replaces the reservation.
pub(crate) fn handoff_task_slice(
    lifecycle: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<Option<TaskCookSlice>> {
    let root = lifecycle.data_root().join("agent-task-task-reservations");
    for path in reservation_files(&root, false)? {
        if let Some(entry) = read_reservations(&path)?
            .into_iter()
            .find(|entry| sanitize_run_id(&entry.cook_id) == cook_id)
        {
            return Ok(entry.task_url.map(|task_url| TaskCookSlice {
                task_url,
                head: entry.head,
                prompt_ref: entry.prompt_ref,
                base: entry.base,
                gate_refs: entry.gates.iter().map(|gate| gate_ref(gate)).collect(),
            }));
        }
    }
    Ok(None)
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
}

/// The status of an admitted Cook that has no lifecycle record yet, read from
/// its task reservation without taking any lock: launching while its launcher
/// is admitting it, or abandoned with the machine-readable reason the next
/// sweep records durably. `None` when no reservation names the Cook or the
/// Cook has a record (#20791).
pub fn unrecorded_cook_admission_status(cook_id: &str) -> Result<Option<Value>> {
    let lifecycle = AgentTaskLifecycleStore::from_environment()?;
    let now = now_secs();
    for path in reservation_files(&reservations_root()?, false)? {
        if let Some(reservation) = read_reservations(&path)?
            .into_iter()
            .find(|reservation| reservation.cook_id == cook_id)
        {
            let observations = lifecycle.open_observation_readonly()?;
            return Ok(match reservation_state(&observations, &reservation, now)? {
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
    let reservations = read_reservations(&path)?;
    if reservations.is_empty() {
        return Ok(Vec::new());
    }
    let observations = lifecycle.open_observation_readonly()?;
    let mut unrecorded = Vec::new();
    for reservation in reservations {
        let state = reservation_state(&observations, &reservation, now)?;
        if state != ReservationState::Recorded {
            unrecorded.push((reservation, state));
        }
    }
    Ok(unrecorded)
}

/// Release recorded reservations and record abandoned admissions across all
/// task URLs. Skip URLs whose admission lock is held by another process.
pub(crate) fn settle_task_cook_reservations(lifecycle: &AgentTaskLifecycleStore) -> Result<()> {
    let files = reservation_files(
        &lifecycle.data_root().join("agent-task-task-reservations"),
        true,
    )?;
    if files.is_empty() {
        return Ok(());
    }
    let observations = lifecycle.open_observation_readonly()?;
    for path in files {
        if let Some(lock) = TaskCookReservationLock::try_acquire_path(path)? {
            if let Err(error) = lock.settle(lifecycle, &observations) {
                eprintln!(
                    "homeboy: could not settle Cook reservations: {}",
                    error.message
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn set_reservation_launcher_for_test(
    task_key: &str,
    cook_id: &str,
    launcher: ProcessOwner,
) {
    let path = reservation_path(&reservations_root().unwrap(), task_key);
    let mut reservations = read_reservations(&path).unwrap();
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
