//! Process spawning, signaling, and lifecycle helpers.
//!
//! Owns the platform assumptions (POSIX signal numbers, Linux process scopes,
//! `ps`/`/proc` descendant walks) so lifecycle callers elsewhere in core never
//! reach for `libc` directly.

use crate::error::{Error, Result};
use homeboy_engine_primitives::command::process_is_running;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
#[cfg(target_os = "linux")]
use uuid::Uuid;

#[cfg(target_os = "linux")]
mod linux_scope;
#[cfg(target_os = "linux")]
use linux_scope::{discover_scope, ScopeEvidence};

#[cfg(target_os = "linux")]
const PROCESS_SCOPE_ENV: &str = "HOMEBOY_PROCESS_SCOPE";

/// Identity of the process performing a durable action. Capture this at the
/// write boundary, not later in an observer which may be a different process.
/// Arguments use the shared secret-redaction policy before persistence.
pub fn current_actor() -> serde_json::Value {
    serde_json::json!({
        "pid": std::process::id(),
        "argv": crate::redaction::redact_argv(&std::env::args_os()
            .map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>()),
    })
}

/// Graceful-termination signal number for [`signal_pid`].
///
/// Named here rather than used as `libc::SIGTERM` at call sites so every
/// lifecycle caller routes its platform assumption through this module.
pub(crate) const SIGNAL_TERMINATE: libc::c_int = libc::SIGTERM;

/// Forced-kill signal number for [`signal_pid`].
///
/// `libc`'s Windows shim does not define `SIGKILL`, so a call site that writes
/// `libc::SIGKILL` directly fails to compile for `*-pc-windows-*` even when the
/// surrounding code is only ever reached on Unix. Naming the constant here
/// keeps cross-target builds compiling while [`signal_pid`] remains the single
/// place that rejects signaling on platforms without POSIX signals.
#[cfg(unix)]
pub(crate) const SIGNAL_KILL: libc::c_int = libc::SIGKILL;

/// Placeholder forced-kill number on platforms without POSIX signals. It is
/// never delivered: [`signal_pid`] fails closed before the value is used.
#[cfg(not(unix))]
pub(crate) const SIGNAL_KILL: libc::c_int = 9;

/// Owns a process group and, on Linux, an inherited scope marker that survives
/// descendants changing sessions or outliving their direct parent.
pub struct ProcessContainment {
    leader_pid: Option<u32>,
    /// The isolated Unix process group is durable containment identity. Keep it
    /// even when the leader exits so a supervisor can reap daemonized children.
    process_group_id: Option<u32>,
    #[cfg(target_os = "linux")]
    scope: String,
}

/// The result of best-effort containment cleanup. Linux process scopes use an
/// inherited environment marker rather than a kernel-enforced boundary, so an
/// escaped descendant can remove the marker before it is discovered. That blind
/// spot is real, but it is invisible to marker discovery by construction —
/// callers detect it through the pipes such a descendant keeps open, not here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessContainmentCleanup {
    pub forced: bool,
    /// True when no run-owned process is known to remain. An empty scope is the
    /// goal state of cleanup, so it reads as complete rather than as a failure.
    pub complete: bool,
    /// Non-fatal evidence collected while confirming cleanup. This is separate
    /// from `detail` so unrelated host-process metadata cannot turn a verified
    /// run-owned scope cleanup into a producer failure.
    pub diagnostic: Option<String>,
    pub detail: Option<String>,
    /// Discovery evidence that did not prevent cleanup from proving the owned
    /// scope empty. Callers retain this for operator diagnosis without turning
    /// an otherwise clean producer result into a failure.
    pub warning: Option<String>,
}

/// Lifecycle evidence available when a containment boundary is finalized.
///
/// A caller that has reaped the direct leader may treat an empty marker scan as
/// a complete scope. Every interruption path remains fail-closed because it can
/// still have owned work in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessContainmentCleanupContext {
    LeaderMayBeRunning,
    LeaderReaped,
}

impl ProcessContainment {
    /// Establish containment before spawning so every descendant inherits its
    /// ownership marker from the first instruction it executes.
    pub fn prepare(command: &mut Command) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(target_os = "linux")]
        {
            let scope = Uuid::new_v4().to_string();
            command.env(PROCESS_SCOPE_ENV, &scope);
            return Ok(Self {
                leader_pid: None,
                process_group_id: None,
                scope,
            });
        }
        #[cfg(not(target_os = "linux"))]
        Ok(Self {
            leader_pid: None,
            process_group_id: None,
        })
    }

    pub fn attach(&mut self, child: &std::process::Child) -> Result<()> {
        self.leader_pid = Some(child.id());
        self.process_group_id =
            isolated_process_group_id(child.id()).map_err(Error::internal_unexpected)?;
        Ok(())
    }

    /// Stable containment identity suitable for a durable supervisor ledger.
    pub fn process_group_id(&self) -> Option<u32> {
        self.process_group_id
    }

    /// Terminate a failed child and its owned scope within `timeout`. The
    /// direct child remains the caller's reaping responsibility.
    pub fn terminate_on_failure_bounded(
        &self,
        timeout: Duration,
        leader_has_exited: bool,
    ) -> Result<()> {
        let pid = self.leader_pid.ok_or_else(|| {
            Error::internal_unexpected("process containment was not attached to a child")
        })?;
        #[cfg(target_os = "linux")]
        {
            if leader_has_exited {
                let cleanup = terminate_linux_scope_members(&self.scope, timeout, None)?;
                if cleanup.complete {
                    return Ok(());
                }
                return Err(Error::internal_unexpected(cleanup.detail.unwrap_or_else(
                    || "process-scope cleanup could not be verified".to_string(),
                )));
            }
            return terminate_linux_process_scope(pid, &self.scope, timeout);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (pid, timeout, leader_has_exited);
            let group = self.process_group_id.ok_or_else(|| {
                Error::internal_unexpected("process containment was not attached to a child")
            })?;
            terminate_isolated_process_group(group, Duration::ZERO).map(|_| ())
        }
    }

    /// Clean up descendants after the direct child has exited. Linux composes
    /// marker discovery with the former leader's process group, while reporting
    /// when marker discovery could not verify escaped descendants.
    pub fn cleanup_after_leader_exit_bounded(
        &self,
        timeout: Duration,
    ) -> Result<ProcessContainmentCleanup> {
        #[cfg(target_os = "linux")]
        {
            let cleanup = terminate_linux_scope_members(&self.scope, timeout, None)?;
            let group = self.process_group_id.ok_or_else(|| {
                Error::internal_unexpected("process containment was not attached to a child")
            })?;
            terminate_isolated_process_group(group, LEADER_EXIT_GROUP_GRACE)?;
            return Ok(cleanup);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let group = self.process_group_id.ok_or_else(|| {
                Error::internal_unexpected("process containment was not attached to a child")
            })?;
            let _ = timeout;
            terminate_isolated_process_group(group, LEADER_EXIT_GROUP_GRACE)?;
            Ok(ProcessContainmentCleanup {
                forced: true,
                complete: true,
                diagnostic: None,
                detail: None,
                warning: None,
            })
        }
    }

    /// Gracefully stop this containment boundary, escalating only when its
    /// members survive `grace`. The boolean reports whether force termination
    /// was required, so durable callers can distinguish cleanup outcomes.
    pub fn cleanup_with_grace(
        &self,
        grace: Duration,
        context: ProcessContainmentCleanupContext,
    ) -> Result<ProcessContainmentCleanup> {
        #[cfg(target_os = "linux")]
        {
            let cleanup = terminate_linux_scope_members_with_grace(&self.scope, grace, context)?;
            let group = self.process_group_id.ok_or_else(|| {
                Error::internal_unexpected("process containment was not attached to a child")
            })?;
            let forced_group = terminate_isolated_process_group(group, grace)?;
            return Ok(ProcessContainmentCleanup {
                forced: cleanup.forced || forced_group,
                complete: cleanup.complete,
                diagnostic: cleanup.diagnostic,
                detail: cleanup.detail,
                warning: cleanup.warning,
            });
        }
        #[cfg(not(target_os = "linux"))]
        {
            if context == ProcessContainmentCleanupContext::LeaderMayBeRunning {
                let pid = self.leader_pid.ok_or_else(|| {
                    Error::internal_unexpected("process containment was not attached to a child")
                })?;
                return terminate_process_tree(pid, grace).map(|termination| {
                    ProcessContainmentCleanup {
                        forced: termination.signal == "SIGKILL",
                        complete: true,
                        diagnostic: None,
                        detail: None,
                        warning: None,
                    }
                });
            }
            let group = self.process_group_id.ok_or_else(|| {
                Error::internal_unexpected("process containment was not attached to a child")
            })?;
            terminate_isolated_process_group(group, grace).map(|forced| ProcessContainmentCleanup {
                forced,
                complete: true,
                diagnostic: None,
                detail: None,
                warning: None,
            })
        }
    }
}

