//! Command execution primitives with consistent error handling.

use crate::bounded_io::{append_tail, read_bounded_observing, CaptureMode};
#[cfg(all(test, target_os = "linux"))]
use crate::process_table::parse_linux_proc_stat;
#[cfg(all(unix, not(target_os = "linux")))]
use crate::process_table::ProcessRow;
#[cfg(target_os = "linux")]
use crate::process_table::{linux_process_stat, supervisor_signal_children, LinuxProcStat};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::fd::RawFd;
use std::process::{Child, Command, ExitStatus, Output};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use homeboy_error::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const DEFAULT_CAPTURE_LIMIT_BYTES: usize = 4 * 1024 * 1024;
const MAX_OBSERVED_LINE_BYTES: usize = 64 * 1024;
#[cfg(all(unix, not(target_os = "linux")))]
type AdoptedGuard = Option<(u32, Option<u32>, u64)>;
#[cfg(unix)]
const PROCESS_TREE_TERM_GRACE: Duration = Duration::from_secs(2);
#[cfg(unix)]
const PROCESS_TREE_KILL_GRACE: Duration = Duration::from_secs(2);
#[cfg(target_os = "linux")]
const CONTROLLER_LOSS_TERM_GRACE: Duration = Duration::from_millis(200);
#[cfg(target_os = "linux")]
const CONTROLLER_LOSS_KILL_GRACE: Duration = Duration::from_millis(400);
#[cfg(any(unix, windows))]
const PROCESS_TREE_POLL_INTERVAL: Duration = Duration::from_millis(25);
const CAPTURE_JOIN_GRACE: Duration = Duration::from_secs(2);
/// Outlasts both graces, so a wait bounded by it sees the final cleanup verdict
/// instead of timing out while the tree is still being killed.
const PROCESS_TREE_CLEANUP_DEADLINE: Duration = Duration::from_secs(5);
#[cfg(target_os = "linux")]
const EXECUTION_PROTOCOL_IDENTITY_LEN: usize = 16;
#[cfg(target_os = "linux")]
const EXECUTION_PROTOCOL_TERMINAL_LEN: usize = 5;
#[cfg(target_os = "linux")]
const EXECUTION_PROTOCOL_COMPLETE: u8 = 0;
#[cfg(target_os = "linux")]
const EXECUTION_PROTOCOL_INCOMPLETE: u8 = 1;
#[cfg(target_os = "linux")]
const PROTOCOL_TERM_DELIVERED: u8 = 1 << 6;
#[cfg(target_os = "linux")]
const PROTOCOL_KILL_DELIVERED: u8 = 1 << 7;

/// Waitable identity of one isolated execution.
///
/// `wait_pid` is the spawned handle (`Child::id`): the Linux supervisor, or the
/// workload root elsewhere. Workload signaling, metrics, and persisted recovery
/// use `root_pid` / `root_pgid` only. Never treat `wait_pid` as the workload
/// process group on a supervised Linux execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionIdentity {
    pub wait_pid: u32,
    pub root_pid: u32,
    pub root_pgid: Option<u32>,
    starttime_ticks: Option<u64>,
}

impl ExecutionIdentity {
    #[cfg(not(target_os = "linux"))]
    fn unmanaged(wait_pid: u32) -> Self {
        Self {
            wait_pid,
            root_pid: wait_pid,
            root_pgid: Some(wait_pid),
            starttime_ticks: None,
        }
    }

    /// Linux `/proc/<root>/stat` start time of the workload root, captured by
    /// its parent before the root can be reaped. `None` off Linux.
    pub fn starttime_ticks(&self) -> Option<u64> {
        self.starttime_ticks
    }

    pub fn recovery_process_group(&self) -> u32 {
        self.root_pgid.unwrap_or(self.root_pid)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionCleanup {
    Complete,
    Incomplete,
}

#[derive(Debug, Clone, Copy)]
pub struct ExecutionOutcome {
    pub root_status: ExitStatus,
    pub cleanup: ExecutionCleanup,
    pub signals: ExecutionSignals,
}

/// Signal delivery observed by the execution owner; absent when the platform
/// does not report individual signals (for example Windows job termination).
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct ExecutionSignals {
    pub term_delivered: Option<bool>,
    pub kill_delivered: Option<bool>,
}

impl ExecutionOutcome {
    #[cfg(not(target_os = "linux"))]
    fn complete(root_status: ExitStatus) -> Self {
        Self {
            root_status,
            cleanup: ExecutionCleanup::Complete,
            signals: ExecutionSignals::default(),
        }
    }

    /// Strict conversion for callers that require successful tree cleanup.
    /// Completed supervised captures retain `root_status` and report cleanup separately.
    pub fn into_root_status(self) -> io::Result<ExitStatus> {
        match self.cleanup {
            ExecutionCleanup::Complete => Ok(self.root_status),
            ExecutionCleanup::Incomplete => {
                Err(io::Error::other("execution owner cleanup did not complete"))
            }
        }
    }
}

/// Prepared isolation that becomes an [`ExecutionOwner`] after spawn.
pub struct ExecutionOwnerPrep {
    guard: ControllerChildGuard,
}

impl ExecutionOwnerPrep {
    pub fn attach(self, mut child: Child) -> io::Result<ExecutionOwner> {
        let mut guard = self.guard;
        let wait_pid = child.id();
        if let Err(error) = guard.attach(&child) {
            let _ = bounded_drain_wait_handle(&mut guard, &mut child, wait_pid, None);
            return Err(error);
        }
        let identity = match guard.execution_identity(wait_pid) {
            Ok(identity) => identity,
            Err(error) => {
                let _ = bounded_drain_wait_handle(&mut guard, &mut child, wait_pid, None);
                return Err(error);
            }
        };
        Ok(ExecutionOwner {
            child,
            identity,
            guard,
            outcome: None,
            teardown_complete: false,
            last_resort_done: false,
        })
    }
}

/// Owns one isolated execution: supervisor wait handle, root identity, and
/// terminal cleanup outcome. Cancellation requests drain through this owner.
pub struct ExecutionOwner {
    child: Child,
    identity: ExecutionIdentity,
    guard: ControllerChildGuard,
    outcome: Option<ExecutionOutcome>,
    teardown_complete: bool,
    last_resort_done: bool,
}

impl ExecutionOwner {
    pub fn prepare(command: &mut Command) -> io::Result<ExecutionOwnerPrep> {
        Ok(ExecutionOwnerPrep {
            guard: ControllerChildGuard::prepare(command)?,
        })
    }

    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        let prep = Self::prepare(command)?;
        let child = command.spawn()?;
        prep.attach(child)
    }

    pub fn identity(&self) -> ExecutionIdentity {
        self.identity
    }

    /// Sample work performed by tool descendants, excluding the workload root.
    /// Unsupported or unreadable counters provide no liveness evidence.
    pub fn descendant_activity(&self) -> DescendantActivity {
        self.tree_activity(false)
    }

    /// Sample work performed by the whole workload tree, the root included.
    /// A deterministic gate's root is its command (`sh -lc` often `exec`s it),
    /// so the root's own CPU and I/O are workload progress too.
    pub fn process_tree_activity(&self) -> DescendantActivity {
        self.tree_activity(true)
    }

    fn tree_activity(&self, include_root: bool) -> DescendantActivity {
        #[cfg(target_os = "linux")]
        {
            if !root_identity_is_live(self.identity) {
                return DescendantActivity::default();
            }
            // Read /proc directly: spawning `ps` per sample can outlast a short
            // no-progress window on a loaded host and hide real tree activity.
            let processes: Vec<_> = std::fs::read_dir("/proc")
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| {
                    let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
                    Some((pid, linux_process_stat(pid)?))
                })
                .collect();
            fn record(activity: &mut DescendantActivity, pid: u32, stat: &LinuxProcStat) {
                if stat.state == 'Z' {
                    return;
                }
                let io = std::fs::read_to_string(format!("/proc/{pid}/io")).unwrap_or_default();
                let counter = |name: &str| {
                    io.lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            (key == name)
                                .then(|| value.trim().parse::<u64>().ok())
                                .flatten()
                        })
                        .unwrap_or(0)
                };
                if linux_process_stat(pid)
                    .is_none_or(|current| current.starttime_ticks != stat.starttime_ticks)
                {
                    return;
                }
                activity.counters.insert(
                    (pid, stat.starttime_ticks),
                    [stat.cpu_ticks, counter("rchar"), counter("wchar")],
                );
            }
            // The supervisor is the subreaper for only this command, so its
            // tree is the root's tree plus every process the command orphaned
            // (`(gate &)` double-forks), which it adopts. Those are owned work.
            let root = self.identity.root_pid;
            let mut activity = DescendantActivity::default();
            if include_root {
                if let Some((pid, stat)) = processes.iter().find(|(pid, _)| *pid == root) {
                    record(&mut activity, *pid, stat);
                }
            }
            for (pid, _) in crate::process_table::descendants(
                self.identity.wait_pid,
                processes.iter().map(|(pid, stat)| (*pid, stat.parent_pid)),
            ) {
                if pid == root {
                    continue;
                }
                if let Some((_, stat)) = processes.iter().find(|(candidate, _)| *candidate == pid) {
                    record(&mut activity, pid, stat);
                }
            }
            activity
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            if !root_identity_is_live(self.identity) {
                return DescendantActivity::default();
            }
            let Ok(snapshot) = identity_snapshot() else {
                return DescendantActivity::default();
            };
            unix_descendant_activity(self.identity.root_pid, &snapshot, include_root)
        }
        #[cfg(not(unix))]
        DescendantActivity::default()
    }

    pub fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.child.stderr.take()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match self.try_wait_outcome()? {
            Some(outcome) => Ok(Some(outcome.into_root_status()?)),
            None => Ok(None),
        }
    }

    pub fn try_wait_outcome(&mut self) -> io::Result<Option<ExecutionOutcome>> {
        if let Some(outcome) = self.outcome {
            return Ok(Some(outcome));
        }
        if self.teardown_complete {
            return Err(io::Error::other("execution owner cleanup did not complete"));
        }
        // Keep macOS ancestry identities current while the workload runs. A
        // descendant can call setsid and later be reparented, so discovering
        // only at teardown is inherently racy if its parent exits first.
        #[cfg(all(unix, not(target_os = "linux")))]
        self.guard.observe_owned_processes(self.identity.root_pid)?;
        match self.guard.try_wait_outcome(&mut self.child, self.identity) {
            Ok(Some(outcome)) => Ok(Some(self.record_terminal(outcome))),
            Ok(None) => Ok(None),
            Err(error) => Err(self.fail_closed(error)),
        }
    }

    pub fn request_drain(&mut self) -> io::Result<()> {
        self.guard.request_drain(self.identity.wait_pid)
    }

    pub fn drain_and_reap(&mut self) -> io::Result<ExecutionOutcome> {
        if let Some(outcome) = self.outcome {
            return Ok(outcome);
        }
        if self.teardown_complete {
            return Err(io::Error::other("execution owner cleanup did not complete"));
        }
        match self.guard.drain_and_reap(&mut self.child, self.identity) {
            Ok(outcome) => Ok(self.record_terminal(outcome)),
            Err(error) => Err(self.fail_closed(error)),
        }
    }

    fn record_terminal(&mut self, outcome: ExecutionOutcome) -> ExecutionOutcome {
        if outcome.cleanup == ExecutionCleanup::Incomplete {
            self.last_resort_root_group();
        }
        self.teardown_complete = true;
        self.outcome = Some(outcome);
        outcome
    }

    fn fail_closed(&mut self, error: io::Error) -> io::Error {
        self.last_resort_root_group();
        let _ = reap_child_until(
            &mut self.child,
            std::time::Instant::now() + PROCESS_TREE_CLEANUP_DEADLINE,
        );
        self.teardown_complete = true;
        error
    }

    fn last_resort_root_group(&mut self) {
        if self.last_resort_done {
            return;
        }
        self.last_resort_done = true;
        last_resort_signal_root_group(self.identity);
    }
}

impl Drop for ExecutionOwner {
    fn drop(&mut self) {
        if self.teardown_complete || self.outcome.is_some() {
            return;
        }
        let _ = self.drain_and_reap();
    }
}

#[derive(Default)]
pub struct DescendantActivity {
    counters: std::collections::BTreeMap<(u32, u64), [u64; 3]>,
}

impl DescendantActivity {
    /// New process identities establish a baseline; existence is not progress.
    pub fn advanced_since(&self, previous: &Self) -> bool {
        self.counters.iter().any(|(identity, counters)| {
            previous.counters.get(identity).is_some_and(|before| {
                counters
                    .iter()
                    .zip(before)
                    .any(|(now, before)| now > before)
            })
        })
    }
}

fn bounded_drain_wait_handle(
    guard: &mut ControllerChildGuard,
    child: &mut Child,
    wait_pid: u32,
    identity: Option<ExecutionIdentity>,
) -> io::Result<ExitStatus> {
    let _ = guard.request_drain(wait_pid);
    if let Some(identity) = identity {
        last_resort_signal_root_group(identity);
    }
    reap_child_until(
        child,
        std::time::Instant::now() + PROCESS_TREE_CLEANUP_DEADLINE,
    )
}

fn last_resort_signal_root_group(identity: ExecutionIdentity) {
    #[cfg(unix)]
    {
        if !root_identity_is_live(identity) {
            return;
        }
        let _ = terminate_remaining_process_group(identity.recovery_process_group());
    }
    #[cfg(not(unix))]
    {
        let _ = identity;
    }
}

#[cfg(unix)]
fn root_identity_is_live(identity: ExecutionIdentity) -> bool {
    let root = identity.root_pid;
    if root == 0 || root > i32::MAX as u32 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let Some(stat) = linux_process_stat(root) else {
            return false;
        };
        let Some(ticks) = identity.starttime_ticks else {
            return false;
        };
        if stat.starttime_ticks != ticks {
            return false;
        }
        let expected = identity.root_pgid.unwrap_or(root);
        let pgid = unsafe { libc::getpgid(root as libc::pid_t) };
        pgid >= 0 && pgid as u32 == expected
    }
    #[cfg(not(target_os = "linux"))]
    {
        process_is_running(root)
    }
}

#[cfg(target_os = "linux")]
static SUPERVISOR_TEARDOWN: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

pub type StdoutLineObserver = Arc<dyn Fn(&str) + Send + Sync + 'static>;
pub type StreamChunkObserver = Arc<dyn Fn(&[u8], bool) + Send + Sync + 'static>;

/// Stream a supervised child's chunks to the matching parent stream.
pub fn parent_stream_passthrough() -> StreamChunkObserver {
    Arc::new(|chunk, stderr| {
        if stderr {
            let mut sink = io::stderr();
            let _ = sink.write_all(chunk);
            let _ = sink.flush();
        } else {
            let mut sink = io::stdout();
            let _ = sink.write_all(chunk);
            let _ = sink.flush();
        }
    })
}

/// Whether this build can isolate a spawned command into a terminable process
/// tree. Callers that require fail-closed child identity persistence must check
/// this before spawning.
pub const fn supports_process_tree_isolation() -> bool {
    cfg!(any(unix, windows))
}

/// Whether process group `pgid` still holds a member that can execute work.
///
/// `kill(-pgid, 0)` succeeds for a **zombie**. Reaping clears the zombies this
/// process is the parent of, but not every zombie in the group is ours: a shell
/// background job whose parent exits first is reparented to PID 1, and where
/// PID 1 does not reap — the usual case inside a container — it stays a zombie
/// until the container ends. Termination would otherwise burn both grace
/// windows waiting for processes that already exited, then report a dead tree
/// as alive after SIGKILL.
///
/// A zombie holds no descriptors, runs no code, and cannot be killed again, so
/// Linux answers from process state and counts only non-zombie members. Where
/// process state cannot be read, the group's existence is the answer. Invalid
/// group IDs and platforms without process groups are errors, so durable
/// callers can distinguish "gone" from "cannot tell".
pub fn process_group_is_running(pgid: u32) -> std::result::Result<bool, String> {
    if pgid == 0 || pgid > i32::MAX as u32 {
        return Err(format!("invalid process group ID {pgid}"));
    }

    #[cfg(unix)]
    {
        let exists = unsafe { libc::kill(-(pgid as libc::pid_t), 0) == 0 };
        // The kernel reporting no such group settles it. Only a group that
        // exists can be all zombies, which takes a scan of every process.
        #[cfg(target_os = "linux")]
        if exists || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            if let Ok(live) = process_group_live_members(pgid) {
                return Ok(!live.is_empty());
            }
        }
        Ok(exists)
    }

    #[cfg(not(unix))]
    {
        Err("process-group liveness is unsupported on this platform".to_string())
    }
}

/// Whether a PID still names a process that can execute work.
///
/// On Unix, a permission-denied lookup or signal probe still establishes
/// existence. On macOS and Linux, zombies do not count as running.
pub fn process_is_running(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }

    #[cfg(target_os = "macos")]
    {
        crate::process_table::macos_process_is_running(pid)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0
            && io::Error::last_os_error().raw_os_error() != Some(libc::EPERM)
        {
            return false;
        }
        #[cfg(target_os = "linux")]
        if linux_process_state(pid) == Some('Z') {
            return false;
        }
        true
    }

    #[cfg(not(unix))]
    {
        pid == std::process::id()
    }
}

#[cfg(target_os = "linux")]
fn linux_process_state(pid: u32) -> Option<char> {
    linux_process_stat(pid).map(|stat| stat.state)
}

/// Keeps an isolated child tree owned by the controller that spawned it.
///
/// On Linux, the spawned child is an execution-scoped supervisor: it is the
/// parent and subreaper for only that command, waits the root separately, and
/// reaps every descendant — including never-observed adopted zombies — without
/// consuming unrelated `Child` statuses. Controller exit closes a pipe whose
/// write end is held only by this guard; the supervisor then tears the tree
/// down. Other Unix platforms keep a sibling death watcher over the isolated
/// process group. Windows uses a kill-on-close job object.
pub struct ControllerChildGuard {
    #[cfg(unix)]
    controller_liveness_read_fd: RawFd,
    #[cfg(unix)]
    controller_liveness_fd: RawFd,
    #[cfg(unix)]
    child_registration_read_fd: RawFd,
    #[cfg(unix)]
    child_registration_fd: RawFd,
    #[cfg(target_os = "linux")]
    protocol_write_fd: AtomicI32,
    #[cfg(target_os = "linux")]
    root_identity: Mutex<Option<(u32, u32, Option<u64>)>>,
    #[cfg(all(unix, not(target_os = "linux")))]
    owned_processes: Mutex<Vec<ProcessRow>>,
    #[cfg(all(unix, not(target_os = "linux")))]
    death_watcher: Option<thread::JoinHandle<io::Result<libc::pid_t>>>,
    #[cfg(windows)]
    job: Mutex<windows_sys::Win32::Foundation::HANDLE>,
}

