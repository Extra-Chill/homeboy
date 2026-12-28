//! Digest leases live beside the entries, never inside a path we detach.
use super::{fs, Path, PathBuf, Result};
use fs4::fs_std::FileExt;
use serde::Serialize;
use std::time::{Duration, SystemTime};

pub(super) fn lock(
    parent: &Path,
    exclusive: bool,
    nonblocking: bool,
) -> std::io::Result<Option<fs::File>> {
    let bucket = parent.parent().unwrap();
    let locks = bucket.join(".locks");
    fs::create_dir_all(&locks)?;
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(locks.join(parent.file_name().unwrap()))?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other(
            "gate input lock is not a regular file",
        ));
    }
    if nonblocking {
        if !FileExt::try_lock_exclusive(&file)? {
            return Ok(None);
        }
    } else if exclusive {
        FileExt::lock_exclusive(&file)?;
    } else {
        FileExt::lock_shared(&file)?;
    }
    Ok(Some(file))
}

pub(super) fn stamp(parent: &Path) -> std::io::Result<()> {
    // Reuse the runner's completion marker. Replace it atomically, including
    // when several readers stamp at once, rather than following a stale link.
    tempfile::Builder::new()
        .prefix(".staging-")
        .tempfile_in(parent)?
        .persist(parent.join("input.complete"))?;
    Ok(())
}

#[derive(Default, Serialize)]
pub struct SweepPage {
    pub candidate_count: usize,
    pub applied_count: usize,
    pub skipped_count: usize,
    pub failures: Vec<String>,
    pub next_cursor: Option<String>,
    #[serde(skip)]
    paused: bool,
}

/// Sweep locally hosted stores in stable (bucket, entry) order. Interrupted
/// staging lives inside a digest; detached entries have their own work item.
pub fn sweep(
    roots: &[PathBuf],
    days: i64,
    apply: bool,
    limit: usize,
    cursor: Option<&str>,
    deadline: Option<SystemTime>,
) -> Result<SweepPage> {
    let now = SystemTime::now();
    let cutoff = now.checked_sub(Duration::from_secs(
        (days.max(1) as u64).saturating_mul(86_400),
    ));
    let mut buckets = Vec::new();
    for root in roots {
        if !real_directory(root)? {
            continue;
        }
        for store in [root.clone(), root.join("provider-fixtures")] {
            if real_directory(&store)? {
                buckets.extend([store.join("files"), store.join("trees")]);
            }
        }
    }
    buckets.sort();
    buckets.dedup();
    let mut page = SweepPage::default();
    let mut after = cursor.map(str::to_owned);
    let mut inspected = 0;
    for bucket in buckets {
        let bucket_key = bucket.to_string_lossy();
        if after
            .as_deref()
            .and_then(|key| key.rsplit_once('\n'))
            .is_some_and(|(previous, _)| bucket_key.as_ref() < previous)
        {
            continue;
        }
        let after_name = after.as_deref().and_then(|key| {
            let (previous, name) = key.rsplit_once('\n')?;
            (previous == bucket_key).then_some(name)
        });
        for name in homeboy_core::cleanup::entry_names_after(&bucket, after_name)? {
            if !(is_digest(&name) || name.starts_with("~expired-")) {
                continue;
            }
            let key = format!("{bucket_key}\n{name}");
            if inspected >= limit || deadline.is_some_and(|end| SystemTime::now() >= end) {
                page.next_cursor = Some(after.unwrap_or_default());
                return Ok(page);
            }
            inspected += 1;
            let path = bucket.join(&name);
            if let Err(error) = sweep_entry(&path, &name, cutoff, apply, deadline, &mut page) {
                page.skipped_count += 1;
                page.failures.push(format!("{}: {error}", path.display()));
            }
            if page.paused {
                page.next_cursor = Some(after.unwrap_or_default());
                return Ok(page);
            }
            after = Some(key);
        }
    }
    Ok(page)
}

fn is_digest(name: &str) -> bool {
    homeboy_engine_primitives::content_hash::is_sha256_hex(name)
}

fn real_directory(path: &Path) -> std::io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn sweep_entry(
    path: &Path,
    name: &str,
    cutoff: Option<SystemTime>,
    apply: bool,
    deadline: Option<SystemTime>,
    page: &mut SweepPage,
) -> std::io::Result<()> {
    if name.starts_with("~expired-") {
        return reclaim(path, apply, deadline, page);
    }
    let lock_path = path.parent().unwrap().join(".locks").join(name);
    let lease = if apply
        || !matches!(fs::symlink_metadata(lock_path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        let Some(lease) = lock(path, true, true)? else {
            page.skipped_count += 1;
            return Ok(());
        };
        Some(lease)
    } else {
        // Dry run can inventory a legacy entry without creating a lock file.
        None
    };
    if !real_directory(path)? {
        return Ok(());
    }
    let (last_use, missing) = last_use(path);
    if missing
        || last_use
            .zip(cutoff)
            .is_some_and(|(used, cutoff)| used < cutoff)
    {
        if !apply {
            page.candidate_count += 1;
            return Ok(());
        }
        let detached = path.with_file_name(format!("~expired-{}", uuid::Uuid::new_v4()));
        fs::rename(path, &detached)?;
        drop(lease);
        return reclaim(&detached, true, deadline, page);
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        if is_staging(&name) {
            reclaim(&entry.path(), apply, deadline, page)?;
        }
        if deadline.is_some_and(|end| SystemTime::now() >= end) {
            page.paused = true;
            break;
        }
    }
    Ok(())
}

fn last_use(path: &Path) -> (Option<SystemTime>, bool) {
    let input = path.join("input");
    let last_use = match fs::symlink_metadata(path.join("input.complete")) {
        Ok(meta) if meta.is_file() => meta.modified().ok(),
        // Legacy snapshots had no stamp on the controller. Their sealed
        // input's mtime is the last use we can establish on those builds.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::symlink_metadata(&input)
            .ok()
            .filter(|meta| meta.is_dir() || meta.is_file())
            .and_then(|meta| meta.modified().ok()),
        _ => None,
    };
    let missing = matches!(fs::symlink_metadata(&input), Err(error) if error.kind() == std::io::ErrorKind::NotFound);
    (last_use, missing)
}

fn is_staging(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.starts_with(".staging-") || name.starts_with(".tmp"))
}

fn reclaim(
    path: &Path,
    apply: bool,
    deadline: Option<SystemTime>,
    page: &mut SweepPage,
) -> std::io::Result<()> {
    page.candidate_count += 1;
    if apply {
        if remove(path, deadline)? {
            page.applied_count += 1;
        } else {
            page.paused = true;
        }
    }
    Ok(())
}

// Only directories need write permission to unlink their children. Never
// chmod a symlink or the inode of a hard-linked file.
fn remove(path: &Path, deadline: Option<SystemTime>) -> std::io::Result<bool> {
    if deadline.is_some_and(|end| SystemTime::now() >= end) {
        return Ok(false);
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    if meta.is_dir() {
        let mut perms = meta.permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(perms.mode() | 0o700);
        }
        #[cfg(not(unix))]
        perms.set_readonly(false);
        fs::set_permissions(path, perms)?;
        for child in fs::read_dir(path)? {
            if !remove(&child?.path(), deadline)? {
                return Ok(false);
            }
        }
        fs::remove_dir(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(true)
}
