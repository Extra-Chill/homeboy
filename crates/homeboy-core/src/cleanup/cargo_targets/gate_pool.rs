use super::*;

pub(super) const SOURCE_STAMP: &str = ".homeboy-gate-source-stamp.json";
pub(super) const PENDING_STAMP: &str = ".homeboy-gate-source-stamp.pending";
const POOL_SLOTS: usize = 2;

#[derive(Serialize, Deserialize)]
struct SourceStamp {
    tree: String,
    modified: SystemTime,
}

/// Reuse a target in place, exclusively, without sharing writable inodes or
/// copying artifacts. Busy slots are skipped; overflow and non-Git gates get
/// a cold private target rather than waiting behind another build.
/// The caller must hold exclusive access to source timestamps when passing a
/// tree, and the tree must describe the entire Git worktree.
pub fn acquire_gate_cargo_target(
    owner: &str,
    cwd: &Path,
    environment: &BTreeMap<String, String>,
    tree: Option<(&Path, &str)>,
) -> Result<ManagedCargoTarget> {
    let Some((workspace, tree)) = tree else {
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
        let slot_owner = format!("{owner}:gate-pool-v1:{}:{slot}", compatibility.identity());
        if let Some(lease) = try_lease(&root, &slot_owner)? {
            // Cargo clean may remove its entire output directory. Keep the
            // exclusive lease and source marker in the parent it does not own.
            let target_dir = lease.target_dir().join("target");
            fs::create_dir_all(&target_dir)
                .map_err(|error| io_error(error, "create gate target output"))?;
            stamp_sources(workspace, lease.target_dir(), tree)?;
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

pub(super) fn confirm_stamp(target: &Path) -> Result<()> {
    fs::rename(target.join(PENDING_STAMP), target.join(SOURCE_STAMP))
        .map_err(|error| io_error(error, "confirm gate source stamp"))
}

fn stamp_sources(workspace: &Path, target: &Path, tree: &str) -> Result<()> {
    let marker = target.join(SOURCE_STAMP);
    let previous: Option<SourceStamp> = fs::read(&marker)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    match fs::remove_file(&marker) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error, "invalidate gate source stamp")),
    }
    let stamp = match previous {
        Some(stamp) if stamp.tree == tree => stamp,
        _ => SourceStamp {
            tree: tree.to_owned(),
            // A new tree must invalidate workspace fingerprints even when the
            // controller supplied older source mtimes. Registry sources keep
            // their own timestamps, so unchanged dependencies can stay warm.
            modified: SystemTime::now(),
        },
    };
    let paths = crate::git::run_git_bytes_with_env(
        workspace,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
        "list gate source inputs",
        &[],
    )?;
    for path in paths
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        #[cfg(unix)]
        let path = std::ffi::OsStr::from_bytes(path);
        #[cfg(unix)]
        use std::os::unix::ffi::OsStrExt;
        #[cfg(not(unix))]
        let path = std::str::from_utf8(path)
            .map_err(|error| Error::internal_io(error.to_string(), None))?;
        let path = workspace.join(path);
        // canonicalize also detects a tracked directory replaced by a symlink.
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue; // e.g. a locally deleted tracked input
        };
        if metadata.is_file()
            && metadata.modified().ok() != Some(stamp.modified)
            && path
                .canonicalize()
                .is_ok_and(|resolved| resolved.starts_with(workspace))
        {
            File::open(&path)
                .and_then(|file| file.set_modified(stamp.modified))
                .map_err(|error| io_error(error, "stamp gate source input"))?;
        }
    }
    let bytes = serde_json::to_vec(&stamp)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    fs::write(target.join(PENDING_STAMP), bytes)
        .map_err(|error| io_error(error, "record pending gate source stamp"))
}
