//! Daemon stop / lease-stop orchestration.
//!
//! Public stop entry points (`stop`, `stop_with_force`, `stop_for_lease`,
//! `force_stop_for_lease`) plus their unlocked/lease-scoped internals and the
//! active-job stop-guard. Extracted from the `daemon` god file. `use super::*`
//! inherits the parent module's state types, lock, and persistence helpers.

use super::*;
use crate::process::{signal_pid, wait_for_pid_exit, SIGNAL_KILL, SIGNAL_TERMINATE};

const TERM_GRACE: Duration = Duration::from_secs(2);
const KILL_GRACE: Duration = Duration::from_secs(2);

pub fn stop() -> Result<DaemonStopResult> {
    stop_with_force(false)
}

/// Stop a daemon only after preserving its active durable work, unless the
/// caller supplied an explicit destructive force request.
pub fn stop_with_force(force: bool) -> Result<DaemonStopResult> {
    let _lock = acquire_daemon_operation_lock()?;
    let _admission_fence = acquire_daemon_job_admission_fence()?;
    stop_unlocked_with_force(force)
}

pub fn stop_for_lease(expected_lease_id: &str) -> Result<DaemonStopResult> {
    // A live foreground `daemon serve` (for example under systemd) records no
    // startup token, so the PID-signalling path below refuses it. Ask it to
    // stop itself over its local API instead; it drains, writes clean-stop
    // evidence, and releases this exact lease (#15436). Done before taking the
    // lifecycle lock, which the daemon's own stop handling may need.
    if let Some(state) = tokenless_live_lease(expected_lease_id)? {
        return request_foreground_lifecycle_stop(&state);
    }
    stop_with_force_for_lease(expected_lease_id, false)
}

/// The persisted lease, when it is `expected_lease_id`, belongs to a running
/// and reachable daemon, and has no startup token.
fn tokenless_live_lease(expected_lease_id: &str) -> Result<Option<DaemonState>> {
    let path = crate::paths::daemon_state_file()?;
    let validation = validate_lease_file(&path)?;
    Ok(validation.state.filter(|state| {
        validation.running
            && validation.reachable
            && state.lease_id == expected_lease_id
            && state.startup_token.is_empty()
    }))
}

/// Stop a tokenless, reachable foreground daemon by asking it to stop itself,
/// then wait (bounded) for its process to exit.
fn request_foreground_lifecycle_stop(state: &DaemonState) -> Result<DaemonStopResult> {
    let url = format!("http://{}/lifecycle/stop", state.address);
    let response = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .and_then(|client| {
            client
                .post(&url)
                .json(&serde_json::json!({ "lease_id": state.lease_id, "force": false }))
                .send()
        })
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("request foreground daemon stop at {url}")),
            )
        })?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().unwrap_or_default();
        return Err(Error::validation_invalid_argument(
            "daemon_lease",
            format!("foreground daemon refused lifecycle stop ({status}): {body}"),
            Some(state.lease_id.clone()),
            None,
        ));
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while process_is_running(state.pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if process_is_running(state.pid) {
        return Err(Error::internal_unexpected(format!(
            "foreground daemon pid {} accepted lifecycle stop but did not exit within 30s",
            state.pid
        )));
    }
    Ok(DaemonStopResult {
        stopped: true,
        already_absent: false,
        pid: Some(state.pid),
        state_path: state.state_path.clone(),
        termination_evidence: read_termination_evidence().ok().flatten(),
    })
}

/// Terminate a stale or unreachable daemon directly from its persisted lease.
/// This deliberately does not use the daemon HTTP lifecycle endpoint.
pub fn force_stop_for_lease(expected_lease_id: &str) -> Result<DaemonStopResult> {
    let _lock = acquire_daemon_operation_lock()?;
    let _admission_fence = acquire_daemon_job_admission_fence()?;
    force_stop_for_lease_unlocked(expected_lease_id)
}

