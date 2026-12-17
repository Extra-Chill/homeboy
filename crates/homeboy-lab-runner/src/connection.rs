use homeboy_core::error::posix_quote_arg;
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::Value;

use homeboy_core::api_jobs::{
    ActiveRunnerJobSummary, JobClaimMetadata, JobStatus, RunnerJobSource,
};
use homeboy_core::daemon::{DaemonFreshnessReport, DaemonStaleReasonCode, DaemonStartResult};
use homeboy_core::error::{Error, Result};
use homeboy_core::http_api::RunSummary;
use homeboy_core::paths;
use homeboy_core::server::{self, Server, SshClient};

use super::session::{
    RunnerActiveJobError, RunnerActiveJobSource, RunnerActiveJobState, RunnerActiveJobsSnapshot,
    RunnerChangedRuntimePath, RunnerConnectReport, RunnerDisconnectReport, RunnerFailureKind,
    RunnerProxyForward, RunnerSession, RunnerSessionRole, RunnerSessionState,
    RunnerStaleDaemonWarning, RunnerStaleRuntimePath, RunnerStatusReport, RunnerTunnelMode,
    RunnerTunnelProcessStartIdentity,
};
use super::{load, remote_runner_homeboy_path, Runner, RunnerKind};

/// The runner host's one daemon state directory, relative to the runner
/// user's `$HOME` (#18063). Every controller attached to the runner shares it:
/// direct SSH launches, remote daemon commands, and the service unit all derive
/// their `HOMEBOY_DAEMON_STATE_DIR` from it, so a restarted daemon always
/// reopens the job store its predecessor wrote and re-adopts its jobs, whichever
/// controller restarted it.
pub(super) fn daemon_state_dir() -> String {
    ".config/homeboy/runner-daemons/host".to_string()
}

const REMOTE_REPLACEMENT_REPLAY_TIMEOUT: Duration = Duration::from_secs(30);
const REMOTE_RUNNER_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
// A reader may wait for an in-flight reconnect, but never indefinitely behind a
// controller-local tunnel that disappeared during a link flap.
const CONTROLLER_PROXY_ENV: &str = "HOMEBOY_CONTROLLER_PROXY";
#[path = "connection_daemon.rs"]
mod connection_daemon;
use connection_daemon::daemon_http_identity;
use connection_daemon::{
    connect_remote_daemon, daemon_http_freshness_with_timeout, daemon_http_version,
};
use connection_daemon::{
    daemon_http_version_body_with_timeout, daemon_identity_from_body,
    daemon_runtime_loaded_paths_from_body, daemon_runtime_stale_paths_from_body,
    daemon_version_from_body,
};

#[path = "connection_stop_transport_recovery.rs"]
mod stop_transport_recovery;
#[cfg(test)]
use stop_transport_recovery::disconnect_with_session;
pub(crate) use stop_transport_recovery::recorded_session;

#[path = "connection_dead_lease_attestation.rs"]
mod dead_lease_attestation;
pub use dead_lease_attestation::remote_lifecycle_plan;

use super::daemon_http_get::daemon_get;

#[derive(Debug, Clone, Deserialize)]
struct CliEnvelope {
    success: bool,
    data: Option<Value>,
    error: Option<Value>,
}

#[derive(Debug)]
struct ControllerProxy {
    scheme: String,
    host: String,
    port: u16,
}

fn controller_proxy_from_env() -> Result<Option<ControllerProxy>> {
    let Some(value) = std::env::var(CONTROLLER_PROXY_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(None);
    };
    controller_proxy_from_url(&value)
}

fn controller_proxy_from_url(value: &str) -> Result<Option<ControllerProxy>> {
    let (scheme, authority_and_path) = value.split_once("://").ok_or_else(|| {
        Error::validation_invalid_argument(
            CONTROLLER_PROXY_ENV,
            "must be an absolute proxy URL",
            None,
            None,
        )
    })?;
    if !matches!(scheme, "http" | "https" | "socks5" | "socks5h") {
        return Err(Error::validation_invalid_argument(
            CONTROLLER_PROXY_ENV,
            "must use http, https, socks5, or socks5h",
            None,
            None,
        ));
    }
    let authority = authority_and_path.split('/').next().unwrap_or_default();
    if authority.contains('@') {
        return Err(Error::validation_invalid_argument(
            CONTROLLER_PROXY_ENV,
            "must not include proxy credentials",
            None,
            Some(vec![format!(
                "Configure a credential-free controller-local proxy endpoint in {CONTROLLER_PROXY_ENV}; Homeboy never projects proxy userinfo to a runner."
            )]),
        ));
    }
    let endpoint = authority;
    let (host, port) = endpoint.rsplit_once(':').ok_or_else(|| {
        Error::validation_invalid_argument(CONTROLLER_PROXY_ENV, "must include a port", None, None)
    })?;
    let port = port.parse().map_err(|_| {
        Error::validation_invalid_argument(CONTROLLER_PROXY_ENV, "has an invalid port", None, None)
    })?;
    if host.is_empty() {
        return Err(Error::validation_invalid_argument(
            CONTROLLER_PROXY_ENV,
            "must include a host",
            None,
            None,
        ));
    }
    Ok(Some(ControllerProxy {
        scheme: scheme.to_string(),
        host: host.trim_matches(['[', ']']).to_string(),
        port,
    }))
}

fn open_controller_proxy_forward(server: &Server) -> Result<Option<RunnerProxyForward>> {
    let Some(proxy) = controller_proxy_from_env()? else {
        return Ok(None);
    };
    let mut tunnel = remote_daemon::open_reverse_proxy_tunnel(server, &proxy.host, proxy.port);
    if !tunnel.success {
        tunnel.contain_child();
        return Err(Error::validation_invalid_argument(
            "controller_proxy",
            format!(
                "controller proxy reverse forward failed: {}",
                tunnel.stderr.trim()
            ),
            None,
            None,
        ));
    }
    let tunnel_pid = tunnel.pid.expect("remote SSH forward has a child process");
    let port = tunnel.stderr.parse::<u16>().map_err(|_| {
        tunnel.contain_child();
        Error::internal_unexpected("controller proxy forward returned no allocated port")
    })?;
    let tunnel_process_start_identity = tunnel.process_start_identity.clone();
    tunnel.release_child();
    Ok(Some(RunnerProxyForward {
        runner_url: format!("{}://127.0.0.1:{port}", proxy.scheme),
        tunnel_pid,
        tunnel_process_start_identity,
    }))
}

/// Return the runner-loopback proxy URL for an explicitly requesting direct SSH
/// job. The controller endpoint is read only here and never enters job data.
pub(crate) fn controller_proxy_forward_for_job(runner_id: &str) -> Result<String> {
    crate::runner_state_lock::with_runner_registry_lock(runner_id, || {
        let session = recorded_session(runner_id)?.ok_or_else(|| {
            Error::validation_invalid_argument(
                "controller_proxy",
                "controller proxy access requires a connected direct SSH runner session",
                Some(runner_id.to_string()),
                Some(vec![format!(
                    "Run `homeboy runner connect {runner_id}` and retry."
                )]),
            )
        })?;
        if let Some(forward) = session.proxy_forward.as_ref() {
            if proxy_forward_is_owned(forward, homeboy_core::process::process_start_identity) {
                return Ok(forward.runner_url.clone());
            }
        }
        let server_id = session.server_id.as_deref().ok_or_else(|| {
            Error::validation_invalid_argument(
                "controller_proxy",
                "direct SSH runner session has no server identity",
                Some(runner_id.to_string()),
                None,
            )
        })?;
        let server = server::load(server_id)?;
        let forward = open_controller_proxy_forward(&server)?.ok_or_else(|| {
            Error::validation_invalid_argument(
                CONTROLLER_PROXY_ENV,
                "is required when a runner job requests controller proxy access",
                None,
                Some(vec![format!(
                    "Set {CONTROLLER_PROXY_ENV} on the controller and retry."
                )]),
            )
        })?;
        let mut replacement = session.clone();
        replacement.proxy_forward = Some(forward.clone());
        match replace_session_if_matches(&session, &replacement) {
            Ok(true) => {}
            Ok(false) => {
                terminate_tunnel_with_identity(
                    forward.tunnel_pid,
                    forward.tunnel_process_start_identity.as_ref(),
                    homeboy_core::process::process_start_identity,
                    terminate_pid,
                );
                return Err(Error::validation_invalid_argument(
                    "controller_proxy",
                    "runner session changed while proxy projection was being established",
                    Some(runner_id.to_string()),
                    Some(vec![
                        "Retry the runner job; Homeboy discarded the stale proxy forward."
                            .to_string(),
                    ]),
                ));
            }
            Err(error) => {
                terminate_tunnel_with_identity(
                    forward.tunnel_pid,
                    forward.tunnel_process_start_identity.as_ref(),
                    homeboy_core::process::process_start_identity,
                    terminate_pid,
                );
                return Err(error);
            }
        }
        Ok(forward.runner_url)
    })
}

fn proxy_forward_is_owned<Inspect>(forward: &RunnerProxyForward, inspect: Inspect) -> bool
where
    Inspect:
        Fn(u32) -> std::result::Result<Option<homeboy_core::process::ProcessStartIdentity>, String>,
{
    let Some(expected) = forward.tunnel_process_start_identity.as_ref() else {
        return false;
    };
    let actual = inspect(forward.tunnel_pid)
        .ok()
        .flatten()
        .map(|identity| match identity {
            homeboy_core::process::ProcessStartIdentity::Linux { starttime_ticks } => {
                RunnerTunnelProcessStartIdentity::Linux { starttime_ticks }
            }
            homeboy_core::process::ProcessStartIdentity::Macos {
                start_seconds,
                start_microseconds,
            } => RunnerTunnelProcessStartIdentity::Macos {
                start_seconds,
                start_microseconds,
            },
        });
    actual.as_ref() == Some(expected)
}

/// Reject aliases before starting or adopting any daemon on the remote machine.
fn ensure_machine_not_registered(runner_id: &str, machine_id: Option<&str>) -> Result<()> {
    let Some(machine_id) = machine_id else {
        return Ok(());
    };
    for runner in crate::list()? {
        if runner.id == runner_id {
            continue;
        }
        if read_session(&runner.id)?
            .is_some_and(|session| session.machine_id.as_deref() == Some(machine_id))
        {
            return Err(Error::new(
                homeboy_core::error::ErrorCode::RunnerMachineAlreadyRegistered,
                format!("Machine is already registered as runner '{}'; use that runner, and `runner dev-sync {}` for testing a dev build", runner.id, runner.id),
                serde_json::json!({ "runner_id": runner_id, "existing_runner_id": runner.id, "machine_id": machine_id }),
            ));
        }
    }
    Ok(())
}

pub fn connect(runner_id: &str) -> Result<(RunnerConnectReport, i32)> {
    connect_with_live_lease(runner_id, None)
}

/// `homeboy runner connect`: first bring the runner's configured Homeboy
/// binary to the controller's release, then attach exactly like [`connect`]
/// on the direct or service-managed path.
///
/// Convergence installs through `refresh-homeboy`'s verified release path,
/// which takes and releases its own runtime-promotion lease and replaces the
/// daemon through its existing reconnect mechanism. Only afterwards does the
/// attach below take connect's lease, so the two never nest. Refresh's own
/// reconnect attaches through the non-converging entry points, so convergence
/// never re-enters itself. Convergence never fails connect: its outcome is
/// reported on [`RunnerConnectReport::binary_convergence`].
pub fn connect_converging_binary(runner_id: &str) -> Result<(RunnerConnectReport, i32)> {
    let runner = load(runner_id)?;
    let convergence = match runner.kind {
        RunnerKind::Ssh => Some(binary_convergence::converge_ssh_runner_binary(
            &runner,
            &homeboy_product_identity::build_identity(),
        )),
        RunnerKind::Local => None,
    };
    let (mut report, exit_code) = connect(runner_id)?;
    report.binary_convergence = convergence;
    Ok((report, exit_code))
}

/// Reach a runner for placement or admission. Lives here, beside [`connect`],
/// because unlike the transport module it may start the runner's daemon.
///
///
/// A runner with a recorded current session first gets its transport back
/// through [`ensure_transport`]. Only when the recorded daemon is
/// [`TransportFailure::Unreachable`] (for example after the runner host
/// rebooted) does it fall back to the full [`connect`]. `connect` runs the
/// idempotent `ensure-running` on the one state dir: it adopts a live daemon
/// and starts a dead one, and it never restarts a live daemon in place. An SSH
/// failure (liveness unknown) or an identity mismatch (another daemon answered)
/// is the answer and never reaches `connect`. A runner with no daemon session
/// at all goes straight to `connect`.
pub(crate) fn reach_runner(runner_id: &str) -> Result<()> {
    if runner_id == crate::host_runner::ID {
        // The host daemon is service-managed and reached over loopback; there
        // is no tunnel to repair. A missing lease means no host runner.
        return crate::host_runner::session().map(|_| ()).ok_or_else(|| {
            Error::validation_invalid_argument(
                "runner_id",
                "this host's daemon lease is not live",
                None,
                Some(vec!["homeboy daemon status".to_string()]),
            )
        });
    }
    reach_runner_with(
        runner_id,
        |runner_id| Ok(read_session(runner_id)?.is_some()),
        |runner_id| ensure_transport(runner_id, TransportLifetime::Persisted).map(|_| ()),
        connect_until_connected,
    )
}