/// Generic process step shape shared by command/runner adapters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessStep {
    pub program: String,
    pub args: Vec<String>,
    pub working_dir: Option<PathBuf>,
}

impl ProcessStep {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            working_dir: None,
        }
    }

    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn working_dir(mut self, working_dir: impl Into<PathBuf>) -> Self {
        self.working_dir = Some(working_dir.into());
        self
    }
}

/// Detach a child from the caller's session and process group before it execs.
///
/// A process that shares its launcher's process group dies with it: the shell,
/// agent harness, or SSH session that terminates the launcher signals the whole
/// group. Work that a caller was told is durable and independently observable
/// must not inherit that fate, so the child leads its own session.
///
/// `setsid` fails with `EPERM` when the child is already a process-group
/// leader — which is exactly what [`ProcessContainment::prepare`] arranges via
/// `process_group(0)`. That is not a failure of intent: the child is already
/// outside the caller's group, which is the property this exists to guarantee.
/// Treating it as success is what lets containment and detachment compose on
/// the same command instead of fighting over who calls `setpgid` first.
#[cfg(unix)]
pub fn detach_from_caller_session(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: `pre_exec` runs in the forked child immediately before exec.
    // `setsid` only changes that child process's session and reports failure
    // through errno; it allocates nothing and touches no shared state.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EPERM) {
                    // Already a process-group leader, so already detached from
                    // the caller's group. Nothing left to guarantee.
                    return Ok(());
                }
                return Err(error);
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub fn detach_from_caller_session(_command: &mut Command) {}

/// Spawn a fire-and-forget child outside the caller's session and reap it.
///
/// The caller keeps no handle, so the child is waited on in the background.
/// Dropping an unwaited [`std::process::Child`] would leave it as a zombie for
/// the rest of the caller's lifetime, which for daemons and `--wait` workflows
/// is hours.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<u32> {
    detach_from_caller_session(command);
    let mut child = command.spawn()?;
    let pid = child.id();
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

/// Stable OS machine identity, independent of the hostname and controller user.
/// Unsupported platforms and hosts without an OS identity return `None`.
pub fn machine_identity() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let mut uuid = [0_u8; 16];
        let wait = libc::timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        if unsafe { libc::gethostuuid(uuid.as_mut_ptr(), &wait) } != 0 {
            return None;
        }
        Some(uuid.iter().map(|byte| format!("{byte:02x}")).collect())
    }
    #[cfg(target_os = "linux")]
    {
        ["/etc/machine-id", "/var/lib/dbus/machine-id"]
            .iter()
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .map(|value| value.trim().to_string())
            .find(|value| !value.is_empty())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// Identity of the current host boot. Every process recorded under another
/// boot is gone, whatever process now holds its PID: PIDs restart after a
/// reboot, so a recorded PID alone cannot prove its owner survived (#20091).
/// Linux reads the kernel boot id; macOS reads `kern.boottime`. Unsupported
/// platforms return `None`, which is no boot evidence either way.
pub fn boot_id() -> Option<String> {
    static BOOT_ID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BOOT_ID.get_or_init(read_boot_id).clone()
}

fn read_boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }
    #[cfg(target_os = "macos")]
    {
        let mut boottime = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut size = std::mem::size_of::<libc::timeval>();
        let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
        let read = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                (&mut boottime as *mut libc::timeval).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (read == 0 && boottime.tv_sec > 0)
            .then(|| format!("boottime:{}.{:06}", boottime.tv_sec, boottime.tv_usec))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// Whether `recorded` names a host boot other than the current one. A missing
/// recorded or current boot id is no evidence, so it never reads as stale.
pub fn recorded_on_previous_boot(recorded: Option<&str>) -> bool {
    recorded
        .zip(boot_id())
        .is_some_and(|(recorded, current)| recorded != current)
}

/// Best-effort identity of the host on which local process evidence is valid.
/// Callers hash this value before persistence; it is a scope boundary, not an
/// authentication credential.
pub fn host_identity() -> Option<String> {
    #[cfg(unix)]
    {
        let mut buffer = [0u8; 256];
        if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } != 0 {
            return None;
        }
        let length = buffer
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(buffer.len());
        return String::from_utf8(buffer[..length].to_vec())
            .ok()
            .filter(|value| !value.trim().is_empty());
    }

    #[cfg(not(unix))]
    std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .filter(|value| !value.trim().is_empty())
}

/// The result of checking a persisted local process identity.
///
/// A PID is not sufficient ownership evidence because operating systems can
/// reuse it. Supported platforms pair the PID with a kernel-provided process
/// start identity.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "platform", rename_all = "snake_case")]
pub enum ProcessStartIdentity {
    Linux {
        starttime_ticks: u64,
    },
    Macos {
        start_seconds: u64,
        start_microseconds: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessIdentityState {
    Dead,
    Live,
    IdentityMismatch,
    Unverifiable,
}

/// Check whether a recorded local process identity still names its owner.
///
/// This deliberately distinguishes an absent process from unavailable
/// inspection evidence so callers can reclaim only a conclusively dead owner.
pub fn process_identity_state(
    pid: u32,
    expected_linux_starttime_ticks: Option<u64>,
) -> ProcessIdentityState {
    process_identity_state_with_start_identity(pid, expected_linux_starttime_ticks, None)
}

/// The state of a process recorded as `pid` with its start identity on host
/// boot `boot_id`. An owner recorded on an earlier boot is dead whatever
/// process now holds its PID (#20091).
pub fn recorded_process_identity_state(
    pid: u32,
    start_identity: Option<&ProcessStartIdentity>,
    boot_id: Option<&str>,
) -> ProcessIdentityState {
    if recorded_on_previous_boot(boot_id) {
        return ProcessIdentityState::Dead;
    }
    process_identity_state_with_start_identity(pid, None, start_identity)
}

/// Check a persisted local process identity using the strongest available
/// platform start evidence, including the Linux tick identity used by current callers.
pub fn process_identity_state_with_start_identity(
    pid: u32,
    expected_linux_starttime_ticks: Option<u64>,
    expected_start_identity: Option<&ProcessStartIdentity>,
) -> ProcessIdentityState {
    if pid == 0 || pid > i32::MAX as u32 {
        return ProcessIdentityState::Unverifiable;
    }

    #[cfg(target_os = "linux")]
    {
        let path = format!("/proc/{pid}/stat");
        let stat = match std::fs::read_to_string(&path) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return ProcessIdentityState::Dead;
            }
            Err(_) => return ProcessIdentityState::Unverifiable,
        };
        let Some(starttime_ticks) = parse_linux_process_starttime_ticks(&stat) else {
            return ProcessIdentityState::Unverifiable;
        };
        if matches!(
            expected_start_identity,
            Some(ProcessStartIdentity::Linux {
                starttime_ticks: expected
            }) if *expected != starttime_ticks
        ) || expected_start_identity
            .is_some_and(|identity| !matches!(identity, ProcessStartIdentity::Linux { .. }))
            || expected_linux_starttime_ticks.is_some_and(|expected| expected != starttime_ticks)
        {
            return ProcessIdentityState::IdentityMismatch;
        }
        return if linux_process_state_from_stat(&stat) == Some('Z') {
            ProcessIdentityState::Dead
        } else {
            ProcessIdentityState::Live
        };
    }