fn force_stop_for_lease_unlocked(expected_lease_id: &str) -> Result<DaemonStopResult> {
    let path = crate::paths::daemon_state_file()?;
    let state_path_display = path.display().to_string();
    let validation = validate_lease_file(&path)?;
    if validation.invalid_pid.is_some()
        || (validation.state.is_none() && validation.stale_reason.is_some() && path.exists())
    {
        return Err(corrupt_daemon_lease_error(&path, validation.stale_reason));
    }
    let Some(state) = validation.state else {
        return reconcile_absent_lease_stop(state_path_display);
    };
    if state.lease_id != expected_lease_id {
        return Err(Error::validation_invalid_argument(
            "lease_id",
            format!(
                "forced daemon stop expected lease `{expected_lease_id}` but persisted live lease is `{}`; refusing to signal",
                state.lease_id
            ),
            Some(expected_lease_id.to_string()),
            None,
        ));
    }
    if state.startup_token.is_empty() {
        if state.service_manager.is_some() {
            return stop_service_managed_daemon(&state, state_path_display);
        }
        return Err(Error::validation_invalid_argument(
            "daemon_lease",
            format!(
                "daemon lease at {} does not contain a startup token; refusing to signal pid {}",
                path.display(),
                state.pid
            ),
            Some(path.display().to_string()),
            None,
        ));
    }
    let identity = DaemonLeaseIdentity::from_state(&state);
    let current_state = read_lease_if_identity_matches(&path, &identity)?;
    if current_state.pid != state.pid {
        return Err(Error::internal_unexpected(format!(
            "daemon lease changed pid from {} to {}; refusing to signal",
            state.pid, current_state.pid
        )));
    }
    // With work in flight the dead lease stays: the next start's dead-lease
    // recovery resumes that work (#15936).
    let in_flight = !active_daemon_job_ids()?.is_empty();
    if !process_is_running(state.pid) {
        if !in_flight {
            remove_lease_if_identity_matches(&path, &identity)?;
        }
        return Ok(DaemonStopResult {
            stopped: false,
            already_absent: true,
            pid: Some(state.pid),
            state_path: state_path_display,
            termination_evidence: None,
        });
    }
    if !pid_has_ownership_token(state.pid, DAEMON_STARTUP_TOKEN_ENV, &state.startup_token)? {
        // Exact lease revalidation makes it safe to retire stale metadata, but
        // the unowned PID must never receive a signal.
        if !in_flight {
            remove_lease_if_identity_matches(&path, &identity)?;
        }
        return Ok(DaemonStopResult {
            stopped: false,
            already_absent: true,
            pid: Some(state.pid),
            state_path: state_path_display,
            termination_evidence: None,
        });
    }

    stop_token_owned_daemon(&path, &identity, &state, state_path_display)
}

/// How long `daemon stop` waits for a service-managed daemon to exit after
/// SIGTERM: the daemon's own shutdown deadline plus margin.
const SERVICE_MANAGED_STOP_GRACE: Duration =
    Duration::from_secs(super::SHUTDOWN_GRACE.as_secs() + 5);

/// Stop a service-managed `daemon serve`. It records no startup token, so the
/// ownership proof is the unchanged lease plus the owner-lock holder record
/// naming this pid (the proof `ensure-running` uses for a managed restart).
/// SIGTERM drains it and its shutdown deadline bounds the exit (#17891). Its
/// manager then applies its own restart policy: with `Restart=always` this is a
/// restart; keeping it down is the manager's command, which the error names.
fn stop_service_managed_daemon(
    state: &DaemonState,
    state_path_display: String,
) -> Result<DaemonStopResult> {
    stop_service_managed_daemon_with(
        state,
        state_path_display,
        super::control::terminate_service_managed_daemon,
        |pid| wait_for_pid_exit(pid, SERVICE_MANAGED_STOP_GRACE),
    )
}

