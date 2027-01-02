//! Linux scope discovery and identity-bound signaling.

use super::PROCESS_SCOPE_ENV;
use super::{environment_contains_assignment, join_pids, linux_process_state_from_stat};
use crate::error::{Error, Result};
use std::collections::{BTreeSet, VecDeque};
use std::ffi::CStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

// Exec normally ends within a few milliseconds and the scan stops waiting as
// soon as it does. A heavily loaded host can hold a process there far longer.
const EXEC_ENV_RETRY_BUDGET: Duration = Duration::from_secs(1);
const EXEC_ENV_RETRY_INTERVAL: Duration = Duration::from_millis(1);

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
    discover_scope_with(
        proc_root,
        scope,
        evidence,
        ScopeTarget::read_metadata_file,
        EXEC_ENV_RETRY_BUDGET,
    )
}

fn discover_scope_with(
    proc_root: &Path,
    scope: &str,
    evidence: &mut ScopeEvidence,
    read: impl Fn(&ScopeTarget, &CStr) -> io::Result<Vec<u8>>,
    retry_budget: Duration,
) -> Result<ScopeTargets> {
    let entries = fs::read_dir(proc_root)
        .map_err(|error| evidence.cleanup_error(format!("inspect owned process scope: {error}")))?;
    let expected = format!("{PROCESS_SCOPE_ENV}={scope}");
    let mut scan = ScopeScan::default();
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
                scan.unreadable += usize::from(metadata_unreadable(&error, || {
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
        scan.inspect(target, expected.as_bytes(), evidence, &read)?;
    }

    // Give execs the initial scan to finish before retrying. All remaining
    // candidates then share one deadline; no PID gets its own wait budget.
    let deadline = Instant::now() + retry_budget;
    while !scan.pending.is_empty() {
        for _ in 0..scan.pending.len() {
            if Instant::now() >= deadline {
                break;
            }
            let Some(target) = scan.pending.pop_front() else {
                break;
            };
            scan.inspect(target, expected.as_bytes(), evidence, &read)?;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if scan.pending.is_empty() || remaining.is_zero() {
            break;
        }
        thread::sleep(EXEC_ENV_RETRY_INTERVAL.min(remaining));
    }
    scan.targets.sort_unstable_by_key(|target| target.pid);
    let unreadable = scan.unreadable + scan.pending.len();
    evidence.unreadable_environments = evidence.unreadable_environments.max(unreadable);
    Ok(ScopeTargets(scan.targets))
}

#[derive(Default)]
struct ScopeScan {
    targets: Vec<ScopeTarget>,
    pending: VecDeque<ScopeTarget>,
    unreadable: usize,
}

impl ScopeScan {
    fn inspect(
        &mut self,
        target: ScopeTarget,
        expected: &[u8],
        evidence: &mut ScopeEvidence,
        read: &impl Fn(&ScopeTarget, &CStr) -> io::Result<Vec<u8>>,
    ) -> Result<()> {
        // Until exec replaces it, a just-spawned child uses this process's
        // memory, and `environ` shows our environment instead of its own.
        if shares_our_memory(target.pid) {
            self.pending.push_back(target);
            return Ok(());
        }
        let mut environment = read(&target, c"environ");
        if environment.as_ref().is_ok_and(Vec::is_empty) && same_owner(target.directory.metadata())
        {
            match read(&target, c"stat") {
                Ok(stat) => match exec_environment_from_stat(&stat) {
                    Some(ExecEnvironment::Absent) => return Ok(()),
                    Some(ExecEnvironment::Pending) => {
                        self.pending.push_back(target);
                        return Ok(());
                    }
                    // Exec may have filled in the range since the empty read.
                    Some(ExecEnvironment::Ready) => environment = read(&target, c"environ"),
                    None => {
                        self.unreadable += 1;
                        return Ok(());
                    }
                },
                Err(error) => {
                    check_descriptor_capacity(evidence, target.pid, &error)?;
                    self.unreadable += usize::from(!process_gone(&error));
                    return Ok(());
                }
            }
        }
        let environment = match environment {
            Ok(environment) => environment,
            Err(error) => {
                check_descriptor_capacity(evidence, target.pid, &error)?;
                self.unreadable += usize::from(metadata_unreadable(&error, || {
                    same_owner(target.directory.metadata())
                }));
                return Ok(());
            }
        };
        if !environment_contains_assignment(&environment, expected) {
            return Ok(());
        }
        evidence.marker_observed = true;
        match read(&target, c"stat") {
            Ok(stat)
                if linux_process_state_from_stat(&String::from_utf8_lossy(&stat)) == Some('Z') => {}
            Err(error) if process_gone(&error) => target.record_reuse(evidence),
            // If stat is unreadable, only descriptor-based signaling can
            // confirm whether this marker-owned target still exists.
            _ => self.targets.push(target),
        }
        Ok(())
    }
}

/// Whether another process still runs in this process's address space, as a
/// `vfork`-style child does until exec. `spawn()` can return just before the
/// kernel switches the child to its new memory. Forked helpers have their own
/// copy, so they never match. Where `kcmp` is unavailable this is false and
/// the environment is read as usual.
fn shares_our_memory(pid: u32) -> bool {
    const KCMP_VM: libc::c_int = 1;
    let own = std::process::id();
    // SAFETY: kcmp takes integers only and reports errors as -1.
    pid != own && unsafe { libc::syscall(libc::SYS_kcmp, own, pid, KCMP_VM, 0_usize, 0_usize) } == 0
}

enum ExecEnvironment {
    Absent,
    Pending,
    Ready,
}

fn exec_environment_from_stat(stat: &[u8]) -> Option<ExecEnvironment> {
    // comm may contain spaces and ')' characters. Fields after it are ASCII.
    let stat = String::from_utf8_lossy(stat);
    let mut fields = stat.rsplit_once(") ")?.1.split_ascii_whitespace();
    if matches!(fields.next()?, "Z" | "X" | "x") {
        return Some(ExecEnvironment::Absent);
    }
    const PF_KTHREAD: u32 = 0x0020_0000;
    let flags: u32 = fields.nth(5)?.parse().ok()?; // Field 9.
    if flags & PF_KTHREAD != 0 {
        return Some(ExecEnvironment::Absent);
    }
    // Exec fills these in late: first an empty environment range, then the
    // real one, then the code range. Until the code range is set, an empty
    // environment says nothing about the final one.
    let start_code: u64 = fields.nth(16)?.parse().ok()?; // Field 26.
    let env_end: u64 = fields.nth(24)?.parse().ok()?; // Field 51.
    Some(if start_code == 0 || env_end == 0 {
        ExecEnvironment::Pending
    } else {
        ExecEnvironment::Ready
    })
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