impl ControllerChildGuard {
    /// Configure a command so its complete process tree dies if this guard's
    /// controller process exits, then retain the returned guard while waiting.
    pub fn prepare(command: &mut Command) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let mut fds = [-1; 2];
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            for fd in fds {
                if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
                    let error = io::Error::last_os_error();
                    unsafe {
                        libc::close(fds[0]);
                        libc::close(fds[1]);
                    }
                    return Err(error);
                }
            }
            #[cfg(target_os = "linux")]
            {
                let mut protocol = [-1; 2];
                if unsafe { libc::pipe(protocol.as_mut_ptr()) } != 0 {
                    let error = io::Error::last_os_error();
                    unsafe {
                        libc::close(fds[0]);
                        libc::close(fds[1]);
                    }
                    return Err(error);
                }
                for fd in protocol {
                    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
                        let error = io::Error::last_os_error();
                        unsafe {
                            libc::close(fds[0]);
                            libc::close(fds[1]);
                            libc::close(protocol[0]);
                            libc::close(protocol[1]);
                        }
                        return Err(error);
                    }
                }
                configure_isolated_process_tree(command, protocol[1], fds[0]);
                return Ok(Self {
                    controller_liveness_read_fd: fds[0],
                    controller_liveness_fd: fds[1],
                    child_registration_read_fd: protocol[0],
                    child_registration_fd: -1,
                    protocol_write_fd: AtomicI32::new(protocol[1]),
                    root_identity: Mutex::new(None),
                });
            }
            #[cfg(not(target_os = "linux"))]
            {
                let mut registration_fds = [-1; 2];
                if unsafe { libc::pipe(registration_fds.as_mut_ptr()) } != 0 {
                    let error = io::Error::last_os_error();
                    unsafe {
                        libc::close(fds[0]);
                        libc::close(fds[1]);
                    }
                    return Err(error);
                }
                for fd in registration_fds {
                    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
                        let error = io::Error::last_os_error();
                        unsafe {
                            libc::close(fds[0]);
                            libc::close(fds[1]);
                            libc::close(registration_fds[0]);
                            libc::close(registration_fds[1]);
                        }
                        return Err(error);
                    }
                }
                // The child reports its PID from pre_exec, after it became its own
                // process-group leader but before it can execute workload code.
                // That lets the already-running guard cover spawn-to-attach.
                configure_isolated_process_tree(command, registration_fds[1], -1);
                let mut guard = Self {
                    controller_liveness_read_fd: fds[0],
                    controller_liveness_fd: fds[1],
                    child_registration_read_fd: registration_fds[0],
                    child_registration_fd: registration_fds[1],
                    owned_processes: Mutex::new(Vec::new()),
                    death_watcher: None,
                };
                match unsafe { libc::fork() } {
                    -1 => Err(io::Error::last_os_error()),
                    0 => controller_death_guard_loop(
                        guard.controller_liveness_read_fd,
                        guard.controller_liveness_fd,
                        guard.child_registration_read_fd,
                        guard.child_registration_fd,
                    ),
                    guard_pid => {
                        match thread::Builder::new()
                            .name("homeboy-child-guard-reaper".into())
                            .spawn(move || wait_for_death_watcher(guard_pid))
                        {
                            Ok(reaper) => {
                                guard.death_watcher = Some(reaper);
                                Ok(guard)
                            }
                            Err(error) => {
                                // No workload has spawned yet. If we cannot own the
                                // watcher's wait, fail preparation and reap this exact
                                // child rather than leaking it on the error path.
                                unsafe { libc::kill(guard_pid, libc::SIGKILL) };
                                let _ = wait_for_death_watcher(guard_pid);
                                Err(error)
                            }
                        }
                    }
                }
            }
        }

        #[cfg(not(unix))]
        {
            isolate_process_tree(command);
            Ok(Self {
                #[cfg(windows)]
                job: Mutex::new(std::ptr::null_mut()),
            })
        }
    }

    /// Record the child after spawn. The guard already runs from `prepare`, so
    /// controller death during this handoff cannot leave workload descendants.
    pub fn attach(&self, child: &Child) -> io::Result<()> {
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            self.observe_owned_processes(child.id())?;
            Ok(())
        }

        #[cfg(target_os = "linux")]
        {
            self.close_protocol_write();
            let mut identity = [0_u8; EXECUTION_PROTOCOL_IDENTITY_LEN];
            read_exact_fd(self.child_registration_read_fd, &mut identity)?;
            let root_pid = u32::from_ne_bytes(identity[..4].try_into().expect("root pid"));
            let root_pgid = u32::from_ne_bytes(identity[4..8].try_into().expect("root pgid"));
            let starttime = u64::from_ne_bytes(identity[8..].try_into().expect("root starttime"));
            *self
                .root_identity
                .lock()
                .map_err(|_| io::Error::other("execution identity lock poisoned"))? =
                Some((root_pid, root_pgid, (starttime != 0).then_some(starttime)));
            let _ = child;
            Ok(())
        }

        #[cfg(not(unix))]
        {
            #[cfg(windows)]
            return assign_windows_kill_on_close_job(child, &self.job);

            #[cfg(not(windows))]
            {
                let _ = child;
                Ok(())
            }
        }
    }

    fn execution_identity(&self, wait_pid: u32) -> io::Result<ExecutionIdentity> {
        #[cfg(target_os = "linux")]
        {
            let (root_pid, root_pgid, starttime_ticks) = self
                .root_identity
                .lock()
                .map_err(|_| io::Error::other("execution identity lock poisoned"))?
                .ok_or_else(|| {
                    io::Error::other("execution owner attached without root identity")
                })?;
            Ok(ExecutionIdentity {
                wait_pid,
                root_pid,
                root_pgid: Some(root_pgid),
                starttime_ticks,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(ExecutionIdentity::unmanaged(wait_pid))
        }
    }

    fn request_drain(&mut self, wait_pid: u32) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            // Signal before closing liveness: the supervisor reads a closed
            // pipe without a pending SIGTERM as controller loss, which cuts
            // the workload's shutdown grace.
            let signalled = signal_pid(wait_pid, libc::SIGTERM);
            self.close_liveness_write();
            signalled
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            signal_process_group(wait_pid, libc::SIGTERM)
        }
        #[cfg(not(unix))]
        {
            let _ = wait_pid;
            Ok(())
        }
    }

    fn try_wait_outcome(
        &mut self,
        child: &mut Child,
        identity: ExecutionIdentity,
    ) -> io::Result<Option<ExecutionOutcome>> {
        match child.try_wait()? {
            Some(status) => self.outcome_after_wait(status, identity).map(Some),
            None => Ok(None),
        }
    }

    fn outcome_after_wait(
        &mut self,
        wait_status: ExitStatus,
        identity: ExecutionIdentity,
    ) -> io::Result<ExecutionOutcome> {
        #[cfg(target_os = "linux")]
        {
            let _ = (wait_status, identity);
            read_execution_protocol_outcome(self.child_registration_read_fd)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let deadline = std::time::Instant::now() + PROCESS_TREE_CLEANUP_DEADLINE;
            self.close_after_root_exit(identity.recovery_process_group(), deadline)?;
            Ok(ExecutionOutcome::complete(wait_status))
        }
    }

    fn drain_and_reap(
        &mut self,
        child: &mut Child,
        identity: ExecutionIdentity,
    ) -> io::Result<ExecutionOutcome> {
        let deadline = std::time::Instant::now() + PROCESS_TREE_CLEANUP_DEADLINE;
        #[cfg(not(target_os = "linux"))]
        {
            let status = self.terminate_and_reap(child, deadline)?;
            self.outcome_after_wait(status, identity)
        }
        #[cfg(target_os = "linux")]
        {
            self.request_drain(identity.wait_pid)?;
            match reap_child_until(child, deadline) {
                Ok(status) => self.outcome_after_wait(status, identity),
                Err(error) => Err(io::Error::other(format!(
                    "execution owner did not complete drain: {error}"
                ))),
            }
        }
    }

    fn terminate_and_reap(
        &mut self,
        child: &mut Child,
        deadline: std::time::Instant,
    ) -> io::Result<ExitStatus> {
        #[cfg(target_os = "linux")]
        {
            let identity = self.execution_identity(child.id())?;
            self.request_drain(identity.wait_pid)?;
            match reap_child_until(child, deadline) {
                Ok(status) => self
                    .outcome_after_wait(status, identity)?
                    .into_root_status(),
                Err(error) => Err(io::Error::other(format!(
                    "execution owner did not complete drain: {error}"
                ))),
            }
        }

        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let _ = deadline;
            self.observe_owned_processes(child.id())?;
            terminate_owned_processes_and_reap(child, &self.owned_processes, self.adopted_guard()?)
        }

        #[cfg(windows)]
        {
            self.close_windows_job(true, deadline)?;
            return reap_child_until(child, deadline);
        }
        #[cfg(not(any(unix, windows)))]
        terminate_process_tree_and_reap(child)
    }

    /// Synchronously clean up after a supervision infrastructure error before
    /// the caller releases mutation ownership.
    pub fn terminate_and_reap_bounded(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
        let deadline = std::time::Instant::now() + PROCESS_TREE_CLEANUP_DEADLINE;
        match self.terminate_and_reap(child, deadline) {
            Ok(status) => Ok(status),
            Err(primary) => {
                #[cfg(all(unix, not(target_os = "linux")))]
                let _ = signal_process_group(child.id(), libc::SIGKILL);
                #[cfg(target_os = "linux")]
                let _ = self.request_drain(child.id());
                #[cfg(not(target_os = "linux"))]
                let _ = child.kill();
                reap_child_until(child, deadline).map_err(|fallback| {
                    io::Error::other(format!(
                        "{primary}; direct process-group fallback also failed: {fallback}"
                    ))
                })
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn close_after_root_exit(
        &mut self,
        root_pid: u32,
        deadline: std::time::Instant,
    ) -> io::Result<()> {
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let _ = deadline;
            self.observe_owned_processes(root_pid)?;
            // A short-lived root can spawn and exit between identity snapshots.
            // Its ordinary descendants remain in the isolated process group;
            // drain that group before handling tracked session escapees.
            terminate_remaining_process_group(root_pid)?;
            terminate_owned_processes_after_root_exit(
                root_pid,
                &self.owned_processes,
                self.adopted_guard()?,
            )?;
            // Cleanup is complete. Tell the watcher to exit instead of
            // letting Drop's pipe EOF trigger controller-death cleanup.
            #[cfg(target_os = "macos")]
            let _ = write_all_fd(self.controller_liveness_fd, &[1]);
            Ok(())
        }

        #[cfg(not(unix))]
        {
            let _ = root_pid;
            #[cfg(windows)]
            return self.close_windows_job(true, deadline);
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = root_pid;
            Ok(())
        }
    }

    #[cfg(target_os = "linux")]
    fn close_liveness_write(&mut self) {
        if self.controller_liveness_fd >= 0 {
            unsafe {
                libc::close(self.controller_liveness_fd);
            }
            self.controller_liveness_fd = -1;
        }
    }

    #[cfg(target_os = "linux")]
    fn close_protocol_write(&self) {
        let fd = self.protocol_write_fd.swap(-1, Ordering::Relaxed);
        if fd >= 0 {
            unsafe {
                libc::close(fd);
            }
        }
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn observe_owned_processes(&self, root_pid: u32) -> io::Result<()> {
        let snapshot = identity_snapshot()?;
        let mut owned = self
            .owned_processes
            .lock()
            .map_err(|_| io::Error::other("owned process identity lock poisoned"))?;
        extend_owned_processes(&mut owned, root_pid, &snapshot, self.adopted_guard()?)?;
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn adopted_guard(&self) -> io::Result<AdoptedGuard> {
        Ok(None)
    }

    #[cfg(windows)]
    fn close_windows_job(
        &mut self,
        terminate: bool,
        deadline: std::time::Instant,
    ) -> io::Result<()> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            JobObjectBasicAccountingInformation, QueryInformationJobObject, TerminateJobObject,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        };

        let mut job = self
            .job
            .lock()
            .map_err(|_| io::Error::other("controller job handle lock poisoned"))?;
        if job.is_null() {
            return Ok(());
        }
        let termination_error = (terminate && unsafe { TerminateJobObject(*job, 1) } == 0)
            .then(io::Error::last_os_error);
        let mut drain_error = None;
        if termination_error.is_none() {
            loop {
                let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
                let queried = unsafe {
                    QueryInformationJobObject(
                        *job,
                        JobObjectBasicAccountingInformation,
                        (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                        std::mem::size_of_val(&accounting) as u32,
                        std::ptr::null_mut(),
                    )
                };
                if queried == 0 {
                    drain_error = Some(io::Error::last_os_error());
                    break;
                }
                if accounting.ActiveProcesses == 0 {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    drain_error = Some(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Windows process job remained active at cleanup deadline",
                    ));
                    break;
                }
                thread::sleep(PROCESS_TREE_POLL_INTERVAL);
            }
        }
        unsafe {
            CloseHandle(*job);
        }
        *job = std::ptr::null_mut();
        termination_error.or(drain_error).map_or(Ok(()), Err)
    }
}

impl Drop for ControllerChildGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            if self.controller_liveness_read_fd >= 0 {
                libc::close(self.controller_liveness_read_fd);
                self.controller_liveness_read_fd = -1;
            }
            if self.controller_liveness_fd >= 0 {
                libc::close(self.controller_liveness_fd);
                self.controller_liveness_fd = -1;
            }
            if self.child_registration_read_fd >= 0 {
                libc::close(self.child_registration_read_fd);
                self.child_registration_read_fd = -1;
            }
            if self.child_registration_fd >= 0 {
                libc::close(self.child_registration_fd);
                self.child_registration_fd = -1;
            }
        }
        #[cfg(target_os = "linux")]
        self.close_protocol_write();
        // Closing the pipes above lets the watcher finish its existing cleanup.
        // Its exact-PID waiter keeps running after this handle is dropped: never
        // block controller shutdown or consume a concurrent workload's status.
        #[cfg(all(unix, not(target_os = "linux")))]
        drop(self.death_watcher.take());
        #[cfg(windows)]
        if let Ok(mut job) = self.job.lock() {
            if !job.is_null() {
                unsafe {
                    windows_sys::Win32::Foundation::CloseHandle(*job);
                }
                *job = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn wait_for_death_watcher(pid: libc::pid_t) -> io::Result<libc::pid_t> {
    loop {
        let waited = unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        if waited == pid {
            return Ok(pid);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

/// Close every descriptor this process inherited except `keep`.
///
/// Runs in a forked child, so it stays inside async-signal-safe libc calls.
/// Linux uses `close_range` so this does not walk `OPEN_MAX`.
#[cfg(unix)]
fn close_inherited_descriptors_except(keep: &[RawFd]) {
    #[cfg(target_os = "linux")]
    close_inherited_linux(keep);
    #[cfg(not(target_os = "linux"))]
    {
        let max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
        let max = if max > 0 { max as RawFd } else { 1024 };
        for fd in 3..max {
            if !keep.contains(&fd) {
                unsafe {
                    libc::close(fd);
                }
            }
        }
    }
    // stdio is replaced rather than simply closed so a later write in this
    // process cannot land on a descriptor the kernel has since recycled.
    let devnull = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR) };
    if devnull >= 0 {
        for fd in 0..3 {
            if !keep.contains(&fd) {
                unsafe {
                    libc::dup2(devnull, fd);
                }
            }
        }
        if devnull > 2 && !keep.contains(&devnull) {
            unsafe {
                libc::close(devnull);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn close_inherited_linux(keep: &[RawFd]) {
    let mut kept = [u32::MAX; 8];
    let mut n = 0usize;
    for &fd in keep {
        if fd >= 3 && n < kept.len() {
            kept[n] = fd as u32;
            n += 1;
        }
    }
    kept[..n].sort_unstable();
    let mut start = 3u32;
    for &fd in &kept[..n] {
        if fd > start {
            unsafe {
                libc::syscall(libc::SYS_close_range, start, fd - 1, 0u32);
            }
        }
        if fd >= start {
            start = fd.saturating_add(1);
        }
    }
    unsafe {
        libc::syscall(libc::SYS_close_range, start, u32::MAX, 0u32);
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn controller_death_guard_loop(
    read_fd: RawFd,
    write_fd: RawFd,
    registration_read_fd: RawFd,
    registration_fd: RawFd,
) -> ! {
    unsafe {
        libc::close(write_fd);
        libc::close(registration_fd);
    }
    // The watcher starts before the child is spawned. Close controller
    // descriptors, especially stdin-pipe writers, so it cannot keep a child
    // waiting for EOF after its controller drops them.
    close_inherited_descriptors_except(&[read_fd, registration_read_fd]);
    let mut pid_bytes = [0_u8; std::mem::size_of::<u32>()];
    let mut offset = 0;
    while offset < pid_bytes.len() {
        let read = unsafe {
            libc::read(
                registration_read_fd,
                pid_bytes[offset..].as_mut_ptr().cast(),
                pid_bytes.len() - offset,
            )
        };
        if read == 0 {
            unsafe { libc::_exit(0) };
        }
        if read < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            unsafe { libc::_exit(1) };
        }
        offset += read as usize;
    }
    let process_group = u32::from_ne_bytes(pid_bytes);
    let mut byte = 0_u8;
    loop {
        let read = unsafe { libc::read(read_fd, (&mut byte as *mut u8).cast(), 1) };
        #[cfg(target_os = "macos")]
        if read > 0 {
            unsafe { libc::_exit(0) };
        }
        if read == 0 {
            controller_death_cleanup(process_group);
        }
        if read < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            unsafe {
                libc::_exit(1);
            }
        }
    }
}

#[cfg(unix)]
pub(crate) fn write_u32_nul(buf: &mut [u8; 12], mut value: u32) -> *const libc::c_char {
    buf[11] = 0;
    if value == 0 {
        buf[10] = b'0';
        return buf[10..].as_ptr().cast();
    }
    let mut i = 11;
    while value > 0 {
        i -= 1;
        buf[i] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    buf[i..].as_ptr().cast()
}

/// The death watcher is already a single-threaded fork child. Exec a standalone
/// shell so process discovery can allocate safely while repeatedly tracking
/// descendants by both PID and kernel-reported start time. The root is still
/// alive when controller death closes the pipe, so session/group escapees remain
/// connected through PPID for the first snapshot.
#[cfg(all(unix, not(target_os = "linux")))]
fn controller_death_cleanup(root_pid: u32) -> ! {
    const SCRIPT: &str = concat!(
        r#"
set -eu
root=$1
state=${TMPDIR:-/tmp}/homeboy-child-guard-$$
snapshot=$state.snapshot
trap 'rm -f "$state" "$snapshot"' EXIT
: > "$state"
discover() {
  /bin/ps -axo pid=,ppid=,lstart= > "$snapshot"
  /usr/bin/awk -v root="$root" '
    BEGIN { split("", owned) }
    FILENAME==ARGV[1] { owned[$1 FS $2 FS $3 FS $4 FS $5 FS $6]=1; next }
    { pid=$1; ppid=$2; ident=$3 FS $4 FS $5 FS $6 FS $7; row[pid]=ident; parent[pid]=ppid }
    END {
      if (length(owned)==0 && row[root]!="") owned[root FS row[root]]=1
      changed=1
      while (changed) {
        changed=0
        for (pid in row) {
          for (key in owned) {
            split(key, fields, FS)
            if (parent[pid]==fields[1] && !((pid FS row[pid]) in owned)) {
              owned[pid FS row[pid]]=1; changed=1
            }
          }
        }
      }
      for (key in owned) print key
    }
  ' "$state" "$snapshot" > "$state.next"
  mv "$state.next" "$state"
}
alive() {
  discover
  live=$(/usr/bin/awk 'FILENAME==ARGV[1] { current[$1]=$3 FS $4 FS $5 FS $6 FS $7; next }
    { pid=$1; ident=$2 FS $3 FS $4 FS $5 FS $6; if (current[pid]==ident) print pid }
  ' "$snapshot" "$state")
  [ -n "$live" ]
}
for sig in TERM TERM TERM TERM TERM TERM TERM TERM KILL KILL KILL KILL KILL KILL KILL KILL KILL KILL KILL KILL KILL KILL KILL KILL; do
  alive || exit 0
  for pid in $live; do kill -"$sig" "$pid" 2>/dev/null || true; done
  sleep .025
done
! alive
"#,
        "\0"
    );
    // This fork child must not allocate before exec: another thread may have held malloc's lock.
    let mut root_buf = [0u8; 12];
    let root = write_u32_nul(&mut root_buf, root_pid);
    unsafe {
        libc::execl(
            c"/bin/sh".as_ptr(),
            c"sh".as_ptr(),
            c"-c".as_ptr(),
            SCRIPT.as_ptr().cast::<libc::c_char>(),
            c"homeboy-child-guard".as_ptr(),
            root,
            std::ptr::null::<libc::c_char>(),
        );
        libc::kill(-(root_pid as libc::pid_t), libc::SIGKILL);
        libc::_exit(1);
    }
}

#[cfg(windows)]
fn assign_windows_kill_on_close_job(
    child: &Child,
    job_slot: &Mutex<windows_sys::Win32::Foundation::HANDLE>,
) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() || job == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let configured = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
    };
    let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, child.id()) };
    let assigned = !process.is_null() && unsafe { AssignProcessToJobObject(job, process) } != 0;
    if !process.is_null() {
        unsafe {
            CloseHandle(process);
        }
    }
    if configured == 0 || !assigned {
        unsafe {
            CloseHandle(job);
        }
        return Err(io::Error::last_os_error());
    }
    *job_slot
        .lock()
        .map_err(|_| io::Error::other("controller job handle lock poisoned"))? = job;
    Ok(())
}

pub fn run(program: &str, args: &[&str], context: &str) -> Result<String> {
    let output = Command::new(program).args(args).output().map_err(|e| {
        Error::internal_io(
            format!("Failed to run {}: {}", context, e),
            Some(context.to_string()),
        )
    })?;

    if !output.status.success() {
        return Err(Error::internal_io(
            format!("{} failed: {}", context, error_text(&output)),
            Some(context.to_string()),
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn run_in(dir: &str, program: &str, args: &[&str], context: &str) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| {
            Error::internal_io(
                format!("Failed to run {}: {}", context, e),
                Some(context.to_string()),
            )
        })?;

    if !output.status.success() {
        return Err(Error::internal_io(
            format!("{} failed: {}", context, error_text(&output)),
            Some(context.to_string()),
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn run_in_optional(dir: &str, program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.is_empty() {
        None
    } else {
        Some(stdout)
    }
}

pub fn error_text(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.trim().is_empty() {
        stderr.trim().to_string()
    } else {
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }
}

pub fn succeeded_in(dir: &str, program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CaptureMetadata {
    pub bytes_seen: u64,
    pub bytes_retained: usize,
    pub byte_limit: usize,
    pub bytes_truncated: u64,
    pub truncated: bool,
    pub sha256: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandCaptureMetadata {
    pub stdout: CaptureMetadata,
    pub stderr: CaptureMetadata,
}

#[derive(Debug)]
pub struct BoundedCommandOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub capture: CommandCaptureMetadata,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisedCommandTermination {
    Completed,
    Cancelled,
    TimedOut,
    NoProgress,
}

/// A portable command may emit `HOMEBOY_PROGRESS {"phase":"...","current":"..."}`
/// on either output stream. The marker remains ordinary command output while
/// supervision uses it to report and enforce meaningful forward progress.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandProgress {
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unfinished: Vec<String>,
    /// What counts as liveness after this marker. `output` hands supervision
    /// back to ordinary output, for a phase delegated to an uninstrumented
    /// child (a compiler, an extension test runner); the next marker without
    /// it restores marker-only liveness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liveness: Option<CommandLiveness>,
}

/// The liveness signal a `HOMEBOY_PROGRESS` marker selects.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommandLiveness {
    /// Only markers count, so chatty output cannot mask a stalled test case.
    #[default]
    Progress,
    /// Any output counts.
    Output,
}

#[derive(Debug, Clone, Default)]
pub struct SupervisedCommandHeartbeat {
    pub elapsed: Duration,
    /// Time since the last liveness signal (see `no_progress_timeout`).
    pub last_progress_elapsed: Option<Duration>,
    pub progress: Option<CommandProgress>,
    pub output_tail: String,
}

/// Post-exit infrastructure warning; the root verdict and captured output remain valid.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionCleanupWarning {
    pub root_pid: u32,
    pub process_group: Option<u32>,
    pub failed_step: String,
}

impl ExecutionCleanupWarning {
    fn from_outcome(outcome: ExecutionOutcome, identity: ExecutionIdentity) -> Option<Self> {
        (outcome.cleanup == ExecutionCleanup::Incomplete).then(|| Self {
            root_pid: identity.root_pid,
            process_group: identity.root_pgid,
            failed_step: "process_tree_drain_and_reap".to_string(),
        })
    }
}

#[derive(Debug)]
pub struct SupervisedCommandOutput {
    pub cleanup_warning: Option<ExecutionCleanupWarning>,
    pub output: BoundedCommandOutput,
    pub termination: SupervisedCommandTermination,
    /// Only `HOMEBOY_PROGRESS` markers (not ordinary output) counted as
    /// liveness when the command ended: it emitted a marker and the latest
    /// marker did not hand liveness back to output.
    pub progress_instrumented: bool,
}

impl BoundedCommandOutput {
    pub fn into_output(self) -> Output {
        Output {
            status: self.status,
            stdout: self.stdout,
            stderr: self.stderr,
        }
    }
}

/// Sleep for `interval` between supervision passes, waking as soon as `child`
/// exits. Call it only after `try_wait` returned `None`: the child is then
/// unreaped, so its pid cannot have been reused. A wake reaps nothing; the
/// caller's next `try_wait` does.
fn wait_for_exit(child: &Child, interval: Duration) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        // SAFETY: pidfd_open takes a pid and flags, and touches no memory.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) };
        if fd >= 0 {
            // SAFETY: the call above returned a new descriptor nothing else owns.
            let pidfd = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
            let mut exited = libc::pollfd {
                fd: pidfd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `exited` is one valid pollfd for the length of the call.
            unsafe { libc::poll(&mut exited, 1, interval.as_millis() as libc::c_int) };
            return;
        }
    }
    // No pidfd (not Linux, or a kernel or sandbox that refuses it).
    #[cfg(not(target_os = "linux"))]
    let _ = child;
    thread::sleep(interval);
}

pub fn wait_with_bounded_output(
    mut child: Child,
    byte_limit: usize,
) -> io::Result<BoundedCommandOutput> {
    wait_with_bounded_output_until_cancelled(&mut child, byte_limit, || false)
}

pub fn wait_with_bounded_output_until_cancelled(
    child: &mut Child,
    byte_limit: usize,
    is_cancelled: impl FnMut() -> bool,
) -> io::Result<BoundedCommandOutput> {
    wait_with_bounded_output_until_cancelled_with_stdout_observer(
        child,
        byte_limit,
        is_cancelled,
        None,
    )
}

pub fn wait_with_bounded_output_until_cancelled_with_stdout_observer(
    child: &mut Child,
    byte_limit: usize,
    mut is_cancelled: impl FnMut() -> bool,
    stdout_line_observer: Option<StdoutLineObserver>,
) -> io::Result<BoundedCommandOutput> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_handle = stdout.map(|stream| {
        thread::spawn(move || {
            capture_tail_with_stdout_observer(stream, byte_limit, stdout_line_observer)
        })
    });
    let stderr_handle = stderr
        .map(|stream| thread::spawn(move || capture_command_tail(stream, byte_limit, |_| {})));

    let status = loop {
        if let Some(status) = child.try_wait()? {
            // The command exited, but a background descendant can still hold
            // the inherited stdout/stderr pipes open. Joining the capture
            // readers first would block until that descendant exits, which is
            // an unbounded wait after the work is already done (#11702). Reap
            // the remaining group before joining, exactly as the supervised
            // sibling loop does.
            terminate_remaining_process_group(child.id())?;
            break status;
        }
        if is_cancelled() {
            break terminate_process_tree_and_reap(child)?;
        }
        wait_for_exit(child, Duration::from_millis(10));
    };
    let stdout = join_capture(stdout_handle)?;
    let stderr = join_capture(stderr_handle)?;

    Ok(BoundedCommandOutput {
        status,
        stdout: stdout.bytes,
        stderr: stderr.bytes,
        capture: CommandCaptureMetadata {
            stdout: stdout.metadata,
            stderr: stderr.metadata,
        },
    })
}

pub fn wait_with_bounded_output_until_cancelled_owned(
    owner: &mut ExecutionOwner,
    byte_limit: usize,
    is_cancelled: impl FnMut() -> bool,
) -> io::Result<BoundedCommandOutput> {
    wait_with_bounded_output_until_cancelled_with_stdout_observer_owned(
        owner,
        byte_limit,
        is_cancelled,
        None,
    )
}

pub fn wait_with_bounded_output_until_cancelled_with_stdout_observer_owned(
    owner: &mut ExecutionOwner,
    byte_limit: usize,
    mut is_cancelled: impl FnMut() -> bool,
    stdout_line_observer: Option<StdoutLineObserver>,
) -> io::Result<BoundedCommandOutput> {
    let stdout = owner.child.stdout.take();
    let stderr = owner.child.stderr.take();
    let stdout_handle = stdout.map(|stream| {
        thread::spawn(move || {
            capture_tail_with_stdout_observer(stream, byte_limit, stdout_line_observer)
        })
    });
    let stderr_handle = stderr
        .map(|stream| thread::spawn(move || capture_command_tail(stream, byte_limit, |_| {})));

    // Short Git commands are often chained: poll quickly at first, then settle.
    let mut poll = Duration::from_millis(2);
    let status = loop {
        if let Some(outcome) = owner.try_wait_outcome()? {
            break outcome.into_root_status()?;
        }
        if is_cancelled() {
            break owner.drain_and_reap()?.into_root_status()?;
        }
        thread::sleep(poll);
        poll = (poll * 2).min(Duration::from_millis(100));
    };
    let stdout = join_capture(stdout_handle)?;
    let stderr = join_capture(stderr_handle)?;

    Ok(BoundedCommandOutput {
        status,
        stdout: stdout.bytes,
        stderr: stderr.bytes,
        capture: CommandCaptureMetadata {
            stdout: stdout.metadata,
            stderr: stderr.metadata,
        },
    })
}

/// Wait for an isolated child while retaining bounded output and reporting
/// liveness at a caller-selected cadence. The caller owns durable state; this
/// primitive owns only child supervision and process-tree termination.
pub fn wait_with_bounded_output_supervised(
    child: &mut Child,
    byte_limit: usize,
    timeout: Duration,
    heartbeat_interval: Duration,
    is_cancelled: impl FnMut() -> bool,
    on_heartbeat: impl FnMut(Duration, &str) -> io::Result<()>,
) -> io::Result<SupervisedCommandOutput> {
    wait_with_bounded_output_supervised_with_passthrough(
        child,
        byte_limit,
        timeout,
        heartbeat_interval,
        None,
        is_cancelled,
        on_heartbeat,
    )
}

/// Like [`wait_with_bounded_output_supervised`], with an optional immediate
/// stream tee that does not change bounded capture or supervision behavior.
pub fn wait_with_bounded_output_supervised_with_passthrough(
    child: &mut Child,
    byte_limit: usize,
    timeout: Duration,
    heartbeat_interval: Duration,
    passthrough: Option<StreamChunkObserver>,
    is_cancelled: impl FnMut() -> bool,
    mut on_heartbeat: impl FnMut(Duration, &str) -> io::Result<()>,
) -> io::Result<SupervisedCommandOutput> {
    wait_with_bounded_output_supervised_with_progress_and_passthrough(
        child,
        byte_limit,
        timeout,
        None,
        heartbeat_interval,
        passthrough,
        is_cancelled,
        |heartbeat| on_heartbeat(heartbeat.elapsed, &heartbeat.output_tail),
    )
}

/// Supervise a child whose platform containment must be closed before output
/// readers are joined. This is required for Windows jobs, where descendants can
/// otherwise retain inherited pipe handles after the direct child exits.
pub fn wait_with_bounded_output_supervised_guarded(
    child: &mut Child,
    guard: &mut ControllerChildGuard,
    byte_limit: usize,
    timeout: Duration,
    heartbeat_interval: Duration,
    mut is_cancelled: impl FnMut() -> bool,
    mut on_heartbeat: impl FnMut(Duration, &str) -> io::Result<()>,
) -> io::Result<SupervisedCommandOutput> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let live_output = Arc::new(Mutex::new(LiveOutputTail::new(byte_limit)));
    let stdout_handle = stdout.map({
        let live_output = Arc::clone(&live_output);
        move |stream| {
            thread::spawn(move || {
                capture_tail_with_live_snapshot(stream, byte_limit, true, live_output, None)
            })
        }
    });
    let stderr_handle = stderr.map({
        let live_output = Arc::clone(&live_output);
        move |stream| {
            thread::spawn(move || {
                capture_tail_with_live_snapshot(stream, byte_limit, false, live_output, None)
            })
        }
    });
    let started = std::time::Instant::now();
    let mut last_heartbeat = started.checked_sub(heartbeat_interval).unwrap_or(started);
    let mut cleanup_warning = None;
    let supervision: io::Result<_> = loop {
        #[cfg(all(unix, not(target_os = "linux")))]
        if let Err(error) = guard.observe_owned_processes(child.id()) {
            break Err(error);
        }
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(error) => break Err(error),
        };
        if let Some(status) = status {
            let deadline = std::time::Instant::now() + PROCESS_TREE_CLEANUP_DEADLINE;
            break (|| {
                let identity = guard.execution_identity(child.id())?;
                let outcome = guard.outcome_after_wait(status, identity)?;
                cleanup_warning = ExecutionCleanupWarning::from_outcome(outcome, identity);
                Ok((
                    outcome.root_status,
                    SupervisedCommandTermination::Completed,
                    deadline,
                ))
            })();
        }
        if is_cancelled() {
            let deadline = std::time::Instant::now() + PROCESS_TREE_CLEANUP_DEADLINE;
            break guard
                .terminate_and_reap(child, deadline)
                .map(|status| (status, SupervisedCommandTermination::Cancelled, deadline));
        }
        if started.elapsed() >= timeout {
            let deadline = std::time::Instant::now() + PROCESS_TREE_CLEANUP_DEADLINE;
            break guard
                .terminate_and_reap(child, deadline)
                .map(|status| (status, SupervisedCommandTermination::TimedOut, deadline));
        }
        if last_heartbeat.elapsed() >= heartbeat_interval {
            let heartbeat = live_output
                .lock()
                .map(|tail| tail.heartbeat(started.elapsed()))
                .unwrap_or_default();
            if let Err(error) = on_heartbeat(heartbeat.elapsed, &heartbeat.output_tail) {
                let deadline = std::time::Instant::now() + PROCESS_TREE_CLEANUP_DEADLINE;
                break Err(match guard.terminate_and_reap(child, deadline) {
                    Ok(_) => error,
                    Err(cleanup_error) => io::Error::other(format!(
                        "{error}; failed to terminate guarded child after heartbeat failure: {cleanup_error}"
                    )),
                });
            }
            last_heartbeat = std::time::Instant::now();
        }
        thread::sleep(Duration::from_millis(50));
    };
    let (status, termination, cleanup_deadline) = match supervision {
        Ok(supervision) => supervision,
        Err(primary) => {
            let deadline = std::time::Instant::now() + PROCESS_TREE_CLEANUP_DEADLINE;
            let cleanup = guard.terminate_and_reap_bounded(child).err();
            let capture = join_capture_pair(stdout_handle, stderr_handle, deadline).err();
            return Err(io::Error::other(format!(
                "{primary}{}{}",
                cleanup
                    .map(|error| format!("; guarded cleanup failed: {error}"))
                    .unwrap_or_default(),
                capture
                    .map(|error| format!("; output cleanup failed: {error}"))
                    .unwrap_or_default(),
            )));
        }
    };
    let capture_deadline = cleanup_deadline.min(std::time::Instant::now() + CAPTURE_JOIN_GRACE);
    let (stdout, stderr) = join_capture_pair(stdout_handle, stderr_handle, capture_deadline)?;
    Ok(SupervisedCommandOutput {
        cleanup_warning,
        output: BoundedCommandOutput {
            status,
            stdout: stdout.bytes,
            stderr: stderr.bytes,
            capture: CommandCaptureMetadata {
                stdout: stdout.metadata,
                stderr: stderr.metadata,
            },
        },
        termination,
        progress_instrumented: live_output.lock().is_ok_and(|live| live.marker_only()),
    })
}

fn join_capture_pair(
    stdout: Option<thread::JoinHandle<io::Result<BoundedStreamCapture>>>,
    stderr: Option<thread::JoinHandle<io::Result<BoundedStreamCapture>>>,
    deadline: std::time::Instant,
) -> io::Result<(BoundedStreamCapture, BoundedStreamCapture)> {
    let stdout = join_capture_bounded(stdout, deadline);
    let stderr = join_capture_bounded(stderr, deadline);
    match (stdout, stderr) {
        (Ok(stdout), Ok(stderr)) => Ok((stdout, stderr)),
        (Err(stdout), Err(stderr)) => Err(io::Error::other(format!(
            "stdout capture cleanup failed: {stdout}; stderr capture cleanup failed: {stderr}"
        ))),
        (Err(error), _) | (_, Err(error)) => Err(error),
    }
}

/// Supervise a command with wall-clock and optional no-progress deadlines.
/// `no_progress_timeout` measures time since the last liveness signal: any
/// output until the first valid `HOMEBOY_PROGRESS` marker, then markers only,
/// so ordinary output cannot mask a stalled instrumented test case.
pub fn wait_with_bounded_output_supervised_with_progress(
    child: &mut Child,
    byte_limit: usize,
    timeout: Duration,
    no_progress_timeout: Option<Duration>,
    heartbeat_interval: Duration,
    is_cancelled: impl FnMut() -> bool,
    on_heartbeat: impl FnMut(SupervisedCommandHeartbeat) -> io::Result<()>,
) -> io::Result<SupervisedCommandOutput> {
    wait_with_bounded_output_supervised_with_progress_and_passthrough(
        child,
        byte_limit,
        timeout,
        no_progress_timeout,
        heartbeat_interval,
        None,
        is_cancelled,
        on_heartbeat,
    )
}

/// Like [`wait_with_bounded_output_supervised_with_progress`], but all command
/// supervision and cleanup must complete by `deadline`.
pub fn wait_with_bounded_output_supervised_with_progress_until(
    child: &mut Child,
    byte_limit: usize,
    deadline: std::time::Instant,
    no_progress_timeout: Option<Duration>,
    heartbeat_interval: Duration,
    mut is_cancelled: impl FnMut() -> bool,
    mut on_heartbeat: impl FnMut(SupervisedCommandHeartbeat) -> io::Result<()>,
) -> io::Result<SupervisedCommandOutput> {
    // Reserve a small part of the caller's deadline for signal delivery, reaping,
    // and capture joins. The operation cannot spend its entire budget on work and
    // then extend it again during cleanup.
    const CLEANUP_RESERVE: Duration = Duration::from_millis(50);
    let supervision_deadline = deadline.checked_sub(CLEANUP_RESERVE).unwrap_or(deadline);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let live_output = Arc::new(Mutex::new(LiveOutputTail::new(byte_limit)));
    let stdout_handle = stdout.map({
        let live_output = Arc::clone(&live_output);
        move |stream| {
            thread::spawn(move || {
                capture_tail_with_live_snapshot(stream, byte_limit, true, live_output, None)
            })
        }
    });
    let stderr_handle = stderr.map({
        let live_output = Arc::clone(&live_output);
        move |stream| {
            thread::spawn(move || {
                capture_tail_with_live_snapshot(stream, byte_limit, false, live_output, None)
            })
        }
    });
    let started = std::time::Instant::now();
    let mut last_heartbeat = started.checked_sub(heartbeat_interval).unwrap_or(started);
    let (status, termination) = loop {
        if let Some(status) = child.try_wait()? {
            terminate_remaining_process_group(child.id())?;
            break (status, SupervisedCommandTermination::Completed);
        }
        if is_cancelled() {
            break (
                terminate_process_tree_and_reap_until(child, deadline)?,
                SupervisedCommandTermination::Cancelled,
            );
        }
        if std::time::Instant::now() >= supervision_deadline {
            break (
                terminate_process_tree_and_reap_until(child, deadline)?,
                SupervisedCommandTermination::TimedOut,
            );
        }
        if no_progress_timeout.is_some_and(|limit| {
            live_output
                .lock()
                .map(|live| live.quiet_for(started.elapsed()) >= limit)
                .unwrap_or(false)
        }) {
            break (
                terminate_process_tree_and_reap_until(child, deadline)?,
                SupervisedCommandTermination::NoProgress,
            );
        }
        if last_heartbeat.elapsed() >= heartbeat_interval {
            let heartbeat = live_output
                .lock()
                .map(|tail| tail.heartbeat(started.elapsed()))
                .unwrap_or_default();
            if let Err(error) = on_heartbeat(heartbeat) {
                return match terminate_process_tree_and_reap_until(child, deadline) {
                    Ok(_) => Err(error),
                    Err(cleanup_error) => Err(io::Error::other(format!(
                        "{error}; failed to terminate and reap supervised child after heartbeat failure: {cleanup_error}"
                    ))),
                };
            }
            last_heartbeat = std::time::Instant::now();
        }
        thread::sleep(
            Duration::from_millis(10)
                .min(supervision_deadline.saturating_duration_since(std::time::Instant::now())),
        );
    };
    let (stdout, stderr) = join_capture_pair(stdout_handle, stderr_handle, deadline)?;
    Ok(SupervisedCommandOutput {
        cleanup_warning: None,
        output: BoundedCommandOutput {
            status,
            stdout: stdout.bytes,
            stderr: stderr.bytes,
            capture: CommandCaptureMetadata {
                stdout: stdout.metadata,
                stderr: stderr.metadata,
            },
        },
        termination,
        progress_instrumented: live_output.lock().is_ok_and(|live| live.marker_only()),
    })
}

/// Supervise a command with optional structured progress and an immediate
/// bounded-output stream tee.
#[allow(clippy::too_many_arguments)]
pub fn wait_with_bounded_output_supervised_with_progress_and_passthrough(
    child: &mut Child,
    byte_limit: usize,
    timeout: Duration,
    no_progress_timeout: Option<Duration>,
    heartbeat_interval: Duration,
    passthrough: Option<StreamChunkObserver>,
    mut is_cancelled: impl FnMut() -> bool,
    mut on_heartbeat: impl FnMut(SupervisedCommandHeartbeat) -> io::Result<()>,
) -> io::Result<SupervisedCommandOutput> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let live_output = Arc::new(Mutex::new(LiveOutputTail::new(byte_limit)));
    let stdout_handle = stdout.map({
        let live_output = Arc::clone(&live_output);
        let passthrough = passthrough.clone();
        move |stream| {
            thread::spawn(move || {
                capture_tail_with_live_snapshot(stream, byte_limit, true, live_output, passthrough)
            })
        }
    });
    let stderr_handle = stderr.map({
        let live_output = Arc::clone(&live_output);
        let passthrough = passthrough.clone();
        move |stream| {
            thread::spawn(move || {
                capture_tail_with_live_snapshot(stream, byte_limit, false, live_output, passthrough)
            })
        }
    });
    let started = std::time::Instant::now();
    // Persist an initial live record even when a busy runner reaches the
    // deadline before one full heartbeat interval has elapsed.
    let mut last_heartbeat = started.checked_sub(heartbeat_interval).unwrap_or(started);
    let (status, termination) = loop {
        if let Some(status) = child.try_wait()? {
            terminate_remaining_process_group(child.id())?;
            break (status, SupervisedCommandTermination::Completed);
        }
        if is_cancelled() {
            break (
                terminate_process_tree_and_reap(child)?,
                SupervisedCommandTermination::Cancelled,
            );
        }
        if started.elapsed() >= timeout {
            break (
                terminate_process_tree_and_reap(child)?,
                SupervisedCommandTermination::TimedOut,
            );
        }
        if no_progress_timeout.is_some_and(|limit| {
            live_output
                .lock()
                .map(|live| live.quiet_for(started.elapsed()) >= limit)
                .unwrap_or(false)
        }) {
            break (
                terminate_process_tree_and_reap(child)?,
                SupervisedCommandTermination::NoProgress,
            );
        }
        if last_heartbeat.elapsed() >= heartbeat_interval {
            let heartbeat = live_output
                .lock()
                .map(|tail| tail.heartbeat(started.elapsed()))
                .unwrap_or_default();
            if let Err(error) = on_heartbeat(heartbeat) {
                return match terminate_process_tree_and_reap(child) {
                    Ok(_) => Err(error),
                    Err(cleanup_error) => Err(io::Error::other(format!(
                        "{error}; failed to terminate and reap supervised child after heartbeat failure: {cleanup_error}"
                    ))),
                };
            }
            last_heartbeat = std::time::Instant::now();
        }
        wait_for_exit(child, Duration::from_millis(50));
    };
    let stdout = join_capture(stdout_handle)?;
    let stderr = join_capture(stderr_handle)?;
    Ok(SupervisedCommandOutput {
        cleanup_warning: None,
        output: BoundedCommandOutput {
            status,
            stdout: stdout.bytes,
            stderr: stderr.bytes,
            capture: CommandCaptureMetadata {
                stdout: stdout.metadata,
                stderr: stderr.metadata,
            },
        },
        termination,
        progress_instrumented: live_output.lock().is_ok_and(|live| live.marker_only()),
    })
}

pub fn wait_with_bounded_output_supervised_owned(
    owner: &mut ExecutionOwner,
    byte_limit: usize,
    timeout: Duration,
    heartbeat_interval: Duration,
    is_cancelled: impl FnMut() -> bool,
    mut on_heartbeat: impl FnMut(Duration, &str) -> io::Result<()>,
) -> io::Result<SupervisedCommandOutput> {
    wait_with_bounded_output_supervised_with_progress_owned(
        owner,
        byte_limit,
        timeout,
        None,
        heartbeat_interval,
        None,
        is_cancelled,
        |heartbeat| on_heartbeat(heartbeat.elapsed, &heartbeat.output_tail),
    )
}

/// How often the owned supervisor samples process-tree activity for a given
/// no-progress window: often enough to observe several samples per window,
/// rarely enough that a `/proc` scan stays negligible.
fn activity_sample_interval(no_progress_timeout: Duration) -> Duration {
    (no_progress_timeout / 4).clamp(Duration::from_millis(20), Duration::from_secs(5))
}

/// Supervise an [`ExecutionOwner`] with wall-clock and optional structured-progress
/// deadlines. Cancellation requests owner drain rather than signaling the wait
/// handle as a workload process group.
///
/// Wherever output counts as liveness, so does work by the workload tree: CPU
/// time or I/O counters advancing for a live member
/// ([`ExecutionOwner::process_tree_activity`]). A silent `npm ci` or a libtest
/// suite that prints nothing until a test finishes is busy, not hung, so the
/// no-progress deadline fires only when the tree is both silent and idle. The
/// wall-clock `timeout` remains the hard limit. A zero `no_progress_timeout`
/// disables the no-progress deadline.
#[allow(clippy::too_many_arguments)]
pub fn wait_with_bounded_output_supervised_with_progress_owned(
    owner: &mut ExecutionOwner,
    byte_limit: usize,
    timeout: Duration,
    no_progress_timeout: Option<Duration>,
    heartbeat_interval: Duration,
    passthrough: Option<StreamChunkObserver>,
    mut is_cancelled: impl FnMut() -> bool,
    mut on_heartbeat: impl FnMut(SupervisedCommandHeartbeat) -> io::Result<()>,
) -> io::Result<SupervisedCommandOutput> {
    let stdout = owner.child.stdout.take();
    let stderr = owner.child.stderr.take();
    let live_output = Arc::new(Mutex::new(LiveOutputTail::new(byte_limit)));
    let stdout_handle = stdout.map({
        let live_output = Arc::clone(&live_output);
        let passthrough = passthrough.clone();
        move |stream| {
            thread::spawn(move || {
                capture_tail_with_live_snapshot(stream, byte_limit, true, live_output, passthrough)
            })
        }
    });
    let stderr_handle = stderr.map({
        let live_output = Arc::clone(&live_output);
        let passthrough = passthrough.clone();
        move |stream| {
            thread::spawn(move || {
                capture_tail_with_live_snapshot(stream, byte_limit, false, live_output, passthrough)
            })
        }
    });
    let no_progress_timeout = no_progress_timeout.filter(|limit| !limit.is_zero());
    let started = std::time::Instant::now();
    let mut last_heartbeat = started.checked_sub(heartbeat_interval).unwrap_or(started);
    let mut activity = no_progress_timeout.map(|limit| {
        (
            owner.process_tree_activity(),
            std::time::Instant::now(),
            activity_sample_interval(limit),
        )
    });
    let mut cleanup_warning = None;
    let (status, termination) = loop {
        if let Some((previous, sampled_at, interval)) = activity.as_mut() {
            if sampled_at.elapsed() >= *interval {
                let current = owner.process_tree_activity();
                if current.advanced_since(previous) {
                    if let Ok(mut live) = live_output.lock() {
                        live.last_activity_at = Some(std::time::Instant::now());
                    }
                }
                *previous = current;
                *sampled_at = std::time::Instant::now();
            }
        }
        if let Some(outcome) = owner.try_wait_outcome()? {
            cleanup_warning = ExecutionCleanupWarning::from_outcome(outcome, owner.identity());
            break (outcome.root_status, SupervisedCommandTermination::Completed);
        }
        if is_cancelled() {
            break (
                owner.drain_and_reap()?.into_root_status()?,
                SupervisedCommandTermination::Cancelled,
            );
        }
        if started.elapsed() >= timeout {
            break (
                owner.drain_and_reap()?.into_root_status()?,
                SupervisedCommandTermination::TimedOut,
            );
        }
        if no_progress_timeout.is_some_and(|limit| {
            live_output
                .lock()
                .map(|live| live.quiet_for(started.elapsed()) >= limit)
                .unwrap_or(false)
        }) {
            break (
                owner.drain_and_reap()?.into_root_status()?,
                SupervisedCommandTermination::NoProgress,
            );
        }
        if last_heartbeat.elapsed() >= heartbeat_interval {
            let heartbeat = live_output
                .lock()
                .map(|tail| tail.heartbeat(started.elapsed()))
                .unwrap_or_default();
            if let Err(error) = on_heartbeat(heartbeat) {
                return match owner.drain_and_reap() {
                    Ok(_) => Err(error),
                    Err(cleanup_error) => Err(io::Error::other(format!(
                        "{error}; failed to drain execution owner after heartbeat failure: {cleanup_error}"
                    ))),
                };
            }
            last_heartbeat = std::time::Instant::now();
        }
        wait_for_exit(&owner.child, Duration::from_millis(50));
    };
    let (stdout, stderr) = join_capture_pair(
        stdout_handle,
        stderr_handle,
        std::time::Instant::now() + CAPTURE_JOIN_GRACE,
    )?;
    Ok(SupervisedCommandOutput {
        cleanup_warning,
        output: BoundedCommandOutput {
            status,
            stdout: stdout.bytes,
            stderr: stderr.bytes,
            capture: CommandCaptureMetadata {
                stdout: stdout.metadata,
                stderr: stderr.metadata,
            },
        },
        termination,
        progress_instrumented: live_output.lock().is_ok_and(|live| live.marker_only()),
    })
}

/// A command can exit before a background descendant closes inherited output
/// pipes. Stop that remaining process group before joining capture readers.
///
/// This is the unmanaged isolated-group path. Supervised Linux executions must
/// drain through [`ExecutionOwner`] instead of treating `Child::id` as the
/// workload process group.
#[cfg(unix)]
pub fn terminate_remaining_process_group(root_pid: u32) -> io::Result<()> {
    if !process_group_is_running(root_pid).unwrap_or(false) {
        return Ok(());
    }
    signal_process_group(root_pid, libc::SIGTERM)?;
    if wait_for_process_group_exit_without_child(root_pid, PROCESS_TREE_TERM_GRACE) {
        return Ok(());
    }
    signal_process_group(root_pid, libc::SIGKILL)?;
    if wait_for_process_group_exit_without_child(root_pid, PROCESS_TREE_KILL_GRACE) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("process group {root_pid} remained alive after its root exited"),
    ))
}

#[cfg(not(unix))]
pub fn terminate_remaining_process_group(_root_pid: u32) -> io::Result<()> {
    Ok(())
}

struct LiveOutputTail {
    stdout: TailCapture,
    stderr: TailCapture,
    last_progress: Option<(CommandProgress, std::time::Instant)>,
    last_output_at: Option<std::time::Instant>,
    /// Last time the supervised process tree advanced its CPU or I/O counters.
    /// Counts as liveness exactly like output: a silent but busy build or test
    /// run is making progress (#17958, #18554).
    last_activity_at: Option<std::time::Instant>,
}

impl LiveOutputTail {
    fn new(byte_limit: usize) -> Self {
        Self {
            stdout: TailCapture::new(byte_limit),
            stderr: TailCapture::new(byte_limit),
            last_progress: None,
            last_output_at: None,
            last_activity_at: None,
        }
    }

    fn render(&self) -> String {
        let stdout = String::from_utf8_lossy(&self.stdout.bytes);
        let stderr = String::from_utf8_lossy(&self.stderr.bytes);
        match (stdout.trim(), stderr.trim()) {
            ("", "") => String::new(),
            (stdout, "") => format!("stdout:\n{stdout}"),
            ("", stderr) => format!("stderr:\n{stderr}"),
            (stdout, stderr) => format!("stdout:\n{stdout}\nstderr:\n{stderr}"),
        }
    }

    fn record_progress_line(&mut self, line: &[u8]) {
        const PREFIX: &[u8] = b"HOMEBOY_PROGRESS ";
        let Some(body) = line.strip_prefix(PREFIX) else {
            return;
        };
        let Ok(progress) = serde_json::from_slice::<CommandProgress>(body) else {
            return;
        };
        if progress.phase.trim().is_empty() {
            return;
        }
        self.last_progress = Some((progress, std::time::Instant::now()));
    }

    /// Only markers count as liveness: the command emitted a marker and the
    /// latest one did not hand liveness back to output.
    fn marker_only(&self) -> bool {
        self.last_progress
            .as_ref()
            .is_some_and(|(progress, _)| progress.liveness != Some(CommandLiveness::Output))
    }

    /// Time since the last liveness signal. Until the first valid
    /// `HOMEBOY_PROGRESS` marker any output counts; once a command has emitted
    /// a marker it is instrumented, and only markers count, so chatty output
    /// cannot mask a stalled test case. A marker with `"liveness":"output"`
    /// makes output count again until the next marker. Process-tree activity
    /// counts wherever output does.
    fn quiet_for(&self, elapsed: Duration) -> Duration {
        let marker_at = self.last_progress.as_ref().map(|(_, at)| *at);
        let last_signal = if self.marker_only() {
            marker_at
        } else {
            marker_at
                .max(self.last_output_at)
                .max(self.last_activity_at)
        };
        last_signal.map_or(elapsed, |at| at.elapsed())
    }

    fn heartbeat(&self, elapsed: Duration) -> SupervisedCommandHeartbeat {
        SupervisedCommandHeartbeat {
            elapsed,
            last_progress_elapsed: Some(self.quiet_for(elapsed)),
            progress: self
                .last_progress
                .as_ref()
                .map(|(progress, _)| progress.clone()),
            output_tail: self.render(),
        }
    }
}

fn capture_tail_with_live_snapshot(
    reader: impl Read,
    byte_limit: usize,
    stdout: bool,
    live_output: Arc<Mutex<LiveOutputTail>>,
    passthrough: Option<StreamChunkObserver>,
) -> io::Result<BoundedStreamCapture> {
    let mut pending = Vec::new();
    let mut discard_until_newline = false;
    capture_command_tail(reader, byte_limit, |chunk| {
        if let Some(passthrough) = &passthrough {
            passthrough(chunk, !stdout);
        }
        if let Ok(mut live) = live_output.lock() {
            live.last_output_at = Some(std::time::Instant::now());
            let destination = if stdout {
                &mut live.stdout
            } else {
                &mut live.stderr
            };
            destination.push(chunk);
            for byte in chunk {
                if discard_until_newline {
                    if *byte == b'\n' {
                        discard_until_newline = false;
                    }
                    continue;
                }
                if *byte == b'\n' {
                    live.record_progress_line(&pending);
                    pending.clear();
                } else if pending.len() < MAX_OBSERVED_LINE_BYTES {
                    pending.push(*byte);
                } else {
                    pending.clear();
                    discard_until_newline = true;
                }
            }
        }
    })
}

/// Make the child its own process-group leader before exec on Unix without
/// adding a hook that would prevent `posix_spawn`.
pub fn isolate_process_tree(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    #[cfg(not(unix))]
    {
        let _ = command;
    }
}

#[cfg(target_os = "linux")]
struct ExecutionSupervisorExecutable {
    path: std::ffi::CString,
    command: std::ffi::CString,
}

#[cfg(target_os = "linux")]
static EXECUTION_SUPERVISOR_EXECUTABLE: std::sync::OnceLock<ExecutionSupervisorExecutable> =
    std::sync::OnceLock::new();

/// Opt in to a fresh supervisor image. The first registration wins; callers
/// must dispatch `__execution_supervisor` before initializing application state.
#[cfg(target_os = "linux")]
pub fn register_execution_supervisor_executable(
    path: impl AsRef<std::path::Path>,
) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_ref().as_os_str().as_bytes())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let _ = EXECUTION_SUPERVISOR_EXECUTABLE.set(ExecutionSupervisorExecutable {
        path,
        command: std::ffi::CString::new("__execution_supervisor").unwrap(),
    });
    Ok(())
}

/// Enter the internal supervisor protocol after exec. This never initializes
/// application state and exits directly when supervision is complete.
#[cfg(target_os = "linux")]
pub fn run_execution_supervisor_child(args: &[String]) -> ! {
    if let [root, liveness, protocol] = args {
        if let (Ok(root), Ok(liveness), Ok(protocol)) = (
            root.parse::<u32>(),
            liveness.parse::<RawFd>(),
            protocol.parse::<RawFd>(),
        ) {
            if root > 0 && root <= i32::MAX as u32 && liveness >= -1 && protocol >= 0 {
                execution_supervisor_loop(root, liveness, protocol);
            }
        }
    }
    unsafe { libc::_exit(1) }
}

/// NUL-terminated decimal formatting without allocation in the post-fork child.
#[cfg(target_os = "linux")]
fn supervisor_decimal(value: i32, buffer: &mut [u8; 12]) -> *const libc::c_char {
    let negative = value < 0;
    let mut value = value.unsigned_abs();
    let mut index = buffer.len() - 1;
    buffer[index] = 0;
    loop {
        index -= 1;
        buffer[index] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    if negative {
        index -= 1;
        buffer[index] = b'-';
    }
    buffer[index..].as_ptr().cast()
}

#[cfg(unix)]
fn configure_isolated_process_tree(
    command: &mut Command,
    registration_fd: RawFd,
    liveness_read_fd: RawFd,
) {
    #[cfg(target_os = "linux")]
    let supervisor_executable = EXECUTION_SUPERVISOR_EXECUTABLE.get();
    unsafe {
        use std::os::unix::process::CommandExt;

        command.pre_exec(move || {
            #[cfg(target_os = "linux")]
            {
                if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setpgid(0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let root = libc::fork();
                if root < 0 {
                    return Err(io::Error::last_os_error());
                }
                if root == 0 {
                    if registration_fd >= 0 {
                        libc::close(registration_fd);
                    }
                    if liveness_read_fd >= 0 {
                        libc::close(liveness_read_fd);
                    }
                    if libc::setpgid(0, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    return Ok(());
                }
                if let Some(executable) = supervisor_executable {
                    let mut descriptors_ready = true;
                    for fd in [liveness_read_fd, registration_fd] {
                        if fd >= 0 {
                            let flags = libc::fcntl(fd, libc::F_GETFD);
                            if flags < 0
                                || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                            {
                                descriptors_ready = false;
                            }
                        }
                    }
                    if descriptors_ready {
                        let mut root_buffer = [0; 12];
                        let mut liveness_buffer = [0; 12];
                        let mut protocol_buffer = [0; 12];
                        let argv = [
                            executable.path.as_ptr(),
                            executable.command.as_ptr(),
                            supervisor_decimal(root, &mut root_buffer),
                            supervisor_decimal(liveness_read_fd, &mut liveness_buffer),
                            supervisor_decimal(registration_fd, &mut protocol_buffer),
                            std::ptr::null(),
                        ];
                        unsafe extern "C" {
                            static environ: *const *const libc::c_char;
                        }
                        libc::execve(executable.path.as_ptr(), argv.as_ptr(), environ);
                    }
                }
                // Failed exec (or no opt-in): retain the original supervision.
                execution_supervisor_loop(root as u32, liveness_read_fd, registration_fd);
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = liveness_read_fd;
                if libc::setpgid(0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if registration_fd >= 0 {
                    let pid = libc::getpid() as u32;
                    let bytes = pid.to_ne_bytes();
                    if libc::write(registration_fd, bytes.as_ptr().cast(), bytes.len())
                        != bytes.len() as isize
                    {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            }
        });
    }
}

#[cfg(target_os = "linux")]
fn signal_pid(pid: u32, signal: libc::c_int) -> io::Result<()> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Ok(());
    }
    unsafe {
        if libc::kill(pid as libc::pid_t, signal) != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
extern "C" fn handle_supervisor_term(_signal: libc::c_int) {
    SUPERVISOR_TEARDOWN.store(1, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(target_os = "linux")]
fn execution_supervisor_loop(
    root_pid: u32,
    liveness_read_fd: RawFd,
    protocol_write_fd: RawFd,
) -> ! {
    // Install teardown handling before publishing the identity. The
    // controller's attach returns as soon as it reads the identity, and a
    // cancellation that follows immediately sends SIGTERM here. Under the
    // default disposition that signal killed the supervisor before it wrote a
    // terminal record, so the owner saw a closed protocol and the workload
    // tree lost its supervisor (#19728).
    SUPERVISOR_TEARDOWN.store(0, std::sync::atomic::Ordering::Relaxed);
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handle_supervisor_term as *const () as libc::sighandler_t;
        if libc::sigemptyset(&mut action.sa_mask) != 0
            || libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut()) != 0
        {
            libc::_exit(1);
        }
        if liveness_read_fd >= 0
            && libc::fcntl(liveness_read_fd, libc::F_SETFL, libc::O_NONBLOCK) == -1
        {
            libc::_exit(1);
        }
    }
    // The supervisor is the root's parent and has not reaped it yet, so the
    // root's `/proc` entry exists even if it already exited. Reading the start
    // time here, rather than in the controller after `spawn` returns, keeps a
    // short-lived root from being reaped before its identity is captured.
    let mut identity = [0_u8; EXECUTION_PROTOCOL_IDENTITY_LEN];
    identity[..4].copy_from_slice(&root_pid.to_ne_bytes());
    identity[4..8].copy_from_slice(&root_pid.to_ne_bytes());
    identity[8..].copy_from_slice(&supervisor_read_root_starttime(root_pid).to_ne_bytes());
    if protocol_write_fd < 0 || !write_all_fd(protocol_write_fd, &identity) {
        unsafe { libc::_exit(1) };
    }
    // In the in-place fallback, close the std exec-error pipe write end
    // inherited from Command::spawn. After supervisor exec it is already closed
    // by CLOEXEC. The root child still holds its copy, so spawn can return on
    // root exec success or receive the root exec errno. Keep descriptor cleanup
    // in both paths so no unrelated inherited descriptors survive.
    let mut keep = [-1; 2];
    let mut n = 0;
    if liveness_read_fd >= 0 {
        keep[n] = liveness_read_fd;
        n += 1;
    }
    if protocol_write_fd >= 0 {
        keep[n] = protocol_write_fd;
        n += 1;
    }
    close_inherited_descriptors_except(&keep[..n]);

    let mut liveness_fd = liveness_read_fd;
    let mut root_wait_status = 0;
    let mut root_reaped = false;
    let mut tearing_down = false;
    let mut kill_phase = false;
    let mut delivered = 0;
    let mut controller_loss = false;
    let mut phase_deadline = supervisor_now();
    // Short Git commands are often chained: poll quickly at first, then settle.
    let mut poll = Duration::from_millis(1);

    loop {
        let mut adopted_unsignalled = false;
        loop {
            let mut status = 0;
            let reaped = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if reaped > 0 {
                // Its children are ours now, and may have left the root's
                // group, so no earlier signal reached them.
                adopted_unsignalled = true;
                if reaped == root_pid as libc::pid_t {
                    root_wait_status = status;
                    root_reaped = true;
                    if !tearing_down {
                        tearing_down = true;
                        kill_phase = false;
                        phase_deadline = supervisor_deadline(PROCESS_TREE_TERM_GRACE);
                    }
                }
                continue;
            }
            if reaped < 0 {
                let errno = io::Error::last_os_error().raw_os_error();
                if errno == Some(libc::EINTR) {
                    continue;
                }
                if errno == Some(libc::ECHILD) && root_reaped {
                    supervisor_finish(
                        protocol_write_fd,
                        EXECUTION_PROTOCOL_COMPLETE | delivered,
                        root_wait_status,
                    );
                }
            }
            break;
        }

        let liveness_closed = supervisor_liveness_closed(&mut liveness_fd);
        // Read after liveness. A requested drain signals first, so its SIGTERM
        // is always visible by the time its pipe reads as closed.
        let drain_requested = SUPERVISOR_TEARDOWN.load(std::sync::atomic::Ordering::Relaxed) != 0;
        if !tearing_down && (drain_requested || liveness_closed) {
            tearing_down = true;
            controller_loss = liveness_closed && !drain_requested;
            kill_phase = false;
            phase_deadline = supervisor_deadline(if controller_loss {
                CONTROLLER_LOSS_TERM_GRACE
            } else {
                PROCESS_TREE_TERM_GRACE
            });
        } else if tearing_down && supervisor_deadline_reached(phase_deadline) {
            if !kill_phase {
                kill_phase = true;
                phase_deadline = supervisor_deadline(if controller_loss {
                    CONTROLLER_LOSS_KILL_GRACE
                } else {
                    PROCESS_TREE_KILL_GRACE
                });
            } else if root_reaped && !adopted_unsignalled {
                // Until the root is reaped, its descendants outside its group
                // are not ours to signal. Leaving earlier would abandon them;
                // the controller bounds its own wait.
                supervisor_finish(
                    protocol_write_fd,
                    EXECUTION_PROTOCOL_INCOMPLETE | delivered,
                    root_wait_status,
                );
            }
        }

        if tearing_down {
            let (signal, flag) = if kill_phase {
                (libc::SIGKILL, PROTOCOL_KILL_DELIVERED)
            } else {
                (libc::SIGTERM, PROTOCOL_TERM_DELIVERED)
            };
            if supervisor_signal_remaining(root_pid, signal) {
                delivered |= flag;
            }
        }

        supervisor_idle(&mut liveness_fd, poll);
        poll = (poll * 2).min(PROCESS_TREE_POLL_INTERVAL);
    }
}

/// Async-signal-safe read of `/proc/<pid>/stat` field 22 for the post-fork
/// supervisor: no allocation, raw syscalls only. Returns 0 when unreadable.
#[cfg(target_os = "linux")]
fn supervisor_read_root_starttime(pid: u32) -> u64 {
    let mut path = [0_u8; 32];
    let prefix = b"/proc/";
    path[..prefix.len()].copy_from_slice(prefix);
    let mut digits = [0_u8; 10];
    let mut value = pid;
    let mut count = 0;
    loop {
        digits[count] = b'0' + (value % 10) as u8;
        count += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    let mut end = prefix.len();
    for index in (0..count).rev() {
        path[end] = digits[index];
        end += 1;
    }
    let suffix = b"/stat\0";
    path[end..end + suffix.len()].copy_from_slice(suffix);

    let mut stat = [0_u8; 1024];
    let length = unsafe {
        let fd = libc::open(path.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return 0;
        }
        let length = libc::read(fd, stat.as_mut_ptr().cast(), stat.len());
        libc::close(fd);
        length
    };
    if length <= 0 {
        return 0;
    }
    parse_stat_starttime(&stat[..length as usize]).unwrap_or(0)
}

/// Field 22 of a `/proc/<pid>/stat` line: the 20th field after `comm`, which
/// is the last `)`-terminated token.
#[cfg(any(target_os = "linux", test))]
fn parse_stat_starttime(stat: &[u8]) -> Option<u64> {
    let close = stat.iter().rposition(|byte| *byte == b')')?;
    let mut field = 0;
    let mut ticks: Option<u64> = None;
    let mut in_token = false;
    for byte in &stat[close + 1..] {
        if byte.is_ascii_whitespace() {
            if in_token && field == 20 {
                return ticks;
            }
            in_token = false;
            continue;
        }
        if !in_token {
            in_token = true;
            field += 1;
        }
        if field == 20 {
            let digit = byte.checked_sub(b'0').filter(|digit| *digit <= 9)?;
            ticks = Some(
                ticks
                    .unwrap_or(0)
                    .checked_mul(10)?
                    .checked_add(digit as u64)?,
            );
        }
    }
    (in_token && field == 20).then_some(ticks).flatten()
}

#[cfg(target_os = "linux")]
fn supervisor_now() -> libc::timespec {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } != 0 {
        unsafe { libc::_exit(1) };
    }
    now
}

#[cfg(target_os = "linux")]
fn supervisor_deadline(grace: Duration) -> libc::timespec {
    let mut deadline = supervisor_now();
    deadline.tv_sec += grace.as_secs() as libc::time_t;
    deadline.tv_nsec += grace.subsec_nanos() as libc::c_long;
    if deadline.tv_nsec >= 1_000_000_000 {
        deadline.tv_sec += 1;
        deadline.tv_nsec -= 1_000_000_000;
    }
    deadline
}

#[cfg(target_os = "linux")]
fn supervisor_deadline_reached(deadline: libc::timespec) -> bool {
    let now = supervisor_now();
    now.tv_sec > deadline.tv_sec
        || (now.tv_sec == deadline.tv_sec && now.tv_nsec >= deadline.tv_nsec)
}

#[cfg(target_os = "linux")]
fn supervisor_disable_liveness(fd: &mut RawFd) {
    if *fd >= 0 {
        unsafe {
            libc::close(*fd);
        }
        *fd = -1;
    }
}

#[cfg(target_os = "linux")]
fn supervisor_liveness_closed(fd: &mut RawFd) -> bool {
    if *fd < 0 {
        return true;
    }
    let mut byte = 0_u8;
    loop {
        let read = unsafe { libc::read(*fd, (&mut byte as *mut u8).cast(), 1) };
        if read == 0 {
            supervisor_disable_liveness(fd);
            return true;
        }
        if read > 0 {
            continue;
        }
        let errno = io::Error::last_os_error().raw_os_error();
        if matches!(errno, Some(libc::EINTR | libc::EAGAIN)) {
            return false;
        }
        supervisor_disable_liveness(fd);
        return true;
    }
}

#[cfg(target_os = "linux")]
fn supervisor_idle(fd: &mut RawFd, interval: Duration) {
    if *fd >= 0 {
        let mut pollfd = libc::pollfd {
            fd: *fd,
            events: libc::POLLIN | libc::POLLHUP,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut pollfd, 1, interval.as_millis() as libc::c_int) };
        if result > 0 && pollfd.revents & (libc::POLLHUP | libc::POLLIN | libc::POLLERR) != 0 {
            if supervisor_liveness_closed(fd) {
                return;
            }
        }
        return;
    }
    let mut sleep_for = libc::timespec {
        tv_sec: 0,
        tv_nsec: interval.as_nanos() as libc::c_long,
    };
    unsafe {
        libc::nanosleep(&mut sleep_for, std::ptr::null_mut());
    }
}

#[cfg(target_os = "linux")]
fn supervisor_signal_remaining(root_pid: u32, signal: libc::c_int) -> bool {
    let group = unsafe { libc::kill(-(root_pid as libc::pid_t), signal) == 0 };
    let children = supervisor_signal_children(signal);
    group || children
}

#[cfg(target_os = "linux")]
fn supervisor_finish(protocol_fd: RawFd, tag: u8, wait_status: libc::c_int) -> ! {
    if protocol_fd >= 0 {
        let mut payload = [0_u8; EXECUTION_PROTOCOL_TERMINAL_LEN];
        payload[0] = tag;
        payload[1..].copy_from_slice(&(wait_status as i32).to_ne_bytes());
        let _ = write_all_fd(protocol_fd, &payload);
        unsafe {
            libc::close(protocol_fd);
        }
    }
    unsafe { libc::_exit(0) };
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn write_all_fd(fd: RawFd, bytes: &[u8]) -> bool {
    let mut offset = 0;
    while offset < bytes.len() {
        let wrote =
            unsafe { libc::write(fd, bytes[offset..].as_ptr().cast(), bytes.len() - offset) };
        if wrote < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return false;
        }
        if wrote == 0 {
            return false;
        }
        offset += wrote as usize;
    }
    true
}

#[cfg(target_os = "linux")]
fn read_exact_fd(fd: RawFd, bytes: &mut [u8]) -> io::Result<()> {
    let mut offset = 0;
    while offset < bytes.len() {
        let read = unsafe {
            libc::read(
                fd,
                bytes[offset..].as_mut_ptr().cast(),
                bytes.len() - offset,
            )
        };
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "execution owner protocol closed",
            ));
        }
        if read < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(error);
        }
        offset += read as usize;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn read_execution_protocol_outcome(fd: RawFd) -> io::Result<ExecutionOutcome> {
    use std::os::unix::process::ExitStatusExt;
    let mut payload = [0_u8; EXECUTION_PROTOCOL_TERMINAL_LEN];
    read_exact_fd(fd, &mut payload)?;
    let wait_status = i32::from_ne_bytes(payload[1..].try_into().expect("wait status"));
    let root_status = ExitStatus::from_raw(wait_status);
    let signals = ExecutionSignals {
        term_delivered: Some(payload[0] & PROTOCOL_TERM_DELIVERED != 0),
        kill_delivered: Some(payload[0] & PROTOCOL_KILL_DELIVERED != 0),
    };
    match payload[0] & !(PROTOCOL_TERM_DELIVERED | PROTOCOL_KILL_DELIVERED) {
        tag @ (EXECUTION_PROTOCOL_COMPLETE | EXECUTION_PROTOCOL_INCOMPLETE) => {
            Ok(ExecutionOutcome {
                root_status,
                cleanup: if tag == EXECUTION_PROTOCOL_COMPLETE {
                    ExecutionCleanup::Complete
                } else {
                    ExecutionCleanup::Incomplete
                },
                signals,
            })
        }
        tag => Err(io::Error::other(format!(
            "execution owner protocol tag {tag} is invalid"
        ))),
    }
}

#[cfg(unix)]
fn signal_process_group(root_pid: u32, signal: libc::c_int) -> io::Result<()> {
    unsafe {
        let pgid = -(root_pid as libc::pid_t);
        if libc::kill(pgid, signal) != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
            // Darwin reports EPERM, not ESRCH, for a group whose only members
            // are zombies — e.g. a gate shell that exited a moment before the
            // supervisor drains it and has not been reaped yet. Nothing in
            // such a group can receive a signal, so it is already gone.
            #[cfg(not(target_os = "linux"))]
            if error.raw_os_error() == Some(libc::EPERM)
                && !process_group_has_non_zombie_member(root_pid)?
            {
                return Ok(());
            }
            return Err(error);
        }
        Ok(())
    }
}

/// Whether process group `pgid` has a member that is not a zombie.
#[cfg(all(unix, not(target_os = "linux")))]
fn process_group_has_non_zombie_member(pgid: u32) -> io::Result<bool> {
    let output = Command::new("ps")
        .env("PATH", "/usr/bin:/bin")
        .args(["-axo", "pgid=,stat="])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("ps could not list process groups"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.next().and_then(|group| group.parse::<u32>().ok()) == Some(pgid)
            && fields.next().is_some_and(|stat| !stat.starts_with('Z'))
    }))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn descendant_pids(root_pid: u32) -> io::Result<Vec<u32>> {
    let parents: Vec<(u32, u32)> = identity_snapshot()?
        .iter()
        .map(|process| (process.pid, process.parent_pid))
        .collect();
    Ok(std::iter::once(root_pid)
        .chain(
            crate::process_table::descendants(root_pid, parents)
                .into_iter()
                .map(|(pid, _)| pid),
        )
        .collect())
}

/// Sample CPU progress of `root_pid`'s descendants (the root itself only when
/// `include_root`), keyed by `(pid, kernel start time)` so a reused PID is
/// never progress.
#[cfg(all(unix, not(target_os = "linux")))]
fn unix_descendant_activity(
    root_pid: u32,
    snapshot: &[ProcessRow],
    include_root: bool,
) -> DescendantActivity {
    use std::hash::{Hash, Hasher};

    let parents: Vec<(u32, u32)> = snapshot
        .iter()
        .map(|process| (process.pid, process.parent_pid))
        .collect();
    let mut activity = DescendantActivity::default();
    for pid in std::iter::once(root_pid)
        .chain(
            crate::process_table::descendants(root_pid, parents)
                .into_iter()
                .map(|(pid, _)| pid),
        )
        .skip(usize::from(!include_root))
    {
        let Some(process) = snapshot.iter().find(|process| process.pid == pid) else {
            continue;
        };
        let Some(cpu_time) = process.cpu_time else {
            continue;
        };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        process.started_at.hash(&mut hasher);
        activity
            .counters
            .insert((pid, hasher.finish()), [cpu_time, 0, 0]);
    }
    activity
}

/// Containment needs kernel start identity; rows libproc cannot identify are not owned.
#[cfg(all(unix, not(target_os = "linux")))]
fn identity_snapshot() -> io::Result<Vec<ProcessRow>> {
    #[cfg(target_os = "macos")]
    {
        crate::process_table::macos_identity_snapshot()
    }
    #[cfg(not(target_os = "macos"))]
    {
        // The wide snapshot never provides kernel identities on other Unix systems.
        Ok(Vec::new())
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn extend_owned_processes(
    owned: &mut Vec<ProcessRow>,
    root_pid: u32,
    snapshot: &[ProcessRow],
    adopted: AdoptedGuard,
) -> io::Result<()> {
    let _ = adopted;
    if owned.is_empty() {
        if let Some(root) = snapshot.iter().find(|process| process.pid == root_pid) {
            owned.push(root.clone());
        }
    }
    loop {
        let mut changed = false;
        for process in snapshot {
            if owned.iter().any(|known| known.pid == process.pid) {
                continue;
            }
            if owned_contains_matching_parent(owned, snapshot, process.parent_pid) {
                owned.push(process.clone());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn owned_identity_matches(known: &ProcessRow, current: &ProcessRow) -> bool {
    known.pid == current.pid && known.started_at == current.started_at
}

#[cfg(all(unix, not(target_os = "linux")))]
fn owned_contains_matching_parent(
    owned: &[ProcessRow],
    snapshot: &[ProcessRow],
    parent_pid: u32,
) -> bool {
    owned.iter().any(|known| {
        known.pid == parent_pid
            && snapshot
                .iter()
                .any(|current| owned_identity_matches(known, current))
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn terminate_owned_processes_and_reap(
    child: &mut Child,
    owned_processes: &Mutex<Vec<ProcessRow>>,
    adopted: AdoptedGuard,
) -> io::Result<ExitStatus> {
    let root_pid = child.id();
    let mut owned = owned_processes
        .lock()
        .map_err(|_| io::Error::other("owned process identity lock poisoned"))?;
    // A timed-out installer may have mutation work queued behind a TERM
    // handler or grace period. Once the caller has chosen to drain the tree,
    // stop every identity-checked member immediately rather than giving an
    // escaped process time to alter the target before escalation.
    signal_process_group(root_pid, libc::SIGKILL)?;
    let mut status = child.try_wait()?;
    if !wait_for_owned_process_exit(
        child,
        root_pid,
        &mut owned,
        PROCESS_TREE_KILL_GRACE,
        libc::SIGKILL,
        &mut status,
        adopted,
    )? {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("owned process tree {root_pid} remained alive after SIGKILL"),
        ));
    }
    status.map(Ok).unwrap_or_else(|| child.wait())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn terminate_owned_processes_after_root_exit(
    root_pid: u32,
    owned_processes: &Mutex<Vec<ProcessRow>>,
    adopted: AdoptedGuard,
) -> io::Result<()> {
    let mut owned = owned_processes
        .lock()
        .map_err(|_| io::Error::other("owned process identity lock poisoned"))?;
    if wait_for_owned_process_exit_without_child(
        root_pid,
        &mut owned,
        PROCESS_TREE_TERM_GRACE,
        libc::SIGTERM,
        adopted,
    )? {
        return Ok(());
    }
    if wait_for_owned_process_exit_without_child(
        root_pid,
        &mut owned,
        PROCESS_TREE_KILL_GRACE,
        libc::SIGKILL,
        adopted,
    )? {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("owned process tree {root_pid} remained alive after root exit"),
    ))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn wait_for_owned_process_exit(
    child: &mut Child,
    root_pid: u32,
    owned: &mut Vec<ProcessRow>,
    grace: Duration,
    signal: libc::c_int,
    status: &mut Option<ExitStatus>,
    adopted: AdoptedGuard,
) -> io::Result<bool> {
    let deadline = std::time::Instant::now() + grace;
    loop {
        if status.is_none() {
            *status = child.try_wait()?;
        }
        if status.is_some() {
            reap_exited_process_group_children(root_pid);
        }
        if drain_owned_processes(owned, root_pid, signal, adopted)? {
            return Ok(true);
        }
        if std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(PROCESS_TREE_POLL_INTERVAL);
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn wait_for_owned_process_exit_without_child(
    root_pid: u32,
    owned: &mut Vec<ProcessRow>,
    grace: Duration,
    signal: libc::c_int,
    adopted: AdoptedGuard,
) -> io::Result<bool> {
    let deadline = std::time::Instant::now() + grace;
    loop {
        reap_exited_process_group_children(root_pid);
        if drain_owned_processes(owned, root_pid, signal, adopted)? {
            return Ok(true);
        }
        if std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(PROCESS_TREE_POLL_INTERVAL);
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn drain_owned_processes(
    owned: &mut Vec<ProcessRow>,
    root_pid: u32,
    signal: libc::c_int,
    adopted: AdoptedGuard,
) -> io::Result<bool> {
    let snapshot = identity_snapshot()?;
    extend_owned_processes(owned, root_pid, &snapshot, adopted)?;
    if signal_and_reap_owned(owned, root_pid, signal, adopted)? {
        return Ok(false);
    }
    let discovered = owned.len();
    let refresh = identity_snapshot()?;
    extend_owned_processes(owned, root_pid, &refresh, adopted)?;
    Ok(owned.len() == discovered)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn signal_and_reap_owned(
    owned: &[ProcessRow],
    root_pid: u32,
    signal: libc::c_int,
    adopted: AdoptedGuard,
) -> io::Result<bool> {
    let mut remaining = false;
    let snapshot = identity_snapshot()?;
    for known in owned {
        let Some(current) = snapshot.iter().find(|process| process.pid == known.pid) else {
            continue;
        };
        if owned_identity_matches(known, current) && process_is_running(known.pid) {
            unsafe {
                let _ = libc::kill(known.pid as libc::pid_t, signal);
            }
            remaining = true;
        }
    }
    let _ = (root_pid, adopted);
    Ok(remaining)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn signal_pids(pids: &[u32], signal: libc::c_int) {
    for pid in pids {
        unsafe {
            let _ = libc::kill(*pid as libc::pid_t, signal);
        }
    }
}

/// The non-zombie members of process group `pgid`.
#[cfg(target_os = "linux")]
pub fn process_group_live_members(pgid: u32) -> io::Result<Vec<u32>> {
    let mut live = Vec::new();
    for entry in std::fs::read_dir("/proc")?.flatten() {
        let file_name = entry.file_name();
        let Some(pid) = file_name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            // A process that exits mid-scan is not a live member.
            continue;
        };
        // `comm` (field 2) is parenthesised and may itself contain spaces and
        // ')', so the fields after the final ')' are the only stable ones:
        // state, ppid, pgrp.
        let Some((_, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let state = fields.next();
        let group = fields.nth(1).and_then(|field| field.parse::<u32>().ok());
        if group == Some(pgid) && state != Some("Z") {
            live.push(pid);
        }
    }
    Ok(live)
}

/// The non-zombie members of process group `pgid`.
#[cfg(all(unix, not(target_os = "linux")))]
pub fn process_group_live_members(pgid: u32) -> io::Result<Vec<u32>> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,pgid=,stat="])
        .env("LC_ALL", "C")
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse::<u32>().ok()?;
            let group = fields.next()?.parse::<u32>().ok()?;
            (group == pgid && !fields.next()?.starts_with('Z')).then_some(pid)
        })
        .collect())
}

#[cfg(not(unix))]
pub fn process_group_live_members(_pgid: u32) -> io::Result<Vec<u32>> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// Reap any of our own already-exited children that belong to `root_pid`'s
/// process group.
///
/// `kill(-pgid, 0)` succeeds for a **zombie**. The controller death guard installed by `ControllerChildGuard`
/// is a `fork()` child of this process that deliberately joins the supervised
/// group (`setpgid(0, process_group)`), so terminating the group leaves the
/// guard as an unreaped zombie inside it. The group then looks alive forever and
/// termination reports "process group N remained alive after SIGKILL" instead of
/// a timeout.
///
/// `waitpid(-pgid, ...)` is scoped to children in that one process group, so
/// this cannot reap an unrelated child of the same process.
#[cfg(unix)]
fn reap_exited_process_group_children(root_pid: u32) {
    loop {
        let mut status = 0;
        let reaped = unsafe {
            libc::waitpid(
                -(root_pid as libc::pid_t),
                &mut status,
                libc::WNOHANG | libc::WUNTRACED,
            )
        };
        // 0 = children remain but none have exited; -1 = no such children left.
        if reaped <= 0 {
            return;
        }
    }
}

#[cfg(unix)]
fn wait_for_process_group_exit(
    child: &mut Child,
    root_pid: u32,
    grace: Duration,
    status: &mut Option<ExitStatus>,
) -> io::Result<bool> {
    let deadline = std::time::Instant::now() + grace;
    while process_group_is_running(root_pid).unwrap_or(false) {
        if status.is_none() {
            *status = child.try_wait()?;
        }
        // `waitpid(-pgid)` may reap the direct child behind `Child` if it
        // exits between `try_wait` and the group reap. Let `Child` establish
        // its cached status first; group reaping is then limited to guards and
        // other descendants owned by this controller.
        if status.is_some() {
            reap_exited_process_group_children(root_pid);
        }
        if !process_group_is_running(root_pid).unwrap_or(false) {
            break;
        }
        if std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(PROCESS_TREE_POLL_INTERVAL);
    }
    Ok(true)
}

#[cfg(unix)]
fn wait_for_process_group_exit_without_child(root_pid: u32, grace: Duration) -> bool {
    let deadline = std::time::Instant::now() + grace;
    while process_group_is_running(root_pid).unwrap_or(false) {
        reap_exited_process_group_children(root_pid);
        if !process_group_is_running(root_pid).unwrap_or(false) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        thread::sleep(PROCESS_TREE_POLL_INTERVAL);
    }
    true
}

#[cfg(all(test, unix, not(target_os = "linux")))]
mod death_watcher_reaping_tests {
    use super::*;

    fn assert_reaped(reaper: thread::JoinHandle<io::Result<libc::pid_t>>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !reaper.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "controller death watcher did not exit and reap"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let pid = reaper
            .join()
            .expect("watcher waiter must not panic")
            .expect("exact watcher wait must succeed");
        // Probe the OS, not just the waiter's return value. A watcher that is
        // merely exited still has a waitable status and a process-table entry.
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            -1,
            "watcher {pid} still exists"
        );
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn repeated_completed_commands_reap_watchers_without_stealing_sibling_status() {
        let mut sibling = Command::new("sh")
            .args(["-c", "exit 42"])
            .spawn()
            .expect("spawn unrelated sibling");
        let mut reapers = Vec::new();
        for _ in 0..16 {
            let mut command = Command::new("sh");
            command.args(["-c", "exit 7"]);
            let mut owner = ExecutionOwner::spawn(&mut command).expect("spawn owned command");
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let status = loop {
                if let Some(status) = owner.try_wait().expect("wait owned command") {
                    break status;
                }
                assert!(std::time::Instant::now() < deadline, "command did not exit");
                thread::sleep(Duration::from_millis(10));
            };
            assert_eq!(status.code(), Some(7));
            reapers.push(
                owner
                    .guard
                    .death_watcher
                    .take()
                    .expect("owned watcher waiter"),
            );
            drop(owner);
        }
        for reaper in reapers {
            assert_reaped(reaper);
        }
        assert_eq!(
            sibling.wait().expect("wait unrelated sibling").code(),
            Some(42)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn completed_execution_observes_descendants_without_ps() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;

        const PS_MARKER: &str = "HOMEBOY_SUPERVISION_PS_MARKER";
        if std::env::var_os(PS_MARKER).is_none() {
            // Only the isolated test harness sees the sentinel executable.
            let temp = tempfile::tempdir().expect("tempdir");
            let ps = temp.path().join("ps");
            let marker = temp.path().join("ps-ran");
            std::fs::write(&ps, format!("#!/bin/sh\n: > \"${PS_MARKER}\"\nexit 1\n"))
                .expect("write ps sentinel");
            std::fs::set_permissions(&ps, std::fs::Permissions::from_mode(0o755))
                .expect("make ps sentinel executable");
            let status = Command::new(std::env::current_exe().expect("test executable"))
                .args([
                    "--exact",
                    concat!(
                        module_path!(),
                        "::completed_execution_observes_descendants_without_ps"
                    )
                    .split_once("::")
                    .expect("crate-qualified test path")
                    .1,
                ])
                .env("PATH", temp.path())
                .env(PS_MARKER, &marker)
                .status()
                .expect("run isolated test");
            assert!(!marker.exists(), "supervision started ps");
            assert!(status.success(), "isolated supervision test failed");
            return;
        }

        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "/bin/sleep 30 & read -r line"])
            .stdin(Stdio::piped());
        let mut owner = ExecutionOwner::spawn(&mut command).expect("spawn supervised command");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let descendant = loop {
            assert!(owner.try_wait().expect("poll command").is_none());
            if let Some(&(pid, _)) = owner.descendant_activity().counters.keys().next() {
                break pid;
            }
            assert!(std::time::Instant::now() < deadline, "descendant not found");
            thread::sleep(Duration::from_millis(10));
        };
        owner
            .take_stdin()
            .expect("root stdin")
            .write_all(b"exit\n")
            .expect("release root to exit normally");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = owner.try_wait().expect("poll command through cleanup") {
                break status;
            }
            assert!(std::time::Instant::now() < deadline, "root did not exit");
            thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success());
        assert!(!process_is_running(descendant), "descendant not drained");
        // While the owner still holds the pipe open, the watcher must exit
        // without entering its controller-death shell (which uses /bin/ps).
        let watcher = owner.guard.death_watcher.take().expect("watcher waiter");
        assert_reaped(watcher);
    }

    #[test]
    fn failed_spawn_reaps_prepared_watcher_without_blocking_drop() {
        let mut command = Command::new("/homeboy-missing-child-12728");
        let mut guard = ControllerChildGuard::prepare(&mut command).expect("prepare watcher");
        let reaper = guard.death_watcher.take().expect("owned watcher waiter");
        assert_eq!(command.spawn().unwrap_err().kind(), io::ErrorKind::NotFound);
        let started = std::time::Instant::now();
        drop(guard);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_reaped(reaper);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod process_group_liveness_tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// A process group whose only remaining member is a zombie is not alive.
    ///
    /// `kill(-pgid, 0)` succeeds for a zombie, so the group reads as running
    /// long after it can do anything. Where the zombie is not our own child we
    /// cannot reap it away, so the wait loops have to recognise the state
    /// rather than wait it out.
    #[test]
    fn a_process_group_of_only_zombies_is_not_live() {
        let mut command = Command::new("sh");
        command.args(["-c", "exit 0"]);
        command.stdout(Stdio::null()).stderr(Stdio::null());
        isolate_process_tree(&mut command);
        let child = command.spawn().expect("spawn child");
        let pid = child.id();
        // Deliberately leak the handle: dropping `Child` without waiting is what
        // leaves the exited process as an unreaped zombie.
        std::mem::forget(child);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let live = process_group_live_members(pid).expect("read process state");
            if live.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "child never exited; group still reports live members {live:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }

        assert!(
            unsafe { libc::kill(-(pid as libc::pid_t), 0) == 0 },
            "precondition: kill(-pgid, 0) still succeeds for the zombie, which is \
             exactly why the naive probe is wrong"
        );
        assert!(
            !process_group_is_running(pid).expect("probe process group"),
            "a group holding only a zombie must not be reported as alive"
        );

        reap_exited_process_group_children(pid);
        assert!(
            !process_group_is_running(pid).expect("probe process group"),
            "a group with no members left must not be reported as alive"
        );
    }

    /// The zombie allowance must not blind the probe to a group that is running.
    #[test]
    fn a_process_group_with_a_running_member_is_live() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 5"]);
        command.stdout(Stdio::null()).stderr(Stdio::null());
        isolate_process_tree(&mut command);
        let mut child = command.spawn().expect("spawn child");
        let pid = child.id();

        assert!(
            process_group_is_running(pid).expect("probe process group"),
            "a group running `sleep 5` must be reported as alive"
        );

        let _ = terminate_process_tree_and_reap(&mut child);
    }

    #[test]
    fn parse_linux_proc_stat_handles_command_names_with_spaces() {
        let stat = "123 (name with spaces) Z 1 456 456 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0 4242 extra";
        let parsed = parse_linux_proc_stat(stat).expect("parse");
        assert_eq!(parsed.state, 'Z');
        assert_eq!(parsed.parent_pid, 1);
        assert_eq!(parsed.starttime_ticks, 4242);
    }

    #[test]
    fn descendant_activity_requires_advancing_counters_for_the_same_identity() {
        let previous = DescendantActivity {
            counters: [((123, 42), [10, 20, 30])].into(),
        };
        for counters in [
            [((123, 42), [10, 20, 30])].into(),
            [((123, 43), [100, 200, 300])].into(),
            [((456, 42), [100, 200, 300])].into(),
            std::collections::BTreeMap::new(),
        ] {
            assert!(!DescendantActivity { counters }.advanced_since(&previous));
        }
        for advanced in [[11, 20, 30], [10, 21, 30], [10, 20, 31]] {
            assert!(DescendantActivity {
                counters: [((123, 42), advanced)].into(),
            }
            .advanced_since(&previous));
        }
    }
}

#[cfg(all(test, unix))]
mod supervisor_zombie_guard_tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    /// A supervised command that must be terminated has to report a *timeout*,
    /// not an internal supervision failure.
    ///
    /// The controller death guard is a `fork()` child that joins the supervised
    /// process group. Killing the group left it as an unreaped zombie there, and
    /// because `kill(-pgid, 0)` succeeds for zombies the group looked alive
    /// forever — so termination returned
    /// `process group N remained alive after SIGKILL` and the caller saw
    /// `timed_out: false` with no exit code (#10356).
    #[test]
    fn timing_out_a_guarded_child_reports_a_timeout_not_a_supervision_error() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 5"]);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());

        let mut guard = ControllerChildGuard::prepare(&mut command).expect("prepare guard");
        let mut child = command.spawn().expect("spawn child");
        guard.attach(&child).expect("attach guard");

        let started = Instant::now();
        let supervised = wait_with_bounded_output_supervised_guarded(
            &mut child,
            &mut guard,
            4096,
            Duration::from_millis(50),
            Duration::from_millis(50),
            || false,
            |_, _| Ok(()),
        )
        .expect("supervision must succeed and report a timeout");

        assert_eq!(
            supervised.termination,
            SupervisedCommandTermination::TimedOut
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "termination must not wait out the child"
        );
    }

    /// The reaper is scoped to one process group, so a sibling child of this
    /// process in a different group must survive untouched.
    #[test]
    fn reaping_is_scoped_to_the_target_process_group() {
        let mut sibling = Command::new("sh")
            .args(["-c", "sleep 3"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn sibling");

        let mut command = Command::new("sh");
        command.args(["-c", "sleep 5"]);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let guard = ControllerChildGuard::prepare(&mut command).expect("prepare guard");
        let mut child = command.spawn().expect("spawn child");
        guard.attach(&child).expect("attach guard");

        wait_with_bounded_output_supervised(
            &mut child,
            4096,
            Duration::from_millis(50),
            Duration::from_millis(50),
            || false,
            |_, _| Ok(()),
        )
        .expect("supervision succeeds");

        assert!(
            sibling.try_wait().expect("sibling status").is_none(),
            "a child outside the supervised process group must not be reaped"
        );
        let _ = sibling.kill();
        let _ = sibling.wait();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod adopted_child_reaping_tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    #[test]
    #[ignore = "subprocess fixture for a rapidly reparented guarded descendant"]
    fn guarded_fast_double_fork_fixture() {
        let target = std::env::var("HOMEBOY_ADOPTED_DAEMON_TARGET").expect("target");
        let pid_file = std::env::var("HOMEBOY_ADOPTED_DAEMON_PID_FILE").expect("pid file");
        let script = CString::new(format!(
            "printf '%s' $$ > {}; sleep 0.25; printf stale > {}; sleep 30",
            crate::shell::quote_path(&pid_file),
            crate::shell::quote_path(&target),
        ))
        .expect("fixture script");
        let shell = c"/bin/sh";
        let shell_name = c"sh";
        let command_flag = c"-c";

        let intermediate = unsafe { libc::fork() };
        assert_ne!(intermediate, -1, "fork intermediate");
        if intermediate == 0 {
            let daemon = unsafe { libc::fork() };
            if daemon < 0 {
                unsafe { libc::_exit(2) };
            }
            if daemon > 0 {
                unsafe { libc::_exit(0) };
            }
            if unsafe { libc::setsid() } == -1 {
                unsafe { libc::_exit(3) };
            }
            let max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
            for fd in 0..if max > 0 { max as i32 } else { 1024 } {
                unsafe {
                    libc::close(fd);
                }
            }
            unsafe {
                libc::execl(
                    shell.as_ptr(),
                    shell_name.as_ptr(),
                    command_flag.as_ptr(),
                    script.as_ptr(),
                    std::ptr::null::<libc::c_char>(),
                );
                libc::_exit(4);
            }
        }
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(intermediate, &mut status, 0) },
            intermediate,
            "reap intermediate"
        );
        // Keep the root alive until the test records the daemon's identity.
        // Otherwise cleanup can reap the daemon between the PID and /proc reads.
        assert_eq!(std::io::stdin().read(&mut [0]).expect("test handshake"), 0);
    }

    #[test]
    #[ignore = "subprocess fixture for an immediately-exiting reparented descendant"]
    fn guarded_instant_double_fork_fixture() {
        let intermediate = unsafe { libc::fork() };
        assert_ne!(intermediate, -1, "fork intermediate");
        if intermediate == 0 {
            let daemon = unsafe { libc::fork() };
            if daemon < 0 {
                unsafe { libc::_exit(2) };
            }
            if daemon > 0 {
                unsafe { libc::_exit(0) };
            }
            if unsafe { libc::setsid() } == -1 {
                unsafe { libc::_exit(3) };
            }
            unsafe { libc::_exit(0) };
        }
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(intermediate, &mut status, 0) },
            intermediate,
            "reap intermediate"
        );
    }

    fn wait_for_recorded_pid(path: &Path, deadline: Instant) -> u32 {
        loop {
            if let Ok(contents) = std::fs::read_to_string(path) {
                if let Ok(pid) = contents.trim().parse::<u32>() {
                    return pid;
                }
            }
            assert!(
                Instant::now() < deadline,
                "double-fork fixture did not publish its PID"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    struct RecordedLinuxProcess {
        pid: u32,
        starttime_ticks: u64,
    }

    impl Drop for RecordedLinuxProcess {
        fn drop(&mut self) {
            let Some(stat) = linux_process_stat(self.pid) else {
                return;
            };
            if stat.starttime_ticks != self.starttime_ticks {
                return;
            }
            if process_is_running(self.pid) {
                unsafe {
                    libc::kill(self.pid as libc::pid_t, libc::SIGKILL);
                }
            }
            let Some(stat) = linux_process_stat(self.pid) else {
                return;
            };
            if stat.starttime_ticks == self.starttime_ticks
                && stat.state == 'Z'
                && stat.parent_pid == std::process::id()
            {
                let mut status = 0;
                unsafe {
                    libc::waitpid(self.pid as libc::pid_t, &mut status, libc::WNOHANG);
                }
            }
        }
    }

    struct KillChildOnDrop(Option<std::process::Child>);

    impl Drop for KillChildOnDrop {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[test]
    fn guarded_completion_reaps_double_fork_setsid_closed_fd_without_touching_sibling() {
        let mut sibling = Command::new("sh");
        sibling
            .args(["-c", "exec sleep 30"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let sibling = sibling.spawn().expect("spawn unrelated child");
        let sibling_pid = sibling.id();
        let sibling_ticks = linux_process_stat(sibling_pid)
            .expect("sibling start identity")
            .starttime_ticks;
        let mut sibling = KillChildOnDrop(Some(sibling));

        let workspace = tempfile::tempdir().expect("workspace");
        let target = workspace.path().join("target");
        let pid_file = workspace.path().join("daemon.pid");
        std::fs::write(&target, b"original").expect("write target");
        let test_binary = std::env::current_exe().expect("test executable");
        let mut command = Command::new(&test_binary);
        command
            .args([
                "--ignored",
                "--exact",
                "command::adopted_child_reaping_tests::guarded_fast_double_fork_fixture",
                "--nocapture",
            ])
            .env("HOMEBOY_ADOPTED_DAEMON_TARGET", &target)
            .env("HOMEBOY_ADOPTED_DAEMON_PID_FILE", &pid_file)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut guard = ControllerChildGuard::prepare(&mut command).expect("prepare guard");
        let mut child = command.spawn().expect("spawn double-fork root");
        guard.attach(&child).expect("attach guard");
        let daemon_pid = wait_for_recorded_pid(&pid_file, Instant::now() + Duration::from_secs(2));
        let daemon_ticks = linux_process_stat(daemon_pid)
            .expect("daemon start identity")
            .starttime_ticks;
        let _daemon = RecordedLinuxProcess {
            pid: daemon_pid,
            starttime_ticks: daemon_ticks,
        };
        drop(child.stdin.take().expect("fixture stdin"));

        let supervised = wait_with_bounded_output_supervised_guarded(
            &mut child,
            &mut guard,
            4096,
            Duration::from_secs(2),
            Duration::from_millis(50),
            || false,
            |_, _| Ok(()),
        )
        .expect("root completion contains reparented descendant");
        assert_eq!(
            supervised.termination,
            SupervisedCommandTermination::Completed
        );
        thread::sleep(Duration::from_millis(350));
        assert_eq!(
            std::fs::read(&target).expect("read target"),
            b"original",
            "descriptor-closing daemon mutated after root completion"
        );
        let daemon_still_same =
            linux_process_stat(daemon_pid).is_some_and(|stat| stat.starttime_ticks == daemon_ticks);
        assert!(
            !daemon_still_same || !process_is_running(daemon_pid),
            "adopted double-fork descendant remained runnable"
        );

        let sibling_child = sibling.0.as_mut().expect("sibling child");
        let sibling_stat = linux_process_stat(sibling_pid);
        assert!(
            sibling_child.try_wait().expect("sibling status").is_none(),
            "an unrelated child must not be reaped"
        );
        assert_eq!(
            sibling_stat.map(|stat| stat.starttime_ticks),
            Some(sibling_ticks),
            "unrelated child identity must remain the recorded process"
        );
    }

    fn our_zombie_pids() -> Vec<u32> {
        let self_pid = std::process::id();
        let mut zombies = Vec::new();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return zombies;
        };
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Some(stat) = linux_process_stat(pid) else {
                continue;
            };
            if stat.state == 'Z' && stat.parent_pid == self_pid {
                zombies.push(pid);
            }
        }
        zombies
    }

    fn run_instant_double_fork() -> SupervisedCommandOutput {
        let test_binary = std::env::current_exe().expect("test executable");
        let mut command = Command::new(&test_binary);
        command
            .args([
                "--ignored",
                "--exact",
                "command::adopted_child_reaping_tests::guarded_instant_double_fork_fixture",
                "--nocapture",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut guard = ControllerChildGuard::prepare(&mut command).expect("prepare guard");
        let mut child = command.spawn().expect("spawn instant double-fork root");
        guard.attach(&child).expect("attach guard");
        wait_with_bounded_output_supervised_guarded(
            &mut child,
            &mut guard,
            4096,
            Duration::from_secs(2),
            Duration::from_millis(50),
            || false,
            |_, _| Ok(()),
        )
        .expect("instant double-fork root completes")
    }

    // These assertions inspect every zombie parented to the test process.
    // Run in a dedicated harness so concurrent spawn/wait tests cannot change
    // that process-wide snapshot between the before and after reads.
    fn run_zombie_assertion_in_isolated_harness(name: &str) -> bool {
        const MARKER: &str = "HOMEBOY_ZOMBIE_ASSERTION_CHILD";
        if std::env::var(MARKER).ok().as_deref() == Some(name) {
            return false;
        }
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", name, "--nocapture"])
            .env(MARKER, name)
            .output()
            .expect("isolated zombie assertion");
        assert!(output.status.success(), "{output:?}");
        true
    }

    #[test]
    fn guarded_completion_reaps_instant_double_fork_without_touching_sibling() {
        if run_zombie_assertion_in_isolated_harness(concat!(
            "command::adopted_child_reaping_tests::",
            "guarded_completion_reaps_instant_double_fork_without_touching_sibling"
        )) {
            return;
        }
        let mut sibling = Command::new("sh");
        sibling
            .args(["-c", "exec sleep 30"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let sibling = sibling.spawn().expect("spawn unrelated child");
        let sibling_pid = sibling.id();
        let sibling_ticks = linux_process_stat(sibling_pid)
            .expect("sibling start identity")
            .starttime_ticks;
        let mut sibling = KillChildOnDrop(Some(sibling));
        let zombies_before = our_zombie_pids();

        let supervised = run_instant_double_fork();
        assert_eq!(
            supervised.termination,
            SupervisedCommandTermination::Completed
        );
        assert_eq!(
            our_zombie_pids(),
            zombies_before,
            "never-observed adopted descendant became a controller zombie"
        );

        let sibling_child = sibling.0.as_mut().expect("sibling child");
        assert!(
            sibling_child.try_wait().expect("sibling status").is_none(),
            "an unrelated child must not be reaped"
        );
        assert_eq!(
            linux_process_stat(sibling_pid).map(|stat| stat.starttime_ticks),
            Some(sibling_ticks),
            "unrelated child identity must remain the recorded process"
        );
    }

    #[test]
    fn repeated_instant_double_forks_leave_no_adopted_zombies() {
        if run_zombie_assertion_in_isolated_harness(concat!(
            "command::adopted_child_reaping_tests::",
            "repeated_instant_double_forks_leave_no_adopted_zombies"
        )) {
            return;
        }
        let mut sibling = Command::new("sh");
        sibling
            .args(["-c", "exec sleep 30"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let mut sibling = KillChildOnDrop(Some(sibling.spawn().expect("spawn unrelated child")));
        let sibling_pid = sibling.0.as_ref().expect("sibling").id();
        let zombies_before = our_zombie_pids();

        for _ in 0..8 {
            let supervised = run_instant_double_fork();
            assert_eq!(
                supervised.termination,
                SupervisedCommandTermination::Completed
            );
        }

        assert_eq!(
            our_zombie_pids(),
            zombies_before,
            "repeated executions left adopted zombies on the controller"
        );
        assert!(
            sibling
                .0
                .as_mut()
                .expect("sibling")
                .try_wait()
                .expect("sibling status")
                .is_none(),
            "unrelated Child status must remain available across repeated executions"
        );
        assert_eq!(
            linux_process_stat(sibling_pid).map(|stat| stat.parent_pid),
            Some(std::process::id())
        );
    }
}

/// Terminate an isolated child process tree and reap its direct child process.
/// On platforms without process groups, `Child::kill` still provides portable
/// termination and reaping of the spawned process.
pub fn terminate_process_tree_and_reap(child: &mut Child) -> io::Result<ExitStatus> {
    terminate_process_tree_and_reap_until(
        child,
        std::time::Instant::now() + PROCESS_TREE_CLEANUP_DEADLINE,
    )
}

/// Terminate and reap an isolated process tree without extending `deadline`.
pub fn terminate_process_tree_and_reap_until(
    child: &mut Child,
    deadline: std::time::Instant,
) -> io::Result<ExitStatus> {
    #[cfg(unix)]
    {
        let root_pid = child.id();
        // Shells can put background jobs in a distinct process group. Snapshot
        // descendants before terminating the root so those jobs cannot retain
        // output pipes and strand capture-reader joins.
        #[cfg(not(target_os = "linux"))]
        let descendants = descendant_pids(root_pid)?;
        signal_process_group(root_pid, libc::SIGTERM)?;
        #[cfg(not(target_os = "linux"))]
        signal_pids(&descendants, libc::SIGTERM);
        let mut status = child.try_wait()?;
        let term_grace = PROCESS_TREE_TERM_GRACE
            .min(deadline.saturating_duration_since(std::time::Instant::now()));
        if !wait_for_process_group_exit(child, root_pid, term_grace, &mut status)? {
            signal_process_group(root_pid, libc::SIGKILL)?;
            #[cfg(not(target_os = "linux"))]
            signal_pids(&descendants, libc::SIGKILL);
            let kill_grace = PROCESS_TREE_KILL_GRACE
                .min(deadline.saturating_duration_since(std::time::Instant::now()));
            if !wait_for_process_group_exit(child, root_pid, kill_grace, &mut status)? {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("process group {root_pid} remained alive after SIGKILL"),
                ));
            }
        }
        status
            .map(Ok)
            .unwrap_or_else(|| reap_child_until(child, deadline))
    }

    #[cfg(not(unix))]
    {
        if let Err(error) = child.kill() {
            if error.kind() != io::ErrorKind::InvalidInput {
                return Err(error);
            }
        }
        reap_child_until(child, deadline)
    }
}

fn reap_child_until(child: &mut Child, deadline: std::time::Instant) -> io::Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "child {} was not reaped before cleanup deadline",
                    child.id()
                ),
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[derive(Debug)]
struct BoundedStreamCapture {
    bytes: Vec<u8>,
    metadata: CaptureMetadata,
}

fn join_capture(
    handle: Option<thread::JoinHandle<io::Result<BoundedStreamCapture>>>,
) -> io::Result<BoundedStreamCapture> {
    match handle {
        Some(handle) => handle
            .join()
            .map_err(|_| io::Error::other("capture thread panicked"))?,
        None => Ok(BoundedStreamCapture {
            bytes: Vec::new(),
            metadata: CaptureMetadata::default(),
        }),
    }
}

fn join_capture_bounded(
    handle: Option<thread::JoinHandle<io::Result<BoundedStreamCapture>>>,
    deadline: std::time::Instant,
) -> io::Result<BoundedStreamCapture> {
    let Some(handle) = handle else {
        return Ok(BoundedStreamCapture {
            bytes: Vec::new(),
            metadata: CaptureMetadata::default(),
        });
    };
    while !handle.is_finished() {
        if std::time::Instant::now() >= deadline {
            #[cfg(windows)]
            unsafe {
                use std::os::windows::io::AsRawHandle;
                windows_sys::Win32::System::IO::CancelSynchronousIo(handle.as_raw_handle().cast());
            }
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "capture reader did not close before cleanup deadline",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
    handle
        .join()
        .map_err(|_| io::Error::other("capture thread panicked"))?
}

fn capture_command_tail(
    stream: impl Read,
    byte_limit: usize,
    mut observe: impl FnMut(&[u8]),
) -> io::Result<BoundedStreamCapture> {
    let mut hasher = Sha256::default();
    let capture = read_bounded_observing(stream, byte_limit, CaptureMode::Tail, |chunk| {
        hasher.update(chunk);
        observe(chunk);
    })?;
    Ok(command_stream_capture(
        capture.bytes,
        capture.seen_bytes as u64,
        byte_limit,
        hasher,
    ))
}

fn command_stream_capture(
    bytes: Vec<u8>,
    bytes_seen: u64,
    byte_limit: usize,
    hasher: Sha256,
) -> BoundedStreamCapture {
    let bytes_retained = bytes.len();
    BoundedStreamCapture {
        bytes,
        metadata: CaptureMetadata {
            bytes_seen,
            bytes_retained,
            byte_limit,
            bytes_truncated: bytes_seen.saturating_sub(bytes_retained as u64),
            truncated: bytes_seen > bytes_retained as u64,
            sha256: format!("sha256:{:x}", hasher.finalize()),
        },
    }
}

/// The bounded tail of an output file, with the same capture metadata a piped
/// stream records. A missing file is empty output.
pub fn capture_file_tail(
    path: &std::path::Path,
    byte_limit: usize,
) -> io::Result<(Vec<u8>, CaptureMetadata)> {
    let capture = match std::fs::File::open(path) {
        Ok(file) => capture_command_tail(file, byte_limit, |_| {})?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            TailCapture::new(byte_limit).finish()
        }
        Err(error) => return Err(error),
    };
    Ok((capture.bytes, capture.metadata))
}

fn capture_tail_with_stdout_observer(
    stream: impl Read,
    byte_limit: usize,
    observer: Option<StdoutLineObserver>,
) -> io::Result<BoundedStreamCapture> {
    let mut pending = Vec::new();
    let mut discard_until_newline = false;
    capture_command_tail(stream, byte_limit, |chunk| {
        if let Some(observer) = observer.as_ref() {
            for byte in chunk {
                if discard_until_newline {
                    if *byte == b'\n' {
                        discard_until_newline = false;
                    }
                    continue;
                }
                if *byte == b'\n' {
                    let line = String::from_utf8_lossy(&pending);
                    observer(line.trim_end_matches('\r'));
                    pending.clear();
                } else if pending.len() < MAX_OBSERVED_LINE_BYTES {
                    pending.push(*byte);
                } else {
                    pending.clear();
                    discard_until_newline = true;
                }
            }
        }
    })
}

struct TailCapture {
    bytes: Vec<u8>,
    bytes_seen: u64,
    byte_limit: usize,
    hasher: Sha256,
}

impl Default for TailCapture {
    fn default() -> Self {
        Self::new(0)
    }
}

impl TailCapture {
    fn new(byte_limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            bytes_seen: 0,
            byte_limit,
            hasher: crate::content_hash::Sha256::default(),
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.hasher.update(chunk);
        self.bytes_seen = self
            .bytes_seen
            .saturating_add(chunk.len().try_into().unwrap_or(u64::MAX));
        append_tail(&mut self.bytes, chunk, self.byte_limit);
    }

    fn finish(self) -> BoundedStreamCapture {
        command_stream_capture(self.bytes, self.bytes_seen, self.byte_limit, self.hasher)
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CapturedOutput {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stderr: String,
}

impl CapturedOutput {
    pub fn new(stdout: String, stderr: String) -> Self {
        Self { stdout, stderr }
    }

    pub fn is_empty(&self) -> bool {
        self.stdout.is_empty() && self.stderr.is_empty()
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn process_liveness() {
        let mut child = Command::new("/usr/bin/true").spawn().expect("spawn child");
        let pid = child.id();
        let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
        // Wait for exit without consuming the status; no race with the probe.
        let observed = loop {
            let result =
                unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT) };
            if result == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break result;
            }
        };
        let zombie_running = process_is_running(pid);
        assert!(child.wait().expect("reap child").success());
        assert_eq!(observed, 0, "waitid must observe an unreaped child");

        for (case, actual, expected) in [
            ("self", process_is_running(std::process::id()), true),
            ("reaped child", process_is_running(pid), false),
            ("zombie child", zombie_running, false),
            // An unprivileged caller normally gets EPERM for PID 1.
            ("init", process_is_running(1), true),
            ("PID zero", process_is_running(0), false),
        ] {
            assert_eq!(actual, expected, "{case}");
        }
    }

    /// Darwin answers EPERM when a process group holds only zombies. A
    /// supervisor that drains a gate whose shell just exited (unreaped) must
    /// treat that group as gone, not fail the gate with "Operation not
    /// permitted".
    #[cfg(all(unix, not(target_os = "linux")))]
    #[test]
    fn signalling_a_zombie_only_process_group_is_not_an_error() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        isolate_process_tree(&mut command);
        let mut child = command.spawn().expect("spawn group leader");
        let pid = child.id();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while process_group_has_non_zombie_member(pid).expect("list groups") {
            assert!(std::time::Instant::now() < deadline, "leader never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
        signal_process_group(pid, libc::SIGTERM).expect("zombie-only group is gone");
        signal_process_group(pid, libc::SIGKILL).expect("zombie-only group is gone");
        assert!(child.wait().expect("reap leader").success());
    }

    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn supervisor_stat_parser_reads_field_22_after_a_hostile_comm() {
        let stat = b"4242 (a) b) c) S 1 4242 4242 0 -1 4194560 100 0 0 0 7 3 0 0 20 0 1 0 987654 1000 10 18446744073709551615\n";
        assert_eq!(parse_stat_starttime(stat), Some(987654));
        assert_eq!(parse_stat_starttime(b"4242 (sh) S 1 2"), None);
        assert_eq!(parse_stat_starttime(b"no close paren"), None);
    }

    /// The supervisor reaps the root as soon as it exits, so a controller that
    /// read `/proc` after `spawn` lost the identity of short-lived commands.
    #[cfg(target_os = "linux")]
    #[test]
    fn supervised_identity_keeps_the_start_time_of_a_root_that_already_exited() {
        for _ in 0..50 {
            let mut command = Command::new("sh");
            command.args(["-c", "exit 7"]);
            command
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            let mut owner = ExecutionOwner::spawn(&mut command).expect("spawn supervised root");
            let identity = owner.identity();
            assert!(
                identity.starttime_ticks().is_some_and(|ticks| ticks > 0),
                "root start time is captured before the supervisor reaps it: {identity:?}"
            );
            assert_eq!(identity.root_pgid, Some(identity.root_pid));
            let _ = owner.drain_and_reap();
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn live_child_snapshot_has_parent_and_monotonic_cpu_time() {
        let mut child = Command::new("/bin/sleep")
            .arg("10")
            .spawn()
            .expect("spawn live child");
        let sample = || {
            identity_snapshot()
                .expect("snapshot")
                .into_iter()
                .find(|process| process.pid == child.id())
                .expect("live child entry")
        };
        let before = sample();
        thread::sleep(Duration::from_millis(100));
        let after = sample();
        child.kill().expect("stop child");
        child.wait().expect("reap child");
        assert_eq!(before.parent_pid, std::process::id());
        assert_eq!(after.parent_pid, std::process::id());
        assert!(owned_identity_matches(&before, &after));
        assert!(after.cpu_time.expect("CPU time") >= before.cpu_time.expect("CPU time"));
        let mut reused = after;
        reused.started_at.1 += 1;
        assert!(!owned_identity_matches(&before, &reused));
    }

    /// A command that backgrounds work in a subshell orphans it to the
    /// execution supervisor; that adopted work is still owned activity, so a
    /// root that only sleeps while it runs is not silent.
    #[cfg(target_os = "linux")]
    #[test]
    fn descendant_activity_counts_work_the_command_orphaned() {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "(while :; do :; done &); sleep 10"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut owner = ExecutionOwner::spawn(&mut command).expect("spawn supervised root");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let before = loop {
            let activity = owner.descendant_activity();
            if activity.counters.len() >= 2 {
                break activity;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "orphaned busy loop never appeared: {:?}",
                activity.counters
            );
            thread::sleep(Duration::from_millis(25));
        };
        thread::sleep(Duration::from_millis(300));
        let after = owner.descendant_activity();
        let _ = owner.drain_and_reap();
        assert!(
            after.advanced_since(&before),
            "orphaned CPU-busy work must advance: {:?} -> {:?}",
            before.counters,
            after.counters
        );
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    #[test]
    fn descendant_activity_advances_for_cpu_busy_descendants_only() {
        fn sample_after_descendant_appears(owner: &ExecutionOwner) -> DescendantActivity {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let activity = owner.descendant_activity();
                if !activity.counters.is_empty() {
                    return activity;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "descendant never appeared in the process snapshot"
                );
                thread::sleep(Duration::from_millis(25));
            }
        }
        fn spawn(script: &str) -> ExecutionOwner {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", script])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            ExecutionOwner::spawn(&mut command).expect("spawn supervised root")
        }

        // The root sleeps; its quiet descendant burns CPU, bounded by the root.
        let mut busy = spawn("while :; do :; done & busy=$!; sleep 10; kill $busy");
        let before = sample_after_descendant_appears(&busy);
        thread::sleep(Duration::from_millis(300));
        let after = busy.descendant_activity();
        let _ = busy.drain_and_reap();
        assert!(
            after.advanced_since(&before),
            "CPU-busy descendant must advance: {:?} -> {:?}",
            before.counters,
            after.counters
        );

        let mut idle = spawn("sleep 10 & wait");
        // Let the forked shell finish exec'ing `sleep` so startup CPU (which
        // can be slow on a loaded machine) is not mistaken for progress.
        let settle_deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut before = sample_after_descendant_appears(&idle);
        loop {
            thread::sleep(Duration::from_millis(150));
            let next = idle.descendant_activity();
            let settled = !next.advanced_since(&before);
            before = next;
            if settled || std::time::Instant::now() >= settle_deadline {
                break;
            }
        }
        thread::sleep(Duration::from_millis(300));
        let after = idle.descendant_activity();
        let _ = idle.drain_and_reap();
        assert!(
            !after.advanced_since(&before),
            "idle sleep descendant must not advance: {:?} -> {:?}",
            before.counters,
            after.counters
        );
    }

    #[test]
    fn tail_capture_retains_last_bytes_and_reports_truncation() {
        for (limit, chunks, retained, truncated) in [
            (5, &[&b"hello"[..], b" world"][..], &b"world"[..], true),
            (10, &[&b"ok"[..]][..], &b"ok"[..], false),
        ] {
            let mut capture = TailCapture::new(limit);
            let mut seen = 0;
            for chunk in chunks {
                capture.push(chunk);
                seen += chunk.len() as u64;
            }
            let captured = capture.finish();
            assert_eq!(captured.bytes, retained);
            assert_eq!(captured.metadata.bytes_seen, seen);
            assert_eq!(captured.metadata.bytes_retained, retained.len());
            assert_eq!(captured.metadata.byte_limit, limit);
            assert_eq!(captured.metadata.truncated, truncated);
        }
    }

    #[test]
    fn live_passthrough_keeps_the_same_bounded_capture() {
        let chunks = Arc::new(Mutex::new(Vec::<(bool, Vec<u8>)>::new()));
        let passthrough: StreamChunkObserver = {
            let chunks = Arc::clone(&chunks);
            Arc::new(move |chunk, stderr| {
                chunks
                    .lock()
                    .expect("tee sink lock")
                    .push((stderr, chunk.to_vec()));
            })
        };
        let plain = capture_tail_with_live_snapshot(
            io::Cursor::new(b"first-second".to_vec()),
            6,
            true,
            Arc::new(Mutex::new(LiveOutputTail::new(6))),
            None,
        )
        .expect("capture without passthrough");
        let tee = capture_tail_with_live_snapshot(
            io::Cursor::new(b"first-second".to_vec()),
            6,
            true,
            Arc::new(Mutex::new(LiveOutputTail::new(6))),
            Some(passthrough),
        )
        .expect("capture with passthrough");

        assert_eq!(tee.bytes, plain.bytes);
        assert_eq!(tee.metadata.bytes_seen, plain.metadata.bytes_seen);
        assert_eq!(tee.metadata.bytes_retained, plain.metadata.bytes_retained);
        assert_eq!(tee.metadata.byte_limit, plain.metadata.byte_limit);
        assert_eq!(tee.metadata.truncated, plain.metadata.truncated);
        assert_eq!(tee.metadata.sha256, plain.metadata.sha256);
        assert_eq!(tee.bytes, b"second");
        assert_eq!(
            chunks.lock().expect("tee sink lock").as_slice(),
            &[(false, b"first-second".to_vec())]
        );
    }

    #[test]
    fn supervised_wait_heartbeats_and_times_out_an_isolated_child() {
        let mut command = Command::new("sh");
        command.args(["-lc", "printf gate-output; sleep 30"]);
        command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        isolate_process_tree(&mut command);
        let mut child = command.spawn().expect("spawn controlled gate");
        let heartbeats = AtomicUsize::new(0);
        let result = wait_with_bounded_output_supervised(
            &mut child,
            64,
            Duration::from_millis(150),
            Duration::from_millis(25),
            || false,
            |_, _| {
                heartbeats.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .expect("supervise controlled gate");
        assert_eq!(result.termination, SupervisedCommandTermination::TimedOut);
        assert!(heartbeats.load(Ordering::SeqCst) > 0);
        assert_eq!(result.output.capture.stdout.byte_limit, 64);
    }

    #[cfg(unix)]
    #[test]
    fn heartbeat_failure_terminates_and_reaps_the_supervised_child() {
        let mut command = Command::new("sh");
        command.args(["-lc", "sleep 30"]);
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        isolate_process_tree(&mut command);
        let mut child = command.spawn().expect("spawn controlled gate");
        let pid = child.id();
        let error = wait_with_bounded_output_supervised(
            &mut child,
            64,
            Duration::from_secs(1),
            Duration::from_millis(10),
            || false,
            |_, _| Err(io::Error::other("durable heartbeat write failed")),
        )
        .expect_err("heartbeat persistence failure stops gate");
        assert!(error.to_string().contains("durable heartbeat write failed"));
        assert_ne!(unsafe { libc::kill(pid as libc::pid_t, 0) }, 0);
    }

    /// #17958 / #18554: no-progress supervision counts process-tree work as
    /// liveness. A silent tree that is burning CPU is busy, not hung, and runs
    /// to completion; a silent idle tree is still stopped as `NoProgress`, and
    /// a zero window disables the deadline so only the wall clock bounds it.
    #[cfg(unix)]
    #[test]
    fn owned_no_progress_counts_process_tree_activity_as_liveness() {
        let cases: [(&str, &str, Duration, SupervisedCommandTermination); 4] = [
            (
                "silent but busy descendant",
                "while :; do :; done & busy=$!; sleep 1.5; kill $busy",
                Duration::from_millis(400),
                SupervisedCommandTermination::Completed,
            ),
            (
                "silent but busy root",
                "end=$(( $(date +%s) + 2 )); i=0; while [ $i -ge 0 ]; do i=$((i+1)); if [ $((i % 2000)) -eq 0 ] && [ $(date +%s) -ge $end ]; then exit 0; fi; done",
                Duration::from_millis(400),
                SupervisedCommandTermination::Completed,
            ),
            (
                "silent and idle",
                "sleep 5",
                Duration::from_millis(400),
                SupervisedCommandTermination::NoProgress,
            ),
            (
                "zero window disables no-progress",
                "sleep 1",
                Duration::ZERO,
                SupervisedCommandTermination::Completed,
            ),
        ];
        for (name, script, no_progress, expected) in cases {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", script])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let mut owner = ExecutionOwner::spawn(&mut command).expect("spawn supervised root");
            let started = std::time::Instant::now();
            let supervised = wait_with_bounded_output_supervised_with_progress_owned(
                &mut owner,
                1024,
                Duration::from_secs(20),
                Some(no_progress),
                Duration::from_millis(50),
                None,
                || false,
                |_| Ok(()),
            )
            .expect("supervise silent command");
            assert_eq!(supervised.termination, expected, "{name}");
            assert!(
                supervised.output.stdout.is_empty(),
                "{name} must stay silent"
            );
            if expected == SupervisedCommandTermination::NoProgress {
                assert!(
                    started.elapsed() < Duration::from_secs(4),
                    "{name}: an idle tree is stopped near its no-progress window"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn isolated_spawn_returns_before_the_command_exits() {
        let mut command = Command::new("sleep");
        command
            .arg("30")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        isolate_process_tree(&mut command);
        let started = std::time::Instant::now();
        let mut child = command
            .spawn()
            .expect("spawn must not wait on the supervisor exec-error pipe");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Command::spawn blocked until the isolated command finished"
        );
        let _ = terminate_process_tree_and_reap(&mut child);
    }

    #[cfg(unix)]
    #[test]
    fn an_isolated_child_leads_its_own_process_group() {
        let mut command = Command::new("/bin/sh");
        // Keep the child alive until we have checked its group, without a sleep.
        command
            .args(["-c", "read -r line || exit 0"])
            .stdin(std::process::Stdio::piped());
        isolate_process_tree(&mut command);
        let mut child = command.spawn().expect("spawn isolated child");
        let pid = child.id() as libc::pid_t;
        let pgid = unsafe { libc::getpgid(pid) };
        // wait closes the stdin pipe, releasing the child before we assert.
        assert!(child.wait().expect("reap child").success());
        assert_eq!(pgid, pid, "the process group must be ready at spawn return");
    }

    #[cfg(unix)]
    #[test]
    fn isolated_spawn_reports_root_exec_failure() {
        let dir = tempfile::tempdir().expect("create test directory");
        for (program, cwd) in [
            (dir.path().join("missing-program"), dir.path().to_path_buf()),
            ("/bin/sh".into(), dir.path().join("missing-cwd")),
        ] {
            let mut command = Command::new(&program);
            command
                .arg("-c")
                .arg("exit 0")
                .current_dir(&cwd)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            isolate_process_tree(&mut command);
            let error = command
                .output()
                .expect_err("missing program or cwd must fail to spawn");
            assert_eq!(
                error.kind(),
                io::ErrorKind::NotFound,
                "{program:?} in {cwd:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn guarded_root_exit_code_and_signal_status_are_preserved() {
        use std::os::unix::process::ExitStatusExt;

        for (script, code, signal) in [
            ("exit 7", Some(7), None),
            ("kill -TERM $$", None, Some(libc::SIGTERM)),
        ] {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            command
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let mut guard = ControllerChildGuard::prepare(&mut command).expect("prepare guard");
            let mut child = command.spawn().expect("spawn root");
            guard.attach(&child).expect("attach guard");
            let supervised = wait_with_bounded_output_supervised_guarded(
                &mut child,
                &mut guard,
                4096,
                Duration::from_secs(2),
                Duration::from_millis(50),
                || false,
                |_, _| Ok(()),
            )
            .expect("root completes");
            assert_eq!(
                supervised.termination,
                SupervisedCommandTermination::Completed,
                "{script}"
            );
            assert_eq!(supervised.output.status.code(), code, "{script}");
            assert_eq!(supervised.output.status.signal(), signal, "{script}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_capture_preserves_canonical_evidence_through_serialization() {
        use std::process::Stdio;

        let mut command = Command::new("sh");
        command.args(["-c", "printf 'hello world'; printf err >&2"]);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = command.spawn().expect("spawn capture source");
        let output = wait_with_bounded_output(child, 5).expect("capture real command output");
        assert!(output.status.success());
        assert_eq!(output.stdout, b"world");
        assert_eq!(output.stderr, b"err");
        assert_eq!(output.capture.stdout.bytes_seen, 11);
        assert_eq!(output.capture.stdout.bytes_truncated, 6);
        assert!(output.capture.stdout.truncated);
        assert_eq!(output.capture.stderr.bytes_seen, 3);
        assert_eq!(output.capture.stderr.bytes_truncated, 0);
        assert!(!output.capture.stderr.truncated);
        assert_eq!(
            output.capture.stdout.sha256,
            format!("sha256:{:x}", Sha256::digest(b"hello world"))
        );
        assert_eq!(
            output.capture.stderr.sha256,
            format!("sha256:{:x}", Sha256::digest(b"err"))
        );

        let record = serde_json::to_value(&output.capture).expect("serialize command evidence");
        assert_eq!(
            serde_json::from_value::<CommandCaptureMetadata>(record.clone())
                .expect("read canonical evidence"),
            output.capture
        );
        for stream in ["stdout", "stderr"] {
            for field in ["bytes_truncated", "sha256"] {
                let mut incomplete = record.clone();
                incomplete[stream]
                    .as_object_mut()
                    .expect("stream evidence")
                    .remove(field);
                assert!(
                    serde_json::from_value::<CommandCaptureMetadata>(incomplete).is_err(),
                    "missing {stream}.{field} must not synthesize evidence"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_reaps_the_entire_isolated_process_group() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_file = temp.path().join("descendant.pid");
        let script = format!(
            "trap '' TERM; sh -c 'trap \"\" TERM; while :; do :; done' & echo $! > {}; wait",
            crate::shell::quote_path(&pid_file.display().to_string())
        );
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        isolate_process_tree(&mut command);
        let mut child = command.spawn().expect("spawn process tree");

        let status =
            wait_with_bounded_output_until_cancelled(&mut child, 1024, || pid_file.exists())
                .expect("cancel and reap process tree");
        assert!(!status.status.success());

        let descendant_pid = std::fs::read_to_string(&pid_file)
            .expect("descendant pid")
            .trim()
            .parse::<libc::pid_t>()
            .expect("numeric descendant pid");
        assert!(
            !process_is_running(descendant_pid as u32),
            "cancellation left descendant {descendant_pid} runnable"
        );
    }

    #[cfg(unix)]
    #[test]
    fn controller_loss_reaps_the_release_mutation_process_group() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_file = temp.path().join("upload-child.pid");
        // Publish the pid atomically: `>` creates the file before `echo`
        // writes it, so a poll on existence alone could read it empty.
        let staged_pid_file = temp.path().join("upload-child.pid.tmp");
        let script = format!(
            "trap '' TERM; sh -c 'trap \"\" TERM; while :; do :; done' & echo $! > {staged}; mv {staged} {}; wait",
            crate::shell::quote_path(&pid_file.display().to_string()),
            staged = crate::shell::quote_path(&staged_pid_file.display().to_string()),
        );
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        let guard = ControllerChildGuard::prepare(&mut command).expect("prepare controller guard");
        let mut child = command.spawn().expect("spawn upload fixture");
        guard.attach(&child).expect("attach controller guard");

        for _ in 0..100 {
            if pid_file.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(pid_file.exists(), "upload fixture should start its child");
        let descendant_pid = std::fs::read_to_string(&pid_file)
            .expect("descendant pid")
            .trim()
            .parse::<libc::pid_t>()
            .expect("numeric descendant pid");

        drop(guard);
        let root_exited = (0..100).any(|_| {
            if child.try_wait().expect("monitor release fixture").is_some() {
                true
            } else {
                thread::sleep(Duration::from_millis(10));
                false
            }
        });
        if !root_exited {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "release mutation root {} survived controller loss",
                child.id()
            );
        }
        for _ in 0..100 {
            if !process_is_running(descendant_pid as u32) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("release mutation descendant {descendant_pid} survived controller loss");
    }

    /// The supervised loops wait out their poll interval only while the child
    /// runs. The interval here is far longer than any healthy exit takes to
    /// arrive, so sleeping through the exit fails without a tight time limit.
    #[cfg(target_os = "linux")]
    #[test]
    fn supervision_wait_wakes_when_the_child_exits() {
        let mut child = Command::new("true").spawn().expect("spawn child");
        let started = std::time::Instant::now();
        wait_for_exit(&child, Duration::from_secs(60));
        assert!(started.elapsed() < Duration::from_secs(30));
        assert!(child.try_wait().expect("poll child").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn completed_parent_does_not_deadlock_on_a_background_output_holder() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_file = temp.path().join("descendant.pid");
        let script = format!(
            "sleep 30 & echo $! > {}; printf done",
            crate::shell::quote_path(&pid_file.display().to_string())
        );
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        isolate_process_tree(&mut command);
        let mut child = command.spawn().expect("spawn process tree");

        let started = std::time::Instant::now();
        let result = wait_with_bounded_output_supervised(
            &mut child,
            64,
            Duration::from_secs(1),
            Duration::from_millis(10),
            || false,
            |_, _| Ok(()),
        )
        .expect("completed parent is supervised");

        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(result.termination, SupervisedCommandTermination::Completed);
        let descendant_pid = std::fs::read_to_string(&pid_file)
            .expect("descendant pid")
            .trim()
            .parse::<libc::pid_t>()
            .expect("numeric descendant pid");
        assert!(
            !process_is_running(descendant_pid as u32),
            "completed parent left descendant {descendant_pid} runnable"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancellable_wait_does_not_deadlock_on_a_background_output_holder() {
        // The sibling of the supervised case above, for the cancellable path
        // `review lint --fix` runs through. A fixer that leaves a background
        // descendant holding the inherited pipes used to strand the capture
        // join after the command had already exited and written its edits,
        // so the run only ended at the caller's timeout (#11702).
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_file = temp.path().join("descendant.pid");
        let script = format!(
            "sleep 30 & echo $! > {}; printf fixed",
            crate::shell::quote_path(&pid_file.display().to_string())
        );
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        command.stdout(std::process::Stdio::piped());
        command.stderr(std::process::Stdio::piped());
        isolate_process_tree(&mut command);
        let mut child = command.spawn().expect("spawn process tree");

        let started = std::time::Instant::now();
        let output = wait_with_bounded_output_until_cancelled(&mut child, 64, || false)
            .expect("completed command returns a terminal result");

        // The point of the fix: this returns promptly instead of blocking for
        // as long as the descendant lives.
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(output.status.success());
        assert_eq!(output.stdout, b"fixed");

        let descendant_pid = std::fs::read_to_string(&pid_file)
            .expect("descendant pid")
            .trim()
            .parse::<libc::pid_t>()
            .expect("numeric descendant pid");
        assert!(
            !process_is_running(descendant_pid as u32),
            "cancellable wait left descendant {descendant_pid} runnable"
        );
    }

    #[cfg(unix)]
    #[test]
    fn owner_preserves_root_exit_one_as_command_status() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "exit 1"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut owner = ExecutionOwner::spawn(&mut command).expect("spawn owner");
        let identity = owner.identity();
        #[cfg(target_os = "linux")]
        assert_ne!(
            identity.wait_pid, identity.root_pid,
            "linux supervisor must not share the workload pid"
        );
        let output = wait_with_bounded_output_until_cancelled_owned(&mut owner, 64, || false)
            .expect("root exit 1 is a completed command status");
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(identity.recovery_process_group(), identity.root_pid);
    }

    /// Cancellation sends SIGTERM to the supervisor as soon as the owner is
    /// attached. A supervisor that published its identity before installing
    /// its SIGTERM handler could be killed by that signal's default action,
    /// closing the protocol without a terminal record (#19728).
    #[cfg(target_os = "linux")]
    #[test]
    fn attached_supervisor_already_handles_term() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30"]);
        let mut owner = ExecutionOwner::spawn(&mut command).expect("spawn owner");
        let wait_pid = owner.identity().wait_pid;
        let status =
            std::fs::read_to_string(format!("/proc/{wait_pid}/status")).expect("supervisor status");
        let caught = status
            .lines()
            .find_map(|line| line.strip_prefix("SigCgt:"))
            .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
            .expect("SigCgt mask");
        owner.request_drain().expect("request drain");
        owner.drain_and_reap().expect("drain owner");
        assert_ne!(
            caught & (1 << (libc::SIGTERM - 1)),
            0,
            "supervisor published its identity before handling SIGTERM"
        );
    }

    /// A requested drain also closes the liveness pipe. It must not be taken
    /// for controller loss, whose 200ms grace kills a workload mid-shutdown.
    #[cfg(target_os = "linux")]
    #[test]
    fn requested_drain_gives_the_workload_its_full_term_grace() {
        let temp = tempfile::tempdir().expect("tempdir");
        let ready = temp.path().join("ready");
        let saved = temp.path().join("saved");
        let quote = |path: &std::path::Path| crate::shell::quote_path(&path.display().to_string());
        // SIGTERM repeats during the grace, so the handler ignores it first.
        let script = format!(
            "trap 'trap \"\" TERM; sleep 0.8; echo saved > {}; exit 0' TERM; \
             echo ready > {}; while :; do sleep 0.05; done",
            quote(&saved),
            quote(&ready)
        );
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        let mut owner = ExecutionOwner::spawn(&mut command).expect("spawn owner");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "workload never started"
            );
            thread::sleep(Duration::from_millis(5));
        }

        let outcome = owner.drain_and_reap().expect("drain owner");

        assert!(saved.exists(), "workload was killed during its TERM grace");
        assert_eq!(outcome.cleanup, ExecutionCleanup::Complete);
        assert_eq!(outcome.root_status.code(), Some(0));
    }

    /// A descendant that left the root's process group is only signalled once
    /// the supervisor adopts it. A supervisor descheduled past its kill
    /// deadline just after killing the root used to adopt the descendant and
    /// exit in the same pass, leaving it running.
    #[cfg(target_os = "linux")]
    #[test]
    fn stalled_supervisor_kills_descendant_adopted_after_its_deadline() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_file = temp.path().join("descendant.pid");
        let mut command = Command::new("sh");
        // The descendant ends with the tempdir if cleanup misses it.
        command
            .args([
                "-c",
                "setsid sh -c 'echo $$ > \"$PID_FILE\"; while [ -e \"$PID_FILE\" ]; do sleep 0.05; done' & wait",
            ])
            .env("PID_FILE", &pid_file);
        let mut owner = ExecutionOwner::spawn(&mut command).expect("spawn owner");
        let identity = owner.identity();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let wait_until = |what: &str, condition: &dyn Fn() -> bool| {
            while !condition() {
                assert!(std::time::Instant::now() < deadline, "{what}");
                thread::sleep(Duration::from_millis(1));
            }
        };
        let descendant = || {
            std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|pid| pid.trim().parse::<u32>().ok())
        };
        wait_until("descendant started", &|| descendant().is_some());
        let descendant = descendant().expect("descendant pid");

        // A stopped root cannot act on TERM, so only the kill phase ends it.
        signal_pid(identity.root_pid, libc::SIGSTOP).expect("stop root");
        // Controller loss has the shortest graces.
        owner.guard.close_liveness_write();
        wait_until("root killed", &|| !process_is_running(identity.root_pid));
        signal_pid(identity.wait_pid, libc::SIGSTOP).expect("stall supervisor");
        thread::sleep(CONTROLLER_LOSS_KILL_GRACE * 2);
        signal_pid(identity.wait_pid, libc::SIGCONT).expect("resume supervisor");
        let _ = owner.drain_and_reap();

        wait_until("descendant adopted after the deadline was killed", &|| {
            !process_is_running(descendant)
        });
    }

    #[cfg(unix)]
    #[test]
    fn owner_cancel_reaps_term_resistant_descendants() {
        struct ReapOnDrop(u32);
        impl Drop for ReapOnDrop {
            fn drop(&mut self) {
                if self.0 != 0 && process_is_running(self.0) {
                    unsafe {
                        libc::kill(self.0 as libc::pid_t, libc::SIGKILL);
                    }
                }
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let pid_file = temp.path().join("descendant.pid");
        let script = format!(
            "trap '' TERM; sleep 30 & echo $! > {}; wait",
            crate::shell::quote_path(&pid_file.display().to_string())
        );
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        let mut owner = ExecutionOwner::spawn(&mut command).expect("spawn owner");
        let root_guard = ReapOnDrop(owner.identity().root_pid);
        let output =
            wait_with_bounded_output_until_cancelled_owned(&mut owner, 1024, || pid_file.exists())
                .expect("owner drain cancels the tree");
        assert!(!output.status.success());
        let descendant_pid = std::fs::read_to_string(&pid_file)
            .expect("descendant pid")
            .trim()
            .parse::<u32>()
            .expect("numeric descendant pid");
        let _descendant_guard = ReapOnDrop(descendant_pid);
        assert!(
            !process_is_running(descendant_pid),
            "owner cancel left TERM-resistant descendant {descendant_pid} runnable"
        );
        let _ = root_guard;
    }

    #[cfg(all(unix, target_os = "linux"))]
    fn unix_exit_wait_status(code: i32) -> i32 {
        code << 8
    }

    #[cfg(all(unix, target_os = "linux"))]
    fn write_protocol_outcome(tag: u8, wait_status: i32) -> ExecutionOutcome {
        let mut fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let mut payload = [0_u8; EXECUTION_PROTOCOL_TERMINAL_LEN];
        payload[0] = tag;
        payload[1..].copy_from_slice(&wait_status.to_ne_bytes());
        assert!(write_all_fd(fds[1], &payload));
        unsafe {
            libc::close(fds[1]);
        }
        let outcome = read_execution_protocol_outcome(fds[0]).expect("read protocol");
        unsafe {
            libc::close(fds[0]);
        }
        outcome
    }

    #[cfg(all(unix, target_os = "linux"))]
    #[test]
    fn protocol_incomplete_cleanup_is_not_root_exit_one() {
        let complete =
            write_protocol_outcome(EXECUTION_PROTOCOL_COMPLETE, unix_exit_wait_status(1));
        assert_eq!(complete.cleanup, ExecutionCleanup::Complete);
        assert_eq!(complete.root_status.code(), Some(1));
        assert_eq!(
            complete.into_root_status().expect("complete exit 1").code(),
            Some(1)
        );

        let incomplete =
            write_protocol_outcome(EXECUTION_PROTOCOL_INCOMPLETE, unix_exit_wait_status(1));
        assert_eq!(incomplete.cleanup, ExecutionCleanup::Incomplete);
        assert_eq!(incomplete.root_status.code(), Some(1));
        let error = incomplete
            .into_root_status()
            .expect_err("incomplete cleanup must not become root exit 1");
        assert!(
            error
                .to_string()
                .contains("execution owner cleanup did not complete"),
            "cleanup failure must stay distinct from root exit 1: {error}"
        );
    }

    #[cfg(all(unix, target_os = "linux"))]
    #[test]
    fn missing_owner_protocol_is_cleanup_failure_not_root_exit_one() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "trap '' TERM; sleep 30"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut owner = ExecutionOwner::spawn(&mut command).expect("spawn owner");
        let wait_pid = owner.identity().wait_pid;
        let root_pid = owner.identity().root_pid;
        unsafe {
            libc::kill(wait_pid as libc::pid_t, libc::SIGKILL);
        }
        let error = loop {
            match owner.try_wait_outcome() {
                Ok(Some(outcome)) => {
                    break outcome
                        .into_root_status()
                        .expect_err("killed supervisor without protocol is not root status");
                }
                Ok(None) => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => break error,
            }
        };
        assert!(
            error.to_string().contains("execution owner"),
            "cleanup failure must not look like root exit 1: {error}"
        );
        assert!(
            !process_is_running(root_pid),
            "incomplete last-resort must reap root {root_pid} before fixture cleanup"
        );
        assert!(
            !process_is_running(wait_pid),
            "supervisor {wait_pid} remained after protocol loss"
        );
    }

    #[cfg(unix)]
    #[test]
    fn owner_drop_before_wait_reaps_supervisor_without_orphaning() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "trap '' TERM; sleep 30"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let owner = ExecutionOwner::spawn(&mut command).expect("spawn owner");
        let wait_pid = owner.identity().wait_pid;
        let root_pid = owner.identity().root_pid;
        drop(owner);
        assert!(
            !process_is_running(wait_pid),
            "supervisor {wait_pid} still running after owner drop"
        );
        assert!(
            !process_is_running(root_pid),
            "root {root_pid} still running after owner drop"
        );
        let waited =
            unsafe { libc::waitpid(wait_pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(
            waited, -1,
            "supervisor {wait_pid} remained waitable after owner drop"
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn supervisor_loss_last_resorts_root_and_stays_incomplete() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "trap '' TERM; sleep 30"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut owner = ExecutionOwner::spawn(&mut command).expect("spawn owner");
        let wait_pid = owner.identity().wait_pid;
        let root_pid = owner.identity().root_pid;
        unsafe {
            libc::kill(wait_pid as libc::pid_t, libc::SIGKILL);
        }
        let result = owner.drain_and_reap();
        assert!(
            !process_is_running(root_pid),
            "last-resort must reap root {root_pid} before fixture cleanup"
        );
        assert!(
            !process_is_running(wait_pid),
            "supervisor {wait_pid} remained after drain"
        );
        match result {
            Ok(outcome) => {
                assert_eq!(outcome.cleanup, ExecutionCleanup::Incomplete);
                assert!(
                    outcome.into_root_status().is_err(),
                    "incomplete cleanup must not become a successful root status"
                );
            }
            Err(error) => {
                assert!(
                    error.to_string().contains("execution owner"),
                    "supervisor loss must stay distinct from root exit 1: {error}"
                );
            }
        }
        let second = owner.drain_and_reap();
        match second {
            Ok(outcome) => assert_eq!(outcome.cleanup, ExecutionCleanup::Incomplete),
            Err(error) => assert!(error.to_string().contains("execution owner")),
        }
    }
}