fn stop_service_managed_daemon_with(
    state: &DaemonState,
    state_path_display: String,
    terminate: impl FnOnce(&DaemonState) -> Result<()>,
    wait_for_exit: impl FnOnce(u32) -> bool,
) -> Result<DaemonStopResult> {
    let manager = state.service_manager.ok_or_else(|| {
        Error::internal_unexpected(format!(
            "daemon lease `{}` is not owned by a service manager",
            state.lease_id
        ))
    })?;
    let active_jobs = active_daemon_job_ids()?.len();
    // Recorded before the signal, so the evidence names a requested stop even
    // if this command dies first. The daemon's own clean stop replaces it.
    write_termination_evidence(&DaemonTerminationEvidence {
        classification: DaemonTerminationClassification::CleanStop,
        observed_at: chrono::Utc::now().to_rfc3339(),
        lease_id: Some(state.lease_id.clone()),
        pid: Some(state.pid),
        binary_identity: Some(state.build_identity.display.clone()),
        active_jobs,
        resource_evidence: "unavailable: ordinary stop does not collect OS resource snapshots"
            .to_string(),
        os_evidence: format!(
            "stop requested; SIGTERM sent to {}-managed daemon pid {} after lease and owner-lock revalidation",
            manager.as_str(),
            state.pid
        ),
        stop_requested: true,
    })?;
    terminate(state)?;
    if !wait_for_exit(state.pid) {
        return Err(Error::internal_unexpected(format!(
            "{}-managed daemon pid {} did not exit after SIGTERM",
            manager.as_str(),
            state.pid
        ))
        .with_hint(service_manager_stop_hint(manager, state.pid)));
    }
    Ok(DaemonStopResult {
        stopped: true,
        already_absent: false,
        pid: Some(state.pid),
        state_path: state_path_display,
        termination_evidence: read_termination_evidence().ok().flatten(),
    })
}

/// The exact command that stops or restarts the daemon through its manager.
fn service_manager_stop_hint(manager: DaemonServiceManager, pid: u32) -> String {
    match manager {
        DaemonServiceManager::Systemd => match systemd_unit_of(pid) {
            Some((unit, user)) => format!(
                "Stop or restart it through systemd: `systemctl{} restart {unit}` (or `stop` to keep it down)",
                if user { " --user" } else { "" }
            ),
            None => format!(
                "Stop or restart it through systemd: `systemctl status {pid}` names its unit"
            ),
        },
        DaemonServiceManager::Launchd => format!(
            "Stop or restart it through launchd: `launchctl kickstart -k <service-target>` for the job running pid {pid}"
        ),
    }
}

/// The systemd unit owning `pid`, and whether it is a user unit, from its
/// cgroup path (`0::/system.slice/homeboy-daemon.service`).
fn systemd_unit_of(pid: u32) -> Option<(String, bool)> {
    let cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    systemd_unit_from_cgroup(&cgroup)
}

fn systemd_unit_from_cgroup(cgroup: &str) -> Option<(String, bool)> {
    let path = cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .or_else(|| {
            cgroup
                .lines()
                .find_map(|line| line.split_once(":name=systemd:").map(|(_, path)| path))
        })?;
    let user = path.contains("/user@");
    path.rsplit('/')
        .find(|segment| segment.ends_with(".service"))
        .map(|unit| (unit.to_string(), user))
}

/// Stop an exact token-owned daemon. Active controller work is interrupted,
/// not refused: the stop is recorded as requested before any signal, so the
/// next start re-arms and resumes that work from its checkpoint (#15936).
/// While work is in flight the lease is kept, so dead-lease recovery also
/// re-admits staged direct work.
fn stop_token_owned_daemon(
    path: &std::path::Path,
    identity: &DaemonLeaseIdentity,
    state: &DaemonState,
    state_path_display: String,
) -> Result<DaemonStopResult> {
    let active_jobs = active_daemon_job_ids()?.len();
    let mut evidence = DaemonTerminationEvidence {
        classification: DaemonTerminationClassification::CleanStop,
        observed_at: chrono::Utc::now().to_rfc3339(),
        lease_id: Some(state.lease_id.clone()),
        pid: Some(state.pid),
        binary_identity: Some(state.build_identity.display.clone()),
        active_jobs,
        resource_evidence: "unavailable: ordinary stop does not collect OS resource snapshots"
            .to_string(),
        os_evidence: "stop requested; termination pending".to_string(),
        stop_requested: true,
    };
    // Recorded before the signal, so the evidence names a requested stop even
    // if this command dies before the daemon exits.
    write_termination_evidence(&evidence)?;
    let signal = match terminate_exact_daemon(path, identity, state)? {
        DaemonTerminationOutcome::Stopped(signal) => signal,
        DaemonTerminationOutcome::AlreadyAbsent => {
            remove_lease_if_identity_matches(path, identity)?;
            return Ok(DaemonStopResult {
                stopped: false,
                already_absent: true,
                pid: Some(state.pid),
                state_path: state_path_display,
                termination_evidence: None,
            });
        }
    };
    evidence.observed_at = chrono::Utc::now().to_rfc3339();
    evidence.os_evidence = format!(
        "exact startup-token ownership revalidated immediately before every signal; daemon pid {} stopped with {}",
        state.pid,
        signal_name(signal)
    );
    write_termination_evidence(&evidence)?;
    if active_jobs == 0 {
        remove_lease_if_identity_matches(path, identity)?;
    }
    Ok(DaemonStopResult {
        stopped: true,
        already_absent: false,
        pid: Some(state.pid),
        state_path: state_path_display,
        termination_evidence: Some(evidence),
    })
}

