use super::*;

pub(super) mod incremental;
mod source_checkout;
mod source_stamps;
pub(super) use source_checkout::SourceCheckout;
use source_checkout::{ORIGIN, SOURCE};
pub(super) use source_stamps::confirm;
pub(super) use source_stamps::{PENDING_STAMP, SOURCE_STAMP};

pub(super) const POOL_SLOTS: usize = 2;

/// Reuse a target in place, exclusively, without sharing writable inodes or
/// copying artifacts. Busy slots are skipped; overflow and non-Git gates get
/// a cold private target rather than waiting behind another build.
/// Pass a workspace root only when Homeboy materialized it for this gate.
pub fn acquire_gate_cargo_target(
    owner: &str,
    cwd: &Path,
    environment: &BTreeMap<String, String>,
    workspace: Option<&Path>,
) -> Result<ManagedCargoTarget> {
    let Some(workspace) = workspace.filter(|path| {
        cfg!(any(target_os = "linux", target_os = "macos"))
            && fs::symlink_metadata(path.join(".git")).is_ok_and(|meta| meta.is_dir())
    }) else {
        return acquire_isolated_cargo_target(owner, cwd, None);
    };
    let Some(workspace) = workspace
        .parent()
        .zip(workspace.file_name())
        .and_then(|(parent, name)| Some(parent.canonicalize().ok()?.join(name)))
    else {
        return acquire_isolated_cargo_target(owner, cwd, None);
    };
    let Some(source_lock) = lock_gate_source(&workspace).ok().flatten() else {
        return acquire_isolated_cargo_target(owner, cwd, None);
    };
    let declared = environment
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect::<Vec<_>>();
    let compatibility = cargo_target_compatibility(cwd, &declared);
    let root = shared_cargo_target_root()?;
    admit_shared_cargo_target(&root)?;
    let root = root
        .canonicalize()
        .map_err(|error| io_error(error, "resolve gate target root"))?;
    for slot in 0..POOL_SLOTS {
        // Old fingerprints can name checkouts outside the slot.
        let slot_owner = format!("{owner}:gate-pool-v3:{}:{slot}", compatibility.identity());
        if let Some(lease) = try_lease(&root, &slot_owner)? {
            let slot = lease.target_dir();
            if let Err(error) = SourceCheckout::recover(slot, &workspace) {
                crate::log_status!("cargo", "Gate pool slot recovery skipped: {error}");
                continue;
            }
            let Some(source) = SourceCheckout::begin(slot, &workspace)
                .map_err(|error| io_error(error, "prepare gate source exchange"))?
            else {
                // The workspace may still be exchanged into a later slot.
                continue;
            };
            if !source_stamps::prepare(source.source(), slot)? {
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
                gate_source: Some(source),
                _lease: Some(lease),
                _source_lock: Some(source_lock),
            });
        }
    }
    acquire_isolated_cargo_target(owner, cwd, None)
}

fn lock_gate_source(workspace: &Path) -> std::io::Result<Option<File>> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(workspace.join(".git/homeboy-gate-source.lock"))?;
    Ok(lock.try_lock_exclusive()?.then_some(lock))
}

pub(super) fn has_candidate(slot: &Path) -> bool {
    !sidecar_absent(slot, SOURCE) && is_gate_slot(slot)
}

pub(in crate::cleanup) fn is_source_entry(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == SOURCE) && path.parent().is_some_and(is_gate_slot)
}

fn is_gate_slot(slot: &Path) -> bool {
    // A missing recovery record does not make a known slot safe to delete.
    !sidecar_absent(slot, ORIGIN)
        || read_owner(slot).is_some_and(|owner| owner.contains(":gate-pool-v3:"))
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
