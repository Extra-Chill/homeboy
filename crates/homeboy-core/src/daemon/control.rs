//! Local daemon lifecycle and artifact-fetch orchestration owned by core.
//!
//! The command layer (`src/commands/daemon.rs`) stays a thin adapter: it parses
//! arguments and renders output. The process spawning, status polling, HTTP
//! artifact fetch, and filesystem persistence live here so the orchestration is
//! testable and reusable outside the CLI.

use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use crate::error::{Error, Result};
use crate::execution_contract::encode_uri_component;
use crate::process::{
    pid_has_ownership_token, signal_pid, wait_for_pid_exit, SIGNAL_KILL, SIGNAL_TERMINATE,
};
use homeboy_engine_primitives::command::process_is_running;
use serde::Serialize;

use super::acquire_daemon_job_admission_fence;
use super::{
    acquire_daemon_operation_lock, parse_bind_addr, read_status, stop_unlocked,
    try_acquire_daemon_owner_lock, DaemonStartResult, DAEMON_STARTUP_TOKEN_ENV,
};

const TEST_KEEP_DAEMON_IN_PROCESS_GROUP_ENV: &str = "HOMEBOY_TEST_KEEP_DAEMON_IN_PROCESS_GROUP";
const TEST_KEEP_DAEMON_IN_LAUNCHER_GROUP: &str = "launcher";
// A launcher can observe two five-second lease-publication attempts and clean
// up the first attempt before returning. Followers must wait through that
// bounded startup lifecycle, then re-read the durable lease rather than timing
// out halfway through the winning launch.

#[cfg(all(test, unix))]
#[test]
fn failed_startup_guard_reaps_its_exact_launcher_even_with_a_corrupt_lease() {
    crate::test_support::with_isolated_home(|_| {
        for explicit_error in [false, true] {
            let token = uuid::Uuid::new_v4().to_string();
            let state_path = crate::paths::daemon_state_file().unwrap();
            std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
            std::fs::write(&state_path, b"corrupt startup lease").unwrap();
            let child = Command::new("sh")
                .args(["-c", "read -r line"])
                // Model cleanup before the token is inspectable. The owned
                // Child, not /proc or argv, must suffice to reap the launcher.
                .env_remove(DAEMON_STARTUP_TOKEN_ENV)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let pid = child.id();
            let mut attempt = StartupAttempt::new(child, &token, &state_path);
            if explicit_error {
                let error = attempt
                    .finish(Err(Error::internal_unexpected("original startup failure")))
                    .unwrap_err();
                assert!(error.to_string().contains("original startup failure"));
                assert!(error.details["startup_cleanup"].is_array());
                assert!(attempt.child.try_wait().unwrap().is_some());
            }
            drop(attempt);
            assert!(
                !process_is_running(pid),
                "unpublished owned launcher must be reaped"
            );
            let mut status = 0;
            assert_eq!(
                unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) },
                -1,
                "launcher must already be reaped, not just a zombie"
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
            assert_eq!(
                std::fs::read(&state_path).unwrap(),
                b"corrupt startup lease"
            );
        }
    });
}

/// Redact complete, bounded records before retaining them. An overlong record
/// is discarded rather than retaining an unredacted suffix whose key occurred
/// before the retention boundary.
fn bounded_redacted_reader(mut reader: impl Read) -> Option<String> {
    const LIMIT: usize = 4096;
    const RECORD_LIMIT: usize = 4096;
    let mut tail = VecDeque::with_capacity(LIMIT);
    let mut buffer = [0; 8192];
    let mut record = Vec::with_capacity(RECORD_LIMIT);
    let mut discarding_record = false;
    let mut truncated = false;
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(count) => count,
            Err(error) => {
                append_redacted_tail(
                    &mut tail,
                    LIMIT,
                    &format!("[output read failed: {:?}]", error.kind()),
                );
                truncated = true;
                break;
            }
        };
        if count == 0 {
            break;
        }
        for byte in &buffer[..count] {
            if *byte == b'\n' {
                if discarding_record {
                    discarding_record = false;
                    truncated = true;
                } else {
                    append_redacted_tail(&mut tail, LIMIT, &String::from_utf8_lossy(&record));
                }
                record.clear();
            } else if !discarding_record {
                if record.len() == RECORD_LIMIT {
                    // The record may contain a secret that spans its boundary.
                    // Keep none of it until a newline starts a new record.
                    record.clear();
                    discarding_record = true;
                    truncated = true;
                } else {
                    record.push(*byte);
                }
            }
        }
    }
    if !record.is_empty() && !discarding_record {
        append_redacted_tail(&mut tail, LIMIT, &String::from_utf8_lossy(&record));
    }
    if tail.is_empty() {
        return None;
    }
    let bytes = tail.make_contiguous();
    let mut text = String::from_utf8_lossy(bytes).to_string();
    if truncated {
        text.push_str("\n[truncated]");
    }
    Some(text)
}

fn append_redacted_tail(tail: &mut VecDeque<u8>, limit: usize, record: &str) {
    let redacted = crate::redaction::redact_string(record);
    let bytes = redacted.as_bytes();
    if bytes.len() >= limit {
        tail.clear();
        tail.extend(&bytes[bytes.len() - limit..]);
        return;
    }
    let overflow = tail.len().saturating_add(bytes.len()).saturating_sub(limit);
    if overflow > 0 {
        tail.drain(..overflow);
    }
    tail.extend(bytes);
}

/// Outcome of a daemon byte-endpoint artifact download.
#[derive(Debug, Clone)]
pub struct ArtifactFetchOutcome {
    pub daemon_url: String,
    pub content_url: String,
    pub output_path: PathBuf,
    pub content_type: Option<String>,
    pub size_bytes: u64,
    pub sha256: Option<String>,
}

/// Find a live service daemon for a client with no daemon in its own scope.
/// This is attachment only: the discovered scope is never started or restarted.
pub(super) fn resolve_client_peer(
    inventory: impl FnOnce() -> Vec<super::store_peers::StorePeer>,
) -> Result<Option<DaemonStartResult>> {
    if crate::paths::daemon_state_dir_override().is_some() {
        return Ok(None);
    }
    let local_path = crate::paths::daemon_state_file()?;
    if !matches!(
        super::probe_daemon_owner_lock_at(&local_path),
        Ok(super::DaemonOwnerLockProbe::Free)
    ) {
        return Ok(None);
    }
    let peers = inventory();
    let Some((pid, dir)) = super::service_manager::client_store_peer(&peers) else {
        return Ok(None);
    };
    // Discovery is best effort. An unusable peer leaves the client in its
    // configured scope; only the spawn path applies the managed-spawn guard.
    let Ok(status) = super::read_status_for_state_path(dir.join("state.json")) else {
        return Ok(None);
    };
    let serving = status.admits_work();
    Ok(status
        .state
        .filter(|state| serving && state.pid == pid)
        .map(|state| DaemonStartResult {
            pid: state.pid,
            address: state.address,
            state_path: status.state_path,
            lease_id: state.lease_id,
        }))
}

pub(super) fn ensure_running_for_client(
    addr: &str,
    inventory: impl FnOnce() -> Vec<super::store_peers::StorePeer>,
) -> Result<DaemonStartResult> {
    match resolve_client_peer(inventory)? {
        Some(daemon) => Ok(daemon),
        None => ensure_running(addr),
    }
}

/// Return a live daemon under the lifecycle lock, or start one when its lease
/// is absent or its recorded PID is dead. An incompatible live daemon is
/// restarted in place, re-adopting running work from the same store.
pub fn ensure_running(addr: &str) -> Result<DaemonStartResult> {
    ensure_running_from(
        &read_status()?,
        |lease_id| {
            restart_service_managed(lease_id, |replacement| {
                replacement.admits_work() && !controller_build_differs(replacement)
            })
        },
        restart_in_place,
        || ensure_running_locked(addr),
    )
}

pub(super) fn ensure_running_from(
    status: &super::DaemonStatus,
    restart_managed: impl FnOnce(&str) -> Result<DaemonStartResult>,
    stop: impl FnOnce(&str) -> Result<()>,
    start: impl FnOnce() -> Result<DaemonStartResult>,
) -> Result<DaemonStartResult> {
    match stale_daemon_action(status) {
        // A service manager starts the replacement itself; spawning one here
        // would race it for the owner lock (#17387).
        Some(StaleDaemonAction::RestartServiceManaged(lease_id)) => {
            return restart_managed(lease_id);
        }
        Some(StaleDaemonAction::RestartInPlace(lease_id)) => stop(lease_id)?,
        None => {}
    }
    start()
}

/// Return a daemon running this client's exact build, for callers that hand
/// it typed payloads only that build reads. A different build is replaced
/// without waiting for jobs; the successor recovers them from the ledger.
///
/// A client whose own executable was replaced on disk cannot start its build
/// again, so it gets `daemon.stale_capability` and the daemon keeps serving.
pub fn ensure_running_current_build(addr: &str) -> Result<DaemonStartResult> {
    let client = super::lifetime::running_executable().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("resolve current executable".to_string()),
        )
    })?;
    ensure_running_current_build_with(
        client,
        || ensure_running(addr),
        read_status,
        restart_in_place,
    )
}