/// One non-sleeping reconnect attempt for admitted work. Pollers share the
/// cooldown per runner, so a fleet sweep and a foreground gate cannot each
/// hammer the same disconnected host. Never converge binaries mid-job.
pub(crate) fn reconnect_in_flight_runner(runner_id: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};

    // No timestamp while another caller owns the attempt.
    type Retry = (Option<Instant>, Duration);
    static RETRIES: LazyLock<Mutex<HashMap<String, Retry>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let delay = {
        let mut retries = RETRIES.lock().unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        let retry = retries
            .entry(runner_id.to_owned())
            .or_insert((Some(now), Duration::from_secs(1)));
        if retry.0.is_none_or(|next| now < next) {
            return false;
        }
        retry.0 = None;
        retry.1
    };
    let connected = reach_runner(runner_id)
        .or_else(|error| {
            // The old lease may have been replaced. Only connect can verify
            // and adopt the new lease; a raw tunnel retry cannot do that.
            if TransportFailure::of(&error) == Some(TransportFailure::IdentityMismatch) {
                connect_until_connected(runner_id)
            } else {
                Err(error)
            }
        })
        .is_ok();
    let mut retries = RETRIES.lock().unwrap_or_else(|error| error.into_inner());
    if connected {
        retries.remove(runner_id);
    } else {
        retries.insert(
            runner_id.to_owned(),
            (
                Some(Instant::now() + delay),
                (delay * 2).min(Duration::from_secs(30)),
            ),
        );
    }
    connected
}

/// [`reach_runner`] with its three effects injected, so the choice between
/// re-establishing the transport and the no-session `connect` is testable.
pub(crate) fn reach_runner_with(
    runner_id: &str,
    has_recorded_session: impl FnOnce(&str) -> Result<bool>,
    ensure: impl FnOnce(&str) -> Result<()>,
    connect: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    if !has_recorded_session(runner_id)? {
        return connect(runner_id);
    }
    match ensure(runner_id) {
        Err(error)
            if TransportFailure::of(&error) == Some(TransportFailure::Unreachable)
                || restart_recovery::is_abandoned_restart_refusal(&error) =>
        {
            connect(runner_id)
        }
        result => result,
    }
}

fn connect_until_connected(runner_id: &str) -> Result<()> {
    let (report, exit_code) = connect(runner_id)?;
    if report.connected && exit_code == 0 {
        return Ok(());
    }
    Err(Error::validation_invalid_argument(
        "runner",
        report
            .failure_message
            .unwrap_or_else(|| "runner connect did not report a live session".to_string()),
        Some(runner_id.to_string()),
        None,
    ))
}

/// Restart the runner's daemon in place after a binary refresh: the same
/// state directory under a new lease. The caller has proven every active job
/// is re-adoptable, so the restarted daemon continues them from its job store.
/// Jobs, runs and artifacts route through the runner's one current session, so
/// publishing the restarted session lets observers follow them through the
/// new tunnel instead of reporting a lost job, a dead lease or a replaced
/// daemon.
///
/// A service-managed runner repoints its unit at `service_binary` and restarts
/// the unit; a direct runner stops the exact previous lease and starts its
/// configured binary with the same `HOMEBOY_DAEMON_STATE_DIR`.
pub(crate) fn restart_daemon_in_place(
    runner_id: &str,
    previous: &RunnerSession,
    service_binary: &str,
) -> Result<(RunnerConnectReport, i32)> {
    let previous_lease = previous
        .remote_daemon_lease_id
        .clone()
        .filter(|lease_id| !lease_id.is_empty())
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "runner",
                "the connected daemon session has no lease to restart in place",
                Some(runner_id.to_string()),
                None,
            )
        })?;
    let runner = load(runner_id)?;
    // Pollers reattach through the runner's restart recovery lock. Holding it
    // across the restart makes them wait for the restarted session instead of
    // reattaching the stopped lease and reporting the job lost.
    restart_recovery::with_restart(runner_id, &previous_lease, || {
        let (report, exit_code) = if runner.settings.service_managed {
            service::repoint_and_restart(runner_id, service_binary)?;
            terminate_tunnel_if_owned(previous);
            service::connect_service_runner(runner_id)?
        } else {
            restart_direct_daemon_in_place(&runner, previous, &previous_lease)?
        };
        if exit_code != 0 {
            return Err(Error::internal_unexpected(format!(
                "runner restart failed: {}",
                report
                    .failure_message
                    .as_deref()
                    .unwrap_or("the restarted daemon did not connect")
            )));
        }
        if exit_code == 0 {
            let session = read_session(runner_id)?.ok_or_else(|| {
                Error::internal_unexpected(
                    "restarted daemon connected without a controller session",
                )
            })?;
            restart_recovery::rebind_restarted_lease(runner_id, &previous_lease, &session)?;
        }
        Ok((report, exit_code))
    })
}

/// Stop the exact previous lease, start the configured binary on the same
/// state directory, and reattach the controller tunnel to it.
fn restart_direct_daemon_in_place(
    runner: &Runner,
    previous: &RunnerSession,
    previous_lease: &str,
) -> Result<(RunnerConnectReport, i32)> {
    let runner_id = runner.id.as_str();
    let session_path = session_path(runner_id)?;
    let homeboy = remote_runner_homeboy_path(runner, "runner daemon restart")?;
    let Some((server_id, server, client)) = resolve_ssh_runner(runner)? else {
        return Ok(failed_connect(
            runner_id,
            session_path,
            RunnerFailureKind::SshFailure,
            "restarting a runner daemon in place requires an SSH runner".to_string(),
        ));
    };
    let identity = match remote_homeboy_identity(&client, homeboy) {
        Ok(identity) => identity,
        Err(message) => {
            return Ok(failed_connect(
                runner_id,
                session_path,
                RunnerFailureKind::MissingRemoteHomeboy,
                message,
            ))
        }
    };
    ensure_machine_not_registered(runner_id, identity.machine_id.as_deref())?;
    let Some(configured_identity) = identity.build_identity.clone() else {
        return Ok(failed_connect(
            runner_id,
            session_path,
            RunnerFailureKind::MissingRemoteHomeboy,
            "the runner's homeboy did not report a build identity".to_string(),
        ));
    };
    let daemon = match restart_remote_daemon_in_place(
        &client,
        homeboy,
        runner_id,
        previous_lease,
        &configured_identity,
    ) {
        Ok(daemon) => daemon,
        Err(message) => {
            return Ok(failed_connect(
                runner_id,
                session_path,
                RunnerFailureKind::DaemonStartupFailure,
                message,
            ))
        }
    };
    terminate_tunnel_if_owned(previous);
    let expected_version = daemon.version.clone().unwrap_or(identity.version.clone());
    let connection_daemon::RemoteDaemonConnection {
        local_port,
        tunnel_pid,
        tunnel_process_start_identity,
        local_url,
        daemon,
        ..
    } = match connect_remote_daemon(connection_daemon::RemoteDaemonConnectRequest {
        owner_bound: false,
        server: &server,
        homeboy,
        daemon,
        expected_version: &expected_version,
        expected_identity: &configured_identity,
        runner_id,
        session_path: &session_path,
        unresponsive_recovery: None,
    }) {
        Ok(connection) => connection,
        Err(report) => return Ok(*report),
    };
    let session = RunnerSession {
        runner_id: runner_id.to_string(),
        mode: RunnerTunnelMode::DirectSsh,
        role: RunnerSessionRole::Controller,
        server_id: Some(server_id),
        controller_id: Some(controller_id()),
        broker_url: None,
        remote_daemon_address: Some(daemon.address),
        local_port: Some(local_port),
        local_url: Some(local_url),
        tunnel_pid,
        tunnel_process_start_identity,
        proxy_forward: None,
        remote_daemon_pid: daemon.pid,
        remote_daemon_lease_id: daemon.lease_id,
        homeboy_version: expected_version,
        homeboy_build_identity: Some(configured_identity),
        machine_id: identity.machine_id.clone(),
        connected_at: Utc::now().to_rfc3339(),
        worker_identity: None,
        worker_pid: None,
        last_seen_at: None,
    };
    if let Err(error) = write_session(&session) {
        terminate_tunnel_if_owned(&session);
        return Err(error);
    }
    super::runner_probe_gate::invalidate_runner_probes(runner_id);
    Ok((
        RunnerConnectReport {
            runner_id: runner_id.to_string(),
            mode: Some(session.mode.clone()),
            role: Some(session.role.clone()),
            connected: true,
            recorded: None,
            local_url: session.local_url.clone(),
            broker_url: None,
            controller_id: None,
            remote_daemon_address: session.remote_daemon_address.clone(),
            tunnel_pid: session.tunnel_pid,
            remote_daemon_pid: session.remote_daemon_pid,
            connection_warning: None,
            homeboy_version: Some(session.homeboy_version.clone()),
            homeboy_build_identity: session.homeboy_build_identity.clone(),
            session_path: Some(session_path.display().to_string()),
            failure_kind: None,
            failure_message: None,
            failure_evidence: None,
            binary_convergence: None,
        },
        0,
    ))
}

/// Explicitly adopt a currently healthy remote lease. The operator supplies
/// both coordinates, which are rechecked after the tunnel health probe and
/// immediately before atomic session persistence.
pub fn connect_with_live_lease_adoption(
    runner_id: &str,
    lease_id: &str,
    pid: u32,
) -> Result<(RunnerConnectReport, i32)> {
    connect_with_live_lease(runner_id, Some((lease_id, pid)))
}

