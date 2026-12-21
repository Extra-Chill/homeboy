//! Cross-process intake pause for schema-changing controller replacement.
use super::*;

/// Holds the intake pause until promotion or refusal is finished. The OS also
/// releases it if the upgrade process dies. Never unlink the lock inode.
pub struct SchemaDrain {
    _lock: File,
}

impl SchemaDrain {
    pub fn begin() -> Result<Self> {
        // Serialize with admissions already making their durable decision.
        let _fence = acquire_daemon_job_admission_fence()?;
        let path = lock_path()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| Error::internal_io(e.to_string(), Some("open schema drain".into())))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(paused_error()),
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(Error::internal_io(
                    e.to_string(),
                    Some("lock schema drain".into()),
                ))
            }
        }
        Ok(Self { _lock: lock })
    }

    /// An older resident daemon would ignore the pause, so an empty snapshot
    /// alone cannot authorize promotion while it is serving.
    pub fn verify_resident_support(&self) -> Result<()> {
        let status = read_status()?;
        if !status.running {
            return Ok(());
        }
        let supported = status.state.as_ref().is_some_and(|state| {
            let nonce = Uuid::new_v4().to_string();
            reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .and_then(|client| {
                    client
                        .get(format!(
                            "http://{}/lifecycle/identity?nonce={nonce}",
                            state.address
                        ))
                        .send()
                })
                .and_then(|response| response.error_for_status()?.json::<serde_json::Value>())
                .is_ok_and(|response| {
                    let body = &response["data"];
                    body["schema_drain"] == true
                        && body["nonce"] == nonce
                        && body["daemon"]["lease_id"] == state.lease_id
                })
        });
        if supported {
            return Ok(());
        }
        Err(Error::validation_invalid_argument(
            "controller_upgrade",
            "the resident daemon does not acknowledge schema drain; converge it to the current controller build before retrying",
            None,
            Some(vec!["Run: homeboy daemon ensure-running".to_string()]),
        ))
    }
}

fn lock_path() -> Result<PathBuf> {
    Ok(paths::daemon_state_file()?.with_extension("schema-drain.lock"))
}

pub(crate) fn paused() -> bool {
    let probe = || -> Result<bool> {
        let lock = match OpenOptions::new().read(true).write(true).open(lock_path()?) {
            Ok(lock) => lock,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(Error::internal_io(
                    e.to_string(),
                    Some("read schema drain".into()),
                ))
            }
        };
        match lock.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(e)) => Err(Error::internal_io(
                e.to_string(),
                Some("probe schema drain".into()),
            )),
        }
    };
    probe().unwrap_or(true)
}

pub(super) fn paused_error() -> Error {
    Error::validation_invalid_argument(
        "controller_upgrade",
        "controller intake is paused for an observation schema upgrade; retry after the upgrade",
        None,
        None,
    )
    .with_retryable(true)
}

/// An owned continuation may be needed for live work to finish. This does
/// not permit a new root, nor a child of an unstarted root, to take a slot.
pub(super) fn holds_controller_job(
    state: &crate::api_jobs::ControllerJobState,
    store: &JobStore,
) -> bool {
    if !paused() {
        return false;
    }
    if state.parent_job_id.is_some_and(|id| {
        store
            .get(id)
            .is_ok_and(|job| job.status == JobStatus::Running)
    }) {
        return false;
    }
    !matches!(state.job_type.as_str(), "step" | "work")
        || !owns_running_run(store, state.linked_durable_run_id.as_deref())
}

pub(crate) fn owns_running_run(store: &JobStore, linked: Option<&str>) -> bool {
    linked.is_some_and(|id| {
        store
            .active_daemon_job_recovery_evidence(None)
            .iter()
            .any(|job| {
                job.status == JobStatus::Running && job.linked_durable_run_id.as_deref() == Some(id)
            })
    })
}
