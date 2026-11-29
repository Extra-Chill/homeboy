//! Linux scope discovery and identity-bound signaling.

use super::PROCESS_SCOPE_ENV;
use super::{environment_contains_assignment, join_pids, linux_process_state_from_stat};
use crate::error::{Error, Result};
use std::collections::BTreeSet;
use std::ffi::CStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct ScopeEvidence {
    pub unreadable_environments: usize,
    pub marker_observed: bool,
    reused_pids: BTreeSet<u32>,
}

impl ScopeEvidence {
    pub(super) fn diagnostic(&self) -> Option<String> {
        let mut details = Vec::new();
        if self.unreadable_environments > 0 {
            details.push(format!(
                "process-scope discovery could not read {} same-owner /proc environment entries",
                self.unreadable_environments
            ));
        }
        if !self.reused_pids.is_empty() {
            let pids: Vec<_> = self.reused_pids.iter().copied().collect();
            details.push(format!(
                "process-scope cleanup refused to signal reused pids: {}",
                join_pids(&pids)
            ));
        }
        (!details.is_empty()).then(|| details.join("; "))
    }

    pub(super) fn cleanup_error(&self, message: String) -> Error {
        Error::internal_unexpected(match self.diagnostic() {
            Some(diagnostic) => format!("{message}; {diagnostic}"),
            None => message,
        })
    }
}

pub(super) struct ScopeTargets(Vec<ScopeTarget>);

impl ScopeTargets {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn pids(&self) -> Vec<u32> {
        self.0.iter().map(|target| target.pid).collect()
    }

    pub(super) fn signal(self, signal: libc::c_int, evidence: &mut ScopeEvidence) -> Result<()> {
        for target in self.0 {
            match target.send_signal(signal) {
                Ok(()) => (),
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {
                    // The descriptor's process is gone. A current directory at
                    // the numeric PID is a replacement, not an owned survivor.
                    target.record_reuse(evidence);
                }
                Err(error) => {
                    return Err(evidence.cleanup_error(format!(
                        "could not safely signal process-scope member {}: {error}",
                        target.pid
                    )));
                }
            }
        }
        Ok(())
    }
}

struct ScopeTarget {
    pid: u32,
    path: PathBuf,
    directory: File,
}

impl ScopeTarget {
    fn record_reuse(&self, evidence: &mut ScopeEvidence) {
        if let (Ok(original), Ok(current)) = (self.directory.metadata(), fs::metadata(&self.path)) {
            if (original.dev(), original.ino()) != (current.dev(), current.ino()) {
                evidence.reused_pids.insert(self.pid);
            }
        }
    }

    fn read_metadata_file(&self, name: &CStr) -> io::Result<Vec<u8>> {
        // SAFETY: the directory and C string are valid for the call. openat
        // resolves metadata within this process instance, not the numeric PID.
        let fd = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new descriptor owned by this call.
        let mut file = unsafe { File::from_raw_fd(fd) };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn send_signal(&self, signal: libc::c_int) -> io::Result<()> {
        // SAFETY: Linux pidfd_send_signal accepts an open /proc/<pid> directory
        // as a process descriptor. The kernel resolves that identity and sends
        // atomically, returning ESRCH after exit/reap even if the PID is reused.
        // No numeric-PID fallback is safe, including on older kernels.
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.directory.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0_u32,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

pub(super) fn discover_scope(scope: &str, evidence: &mut ScopeEvidence) -> Result<ScopeTargets> {
    discover_scope_in(Path::new("/proc"), scope, evidence)
}

fn discover_scope_in(
    proc_root: &Path,
    scope: &str,
    evidence: &mut ScopeEvidence,
) -> Result<ScopeTargets> {
    let entries = fs::read_dir(proc_root)
        .map_err(|error| evidence.cleanup_error(format!("inspect owned process scope: {error}")))?;
    let expected = format!("{PROCESS_SCOPE_ENV}={scope}");
    let mut targets = Vec::new();
    let mut unreadable = 0;
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let path = entry.path();
        // Open the process identity before reading the ownership marker, so
        // ownership evidence and signaling are tied to the same descriptor.
        let directory = match File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(&path)
        {
            Ok(directory) => directory,
            Err(error) => {
                check_descriptor_capacity(evidence, pid, &error)?;
                unreadable += usize::from(metadata_unreadable(&error, || {
                    same_owner(fs::metadata(&path))
                }));
                continue;
            }
        };
        let target = ScopeTarget {
            pid,
            path,
            directory,
        };
        let environment = match target.read_metadata_file(c"environ") {
            Ok(environment) => environment,
            Err(error) => {
                check_descriptor_capacity(evidence, pid, &error)?;
                unreadable += usize::from(metadata_unreadable(&error, || {
                    same_owner(target.directory.metadata())
                }));
                continue;
            }
        };
        if !environment_contains_assignment(&environment, expected.as_bytes()) {
            continue;
        }
        evidence.marker_observed = true;
        match target.read_metadata_file(c"stat") {
            Ok(stat)
                if linux_process_state_from_stat(&String::from_utf8_lossy(&stat)) == Some('Z') =>
            {
                continue
            }
            Err(error) if process_gone(&error) => {
                target.record_reuse(evidence);
                continue;
            }
            // If stat is unreadable, only descriptor-based signaling can
            // confirm whether this marker-owned target still exists.
            _ => targets.push(target),
        }
    }
    targets.sort_unstable_by_key(|target| target.pid);
    evidence.unreadable_environments = evidence.unreadable_environments.max(unreadable);
    Ok(ScopeTargets(targets))
}

fn check_descriptor_capacity(evidence: &ScopeEvidence, pid: u32, error: &io::Error) -> Result<()> {
    // Held targets use descriptors too. A partial scan after exhausting them
    // cannot prove that the owned scope is empty.
    if matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) {
        return Err(evidence.cleanup_error(format!("inspect process-scope PID {pid}: {error}")));
    }
    Ok(())
}

fn process_gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

fn same_owner(metadata: io::Result<fs::Metadata>) -> bool {
    let euid = unsafe { libc::geteuid() };
    metadata.is_ok_and(|metadata| metadata.uid() == euid)
}

fn metadata_unreadable(error: &io::Error, same_owner: impl FnOnce() -> bool) -> bool {
    if process_gone(error) {
        return false;
    }
    if error.kind() == io::ErrorKind::PermissionDenied {
        return same_owner();
    }
    true
}

#[cfg(test)]
mod tests;