fn connect_with_live_lease(
    runner_id: &str,
    live_lease_expectation: Option<(&str, u32)>,
) -> Result<(RunnerConnectReport, i32)> {
    let roots = &homeboy_core::paths::PathRoots::from_environment()?;
    // A service-managed runner owns its daemon, so attaching replaces no
    // runtime state and takes no promotion lease. Waiting on that lease would
    // block every reconnect behind any running Cook's generation pin.
    if load(runner_id)?.settings.service_managed {
        return service::connect_service_runner(runner_id);
    }
    // Reconnect replaces daemon runtime state. It shares the promotion lease
    // with binary selection so a second session cannot reconnect against a
    // different configured executable halfway through the transaction. The
    // lease lives below the injected data root, like binary selection's, so an
    // isolated reconnect never waits on the host's live Cook pins (#14362).
    let promotion_lease = homeboy_core::runtime_promotion::acquire_in_root(
        &homeboy_core::paths::runtime_promotion_dir_in_root(roots.data()),
        "runner daemon reconnect",
        runner_id.to_string(),
    )?;
    promotion_lease.assert_generation()?;
    let runner = load(runner_id)?;
    let session_path = session_path(runner_id)?;
    let homeboy = remote_runner_homeboy_path(&runner, "runner connect")?;

    let Some((server_id, server, client)) = resolve_ssh_runner(&runner)? else {
        return Ok(failed_connect(
            runner_id,
            session_path,
            RunnerFailureKind::SshFailure,
            "only SSH runners are supported by direct runner connect in this wave".to_string(),
        ));
    };

    let ssh_probe = client.execute_with_timeout("true", REMOTE_RUNNER_CONNECT_TIMEOUT);
    if !ssh_probe.success {
        let fallback = bounded_remote_failure_message("SSH connectivity check", &ssh_probe);
        let detail = if ssh_probe.stderr.trim().is_empty() {
            fallback.clone()
        } else {
            ssh_probe.stderr.clone()
        };
        return Ok(remote_connect_failure(
            runner_id,
            session_path,
            &server_id,
            &server.host,
            ssh_probe.exit_code,
            &detail,
            RunnerFailureKind::SshFailure,
            fallback,
        ));
    }

    let identity = remote_homeboy_identity(&client, homeboy);
    let Ok(identity) = identity else {
        let message = identity.err().unwrap();
        let detail = message.clone();
        return Ok(remote_connect_failure(
            runner_id,
            session_path,
            &server_id,
            &server.host,
            -1,
            &detail,
            RunnerFailureKind::MissingRemoteHomeboy,
            message,
        ));
    };
    ensure_machine_not_registered(runner_id, identity.machine_id.as_deref())?;
    let version = identity.version.clone();
    let daemon_recovery_capabilities = identity.daemon_recovery_capabilities.as_deref();
    let Some(configured_build_identity) = identity.build_identity.clone() else {
        return Ok(failed_connect(
            runner_id,
            session_path,
            RunnerFailureKind::MissingRemoteHomeboy,
            unverifiable_configured_identity_message(homeboy),
        ));
    };
    // A malformed local record is not ownership evidence. It remains fail
    // closed unless an operator supplies an exact live-lease expectation.
    // The runner's one current session is the reconnect target.
    let mut previous_session = match read_session_or_live_peer(runner_id) {
        Ok(session) => session,
        Err(error) if error.code == homeboy_core::error::ErrorCode::ConfigInvalidJson => None,
        Err(error) => return Err(error),
    };
    let mut pending_replacement = replacement_journal::pending_replacement(runner_id)?;
    let mut replacement_operation_id = None;
    if let Some(pending) = pending_replacement.as_ref() {
        if let Ok(mut observed) = remote_daemon_status(&client, homeboy, runner_id) {
            probe_remote_daemon_endpoint(&client, &mut observed, Some(runner_id));
            let exact = observed.daemon.as_ref().is_some_and(|daemon| {
                daemon.lease_id == pending.remote_daemon_lease_id
                    && daemon.pid == pending.remote_daemon_pid
                    && pending.remote_daemon_address.as_deref() == Some(daemon.address.as_str())
            });
            let exact_dead =
                exact && observed.stale_reason_code == Some(DaemonStaleReasonCode::PidDead);
            let authoritatively_superseded = !exact
                && observed.fresh
                && observed.endpoint_probe_error.is_none()
                && observed.daemon.as_ref().is_some_and(|daemon| {
                    daemon
                        .lease_id
                        .as_deref()
                        .is_some_and(|lease| !lease.is_empty())
                        && daemon.pid.is_some()
                        && parse_loopback_daemon_addr(&daemon.address).is_ok()
                });
            let exact_unhealthy_idle =
                exact && observed.endpoint_probe_error.is_some() && observed.active_jobs == 0;
            if exact_dead || authoritatively_superseded || exact_unhealthy_idle {
                if exact_unhealthy_idle {
                    previous_session = Some(pending.clone());
                }
                replacement_operation_id =
                    Some(replacement_journal::retire_pending_replacement(runner_id)?);
                pending_replacement = None;
            }
        }
    }
    // This write precedes every remote mutation. A retry reuses the same key
    // even when the SSH command completed but its response was lost.
    let replacement_operation_id = match replacement_operation_id {
        Some(operation_id) => operation_id,
        None => replacement_journal::replacement_operation(runner_id)?,
    };

    // Recovery creates a new immutable daemon. Its endpoint, not the
    // previous session, is the only safe reconnect target for this attempt.
    let mut recovery_daemon = pending_replacement
        .as_ref()
        .map(remote_daemon_from_session)
        .transpose()?;
    // A journaled command means the controller crossed the remote mutation
    // boundary but did not durably receive B's coordinates. Replay it before
    // inspecting A or selecting any ordinary replacement path.
    if recovery_daemon.is_none() {
        let replay = replacement_journal::replacement_operation_replay(runner_id)?;
        // An explicit recovery intent is authoritative over the stale automatic
        // ensure-running replay it is meant to resolve. Its exact validation
        // still runs below before the replay is terminalized.
        let replay = replay.filter(|(kind, _)| {
            should_replay_pending_replacement(kind, live_lease_expectation.is_some())
        });
        if let Some((kind, command)) = replay {
            let command = if kind == "ensure-running" {
                if let Err(error) = negotiate_ensure_running_operation_id(
                    Some(&replacement_operation_id),
                    daemon_recovery_capabilities,
                ) {
                    return Ok(failed_connect(
                        runner_id,
                        session_path,
                        RunnerFailureKind::DaemonStartupFailure,
                        error,
                    ));
                }
                let command =
                    remote_daemon_ensure_running_command(homeboy, Some(&replacement_operation_id));
                // Rebind the durable command to the verified selected binary
                // before crossing the replay mutation boundary.
                replacement_journal::record_replacement_operation_replay(
                    runner_id,
                    "ensure-running",
                    &command,
                )?;
                command
            } else {
                command
            };
            let output = fenced_remote_mutation(
                runner_id,
                "replay_replacement_operation",
                &client,
                &command,
                REMOTE_REPLACEMENT_REPLAY_TIMEOUT,
            );
            if !output.success {
                return Ok(failed_connect(
                    runner_id,
                    session_path,
                    RunnerFailureKind::DaemonStartupFailure,
                    format!(
                        "replay pending replacement operation `{kind}`: {}",
                        command_failure_message("remote operation failed", &output)
                    ),
                ));
            }
            let envelope = parse_envelope(&output.stdout).map_err(|error| {
                Error::internal_json(
                    error.to_string(),
                    Some("parse pending replacement replay".to_string()),
                )
            })?;
            if !envelope.success {
                return Ok(failed_connect(
                    runner_id,
                    session_path,
                    RunnerFailureKind::DaemonStartupFailure,
                    format!("pending replacement operation `{kind}` returned an error envelope"),
                ));
            }
            match kind.as_str() {
                "ensure-running" => {
                    let receipt: DaemonStartResult =
                        serde_json::from_value(envelope.data.ok_or_else(|| {
                            Error::internal_unexpected(
                                "remote ensure-running replay returned no receipt",
                            )
                        })?)
                        .map_err(|error| {
                            Error::internal_json(
                                error.to_string(),
                                Some("parse pending ensure-running replay".to_string()),
                            )
                        })?;
                    recovery_daemon = Some(remote_daemon_from_recovery(
                        &receipt,
                        &configured_build_identity,
                    ));
                }
                _ => {
                    return Ok(failed_connect(
                        runner_id,
                        session_path,
                        RunnerFailureKind::DaemonStartupFailure,
                        "pending replacement operation has an unsupported replay kind".to_string(),
                    ))
                }
            }
        }
    }
    // The remote recovery response is the first point at which B's immutable
    // coordinates exist. Journal them before opening a tunnel so interruption
    // retries can authenticate B rather than touching the prior daemon.
    if pending_replacement.is_none() {
        if let Some(daemon) = recovery_daemon.as_ref() {
            replacement_journal::record_pending_replacement(
                runner_id,
                &pending_replacement_session(
                    runner_id,
                    &server_id,
                    daemon,
                    &version,
                    &configured_build_identity,
                    identity.machine_id.as_deref(),
                )?,
            )?;
        }
    }
    let daemon = match recovery_daemon {
        Some(daemon) => Ok(daemon),
        // Normal reconnects must inspect the live daemon first: a reachable,
        // compatible daemon reattaches, while an idle stale daemon
        // follows ReplaceIdleStale instead of bypassing its fenced lifecycle.
        None => crate::admission_fence::with_admission_fence(
            runner_id,
            "ensure_remote_daemon",
            |admission_fence| {
                ensure_remote_daemon(remote_daemon::RemoteDaemonEnsureRequest {
                    client: &client,
                    homeboy,
                    runner_id,
                    previous_session: previous_session.as_ref(),
                    configured_identity: &configured_build_identity,
                    live_lease_expectation,
                    replacement_operation_id: Some(&replacement_operation_id),
                    admission_fence,
                    registry_lock_held: false,
                    daemon_recovery_capabilities,
                })
            },
        ),
    };
    let Ok(daemon) = daemon else {
        let error = daemon.expect_err("failed daemon connection has an error");
        let failure_evidence_ref = error
            .details
            .get("failure_evidence_ref")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok());
        let (mut report, exit_code) = failed_connect(
            runner_id,
            session_path,
            RunnerFailureKind::DaemonStartupFailure,
            error.message,
        );
        if let Some(evidence) = report.failure_evidence.as_mut() {
            evidence.failure_evidence_ref = failure_evidence_ref;
            evidence.classification = error
                .details
                .get("classification")
                .and_then(Value::as_str)
                .unwrap_or("daemon_bootstrap_failure")
                .to_string();
            evidence.remote_start_command =
                Some(remote_daemon::remote_daemon_ensure_running_command(
                    homeboy,
                    Some(&replacement_operation_id),
                ));
            evidence.tunnel_state = Some("not_established".to_string());
            if let Some(action) = error
                .details
                .get("safe_next_action")
                .and_then(Value::as_str)
                .filter(|action| action.starts_with("homeboy "))
            {
                evidence.recovery_command = action.to_string();
            }
        }
        return Ok((report, exit_code));
    };

    // Ordinary ensure-running and exact-owner replacement also cross the
    // mutation boundary. Persist the returned immutable coordinates before
    // opening a tunnel so health or endpoint-identity failure can never strand
    // an unpublished daemon.
    if pending_replacement.is_none()
        && replacement_journal::replacement_operation_replay(runner_id)?.is_some()
    {
        replacement_journal::record_pending_replacement(
            runner_id,
            &pending_replacement_session(
                runner_id,
                &server_id,
                &daemon,
                &version,
                &configured_build_identity,
                identity.machine_id.as_deref(),
            )?,
        )?;
    }

    let expected_version = daemon.version.clone().unwrap_or(version.clone());
    let expected_identity = daemon
        .build_identity
        .clone()
        .unwrap_or(configured_build_identity.clone());
    // An automatic adoption carries the same compare-and-swap coordinates an
    // operator would have passed to `--adopt-live-lease` (#19458).
    let adopted_replaced_lease = daemon.adopted_replaced_lease.clone();
    let adopted_lease_id = daemon.lease_id.clone();
    let adopted_coordinates = adopted_replaced_lease
        .as_ref()
        .and(adopted_lease_id.as_deref().zip(daemon.pid));
    let live_lease_expectation = live_lease_expectation.or(adopted_coordinates);
    let connection = connect_remote_daemon(connection_daemon::RemoteDaemonConnectRequest {
        owner_bound: false,
        server: &server,
        homeboy,
        daemon,
        expected_version: &expected_version,
        expected_identity: &expected_identity,
        runner_id,
        session_path: &session_path,
        // A live-lease adoption, explicit or automatic, names the exact daemon
        // to attach, so it never replaces it.
        unresponsive_recovery: live_lease_expectation.is_none().then_some(
            connection_daemon::UnresponsiveDaemonRecovery {
                client: &client,
                server_id: &server_id,
                replacement_operation_id: &replacement_operation_id,
                daemon_recovery_capabilities,
            },
        ),
    });
    let connection_daemon::RemoteDaemonConnection {
        local_port,
        tunnel_pid,
        tunnel_process_start_identity,
        local_url,
        daemon,
        replaced_unresponsive,
    } = match connection {
        Ok(connection) => connection,
        Err(report) => return Ok(*report),
    };
    // Proxy exposure belongs to explicitly requesting jobs. Connecting a runner
    // must not capture an ambient controller endpoint or create an idle tunnel.
    let proxy_forward = None;

    let remote_daemon_lease_id = daemon.lease_id.clone();
    if let Err(error) = verify_live_lease_adoption(
        &client,
        homeboy,
        runner_id,
        live_lease_expectation,
        &daemon,
        &expected_identity,
    ) {
        return Ok(session_write_failure_report(
            runner_id,
            session_path,
            error,
            tunnel_pid,
            tunnel_process_start_identity.as_ref(),
        ));
    }
    if live_lease_expectation.is_some() {
        replacement_journal::terminalize_ensure_running_replay_for_live_lease_adoption(runner_id)?;
    }
    let connection_warning = match (replaced_unresponsive, adopted_replaced_lease.as_deref()) {
        (Some(replaced), _) => Some(replaced.report_warning(&daemon)),
        (None, Some(previous_lease)) => {
            Some(adopted_replaced_lease_warning(previous_lease, &daemon))
        }
        (None, None) => daemon
            .inspected_freshness
            .as_ref()
            .and_then(|report| stale_reattach_warning_for_report(&runner.id, report)),
    };
    let session = RunnerSession {
        runner_id: runner.id.clone(),
        mode: RunnerTunnelMode::DirectSsh,
        role: RunnerSessionRole::Controller,
        server_id: Some(server_id),
        controller_id: Some(controller_id()),
        broker_url: None,
        remote_daemon_address: Some(daemon.address),
        local_port: Some(local_port),
        local_url: Some(local_url),
        tunnel_pid,
        tunnel_process_start_identity,
        proxy_forward,
        remote_daemon_pid: daemon.pid,
        remote_daemon_lease_id,
        homeboy_version: expected_version,
        homeboy_build_identity: Some(expected_identity),
        machine_id: identity.machine_id.clone(),
        connected_at: Utc::now().to_rfc3339(),
        worker_identity: None,
        worker_pid: None,
        last_seen_at: None,
    };
    // The tunnel health check above re-proved the exact remote lease and PID.
    // Settle the replacement journal, then publish the authenticated daemon as
    // the runner's one current session.
    if let Err(error) = promotion_lease
        .assert_generation()
        .and_then(|_| replacement_journal::promote_pending_replacement(runner_id, &session))
        .and_then(|_| write_session(&session))
    {
        if let Some(proxy_forward) = &session.proxy_forward {
            terminate_tunnel_with_identity(
                proxy_forward.tunnel_pid,
                proxy_forward.tunnel_process_start_identity.as_ref(),
                homeboy_core::process::process_start_identity,
                terminate_pid,
            );
        }
        return Ok(session_write_failure_report(
            runner_id,
            session_path,
            error,
            session.tunnel_pid,
            session.tunnel_process_start_identity.as_ref(),
        ));
    }

    // A newly authenticated admission owner may unblock durable Cooks. The
    // registered orchestration driver belongs to the controller process; builds
    // without agent-task support resolve this as an inert no-op.
    drop(promotion_lease);
    super::runner_probe_gate::invalidate_runner_probes(runner_id);
    Ok((
        RunnerConnectReport {
            runner_id: runner.id,
            mode: Some(session.mode.clone()),
            role: Some(session.role.clone()),
            connected: true,
            recorded: None,
            local_url: session.local_url.clone(),
            broker_url: None,
            controller_id: None,
            remote_daemon_address: session.remote_daemon_address.clone(),
            tunnel_pid: session.tunnel_pid,
            remote_daemon_pid: session.remote_daemon_pid,
            connection_warning,
            homeboy_version: Some(session.homeboy_version.clone()),
            homeboy_build_identity: session.homeboy_build_identity.clone(),
            session_path: Some(session_path.display().to_string()),
            failure_kind: None,
            failure_message: None,
            failure_evidence: None,
            binary_convergence: None,
        },
        0,
    ))
}

fn remote_daemon_from_recovery(
    replacement: &DaemonStartResult,
    configured_build_identity: &str,
) -> RemoteDaemon {
    RemoteDaemon {
        address: replacement.address.clone(),
        pid: Some(replacement.pid),
        lease_id: Some(replacement.lease_id.clone()),
        version: None,
        build_identity: Some(configured_build_identity.to_string()),
        inspected_freshness: None,
        adopted_replaced_lease: None,
    }
}

