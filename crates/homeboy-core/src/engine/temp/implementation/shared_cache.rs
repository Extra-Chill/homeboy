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
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(Error::invalid_argument(
                "cache",
                "invalid runtime cache name",
            ));
        }
        let root = runtime_root()?;
        let name = format!("cache-{name}");
        let path = root.join(&name);
        for _ in 0..3 {
            if !path.exists() {
                match managed_run_temp_dir_in_root(
                    &root,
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

pub(super) fn try_cleanup_lease(path: &Path) -> std::result::Result<fs::File, String> {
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