pub(super) fn ensure_running_current_build_with(
    client: &super::ExecutableIdentity,
    mut ensure: impl FnMut() -> Result<DaemonStartResult>,
    mut read_status: impl FnMut() -> Result<super::DaemonStatus>,
    mut stop: impl FnMut(&str) -> Result<()>,
) -> Result<DaemonStartResult> {
    let expected = crate::build_identity::current().display;
    // Restarting a daemon that already runs the installed file only starts that
    // file again, so a replaced client can never reach its own build that way.
    let refuse_replaced_client = |status: &super::DaemonStatus| match status.state.as_ref() {
        Some(state)
            if status.running
                && state.build_identity.display != expected
                && !state.executable.replaced()
                && client.replaced() =>
        {
            Err(super::stale_capability::replaced_submitter_error(
                &state.build_identity.display,
                &expected,
                &client.path,
            ))
        }
        _ => Ok(()),
    };
    for _ in 0..2 {
        // Checked before `ensure` too: it restarts an incompatible daemon.
        if client.replaced() {
            refuse_replaced_client(&read_status()?)?;
        }
        let daemon = ensure()?;
        let status = read_status()?;
        let Some(state) = status.state.as_ref() else {
            return Err(Error::internal_unexpected(
                "controller daemon did not publish a lease after startup",
            ));
        };
        if state.build_identity.display == expected && state.lease_id == daemon.lease_id {
            return Ok(daemon);
        }
        if state.lease_id != daemon.lease_id {
            continue;
        }
        refuse_replaced_client(&status)?;
        if state.service_manager.is_some() {
            return restart_service_managed(&state.lease_id, |replacement| {
                replacement.admits_work()
                    && replacement
                        .state
                        .as_ref()
                        .is_some_and(|state| state.build_identity.display == expected)
            });
        }
        stop(&state.lease_id)?;
    }
    Err(Error::validation_invalid_argument(
        "controller_daemon",
        "controller daemon did not converge to the submitting Homeboy build",
        Some(expected),
        None,
    ))
}

#[derive(Debug, PartialEq, Eq)]
pub enum StaleDaemonAction<'a> {
    RestartServiceManaged(&'a str),
    RestartInPlace(&'a str),
}

/// What `ensure_running` does about a live controller daemon that is not
/// compatible or does not run the submitting CLI's build. This local lifecycle
/// decision does not change Lab runner contract compatibility.
pub fn stale_daemon_action(status: &super::DaemonStatus) -> Option<StaleDaemonAction<'_>> {
    stale_daemon_action_with(status, controller_build_differs)
}

fn stale_daemon_action_with(
    status: &super::DaemonStatus,
    build_differs: impl FnOnce(&super::DaemonStatus) -> bool,
) -> Option<StaleDaemonAction<'_>> {
    let state = status
        .state
        .as_ref()
        .filter(|_| status.running && (!status.fresh || build_differs(status)))?;
    Some(if state.service_manager.is_some() {
        StaleDaemonAction::RestartServiceManaged(&state.lease_id)
    } else {
        StaleDaemonAction::RestartInPlace(&state.lease_id)
    })
}

fn controller_build_differs(status: &super::DaemonStatus) -> bool {
    super::lifetime::running_executable()
        .is_ok_and(|client| controller_build_differs_from(client, status))
}

/// Only a CLI started from the daemon's own executable path speaks for the
/// installed build. A development binary elsewhere must not restart (or
/// downgrade) the shared controller daemon.
///
/// Nor does a client whose own file was replaced on disk: it still runs the
/// build from before an upgrade, so a build difference says nothing about the
/// daemon. It may still replace a daemon whose file was replaced, because the
/// successor starts from the installed file.
fn controller_build_differs_from(
    client: &super::ExecutableIdentity,
    status: &super::DaemonStatus,
) -> bool {
    status.state.as_ref().is_some_and(|state| {
        same_executable_path(&client.path, &state.executable.path)
            && (state.executable.replaced()
                || (state.build_identity != crate::build_identity::current() && !client.replaced()))
    })
}

fn same_executable_path(left: &Path, right: &Path) -> bool {
    std::fs::canonicalize(left)
        .is_ok_and(|left| std::fs::canonicalize(right).is_ok_and(|right| left == right))
}

const SERVICE_MANAGED_RESTART_POLL: Duration = Duration::from_millis(250);
/// Covers the old daemon's drain (helpers join within 10s) plus the
/// manager's restart delay and the replacement's startup recovery.
const SERVICE_MANAGED_RESTART_POLLS: usize = 360;

/// Restart the live service-managed daemon `lease_id` without competing with
/// its manager: SIGTERM the exact leased process, which drains gracefully,
/// then wait for the manager to start the replacement and for the
/// replacement's status to satisfy `replaced` (for example, report the new
/// build). Never spawns a daemon (#17387).
pub fn restart_service_managed(
    lease_id: &str,
    replaced: impl Fn(&super::DaemonStatus) -> bool,
) -> Result<DaemonStartResult> {
    // Held throughout, so a concurrent `ensure-running` waits for the
    // replacement instead of spawning into the restart window.
    let _lock = acquire_daemon_operation_lock()?;
    restart_service_managed_with(
        lease_id,
        replaced,
        read_status,
        terminate_service_managed_daemon,
        || thread::sleep(SERVICE_MANAGED_RESTART_POLL),
        SERVICE_MANAGED_RESTART_POLLS,
    )
}

fn restart_service_managed_with<ReadStatus, Terminate, Sleep>(
    lease_id: &str,
    replaced: impl Fn(&super::DaemonStatus) -> bool,
    mut read_status: ReadStatus,
    terminate: Terminate,
    mut sleep: Sleep,
    polls: usize,
) -> Result<DaemonStartResult>
where
    ReadStatus: FnMut() -> Result<super::DaemonStatus>,
    Terminate: FnOnce(&super::DaemonState) -> Result<()>,
    Sleep: FnMut(),
{
    let status = read_status()?;
    let state = status
        .state
        .clone()
        .filter(|state| status.running && state.lease_id == lease_id)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "lease_id",
                format!("no live daemon holds lease `{lease_id}`; nothing to restart"),
                Some(lease_id.to_string()),
                None,
            )
        })?;
    let manager = state.service_manager.ok_or_else(|| {
        Error::internal_unexpected(format!(
            "daemon lease `{lease_id}` is not owned by a service manager"
        ))
    })?;
    terminate(&state)?;
    let mut last = status;
    for _ in 0..polls {
        sleep();
        last = read_status()?;
        if let Some(current) = last
            .state
            .as_ref()
            .filter(|current| last.running && current.lease_id != lease_id && replaced(&last))
        {
            return Ok(DaemonStartResult {
                pid: current.pid,
                address: current.address.clone(),
                state_path: current.state_path.clone(),
                lease_id: current.lease_id.clone(),
            });
        }
    }
    let observed = match last.state.as_ref() {
        Some(current) if current.lease_id == lease_id && last.running => {
            format!("pid {} is still serving lease `{lease_id}`", current.pid)
        }
        Some(current) if last.running => format!(
            "its replacement lease `{}` runs {}, which is not the expected build",
            current.lease_id, current.build_identity.display
        ),
        _ => "no replacement daemon lease was published".to_string(),
    };
    Err(Error::internal_unexpected(format!(
        "service manager {} did not bring up a replacement daemon: {observed}; Homeboy does not start one beside it",
        manager.as_str()
    ))
    .with_hint(format!(
        "Inspect the {} service for the daemon (it must restart on exit, e.g. `Restart=always`) and the binary it runs.",
        manager.as_str()
    )))
}

/// SIGTERM the exact service-managed daemon recorded by `state`. It carries
/// no Homeboy launcher and possibly no startup token, so the proof that the PID is
/// still that daemon is the unchanged lease plus the owner lock holder record
/// naming it.
pub(super) fn terminate_service_managed_daemon(state: &super::DaemonState) -> Result<()> {
    let path = crate::paths::daemon_state_file()?;
    let current = super::read_lease_if_identity_matches(
        &path,
        &super::DaemonLeaseIdentity::from_state(state),
    )?;
    if current.pid != state.pid
        || !process_is_running(state.pid)
        || !super::probe_daemon_owner_lock_at(&path)?
            .holder()
            .is_some_and(|holder| holder.published(&current))
    {
        return Err(Error::internal_unexpected(format!(
            "daemon lease `{}` changed before its service-managed restart; refusing to signal pid {}",
            state.lease_id, state.pid
        )));
    }
    // Also protect upgrades from daemons predating the durable ownership
    // declaration: their shutdown removes the lease before the manager starts.
    if let Some(manager) = current.service_manager {
        super::service_manager::record_owner(manager)?;
    }
    crate::process::signal_pid(state.pid, crate::process::SIGNAL_TERMINATE)
}

/// Stop the exact stale lease. A concurrent caller may already have replaced
/// it; only a stop failure that leaves this same lease serving is an error.
fn restart_in_place(lease_id: &str) -> Result<()> {
    match super::stop_for_lease(lease_id) {
        Ok(_) => Ok(()),
        Err(error) => {
            let current = read_status()?;
            if current.running
                && current
                    .state
                    .is_some_and(|state| state.lease_id == lease_id)
            {
                Err(error)
            } else {
                Ok(())
            }
        }
    }
}