/// How an exact daemon stop ended. Every signal is preceded by a fresh lease
/// and token check so a reused PID cannot be killed between the grace window
/// and SIGKILL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DaemonTerminationOutcome {
    /// The daemon exited after this signal.
    Stopped(i32),
    AlreadyAbsent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExactTerminationTarget {
    Owned,
    Absent,
}

fn signal_name(signal: i32) -> &'static str {
    match signal {
        SIGNAL_TERMINATE => "SIGTERM",
        SIGNAL_KILL => "SIGKILL",
        _ => "unknown signal",
    }
}

fn terminate_exact_daemon(
    path: &std::path::Path,
    identity: &DaemonLeaseIdentity,
    state: &DaemonState,
) -> Result<DaemonTerminationOutcome> {
    if revalidate_exact_termination_target(path, identity, state)? == ExactTerminationTarget::Absent
    {
        return Ok(DaemonTerminationOutcome::AlreadyAbsent);
    }
    signal_pid(state.pid, SIGNAL_TERMINATE)?;
    // Active supervisors need the daemon's bounded drain budget to persist
    // child exits. Idle or wedged old daemons retain the short escalation path.
    let grace = if active_daemon_job_ids()?.is_empty() {
        TERM_GRACE
    } else {
        super::shutdown_deadline::SHUTDOWN_GRACE
    };
    if wait_for_pid_exit(state.pid, grace) {
        return Ok(DaemonTerminationOutcome::Stopped(SIGNAL_TERMINATE));
    }
    if revalidate_exact_termination_target(path, identity, state)? == ExactTerminationTarget::Absent
    {
        return Ok(DaemonTerminationOutcome::Stopped(SIGNAL_TERMINATE));
    }
    signal_pid(state.pid, SIGNAL_KILL)?;
    if !wait_for_pid_exit(state.pid, KILL_GRACE) {
        return Err(Error::internal_unexpected(format!(
            "daemon pid {} survived bounded SIGTERM-to-SIGKILL escalation",
            state.pid
        )));
    }
    Ok(DaemonTerminationOutcome::Stopped(SIGNAL_KILL))
}

pub(super) fn revalidate_exact_termination_target(
    path: &std::path::Path,
    identity: &DaemonLeaseIdentity,
    state: &DaemonState,
) -> Result<ExactTerminationTarget> {
    // A graceful shutdown can release its lease just as the SIGTERM grace
    // expires. With no lease left, there is no authority to escalate. A
    // different or corrupt lease is still an error.
    let Some(current) = read_matching_lease(path, identity)? else {
        return Ok(ExactTerminationTarget::Absent);
    };
    if current.pid != state.pid {
        return Err(Error::validation_invalid_argument(
            "daemon_stop",
            "daemon lease changed before termination; refusing to signal",
            Some(state.lease_id.clone()),
            None,
        ));
    }
    if !process_is_running(state.pid)
        || !pid_has_ownership_token(state.pid, DAEMON_STARTUP_TOKEN_ENV, &state.startup_token)?
    {
        return Ok(ExactTerminationTarget::Absent);
    }
    Ok(ExactTerminationTarget::Owned)
}

