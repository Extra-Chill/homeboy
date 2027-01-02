//! One candidate materialization/bundling step at a time per controller.
//!
//! Parallel Cook children each bundle a candidate (`git bundle create`, whose
//! `pack-objects` is the controller's largest memory burst). Running them at
//! once pushed a shared controller over its memory limit (#20319), so every
//! candidate bundling step queues on one controller-wide lock instead.

use std::fs::{self, File, OpenOptions};

use homeboy_core::{paths, Error, Result};

/// Held for the duration of one candidate materialization/bundling step.
/// Dropping it lets the next queued step proceed.
#[derive(Debug)]
pub struct CandidateBundlingGuard {
    _lock: File,
}

/// Block until this process owns the controller's candidate bundling step.
pub(crate) fn serialize_candidate_bundling() -> Result<CandidateBundlingGuard> {
    lock_candidate_bundling(None)
}

/// Serialize controller bundle creation, checking for cancellation while queued.
pub fn lock_candidate_bundling(
    checkpoint: Option<&dyn Fn() -> Result<()>>,
) -> Result<CandidateBundlingGuard> {
    use fs4::fs_std::FileExt;

    let root = paths::controller_scratch_store()?;
    fs::create_dir_all(&root)
        .map_err(|error| Error::internal_io(error.to_string(), Some(root.display().to_string())))?;
    let lock_path = root.join("candidate-bundling.lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|error| {
            Error::internal_io(error.to_string(), Some(lock_path.display().to_string()))
        })?;
    let lock_error = |error: std::io::Error| {
        Error::internal_io(error.to_string(), Some(lock_path.display().to_string()))
    };
    if let Some(checkpoint) = checkpoint {
        loop {
            checkpoint()?;
            if lock.try_lock_exclusive().map_err(lock_error)? {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    } else {
        lock.lock_exclusive().map_err(lock_error)?;
    }
    Ok(CandidateBundlingGuard { _lock: lock })
}