/// What `daemon recover --attest-absent` terminalized, and why it was allowed.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DaemonAttestAbsentResult {
    pub attested_job_ids: Vec<uuid::Uuid>,
    /// The live daemon generation, when one serves this scope. Every attested
    /// job carries another lease.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_lease_id: Option<String>,
    pub ownership_proof: Vec<String>,
}

/// Terminalize exactly `job_ids`, each a dead generation's in-scope job with
/// no live or unverifiable recorded process, on the operator's attestation that its
/// workload is gone (#17429, #15556 chaos case 2).
///
/// Startup recovery cannot prove such a job's workload absent, so it leaves it
/// untouched and status reports it; this is the one way to retire it. The
/// store refuses the whole set if any job fails a check, and persists the
/// attestation on every job it terminalizes.
///
/// Dead-generation proof comes from the owner lock. Free: no daemon serves
/// this scope, so every lease is dead; this process keeps the lock for the
/// mutation so no daemon can start underneath it. Held: the holder must have
/// identified itself and published the lease in `state.json` (only the lock
/// holder writes it); that lease is the live generation, and every other lease
/// is dead. A holder that has not published yet is still starting and running
/// its own startup recovery, so the attestation is refused until it finishes.
///
/// With a live daemon this runs here rather than through the daemon: the
/// mutation touches only jobs the live generation never schedules or
/// supervises, it is one durable-store transaction (the store's file lock
/// serializes it with the daemon's own writes), and it takes the same
/// operation lock and admission fence as every other lifecycle mutation, so no
/// stop, replacement, or new admission interleaves with it. Routing through
/// the daemon would add an HTTP surface for no extra exclusion.
pub fn attest_absent(job_ids: &[uuid::Uuid]) -> Result<DaemonAttestAbsentResult> {
    let _lock = acquire_daemon_operation_lock()?;
    let _admission_fence = acquire_daemon_job_admission_fence()?;
    let state_path = crate::paths::daemon_state_file()?;
    let owner_lock = try_acquire_daemon_owner_lock()?;
    let (live_lease_id, ownership_proof) = if owner_lock.is_some() {
        (
            None,
            vec!["daemon owner lock acquired; no daemon generation serves this scope".to_string()],
        )
    } else {
        let probe = super::probe_daemon_owner_lock_at(&state_path)?;
        let holder = probe.holder().cloned().ok_or_else(|| {
            attest_refused("the daemon owner lock is held by a starting daemon or a recovery operation; retry once it publishes its lease")
        })?;
        let state = super::daemon_lease::validate_lease_file(&state_path)?
            .state
            .filter(|state| state.pid == holder.pid)
            .ok_or_else(|| {
                attest_refused(&format!(
                    "daemon PID {} holds the owner lock but has not published its lease; retry once startup recovery finishes",
                    holder.pid
                ))
            })?;
        (
            Some(state.lease_id.clone()),
            vec![format!(
                "daemon PID {} holds the owner lock and published lease `{}`; every other lease in this scope is a dead generation",
                holder.pid, state.lease_id
            )],
        )
    };
    let store = super::JobStore::open_without_reconciliation(crate::paths::observation_db()?)?
        .with_daemon_scope(super::daemon_scope()?);
    let attested_job_ids =
        store.attest_dead_generation_jobs_absent(live_lease_id.as_deref(), job_ids)?;
    drop(owner_lock);
    Ok(DaemonAttestAbsentResult {
        attested_job_ids,
        live_lease_id,
        ownership_proof,
    })
}

fn attest_refused(reason: &str) -> Error {
    Error::validation_invalid_argument("attest_absent", reason.to_string(), None, None)
}

fn ensure_running_locked(addr: &str) -> Result<DaemonStartResult> {
    parse_bind_addr(addr)?;
    ensure_running_with_operations(
        acquire_daemon_operation_lock,
        read_status,
        process_is_running,
        || start_or_return_live_unlocked(addr),
    )
}

fn ensure_running_with_operations<Lock, AcquireLock, ReadStatus, PidIsRunning, Start>(
    acquire_lock: AcquireLock,
    read_status: ReadStatus,
    probe_pid: PidIsRunning,
    start: Start,
) -> Result<DaemonStartResult>
where
    AcquireLock: FnOnce() -> Result<Lock>,
    ReadStatus: FnOnce() -> Result<super::DaemonStatus>,
    PidIsRunning: FnOnce(u32) -> bool,
    Start: FnOnce() -> Result<DaemonStartResult>,
{
    let _lock = acquire_lock()?;
    let status = read_status()?;
    if let Some(state) = status.state {
        if status.reachable && probe_pid(state.pid) {
            return Ok(DaemonStartResult {
                pid: state.pid,
                address: state.address,
                state_path: state.state_path,
                lease_id: state.lease_id,
            });
        }
    }
    start()
}

/// Called only while the controller lifecycle lock is held. `serve` deliberately
/// does not take that lock: it uses the owner lock, allowing this parent to wait
/// for lease publication without a parent/child startup deadlock.
fn start_or_return_live_unlocked(addr: &str) -> Result<DaemonStartResult> {
    let startup_token = uuid::Uuid::new_v4().to_string();
    super::service_manager::refuse_managed_spawn()?;
    let idle_timeout =
        super::lifetime::launch_idle_timeout(super::lifetime::DEFAULT_IDLE_TIMEOUT_SECS)?;
    start_or_return_live_with_operations(
        read_status,
        try_acquire_daemon_owner_lock,
        stop_stale_daemon_for_start,
        || spawn_and_wait_for_lease_attempt(addr, &startup_token, idle_timeout, true, Vec::new()),
        || thread::sleep(SERVICE_MANAGED_RESTART_POLL),
        SERVICE_MANAGED_RESTART_POLLS,
    )
}

/// Startup cleanup can stop a stale daemon, so it must not pass a Cook that
/// has verified that daemon but not submitted.
fn stop_stale_daemon_for_start() -> Result<()> {
    let _admission_fence = acquire_daemon_job_admission_fence()?;
    stop_unlocked().map(|_| ())
}

fn start_or_return_live_with_operations<
    OwnerLock,
    ReadStatus,
    AcquireOwner,
    Cleanup,
    Spawn,
    Sleep,
>(
    mut read_status: ReadStatus,
    mut acquire_owner: AcquireOwner,
    cleanup: Cleanup,
    spawn_and_wait: Spawn,
    mut sleep: Sleep,
    polls: usize,
) -> Result<DaemonStartResult>
where
    ReadStatus: FnMut() -> Result<super::DaemonStatus>,
    AcquireOwner: FnMut() -> Result<Option<OwnerLock>>,
    Cleanup: FnOnce() -> Result<()>,
    Spawn: FnOnce() -> Result<DaemonStartResult>,
    Sleep: FnMut(),
{
    let mut existing = read_status()?;
    let mut remaining = polls;
    let owner_lock = loop {
        // A live-but-stale daemon must not be returned as if it were usable:
        // `running` is pure process liveness, so the start path gates on the
        // full live/reachable/current-build predicate before attaching (#13621).
        if existing.admits_work() {
            if let Some(state) = existing.state {
                return Ok(DaemonStartResult {
                    pid: state.pid,
                    address: state.address,
                    state_path: state.state_path,
                    lease_id: state.lease_id,
                });
            }
        }
        // Ownership outlives process liveness and the owner lock. In particular,
        // Restart= leaves a window with neither a live PID nor a held lock.
        let managed = existing
            .state
            .as_ref()
            .is_some_and(|state| state.service_manager.is_some());
        if !managed {
            if let Some(owner_lock) = acquire_owner()? {
                break owner_lock;
            }
        }
        // A held owner lock is a live or starting daemon, whatever the lease says:
        // for example a service manager restarting its own. Spawning beside it
        // would only contend for the lock, so no path starts one (#17387).
        if remaining == 0 {
            return Err(owner_held_error(&existing));
        }
        remaining -= 1;
        sleep();
        existing = read_status()?;
    };
    if existing.state.is_some() || existing.stale_reason.is_some() {
        cleanup()?;
    }
    drop(owner_lock);

    spawn_and_wait()
}

fn owner_held_error(status: &super::DaemonStatus) -> Error {
    match status.state.as_ref().and_then(|state| state.service_manager) {
        Some(manager) => Error::internal_unexpected(format!(
            "the daemon is owned by service manager {}; refusing to start another daemon beside it",
            manager.as_str()
        ))
        .with_hint(
            "Restart it through its service manager, or run `homeboy daemon ensure-running`, which waits for the manager's replacement."
                .to_string(),
        ),
        None => Error::internal_unexpected(
            "daemon owner lock is held by a live or starting daemon; refusing to start another daemon",
        ),
    }
}