fn remote_daemon_from_session(session: &RunnerSession) -> Result<RemoteDaemon> {
    let address = session.remote_daemon_address.clone().ok_or_else(|| {
        Error::validation_invalid_argument(
            "pending_replacement",
            "pending replacement has no address",
            None,
            None,
        )
    })?;
    let lease_id = session.remote_daemon_lease_id.clone().ok_or_else(|| {
        Error::validation_invalid_argument(
            "pending_replacement",
            "pending replacement has no lease",
            None,
            None,
        )
    })?;
    let pid = session.remote_daemon_pid.ok_or_else(|| {
        Error::validation_invalid_argument(
            "pending_replacement",
            "pending replacement has no PID",
            None,
            None,
        )
    })?;
    Ok(RemoteDaemon {
        address,
        pid: Some(pid),
        lease_id: Some(lease_id),
        version: None,
        build_identity: session.homeboy_build_identity.clone(),
        inspected_freshness: None,
        adopted_replaced_lease: None,
    })
}

fn pending_replacement_session(
    runner_id: &str,
    server_id: &str,
    daemon: &RemoteDaemon,
    version: &str,
    identity: &str,
    machine_id: Option<&str>,
) -> Result<RunnerSession> {
    Ok(RunnerSession {
        runner_id: runner_id.to_string(),
        mode: RunnerTunnelMode::DirectSsh,
        role: RunnerSessionRole::Controller,
        server_id: Some(server_id.to_string()),
        controller_id: None,
        broker_url: None,
        remote_daemon_address: Some(daemon.address.clone()),
        local_port: None,
        local_url: None,
        tunnel_pid: None,
        tunnel_process_start_identity: None,
        proxy_forward: None,
        remote_daemon_pid: daemon.pid,
        remote_daemon_lease_id: daemon.lease_id.clone(),
        homeboy_version: version.to_string(),
        homeboy_build_identity: Some(identity.to_string()),
        machine_id: machine_id.map(str::to_string),
        connected_at: Utc::now().to_rfc3339(),
        worker_identity: None,
        worker_pid: None,
        last_seen_at: None,
    })
}

fn verify_live_lease_adoption(
    client: &SshClient,
    homeboy: &str,
    runner_id: &str,
    expectation: Option<(&str, u32)>,
    connected_daemon: &RemoteDaemon,
    expected_identity: &str,
) -> std::result::Result<(), Error> {
    let Some((expected_lease, expected_pid)) = expectation else {
        return Ok(());
    };
    let mut status =
        remote_daemon_status(client, homeboy, runner_id).map_err(Error::internal_unexpected)?;
    probe_remote_daemon_endpoint(client, &mut status, None);
    if let Some(message) = live_lease_adoption_mismatch(
        &status,
        expected_lease,
        expected_pid,
        connected_daemon,
        expected_identity,
    ) {
        return Err(Error::validation_invalid_argument(
            "adopt_live_lease",
            message,
            None,
            None,
        ));
    }
    Ok(())
}

fn live_lease_adoption_mismatch(
    status: &RemoteDaemonStatus,
    expected_lease: &str,
    expected_pid: u32,
    connected_daemon: &RemoteDaemon,
    expected_identity: &str,
) -> Option<String> {
    // Explicit adoption proves continuity by identity, not freshness.
    let reason = if !status.reachable {
        "live daemon is not reachable".to_string()
    } else if let Some(error) = status.endpoint_probe_error.as_deref() {
        format!("live daemon endpoint identity/jobs probe failed: {error}")
    } else if let Some(daemon) = status.daemon.as_ref() {
        let live_lease = daemon.lease_id.as_deref().unwrap_or("unavailable");
        let display_pid =
            |pid: Option<u32>| pid.map_or_else(|| "unavailable".to_string(), |pid| pid.to_string());
        if daemon.lease_id.as_deref() != Some(expected_lease) {
            format!("live lease `{live_lease}` does not match requested lease `{expected_lease}`")
        } else if daemon.pid != Some(expected_pid) {
            let live_pid = display_pid(daemon.pid);
            format!("live PID `{live_pid}` does not match requested PID `{expected_pid}`")
        } else if daemon.lease_id != connected_daemon.lease_id {
            let connected_lease = connected_daemon
                .lease_id
                .as_deref()
                .unwrap_or("unavailable");
            format!("live lease `{live_lease}` does not match connected lease `{connected_lease}`")
        } else if daemon.pid != connected_daemon.pid {
            let live_pid = display_pid(daemon.pid);
            let connected_pid = display_pid(connected_daemon.pid);
            format!("live PID `{live_pid}` does not match connected PID `{connected_pid}`")
        } else if daemon.build_identity.as_deref().map(str::trim) != Some(expected_identity.trim())
        {
            let live_identity = daemon.build_identity.as_deref().unwrap_or("unavailable");
            format!("live build identity `{live_identity}` does not match expected build identity `{expected_identity}`")
        } else {
            return None;
        }
    } else {
        "no live daemon was reported".to_string()
    };
    Some(format!(
        "explicit live lease adoption revalidation failed: {reason}; no session state was changed"
    ))
}

fn should_replay_pending_replacement(kind: &str, adopt_live_lease: bool) -> bool {
    kind != "ensure-running" || !adopt_live_lease
}

fn session_write_failure_report(
    runner_id: &str,
    session_path: PathBuf,
    error: Error,
    tunnel_pid: Option<u32>,
    tunnel_process_start_identity: Option<&RunnerTunnelProcessStartIdentity>,
) -> (RunnerConnectReport, i32) {
    if let Some(pid) = tunnel_pid {
        terminate_tunnel_if_owned_parts(pid, tunnel_process_start_identity);
    }
    failed_connect(
        runner_id,
        session_path,
        RunnerFailureKind::DaemonStartupFailure,
        format!(
            "persist runner session after daemon recovery: {}",
            error.message
        ),
    )
}

fn bounded_remote_failure_message(
    operation: &str,
    output: &homeboy_core::server::CommandOutput,
) -> String {
    if output.timed_out {
        format!(
            "{operation} timed out after {}s; retry the exact runner connect command",
            REMOTE_RUNNER_CONNECT_TIMEOUT.as_secs()
        )
    } else {
        command_failure_message(&format!("{operation} failed"), output)
    }
}

fn fenced_remote_mutation(
    runner_id: &str,
    operation_name: &str,
    client: &SshClient,
    command: &str,
    timeout: Duration,
) -> homeboy_core::server::CommandOutput {
    match crate::admission_fence::with_admission_fence(runner_id, operation_name, |fence| {
        if let Some(fence) = fence {
            return Err(Error::validation_invalid_argument(
                    "reconnect",
                    format!(
                        "runner `{runner_id}` has {} unresolved active job(s); refusing daemon recovery before terminal job evidence is available",
                        fence.active_job_count,
                    ),
                    Some(runner_id.to_string()),
                    None,
                ));
        }
        Ok(client.execute_with_timeout(command, timeout))
    }) {
        Ok(output) => output,
        Err(error) => homeboy_core::server::CommandOutput {
            success: false,
            stdout: String::new(),
            stderr: error.message,
            exit_code: 1,
            timed_out: false,
            observation: Default::default(),
            child_resource: None,
        },
    }
}

pub fn status(runner_id: &str) -> Result<RunnerStatusReport> {
    status_until(
        runner_id,
        Instant::now() + crate::readonly_probe::readonly_probe_timeout(),
    )
}

/// Capture the runner's current session status under one caller-owned
/// deadline. Network observations must share this budget so diagnostic
/// callers retain their envelope even when individual endpoints stall.
pub(crate) fn status_until(runner_id: &str, deadline: Instant) -> Result<RunnerStatusReport> {
    status_until_with_controller_scope(runner_id, deadline, false)
}

/// Refresh must prove this controller's transport, not borrow a peer's live
/// session when its own tunnel was lost during restart or lease rebind.
pub(crate) fn status_current_controller(runner_id: &str) -> Result<RunnerStatusReport> {
    status_until_with_controller_scope(
        runner_id,
        Instant::now() + crate::readonly_probe::readonly_probe_timeout(),
        true,
    )
}

fn status_until_with_controller_scope(
    runner_id: &str,
    deadline: Instant,
    current_controller_only: bool,
) -> Result<RunnerStatusReport> {
    let runner = load(runner_id)?;
    let session_path = session_path(runner_id)?;
    // Status is an observation path. In particular, a stale direct-SSH record
    // must be reported as disconnected rather than triggering tunnel recovery.
    // Recovery can wait on shared control-plane state and may open a tunnel, so
    // it belongs to explicit connect/admission operations instead.
    let (session, state) = if current_controller_only {
        session_store::read_current_session_for_status_until(runner_id, deadline)?
    } else {
        read_session_for_status_until(runner_id, deadline)?
    };
    let connected = state == RunnerSessionState::Connected;
    let (stale_daemon, configured_job_binary_build_identity) =
        stale_daemon_warning_until(&runner, session.as_ref(), connected, deadline)?;
    let direct_observation = session
        .as_ref()
        .filter(|session| connected && session.local_url.is_some())
        .map(|session| describe_direct_runner_until(runner_id, session, deadline));
    let local_daemon_freshness = match &direct_observation {
        Some(Ok(observation)) => Some(observation.freshness.clone()),
        Some(Err(error)) => Some(direct_observation_failure_freshness(runner_id, error)),
        None => runner_daemon_freshness_until(&runner, session.as_ref(), connected, deadline)?,
    };
    let mut daemon_freshness = local_daemon_freshness
        .or_else(|| remote_daemon_recovery_freshness_until(runner_id, &runner, deadline));
    // Direct describe and tunneled health observations must use the same
    // configured thresholds that the exec descriptor sends to the daemon.
    if let Some(paths) = daemon_freshness
        .as_mut()
        .and_then(|report| report.runtime_paths.as_mut())
    {
        paths.apply_pressure_thresholds(runner.settings.pressure_thresholds.clone());
    }
    let active_job_source = session.as_ref().and_then(active_runner_job_source);
    let direct_daemon_active_jobs =
        matches!(active_job_source, Some(RunnerActiveJobSource::DirectDaemon))
            .then(|| {
                daemon_freshness
                    .as_ref()
                    .map(|freshness| freshness.active_jobs)
            })
            .flatten();
    let (active_jobs, stale_jobs, active_job_state, active_job_error) = if let Some(observation) =
        direct_observation
    {
        match observation {
            Ok(observation) => (
                observation.active_jobs,
                observation.stale_jobs,
                RunnerActiveJobState::Available,
                None,
            ),
            Err(error) => (
                Vec::new(),
                Vec::new(),
                RunnerActiveJobState::Unavailable,
                Some(RunnerActiveJobError {
                    code: if describe_capability_missing(&error) {
                        PRE_DESCRIBE_CAPABILITY_MISSING.to_string()
                    } else if crate::observation_health::is_observation_unavailable_error(&error) {
                        crate::observation_health::OBSERVATION_UNAVAILABLE.to_string()
                    } else {
                        error.code.as_str().to_string()
                    },
                    message: error.message,
                }),
            ),
        }
    } else if connected {
        match session.as_ref() {
            Some(session) => match runner_jobs_until(runner_id, session, deadline) {
                Ok((active_jobs, mut stale_jobs)) => {
                    // `/jobs` is the daemon's typed ownership snapshot. A
                    // separate freshness read can straddle a job transition,
                    // so never turn its stale count into a phantom owner.
                    if should_infer_child_run_orphans(active_jobs.len(), direct_daemon_active_jobs)
                    {
                        stale_jobs.extend(orphaned_child_run_jobs_until(
                            runner_id,
                            session,
                            &active_jobs,
                            deadline,
                        ));
                    }
                    (
                        active_jobs,
                        stale_jobs,
                        RunnerActiveJobState::Available,
                        None,
                    )
                }
                Err(err) => (
                    Vec::new(),
                    Vec::new(),
                    RunnerActiveJobState::Unavailable,
                    Some(RunnerActiveJobError {
                        code: err.code.as_str().to_string(),
                        message: err.message,
                    }),
                ),
            },
            None => (
                Vec::new(),
                Vec::new(),
                RunnerActiveJobState::NotQueried,
                None,
            ),
        }
    } else {
        (
            Vec::new(),
            Vec::new(),
            RunnerActiveJobState::NotQueried,
            None,
        )
    };
    if let (Some(freshness), Some(_direct_daemon_active_jobs)) =
        (daemon_freshness.as_mut(), direct_daemon_active_jobs)
    {
        // The typed `/jobs` response is the inspectable ownership snapshot.
        // Reconcile a mismatched freshness read to it without cancelling any
        // known job or synthesizing an uninspectable owner.
        freshness.active_jobs = active_jobs.len();
    }
    let selected_active_job_count =
        reconciled_active_job_count(active_jobs.len(), direct_daemon_active_jobs);
    // This is strictly the selected daemon's live count.
    let active_job_count = selected_active_job_count;
    let stale_runner_job_count = stale_jobs.len();
    let active_runner_jobs = active_jobs.iter().map(Into::into).collect();
    let stale_runner_jobs = stale_jobs.iter().map(Into::into).collect();
    let status = RunnerStatusReport {
        runner_id: runner_id.to_string(),
        connected,
        state,
        session,
        stale_daemon,
        configured_job_binary_build_identity,
        daemon_freshness,
        active_jobs,
        active_runner_jobs,
        stale_runner_jobs,
        active_job_count,
        stale_runner_job_count,
        active_job_state,
        active_job_source,
        active_job_error,
        active_job_recovery_evidence: None,
        recent_observation_failure: crate::observation_health::recent_observation_failure(
            runner_id,
        ),
        session_path: session_path.display().to_string(),
    };
    Ok(status)
}

