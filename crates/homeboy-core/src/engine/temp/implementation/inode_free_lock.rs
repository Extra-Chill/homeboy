//! Holding the runtime-temp cleanup lock when no file can be created.
//!
//! The lock is a directory at [`CLEANUP_LOCK_DIR`], and every Homeboy build
//! treats an existing entry there as held. A full filesystem cannot create that
//! directory, but it can still rename one. So a cleaner that hits `ENOSPC`
//! starts without the lock, deletes nothing, and takes the lock by renaming the
//! first entry it is about to delete onto the lock path. The rename refuses to
//! replace anything, so exactly one cleaner can win it, and it happens before
//! the first byte is removed.
//!
//! As soon as removing that entry frees an inode, the owner record is written
//! and the lock is an ordinary one. If no inode can be had, the entry is removed
//! whole and the next one becomes the lock in turn. A crash leaves a lock with no
//! readable owner, which every build reclaims once its mtime passes the lease.

use super::*;
use std::io;

/// Remove `entry` by turning it into the cleanup lock first.
///
/// Returns whether the lock is still held, with `owner` recorded in it.
/// On error the lock is not held and whatever is left is back at `entry`.
pub(super) fn remove_entry_as_lock(
    lock: &Path,
    entry: &Path,
    metadata: &fs::Metadata,
    owner: &RuntimeTempCleanupLockOwner,
) -> io::Result<bool> {
    if metadata.is_dir() {
        // An abandoned, quarantined lock is itself an entry. Its dead owner
        // record must not make the new lock look abandoned too.
        let record = entry.join(CLEANUP_LOCK_OWNER_FILE);
        match fs::rename(&record, record.with_extension("previous")) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    // Contenders judge a lock without an owner record by its mtime.
    set_modified(entry, SystemTime::now())?;
    if let Err(error) = rename_noreplace(entry, lock) {
        let _ = metadata
            .modified()
            .and_then(|modified| set_modified(entry, modified));
        if error.kind() == io::ErrorKind::AlreadyExists {
            return Err(io::Error::new(
                error.kind(),
                format!("another cleanup holds {}", lock.display()),
            ));
        }
        return Err(error);
    }
    let removed = if metadata.is_dir() {
        empty_into_lock(lock, owner)
    } else {
        fs::remove_file(lock).map(|()| false)
    };
    if removed.is_err() {
        let _ = fs::remove_file(lock.join(CLEANUP_LOCK_OWNER_FILE));
        let _ = rename_noreplace(lock, entry);
    }
    removed
}

fn empty_into_lock(lock: &Path, owner: &RuntimeTempCleanupLockOwner) -> io::Result<bool> {
    loop {
        match write_cleanup_lock_owner(&lock.join(CLEANUP_LOCK_OWNER_FILE), owner) {
            Ok(()) => break,
            Err(error) if error.is_storage_exhausted() => {}
            Err(error) => return Err(io::Error::other(error.to_string())),
        }
        if !remove_one_leaf(lock)? {
            remove_runtime_tmp_contents(lock, false)?;
            fs::remove_dir(lock)?;
            return Ok(false);
        }
        set_modified(lock, SystemTime::now())?;
    }
    remove_runtime_tmp_contents(lock, true)?;
    Ok(true)
}

/// Remove one file or empty directory below `root`, other than the root owner record.
fn remove_one_leaf(root: &Path) -> io::Result<bool> {
    let mut dir = root.to_path_buf();
    loop {
        let child = fs::read_dir(&dir)?.find(|entry| {
            dir != root
                || !entry
                    .as_ref()
                    .is_ok_and(|child| child.file_name() == RUN_OWNER_FILE)
        });
        let Some(child) = child.transpose()? else {
            return if dir == root {
                Ok(false)
            } else {
                fs::remove_dir(&dir).map(|()| true)
            };
        };
        if !child.file_type()?.is_dir() {
            return fs::remove_file(child.path()).map(|()| true);
        }
        dir = child.path();
    }
}

fn remove_tree(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Move an abandoned lock out of the way and delete it. The caller holds the
/// claim, or has just moved the lock onto the claim path.
pub(super) fn discard_abandoned_lock(root: &Path, lock: &Path) {
    let quarantine = root.join(format!(".cleanup.lock.stale-{}", uuid::Uuid::new_v4()));
    if fs::rename(lock, &quarantine).is_ok() {
        let _ = remove_tree(&quarantine);
    }
}

/// Reclaim an abandoned lock when the claim directory cannot be created.
///
/// Renaming the lock onto the claim path takes the claim and the lock in one
/// step, so no other build can reclaim or replace the lock while this one
/// confirms it moved the lock it judged. Returns whether the lock was removed.
pub(super) fn reclaim_without_claim(root: &Path, lock: &Path, stale_after: Duration) -> bool {
    let judged = file_id(lock);
    if judged.is_none() || !cleanup_lock_is_abandoned(lock, stale_after) {
        return false;
    }
    let claim = root.join(CLEANUP_LOCK_CLAIM.name);
    // The claim is reclaimed by age, and this lock may be old.
    if set_modified(lock, SystemTime::now()).is_err() || rename_noreplace(lock, &claim).is_err() {
        return false;
    }
    if file_id(&claim) != judged {
        let _ = rename_noreplace(&claim, lock);
        return false;
    }
    discard_abandoned_lock(root, &claim);
    true
}

/// Clear a claim left by a crash inside [`reclaim_without_claim`]. Ordinary
/// claims are empty directories and expire on their own; this one is not.
pub(super) fn clear_interrupted_reclaim(root: &Path) {
    let claim = root.join(CLEANUP_LOCK_CLAIM.name);
    let Ok(metadata) = fs::symlink_metadata(&claim) else {
        return;
    };
    let expired = metadata
        .modified()
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age > CLEANUP_LOCK_CLAIM.stale_after);
    let occupied = !metadata.is_dir()
        || fs::read_dir(&claim).is_ok_and(|mut entries| entries.next().is_some());
    if expired && occupied {
        discard_abandoned_lock(root, &claim);
    }
}

/// Renew an owner record without creating its usual temporary file. A reader
/// that catches the write half done falls back to the refreshed mtime.
pub(super) fn renew_owner_in_place(lock: &Path, raw: &[u8]) -> io::Result<()> {
    use std::io::Write;
    set_modified(lock, SystemTime::now())?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(lock.join(CLEANUP_LOCK_OWNER_FILE))?;
    file.write_all(raw)?;
    file.set_len(raw.len() as u64)
}

#[cfg(unix)]
fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn file_id(_: &Path) -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
fn c_path(path: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::ffi::CString::new(path.as_os_str().as_bytes())?)
}