pub(super) fn stop_with_force_for_lease(
    expected_lease_id: &str,
    force: bool,
) -> Result<DaemonStopResult> {
    let _lock = acquire_daemon_operation_lock()?;
    let _admission_fence = acquire_daemon_job_admission_fence()?;
    let path = crate::paths::daemon_state_file()?;
    let validation = validate_lease_file(&path)?;
    if validation.invalid_pid.is_some()
        || (validation.state.is_none() && validation.stale_reason.is_some() && path.exists())
    {
        return Err(corrupt_daemon_lease_error(&path, validation.stale_reason));
    }
    let Some(state) = validation.state else {
        return reconcile_absent_lease_stop(path.display().to_string());
    };
    if state.lease_id != expected_lease_id {
        // #14706, single source of truth: the lease in this plan came from an
        // authoritative status read, but no live lease now carries it. When
        // the persisted lease is also dead there is nothing left to signal,
        // so the plan stays executable via idempotent absence;
        // a live lease is a different owner and still refuses replacement.
        if !validation.running {
            return reconcile_absent_lease_stop(path.display().to_string());
        }
        return Err(Error::validation_invalid_argument(
            "lease_id",
            format!(
                "daemon lifecycle stop expected lease `{expected_lease_id}` but live lease is `{}`; refusing replacement",
                state.lease_id
            ),
            Some(expected_lease_id.to_string()),
            None,
        ));
    }
    // A replacement binary cannot ask a stale daemon to run its own lifecycle
    // endpoint. The persisted lease, token, and zero-job gate below still bind
    // direct termination to this exact daemon owner.
    if !validation.fresh && validation.running {
        return force_stop_for_lease_unlocked(expected_lease_id);
    }
    let mut result = stop_unlocked_with_force(force)?;
    if !result.stopped {
        // A stale-but-live lease is not a successful completion. Re-probe so
        // only disappearance or replacement of the exact requested owner is
        // reported as idempotent absence.
        let status = read_status()?;
        result.already_absent = status
            .state
            .as_ref()
            .is_none_or(|state| state.lease_id != expected_lease_id);
    }
    Ok(result)
}

/// A lease-bound stop can be replayed after a previous stop removed a dead
/// lease. It never signals a process without persisted ownership evidence.
fn reconcile_absent_lease_stop(state_path: String) -> Result<DaemonStopResult> {
    Ok(DaemonStopResult {
        stopped: false,
        already_absent: true,
        pid: None,
        state_path,
        termination_evidence: None,
    })
}

pub(crate) fn stop_unlocked() -> Result<DaemonStopResult> {
    stop_unlocked_with_force(false)
}