/// Daemons are store-scoped services, not continuations of the launching
/// session. Keep only runtime locations and explicit service configuration;
/// never forward a HOMEBOY_* or CARGO_* wildcard (both can contain caller
/// context or credentials). Configuration namespaces below are service-wide.
/// A temp root that points into a workload-scoped Homeboy temp owner is
/// dropped: the owner is reclaimed when its workload ends, while the daemon
/// outlives it, so the daemon falls back to the host temp directory instead.
fn configure_daemon_environment(
    command: &mut Command,
    environment: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) {
    const RUNTIME: &[&str] = &[
        "HOME",
        "USER",
        "LOGNAME",
        "PATH",
        "TMPDIR",
        "TMP",
        "TEMP",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TZ",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_RUNTIME_DIR",
        "HOMEBOY_SESSION_SEND_COMMAND",
        "HOMEBOY_SESSION_SEND_URL",
        "HOMEBOY_SESSION_SEND_TOKEN_FILE",
        "HOMEBOY_NO_UPDATE_CHECK",
        // Runtime storage overrides belong to the serving daemon too. Dropping
        // these makes isolated callers sweep the host-wide fallback temp root.
        "HOMEBOY_RUNTIME_TMPDIR",
        "HOMEBOY_INVOCATION_RUNTIME_DIR",
        // A fixed pressure sample configures the daemon's admission source.
        crate::runner_pressure::SAMPLE_ENV,
        "CARGO_HOME",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET",
        "CARGO_BUILD_JOBS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_ENCODED_RUSTDOCFLAGS",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "RUSTC",
        "RUSTDOC",
        "RUSTFLAGS",
        "RUSTDOCFLAGS",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
    ];
    const CONFIG_PREFIXES: &[&str] = &[
        "HOMEBOY_DAEMON_",
        "HOMEBOY_TEST_",
        "HOMEBOY_FIXTURE_",
        "HOMEBOY_SANDBOX_",
        "HOMEBOY_CARGO_",
        "HOMEBOY_BUILD_",
        "HOMEBOY_CONFIG_",
        "XDG_",
        "LC_",
        "CARGO_PROFILE_",
        "CARGO_TARGET_",
    ];
    // Explicitly guard caller identity even if a configuration namespace is
    // broadened later. Other caller/task variables remain excluded by default.
    const CALLER_CONTEXT: &[&str] = &[
        "HOMEBOY_CALLER_CONTEXT",
        "HOMEBOY_SESSION_THREAD_ID",
        "HOMEBOY_ACTIVE_RUN_ID",
        "HOMEBOY_REQUESTER",
    ];
    const TEMP_ROOTS: &[&str] = &["TMPDIR", "TMP", "TEMP"];
    command.env_clear();
    for (name, value) in environment {
        if name.to_str().is_some_and(|name| {
            !CALLER_CONTEXT.contains(&name)
                && !(TEMP_ROOTS.contains(&name)
                    && crate::engine::temp::is_workload_scoped_temp_dir(Path::new(&value)))
                && (RUNTIME.contains(&name)
                    || crate::paths::HOMEBOY_ROOT_ENV_VARS.contains(&name)
                    || CONFIG_PREFIXES
                        .iter()
                        .any(|prefix| name.starts_with(prefix)))
        }) {
            command.env(name, value);
        }
    }
}

#[test]
fn daemon_environment_preserves_runtime_storage_overrides_not_caller_context() {
    let mut command = Command::new("unused");
    let runtime = ["HOMEBOY_RUNTIME_TMPDIR", "HOMEBOY_INVOCATION_RUNTIME_DIR"];
    configure_daemon_environment(
        &mut command,
        runtime
            .into_iter()
            .chain(["HOMEBOY_ACTIVE_RUN_ID"])
            .map(|name| (name.into(), "/isolated/runtime".into())),
    );
    let forwarded: std::collections::BTreeMap<_, _> = command.get_envs().collect();
    for name in runtime {
        assert_eq!(
            forwarded.get(std::ffi::OsStr::new(name)),
            Some(&Some(std::ffi::OsStr::new("/isolated/runtime")))
        );
    }
    assert!(!forwarded.contains_key(std::ffi::OsStr::new("HOMEBOY_ACTIVE_RUN_ID")));
}

/// A daemon started from inside a workload must keep working after that
/// workload's temp owner is reclaimed (#20968).
#[cfg(unix)]
#[test]
fn daemon_environment_survives_reclaimed_workload_tmpdir() {
    crate::test_support::with_isolated_home(|home| {
        let owner = crate::engine::temp::RuntimeTempOwner::allocate("workload", "test")
            .expect("allocate workload temp owner");
        let owner_dir = owner.path().to_path_buf();
        let host_tmp = home.path().join("host-tmp");
        std::fs::create_dir_all(&host_tmp).unwrap();
        let temp_roots = ["TMPDIR", "TMP", "TEMP"];
        let launch_env = |temp: Vec<(String, String)>| {
            std::env::vars_os()
                .filter(|(name, _)| !temp_roots.iter().any(|root| name == root))
                .chain(
                    temp.into_iter()
                        .map(|(name, value)| (name.into(), value.into())),
                )
                .collect::<Vec<_>>()
        };

        // An ordinary host temp root remains service-wide configuration.
        let mut host = Command::new("unused");
        let host_value = host_tmp.display().to_string();
        configure_daemon_environment(
            &mut host,
            launch_env(
                temp_roots
                    .iter()
                    .map(|name| (name.to_string(), host_value.clone()))
                    .collect(),
            ),
        );
        let forwarded: std::collections::BTreeMap<_, _> = host.get_envs().collect();
        for name in temp_roots {
            assert_eq!(
                forwarded.get(std::ffi::OsStr::new(name)),
                Some(&Some(host_tmp.as_os_str()))
            );
        }

        // Launch the "daemon" from a process whose TMPDIR is the workload owner.
        let mut daemon = Command::new("/bin/sh");
        configure_daemon_environment(&mut daemon, launch_env(owner.child_env_vars()));

        // End the workload and reclaim its temp owner.
        drop(owner);
        std::fs::remove_dir_all(&owner_dir).expect("reclaim workload temp owner");

        // A job run afterwards still allocates temp storage, and its TMPDIR exists.
        let output = daemon
            .args([
                "-c",
                r#"set -eu
                job=$(mktemp -d)
                rmdir "$job"
                dir="${TMPDIR:-/tmp}"
                test -d "$dir"
                printf '%s' "$dir""#,
            ])
            .output()
            .expect("run job through daemon environment");
        assert!(
            output.status.success(),
            "job failed after workload temp reclaim: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let job_tmp = PathBuf::from(String::from_utf8_lossy(&output.stdout).to_string());
        assert!(job_tmp.is_dir(), "job TMPDIR {job_tmp:?} does not exist");
        assert!(!crate::engine::temp::is_workload_scoped_temp_dir(&job_tmp));
    });
}

const STARTUP_LEASE_OBSERVATIONS: usize = 100;
const STARTUP_LEASE_POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Eq)]
struct StartupLeaseObservation {
    observed_pid: Option<u32>,
    observed_lease_id: Option<String>,
    observed_token: Option<String>,
    observed_running: Option<bool>,
    observed_fresh: Option<bool>,
    observed_reachable: Option<bool>,
    /// Exit status of the spawned `serve` child, when it died before
    /// publishing a work-admitting lease.
    child_exit: Option<String>,
}

/// A launch token is an attempt identity, never a general daemon readiness
/// signal. The spawned process is the daemon itself, but a PID alone can be
/// reused, so the live lease is identified by its unique token.
///
/// `child_exit` reports the spawned child's exit status once it has exited. A
/// child that exited can never publish a lease, so observation stops at once
/// instead of polling out the whole budget (#17445). It is sampled before each
/// status read, so a lease published just before the exit is still observed.
fn observe_startup_lease<ChildExit, ReadStatus, Sleep>(
    mut child_exit: ChildExit,
    startup_token: &str,
    observations: usize,
    mut read_status: ReadStatus,
    mut sleep: Sleep,
) -> Result<std::result::Result<DaemonStartResult, StartupLeaseObservation>>
where
    ChildExit: FnMut() -> Option<String>,
    ReadStatus: FnMut() -> Result<super::DaemonStatus>,
    Sleep: FnMut(),
{
    let mut observed = StartupLeaseObservation {
        observed_pid: None,
        observed_lease_id: None,
        observed_token: None,
        observed_running: None,
        observed_fresh: None,
        observed_reachable: None,
        child_exit: None,
    };
    for attempt in 0..=observations {
        let exited = child_exit();
        let status = read_status()?;
        let admits_work = status.admits_work();
        observed.observed_running = Some(status.running);
        observed.observed_fresh = Some(status.fresh);
        observed.observed_reachable = Some(status.reachable);
        if let Some(state) = status.state {
            if admits_work && state.startup_token == startup_token {
                return Ok(Ok(DaemonStartResult {
                    pid: state.pid,
                    address: state.address,
                    state_path: state.state_path,
                    lease_id: state.lease_id,
                }));
            }
            observed.observed_pid = Some(state.pid);
            observed.observed_lease_id = Some(state.lease_id);
            observed.observed_token =
                (!state.startup_token.is_empty()).then_some(state.startup_token);
        }
        if exited.is_some() {
            observed.child_exit = exited;
            return Ok(Err(observed));
        }
        if attempt < observations {
            sleep();
        }
    }
    Ok(Err(observed))
}

struct StartupAttempt {
    child: crate::child_reaper::ReapingChild,
    token: String,
    state_path: PathBuf,
    armed: bool,
}