    #[cfg(target_os = "macos")]
    {
        let info = match macos_process_info(pid) {
            Ok(Some(info)) => info,
            Ok(None) => return ProcessIdentityState::Dead,
            Err(_) => return ProcessIdentityState::Unverifiable,
        };
        match expected_start_identity {
            Some(expected) if expected != &macos_start_identity(&info) => {
                ProcessIdentityState::IdentityMismatch
            }
            None if expected_linux_starttime_ticks.is_some() => ProcessIdentityState::Unverifiable,
            _ if info.pbi_status == libc::SZOMB => ProcessIdentityState::Dead,
            _ => ProcessIdentityState::Live,
        }
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        if expected_linux_starttime_ticks.is_some() || expected_start_identity.is_some() {
            return ProcessIdentityState::Unverifiable;
        }
        return unsafe {
            if libc::kill(pid as libc::pid_t, 0) == 0 {
                ProcessIdentityState::Live
            } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                ProcessIdentityState::Dead
            } else {
                ProcessIdentityState::Unverifiable
            }
        };
    }

    #[cfg(not(unix))]
    {
        let _ = (expected_linux_starttime_ticks, expected_start_identity);
        if pid == std::process::id() {
            ProcessIdentityState::Live
        } else {
            ProcessIdentityState::Unverifiable
        }
    }
}

/// Read the kernel-provided start identity for a process instance. This avoids
/// shelling out and lets persisted leases reject PID reuse on macOS and Linux.
pub fn process_start_identity(
    pid: u32,
) -> std::result::Result<Option<ProcessStartIdentity>, String> {
    #[cfg(target_os = "linux")]
    {
        return linux_process_starttime_ticks(pid).map(|ticks| {
            ticks.map(|starttime_ticks| ProcessStartIdentity::Linux { starttime_ticks })
        });
    }

    #[cfg(target_os = "macos")]
    {
        macos_process_info(pid).map(|info| info.as_ref().map(macos_start_identity))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        Ok(None)
    }
}

#[cfg(target_os = "macos")]
fn macos_process_info(pid: u32) -> std::result::Result<Option<libc::proc_bsdinfo>, String> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(format!("invalid process PID {pid}"));
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            pid as libc::pid_t,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
            size,
        )
    };
    if read == size {
        return Ok(Some(info));
    }
    if read == 0 {
        let error = std::io::Error::last_os_error();
        // proc_pidinfo can also report ENOENT for an absent process. Use
        // kill's ESRCH as independent confirmation; EPERM is not death.
        if error.raw_os_error() == Some(libc::ESRCH)
            || (unsafe { libc::kill(pid as libc::pid_t, 0) } != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
        {
            return Ok(None);
        }
        return Err(format!("inspect process {pid}: {error}"));
    }
    Err(format!("inspect process {pid}: incomplete proc_bsdinfo"))
}

#[cfg(target_os = "macos")]
fn macos_start_identity(info: &libc::proc_bsdinfo) -> ProcessStartIdentity {
    ProcessStartIdentity::Macos {
        start_seconds: info.pbi_start_tvsec,
        start_microseconds: info.pbi_start_tvusec,
    }
}

/// Prove a live process owns one exact environment value.
///
/// This is intended for persisted random ownership tokens. Callers should
/// re-check immediately before signaling because PIDs can be reused.
pub fn pid_has_environment_value(pid: u32, key: &str, value: &str) -> Result<bool> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(Error::validation_invalid_argument(
            "pid",
            "recorded process PID is invalid",
            Some(pid.to_string()),
            None,
        ));
    }
    if key.is_empty()
        || key.contains('=')
        || key.chars().any(char::is_whitespace)
        || value.chars().any(char::is_whitespace)
    {
        return Err(Error::validation_invalid_argument(
            "process_environment",
            "process environment ownership checks require a non-empty key and whitespace-free value",
            Some(key.to_string()),
            None,
        ));
    }

    #[cfg(target_os = "linux")]
    {
        let expected = format!("{key}={value}");
        match std::fs::read(format!("/proc/{pid}/environ")) {
            Ok(environment) => {
                return Ok(environment_contains_assignment(
                    &environment,
                    expected.as_bytes(),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(Error::internal_io(
                    error.to_string(),
                    Some(format!("inspect process {pid} environment")),
                ));
            }
        }
    }

    // macOS withholds the environment of system binaries, which then read as
    // not carrying the value.
    #[cfg(target_os = "macos")]
    {
        let expected = format!("{key}={value}");
        let output = Command::new("ps")
            .args(["-ww", "-E", "-o", "command=", "-p", &pid.to_string()])
            .output()
            .map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some(format!("inspect process {pid} environment")),
                )
            })?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .any(|entry| entry == expected))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(Error::validation_invalid_argument(
            "pid",
            "process environment ownership checks are unsupported on this platform",
            Some(pid.to_string()),
            None,
        ))
    }
}

/// Every value of `key` in the environment of a running process this user can
/// inspect.
///
/// Best effort: unreadable processes are skipped, and platforms without a
/// process-environment source report nothing, so callers must treat an empty
/// answer as "no evidence", never as proof that nothing uses a value.
pub fn live_environment_values(key: &str) -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        let prefix = format!("{key}=");
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut values = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name
                .to_string_lossy()
                .bytes()
                .all(|byte| byte.is_ascii_digit())
            {
                continue;
            }
            let Ok(environment) = std::fs::read(entry.path().join("environ")) else {
                continue;
            };
            values.extend(
                environment
                    .split(|byte| *byte == 0)
                    .filter_map(|assignment| assignment.strip_prefix(prefix.as_bytes()))
                    .map(|value| String::from_utf8_lossy(value).to_string()),
            );
        }
        values
    }

    #[cfg(target_os = "macos")]
    {
        let prefix = format!("{key}=");
        let Ok(output) = Command::new("ps")
            .args(["-Aww", "-E", "-o", "command="])
            .output()
        else {
            return Vec::new();
        };
        String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .filter_map(|token| token.strip_prefix(&prefix))
            .map(str::to_string)
            .collect()
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = key;
        Vec::new()
    }
}

/// Prove that a process owns a persisted startup token before it is signaled.
/// Linux reads the authoritative environment; other Unix platforms inspect the
/// explicit `--startup-token` daemon argument with `ps`.
pub fn pid_has_ownership_token(pid: u32, key: &str, value: &str) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        return pid_has_environment_value(pid, key, value);
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        if pid == 0 || pid > i32::MAX as u32 {
            return Err(Error::validation_invalid_argument(
                "pid",
                "recorded process PID is invalid",
                Some(pid.to_string()),
                None,
            ));
        }
        if key.is_empty()
            || key.contains('=')
            || key.chars().any(char::is_whitespace)
            || value.chars().any(char::is_whitespace)
        {
            return Err(Error::validation_invalid_argument(
                "process_environment",
                "process environment ownership checks require a non-empty key and whitespace-free value",
                Some(key.to_string()),
                None,
            ));
        }
        let output = Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "command="])
            .output()
            .map_err(|error| {
                Error::internal_unexpected(format!(
                    "inspect process {pid} command for ownership token: {error}"
                ))
            })?;
        if !output.status.success() {
            return Ok(false);
        }
        Ok(command_has_option_value(
            &String::from_utf8_lossy(&output.stdout),
            "--startup-token",
            value,
        ))
    }

    #[cfg(not(unix))]
    {
        let _ = (key, value);
        Err(Error::validation_invalid_argument(
            "pid",
            "exact process ownership checks are unsupported on this platform",
            Some(pid.to_string()),
            None,
        ))
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn command_has_option_value(command: &str, option: &str, expected: &str) -> bool {
    command
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .any(|arguments| arguments == [option, expected])
}

#[cfg(target_os = "linux")]
fn environment_contains_assignment(environment: &[u8], expected: &[u8]) -> bool {
    environment
        .split(|byte| *byte == 0)
        .any(|entry| entry == expected)
}

/// Deliver one Unix signal to an exact PID. Ownership validation belongs to the
/// caller because persisted protocol tokens are product-level evidence.
pub(crate) fn signal_pid(pid: u32, signal: libc::c_int) -> Result<()> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(Error::validation_invalid_argument(
            "pid",
            "recorded process PID is invalid",
            Some(pid.to_string()),
            None,
        ));
    }
    #[cfg(unix)]
    unsafe {
        if libc::kill(pid as libc::pid_t, signal) != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
            return Err(Error::internal_io(
                error.to_string(),
                Some(format!("send signal {signal} to process {pid}")),
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = signal;
        Err(Error::validation_invalid_argument(
            "pid",
            "process signaling is unsupported on this platform",
            Some(pid.to_string()),
            None,
        ))
    }
}

/// Poll until a process exits, reaping it if it is a direct child on Unix.
pub(crate) fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !try_reap_child(pid) && process_is_running(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

fn try_reap_child(pid: u32) -> bool {
    #[cfg(unix)]
    if pid != 0 && pid <= i32::MAX as u32 {
        return unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) }
            == pid as libc::pid_t;
    }
    let _ = pid;
    false
}