/// Apply the bounded reconciliation that status intentionally only projects.
/// This is an explicit lifecycle command because it may persist the current
/// session's observed daemon metadata and settle its terminal jobs. The
/// returned report is a fresh postcondition observation.
pub fn reconcile_status(runner_id: &str) -> Result<RunnerStatusReport> {
    let runner = load(runner_id)?;
    let mut report = status(runner_id)?;
    // Terminal-job settlement needs a live session transport; a disconnected
    // runner reports its reconnect action from the observation instead.
    if !report.connected {
        return Ok(report);
    }
    reconcile_session_metadata_with_observed_daemon(&runner, &mut report.session, true)?;
    reconcile_terminal_jobs(runner_id)?;
    // Jobs admitted before this observation started are terminal once the
    // session's daemon reports zero active jobs.
    let observed_since_ms = Utc::now().timestamp_millis();
    let postcondition = status(runner_id)?;
    if postcondition.connected
        && postcondition.active_job_state == RunnerActiveJobState::Available
        && postcondition.active_job_count == 0
    {
        crate::runner_state_lock::with_runner_registry_lock(runner_id, || {
            crate::admission_fence::release_admitted_jobs_observed_idle_locked(
                runner_id,
                observed_since_ms,
            )
        })?;
    }
    Ok(postcondition)
}

/// The result of a reconcile that was allowed to apply the operator's
/// workload-absence attestation: the post-attestation status plus the exact
/// remote attestation that ran, if one did.
#[derive(Debug)]
pub struct RunnerReconcileWithAttestationOutcome {
    pub status: RunnerStatusReport,
    pub attested: Option<dead_lease_attestation::RemoteAttestedReconcileApplied>,
}

/// Reconcile a runner, and when the session's daemon lacks ownership evidence
/// for its active jobs, apply the operator's workload-absence attestation
/// (`daemon recover --attest-absent` on the runner, bound to the jobs its
/// lifecycle plan names), then re-run the reconcile (#15556, #17429).
///
/// Without the blocker this is exactly [`reconcile_status`]. A refusal from the
/// runner side — a recorded child, a live generation, or an out-of-scope job —
/// is surfaced verbatim and nothing is retried.
pub fn reconcile_status_with_remote_attestation(
    runner_id: &str,
) -> Result<RunnerReconcileWithAttestationOutcome> {
    let first = reconcile_status(runner_id)?;
    if !dead_lease_attestation::blocked_by_daemon_ownership_evidence(&first) {
        return Ok(RunnerReconcileWithAttestationOutcome {
            status: first,
            attested: None,
        });
    }
    let attested = dead_lease_attestation::run_attested_dead_lease_reconcile(runner_id)?;
    // The fresh observation is the authoritative postcondition: the attested
    // recovery terminalized the exact job set, so the same reconcile that was
    // blocked now reports the recovered state.
    Ok(RunnerReconcileWithAttestationOutcome {
        status: reconcile_status(runner_id)?,
        attested: Some(attested),
    })
}

/// Return the controller-side session projection with bounded liveness
/// observation, without reconnecting or reconciling the daemon.
pub fn persisted_status(runner_id: &str) -> Result<RunnerStatusReport> {
    persisted_status_until(
        runner_id,
        std::time::Instant::now() + crate::readonly_probe::readonly_probe_timeout(),
    )
}

/// Return the persisted session projection under one caller-owned deadline.
/// This is intentionally observation-only: recovery may read a stale record,
/// but every direct-session liveness probe receives only the time remaining.
pub fn persisted_status_until(
    runner_id: &str,
    deadline: std::time::Instant,
) -> Result<RunnerStatusReport> {
    let session_path = session_path(runner_id)?;
    let (session, state) = read_session_for_status_until(runner_id, deadline)?;
    Ok(RunnerStatusReport {
        runner_id: runner_id.to_string(),
        connected: state == RunnerSessionState::Connected,
        state,
        session,
        stale_daemon: None,
        configured_job_binary_build_identity: None,
        daemon_freshness: None,
        active_jobs: Vec::new(),
        active_runner_jobs: Vec::new(),
        stale_runner_jobs: Vec::new(),
        active_job_count: 0,
        stale_runner_job_count: 0,
        active_job_state: RunnerActiveJobState::NotQueried,
        active_job_source: None,
        active_job_error: None,
        active_job_recovery_evidence: None,
        recent_observation_failure: None,
        session_path: session_path.display().to_string(),
    })
}

/// Bounded, observation-only doctor projection. Unlike `status`, this never
/// reconciles jobs, sessions, or tunnels, but a disconnected
/// session still receives remote lease recovery evidence when SSH is available.
pub fn diagnostic_status(runner_id: &str) -> Result<RunnerStatusReport> {
    let mut report = persisted_status(runner_id)?;
    if !report.connected {
        let runner = load(runner_id)?;
        report.daemon_freshness = remote_daemon_recovery_freshness(runner_id, &runner);
    }
    Ok(report)
}

fn capture_tunnel_process_start_identity(
    pid: Option<u32>,
) -> Result<Option<RunnerTunnelProcessStartIdentity>> {
    let Some(pid) = pid else {
        return Ok(None);
    };
    let identity = homeboy_core::process::process_start_identity(pid)
        .map_err(|error| {
            Error::internal_unexpected(format!("capture tunnel process identity: {error}"))
        })?
        .ok_or_else(|| {
            Error::internal_unexpected("new tunnel exited before its process identity was captured")
        })?;
    Ok(Some(match identity {
        homeboy_core::process::ProcessStartIdentity::Linux { starttime_ticks } => {
            RunnerTunnelProcessStartIdentity::Linux { starttime_ticks }
        }
        homeboy_core::process::ProcessStartIdentity::Macos {
            start_seconds,
            start_microseconds,
        } => RunnerTunnelProcessStartIdentity::Macos {
            start_seconds,
            start_microseconds,
        },
    }))
}

pub(crate) fn terminate_tunnel_if_owned(session: &RunnerSession) {
    if let Some(pid) = session.tunnel_pid {
        terminate_tunnel_if_owned_parts(pid, session.tunnel_process_start_identity.as_ref());
    }
    if let Some(proxy_forward) = &session.proxy_forward {
        terminate_tunnel_with_identity(
            proxy_forward.tunnel_pid,
            proxy_forward.tunnel_process_start_identity.as_ref(),
            homeboy_core::process::process_start_identity,
            terminate_pid,
        );
    }
}

pub(super) fn terminate_tunnel_if_owned_parts(
    pid: u32,
    expected_identity: Option<&RunnerTunnelProcessStartIdentity>,
) {
    terminate_tunnel_with_identity(
        pid,
        expected_identity,
        homeboy_core::process::process_start_identity,
        terminate_pid,
    );
}

fn terminate_tunnel_with_identity<Inspect, Terminate>(
    pid: u32,
    expected_identity: Option<&RunnerTunnelProcessStartIdentity>,
    inspect: Inspect,
    terminate: Terminate,
) where
    Inspect:
        Fn(u32) -> std::result::Result<Option<homeboy_core::process::ProcessStartIdentity>, String>,
    Terminate: Fn(u32),
{
    let actual_identity = inspect(pid).ok().flatten().map(|identity| match identity {
        homeboy_core::process::ProcessStartIdentity::Linux { starttime_ticks } => {
            RunnerTunnelProcessStartIdentity::Linux { starttime_ticks }
        }
        homeboy_core::process::ProcessStartIdentity::Macos {
            start_seconds,
            start_microseconds,
        } => RunnerTunnelProcessStartIdentity::Macos {
            start_seconds,
            start_microseconds,
        },
    });
    if matches!((expected_identity, actual_identity.as_ref()), (Some(expected), Some(actual)) if expected == actual)
    {
        terminate(pid);
    }
}

/// Resolve a direct-SSH session for work admission. A readiness observation can
/// become stale when its controller-owned tunnel exits before submission.
/// Admission then re-establishes only the transport to the recorded daemon
/// through [`ensure_transport`], which proves the lease and PID before it
/// replaces the local tunnel record and never restarts the daemon; see
/// [`reach_runner`].
pub(crate) fn status_for_admission(runner_id: &str) -> Result<RunnerStatusReport> {
    status_for_admission_with(runner_id, status, reach_runner)
}

/// Resolve the immutable identity of the executable that will start runner-side
/// Homeboy jobs. Lab admission uses this instead of the controller build when
/// validating a direct SSH daemon.
pub(crate) fn configured_runner_homeboy_build_identity(
    runner: &Runner,
    homeboy: &str,
) -> Result<Option<String>> {
    let Some((_server_id, _server, client)) = resolve_ssh_runner(runner)? else {
        return Ok(None);
    };

    Ok(
        bounded_remote_homeboy_identity(&client, homeboy, Some(&runner.id))
            .ok()
            .and_then(|identity| identity.build_identity),
    )
}

pub(crate) use remote_daemon::StagingIdentityScope;

pub(crate) fn configured_runner_homeboy_handshake_evidence(
    runner: &Runner,
    homeboy: &str,
) -> Result<
    Option<(
        homeboy_lab_contract::LabRuntimeIdentity,
        Vec<homeboy_lab_contract::LabCapabilityVersion>,
    )>,
> {
    let Some((_server_id, _server, client)) = resolve_ssh_runner(runner)? else {
        return Ok(None);
    };
    bounded_remote_homeboy_identity(&client, homeboy, Some(&runner.id))
        .map(|identity| identity.handoff)
        .map_err(|error| admission_probe_unavailable("runner_command", error))
}

/// Probe failures are transport/observation failures, not evidence of an
/// incompatible capability contract. Cook retries these before provider work.
pub(crate) fn admission_probe_unavailable(probe: &str, error: impl std::fmt::Display) -> Error {
    let probe_error = error.to_string();
    Error::new(
        homeboy_core::error::ErrorCode::RunnerCapabilityMissing,
        format!("Lab admission {probe} probe unavailable: {probe_error}"),
        serde_json::json!({
            "admission_cause_class": "admission_probe_unavailable",
            "rejection_code": homeboy_lab_contract::LabAdmissionRejection::AdmissionProbeUnavailable,
            "probe": probe,
            "probe_error": probe_error,
        }),
    )
    .with_retryable(true)
    .with_hint("Retry Lab admission when the runner transport is available.")
}

/// One `/version` body from the daemon currently serving this session.
///
/// The daemon wraps every response in a `{"success", "data"}` envelope; this
/// returns the `data` payload so callers read capability keys directly
/// (#19474). A bare body (older daemons, test doubles) is returned unchanged.
pub(crate) fn daemon_version_body(local_url: &str) -> std::result::Result<Value, String> {
    connection_daemon::daemon_http_version_body_with_timeout(
        local_url,
        crate::readonly_probe::DEFAULT_READONLY_PROBE_TIMEOUT,
    )
    .map(unwrap_daemon_envelope)
}

fn unwrap_daemon_envelope(body: Value) -> Value {
    match body {
        Value::Object(mut map) if map.get("data").is_some_and(Value::is_object) => {
            map.remove("data").expect("checked data payload")
        }
        body => body,
    }
}

fn status_for_admission_with<Status, Reconnect>(
    runner_id: &str,
    mut status_fn: Status,
    mut reconnect: Reconnect,
) -> Result<RunnerStatusReport>
where
    Status: FnMut(&str) -> Result<RunnerStatusReport>,
    Reconnect: FnMut(&str) -> Result<()>,
{
    let status = status_fn(runner_id)?;
    // The tunnel can die between /health and /runner/describe. A connected
    // snapshot with unavailable observations is not ownership evidence: repair
    // transport before the caller evaluates daemon recovery policy.
    if status.connected && status.active_job_state != RunnerActiveJobState::Unavailable {
        return Ok(status);
    }

    reconnect(runner_id)?;
    status_fn(runner_id)
}

fn should_infer_child_run_orphans(
    typed_active_jobs: usize,
    direct_daemon_active_jobs: Option<usize>,
) -> bool {
    direct_daemon_active_jobs.is_none_or(|count| typed_active_jobs >= count)
}

/// Select the daemon's direct count when available. `/jobs` supplies ownership
/// details, but its controller-facing projection can lag a live daemon job.
fn reconciled_active_job_count(
    typed_job_count: usize,
    daemon_active_count: Option<usize>,
) -> usize {
    daemon_active_count.unwrap_or(typed_job_count)
}

/// A daemon freshness report is the daemon's own job count. A daemon can
/// authoritatively prove zero active jobs either by being restartable (a stale
/// daemon safe to stop/start) or by being freshly `Recoverable` — a healthy
/// remote daemon with zero authoritatively idle jobs whose controller session
/// was merely lost and can be reconnected (#8694). Both cases can safely
/// replace an unavailable typed `/jobs` view.
pub(crate) fn authoritative_zero_active_jobs(report: &RunnerStatusReport) -> bool {
    report.daemon_freshness.as_ref().is_some_and(|freshness| {
        freshness.active_jobs == 0
            && (freshness.restartable
                || freshness.recovery_evidence
                    == Some(homeboy_core::daemon::DaemonRecoveryEvidence::Recoverable))
    })
}