pub(super) fn stop_unlocked_with_force(force: bool) -> Result<DaemonStopResult> {
    let path = crate::paths::daemon_state_file()?;
    let state_path_display = path.display().to_string();
    let validation = validate_lease_file(&path)?;
    if validation.invalid_pid.is_some()
        || (validation.state.is_none() && validation.stale_reason.is_some() && path.exists())
    {
        return Err(corrupt_daemon_lease_error(&path, validation.stale_reason));
    }

    let Some(state) = validation.state.as_ref() else {
        return Ok(DaemonStopResult {
            stopped: false,
            already_absent: false,
            pid: None,
            state_path: state_path_display,
            termination_evidence: None,
        });
    };

    // A stale binary cannot serve the current client's lifecycle request. For
    // an idle, token-owned lease, converge through the bounded direct path.
    if !validation.fresh && validation.running {
        return force_stop_for_lease_unlocked(&state.lease_id);
    }

    if !validation.fresh || !validation.running {
        if !validation.running && path.exists() {
            remove_lease_if_identity_matches(&path, &DaemonLeaseIdentity::from_state(state))?;
        }
        return Ok(DaemonStopResult {
            stopped: false,
            already_absent: false,
            pid: Some(state.pid),
            state_path: state_path_display,
            termination_evidence: None,
        });
    }

    if state.startup_token.is_empty() {
        if state.service_manager.is_some() {
            return stop_service_managed_daemon(state, state_path_display);
        }
        return Err(Error::validation_invalid_argument(
            "daemon_lease",
            format!(
                "daemon lease at {} does not contain a startup token; refusing to signal pid {}",
                path.display(),
                state.pid
            ),
            Some(path.display().to_string()),
            Some(vec![
                "Start the daemon with `homeboy daemon ensure-running` so lifecycle ownership is tokenized"
                    .to_string(),
                format!(
                    "If this lease is stale, remove {} manually after verifying the pid",
                    path.display()
                ),
            ]),
        ));
    }

    let identity = DaemonLeaseIdentity::from_state(state);
    let pid = state.pid;
    let current_state = read_lease_if_identity_matches(&path, &identity)?;
    if current_state.pid != pid {
        return Err(Error::internal_unexpected(format!(
            "daemon lease changed pid from {} to {}; refusing to signal",
            pid, current_state.pid
        )));
    }

    if process_is_running(pid) && !force {
        return stop_token_owned_daemon(&path, &identity, state, state_path_display);
    }
    let active_jobs = JobStore::active_count_at_path(
        paths::observation_db()?,
        Some(&daemon_scope_for_state_path(&path)),
    )?;
    if process_is_running(pid) {
        write_termination_evidence(&DaemonTerminationEvidence {
            classification: DaemonTerminationClassification::CleanStop,
            observed_at: chrono::Utc::now().to_rfc3339(),
            lease_id: Some(state.lease_id.clone()),
            pid: Some(pid),
            binary_identity: Some(state.build_identity.display.clone()),
            active_jobs,
            resource_evidence: "unavailable: forced stop does not collect OS resource snapshots"
                .to_string(),
            os_evidence:
                "unavailable: no OS termination evidence collected before operator-requested stop"
                    .to_string(),
            stop_requested: true,
        })?;
    }
    let stopped = if process_is_running(pid) {
        terminate_pid(pid)?;
        true
    } else {
        false
    };
    // Keep the lease while work is in flight; see `stop_token_owned_daemon`.
    if active_jobs == 0 {
        remove_lease_if_identity_matches(&path, &identity)?;
    }

    Ok(DaemonStopResult {
        stopped,
        already_absent: false,
        pid: Some(pid),
        state_path: state_path_display,
        termination_evidence: None,
    })
}

/// Active jobs of this daemon's scope. Another controller's daemon shares the
/// ledger; its work neither blocks this daemon's stop nor is touched by it.
pub(super) fn active_daemon_job_ids() -> Result<Vec<Uuid>> {
    let store = JobStore::open_without_reconciliation(paths::observation_db()?)?
        .with_daemon_scope(daemon_scope()?);
    // Replacement is authorized without an operator attestation when durable
    // terminal evidence proves no workload remains, so first reconcile every
    // active job whose evidence already proves it. Live children, live linked
    // runs, and unknown-ownership jobs stay untouched and keep blocking.
    let _ = store.reconcile_terminal_linked_daemon_jobs();
    Ok(store.active_job_ids())
}

#[cfg(test)]
mod tests {
    use super::{
        stop_for_lease, write_lease, DaemonRuntimeSnapshot, DaemonState, DAEMON_LEASE_SCHEMA,
    };
    use crate::build_identity;
    use crate::test_support::with_isolated_home;

    fn dead_state(lease_id: &str, path: &std::path::Path) -> DaemonState {
        let mut child = std::process::Command::new("true")
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("spawn transient child");
        let dead_pid = child.id();
        child.wait().expect("reap transient child");
        DaemonState {
            schema: DAEMON_LEASE_SCHEMA.to_string(),
            lease_id: lease_id.to_string(),
            startup_token: "test-token".to_string(),
            address: "127.0.0.1:0".to_string(),
            pid: dead_pid,
            state_path: path.display().to_string(),
            started_at: "now".to_string(),
            last_seen_at: "now".to_string(),
            build_identity: build_identity::current(),
            lab_contract_version: homeboy_lab_contract::LAB_CONTRACT_VERSION,
            service_manager: None,
            executable: crate::daemon::ExecutableIdentity {
                path: "/usr/local/bin/homeboy".into(),
                dev: 0,
                ino: 0,
            },
            runtime_paths: DaemonRuntimeSnapshot {
                pressure: None,
                pressure_thresholds: Default::default(),
                loaded_at: "now".to_string(),
                paths: Vec::new(),
            },
        }
    }