/// Whether `pid` is an exited child of this process that has not been reaped.
/// Until it is, the kernel cannot reuse its PID or process group ID.
pub(crate) fn is_unreaped_child(pid: u32) -> bool {
    #[cfg(unix)]
    if pid != 0 && pid <= i32::MAX as u32 {
        // SAFETY: `info` is a valid, zeroed out-parameter. `WNOWAIT` leaves
        // the child waitable, and `WNOHANG` leaves `si_signo` zero when it has
        // not exited.
        return unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) == 0
                && info.si_signo != 0
        };
    }
    let _ = pid;
    false
}

/// Read Linux `/proc/<pid>/stat` field 22, the kernel tick at which this
/// process instance started. Pairing it with a PID rejects PID reuse.
pub fn linux_process_starttime_ticks(pid: u32) -> std::result::Result<Option<u64>, String> {
    #[cfg(target_os = "linux")]
    {
        let path = format!("/proc/{pid}/stat");
        let stat = match std::fs::read_to_string(&path) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("read {path}: {error}")),
        };
        parse_linux_process_starttime_ticks(&stat)
            .map(Some)
            .ok_or_else(|| format!("parse {path} field 22"))
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        Err("Linux /proc starttime identity is unsupported on this platform".to_string())
    }
}

#[cfg(target_os = "linux")]
fn parse_linux_process_starttime_ticks(stat: &str) -> Option<u64> {
    let after_command = stat.rsplit_once(") ")?.1;
    after_command.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(target_os = "linux")]
fn linux_process_state_from_stat(stat: &str) -> Option<char> {
    stat.rsplit_once(") ")?.1.chars().next()
}

/// Install a Ctrl-C / SIGINT handler that flips `stop` to `true` on the first
/// signal, giving long-running loops a cooperative shutdown flag. The `context`
/// label is woven into the error message so callers (preview client, ...)
/// surface a distinct diagnostic on failure (#5092).
/// Set by the async-signal-safe SIGTERM handler installed by
/// [`install_terminate_handler`].
static TERMINATE_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
static PREVIOUS_SIGTERM: crate::signal_chain::ChainedSignal =
    crate::signal_chain::ChainedSignal::new();

#[cfg(unix)]
extern "C" fn record_terminate(
    signal: libc::c_int,
    info: *mut libc::siginfo_t,
    context: *mut libc::c_void,
) {
    TERMINATE_REQUESTED.store(true, Ordering::SeqCst);
    PREVIOUS_SIGTERM.forward(signal, info, context);
}