fn runner_daemon_freshness_until(
    runner: &Runner,
    session: Option<&RunnerSession>,
    connected: bool,
    deadline: Instant,
) -> Result<Option<homeboy_core::daemon::DaemonFreshnessReport>> {
    if !connected || runner.kind != RunnerKind::Ssh {
        return Ok(None);
    }
    let Some(session) = session else {
        return Ok(None);
    };
    let Some(local_url) = session.local_url.as_deref() else {
        return Ok(None);
    };
    let Some(timeout) = remaining_observation_budget(deadline) else {
        return Ok(None);
    };
    Ok(daemon_http_freshness_with_timeout(
        &runner.id,
        local_url,
        timeout.min(connection_daemon::HEALTH_PROBE_TIMEOUT),
    )
    .ok())
}

/// Preserve remote lease evidence when the controller-side daemon HTTP tunnel is unavailable.
fn remote_daemon_recovery_freshness(
    runner_id: &str,
    runner: &Runner,
) -> Option<DaemonFreshnessReport> {
    remote_daemon_recovery_freshness_until(
        runner_id,
        runner,
        Instant::now() + crate::readonly_probe::readonly_probe_timeout(),
    )
}

fn remote_daemon_recovery_freshness_until(
    runner_id: &str,
    runner: &Runner,
    deadline: Instant,
) -> Option<DaemonFreshnessReport> {
    if runner.kind != RunnerKind::Ssh {
        return None;
    }
    let homeboy = match remote_runner_homeboy_path(runner, "runner status") {
        Ok(homeboy) => homeboy,
        Err(error) => return Some(unavailable_recovery_freshness(runner_id, error.message)),
    };
    let (_, _, client) = match resolve_ssh_runner(runner) {
        Ok(Some(connection)) => connection,
        Ok(None) => return None,
        Err(error) => return Some(unavailable_recovery_freshness(runner_id, error.message)),
    };
    let Some(timeout) = remaining_observation_budget(deadline) else {
        return Some(observation_unavailable_freshness(
            "runner admission observation deadline exhausted before remote daemon recovery",
        ));
    };
    match remote_daemon::bounded_remote_daemon_status_with_timeout(
        &client, homeboy, runner_id, timeout,
    ) {
        Ok(mut status) => {
            if remaining_observation_budget(deadline).is_some() {
                remote_daemon::probe_remote_daemon_endpoint_until(
                    &client,
                    &mut status,
                    Some(runner_id),
                    deadline,
                );
            }
            Some(remote_daemon_recovery_freshness_from_status(
                runner_id, &status,
            ))
        }
        Err(error) => Some(unavailable_recovery_freshness(runner_id, error)),
    }
}

fn active_runner_job_source(session: &RunnerSession) -> Option<RunnerActiveJobSource> {
    if session.local_url.is_some() {
        Some(RunnerActiveJobSource::DirectDaemon)
    } else {
        None
    }
}

fn runner_jobs(
    runner_id: &str,
    session: &RunnerSession,
) -> Result<(Vec<ActiveRunnerJobSummary>, Vec<ActiveRunnerJobSummary>)> {
    runner_jobs_until(
        runner_id,
        session,
        Instant::now() + crate::readonly_probe::readonly_probe_timeout(),
    )
}

fn runner_jobs_until(
    runner_id: &str,
    session: &RunnerSession,
    deadline: Instant,
) -> Result<(Vec<ActiveRunnerJobSummary>, Vec<ActiveRunnerJobSummary>)> {
    let timeout = remaining_observation_budget(deadline).ok_or_else(|| {
        crate::observation_health::observation_unavailable_error(
            "runner admission observation deadline exhausted before typed jobs",
        )
    })?;
    let client = Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|err| Error::internal_unexpected(format!("build active job client: {err}")))?;
    runner_jobs_with_client(runner_id, session, &client, timeout)
}

pub(crate) struct DirectRunnerObservation {
    pub(crate) freshness: DaemonFreshnessReport,
    pub(crate) active_jobs: Vec<ActiveRunnerJobSummary>,
    pub(crate) stale_jobs: Vec<ActiveRunnerJobSummary>,
}

pub(crate) const PRE_DESCRIBE_CAPABILITY_MISSING: &str = "runner_observation_capability_missing";

fn describe_capability_missing(error: &Error) -> bool {
    error.code.as_str() == "validation.invalid_argument"
        && error.details["field"] == "path"
        && error.details["id"] == homeboy_runner_contract::RUNNER_API_DESCRIBE_PATH
}

/// Explicit upgrade evidence for a service which cannot yet describe itself.
/// This is never used by status or workload admission. Two owned health reads
/// bracket a complete typed job inventory; drift or uncertain work fails closed.
pub(crate) fn pre_describe_upgrade_status(
    status: &RunnerStatusReport,
) -> Result<RunnerStatusReport> {
    let session = status
        .session
        .as_ref()
        .filter(|session| session.mode == RunnerTunnelMode::DirectSsh)
        .ok_or_else(|| Error::internal_unexpected("upgrade requires a selected direct service"))?;
    let url = session
        .local_url
        .as_deref()
        .ok_or_else(|| Error::internal_unexpected("upgrade service endpoint is unavailable"))?;
    let pid = session
        .tunnel_pid
        .ok_or_else(|| Error::internal_unexpected("upgrade tunnel owner is unavailable"))?;
    let identity = session
        .tunnel_process_start_identity
        .as_ref()
        .ok_or_else(|| Error::internal_unexpected("upgrade tunnel ownership is unverified"))?;
    if !tunnel_process_is_owned_with_observation(pid, identity).0 {
        return Err(Error::internal_unexpected(
            "upgrade tunnel ownership changed",
        ));
    }
    let deadline = Instant::now() + crate::readonly_probe::readonly_probe_timeout();
    let health = |deadline| {
        let timeout = remaining_observation_budget(deadline)
            .ok_or_else(|| Error::internal_unexpected("upgrade observation deadline exhausted"))?;
        connection_daemon::daemon_health_report_with_timeout(url, timeout)
            .map_err(Error::internal_unexpected)
    };
    validate_pre_describe_upgrade_health(session, &health(deadline)?)?;
    let client = Client::builder()
        .timeout(remaining_observation_budget(deadline).ok_or_else(|| {
            Error::internal_unexpected("upgrade job observation deadline exhausted")
        })?)
        .build()
        .map_err(|error| Error::internal_unexpected(error.to_string()))?;
    let jobs = daemon_get(&client, url, RUNNER_JOB_INVENTORY_PATH)?;
    let active: Vec<ActiveRunnerJobSummary> =
        serde_json::from_value(jobs["body"]["active_runner_jobs"].clone()).map_err(|error| {
            Error::internal_unexpected(format!("upgrade active job inventory unavailable: {error}"))
        })?;
    let stale: Vec<ActiveRunnerJobSummary> =
        serde_json::from_value(jobs["body"]["stale_runner_jobs"].clone()).map_err(|error| {
            Error::internal_unexpected(format!("upgrade stale job inventory unavailable: {error}"))
        })?;
    if !active.is_empty() || !stale.is_empty() {
        return Err(Error::validation_invalid_argument(
            "reconnect",
            "service upgrade requires a proven idle job inventory",
            Some(status.runner_id.clone()),
            None,
        ));
    }
    let after = health(deadline)?;
    validate_pre_describe_upgrade_health(session, &after)?;
    let mut upgrade = status.clone();
    upgrade.daemon_freshness = Some(after.freshness);
    upgrade.active_job_state = RunnerActiveJobState::Available;
    upgrade.active_job_count = 0;
    upgrade.active_jobs.clear();
    upgrade.active_runner_jobs.clear();
    upgrade.stale_runner_jobs.clear();
    upgrade.stale_runner_job_count = 0;
    upgrade.active_job_error = None;
    Ok(upgrade)
}

fn validate_pre_describe_upgrade_health(
    session: &RunnerSession,
    health: &connection_daemon::DaemonHealthReport,
) -> Result<()> {
    if !health.freshness.fresh
        || health.freshness.active_jobs != 0
        || session
            .remote_daemon_lease_id
            .as_ref()
            .is_none_or(String::is_empty)
        || session.remote_daemon_pid.is_none()
        || session
            .homeboy_build_identity
            .as_ref()
            .is_none_or(String::is_empty)
        || health.freshness.lease_id != session.remote_daemon_lease_id
        || health.pid != session.remote_daemon_pid
        || health.build_identity != session.homeboy_build_identity
    {
        return Err(Error::validation_invalid_argument(
            "upgrade_ownership",
            "upgrade requires the selected fresh idle service lease, PID and build",
            Some(session.runner_id.clone()),
            None,
        ));
    }
    Ok(())
}

/// Classify a failed direct observation. A deadline or request timeout is a
/// retryable `observation_unavailable` result, never ownership evidence.
fn direct_observation_failure_freshness(runner_id: &str, error: &Error) -> DaemonFreshnessReport {
    if crate::observation_health::is_observation_unavailable_error(error) {
        return observation_unavailable_freshness(error.message.clone());
    }
    let mut freshness = unavailable_recovery_freshness(runner_id, error.message.clone());
    if describe_capability_missing(error) {
        freshness.stale_reason_code = None;
        freshness.ownership_evidence = Some("runner service observation capability is unavailable; explicit upgrade requires separate ownership verification".to_string());
    }
    freshness
}

pub(crate) fn observed_environment(
    runner_id: &str,
) -> Result<homeboy_runner_contract::RunnerEnvironment> {
    let session = read_session(runner_id)?
        .ok_or_else(|| Error::internal_unexpected("runner has no connected session"))?;
    let client = Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|error| Error::internal_unexpected(error.to_string()))?;
    let url = session
        .local_url
        .as_deref()
        .ok_or_else(|| Error::internal_unexpected("runner has no observation endpoint"))?;
    let data = daemon_get(
        &client,
        url,
        homeboy_runner_contract::RUNNER_API_DESCRIBE_PATH,
    )?;
    let body = data
        .get("body")
        .ok_or_else(|| Error::internal_unexpected("missing runner observation"))?;
    if session.remote_daemon_lease_id.as_deref() != body["lease_id"].as_str() {
        return Err(Error::internal_unexpected(
            "runner environment lease mismatch",
        ));
    }
    serde_json::from_value(body["environment"].clone())
        .map_err(|error| Error::internal_unexpected(format!("invalid runner environment: {error}")))
}

fn describe_direct_runner_until(
    runner_id: &str,
    session: &RunnerSession,
    deadline: Instant,
) -> Result<DirectRunnerObservation> {
    let timeout = remaining_observation_budget(deadline).ok_or_else(|| {
        crate::observation_health::observation_unavailable_error(
            "runner observation deadline exhausted",
        )
    })?;
    let client = Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|error| Error::internal_unexpected(error.to_string()))?;
    let data = daemon_get(
        &client,
        session.local_url.as_deref().expect("direct endpoint"),
        homeboy_runner_contract::RUNNER_API_DESCRIBE_PATH,
    )?;
    let body = data
        .get("body")
        .ok_or_else(|| Error::internal_unexpected("runner observation missing body"))?;
    parse_direct_runner_observation(runner_id, session, body)
}

fn parse_direct_runner_observation(
    runner_id: &str,
    session: &RunnerSession,
    body: &Value,
) -> Result<DirectRunnerObservation> {
    if body["schema"] != homeboy_runner_contract::RUNNER_SERVICE_OBSERVATION_SCHEMA
        || session.remote_daemon_lease_id.as_deref() != body["lease_id"].as_str()
        || body["lease_id"].as_str().is_none_or(str::is_empty)
    {
        return Err(Error::validation_invalid_argument(
            "runner_observation",
            "runner observation schema or service lease does not match the selected endpoint",
            Some(runner_id.to_string()),
            None,
        ));
    }
    // A service owns capacity for every job on its endpoint, including generic
    // controller work with no configured runner alias. Filtering those jobs by
    // the controller's alias recreates a count/identity disagreement.
    let active_jobs: Vec<ActiveRunnerJobSummary> =
        serde_json::from_value(body["active_runner_jobs"].clone()).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("describe active runner jobs".to_string()),
            )
        })?;
    let stale_jobs: Vec<ActiveRunnerJobSummary> =
        serde_json::from_value(body["stale_runner_jobs"].clone()).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("describe stale runner jobs".to_string()),
            )
        })?;
    let freshness: DaemonFreshnessReport = serde_json::from_value(body["freshness"].clone())
        .map_err(|error| {
            Error::internal_unexpected(format!("invalid runner freshness observation: {error}"))
        })?;
    if freshness.lease_id.as_deref() != body["lease_id"].as_str() {
        return Err(Error::validation_invalid_argument(
            "runner_observation",
            "runner freshness lease does not match the observed service lease",
            Some(runner_id.to_string()),
            None,
        ));
    }
    if body["active_runner_job_count"].as_u64() != Some(active_jobs.len() as u64)
        || freshness.active_jobs != active_jobs.len()
    {
        let mut error = crate::observation_health::observation_unavailable_error(format!(
            "runner `{runner_id}` observation count and job identities disagree: freshness={}, declared={}, observed={}",
            freshness.active_jobs, body["active_runner_job_count"], active_jobs.len(),
        ));
        error.details["transient"] = Value::Bool(true);
        return Err(error);
    }
    Ok(DirectRunnerObservation {
        freshness,
        active_jobs,
        stale_jobs,
    })
}