impl StartupAttempt {
    fn new(child: std::process::Child, token: &str, state_path: &Path) -> Self {
        Self {
            child: child.into(),
            token: token.to_string(),
            state_path: state_path.to_path_buf(),
            armed: true,
        }
    }

    /// The child's exit status once it has exited; reaps it.
    fn exit_status(&mut self) -> Option<String> {
        self.child
            .try_wait()
            .ok()
            .flatten()
            .map(|status| status.to_string())
    }

    fn cleanup(&mut self) -> Vec<String> {
        self.armed = false;
        let mut evidence = Vec::new();
        // The unreaped Child is exact ownership proof, even before its token
        // is inspectable. Stop and reap it before inspecting the lease; PID-
        // based lease cleanup must not reap it behind the Child handle's back.
        let pid = self.child.id();
        let reaped = self.child.try_wait().and_then(|status| {
            if let Some(status) = status {
                Ok(status)
            } else {
                self.child.kill()?;
                self.child.wait()
            }
        });
        match reaped {
            Ok(status) => evidence.push(format!("reaped owned launcher pid {pid}: {status}")),
            Err(error) => {
                evidence.push(format!("could not reap owned launcher pid {pid}: {error}"))
            }
        }
        match cleanup_startup_lease_at_path(&self.token, &self.state_path) {
            Ok(cleanup) => evidence.extend(cleanup),
            Err(error) => evidence.push(format!("startup cleanup could not complete: {error}")),
        }
        evidence
    }

    fn finish(&mut self, result: Result<DaemonStartResult>) -> Result<DaemonStartResult> {
        match result {
            Ok(result) => {
                self.armed = false;
                Ok(result)
            }
            Err(mut error) => {
                if self.armed {
                    error.details["startup_cleanup"] = serde_json::json!(self.cleanup());
                }
                Err(error)
            }
        }
    }
}

impl Drop for StartupAttempt {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.cleanup();
        }
    }
}

fn cleanup_startup_lease_at_path(startup_token: &str, state_path: &Path) -> Result<Vec<String>> {
    let mut cleanup = Vec::new();
    let state = match super::validate_lease_file(state_path) {
        Ok(validation) => validation.state,
        Err(error) => {
            cleanup.push(format!("startup lease could not be inspected: {error}"));
            None
        }
    };
    if let Some(state) = state.filter(|state| state.startup_token == startup_token) {
        let identity = super::DaemonLeaseIdentity::from_state(&state);
        if !process_is_running(state.pid) {
            super::remove_lease_if_identity_matches(state_path, &identity)?;
            cleanup.push(format!(
                "startup cleanup observed an exit race and removed the stale token lease for pid {}",
                state.pid
            ));
        } else if pid_has_ownership_token(state.pid, DAEMON_STARTUP_TOKEN_ENV, startup_token)? {
            match terminate_token_owned_startup_process(state.pid, startup_token) {
                Ok(StartupCleanupOutcome::Terminated(signal)) => {
                    super::remove_lease_if_identity_matches(state_path, &identity)?;
                    cleanup.push(format!(
                        "terminated token-owned daemon pid {} with {signal}",
                        state.pid
                    ));
                }
                Ok(StartupCleanupOutcome::ExitedBeforeEscalation) => cleanup.push(format!(
                    "startup cleanup observed an exit race for daemon pid {}; no SIGKILL sent",
                    state.pid
                )),
                Ok(StartupCleanupOutcome::OwnershipLost) => cleanup.push(format!(
                    "did not signal daemon pid {} after live token ownership was lost",
                    state.pid
                )),
                Err(error) => cleanup.push(format!(
                    "retained lease for pid {} after cleanup race: {error}",
                    state.pid
                )),
            }
        } else {
            cleanup.push(format!(
                "retained lease for pid {} because live token ownership could not be proven",
                state.pid
            ));
        }
    }
    Ok(cleanup)
}