    /// #14706, single source of truth: any repair plan `daemon status` renders
    /// must stay executable by `daemon stop`. A plan lease that no live lease
    /// carries anymore, with the persisted lease also dead, converges as
    /// idempotent absence instead of refusing with "live lease is Y".
    #[test]
    fn a_plan_lease_converges_when_the_stored_lease_is_dead() {
        with_isolated_home(|_| {
            let path = crate::paths::daemon_state_file().expect("state path");
            write_lease(&path, &dead_state("gone-live-lease", &path)).expect("write dead lease");

            let result = stop_for_lease("plan-lease")
                .expect("a plan lease over a dead stored lease stays executable");
            assert!(result.already_absent);
            assert!(!result.stopped);
        });
    }

    /// A live persisted lease is a different owner: the plan still refuses to
    /// signal it from another lease's recovery.
    #[test]
    fn a_plan_lease_refuses_replacement_when_the_stored_lease_is_live() {
        with_isolated_home(|_| {
            let path = crate::paths::daemon_state_file().expect("state path");
            let mut live = dead_state("other-live", &path);
            live.pid = std::process::id();
            write_lease(&path, &live).expect("write live lease");

            let error = stop_for_lease("plan-lease").expect_err("refuse replacement");
            assert!(
                error.message.contains("live lease"),
                "the refusal names the live lease: {}",
                error.message
            );
        });
    }

    fn managed_state(path: &std::path::Path) -> DaemonState {
        let mut state = dead_state("lease-managed", path);
        state.startup_token = String::new();
        state.service_manager = Some(crate::daemon::DaemonServiceManager::Systemd);
        state
    }

    /// #17891: a service-managed daemon records no startup token. `daemon
    /// stop` signals it through the manager-ownership proof instead of
    /// refusing, records the requested stop first, and reports the stop.
    #[test]
    fn a_tokenless_service_managed_daemon_is_stopped_not_refused() {
        with_isolated_home(|_| {
            let path = crate::paths::daemon_state_file().expect("state path");
            let state = managed_state(&path);
            let mut signaled = Vec::new();
            let result = super::stop_service_managed_daemon_with(
                &state,
                path.display().to_string(),
                |state| {
                    signaled.push(state.pid);
                    Ok(())
                },
                |_| true,
            )
            .expect("a managed daemon is stopped");
            assert!(result.stopped);
            assert_eq!(signaled, vec![state.pid]);
            let evidence = super::read_termination_evidence()
                .expect("read evidence")
                .expect("the requested stop was recorded");
            assert!(evidence.stop_requested);
            assert_eq!(evidence.pid, Some(state.pid));
        });
    }

    /// A managed daemon that does not exit is an error naming the manager's
    /// own command, never a report of success.
    #[test]
    fn a_service_managed_daemon_that_survives_sigterm_names_the_manager_command() {
        with_isolated_home(|_| {
            let path = crate::paths::daemon_state_file().expect("state path");
            let state = managed_state(&path);
            let error = super::stop_service_managed_daemon_with(
                &state,
                path.display().to_string(),
                |_| Ok(()),
                |_| false,
            )
            .expect_err("a surviving daemon is not reported stopped");
            assert!(
                error.message.contains("did not exit after SIGTERM"),
                "{}",
                error.message
            );
            let hint = error
                .hints
                .iter()
                .map(|hint| hint.message.clone())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(hint.contains("systemctl"), "{hint}");
        });
    }

    #[test]
    fn systemd_unit_is_read_from_the_cgroup_path() {
        assert_eq!(
            super::systemd_unit_from_cgroup("0::/system.slice/homeboy-daemon.service\n"),
            Some(("homeboy-daemon.service".to_string(), false))
        );
        assert_eq!(
            super::systemd_unit_from_cgroup(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/homeboy.service\n"
            ),
            Some(("homeboy.service".to_string(), true))
        );
        assert_eq!(
            super::systemd_unit_from_cgroup("1:name=systemd:/system.slice/hb.service\n"),
            Some(("hb.service".to_string(), false))
        );
        assert_eq!(super::systemd_unit_from_cgroup("0::/\n"), None);
    }
}
