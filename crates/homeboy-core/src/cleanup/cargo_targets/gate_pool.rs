use super::*;

mod source_stamps;
pub(super) use source_stamps::confirm;
pub(super) use source_stamps::{PENDING_STAMP, SOURCE_STAMP};

pub(super) const POOL_SLOTS: usize = 2;

/// Reuse a target in place, exclusively, without sharing writable inodes or
/// copying artifacts. Busy slots are skipped; overflow and non-Git gates get
/// a cold private target rather than waiting behind another build.
/// The caller must hold exclusive access to source timestamps when passing a
/// Git worktree root, and keep it locked until the command and confirmation end.
pub fn acquire_gate_cargo_target(
    owner: &str,
    cwd: &Path,
    environment: &BTreeMap<String, String>,
    workspace: Option<&Path>,
) -> Result<ManagedCargoTarget> {
    let Some(workspace) = workspace else {
        return acquire_isolated_cargo_target(owner, cwd, None);
    };
    let declared = environment
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect::<Vec<_>>();
    let compatibility = cargo_target_compatibility(cwd, &declared);
    let root = shared_cargo_target_root()?;
    admit_shared_cargo_target(&root)?;
    for slot in 0..POOL_SLOTS {
        let slot_owner = format!("{owner}:gate-pool-v2:{}:{slot}", compatibility.identity());
        if let Some(lease) = try_lease(&root, &slot_owner)? {
            if !source_stamps::prepare(workspace, lease.target_dir())? {
                continue;
            }
            // Cargo clean may remove its entire output directory. Keep the
            // exclusive lease and source stamps in the parent it does not own.
            let target_dir = lease.target_dir().join("target");
            fs::create_dir_all(&target_dir)
                .map_err(|error| io_error(error, "create gate target output"))?;
            retain_recent_shared_cargo_targets(&root, &[lease.target_dir()]);
            return Ok(ManagedCargoTarget {
                target_dir,
                resolution: "pooled",
                owner: owner.to_owned(),
                promote_to: None,
                _lease: Some(lease),
            });
        }
    }
    acquire_isolated_cargo_target(owner, cwd, None)
}

fn try_lease(root: &Path, owner: &str) -> Result<Option<SharedCargoTargetLease>> {
    let target_dir = shared_store_dir(root, owner);
    fs::create_dir_all(&target_dir).map_err(|error| io_error(error, "create gate target slot"))?;
    let lock_path = target_dir.join(LOCK_FILE);
    let lock = match OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error, "open gate target slot lock")),
    };
    if !lock
        .try_lock_exclusive()
        .map_err(|error| io_error(error, "lock gate target slot"))?
    {
        return Ok(None);
    }
    // Cleanup can unlink the lock between open and flock. Do not use a slot
    // if the acquired lock belongs to an old generation of that directory.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let held = lock
            .metadata()
            .map_err(|error| io_error(error, "stat gate target lock"))?;
        if !fs::metadata(&lock_path)
            .is_ok_and(|current| (current.dev(), current.ino()) == (held.dev(), held.ino()))
        {
            return Ok(None);
        }
    }
    let lease = SharedCargoTargetLease { target_dir, lock };
    write_lifecycle(lease.target_dir(), Some(owner), SystemTime::now())?;
    Ok(Some(lease))
}