fn terminate_token_owned_startup_process(
    pid: u32,
    startup_token: &str,
) -> Result<StartupCleanupOutcome> {
    terminate_token_owned_startup_process_with_outcome(
        pid,
        startup_token,
        super::FORCE_STOP_WAIT,
        |pid, token| pid_has_ownership_token(pid, DAEMON_STARTUP_TOKEN_ENV, token),
        process_is_running,
        signal_pid,
        wait_for_pid_exit,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupCleanupOutcome {
    Terminated(&'static str),
    ExitedBeforeEscalation,
    OwnershipLost,
}

fn terminate_token_owned_startup_process_with_outcome<Owns, IsRunning, Signal, Wait>(
    pid: u32,
    startup_token: &str,
    timeout: Duration,
    mut owns_token: Owns,
    mut is_running: IsRunning,
    mut signal: Signal,
    mut wait_for_exit: Wait,
) -> Result<StartupCleanupOutcome>
where
    Owns: FnMut(u32, &str) -> Result<bool>,
    IsRunning: FnMut(u32) -> bool,
    Signal: FnMut(u32, libc::c_int) -> Result<()>,
    Wait: FnMut(u32, Duration) -> bool,
{
    if !owns_token(pid, startup_token)? {
        return Err(Error::validation_invalid_argument(
            "daemon_startup_cleanup",
            format!("process {pid} no longer owns the daemon startup token"),
            Some(pid.to_string()),
            None,
        ));
    }

    signal(pid, SIGNAL_TERMINATE)?;
    if wait_for_exit(pid, timeout) {
        return Ok(StartupCleanupOutcome::Terminated("SIGTERM"));
    }

    // A process can exit after the grace-window observation, or the PID can be
    // reused before the second ownership check. Only a still-live, still-owned
    // process may receive SIGKILL.
    if !is_running(pid) {
        return Ok(StartupCleanupOutcome::ExitedBeforeEscalation);
    }
    if !owns_token(pid, startup_token)? {
        return Ok(StartupCleanupOutcome::OwnershipLost);
    }

    signal(pid, SIGNAL_KILL)?;
    if wait_for_exit(pid, timeout) {
        Ok(StartupCleanupOutcome::Terminated("SIGKILL"))
    } else {
        Err(Error::internal_unexpected(format!(
            "startup process {pid} survived bounded SIGTERM-to-SIGKILL escalation"
        )))
    }
}

#[cfg(test)]
fn terminate_token_owned_startup_process_with_operations<Owns, Signal, Wait>(
    pid: u32,
    startup_token: &str,
    timeout: Duration,
    mut owns_token: Owns,
    mut signal: Signal,
    mut wait_for_exit: Wait,
) -> Result<&'static str>
where
    Owns: FnMut(u32, &str) -> Result<bool>,
    Signal: FnMut(u32, libc::c_int) -> Result<()>,
    Wait: FnMut(u32, Duration) -> bool,
{
    match terminate_token_owned_startup_process_with_outcome(
        pid,
        startup_token,
        timeout,
        &mut owns_token,
        |_| true,
        &mut signal,
        &mut wait_for_exit,
    )? {
        StartupCleanupOutcome::Terminated(signal) => Ok(signal),
        StartupCleanupOutcome::ExitedBeforeEscalation => Err(Error::validation_invalid_argument(
            "daemon_startup_cleanup",
            format!("process {pid} exited before SIGKILL escalation"),
            Some(pid.to_string()),
            None,
        )),
        StartupCleanupOutcome::OwnershipLost => Err(Error::validation_invalid_argument(
            "daemon_startup_cleanup",
            format!(
                "process {pid} lost daemon startup-token ownership before SIGKILL; refusing to signal"
            ),
            Some(pid.to_string()),
            None,
        )),
    }
}

/// Build the timeout report from what startup observation actually saw.
///
/// `observe_startup_lease` admits on the startup token, so the common cause of
/// a timeout is the daemon never becoming work-admitting (`running && fresh &&
/// reachable`) — usually because the process exited. A token or PID mismatch is
/// asserted only when one was actually observed. `daemon_log` is the bounded,
/// redacted tail of what this launch wrote to `daemon.log`.
fn startup_timeout_error(
    pid: u32,
    startup_token: &str,
    observation: StartupLeaseObservation,
    cleanup: Vec<String>,
    daemon_log: Option<String>,
) -> Error {
    let token_mismatch = observation
        .observed_token
        .as_deref()
        .is_some_and(|token| token != startup_token);
    let mut failed = Vec::new();
    // An exited child explains every other failed condition: nothing is
    // running, so nothing is fresh or reachable either.
    let exited = observation
        .child_exit
        .as_deref()
        .map(|status| format!("the daemon process exited before publishing its lease ({status})"));
    if let Some(exited) = &exited {
        failed.push(exited.as_str());
    }
    if exited.is_none() && observation.observed_running == Some(false) {
        failed.push("the daemon process was not running");
    }
    if exited.is_none() && observation.observed_fresh == Some(false) {
        failed.push("the daemon binary was stale (did not match this Homeboy build)");
    }
    if exited.is_none() && observation.observed_reachable == Some(false) {
        failed.push("the daemon API was not reachable");
    }
    if token_mismatch {
        failed.push("the lease was held under a different startup token");
    }
    let breakdown = if failed.is_empty() {
        "the live daemon lease never matched this startup attempt".to_string()
    } else {
        failed.join("; ")
    };
    let mut error = Error::internal_unexpected(format!(
        "daemon startup did not reach a work-admitting lease before timeout: {breakdown}"
    ))
    .with_hint("The daemon startup never reached the live, fresh, and reachable state required to accept work. Retry the Lab Cook; provider budget was not consumed.".to_string());
    error.details = serde_json::json!({
        "classification": "terminal_pre_provider_startup",
        "admission": {
            "running": observation.observed_running,
            "fresh": observation.observed_fresh,
            "reachable": observation.observed_reachable,
            "startup_token_mismatch": token_mismatch,
        },
        "child_exit": observation.child_exit,
        "daemon_log": daemon_log,
        "expected": { "pid": pid, "startup_token": startup_token },
        "observed": {
            "pid": observation.observed_pid,
            "lease_id": observation.observed_lease_id,
            "startup_token": observation.observed_token,
        },
        "cleanup": cleanup,
        "managed_recovery_actions": 1,
        "provider_budget_consumed": false,
        "safe_next_action": "Retry the same Lab Cook. Inspect `homeboy daemon status` if the failure repeats.",
    });
    error
}

fn can_recover_startup_attempt(
    allow_retry: bool,
    startup_token: &str,
    observation: &StartupLeaseObservation,
    cleanup_evidence: &[String],
) -> bool {
    allow_retry
        && observation
            .observed_token
            .as_deref()
            .is_none_or(|token| token == startup_token)
        && !cleanup_evidence
            .iter()
            .any(|entry| entry.contains("could not be proven"))
}

fn spawn_and_wait_for_lease_attempt(
    addr: &str,
    startup_token: &str,
    idle_timeout: u64,
    allow_retry: bool,
    mut cleanup_evidence: Vec<String>,
) -> Result<DaemonStartResult> {
    let state_path = crate::paths::daemon_state_file()?;
    let state_dir = state_path.parent().expect("daemon state parent");
    // `serve` records its startup path as the binary to relaunch after an
    // upgrade replaces it, so launch from this process's recorded startup path.
    let exe = super::lifetime::launchable_executable().map_err(|e| {
        Error::internal_io(
            e.to_string(),
            Some("resolve current executable".to_string()),
        )
    })?;
    let (log, daemon_log) = DaemonLog::open(state_dir)?;
    let log_stderr = log.try_clone().map_err(|e| {
        Error::internal_io(
            e.to_string(),
            Some(format!("open {}", daemon_log.path.display())),
        )
    })?;
    // Recheck at the actual spawn boundary, including startup retries.
    super::service_manager::refuse_managed_spawn()?;
    let user_manager = user_manager_runtime_dir();
    let mut command = daemon_command(exe, user_manager.is_some());
    configure_daemon_environment(&mut command, std::env::vars_os());
    if let Some(runtime_dir) = &user_manager {
        command.env("XDG_RUNTIME_DIR", runtime_dir);
    }
    // The spawned process is the daemon itself: its PID is the lease PID. The
    // startup token in argv is the portable, exact ownership proof used when a
    // platform cannot inspect a process environment.
    command
        .args([
            "daemon",
            "serve",
            "--addr",
            addr,
            "--startup-token",
            startup_token,
            "--state-dir",
        ])
        .arg(state_dir)
        .env(DAEMON_STARTUP_TOKEN_ENV, startup_token)
        .env(super::lifetime::IDLE_TIMEOUT_ENV, idle_timeout.to_string())
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(log_stderr);
    // A service manager's variables leak into this launcher when it runs under
    // a unit. Once the launcher exits the detached daemon is reparented, which
    // can be to that manager; it must still never read as service-managed.
    for name in super::service_manager::DaemonServiceManager::ENV_VARS {
        command.env_remove(name);
    }
    super::lifetime::LauncherIdentity::configure(&mut command);
    detach_from_launcher_session(&mut command);
    let child = command
        .spawn()
        .map_err(|e| Error::internal_io(e.to_string(), Some("spawn daemon".to_string())))?;
    let pid = child.id();
    let mut attempt = StartupAttempt::new(child, startup_token, &state_path);
    let result = (|| {
        let observed = observe_startup_lease(
            || attempt.exit_status(),
            startup_token,
            STARTUP_LEASE_OBSERVATIONS,
            || super::read_status_for_state_path(state_path.clone()),
            || thread::sleep(STARTUP_LEASE_POLL),
        )?;
        match observed {
            Ok(result) => Ok(result),
            Err(observation) => {
                // Cleanup is evidence about the failed attempt, not a replacement
                // for the startup failure that caused this control path.
                let cleanup = attempt.cleanup();
                cleanup_evidence.extend(cleanup);
                if can_recover_startup_attempt(
                    allow_retry,
                    startup_token,
                    &observation,
                    &cleanup_evidence,
                ) {
                    // The token is the durable admission identity for this
                    // startup. A bounded recovery restarts only the same proven
                    // attempt, so receipt replay and concurrent callers can never
                    // mistake a replacement for a second daemon.
                    return spawn_and_wait_for_lease_attempt(
                        addr,
                        startup_token,
                        idle_timeout,
                        false,
                        cleanup_evidence,
                    );
                }
                Err(startup_timeout_error(
                    pid,
                    startup_token,
                    observation,
                    cleanup_evidence,
                    daemon_log.tail(),
                ))
            }
        }
    })();
    attempt.finish(result)
}

/// File in the state directory that receives the detached daemon's stdout and
/// stderr, appended across launches.
pub(super) const DAEMON_LOG_FILE: &str = "daemon.log";
/// `daemon.log` is not rotated; a launch truncates it once it exceeds this.
const DAEMON_LOG_TRUNCATE_BYTES: u64 = 4 * 1024 * 1024;
/// How far back from its end startup diagnostics read `daemon.log`.
const DAEMON_LOG_TAIL_READ_BYTES: u64 = 64 * 1024;

/// The part of `daemon.log` written by one launch.
struct DaemonLog {
    path: PathBuf,
    start: u64,
}

impl DaemonLog {
    /// Open `daemon.log` for appending, truncating it first when it has grown
    /// past [`DAEMON_LOG_TRUNCATE_BYTES`].
    fn open(state_dir: &Path) -> Result<(std::fs::File, Self)> {
        let path = state_dir.join(DAEMON_LOG_FILE);
        let io_error = |error: std::io::Error| {
            Error::internal_io(error.to_string(), Some(format!("open {}", path.display())))
        };
        std::fs::create_dir_all(state_dir).map_err(io_error)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(io_error)?;
        let mut start = file.metadata().map_err(io_error)?.len();
        if start > DAEMON_LOG_TRUNCATE_BYTES {
            file.set_len(0).map_err(io_error)?;
            start = 0;
        }
        Ok((file, Self { path, start }))
    }

    /// Bounded, redacted tail of what this launch wrote, or `None` when it
    /// wrote nothing readable.
    fn tail(&self) -> Option<String> {
        use std::io::{BufRead, Seek};
        let mut file = std::fs::File::open(&self.path).ok()?;
        let end = file.metadata().ok()?.len();
        let from = self
            .start
            .max(end.saturating_sub(DAEMON_LOG_TAIL_READ_BYTES));
        if from >= end {
            return None;
        }
        file.seek(std::io::SeekFrom::Start(from)).ok()?;
        let mut reader = std::io::BufReader::new(file.take(end - from));
        if from > self.start {
            // The read began inside a record; its key may be cut off, so the
            // record cannot be redacted reliably. Drop it.
            reader.read_until(b'\n', &mut Vec::new()).ok()?;
        }
        bounded_redacted_reader(reader)
    }
}

/// Keep the daemon and its workload children alive when a transient launcher
/// connection, such as direct SSH, disconnects.
/// The daemon's launch command. A daemon the CLI starts would otherwise stay
/// in the caller's cgroup (an SSH session scope, a terminal), where it cannot
/// give its jobs kernel-enforced cgroups. With a systemd user manager it starts
/// in its own delegated scope instead; `--scope` execs the daemon in place, so
/// the spawned PID stays the lease PID (#18449).
fn daemon_command(exe: PathBuf, user_manager: bool) -> Command {
    if keeps_test_process_group() || !user_manager {
        return Command::new(exe);
    }
    let mut command = Command::new("systemd-run");
    command
        .args(["--user", "--scope", "--quiet", "--collect"])
        .args(["--property=Delegate=yes", "--"])
        .arg(exe);
    command
}

fn keeps_test_process_group() -> bool {
    cfg!(debug_assertions) && std::env::var_os(TEST_KEEP_DAEMON_IN_PROCESS_GROUP_ENV).is_some()
}

/// The runtime directory of this user's systemd manager, when one is
/// reachable. Callers with a scrubbed environment (a workflow step that admits
/// only `HOME` and `PATH`, cron) have no `XDG_RUNTIME_DIR`, yet the manager is
/// still at its fixed per-user path; without this fallback their daemon would
/// start inside the caller's own cgroup and die with it.
fn user_manager_runtime_dir() -> Option<PathBuf> {
    if !cfg!(target_os = "linux")
        || !std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| dir.join("systemd-run").is_file())
        })
    {
        return None;
    }
    // SAFETY: getuid cannot fail.
    let per_user = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
    reachable_user_manager(
        std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
        per_user,
    )
}