/// Set an entry's mtime without opening it or following a symlink.
#[cfg(unix)]
fn set_modified(path: &Path, modified: SystemTime) -> io::Result<()> {
    let since_epoch = modified
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let keep = libc::timespec {
        tv_sec: 0,
        tv_nsec: libc::UTIME_OMIT,
    };
    let modified = libc::timespec {
        tv_sec: since_epoch.as_secs() as libc::time_t,
        tv_nsec: since_epoch.subsec_nanos() as _,
    };
    let path = c_path(path)?;
    let times = [keep, modified];
    // SAFETY: both pointers reference live values for the duration of the call.
    let status = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn set_modified(_: &Path, _: SystemTime) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Atomic rename that fails with `AlreadyExists` instead of replacing. A plain
/// rename would replace the empty directory of a lock being acquired.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (c_path(from)?, c_path(to)?);
    // SAFETY: both paths are live NUL-terminated strings.
    #[cfg(target_os = "linux")]
    let status = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let status = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_noreplace(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Fails lock-file creation with `ENOSPC` on the current test thread.
#[cfg(test)]
pub(super) mod test_seam {
    use std::cell::Cell;

    thread_local!(static FAILURES: Cell<usize> = const { Cell::new(0) });

    /// Fail the next `count` creations; dropping the guard ends the failure.
    pub(in super::super) fn exhaust_inodes(count: usize) -> Exhausted {
        FAILURES.set(count);
        Exhausted
    }

    pub(in super::super) struct Exhausted;

    impl Drop for Exhausted {
        fn drop(&mut self) {
            FAILURES.set(0);
        }
    }

    pub(in super::super) fn check() -> std::io::Result<()> {
        match FAILURES.get() {
            0 => Ok(()),
            left => {
                FAILURES.set(left - 1);
                Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
            }
        }
    }
}
