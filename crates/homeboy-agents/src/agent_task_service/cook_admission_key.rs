//! Idempotent Cook admission by caller-supplied key (#18450).
//!
//! A Cook submitted with an admission key owns that key while it is in
//! flight. A second submission with the same key returns the in-flight Cook's
//! identity instead of admitting another. Once the Cook is terminal, the key is
//! free again. The check and the claim run under one exclusive per-key file
//! lock held across durable admission, so concurrent submitters admit exactly
//! one Cook.

use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::cook_recipe::CookRecipeStore;
use crate::agent_task_lifecycle::{AgentTaskLifecycleStore, CookRunState, CookRunStatus};
use homeboy_core::cook_status::CookStatus;
use homeboy_core::{Error, Result};

/// Plan metadata field carrying the caller's admission key.
pub const COOK_ADMISSION_KEY_METADATA: &str = "cook_admission_key";
/// Error detail naming the in-flight Cook that already owns a key.
pub(super) const ADMITTED_COOK_DETAIL: &str = "admission_key_admitted_cook";

/// Exclusive ownership of one admission key for the duration of admission.
/// The OS releases the lock if the controller dies mid-admission.
pub struct CookAdmissionKeyGuard {
    _lock: File,
    claim_path: PathBuf,
    key: String,
}

impl CookAdmissionKeyGuard {
    /// Record `cook_id` as the key's owner. Call once admission is durable.
    pub fn claim(self, cook_id: &str) -> Result<()> {
        homeboy_core::engine::local_files::write_json_file_owner_only(
            &self.claim_path,
            &json!({ "admission_key": self.key, "cook_id": cook_id }),
        )
    }
}

/// Take the key's admission lock. Fails with [`ADMITTED_COOK_DETAIL`] when an
/// in-flight Cook already owns the key.
pub(super) fn acquire(
    store: &CookRecipeStore,
    lifecycle: &AgentTaskLifecycleStore,
    key: &str,
    cook_id: &str,
) -> Result<CookAdmissionKeyGuard> {
    use fs4::fs_std::FileExt;

    let claim_path = claim_path(store, key);
    let root = claim_path.parent().expect("key claim directory");
    fs::create_dir_all(root)
        .map_err(|error| Error::internal_io(error.to_string(), Some(root.display().to_string())))?;
    let lock_path = claim_path.with_extension("lock");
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
    check_owner(store, lifecycle, key, cook_id)?;
    Ok(CookAdmissionKeyGuard {
        _lock: lock,
        claim_path,
        key: key.to_string(),
    })
}

fn claim_path(store: &CookRecipeStore, key: &str) -> PathBuf {
    let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
    store
        .data_root()
        .join("agent-task-cook-admission-keys")
        .join(format!("{digest}.json"))
}

/// Read-only lookup before placement. Durable admission repeats the ownership
/// check under the per-key lock to arbitrate racing submissions.
pub fn precheck_cook_admission_key(
    key: &str,
    cook_id: Option<&str>,
) -> Result<Option<super::AgentTaskCookReport>> {
    let store = CookRecipeStore::from_current_data_root()?;
    let lifecycle = AgentTaskLifecycleStore::from_environment()?;
    match check_owner(&store, &lifecycle, key, cook_id.unwrap_or_default()) {
        Ok(()) => Ok(None),
        Err(error) => admitted_cook_report(&store, &lifecycle, &error)
            .map(|report| Some(report.value))
            .ok_or(error),
    }
}

pub(super) fn admitted_cook_report(
    store: &CookRecipeStore,
    lifecycle: &AgentTaskLifecycleStore,
    error: &Error,
) -> Option<super::AgentTaskRunResult<super::AgentTaskCookReport>> {
    use super::cook_promotion::{cook_report, CookReportInput};
    let admitted = error.details.get(ADMITTED_COOK_DETAIL)?;
    Some(cook_report(
        store,
        lifecycle,
        CookReportInput {
            cook_id: admitted["cook_id"].as_str()?.to_string(),
            status: CookStatus::deserialize(&admitted["status"]).unwrap_or(CookStatus::InFlight),
            disposition: super::CookDisposition::InFlight,
            attempts: Vec::new(),
            finalization: None,
            stop_reason: Some(error.message.clone()),
            exit_code: 0,
            invocation_latest_run_id: admitted["run_id"].as_str(),
        },
    ))
}

pub enum CookAdmissionKeyClaim {
    Available(CookAdmissionKeyGuard),
    InFlight(Box<super::AgentTaskCookReport>),
}

/// Lock the key while publishing a queued Cook, or report the current owner
/// if another submitter claimed it after the early lookup.
pub fn acquire_cook_admission_key(key: &str, cook_id: &str) -> Result<CookAdmissionKeyClaim> {
    let store = CookRecipeStore::from_current_data_root()?;
    let lifecycle = AgentTaskLifecycleStore::from_environment()?;
    match acquire(&store, &lifecycle, key, cook_id) {
        Ok(guard) => Ok(CookAdmissionKeyClaim::Available(guard)),
        Err(error) => admitted_cook_report(&store, &lifecycle, &error)
            .map(|report| CookAdmissionKeyClaim::InFlight(Box::new(report.value)))
            .ok_or(error),
    }
}

fn check_owner(
    store: &CookRecipeStore,
    lifecycle: &AgentTaskLifecycleStore,
    key: &str,
    cook_id: &str,
) -> Result<()> {
    let owner = fs::read_to_string(claim_path(store, key))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|claim| claim["cook_id"].as_str().map(str::to_string));
    if let Some(admitted) = owner
        .filter(|owner| owner != cook_id)
        .and_then(|owner| in_flight_cook(store, lifecycle, &owner))
    {
        let mut error = Error::validation_invalid_argument(
            "admission_key",
            format!(
                "admission key is held by in-flight Cook `{}`",
                admitted["cook_id"].as_str().unwrap_or_default()
            ),
            Some(key.to_string()),
            None,
        );
        error.details[ADMITTED_COOK_DETAIL] = admitted;
        return Err(error);
    }
    Ok(())
}

/// The identity and status of `cook_id` while it is in flight. A Cook whose
/// admission never became durable, that is terminal, or whose mission is
/// fenced frees the key: one cancel is terminal for the Cook (#19738).
pub(super) fn in_flight_cook(
    store: &CookRecipeStore,
    lifecycle: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Option<Value> {
    let record = super::cook_observation_in_store(lifecycle, cook_id).ok()?;
    if crate::agent_task_lifecycle::cook_cancellation_fence(lifecycle, &record).is_some() {
        return None;
    }
    let state = CookRunState::of(&record);
    let driven = store.cook_driver_held(cook_id).unwrap_or(false);
    if !driven && !state.phase.is_in_flight() {
        return None;
    }
    let status = if state.phase.is_in_flight() {
        state.status
    } else {
        CookRunStatus::Cook(CookStatus::InFlight)
    };
    Some(json!({
        "cook_id": cook_id,
        "run_id": record.run_id,
        "status": status,
        "phase": state.phase,
    }))
}