fn reachable_user_manager(inherited: Option<PathBuf>, per_user: PathBuf) -> Option<PathBuf> {
    inherited
        .into_iter()
        .chain([per_user])
        .find(|dir| dir.join("systemd/private").exists())
}

fn detach_from_launcher_session(command: &mut Command) {
    // The hermetic Cargo runner owns the test binary's process group and reaps
    // it on cancellation. Test daemons must remain in that group; a `setsid`
    // here would reparent a cancelled fixture to PID 1 and leak it forever.
    // The value names that group; rejoin it rather than staying in the
    // launching CLI's own group, which its test harness reaps when the CLI
    // exits (#17387).
    if cfg!(debug_assertions) {
        if let Some(group) = std::env::var_os(TEST_KEEP_DAEMON_IN_PROCESS_GROUP_ENV) {
            join_test_runner_process_group(command, &group);
            return;
        }
    }
    crate::process::detach_from_caller_session(command);
}

#[cfg(unix)]
fn join_test_runner_process_group(command: &mut Command, group: &std::ffi::OsStr) {
    use std::os::unix::process::CommandExt;
    if group == TEST_KEEP_DAEMON_IN_LAUNCHER_GROUP {
        return;
    }
    let group = group
        .to_str()
        .and_then(|group| group.parse::<libc::pid_t>().ok())
        .filter(|group| *group > 0)
        .unwrap_or_else(|| panic!("invalid test daemon process group {group:?}"));
    // SAFETY: `pre_exec` runs in the forked child immediately before exec;
    // `setpgid` only moves that child and reports failure through errno.
    unsafe {
        command.pre_exec(move || {
            if libc::setpgid(0, group) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn join_test_runner_process_group(_command: &mut Command, _group: &std::ffi::OsStr) {}

/// Resolve the daemon base URL, falling back to the running daemon's address.
fn resolve_daemon_url(daemon_url: Option<String>) -> Result<String> {
    if let Some(url) = daemon_url.filter(|url| !url.trim().is_empty()) {
        return Ok(url);
    }
    if let Some(daemon) = resolve_client_peer(super::store_peers::store_peers)? {
        return Ok(format!("http://{}", daemon.address));
    }
    let status = read_status()?;
    let admits_work = status.admits_work();
    let Some(state) = status.state.filter(|_| admits_work) else {
        return Err(Error::validation_invalid_argument(
            "daemon-url",
            "daemon is not running; pass --daemon-url or start it with `homeboy daemon ensure-running`",
            None,
            None,
        ));
    };
    Ok(format!("http://{}", state.address))
}

/// Build the encoded daemon byte-endpoint URL for a given run/artifact pair.
pub fn artifact_content_url(daemon_url: &str, run_id: &str, artifact_id: &str) -> Result<String> {
    let mut base = reqwest::Url::parse(daemon_url).map_err(|e| {
        Error::validation_invalid_argument(
            "daemon-url",
            e.to_string(),
            Some(daemon_url.to_string()),
            None,
        )
    })?;
    base.set_path(&format!(
        "/runs/{}/artifacts/{}/content",
        encode_uri_component(run_id),
        encode_uri_component(artifact_id)
    ));
    base.set_query(None);
    Ok(base.to_string())
}

/// Fetch artifact bytes through the local daemon byte endpoint and persist them.
///
/// Resolves the daemon URL, downloads the content, ensures the parent directory
/// exists, and writes the bytes to `output`. Returns metadata describing the
/// download for the caller to render.
pub fn fetch_artifact_to_path(
    run_id: &str,
    artifact_id: &str,
    daemon_url: Option<String>,
    output: Option<PathBuf>,
) -> Result<ArtifactFetchOutcome> {
    let daemon_url = resolve_daemon_url(daemon_url)?;
    let content_url = artifact_content_url(&daemon_url, run_id, artifact_id)?;
    let output_path = output.unwrap_or_else(|| default_artifact_output_path(artifact_id));

    let response = reqwest::blocking::get(&content_url).map_err(reqwest_error)?;
    let status = response.status();
    let headers = response.headers().clone();
    if !status.is_success() {
        let body = response.text().unwrap_or_default();
        return Err(Error::validation_invalid_argument(
            "artifact_id",
            format!(
                "daemon artifact fetch failed with HTTP {}: {}",
                status.as_u16(),
                body
            ),
            Some(artifact_id.to_string()),
            None,
        ));
    }

    let bytes = response.bytes().map_err(reqwest_error)?;
    if let Some(parent) = output_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            Error::internal_io(e.to_string(), Some(format!("create {}", parent.display())))
        })?;
    }
    std::fs::write(&output_path, &bytes).map_err(|e| {
        Error::internal_io(
            e.to_string(),
            Some(format!("write {}", output_path.display())),
        )
    })?;

    Ok(ArtifactFetchOutcome {
        daemon_url,
        content_url,
        output_path,
        content_type: header_value(&headers, reqwest::header::CONTENT_TYPE.as_str()),
        size_bytes: bytes.len() as u64,
        sha256: header_value(&headers, "x-homeboy-artifact-sha256"),
    })
}

fn default_artifact_output_path(artifact_id: &str) -> PathBuf {
    artifact_id
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("artifact.bin"))
}

#[cfg(test)]
mod termination_tests {
    use super::*;

    /// A launcher whose environment lost `XDG_RUNTIME_DIR` still starts its
    /// daemon under the user manager, so the daemon outlives the launcher's
    /// cgroup (a workflow step's cgroup is stopped when the step ends).
    #[test]
    fn user_manager_is_found_without_an_inherited_runtime_dir() {
        let manager = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(manager.path().join("systemd")).unwrap();
        std::fs::write(manager.path().join("systemd/private"), "").unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let manager = manager.path().to_path_buf();
        for (inherited, per_user, expected) in [
            (None, manager.clone(), Some(manager.clone())),
            (
                Some(elsewhere.path().into()),
                manager.clone(),
                Some(manager.clone()),
            ),
            (
                Some(manager.clone()),
                elsewhere.path().into(),
                Some(manager.clone()),
            ),
            (None, elsewhere.path().into(), None),
        ] {
            assert_eq!(reachable_user_manager(inherited, per_user), expected);
        }
    }

    #[test]
    fn starting_owner_is_polled_until_its_lease_is_ready() {
        crate::test_support::with_isolated_home(|_| {
            let ready = ready_status();
            let mut starting = ready.clone();
            starting.reachable = false;
            starting.state = None;
            let mut statuses = VecDeque::from([starting, ready]);
            let mut sleeps = 0;
            let result = start_or_return_live_with_operations(
                || Ok(statuses.pop_front().expect("bounded status reads")),
                || Ok(None::<()>),
                || panic!("must not stop the starting owner"),
                || panic!("must not spawn beside the starting owner"),
                || sleeps += 1,
                2,
            )
            .unwrap();
            assert_eq!(result.lease_id, "test-lease");
            assert_eq!(sleeps, 1);
        });
    }

    #[test]
    fn managed_restart_gap_waits_for_replacement_without_spawning() {
        crate::test_support::with_isolated_home(|_| {
            let mut ready = ready_status();
            ready.state.as_mut().unwrap().service_manager =
                Some(super::super::DaemonServiceManager::Systemd);
            let mut stopped = ready.clone();
            stopped.running = false;
            stopped.reachable = false;
            let mut statuses = VecDeque::from([stopped, ready]);
            let result = start_or_return_live_with_operations(
                || Ok(statuses.pop_front().unwrap()),
                || -> Result<Option<()>> { panic!("must defer to manager even with free lock") },
                || panic!("must not clean up managed lease"),
                || panic!("must not spawn beside manager"),
                || {},
                1,
            )
            .unwrap();
            assert_eq!(result.lease_id, "test-lease");
        });
    }

    #[test]
    fn unreachable_owner_times_out_without_spawning() {
        crate::test_support::with_isolated_home(|_| {
            let mut status = ready_status();
            status.reachable = false;
            let mut sleeps = 0;
            let result = start_or_return_live_with_operations(
                || Ok(status.clone()),
                || Ok(None::<()>),
                || panic!("must not stop the live owner"),
                || panic!("must not spawn beside the live owner"),
                || sleeps += 1,
                3,
            );
            assert!(result.unwrap_err().to_string().contains("owner lock"));
            assert_eq!(sleeps, 3);
        });
    }

    fn ready_status() -> super::super::DaemonStatus {
        let mut status = read_status().unwrap();
        status.running = true;
        status.reachable = true;
        status.fresh = true;
        status.state = Some(super::super::DaemonState {
            schema: super::super::DAEMON_LEASE_SCHEMA.to_string(),
            lease_id: "test-lease".into(),
            startup_token: "test-token".into(),
            address: "127.0.0.1:0".into(),
            pid: 0,
            state_path: String::new(),
            started_at: String::new(),
            last_seen_at: String::new(),
            build_identity: crate::build_identity::current(),
            lab_contract_version: homeboy_lab_contract::LAB_CONTRACT_VERSION,
            executable: Default::default(),
            runtime_paths: super::super::DaemonRuntimeSnapshot {
                pressure: None,
                pressure_thresholds: Default::default(),
                loaded_at: String::new(),
                paths: Vec::new(),
            },
            service_manager: None,
        });
        status
    }

