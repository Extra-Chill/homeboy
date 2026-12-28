//! Whole-lease reclamation when Git's recorded registration is gone.

use std::path::Path;
use std::time::Instant;

use super::ControllerScratchResource;

#[cfg(unix)]
pub(super) use unix::{evidence_digest, remove, workspace};

#[cfg(not(unix))]
pub(super) fn evidence_digest(
    _resource: &ControllerScratchResource,
    _path: &Path,
) -> Option<String> {
    None
}

#[cfg(not(unix))]
pub(super) fn workspace(_resource: &ControllerScratchResource) -> Option<&Path> {
    None
}

#[cfg(not(unix))]
pub(super) fn remove(
    _lease: &Path,
    _workspace: &Path,
    _deadline: Option<Instant>,
) -> std::io::Result<bool> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(unix)]
mod unix {
    use std::io::{self, Read};
    use std::path::Component;

    use rustix::fd::{AsFd, OwnedFd};
    use rustix::fs::{self, AtFlags, Dir, Mode, OFlags, CWD};
    use rustix::io::Errno;

    use super::*;

    fn directory(parent: impl AsFd, name: impl rustix::path::Arg) -> Result<OwnedFd, Errno> {
        fs::openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    }

    fn parent(path: &Path) -> Result<OwnedFd, Errno> {
        let mut parts = path.parent().ok_or(Errno::INVAL)?.components();
        if parts.next() != Some(Component::RootDir) {
            return Err(Errno::INVAL);
        }
        let mut fd = directory(CWD, "/")?;
        for part in parts {
            let Component::Normal(name) = part else {
                return Err(Errno::INVAL);
            };
            fd = directory(&fd, name)?;
        }
        Ok(fd)
    }

    pub(in super::super) fn evidence_digest(
        resource: &ControllerScratchResource,
        path: &Path,
    ) -> Option<String> {
        use sha2::{Digest, Sha256};

        if path.starts_with(&resource.path) {
            return None;
        }
        let fd = fs::openat(
            parent(path).ok()?,
            path.file_name()?,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        let mut file = std::fs::File::from(fd);
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut hash = Sha256::new();
        io::copy(&mut file, &mut hash).ok()?;
        Some(format!("{:x}", hash.finalize()))
    }

    fn registration_missing(path: &Path) -> bool {
        match parent(path) {
            Err(Errno::NOENT) => true,
            Ok(parent) => path.file_name().is_some_and(|name| {
                matches!(
                    fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW),
                    Err(Errno::NOENT)
                )
            }),
            Err(_) => false,
        }
    }

    pub(in super::super) fn workspace(resource: &ControllerScratchResource) -> Option<&Path> {
        let registration = resource.git_worktree.as_ref()?;
        let lease = Path::new(&resource.path);
        let workspace = Path::new(&registration.path);
        if resource.plan_id.is_empty() || workspace != lease.join("workspace") {
            return None;
        }
        let registration_path = Path::new(&registration.registration);
        if !registration_path.is_absolute()
            || registration_path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            || registration_path.parent()?.file_name()? != "worktrees"
            || !registration_missing(registration_path)
        {
            return None;
        }
        let lease_dir = parent(workspace).ok()?;
        // The exception covers the lease's recorded checkout only, not a
        // separate checkout at the root that normal cleanup would inspect.
        if !matches!(
            fs::statat(&lease_dir, ".git", AtFlags::SYMLINK_NOFOLLOW),
            Err(Errno::NOENT)
        ) {
            return None;
        }
        let dir = directory(lease_dir, workspace.file_name()?).ok()?;
        let pointer = fs::openat(
            &dir,
            ".git",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        let pointer = std::fs::File::from(pointer);
        if !pointer.metadata().ok()?.is_file() {
            return None;
        }
        let mut contents = String::new();
        pointer.take(8192).read_to_string(&mut contents).ok()?;
        let target = contents.trim_end().strip_prefix("gitdir: ")?;
        (contents.len() < 8192 && target == registration.registration).then_some(workspace)
    }

    /// Leave the pointer in place until all payload data is gone. Each slice
    /// can prove the same ownership again, without a deletion-authorization bit
    /// in the index. Open and unlink children relative to directory descriptors
    /// so a symlink cannot redirect a walk, even if replaced during removal.
    pub(in super::super) fn remove(
        lease: &Path,
        workspace: &Path,
        deadline: Option<Instant>,
    ) -> io::Result<bool> {
        let lease_parent = parent(lease)?;
        let lease_name = lease.file_name().ok_or(Errno::INVAL)?;
        let lease = directory(&lease_parent, lease_name)?;
        let workspace_name = workspace.file_name().ok_or(Errno::INVAL)?;
        let workspace = directory(&lease, workspace_name)?;
        let mut unlinked = false;
        if !drain(
            &lease,
            Some(workspace_name.as_encoded_bytes()),
            deadline,
            &mut unlinked,
        )? || !drain(&workspace, Some(b".git"), deadline, &mut unlinked)?
        {
            return Ok(false);
        }
        fs::unlinkat(&workspace, ".git", AtFlags::empty())?;
        fs::unlinkat(&lease, workspace_name, AtFlags::REMOVEDIR)?;
        fs::unlinkat(&lease_parent, lease_name, AtFlags::REMOVEDIR)?;
        Ok(true)
    }

    fn drain(
        dir: &OwnedFd,
        keep: Option<&[u8]>,
        deadline: Option<Instant>,
        unlinked: &mut bool,
    ) -> Result<bool, Errno> {
        let stat = fs::fstat(dir)?;
        let mode = Mode::from_raw_mode(stat.st_mode);
        let owner_access = Mode::WUSR | Mode::XUSR;
        // SAFETY: geteuid takes no arguments and has no memory preconditions.
        if !mode.contains(owner_access) && stat.st_uid == unsafe { libc::geteuid() } {
            fs::fchmod(dir, mode | owner_access)?;
        }
        for entry in Dir::read_from(dir)? {
            // Even with a spent budget, the first admitted lease must make
            // progress. Count unlinks across both roots and all descendants.
            if *unlinked && deadline.is_some_and(|end| Instant::now() >= end) {
                return Ok(false);
            }
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") || keep == Some(name.to_bytes()) {
                continue;
            }
            match fs::unlinkat(dir, name, AtFlags::empty()) {
                Ok(()) => *unlinked = true,
                Err(Errno::NOENT) => {}
                Err(Errno::ISDIR | Errno::PERM) => {
                    let child = directory(dir, name)?;
                    if !drain(&child, None, deadline, unlinked)? {
                        return Ok(false);
                    }
                    fs::unlinkat(dir, name, AtFlags::REMOVEDIR)?;
                    *unlinked = true;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }
}