/// Read capacity and job identities from one lease-bound snapshot after an
/// operation-scoped caller has verified the direct endpoint.
pub(crate) fn probe_verified_direct_daemon_observation(
    runner_id: &str,
    session: &RunnerSession,
) -> Result<DirectRunnerObservation> {
    describe_direct_runner_until(
        runner_id,
        session,
        Instant::now() + crate::readonly_probe::readonly_probe_timeout(),
    )
}

/// Re-probe the typed health endpoint before a one-operation admission relies
/// on a connect result that status has not yet projected as live.
pub(crate) fn probe_verified_direct_daemon_health(
    local_url: &str,
) -> std::result::Result<connection_daemon::DaemonHealthReport, String> {
    connection_daemon::daemon_health_report_with_timeout(
        local_url,
        connection_daemon::HEALTH_PROBE_TIMEOUT,
    )
}

pub(crate) fn tunnel_process_ownership(
    pid: u32,
    identity: &RunnerTunnelProcessStartIdentity,
) -> session_store::TunnelProcessOwnership {
    session_store::tunnel_process_ownership(
        pid,
        identity,
        homeboy_core::process::process_start_identity,
    )
}

pub(crate) fn tunnel_process_is_owned_with_observation(
    pid: u32,
    identity: &RunnerTunnelProcessStartIdentity,
) -> (bool, String) {
    let ownership = tunnel_process_ownership(pid, identity);
    (
        ownership == session_store::TunnelProcessOwnership::Owned,
        format!("{ownership:?}"),
    )
}

fn typed_probe_timed_out(error: &Error, started: Instant, timeout: Duration) -> bool {
    error.details["request_timeout"]
        .as_bool()
        .unwrap_or_else(|| error.message.to_ascii_lowercase().contains("timed out"))
        || started.elapsed() >= timeout
}

fn runner_jobs_with_client(
    runner_id: &str,
    session: &RunnerSession,
    client: &Client,
    timeout: Duration,
) -> Result<(Vec<ActiveRunnerJobSummary>, Vec<ActiveRunnerJobSummary>)> {
    let started = Instant::now();
    let result: Result<(Vec<ActiveRunnerJobSummary>, Vec<ActiveRunnerJobSummary>)> = (|| {
        let (body, source) = if let Some(local_url) = session.local_url.as_deref() {
            let data = daemon_get(client, local_url, RUNNER_JOB_INVENTORY_PATH)?;
            (
                data.get("body").cloned().ok_or_else(|| {
                    Error::internal_unexpected("daemon jobs response missing data.body")
                })?,
                RunnerJobSource::Daemon,
            )
        } else {
            return Err(Error::internal_unexpected(format!(
                "runner `{runner_id}` is connected but has no active-job status endpoint"
            )));
        };
        let active_jobs = parse_runner_jobs(
            &body,
            "active_runner_jobs",
            "parse active runner jobs",
            runner_id,
            source,
        )?;
        let stale_jobs = parse_runner_jobs(
            &body,
            "stale_runner_jobs",
            "parse stale runner jobs",
            runner_id,
            source,
        )?;
        Ok((active_jobs, stale_jobs))
    })();
    homeboy_engine_primitives::phase_timing::PhaseTimer::current().finish(
        "resolve.readonly_probe.runner_typed_jobs",
        started,
        result.is_err(),
    );
    if let Err(error) = &result {
        let timed_out = typed_probe_timed_out(error, started, timeout);
        crate::readonly_probe::record_degradation(crate::readonly_probe::ReadOnlyProbeDegradation {
            probe: "runner_typed_jobs".to_string(),
            runner_id: Some(runner_id.to_string()),
            reason_code: if timed_out {
                crate::readonly_probe::REASON_PROBE_TIMEOUT
            } else {
                crate::readonly_probe::REASON_PROBE_UNAVAILABLE
            },
            timeout_seconds: if timed_out {
                timeout.as_secs().max(1)
            } else {
                0
            },
            deadline_ms: if timed_out { timeout.as_millis() } else { 0 },
            follow_up: crate::readonly_probe::runner_status_follow_up(Some(runner_id)),
            follow_up_action: None,
            detail: format!(
                "read-only typed-job probe for runner `{runner_id}` did not complete; active-job state is partial: {}",
                error.message
            ),
        });
    }
    result
}

fn orphaned_child_run_jobs_until(
    runner_id: &str,
    session: &RunnerSession,
    active_jobs: &[ActiveRunnerJobSummary],
    deadline: Instant,
) -> Vec<ActiveRunnerJobSummary> {
    let Ok(runs) = runner_running_runs_until(session, deadline) else {
        return Vec::new();
    };
    runs.into_iter()
        .filter(|run| !child_run_has_active_job(run, active_jobs))
        .map(|run| orphaned_child_run_job(runner_id, run))
        .collect()
}

fn child_run_has_active_job(run: &RunSummary, active_jobs: &[ActiveRunnerJobSummary]) -> bool {
    active_jobs.iter().any(|job| {
        job.durable_run_id.as_deref() == Some(run.id.as_str())
            || job.command.contains(run.id.as_str())
    })
}

fn runner_running_runs_until(
    session: &RunnerSession,
    deadline: Instant,
) -> Result<Vec<RunSummary>> {
    let Some(local_url) = session.local_url.as_deref() else {
        return Ok(Vec::new());
    };
    let timeout = remaining_observation_budget(deadline).ok_or_else(|| {
        Error::internal_unexpected(
            "runner admission observation deadline exhausted before running runs",
        )
    })?;
    let client = Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|err| Error::internal_unexpected(format!("build runner runs client: {err}")))?;
    runner_running_runs_with_client(&session.runner_id, local_url, &client, timeout)
}

fn remaining_observation_budget(deadline: Instant) -> Option<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    (!remaining.is_zero()).then_some(remaining)
}

fn runner_running_runs_with_client(
    runner_id: &str,
    local_url: &str,
    client: &Client,
    timeout: Duration,
) -> Result<Vec<RunSummary>> {
    let started = Instant::now();
    let data = homeboy_engine_primitives::phase_timing::PhaseTimer::current().time::<_, homeboy_core::Error>("resolve.readonly_probe.runner_running_runs", || daemon_get(client, local_url, "/runs?status=running&limit=1000")).inspect_err(|error| {
        let timed_out = typed_probe_timed_out(error, started, timeout);
        crate::readonly_probe::record_degradation(crate::readonly_probe::ReadOnlyProbeDegradation {
            probe: "runner_running_runs".to_string(),
            runner_id: Some(runner_id.to_string()),
            reason_code: if timed_out {
                crate::readonly_probe::REASON_PROBE_TIMEOUT
            } else {
                crate::readonly_probe::REASON_PROBE_UNAVAILABLE
            },
            timeout_seconds: if timed_out {
                timeout.as_secs().max(1)
            } else {
                0
            },
            deadline_ms: if timed_out { timeout.as_millis() } else { 0 },
            follow_up: crate::readonly_probe::runner_status_follow_up(Some(runner_id)),
            follow_up_action: None,
            detail: format!(
                "read-only running-runs probe for runner `{}` did not complete; orphaned child-run detection is partial: {}",
                runner_id, error.message
            ),
        });
    })?;
    let runs: Vec<RunSummary> =
        serde_json::from_value(data["body"]["runs"].clone()).map_err(|err| {
            Error::internal_json(
                err.to_string(),
                Some("parse runner daemon running runs".to_string()),
            )
        })?;
    Ok(runs
        .into_iter()
        .filter(|run| !is_synthetic_active_job_run_summary(run))
        .collect())
}

fn is_synthetic_active_job_run_summary(run: &RunSummary) -> bool {
    run.status_note
        .as_deref()
        .is_some_and(|note| note.starts_with("active runner job:"))
}

fn orphaned_child_run_job(runner_id: &str, run: RunSummary) -> ActiveRunnerJobSummary {
    ActiveRunnerJobSummary {
        runner_id: runner_id.to_string(),
        job_id: format!("orphaned-child-run-{}", run.id),
        operation: "child-run".to_string(),
        source: "runner-observation".to_string(),
        kind: run.kind,
        status: JobStatus::Failed,
        command: run
            .command
            .unwrap_or_else(|| format!("homeboy runs show {}", run.id)),
        cwd: run.cwd,
        started_at_ms: rfc3339_to_ms(&run.started_at).unwrap_or(0),
        updated_at_ms: 0,
        elapsed_ms: 0,
        heartbeat_age_ms: 0,
        claim: JobClaimMetadata {
            claim_id: None,
            claimed_by_runner_id: Some(runner_id.to_string()),
            claimed_at_ms: None,
            claim_expires_at_ms: None,
        },
        claim_expires_in_ms: None,
        lifecycle: None,
        durable_run_id: Some(run.id),
        stale_reason: Some("child_run_running_without_active_runner_job".to_string()),
        active_child_count: None,
        active_cell_count: None,
        re_adoptable: false,
    }
}

fn rfc3339_to_ms(value: &str) -> Option<u64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .and_then(|dt| u64::try_from(dt.timestamp_millis()).ok())
}

/// Parse a runner-jobs array (`key`) out of `body`, keep only jobs for
/// `runner_id`, and tag each with its originating `source`.
fn parse_runner_jobs(
    body: &Value,
    key: &str,
    error_context: &str,
    runner_id: &str,
    source: RunnerJobSource,
) -> Result<Vec<ActiveRunnerJobSummary>> {
    let jobs: Vec<ActiveRunnerJobSummary> = serde_json::from_value(
        body.get(key)
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())),
    )
    .map_err(|err| Error::internal_json(err.to_string(), Some(error_context.to_string())))?;
    Ok(jobs
        .into_iter()
        .filter(|job| job.runner_id == runner_id)
        .map(|mut job| {
            job.source = source.to_string();
            job
        })
        .collect())
}

/// Reconcile terminal runner jobs through the session's authoritative transport.
/// The returned body is transport-neutral so callers retain one command contract.
/// Create or release an operator measurement reservation on the serving daemon.
pub fn reserve(runner_id: &str, payload: &Value) -> Result<Value> {
    let report = status(runner_id)?;
    let session = report
        .session
        .filter(|_| report.connected)
        .ok_or_else(|| Error::internal_unexpected("runner is not connected"))?;
    let response = crate::execution::daemon_api_post_json_for_session_with_broker_token(
        &session,
        "/reservation",
        payload,
        None,
    )?;
    let mut value =
        crate::execution::canonical_daemon_body(&response, "reservation response")?.clone();
    while value["state"] == "waiting_for_quiet" && payload.get("release").is_none_or(Value::is_null)
    {
        std::thread::sleep(Duration::from_secs(1));
        let response = crate::execution::daemon_api_get(runner_id, "/reservation")?;
        value = crate::execution::canonical_daemon_body(&response, "reservation status")?.clone();
    }
    if value["state"] == "reservation_wait_timeout" {
        let mut error = Error::validation_invalid_argument(
            "reservation",
            "reservation_wait_timeout",
            None,
            None,
        );
        error.details["reason"] = serde_json::json!("reservation_wait_timeout");
        error.details["reservation"] = value;
        return Err(error);
    }
    Ok(value)
}

pub fn reconcile_terminal_jobs(runner_id: &str) -> Result<Value> {
    let report = status(runner_id)?;
    let Some(session) = report.session.filter(|_| report.connected) else {
        return Err(Error::validation_invalid_argument(
            "runner_id",
            format!("runner `{runner_id}` is not connected"),
            Some(runner_id.to_string()),
            None,
        ));
    };
    reconcile_terminal_jobs_for_session(&session, |_| {
        let data =
            crate::execution::daemon_api_post_for_session(&session, "/jobs/reconcile-terminal")?;
        crate::execution::canonical_daemon_body(&data, "direct daemon reconcile response").cloned()
    })
}

fn reconcile_terminal_jobs_for_session<T>(
    session: &RunnerSession,
    direct: impl FnOnce(&str) -> Result<T>,
) -> Result<T> {
    if let Some(local_url) = session.local_url.as_deref() {
        return direct(local_url);
    }
    Err(Error::validation_invalid_argument(
        "runner_id",
        format!(
            "runner `{}` has no authoritative job reconciliation endpoint",
            session.runner_id
        ),
        Some(session.runner_id.clone()),
        None,
    ))
}

