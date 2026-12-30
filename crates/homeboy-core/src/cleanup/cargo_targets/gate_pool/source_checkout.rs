//! Own the candidate's exchange for exactly the lifetime of the slot lease.
use super::*;
use std::io::{self, Write};

pub(in super::super) const SOURCE: &str = "source";
pub(super) const ORIGIN: &str = ".homeboy-gate-source-origin";

pub(in super::super) struct SourceCheckout {
    source: PathBuf,
    workspace: PathBuf,
    exchanged: bool,
}

impl SourceCheckout {
    pub(super) fn recover(slot: &Path, locked_workspace: &Path) -> io::Result<()> {
        let source = slot.join(SOURCE);
        match fs::symlink_metadata(&source) {
            Ok(meta) if meta.is_dir() => {
                // Without a readable origin we cannot prove that no workspace
                // still points to this directory. Leave the slot protected.
                let workspace: PathBuf = serde_json::from_slice(&fs::read(slot.join(ORIGIN))?)?;
                let _source_lock = if workspace != locked_workspace {
                    let lock = super::lock_gate_source(&source)?;
                    Some(lock.ok_or_else(|| io::Error::other("gate source is still leased"))?)
                } else {
                    None
                };
                restore(&source, &workspace)?;
            }
            Ok(meta) if meta.file_type().is_symlink() => fs::remove_file(&source)?,
            Ok(_) => return Err(io::Error::other("unexpected gate source entry")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    pub(super) fn begin(slot: &Path, workspace: &Path) -> io::Result<Option<Self>> {
        if !fs::symlink_metadata(workspace).is_ok_and(|meta| meta.is_dir()) {
            return Ok(None);
        }
        let source = slot.join(SOURCE);
        let bytes = match serde_json::to_vec(workspace) {
            Ok(bytes) => bytes,
            Err(_) => return Ok(None),
        };
        let mut record = tempfile::NamedTempFile::new_in(slot)?;
        record.write_all(&bytes)?;
        record.as_file().sync_all()?;
        record.persist(slot.join(ORIGIN))?;
        File::open(slot)?.sync_all()?;
        make_link(&source)?;
        if exchange(&source, workspace).is_err() {
            // EXDEV, unsupported filesystems, mount points, etc.: no rename
            // took place. Never approximate the exchange with two renames.
            fs::remove_file(&source)?;
            return Ok(None);
        }
        Ok(Some(Self {
            source,
            workspace: workspace.to_owned(),
            exchanged: true,
        }))
    }

    pub(in super::super) fn source(&self) -> &Path {
        &self.source
    }

    pub(in super::super) fn restore(&mut self) -> io::Result<()> {
        if self.exchanged {
            restore(&self.source, &self.workspace)?;
            self.exchanged = false;
        }
        Ok(())
    }
}

impl Drop for SourceCheckout {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            crate::log_status!("cargo", "Gate source restoration deferred: {error}");
        }
    }
}

fn restore(source: &Path, workspace: &Path) -> io::Result<()> {
    // Use symlink_metadata: the post-exchange workspace name is a link,
    // while the source name is the actual directory. Never remove its tree
    // if the recorded workspace still resolves to it.
    if !workspace.is_absolute() || workspace == source || workspace.starts_with(source) {
        return Err(io::Error::other("invalid gate source origin"));
    }
    let points_to_source = match fs::read_link(workspace) {
        Ok(link) if link == source => true,
        Ok(_) => match workspace.canonicalize() {
            Ok(path) => path == source,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        },
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
            ) =>
        {
            false
        }
        Err(error) => return Err(error),
    };
    if points_to_source {
        exchange(source, workspace)?;
        // The placeholder is once again a symlink. Leaving it behind on
        // interruption is harmless; the next holder removes it.
        let _ = fs::remove_file(source);
    } else {
        fs::remove_dir_all(source)?;
    }
    Ok(())
}

#[cfg(unix)]
fn make_link(source: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(source, source)
}

#[cfg(not(unix))]
fn make_link(_source: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exchange(first: &Path, second: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let first = CString::new(first.as_os_str().as_bytes())?;
    let second = CString::new(second.as_os_str().as_bytes())?;
    // SAFETY: both names are live, NUL-terminated C strings.
    let result = unsafe {
        #[cfg(target_os = "linux")]
        let result = libc::renameat2(
            libc::AT_FDCWD,
            first.as_ptr(),
            libc::AT_FDCWD,
            second.as_ptr(),
            libc::RENAME_EXCHANGE,
        );
        #[cfg(target_os = "macos")]
        let result = libc::renamex_np(first.as_ptr(), second.as_ptr(), libc::RENAME_SWAP);
        result
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn exchange(_first: &Path, _second: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
