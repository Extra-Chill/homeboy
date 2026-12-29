//! Deadline-aware deletion shared by checkout, scratch and runtime retention.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::time::Instant;

#[derive(Default)]
pub(crate) struct TreeRemoval {
    pub complete: bool,
    pub unlinked: u64,
    pub inodes: u64,
    pub bytes: u64,
    pub allocated: u64,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct RemovalPolicy<'a> {
    pub deadline: Option<Instant>,
    pub last: Option<&'a OsStr>,
    pub keep: Option<&'a OsStr>,
    pub reject_git: Option<&'static str>,
    pub preserve_mtime: bool,
    pub before_unlink: Option<fn(&Path) -> io::Result<()>>,
}

impl TreeRemoval {
    fn paused(&self, policy: RemovalPolicy<'_>) -> bool {
        self.unlinked != 0 && policy.deadline.is_some_and(|end| Instant::now() >= end)
    }
}

#[cfg(unix)]
pub use platform::remove_tree;
#[cfg(unix)]
pub(crate) use platform::remove_tree_entry;

/// Reclaim a detached entry without following symlinks or changing file modes.
#[cfg(unix)]
pub fn remove_detached_entry(path: &Path, deadline: Option<Instant>) -> io::Result<bool> {
    let mut result = TreeRemoval::default();
    remove_tree_path(
        path,
        RemovalPolicy {
            deadline,
            ..Default::default()
        },
        &mut result,
    )?;
    Ok(result.complete)
}

pub(crate) fn remove_tree_path(
    path: &Path,
    policy: RemovalPolicy<'_>,
    result: &mut TreeRemoval,
) -> io::Result<()> {
    result.complete = platform::remove(path, policy, result)?;
    Ok(())
}

#[cfg(unix)]
mod platform {
    use super::*;
    use rustix::fd::{AsFd, BorrowedFd};
    use rustix::fs::{
        self, Access, AtFlags, Dir, FileType, Mode, OFlags, Timespec, Timestamps, CWD,
    };
    use rustix::io::Errno;
    use std::os::unix::ffi::OsStrExt;

    pub(super) fn remove(
        path: &Path,
        policy: RemovalPolicy<'_>,
        result: &mut TreeRemoval,
    ) -> io::Result<bool> {
        remove_at(CWD, path.as_os_str(), path, policy, result)
    }

    /// Remove a child of an already-open directory without following links.
    pub(crate) fn remove_tree_entry(parent: BorrowedFd<'_>, name: &OsStr) -> io::Result<bool> {
        let mut result = TreeRemoval::default();
        remove_at(
            parent,
            name,
            Path::new(name),
            RemovalPolicy::default(),
            &mut result,
        )?;
        Ok(result.unlinked != 0)
    }

