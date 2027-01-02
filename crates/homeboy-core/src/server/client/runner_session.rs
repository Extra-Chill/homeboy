//! Coordinate opening the configured master without keeping commands behind a lock.
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use fs4::fs_std::FileExt;

use super::SshClient;
use crate::error::{Error, Result};

pub(super) const BATCH_TIMEOUT: Duration = Duration::from_secs(2);
const RETRY_AFTER: Duration = Duration::from_secs(300);

pub(super) struct SessionLock(File);

impl SessionLock {
    pub(super) fn acquire(socket: &Path, wait: bool) -> Result<Option<Self>> {
        let path = PathBuf::from(format!("{}.homeboy-lock", socket.display()));
        let result = (|| {
            let mut options = OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            let file = options.open(&path)?;
            if wait {
                FileExt::lock_exclusive(&file)?;
            } else if !file.try_lock_exclusive()? {
                return Ok(None);
            }
            Ok(Some(Self(file)))
        })();
        result.map_err(|err: std::io::Error| {
            Error::internal_io(err.to_string(), Some(format!("lock {}", path.display())))
        })
    }

    fn permits_open(&mut self) -> Result<bool> {
        let mut marker = String::new();
        self.0.read_to_string(&mut marker).map_err(marker_error)?;
        if let Some(generation) = marker.strip_prefix("disconnect:") {
            // A stopped daemon is not a new generation. Only a newly published
            // lease or an explicit connect clears the operator's disconnect.
            return Ok(
                crate::daemon::published_generation()?.is_some_and(|lease| lease != generation)
            );
        }
        Ok(marker.is_empty()
            || self
                .0
                .metadata()
                .and_then(|metadata| metadata.modified())
                .map_err(marker_error)?
                .elapsed()
                .is_ok_and(|age| age >= RETRY_AFTER))
    }

    pub(super) fn disconnect(&mut self) -> Result<()> {
        let generation = crate::daemon::published_generation()?.unwrap_or_default();
        self.write(&format!("disconnect:{generation}"))
    }

    pub(super) fn write(&mut self, marker: &str) -> Result<()> {
        self.0.set_len(0).map_err(marker_error)?;
        self.0.rewind().map_err(marker_error)?;
        self.0.write_all(marker.as_bytes()).map_err(marker_error)
    }
}

fn clear_dead_socket(path: &Path, check_stderr: &str) -> Result<bool> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(marker_error(error)),
        Ok(_) => {}
    }
    #[cfg(unix)]
    if check_stderr.lines().any(|line| {
        line.starts_with("Control socket connect(") && line.ends_with("): Connection refused")
    }) {
        use std::os::unix::fs::FileTypeExt;
        if path
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_socket())
        {
            return match std::fs::remove_file(path) {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
                Err(error) => Err(marker_error(error)),
            };
        }
    }
    Ok(false)
}

fn marker_error(err: std::io::Error) -> Error {
    Error::internal_io(
        err.to_string(),
        Some("update managed SSH session lock".to_string()),
    )
}

impl SshClient {
    pub(super) fn lock_runner_session(&self) -> Result<Option<SessionLock>> {
        if !self.auth.as_ref().is_some_and(|session| session.runner) {
            return Ok(None);
        }
        let socket = self.resolve_session_socket(false)?.ok_or_else(|| {
            Error::internal_io(
                "OpenSSH could not resolve the configured control socket",
                None,
            )
        })?;
        super::super::session::ensure_control_path_parent(&socket)?;
        SessionLock::acquire(&socket, true)
    }

    pub(in crate::server) fn ensure_runner_session(&self) {
        if self.is_local || !self.auth.as_ref().is_some_and(|session| session.runner) {
            return;
        }
        let _ = self.open_runner_session();
    }

    fn open_runner_session(&self) -> Result<()> {
        let Some(socket) = self.resolve_session_socket(true)? else {
            return Ok(());
        };
        super::super::session::ensure_control_path_parent(&socket)?;
        let Some(mut lock) = SessionLock::acquire(&socket, false)? else {
            return Ok(());
        };
        if !lock.permits_open()? {
            return Ok(());
        }
        if socket.symlink_metadata().is_ok() {
            let check = self.check_session(BATCH_TIMEOUT)?;
            if check.live {
                return Ok(());
            }
            // Never unlink a listening socket just because its mux check timed
            // out, and never remove a regular file at the configured path.
            if !clear_dead_socket(&socket, &check.stderr)? {
                return lock.write("retry");
            }
        }
        let opened = self.open_managed_session(true)?;
        let live = opened.live && self.check_session(BATCH_TIMEOUT)?.live;
        lock.write(if live { "" } else { "retry" })
    }
}