/// Route SIGTERM to a graceful-stop flag instead of the default immediate
/// exit, and forward it into `stop`. Supervisors (systemd, launchd,
/// containers) stop a foreground server with SIGTERM and expect it to drain
/// and exit; the default disposition killed it mid-write instead. Scoped to
/// callers that poll `stop` promptly; other `install_shutdown_handler` users
/// keep the default SIGTERM behavior.
///
/// The handler is chained with `sigaction(2)`: any SIGTERM handler already
/// installed (such as local-exec process-group cleanup) keeps running, and a
/// cleanup handler installed later forwards to this one, so installation
/// order does not matter (#18468).
pub fn install_terminate_handler(stop: Arc<AtomicBool>) -> Result<()> {
    #[cfg(unix)]
    {
        PREVIOUS_SIGTERM
            .install(libc::SIGTERM, record_terminate)
            .map_err(|error| {
                Error::internal_unexpected(format!("install SIGTERM handler: {error}"))
            })?;
        std::thread::Builder::new()
            .name("homeboy-sigterm".to_string())
            .spawn(move || loop {
                if TERMINATE_REQUESTED.load(Ordering::SeqCst) {
                    stop.store(true, Ordering::SeqCst);
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            })
            .map_err(|error| {
                Error::internal_unexpected(format!("spawn SIGTERM watcher: {error}"))
            })?;
    }
    #[cfg(not(unix))]
    {
        let _ = stop;
    }
    Ok(())
}

/// Stop flags raised by the process-wide SIGINT handler.
static SHUTDOWN_FLAGS: std::sync::Mutex<Vec<Arc<AtomicBool>>> = std::sync::Mutex::new(Vec::new());
/// Outcome of the one-time `ctrlc` installation, shared by every caller.
static SHUTDOWN_HANDLER: std::sync::OnceLock<std::result::Result<(), String>> =
    std::sync::OnceLock::new();

fn raise_shutdown_flags() {
    let flags = SHUTDOWN_FLAGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for flag in flags.iter() {
        flag.store(true, Ordering::SeqCst);
    }
}

/// Install the SIGINT (Ctrl-C) stop handler via `ctrlc`.
///
/// `ctrlc` allows exactly one handler per process, while several code paths
/// (runner exec, job log follow, the daemon, bench compare) can each ask for
/// one within a single process, e.g. a Cook that follows a job and then runs
/// a gate. The handler is therefore installed once and every caller registers
/// its `stop` flag with it; Ctrl-C raises all registered flags. Repeat calls
/// are cheap and never fail with "signal handler already registered".
///
/// `ctrlc` replaces the SIGINT disposition, so call this before any local
/// child is spawned: the process-group cleanup handler installed on first
/// spawn chains to it, while installing this afterwards would drop the
/// cleanup handler's SIGINT bookkeeping. `daemon serve` installs it first.
pub fn install_shutdown_handler(stop: Arc<AtomicBool>, context: &str) -> Result<()> {
    SHUTDOWN_HANDLER
        .get_or_init(|| ctrlc::set_handler(raise_shutdown_flags).map_err(|err| err.to_string()))
        .clone()
        .map_err(|err| {
            Error::internal_unexpected(format!("install {context} signal handler: {err}"))
        })?;
    SHUTDOWN_FLAGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(stop);
    Ok(())
}

#[cfg(test)]
mod shutdown_handler_tests {
    use super::*;

    #[test]
    fn repeat_installs_succeed_and_share_one_handler() {
        let first = Arc::new(AtomicBool::new(false));
        let second = Arc::new(AtomicBool::new(false));
        install_shutdown_handler(first.clone(), "first").expect("first install");
        install_shutdown_handler(second.clone(), "second").expect("second install must not fail");
        raise_shutdown_flags();
        assert!(first.load(Ordering::SeqCst));
        assert!(second.load(Ordering::SeqCst));
    }
}

/// Capture the process group created for an isolated child before exposing it
/// as running. Unix isolation requires the child to lead its own group. On
/// non-Linux Unix, the caller's isolation setup already established that group
/// before spawn, so this remains reliable even if a short-lived child exits
/// before its PID can be queried.
pub fn isolated_process_group_id(pid: u32) -> std::result::Result<Option<u32>, String> {
    #[cfg(unix)]
    {
        if pid == 0 || pid > i32::MAX as u32 {
            return Err(format!("invalid isolated child PID {pid}"));
        }
        // `ControllerChildGuard` establishes `setpgid(0, 0)` in the child
        // before it can execute workload code. On non-Linux Unix a short-lived
        // child may exit before `getpgid` runs, but its isolated group ID is
        // still the child PID by construction.
        #[cfg(not(target_os = "linux"))]
        return Ok(Some(pid));

        #[cfg(target_os = "linux")]
        let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
        #[cfg(target_os = "linux")]
        if pgid < 0 {
            return Err(format!(
                "read isolated child process group {pid}: {}",
                std::io::Error::last_os_error()
            ));
        }
        #[cfg(target_os = "linux")]
        if pgid as u32 != pid {
            return Err(format!(
                "child {pid} is not the leader of its isolated process group ({pgid})"
            ));
        }
        #[cfg(target_os = "linux")]
        Ok(Some(pgid as u32))
    }

    #[cfg(not(unix))]
    {
        let _ = pid;
        Ok(None)
    }
}

#[cfg(all(test, unix, not(target_os = "linux")))]
mod tests {
    use super::isolated_process_group_id;

    #[test]
    fn isolated_group_identity_does_not_require_a_live_child() {
        assert_eq!(isolated_process_group_id(1), Ok(Some(1)));
    }
}

/// Wait for a recorded isolated process group to have no remaining members.
/// Supervisors may need a scheduling turn to reap a terminated direct child,
/// which otherwise remains visible as a process-group member on macOS.
pub fn wait_for_isolated_process_group_exit(
    pgid: u32,
    timeout: Duration,
) -> std::result::Result<bool, String> {
    let deadline = Instant::now() + timeout;
    loop {
        if !homeboy_engine_primitives::command::process_group_is_running(pgid)? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Signal an isolated process group. A group that is already gone is not an
/// error: `ESRCH` means no members remain, and macOS reports `EPERM` for a
/// group whose members have all exited but are not yet reaped, which the
/// liveness probe confirms by finding no running member.
#[cfg(unix)]
fn signal_isolated_process_group(owner_pid: u32, signal: libc::c_int) -> std::io::Result<()> {
    if unsafe { libc::kill(-(owner_pid as libc::pid_t), signal) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(()),
        Some(libc::EPERM)
            if !homeboy_engine_primitives::command::process_group_is_running(owner_pid)
                .unwrap_or(false) =>
        {
            Ok(())
        }
        _ => Err(error),
    }
}

/// Stop the dedicated process group created for a managed child command:
/// SIGTERM, wait up to `grace` for every member to exit, then SIGKILL the
/// survivors and verify they are gone. Returns whether SIGKILL was required.
/// Callers that want immediate escalation pass `Duration::ZERO`. Callers must
/// only pass a PID they spawned with process-group isolation.
pub fn terminate_isolated_process_group(owner_pid: u32, grace: Duration) -> Result<bool> {
    if owner_pid == 0 || owner_pid > i32::MAX as u32 {
        return Err(Error::validation_invalid_argument(
            "pid",
            "isolated process-group leader PID is invalid",
            Some(owner_pid.to_string()),
            None,
        ));
    }
    #[cfg(unix)]
    {
        signal_isolated_process_group(owner_pid, libc::SIGTERM).map_err(|error| {
            Error::internal_unexpected(format!(
                "terminate isolated process group {owner_pid}: {error}"
            ))
        })?;
        if wait_for_isolated_process_group_exit(owner_pid, grace)
            .map_err(Error::internal_unexpected)?
        {
            return Ok(false);
        }
        signal_isolated_process_group(owner_pid, libc::SIGKILL).map_err(|error| {
            Error::internal_unexpected(format!(
                "force-terminate isolated process group {owner_pid}: {error}"
            ))
        })?;
        if !wait_for_isolated_process_group_exit(owner_pid, SIGKILL_REAP_GRACE)
            .map_err(Error::internal_unexpected)?
        {
            return Err(Error::internal_unexpected(format!(
                "isolated process group {owner_pid} survived SIGKILL escalation"
            )));
        }
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let _ = grace;
        Err(Error::validation_invalid_argument(
            "pid",
            "isolated process-group termination is unsupported on this platform",
            None,
            None,
        ))
    }
}

/// Terminate an identity-verified isolated process group, reap its leader, and
/// prove no group member remains. The caller must have spawned `child` as the
/// process-group leader; a reused PID is never used as a group signal target.
pub fn terminate_verified_isolated_process_group_and_reap(
    child: &mut std::process::Child,
    expected_identity: &ProcessStartIdentity,
    grace: Duration,
) -> Result<()> {
    let pid = child.id();
    match process_identity_state_with_start_identity(pid, None, Some(expected_identity)) {
        ProcessIdentityState::Live => {
            terminate_isolated_process_group(pid, grace)?;
        }
        ProcessIdentityState::Dead => {
            let _ = child.wait();
            return Ok(());
        }
        ProcessIdentityState::IdentityMismatch => {
            return Err(Error::internal_unexpected(format!(
                "refuse to terminate reused isolated process group {pid}"
            )));
        }
        ProcessIdentityState::Unverifiable => {
            return Err(Error::internal_unexpected(format!(
                "refuse to terminate unverifiable isolated process group {pid}"
            )));
        }
    }
    let _ = child.wait().map_err(|error| {
        Error::internal_unexpected(format!("reap isolated process-group leader {pid}: {error}"))
    })?;
    if !wait_for_isolated_process_group_exit(pid, grace).map_err(Error::internal_unexpected)? {
        return Err(Error::internal_unexpected(format!(
            "isolated process group {pid} remains alive after leader reaping"
        )));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn terminate_linux_process_scope(owner_pid: u32, scope: &str, timeout: Duration) -> Result<()> {
    unsafe {
        if libc::kill(-(owner_pid as libc::pid_t), libc::SIGKILL) != 0
            && std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        {
            return Err(Error::internal_unexpected(format!(
                "force-terminate owned process group {owner_pid}: {}",
                std::io::Error::last_os_error()
            )));
        }
    }

    let cleanup = terminate_linux_scope_members(scope, timeout, Some(owner_pid))?;
    if cleanup.complete {
        Ok(())
    } else {
        Err(Error::internal_unexpected(cleanup.detail.unwrap_or_else(
            || "process-scope cleanup could not be verified".to_string(),
        )))
    }
}

#[cfg(target_os = "linux")]
fn terminate_linux_scope_members(
    scope: &str,
    timeout: Duration,
    owner_pid: Option<u32>,
) -> Result<ProcessContainmentCleanup> {
    let deadline = Instant::now() + timeout;
    let mut evidence = ScopeEvidence::default();
    let mut targets = discover_scope(scope, &mut evidence)?;
    loop {
        targets.signal(libc::SIGKILL, &mut evidence)?;
        targets = discover_scope(scope, &mut evidence)?;
        let now = Instant::now();
        if targets.is_empty() {
            return Ok(scope_cleanup_report(
                &evidence,
                &[],
                true,
                ProcessContainmentCleanupContext::LeaderMayBeRunning,
            ));
        }
        if now >= deadline {
            let owner = owner_pid
                .map(|pid| format!(" {pid}"))
                .unwrap_or_else(|| " after leader exit".to_string());
            return Err(evidence.cleanup_error(format!(
                "owned process scope{owner} did not exit within {} ms; surviving pids: {}",
                timeout.as_millis(),
                join_pids(&targets.pids())
            )));
        }
        std::thread::sleep(Duration::from_millis(10).min(deadline.saturating_duration_since(now)));
    }
}

#[cfg(target_os = "linux")]
fn terminate_linux_scope_members_with_grace(
    scope: &str,
    grace: Duration,
    context: ProcessContainmentCleanupContext,
) -> Result<ProcessContainmentCleanup> {
    let mut evidence = ScopeEvidence::default();
    discover_scope(scope, &mut evidence)?.signal(libc::SIGTERM, &mut evidence)?;
    let survivors = wait_for_linux_scope_exit(scope, grace, &mut evidence)?;
    if survivors.is_empty() {
        return Ok(scope_cleanup_report(&evidence, &[], false, context));
    }
    survivors.signal(libc::SIGKILL, &mut evidence)?;
    let survivors = wait_for_linux_scope_exit(scope, SIGKILL_REAP_GRACE, &mut evidence)?;
    if !survivors.is_empty() {
        return Err(evidence.cleanup_error(format!(
            "owned process scope survived SIGKILL escalation; surviving pids: {}",
            join_pids(&survivors.pids())
        )));
    }
    Ok(scope_cleanup_report(&evidence, &[], true, context))
}

#[cfg(target_os = "linux")]
fn wait_for_linux_scope_exit(
    scope: &str,
    grace: Duration,
    evidence: &mut ScopeEvidence,
) -> Result<linux_scope::ScopeTargets> {
    let deadline = Instant::now() + grace;
    loop {
        let targets = discover_scope(scope, evidence)?;
        let now = Instant::now();
        if targets.is_empty() || now >= deadline {
            return Ok(targets);
        }
        std::thread::sleep(Duration::from_millis(10).min(deadline.saturating_duration_since(now)));
    }
}

#[cfg(target_os = "linux")]
fn scope_cleanup_report(
    evidence: &ScopeEvidence,
    survivors: &[u32],
    forced: bool,
    context: ProcessContainmentCleanupContext,
) -> ProcessContainmentCleanup {
    let unreadable = evidence.unreadable_environments;
    // A marker-owned target gives this cleanup an explicit run scope. Once the
    // follow-up scan proves that scope empty, unreadable environments elsewhere
    // in /proc are diagnostic host noise, not evidence that this run survived.
    // Without a discovered target, unreadable entries can plausibly hide an
    // escaped descendant that removed its marker.
    //
    // That rationale is conditioned on unreadable entries EXISTING, and the
    // guard must be too. When every same-owner `/proc` environment was read and
    // none carried this scope, an empty target set is a measured zero: there is
    // no unread entry left for an escapee to be hiding in. Requiring a marker
    // regardless would make the ordinary case -- a command whose processes all
    // exited before teardown began -- indistinguishable from an escape, and
    // would replace that command's real error with a containment complaint.
    // `scope_cleanup_keeps_unreadable_same_owner_environments_as_diagnostics`
    // pins this contract.
    let marker_scope_was_observed = evidence.marker_observed;
    let leader_was_reaped = context == ProcessContainmentCleanupContext::LeaderReaped;
    let discovery_was_complete = unreadable == 0;
    let complete = survivors.is_empty()
        && (marker_scope_was_observed || leader_was_reaped || discovery_was_complete);
    let detail = (!complete).then(|| {
        if !survivors.is_empty() {
            format!(
                "run-owned process scope still has surviving pids: {}",
                join_pids(survivors)
            )
        } else if unreadable > 0 {
            format!(
                "process-scope discovery could not exclude run-owned escaped processes: {unreadable} /proc environment entries could not be read"
            )
        } else {
            "process-scope discovery found no marker-owned process; an escaped descendant may have removed HOMEBOY_PROCESS_SCOPE".to_string()
        }
    });
    let diagnostic = evidence.diagnostic();
    ProcessContainmentCleanup {
        forced,
        complete,
        warning: if complete { diagnostic.clone() } else { None },
        diagnostic,
        detail,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessTreeTermination {
    pub owner_pid: u32,
    pub descendant_pids: Vec<u32>,
    pub signalled_pids: Vec<u32>,
    /// The strongest signal actually delivered to the tree. "SIGTERM" when a
    /// graceful terminate was sufficient, "SIGKILL" when one or more processes
    /// survived the grace period and had to be force-killed.
    pub signal: &'static str,
    /// Pids that were still alive after the SIGTERM grace window and therefore
    /// received an escalated SIGKILL.
    pub killed_pids: Vec<u32>,
    /// Pids that survived even the SIGKILL escalation (e.g. uninterruptible
    /// sleep, or owned by another user). Operators may need to act on these
    /// manually; the recovery commands cover them.
    pub surviving_pids: Vec<u32>,
    pub recovery_commands: Vec<String>,
}

/// How long to wait for a process tree to exit after SIGTERM before escalating
/// to SIGKILL. Kept short so `agent-task cancel` stays responsive while still
/// giving providers a chance to flush/cleanup on a graceful terminate.
pub const PROCESS_TREE_SIGTERM_GRACE: Duration = Duration::from_millis(2000);
/// SIGTERM window an isolated group gets once its leader has exited, before
/// the remaining members are force-killed.
const LEADER_EXIT_GROUP_GRACE: Duration = Duration::from_millis(100);
#[cfg(unix)]
const SIGTERM_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
/// How long to wait after SIGKILL for the kernel to actually tear the targets
/// down before we declare them "surviving". `kill(2)` only queues the signal,
/// so a pid can still read as running for a brief moment after the call
/// returns; polling here keeps `surviving_pids` to genuinely unkillable
/// processes instead of ones merely mid-teardown.
#[cfg(unix)]
const SIGKILL_REAP_GRACE: std::time::Duration = std::time::Duration::from_millis(2000);

#[cfg(all(unix, feature = "test-support"))]
thread_local! {
    static AFTER_PROCESS_TREE_SIGTERM: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run a one-shot test hook after sending SIGTERM and before starting the grace timer.
#[cfg(all(unix, feature = "test-support"))]
pub fn install_after_process_tree_sigterm_for_test(hook: impl FnOnce() + 'static) {
    AFTER_PROCESS_TREE_SIGTERM.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

/// Terminate an owned process tree with a caller-selected, bounded SIGTERM
/// grace period before escalation to SIGKILL. Most callers pass
/// [`PROCESS_TREE_SIGTERM_GRACE`].
pub fn terminate_process_tree(owner_pid: u32, grace: Duration) -> Result<ProcessTreeTermination> {
    terminate_process_tree_with_delivery(owner_pid, grace, &mut false)
}

/// Like [`terminate_process_tree`], but report whether any signal was delivered
/// even if a later signal or reap fails.
pub fn terminate_process_tree_with_delivery(
    owner_pid: u32,
    grace: Duration,
    signalled: &mut bool,
) -> Result<ProcessTreeTermination> {
    *signalled = false;
    if owner_pid > i32::MAX as u32 {
        return Err(Error::validation_invalid_argument(
            "pid",
            format!("pid {} is outside the supported Unix pid range", owner_pid),
            Some(owner_pid.to_string()),
            None,
        ));
    }

    #[cfg(unix)]
    {
        let descendant_pids = unix_descendant_pids(owner_pid)?;
        let current_pid = std::process::id();
        let mut targets = descendant_pids.clone();
        targets.push(owner_pid);
        targets.retain(|pid| *pid != current_pid);
        targets.sort_unstable();
        targets.dedup();

        // Phase 1: SIGTERM the whole tree, deepest descendants first so parents
        // do not respawn or reparent children mid-teardown.
        signal_pids(&targets, libc::SIGTERM, signalled)?;
        #[cfg(feature = "test-support")]
        if let Some(hook) = AFTER_PROCESS_TREE_SIGTERM.with(|slot| slot.borrow_mut().take()) {
            hook();
        }

        // Phase 2: wait out a short grace period, then SIGKILL any survivors so a
        // provider that ignores SIGTERM (or is wedged) cannot keep the run alive.
        let mut killed_pids = Vec::new();
        let survivors_after_term = wait_for_exit_with_owner_reap(&targets, owner_pid, grace);
        if !survivors_after_term.is_empty() {
            signal_pids(&survivors_after_term, libc::SIGKILL, signalled)?;
            killed_pids = survivors_after_term;
        }

        // `kill(2)` only queues SIGKILL, so a just-killed pid can still read as
        // running for a moment after the call returns. Poll briefly for the
        // tree to actually exit before snapshotting survivors so we don't
        // misreport processes that are merely mid-teardown.
        let surviving_pids = wait_for_exit_with_owner_reap(&targets, owner_pid, SIGKILL_REAP_GRACE);
        ensure_sigkill_reaped("owned process tree", owner_pid, &surviving_pids)?;

        let signal = if killed_pids.is_empty() {
            "SIGTERM"
        } else {
            "SIGKILL"
        };

        let mut recovery_commands = Vec::new();
        if !targets.is_empty() {
            recovery_commands.push(format!("kill -TERM {}", join_pids(&targets)));
        }
        if !surviving_pids.is_empty() {
            recovery_commands.push(format!("kill -KILL {}", join_pids(&surviving_pids)));
        }

        Ok(ProcessTreeTermination {
            owner_pid,
            descendant_pids,
            signalled_pids: targets,
            signal,
            killed_pids,
            surviving_pids,
            recovery_commands,
        })
    }

    #[cfg(not(unix))]
    {
        let _ = owner_pid;
        Err(Error::validation_invalid_argument(
            "pid",
            "process-tree cancellation is only supported on Unix hosts",
            None,
            None,
        ))
    }
}

/// Build the recovery commands an operator should run to manually terminate a
/// provider process tree when Homeboy cannot signal it itself (e.g. the recorded
/// owner pid lives on a different host/runner, or this is a non-Unix host). This
/// never signals anything — it only renders deterministic, copy-pasteable
/// commands keyed on the recorded pid so the operator does not have to spelunk.
pub fn process_tree_recovery_commands(owner_pid: u32) -> Vec<String> {
    vec![
        format!(
            "ps -axo pid=,ppid=,command= | awk -v root={owner_pid} 'function walk(p){{print p; for(i in C[p]) walk(C[p][i])}} {{C[$2][length(C[$2])+1]=$1; CMD[$1]=$0}} END{{walk(root)}}'"
        ),
        format!("pkill -TERM -P {owner_pid}"),
        format!("kill -TERM {owner_pid}"),
        format!("kill -KILL {owner_pid}  # if it ignores SIGTERM"),
    ]
}

#[cfg(unix)]
fn signal_pids(pids: &[u32], signal: libc::c_int, delivered: &mut bool) -> Result<()> {
    // Deepest-first: `pids` is sorted ascending and descendants generally have
    // higher pids than their owner, so iterating in reverse approximates a
    // bottom-up teardown.
    for &pid in pids.iter().rev() {
        if unsafe { libc::kill(pid as libc::pid_t, signal) } == 0 {
            *delivered = true;
        } else {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                return Err(Error::internal_unexpected(format!(
                    "failed to signal pid {} with signal {}: {}",
                    pid, signal, err
                )));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn wait_for_exit_with_owner_reap(
    pids: &[u32],
    owner_pid: u32,
    grace: std::time::Duration,
) -> Vec<u32> {
    let deadline = std::time::Instant::now() + grace;
    loop {
        let survivors: Vec<u32> = pids
            .iter()
            .copied()
            .filter(|pid| !(*pid == owner_pid && try_reap_child(*pid)) && process_is_running(*pid))
            .collect();
        let now = std::time::Instant::now();
        if survivors.is_empty() || now >= deadline {
            return survivors;
        }
        std::thread::sleep(SIGTERM_POLL_INTERVAL.min(deadline.saturating_duration_since(now)));
    }
}

#[cfg(unix)]
fn join_pids(pids: &[u32]) -> String {
    pids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(unix)]
fn ensure_sigkill_reaped(scope: &str, owner_pid: u32, survivors: &[u32]) -> Result<()> {
    if survivors.is_empty() {
        return Ok(());
    }
    let owner = if owner_pid != 0 {
        format!(" {owner_pid}")
    } else {
        String::new()
    };
    Err(Error::internal_unexpected(format!(
        "{scope}{owner} survived SIGKILL escalation; surviving pids: {}",
        join_pids(survivors)
    )))
}

/// The ancestors of `pid`, nearest first, stopping before PID 1.
#[cfg(unix)]
pub fn ancestor_pids(pid: u32) -> Result<Vec<u32>> {
    let rows = homeboy_engine_primitives::process_table::snapshot(false).map_err(|error| {
        Error::internal_unexpected(format!("failed to inspect process tree: {error}"))
    })?;
    Ok(homeboy_engine_primitives::process_table::ancestors(
        pid,
        rows.iter().map(|row| (row.pid, row.parent_pid)),
    )
    .into_iter()
    .take_while(|pid| *pid > 1)
    .collect())
}

#[cfg(unix)]
fn unix_descendant_pids(owner_pid: u32) -> Result<Vec<u32>> {
    let rows = homeboy_engine_primitives::process_table::snapshot(false).map_err(|error| {
        Error::internal_unexpected(format!("failed to inspect process tree: {error}"))
    })?;
    Ok(homeboy_engine_primitives::process_table::descendants(
        owner_pid,
        rows.iter().map(|row| (row.pid, row.parent_pid)),
    )
    .into_iter()
    .map(|(pid, _)| pid)
    .collect())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn force_stop_environment_ownership_requires_an_exact_assignment() {
        let environment = b"HOME=/tmp\0HOMEBOY_DAEMON_STARTUP_TOKEN=lease-token\0";

        assert!(environment_contains_assignment(
            environment,
            b"HOMEBOY_DAEMON_STARTUP_TOKEN=lease-token"
        ));
        assert!(!environment_contains_assignment(
            environment,
            b"HOMEBOY_DAEMON_STARTUP_TOKEN=lease"
        ));
    }

    #[test]
    fn scope_cleanup_keeps_unreadable_same_owner_environments_as_diagnostics() {
        use ProcessContainmentCleanupContext::{LeaderMayBeRunning, LeaderReaped};
        // (case, targets, survivors, unreadable, context, complete, detail, warning)
        for (case, targets, survivors, unreadable, context, complete, detail, warning) in [
            // A scope already empty when teardown starts, with every same-owner
            // environment read, is a measured zero, not an escape (#13128, #13570).
            (
                "drained",
                &[][..],
                &[][..],
                0,
                LeaderMayBeRunning,
                true,
                None,
                false,
            ),
            // An observed marker-owned process scopes the run, so unrelated
            // unreadable environments are diagnostics only.
            (
                "marker observed",
                &[42][..],
                &[][..],
                1,
                LeaderMayBeRunning,
                true,
                None,
                true,
            ),
            // A reaped leader likewise proves the run scope drained.
            (
                "leader reaped",
                &[][..],
                &[][..],
                1,
                LeaderReaped,
                true,
                None,
                true,
            ),
            // Without a marker or reaped leader, an unread environment can hide
            // an escaped descendant and must fail closed.
            (
                "ambiguous",
                &[][..],
                &[][..],
                1,
                LeaderMayBeRunning,
                false,
                Some("could not exclude run-owned escaped processes"),
                false,
            ),
            // A known run-owned survivor fails closed regardless of context.
            (
                "survivor after reaped leader",
                &[42][..],
                &[42][..],
                0,
                LeaderReaped,
                false,
                Some("surviving pids: 42"),
                false,
            ),
            (
                "survivor with unreadables",
                &[42][..],
                &[43][..],
                1,
                LeaderMayBeRunning,
                false,
                Some("surviving pids: 43"),
                false,
            ),
        ] {
            let mut evidence = ScopeEvidence::default();
            evidence.marker_observed = !targets.is_empty();
            evidence.unreadable_environments = unreadable;
            let report = scope_cleanup_report(&evidence, survivors, true, context);
            assert_eq!(report.complete, complete, "{case}");
            assert!(report.forced, "{case}");
            match detail {
                Some(expected) => assert!(
                    report
                        .detail
                        .as_deref()
                        .is_some_and(|detail| detail.contains(expected)),
                    "{case}: {:?}",
                    report.detail
                ),
                None => assert_eq!(report.detail, None, "{case}"),
            }
            assert_eq!(report.diagnostic.is_some(), unreadable > 0, "{case}");
            assert_eq!(
                report.warning.as_deref().is_some_and(
                    |warning| warning.contains("same-owner /proc environment entries")
                ),
                warning,
                "{case}"
            );
        }
    }

    fn wait_for_scope_pids(scope: &str, expected: &[u32], bound: Duration) {
        let deadline = Instant::now() + bound;
        loop {
            let discovered = discover_scope(scope, &mut ScopeEvidence::default())
                .expect("scope discovery")
                .pids();
            if discovered == expected {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "scope {scope} pids {discovered:?} did not become {expected:?} within {} ms",
                    bound.as_millis()
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    struct OwnedScopeChild(std::process::Child);

    impl Drop for OwnedScopeChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn scope_discovery_finds_an_owned_child() {
        let mut command = Command::new("sleep");
        command.arg("30");
        let containment = ProcessContainment::prepare(&mut command).expect("prepare containment");
        let mut child = OwnedScopeChild(command.spawn().expect("spawn owned scope child"));
        let pid = child.0.id();
        wait_for_scope_pids(&containment.scope, &[pid], Duration::from_secs(1));

        let mut evidence = ScopeEvidence::default();
        let unused =
            discover_scope(&Uuid::new_v4().to_string(), &mut evidence).expect("unused scope");
        assert!(
            unused.is_empty(),
            "an unused scope must not claim the owned child"
        );

        discover_scope(&containment.scope, &mut evidence)
            .expect("owned scope")
            .signal(libc::SIGTERM, &mut evidence)
            .expect("signal owned child");
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            child.0.wait().expect("reap owned child").signal(),
            Some(libc::SIGTERM)
        );
        wait_for_scope_pids(&containment.scope, &[], Duration::from_secs(1));
    }
}

#[cfg(all(test, unix, not(target_os = "linux")))]
mod ownership_token_tests {
    use super::*;

    #[test]
    fn non_linux_ownership_checks_require_the_exact_startup_token_argument() {
        let command = "homeboy daemon serve --startup-token lease-token --addr 127.0.0.1:0";

        assert!(command_has_option_value(
            command,
            "--startup-token",
            "lease-token"
        ));
        assert!(!command_has_option_value(
            command,
            "--startup-token",
            "lease"
        ));
        assert!(!command_has_option_value(
            "homeboy daemon serve --startup-token=lease-token",
            "--startup-token",
            "lease-token"
        ));
    }
}

#[cfg(all(test, unix))]
mod process_tree_tests {
    use super::*;

    #[test]
    fn sigkill_survivors_fail_termination_with_the_remaining_pids() {
        let error = ensure_sigkill_reaped("owned process tree", 42, &[7, 9])
            .expect_err("survivors must fail cleanup");
        assert!(error.message.contains("SIGKILL escalation"));
        assert!(error.message.contains("owned process tree 42"));
        assert!(error.message.contains("7 9"));
    }

    /// Reap test-owned children concurrently so even platforms without zombie
    /// detection can observe their exit while termination is polling.
    fn reap_in_background(mut child: std::process::Child) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let _ = child.wait();
        })
    }

    #[test]
    fn terminate_process_tree_escalates_to_sigkill_on_sigterm_resistant_child() {
        // A child that ignores SIGTERM forces the SIGKILL escalation path.
        let child = Command::new("sh")
            .args(["-c", "trap '' TERM; sleep 30"])
            .spawn()
            .expect("spawn sigterm-resistant child");
        let pid = child.id();
        // Reap concurrently so the post-SIGKILL zombie is cleared during the
        // reap grace window instead of lingering as a false survivor.
        let reaper = reap_in_background(child);

        let termination = terminate_process_tree(pid, PROCESS_TREE_SIGTERM_GRACE)
            .expect("terminate sigterm-resistant tree");

        // It survived SIGTERM and had to be SIGKILL'd.
        assert_eq!(termination.signal, "SIGKILL");
        assert!(termination.killed_pids.contains(&pid));
        assert!(termination.surviving_pids.is_empty());
        assert!(termination
            .recovery_commands
            .iter()
            .any(|cmd| cmd.contains(&pid.to_string())));

        let _ = reaper.join();
        assert!(!process_is_running(pid));
    }

    fn process_group_of(pid: u32) -> libc::pid_t {
        // SAFETY: `getpgid` reads kernel state for a pid and reports failure
        // through its return value; it mutates nothing in this process.
        unsafe { libc::getpgid(pid as libc::pid_t) }
    }

    #[test]
    fn a_detached_child_leads_its_own_session() {
        let mut command = Command::new("sleep");
        command.arg("30");
        detach_from_caller_session(&mut command);
        let child = command.spawn().expect("spawn detached child");
        let pid = child.id();
        let child_group = process_group_of(pid);
        let caller_group = process_group_of(std::process::id());
        let reaper = reap_in_background(child);

        let _ = terminate_process_tree(pid, PROCESS_TREE_SIGTERM_GRACE);
        let _ = reaper.join();

        assert_ne!(child_group, caller_group);
        assert_eq!(child_group, pid as libc::pid_t);
    }

    /// Containment (children die with their owner) and detachment (the owner
    /// survives its launcher) are complementary, and a single command can carry
    /// both. `setsid` refuses for a process that `process_group(0)` already made
    /// a group leader, so the tolerated `EPERM` is what keeps the pair from
    /// turning into a spawn failure.
    #[test]
    fn detachment_composes_with_process_group_containment() {
        let mut command = Command::new("sleep");
        command.arg("30");
        let _containment = ProcessContainment::prepare(&mut command).expect("prepare containment");
        detach_from_caller_session(&mut command);
        let child = command.spawn().expect("spawn contained detached child");
        let pid = child.id();
        let child_group = process_group_of(pid);
        let caller_group = process_group_of(std::process::id());
        let reaper = reap_in_background(child);

        let _ = terminate_process_tree(pid, PROCESS_TREE_SIGTERM_GRACE);
        let _ = reaper.join();

        assert_ne!(child_group, caller_group);
    }

    #[test]
    fn terminate_process_tree_uses_sigterm_for_cooperative_child() {
        // A plain sleep exits on SIGTERM, so no escalation is needed.
        let child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn cooperative child");
        let pid = child.id();
        // Reap concurrently so the SIGTERM-exited zombie is cleared during the
        // grace window and is not mistaken for a process that ignored SIGTERM.
        let reaper = reap_in_background(child);

        let termination = terminate_process_tree(pid, PROCESS_TREE_SIGTERM_GRACE)
            .expect("terminate cooperative tree");

        assert_eq!(termination.signal, "SIGTERM");
        assert!(termination.killed_pids.is_empty());
        assert!(termination.surviving_pids.is_empty());

        let _ = reaper.join();
        assert!(!process_is_running(pid));
    }

    #[cfg(unix)]
    #[test]
    fn terminating_an_exited_unreaped_process_group_succeeds() {
        use std::os::unix::process::CommandExt;

        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .process_group(0)
            .spawn()
            .expect("spawn isolated group leader");
        let pid = child.id();
        // Leave the leader exited but unreaped: a zombie is still a group
        // member, and macOS answers a group signal to it with EPERM.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while homeboy_engine_primitives::command::process_group_is_running(pid)
            .expect("probe process group")
        {
            assert!(std::time::Instant::now() < deadline, "leader never exited");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let forced = terminate_isolated_process_group(pid, std::time::Duration::from_millis(50))
            .expect("termination tolerates a gone group");
        assert!(!forced, "a gone group needs no escalation");
        child.wait().expect("reap leader");
    }

    #[cfg(unix)]
    #[test]
    fn terminating_a_sigterm_ignoring_process_group_escalates_to_sigkill() {
        use std::os::unix::process::CommandExt;

        let mut child = std::process::Command::new("sh")
            .args(["-c", "trap '' TERM; sleep 30 & wait"])
            .process_group(0)
            .spawn()
            .expect("spawn sigterm-ignoring group leader");
        let pid = child.id();
        // Give the shell time to install its trap before it is signalled.
        std::thread::sleep(std::time::Duration::from_millis(200));

        let forced = terminate_isolated_process_group(pid, std::time::Duration::from_millis(100))
            .expect("terminate sigterm-ignoring group");

        assert!(forced, "a group that ignores SIGTERM must be force-killed");
        assert!(
            !homeboy_engine_primitives::command::process_group_is_running(pid)
                .expect("probe process group")
        );
        child.wait().expect("reap leader");
    }
}