    /// Drain already-open directories in order, keeping one named child in
    /// each. A single budget covers all roots, with at least one unlink before
    /// pausing. The caller owns finalization of the roots and kept entries.
    pub fn remove_tree(
        roots: &[(BorrowedFd<'_>, &OsStr)],
        deadline: Option<Instant>,
    ) -> io::Result<bool> {
        let mut result = TreeRemoval::default();
        for &(fd, keep) in roots {
            let policy = RemovalPolicy {
                deadline,
                keep: Some(keep),
                ..Default::default()
            };
            if !contents(fd, Path::new(""), policy, &mut result)? || result.paused(policy) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn remove_at(
        parent: impl AsFd,
        name: &OsStr,
        path: &Path,
        policy: RemovalPolicy<'_>,
        result: &mut TreeRemoval,
    ) -> io::Result<bool> {
        if result.paused(policy) {
            return Ok(false);
        }
        let stat = match fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => return Ok(true),
            stat => stat?,
        };
        let is_dir = FileType::from_raw_mode(stat.st_mode).is_dir();
        if is_dir {
            let fd = fs::openat(
                &parent,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            let before = result.unlinked;
            let removed = contents(&fd, path, policy, result).and_then(|complete| {
                if !complete || (policy.last.is_none() && result.paused(policy)) {
                    return Ok(false);
                }
                if policy.keep.is_none() {
                    unlink(&parent, name, path, AtFlags::REMOVEDIR, policy)?;
                }
                Ok(true)
            });
            // Unlinking children changes the root's age. Preserve it on pause
            // or error so unmanaged and quarantined trees stay eligible.
            if policy.preserve_mtime && result.unlinked != before && !matches!(removed, Ok(true)) {
                let restored = fs::futimens(
                    &fd,
                    &Timestamps {
                        last_access: Timespec {
                            tv_sec: 0,
                            tv_nsec: fs::UTIME_OMIT,
                        },
                        last_modification: Timespec {
                            tv_sec: stat.st_mtime as _,
                            tv_nsec: stat.st_mtime_nsec as _,
                        },
                    },
                );
                if removed.is_ok() {
                    restored?;
                }
            }
            if !removed? {
                return Ok(false);
            }
            if policy.keep.is_some() {
                return Ok(true);
            }
        } else {
            unlink(&parent, name, path, AtFlags::empty(), policy)?;
            result.bytes += if stat.st_nlink <= 1 {
                stat.st_size.max(0) as u64
            } else {
                0
            };
        }
        result.unlinked += 1;
        if is_dir || stat.st_nlink <= 1 {
            result.inodes += 1;
            result.allocated += (stat.st_blocks as u64).saturating_mul(512);
        }
        Ok(true)
    }

    fn contents(
        fd: impl AsFd,
        path: &Path,
        policy: RemovalPolicy<'_>,
        result: &mut TreeRemoval,
    ) -> io::Result<bool> {
        // Check for nested Git metadata before touching siblings. Runtime temp
        // needs no such pre-scan and can stream even very large directories.
        if let Some(reason) = policy.reject_git {
            for entry in Dir::read_from(&fd)? {
                if entry?.file_name().to_bytes().eq_ignore_ascii_case(b".git") {
                    return Err(io::Error::other(reason));
                }
            }
        }
        allow_owner_unlink(&fd)?;
        // Unlink needs write and search access to the containing directory.
        // Check on the no-follow descriptor rather than failing on every child.
        #[cfg(not(target_os = "android"))]
        let access_flags = AtFlags::EACCESS;
        #[cfg(target_os = "android")]
        let access_flags = AtFlags::empty();
        match fs::accessat(&fd, ".", Access::WRITE_OK | Access::EXEC_OK, access_flags) {
            Ok(()) | Err(Errno::NOSYS) => {}
            Err(error) => return Err(error.into()),
        }
        let child_policy = RemovalPolicy {
            last: None,
            keep: None,
            preserve_mtime: false,
            ..policy
        };
        let mut first_error = None;
        for entry in Dir::read_from(&fd)? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => return Err(first_error.unwrap_or_else(|| error.into())),
            };
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name == "." || name == ".." || Some(name) == policy.keep || Some(name) == policy.last
            {
                continue;
            }
            match remove_at(&fd, name, &path.join(name), child_policy, result) {
                Ok(true) => {}
                Ok(false) => return first_error.map_or(Ok(false), Err),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Some(error) = first_error {
            // The owner must stay with a tree that could not be removed.
            return Err(error);
        }
        if let Some(name) = policy.last {
            if !remove_at(&fd, name, &path.join(name), child_policy, result)? {
                return Ok(false);
            }
        }
        // Finalize the root with its owner: do not pause between the two.
        Ok(true)
    }

    fn allow_owner_unlink(fd: impl AsFd) -> io::Result<()> {
        // Vendored trees can contain read-only directories. Only repair an
        // owned directory, on the same no-follow descriptor used for deletion.
        let stat = fs::fstat(&fd)?;
        let mode = Mode::from_raw_mode(stat.st_mode);
        let needed = Mode::WUSR | Mode::XUSR;
        if !mode.contains(needed) && stat.st_uid == unsafe { libc::geteuid() } {
            fs::fchmod(fd, mode | needed)?;
        }
        Ok(())
    }

    fn unlink(
        fd: impl AsFd,
        name: &OsStr,
        path: &Path,
        flags: AtFlags,
        policy: RemovalPolicy<'_>,
    ) -> io::Result<()> {
        if let Some(check) = policy.before_unlink {
            check(path)?;
        }
        fs::unlinkat(fd, name, flags)?;
        Ok(())
    }
}

#[cfg(not(unix))]
mod platform {
    use super::*;
    use std::fs;

    pub(super) fn remove(
        path: &Path,
        policy: RemovalPolicy<'_>,
        result: &mut TreeRemoval,
    ) -> io::Result<bool> {
        if result.paused(policy) {
            return Ok(false);
        }
        let metadata = match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            metadata => metadata?,
        };
        if metadata.is_dir() {
            if let Some(reason) = policy.reject_git {
                for entry in fs::read_dir(path)? {
                    if entry?.file_name().eq_ignore_ascii_case(".git") {
                        return Err(io::Error::other(reason));
                    }
                }
            }
            let directory = policy
                .preserve_mtime
                .then(|| open_directory_for_times(path))
                .transpose()?;
            let child_policy = RemovalPolicy {
                last: None,
                keep: None,
                preserve_mtime: false,
                ..policy
            };
            let mut children = || {
                let mut first_error = None;
                for entry in fs::read_dir(path)? {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) => return Err(first_error.unwrap_or(error)),
                    };
                    let name = entry.file_name();
                    if Some(name.as_os_str()) == policy.last
                        || Some(name.as_os_str()) == policy.keep
                    {
                        continue;
                    }
                    match remove(&entry.path(), child_policy, result) {
                        Ok(true) => {}
                        Ok(false) => return first_error.map_or(Ok(false), Err),
                        Err(error) => {
                            first_error.get_or_insert(error);
                        }
                    }
                }
                if let Some(error) = first_error {
                    return Err(error);
                }
                if let Some(name) = policy.last {
                    return remove(&path.join(name), child_policy, result);
                }
                Ok(true)
            };
            let removed = children()
                .map(|complete| complete && (policy.last.is_some() || !result.paused(policy)));
            if !matches!(removed, Ok(true)) {
                if let Some(directory) = directory {
                    let restored = metadata
                        .modified()
                        .and_then(|time| directory.set_modified(time));
                    if removed.is_ok() {
                        restored?;
                    }
                }
            }
            if !removed? {
                return Ok(false);
            }
            if policy.keep.is_some() {
                return Ok(true);
            }
        }
        if let Some(check) = policy.before_unlink {
            check(path)?;
        }
        if metadata.is_dir() {
            fs::remove_dir(path)?;
        } else {
            unlink_leaf(path, &metadata)?;
            result.bytes += metadata.len();
        }
        result.unlinked += 1;
        result.inodes += 1;
        result.allocated += metadata.len();
        Ok(true)
    }

    fn open_directory_for_times(path: &Path) -> io::Result<fs::File> {
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES,
            };
            options.access_mode(FILE_WRITE_ATTRIBUTES);
            options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
        }
        options.open(path)
    }

    fn unlink_leaf(path: &Path, _metadata: &fs::Metadata) -> io::Result<()> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileTypeExt;
            if _metadata.file_type().is_symlink_dir() {
                return fs::remove_dir(path);
            }
        }
        fs::remove_file(path)
    }
}