fn stale_daemon_warning_until(
    runner: &Runner,
    session: Option<&RunnerSession>,
    connected: bool,
    deadline: Instant,
) -> Result<(Option<RunnerStaleDaemonWarning>, Option<String>)> {
    if !connected {
        return Ok((None, None));
    }
    let Some(session) = session else {
        return Ok((None, None));
    };
    if runner.kind != RunnerKind::Ssh {
        return Ok((None, None));
    }
    let homeboy = remote_runner_homeboy_path(runner, "runner status stale-daemon diagnostics")?;
    let Some((_server_id, _server, client)) = resolve_ssh_runner(runner)? else {
        return Ok((None, None));
    };
    // A failed probe read nothing, so there is nothing to compare. Substituting
    // the session's own version here made the version comparison trivially true and
    // published a fabricated "current version" alongside a vague unverifiable
    // message, hiding the actual SSH failure (#11106).
    let current_identity = match remote_daemon::bounded_remote_homeboy_identity_until(
        &client,
        homeboy,
        Some(&runner.id),
        deadline,
    ) {
        Ok(identity) => identity,
        Err(probe_error) => {
            return Ok((
                Some(RunnerStaleDaemonWarning::probe_failed(
                    &runner.id,
                    session.homeboy_version.clone(),
                    session.homeboy_build_identity.clone(),
                    homeboy,
                    probe_error,
                )),
                None,
            ));
        }
    };
    let current_version = current_identity.version.clone();
    let configured_job_binary_build_identity = current_identity.build_identity.clone();
    let daemon_body = session.local_url.as_deref().and_then(|local_url| {
        remaining_observation_budget(deadline)
            .and_then(|timeout| daemon_http_version_body_with_timeout(local_url, timeout).ok())
    });
    let observed_session_version = daemon_body
        .as_ref()
        .and_then(daemon_version_from_body)
        .map(str::to_string)
        .unwrap_or_else(|| session.homeboy_version.clone());
    let daemon_identity = daemon_body
        .as_ref()
        .and_then(daemon_identity_from_body)
        .filter(|identity| !identity.trim().is_empty())
        .map(str::to_string);
    let session_identity = daemon_identity.or_else(|| session.homeboy_build_identity.clone());
    let identity_comparison = compare_identities(
        session_identity.as_deref(),
        current_identity.build_identity.as_deref(),
    );
    let stale_runtime_paths = daemon_body
        .as_ref()
        .map(daemon_runtime_stale_paths_from_body)
        .unwrap_or_default();
    let changed_runtime_paths = daemon_body
        .as_ref()
        .map(daemon_runtime_loaded_paths_from_body)
        .map(|loaded| changed_runtime_paths(&runner.env, &loaded))
        .unwrap_or_default();
    let daemon_matches_configured =
        daemon_runtime_is_current(&stale_runtime_paths, &changed_runtime_paths);
    if daemon_matches_configured && identity_comparison != IdentityComparison::Unverifiable {
        return Ok((None, configured_job_binary_build_identity));
    }
    Ok((
        Some(
            RunnerStaleDaemonWarning::new(
                &runner.id,
                observed_session_version,
                current_version,
                session_identity,
                current_identity.build_identity,
            )
            .with_identity_unverifiable(
                &runner.id,
                homeboy,
                identity_comparison == IdentityComparison::Unverifiable,
            )
            .with_runtime_paths(&runner.id, stale_runtime_paths, changed_runtime_paths)
            .with_persisted_session_version(&runner.id, session.homeboy_version.clone()),
        ),
        configured_job_binary_build_identity,
    ))
}

/// A daemon endpoint and configured executable jointly provide stronger evidence
/// than a session record written by a prior controller generation.
fn reconcile_session_metadata_with_observed_daemon(
    runner: &Runner,
    session: &mut Option<RunnerSession>,
    connected: bool,
) -> Result<()> {
    if !connected || runner.kind != RunnerKind::Ssh {
        return Ok(());
    }
    let Some(current_session) = session.as_mut() else {
        return Ok(());
    };
    let Some(local_url) = current_session.local_url.as_deref() else {
        return Ok(());
    };
    let homeboy = remote_runner_homeboy_path(runner, "runner status metadata reconciliation")?;
    let Some((_, _, client)) = resolve_ssh_runner(runner)? else {
        return Ok(());
    };
    let Ok(configured) = bounded_remote_homeboy_identity(&client, homeboy, Some(&runner.id)) else {
        return Ok(());
    };
    let Ok(observed_version) = daemon_http_version(local_url) else {
        return Ok(());
    };
    let Ok(observed_identity) = daemon_http_identity(local_url) else {
        return Ok(());
    };
    if !reconcile_session_metadata(
        current_session,
        &observed_version,
        &observed_identity,
        &configured,
    ) {
        return Ok(());
    }
    write_session(current_session)
}

fn reconcile_session_metadata(
    session: &mut RunnerSession,
    observed_version: &str,
    observed_identity: &str,
    configured: &RemoteHomeboyIdentity,
) -> bool {
    if !homeboy_core::build_identity::same_build(observed_version, &configured.version)
        || compare_identities(
            Some(observed_identity),
            configured.build_identity.as_deref(),
        ) != IdentityComparison::Match
    {
        return false;
    }
    let version = homeboy_core::build_identity::canonical(observed_version).to_string();
    let identity = observed_identity.trim();
    let changed = session.homeboy_version != version
        || session.homeboy_build_identity.as_deref() != Some(identity)
        || session.machine_id != configured.machine_id;
    session.homeboy_version = version;
    session.homeboy_build_identity = Some(identity.to_string());
    session.machine_id = configured.machine_id.clone();
    changed
}

fn daemon_runtime_is_current(
    stale_runtime_paths: &[RunnerStaleRuntimePath],
    changed_runtime_paths: &[RunnerChangedRuntimePath],
) -> bool {
    stale_runtime_paths.is_empty() && changed_runtime_paths.is_empty()
}

fn unverifiable_configured_identity_message(homeboy: &str) -> String {
    format!(
        "configured runner executable `{homeboy}` did not report an immutable build identity; run `{} self identity` on the runner and ensure it reports `git_commit` or an exact `display`, then retry. If the binary is stale, run `homeboy runner refresh-homeboy <runner-id>`",
        posix_quote_arg(homeboy),
    )
}

fn adopted_replaced_lease_warning(previous_lease: &str, daemon: &RemoteDaemon) -> String {
    format!(
        "Adopted live remote daemon lease `{}` (PID {}, build `{}`), which replaced persisted session lease `{previous_lease}`; the daemon was reattached, not restarted, and its jobs were preserved.",
        daemon.lease_id.as_deref().unwrap_or("unavailable"),
        daemon
            .pid
            .map_or_else(|| "unavailable".to_string(), |pid| pid.to_string()),
        daemon.build_identity.as_deref().unwrap_or("unavailable"),
    )
}

fn stale_reattach_warning_for_report(
    runner_id: &str,
    report: &DaemonFreshnessReport,
) -> Option<String> {
    (!report.fresh).then(|| format!(
        "Reattached the live remote daemon lease after drift ({:?}; {}); active jobs were preserved. Continue with `homeboy runner refresh-homeboy {runner_id}` when its work is complete.",
        report.stale_reason_code,
        report.ownership_evidence.as_deref().unwrap_or("remote status freshness drift")
    ))
}

fn changed_runtime_paths(
    runner_env: &std::collections::HashMap<String, String>,
    loaded_paths: &BTreeMap<String, String>,
) -> Vec<RunnerChangedRuntimePath> {
    let current_paths: BTreeMap<String, String> = runner_env
        .iter()
        .filter(|(name, value)| is_runtime_path_env(name) && !value.trim().is_empty())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let mut names: std::collections::BTreeSet<String> = loaded_paths.keys().cloned().collect();
    names.extend(current_paths.keys().cloned());
    names
        .into_iter()
        .filter_map(|env| {
            let loaded_path = loaded_paths.get(&env).cloned();
            let configured_path = current_paths.get(&env).cloned();
            if loaded_path == configured_path {
                None
            } else {
                Some(RunnerChangedRuntimePath {
                    env,
                    loaded_path,
                    configured_path,
                })
            }
        })
        .collect()
}

fn is_runtime_path_env(name: &str) -> bool {
    name.starts_with("HOMEBOY_")
        && [
            "_COMPONENT_PATH",
            "_PLUGIN_PATH",
            "_PROVIDER_PATH",
            "_RUNTIME_PATH",
        ]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

pub fn statuses() -> Result<Vec<RunnerStatusReport>> {
    let mut reports = Vec::new();
    for runner in super::list()? {
        reports.push(status(&runner.id)?);
    }
    Ok(reports)
}

pub fn persisted_statuses() -> Result<Vec<RunnerStatusReport>> {
    super::list()?
        .into_iter()
        .map(|runner| persisted_status(&runner.id))
        .collect()
}

/// The daemon's `/jobs` view without the full job ledger: only the active and
/// stale runner-job inventory every lab caller reads. The ledger grows with
/// history, so fetching it made ownership probes time out on busy runners
/// (#19333). A daemon that predates the query returns the full body, which
/// still carries both inventory arrays.
pub(crate) const RUNNER_JOB_INVENTORY_PATH: &str = "/jobs?jobs=omit";

/// A latency-bounded snapshot of each runner's active jobs — a single `/jobs`
/// query on the current session, with no daemon freshness probe.
///
/// Callers that only need the current active-job view must not pay for the
/// full `status()` observation (#9522). This queries the connected session's
/// `/jobs` endpoint once per runner — bounded work per runner. Stale-job
/// detection is a reconcile concern and is intentionally omitted here.
pub fn statuses_indexed() -> Result<Vec<RunnerActiveJobsSnapshot>> {
    let mut snapshots = Vec::new();
    for runner in super::list()? {
        // Indexed inspection is read-only: reconnecting here can start SSH work
        // and makes controller discovery depend on the unhealthy runner.
        let (session, state) = read_session_for_status_until(
            &runner.id,
            Instant::now() + crate::readonly_probe::readonly_probe_timeout(),
        )?;
        let connected = state == RunnerSessionState::Connected;
        let (active_jobs, active_job_state, active_job_error) = if connected {
            match session.as_ref() {
                Some(session) => match runner_jobs(&runner.id, session) {
                    Ok((active, _stale)) => (active, RunnerActiveJobState::Available, None),
                    Err(error) => (
                        Vec::new(),
                        RunnerActiveJobState::Unavailable,
                        Some(RunnerActiveJobError {
                            code: error.code.as_str().to_string(),
                            message: error.message,
                        }),
                    ),
                },
                None => (Vec::new(), RunnerActiveJobState::NotQueried, None),
            }
        } else {
            (Vec::new(), RunnerActiveJobState::NotQueried, None)
        };
        snapshots.push(RunnerActiveJobsSnapshot {
            runner_id: runner.id,
            connected,
            active_jobs,
            active_job_state,
            active_job_error,
        });
    }
    Ok(snapshots)
}

pub fn disconnect(runner_id: &str) -> Result<RunnerDisconnectReport> {
    stop_transport_recovery::disconnect_with_force(runner_id, false)
}
pub(crate) use connection_daemon::daemon_http_lab_handoff_capabilities;
pub use stop_transport_recovery::disconnect_local_recovery;

#[cfg(test)]
mod status_read_purity_tests {
    /// Status and persisted status only observe the recorded session through
    /// the shared liveness predicate. Neither may mutate lifecycle state, open
    /// a tunnel or reconnect.
    #[test]
    fn status_observes_without_mutating_or_opening_a_tunnel() {
        let source = include_str!("connection.rs");
        let section = |from: &str, to: &str| {
            let start = source.find(from).expect("section start exists");
            let end = start + source[start..].find(to).expect("section end exists");
            &source[start..end]
        };
        for (name, observation) in [
            (
                "status",
                section("pub fn status(", "pub fn reconcile_status("),
            ),
            (
                "persisted_status",
                section(
                    "pub fn persisted_status(",
                    "fn capture_tunnel_process_start_identity(",
                ),
            ),
        ] {
            if name == "status" {
                for mutation in [
                    "reconcile_session_metadata_with_observed_daemon",
                    "reconcile_terminal_jobs(",
                    "write_session(",
                    "adopt",
                    "read_session_or_live_peer",
                ] {
                    assert!(
                        !observation.contains(mutation),
                        "status must not invoke lifecycle mutation `{mutation}`"
                    );
                }
            }
            for transport in [
                "ensure_transport",
                "reach_runner",
                "open_transport",
                "connect_remote_daemon",
                " connect(",
                "(connect(",
                "restart_daemon_in_place",
            ] {
                assert!(
                    !observation.contains(transport),
                    "{name} must not open a tunnel through `{transport}`"
                );
            }
        }
    }
}

pub(crate) mod binary_convergence;
pub(crate) mod remote_daemon;
mod replacement_journal;
mod restart_recovery;

/// Wait out an in-flight in-place daemon restart, the same barrier transport
/// pollers take, so an observation reads the restarted session instead of the
/// stopped one. A failed restart that left the stopped lease current returns
/// the transient `runner_restarting` refusal.
pub(crate) fn await_daemon_restart(runner_id: &str) -> Result<()> {
    restart_recovery::with_restart_recovery_lock(runner_id, || Ok(()))
}
mod service;
mod unit_health;
pub use unit_health::probe_unit_state;
pub use unit_health::{
    observe_service_runner_health, observe_unit_health, register_runner_health_provider,
    runner_unit_health, RunnerUnitHealth, RunnerUnitIncident, RunnerUnitState,
    RunnerUnitTransition,
};
mod session_store;
mod transport;
pub(crate) use transport::no_current_daemon_session_error;

#[cfg(test)]
pub(crate) use remote_daemon::parse_json_from_mixed_stdout;
use remote_daemon::*;
pub(crate) use service::repoint_and_restart as repoint_and_restart_runner_service;
pub use service::{
    install as install_runner_service, repoint_local as repoint_local_runner_service,
    service_status as runner_service_status, RunnerServiceReport,
};
pub(crate) use service::{
    observe_local_service_units, observe_service_units, probe_runner_binary_version,
    service_daemon_active_jobs, service_unit_name as runner_service_unit_name,
    ServiceUnitObservation,
};
use session_store::*;
pub(crate) use session_store::{controller_id, read_session};
pub use session_store::{peer_session_maintenance, PeerSessionMaintenanceReport};
pub(crate) use transport::reattach_job_owner;
pub use transport::{
    close_transport, ensure_transport, transport_is_live, TransportFailure, TransportLifetime,
};

#[cfg(test)]
mod tests;