    #[test]
    fn submitting_cli_build_selects_reuse_or_restart() {
        crate::test_support::with_isolated_home(|_| {
            let mut status = ready_status();
            for (different_build, same_executable, active_jobs, expected) in [
                (false, true, 0, None),
                (true, true, 0, Some("restart")),
                (true, true, 2, Some("restart")),
                // A development binary elsewhere never restarts the shared daemon.
                (true, false, 0, None),
            ] {
                status.state.as_mut().unwrap().executable = if same_executable {
                    super::super::ExecutableIdentity::of(&std::env::current_exe().unwrap()).unwrap()
                } else {
                    Default::default()
                };
                status.state.as_mut().unwrap().build_identity = crate::build_identity::current();
                if different_build {
                    status.state.as_mut().unwrap().build_identity.display = "older build".into();
                }
                status.freshness.active_jobs = active_jobs;
                let action = stale_daemon_action(&status);
                let observed = action.map(|action| match action {
                    StaleDaemonAction::RestartInPlace(_) => "restart",
                    StaleDaemonAction::RestartServiceManaged(_) => "service restart",
                });
                assert_eq!(
                    observed, expected,
                    "different_build={different_build}, same_executable={same_executable}, active_jobs={active_jobs}"
                );
            }
        });
    }

    /// A client from before an upgrade never restarts the upgraded daemon over
    /// the build difference; a daemon from before it is always replaced (#20997).
    #[cfg(unix)]
    #[test]
    fn only_a_replaced_daemon_or_an_installed_client_restarts_over_a_build() {
        crate::test_support::with_isolated_home(|home| {
            let installed = home.path().join("homeboy");
            std::fs::write(&installed, b"old build").unwrap();
            let old = super::super::ExecutableIdentity::of(&installed).unwrap();
            let staged = home.path().join("homeboy.new");
            std::fs::write(&staged, b"new build").unwrap();
            std::fs::rename(&staged, &installed).unwrap();
            let new = super::super::ExecutableIdentity::of(&installed).unwrap();

            for (client_replaced, daemon_replaced, builds_equal, restarts) in [
                (false, false, true, false),
                (false, false, false, true),
                (false, true, true, true),
                (false, true, false, true),
                (true, false, true, false),
                // Old client, current daemon.
                (true, false, false, false),
                (true, true, true, true),
                (true, true, false, true),
            ] {
                let case = format!(
                    "client_replaced={client_replaced}, daemon_replaced={daemon_replaced}, builds_equal={builds_equal}"
                );
                let identity = |replaced| if replaced { &old } else { &new };
                let client = identity(client_replaced);
                let mut status = ready_status();
                let state = status.state.as_mut().unwrap();
                state.executable = identity(daemon_replaced).clone();
                if !builds_equal {
                    state.build_identity.display = "other build".into();
                }
                let action = stale_daemon_action_with(&status, |status| {
                    controller_build_differs_from(client, status)
                });
                let expected = restarts.then_some(StaleDaemonAction::RestartInPlace("test-lease"));
                assert_eq!(action, expected, "{case}");
            }

            // The exact-build path refuses too, whether or not the current
            // daemon is compatible, and leaves it serving.
            for fresh in [true, false] {
                let mut status = ready_status();
                status.fresh = fresh;
                let state = status.state.as_mut().unwrap();
                state.executable = new.clone();
                state.build_identity.display = "other build".into();
                let error = ensure_running_current_build_with(
                    &old,
                    || panic!("must not ensure over the current daemon"),
                    || Ok(status.clone()),
                    |_| panic!("must not stop the current daemon"),
                )
                .unwrap_err();
                assert_eq!(error.code, crate::error::ErrorCode::DaemonStaleCapability);
                assert_eq!(error.details["daemon_version"], "other build");
                assert!(!error.hints.is_empty());
            }
        });
    }

    /// An overlong record is discarded whole and marked, never retained as
    /// an unredacted suffix.
    #[test]
    fn termination_output_reader_retains_only_a_bounded_redacted_tail() {
        let mut bytes = vec![b'x'; 8 * 1024 * 1024];
        bytes.extend_from_slice(b"\ntoken=super-secret\nfinal diagnostic");
        let output = bounded_redacted_reader(std::io::Cursor::new(bytes)).expect("output");
        assert!(output.contains("[REDACTED]"));
        assert!(output.contains("[truncated]"));
        assert!(output.contains("final diagnostic"));
        assert!(output.len() < 4_200);
    }

    #[test]
    fn output_reader_redacts_a_secret_split_across_read_boundaries() {
        struct ChunkedReader {
            bytes: Vec<u8>,
            offset: usize,
        }

        impl Read for ChunkedReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if self.offset == self.bytes.len() {
                    return Ok(0);
                }
                let count = 3.min(self.bytes.len() - self.offset).min(buffer.len());
                buffer[..count].copy_from_slice(&self.bytes[self.offset..self.offset + count]);
                self.offset += count;
                Ok(count)
            }
        }

        let output = bounded_redacted_reader(ChunkedReader {
            bytes: b"before token=boundary-secret after\n".to_vec(),
            offset: 0,
        })
        .expect("output");

        assert!(output.contains("token=[REDACTED]"));
        assert!(!output.contains("boundary-secret"));
    }

    #[cfg(unix)]
    #[test]
    fn output_reader_drains_sustained_os_pipe_output_with_a_bounded_tail() {
        let mut child = Command::new("sh")
            .args([
                "-c",
                "i=0; while [ $i -lt 8192 ]; do printf 'diagnostic-%s\\n' \"$i\"; i=$((i + 1)); done; printf 'token=pipe-secret\\n'",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .expect("output fixture");
        let output =
            bounded_redacted_reader(child.stdout.take().expect("fixture stdout")).expect("output");
        assert!(child.wait().expect("reap fixture").success());
        assert!(output.contains("token=[REDACTED]"));
        assert!(!output.contains("pipe-secret"));
        assert!(output.len() <= 4096);
    }

    #[test]
    fn output_reader_preserves_bounded_read_failure_diagnostics() {
        struct FailingReader;

        impl Read for FailingReader {
            fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("token=read-secret"))
            }
        }

        let output = bounded_redacted_reader(FailingReader).expect("diagnostic");
        assert!(output.contains("output read failed"));
        assert!(!output.contains("read-secret"));
    }

    #[test]
    fn daemon_log_tail_reads_only_this_launch_and_redacts_it() {
        let dir = tempfile::tempdir().expect("state dir");
        std::fs::write(
            dir.path().join(DAEMON_LOG_FILE),
            b"token=previous-launch-secret\n",
        )
        .expect("prior log");
        let (mut log, daemon_log) = DaemonLog::open(dir.path()).expect("open log");
        assert_eq!(
            daemon_log.tail(),
            None,
            "a launch that wrote nothing has no tail"
        );
        std::io::Write::write_all(&mut log, b"error: bind failed token=launch-secret\n")
            .expect("write log");

        let tail = daemon_log.tail().expect("tail");
        assert!(tail.contains("error: bind failed"));
        assert!(tail.contains("token=[REDACTED]"));
        assert!(!tail.contains("secret"));
    }

    #[test]
    fn daemon_log_tail_drops_a_record_cut_by_its_read_window() {
        let dir = tempfile::tempdir().expect("state dir");
        let (mut log, daemon_log) = DaemonLog::open(dir.path()).expect("open log");
        let mut bytes = b"token=".to_vec();
        bytes.extend(std::iter::repeat_n(
            b'x',
            DAEMON_LOG_TAIL_READ_BYTES as usize,
        ));
        bytes.extend_from_slice(b"\nfinal diagnostic\n");
        std::io::Write::write_all(&mut log, &bytes).expect("write log");

        let tail = daemon_log.tail().expect("tail");
        assert!(tail.contains("final diagnostic"));
        assert!(!tail.contains("xxx"), "a record without its key is dropped");
    }

    #[test]
    fn daemon_log_is_truncated_at_launch_once_it_exceeds_its_bound() {
        let dir = tempfile::tempdir().expect("state dir");
        let path = dir.path().join(DAEMON_LOG_FILE);
        std::fs::write(&path, vec![b'x'; DAEMON_LOG_TRUNCATE_BYTES as usize]).expect("log");
        DaemonLog::open(dir.path()).expect("open bounded log");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            DAEMON_LOG_TRUNCATE_BYTES,
            "a log at its bound is kept"
        );
        std::fs::write(&path, vec![b'x'; DAEMON_LOG_TRUNCATE_BYTES as usize + 1]).expect("log");
        let (_, daemon_log) = DaemonLog::open(dir.path()).expect("open oversized log");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        assert_eq!(daemon_log.start, 0);
    }
}

fn header_value(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn reqwest_error(error: reqwest::Error) -> Error {
    Error::internal_io(error.to_string(), Some("fetch daemon artifact".to_string()))
}

#[cfg(test)]
#[path = "../../../../tests/core/daemon/control_test.rs"]
mod control_test;
