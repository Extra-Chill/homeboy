//! Reconstructable caches stored under the existing runtime-temp retention policy.

use super::*;
use fs4::fs_std::FileExt;

pub(super) const PRODUCER: &str = "shared-runtime-cache";

pub struct SharedRuntimeCache {
    path: PathBuf,
    _lease: fs::File,
}

impl SharedRuntimeCache {
    /// Concurrent users hold shared leases; runtime-temp cleanup uses an
    /// exclusive lease before deleting an entry under its age and byte policy.
    pub fn acquire(name: &str) -> Result<Self> {
        Self::acquire_in_root(&runtime_root()?, name)
    }

    /// Acquire a lease under an explicitly selected runtime-temp root, for
    /// callers that must not fall back to the operator's data root.
    pub fn acquire_in_root(root: &Path, name: &str) -> Result<Self> {
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(Error::invalid_argument(
                "cache",
                "invalid runtime cache name",
            ));
        }
        fs::create_dir_all(root).map_err(lease_error)?;
        let name = format!("cache-{name}");
        let path = root.join(&name);
        for _ in 0..3 {
            if !path.exists() {
                match managed_run_temp_dir_in_root(
                    root,
                    &name,
                    &name,
                    Some(PRODUCER),
                    TempPlacement::DataRoot,
                ) {
                    Ok((_, pin)) => drop(pin),
                    Err(error) if !path.exists() => return Err(error),
                    Err(_) => {} // Another gate published the cache first.
                }
            }
            let lease = match open_lease(&path) {
                Ok(lease) => lease,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(lease_error(error)),
            };
            FileExt::lock_shared(&lease).map_err(lease_error)?;
            // Cleanup may have removed this generation while we waited.
            if !same_directory(&lease, &path).map_err(lease_error)? {
                continue;
            }
            let owner = read_run_owner(&path)?;
            if !is_cache(&owner) {
                return Err(Error::internal_io("Invalid runtime cache ownership", None));
            }
            let record = open_use_record(&path).map_err(lease_error)?;
            record
                .set_modified(SystemTime::now())
                .map_err(lease_error)?;
            return Ok(Self {
                path,
                _lease: lease,
            });
        }
        Err(Error::internal_io(
            "Runtime cache was reclaimed during acquisition",
            None,
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

pub(super) fn is_cache(owner: &RuntimeRunOwner) -> bool {
    owner.producer.as_deref() == Some(PRODUCER)
}

pub(super) struct CacheEntry {
    path: PathBuf,
    owner: RuntimeRunOwner,
    last_used: SystemTime,
}

pub(super) fn inspect(root: &Path, path: &Path) -> Result<Option<CacheEntry>> {
    let Ok(owner) = read_run_owner(path) else {
        return Ok(None);
    };
    if !is_cache(&owner) || !path_is_within_root(path, root) {
        return Ok(None);
    }
    Ok(read_existing(last_used(path), || {
        format!("read cache use time {}", path.display())
    })?
    .map(|last_used| CacheEntry {
        path: path.to_owned(),
        owner,
        last_used,
    }))
}

fn idle_limit_seconds(sweep: &RuntimeSweep<'_>) -> u64 {
    if sweep.options.older_than_days == 0 {
        0
    } else {
        sweep.output.managed_older_than_days.saturating_mul(86_400)
    }
}

// Remove after v0.576.0. Older versions wrote this tree without leases or a
// last-use record. Only reclaim it; never open it for new hydration.
pub(super) fn reclaim_legacy_download_cache(sweep: &mut RuntimeSweep<'_>) -> Result<bool> {
    use crate::cleanup::path_usage::{measure_path, PathUsageOptions};

    if paths::hermetic_runtime_root().is_some() {
        return Ok(false);
    }
    let name = "dependency-download-cache";
    if sweep
        .options
        .prefix
        .is_some_and(|prefix| !name.starts_with(prefix))
    {
        return Ok(false);
    }
    let parent = paths::homeboy_data()?.join("controller-state");
    let path = parent.join(name);
    // Only consider the real, private directory older versions created.
    if !parent.symlink_metadata().is_ok_and(|meta| meta.is_dir()) || open_lease(&path).is_err() {
        return Ok(false);
    }
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(idle_limit_seconds(sweep)))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let usage = measure_path(&path, PathUsageOptions::default())?.usage;
    let Some(modified) = usage.newest_modified.filter(|modified| *modified <= cutoff) else {
        return Ok(false);
    };
    if sweep.page_spent() {
        return Ok(true);
    }
    let mut row = skip_row(&path);
    row.age_seconds = modified.elapsed().ok().map(|age| age.as_secs());
    row.size_bytes = usage.logical_bytes;
    row.allocated_bytes = usage.allocated_bytes;
    row.reason = "legacy dependency download cache exceeded idle age retention".into();
    let mut legacy = RuntimeSweep {
        root: &parent,
        cutoff,
        options: sweep.options,
        lock: sweep.lock,
        remover: sweep.remover,
        output: sweep.output,
    };
    let outcome = legacy.reclaim(&path, name, None, &mut row)?;
    legacy.output.totals.inspected_count += 1;
    legacy.output.rows.push(row);
    Ok(matches!(outcome, Visit::Pause))
}

pub(super) fn sweep(
    sweep: &mut RuntimeSweep<'_>,
    mut caches: Vec<CacheEntry>,
    after: &mut Option<String>,
) -> Result<bool> {
    if caches.is_empty() {
        return Ok(false);
    }
    if sweep.page_spent() {
        return Ok(true);
    }
    let limit = crate::defaults::load_config()
        .retention
        .shared_store_max_bytes;
    let age_limit = idle_limit_seconds(sweep);
    let now = SystemTime::now();
    caches.sort_by(|left, right| {
        left.last_used
            .cmp(&right.last_used)
            .then_with(|| left.path.cmp(&right.path))
    });
    let start = after
        .as_ref()
        .and_then(|after| {
            caches.iter().position(|cache| {
                cache
                    .path
                    .file_name()
                    .is_some_and(|name| name == after.as_str())
            })
        })
        .map_or(0, |index| index + 1);
    let mut remaining = 0u64;
    let mut rows = Vec::with_capacity(caches.len());
    for cache in &caches {
        let mut row = skip_row(&cache.path);
        sweep.measure(&cache.path, &mut row)?;
        remaining = remaining.saturating_add(row.size_bytes);
        rows.push(row);
    }
    for (index, (cache, mut row)) in caches.into_iter().zip(rows).enumerate() {
        let already_reported = index < start;
        if !already_reported && sweep.page_spent() {
            return Ok(true);
        }
        if sweep
            .options
            .prefix
            .is_some_and(|prefix| !managed_entry_matches_prefix(&cache.path, &row.name, prefix))
        {
            continue;
        }
        let age_seconds = now
            .duration_since(cache.last_used)
            .unwrap_or_default()
            .as_secs();
        row.owner_id = Some(cache.owner.owner_id.clone());
        row.owner_pid = Some(cache.owner.owner_pid);
        row.owner_state = Some(cache.owner.state.clone());
        row.producer = cache.owner.producer.clone();
        row.run_id = cache.owner.run_id.clone();
        row.age_seconds = Some(age_seconds);
        let reason = if age_seconds >= age_limit {
            Some("shared runtime cache exceeded idle age retention")
        } else if remaining > limit {
            Some("shared runtime cache exceeded shared byte retention (least recently used)")
        } else {
            None
        };
        let measured = row.size_bytes;
        let name = row.name.clone();
        // Hold the same exclusive lease from revalidation through removal.
        let lease = cache.cleanup_lease(age_seconds);
        if already_reported {
            if reason.is_some() && lease.is_ok() {
                remaining = remaining.saturating_sub(measured);
            }
            continue;
        }
        let outcome = match (lease, reason) {
            (Err(protection), _) => sweep.protect(&mut row, protection),
            (Ok(_lease), None) => sweep.protect(
                &mut row,
                "shared runtime cache is within idle age and byte retention".into(),
            ),
            (Ok(_lease), Some(reason)) => {
                let inspection = ManagedRunInspection {
                    owner: cache.owner,
                    age_seconds,
                    protection_reason: None,
                    metadata_warning: None,
                };
                row.reason = reason.into();
                sweep.reclaim(&cache.path, &name, Some(&inspection), &mut row)?
            }
        };
        if row.action == "remove" || row.action == "removed" {
            remaining = remaining.saturating_sub(measured);
        }
        sweep.output.totals.inspected_count += 1;
        sweep.output.rows.push(row);
        if matches!(outcome, Visit::Pause) {
            return Ok(true);
        }
        // Apply inventories only what remains on disk. Dry run must not
        // propose the same cache twice or charge already planned removals.
        if !sweep.options.apply {
            *after = Some(name);
        }
    }
    Ok(false)
}

impl CacheEntry {
    fn cleanup_lease(&self, age_seconds: u64) -> std::result::Result<fs::File, String> {
        let lease = try_cleanup_lease(&self.path)?;
        if last_used(&self.path).ok() != Some(self.last_used) {
            return Err("shared runtime cache was used after inspection".into());
        }
        if let Some(protection) = managed_deletion_protection(&self.path, &self.owner, age_seconds)
        {
            return Err(protection);
        }
        Ok(lease)
    }
}

fn try_cleanup_lease(path: &Path) -> std::result::Result<fs::File, String> {
    let try_lock = || -> std::io::Result<_> {
        let file = open_lease(path)?;
        if FileExt::try_lock_exclusive(&file)? && same_directory(&file, path)? {
            return Ok(Some(file));
        }
        Ok(None)
    };
    match try_lock() {
        Ok(Some(file)) => Ok(file),
        Ok(None) => Err("shared runtime cache is in use or was replaced".into()),
        Err(error) => Err(format!("cannot lease shared runtime cache: {error}")),
    }
}

fn open_use_record(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.join(RUN_OWNER_FILE))
}

fn last_used(path: &Path) -> std::io::Result<SystemTime> {
    fs::symlink_metadata(path.join(RUN_OWNER_FILE))?.modified()
}

fn open_lease(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "runtime cache is not private and runner-owned",
        ));
    }
    Ok(file)
}

fn same_directory(file: &fs::File, path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let opened = file.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(current) => Ok(opened.dev() == current.dev() && opened.ino() == current.ino()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn lease_error(error: std::io::Error) -> Error {
    Error::from_io_error(&error, Some("runtime cache lease".into()))
}
