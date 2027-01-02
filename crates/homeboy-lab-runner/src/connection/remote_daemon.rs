use super::*;
use crate::daemon_repair;
use homeboy_core::daemon::{DaemonFreshnessReport, DaemonRecoveryEvidence};
use homeboy_lab_contract::LabCapabilityVersion;
use std::io::{BufRead, BufReader};
use std::sync::mpsc;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

pub(super) const REMOTE_DAEMON_STATUS_TIMEOUT: Duration = Duration::from_secs(15);

/// SSH in this module is bootstrap, daemon install, forwarding, emergency
/// recovery, and host diagnostics. Routine control-plane resource operations
/// after a session is connected use HTTP through a workflow-owned client.

pub(crate) fn resolve_ssh_runner(runner: &Runner) -> Result<Option<(String, Server, SshClient)>> {
    if runner.kind != RunnerKind::Ssh {
        return Ok(None);
    }
    ssh_runner_connection(runner).map(Some)
}

pub(super) fn ssh_runner_connection(runner: &Runner) -> Result<(String, Server, SshClient)> {
    let server_id = runner.server_id.clone().ok_or_else(|| {
        Error::validation_invalid_argument(
            "server_id",
            "SSH runner requires server_id",
            Some(runner.id.clone()),
            None,
        )
    })?;
    let server = server::load(&server_id)?;
    let mut client = SshClient::from_server(&server, &server_id)?;
    client.env.extend(runner.env.clone());
    Ok((server_id, server, client))
}

type SshIdentityTarget = (String, String, u16, Option<String>);
type StagingIdentities =
    std::collections::HashMap<(Option<String>, String, SshIdentityTarget), RemoteHomeboyIdentity>;

// The synchronous staging operation owns this scope; no observation survives it.
// Nested offload calls share it. Refresh suspends it and resumes with empty evidence.
thread_local! {
    static STAGING_IDENTITIES: std::cell::RefCell<Option<StagingIdentities>> = const { std::cell::RefCell::new(None) };
}

/// Shares successful runner identity reads for one synchronous operation.
#[must_use]
pub struct StagingIdentityScope(Option<bool>, std::marker::PhantomData<std::rc::Rc<()>>);

impl StagingIdentityScope {
    pub fn enter() -> Self {
        let owner = STAGING_IDENTITIES.with(|slot| {
            let mut slot = slot.borrow_mut();
            let owner = slot.is_none();
            slot.get_or_insert_with(Default::default);
            owner.then_some(true)
        });
        Self(owner, std::marker::PhantomData)
    }

    /// Discard observed identities and resume with an empty scope on drop.
    pub fn suspend() -> Self {
        let resume = STAGING_IDENTITIES.with(|slot| slot.borrow_mut().take().map(|_| false));
        Self(resume, std::marker::PhantomData)
    }
}

impl Drop for StagingIdentityScope {
    fn drop(&mut self) {
        if let Some(clear) = self.0 {
            STAGING_IDENTITIES.with(|slot| *slot.borrow_mut() = (!clear).then(Default::default));
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct RemoteHomeboyIdentity {
    pub(super) version: String,
    pub(super) machine_id: Option<String>,
    pub(super) build_identity: Option<String>,
    pub(super) handoff: Option<(
        homeboy_lab_contract::LabRuntimeIdentity,
        Vec<LabCapabilityVersion>,
    )>,
}

/// Read the immutable identity of the remote Homeboy executable on a lifecycle
/// (write) path. Retains the retrying, unbounded execution used by `connect`.
pub(super) fn remote_homeboy_identity(
    client: &SshClient,
    homeboy: &str,
) -> std::result::Result<RemoteHomeboyIdentity, String> {
    let output = client.execute_with_timeout(
        &remote_homeboy_identity_command(homeboy),
        REMOTE_DAEMON_STATUS_TIMEOUT,
    );
    if output.success {
        if let Some(identity) = parse_self_identity_output(&output.stdout) {
            return Ok(identity);
        }
    }
    Err(command_failure_message(
        "remote Homeboy identity probe failed",
        &output,
    ))
}

/// Read the remote Homeboy identity under a hard wall-clock bound (#10418).
///
/// This is the probe `runner status` was blocked on while a prune/cook occupied
/// the Lab path. A timeout degrades to an unverifiable identity — which callers
/// already model as `IdentityComparison::Unverifiable` — and is recorded in the
/// read-only probe ledger so the partial answer names its own gap.
pub(super) fn bounded_remote_homeboy_identity(
    client: &SshClient,
    homeboy: &str,
    runner_id: Option<&str>,
) -> std::result::Result<RemoteHomeboyIdentity, String> {
    bounded_remote_homeboy_identity_until(
        client,
        homeboy,
        runner_id,
        std::time::Instant::now() + crate::readonly_probe::readonly_probe_timeout(),
    )
}

pub(super) fn bounded_remote_homeboy_identity_until(
    client: &SshClient,
    homeboy: &str,
    runner_id: Option<&str>,
    deadline: std::time::Instant,
) -> std::result::Result<RemoteHomeboyIdentity, String> {
    let key = (
        runner_id.map(str::to_owned),
        homeboy.to_owned(),
        (
            client.user.clone(),
            client.host.clone(),
            client.port,
            client.identity_file.clone(),
        ),
    );
    if let Some(identity) = STAGING_IDENTITIES.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|cache| cache.get(&key).cloned())
    }) {
        return Ok(identity);
    }
    let identity = probe_remote_homeboy_identity_until(client, homeboy, runner_id, deadline)?;
    // Only an observed identity is reused; a failed probe is retried by the next stage.
    STAGING_IDENTITIES.with(|slot| {
        if let Some(cache) = slot.borrow_mut().as_mut() {
            cache.insert(key, identity.clone());
        }
    });
    Ok(identity)
}

fn probe_remote_homeboy_identity_until(
    client: &SshClient,
    homeboy: &str,
    runner_id: Option<&str>,
    deadline: std::time::Instant,
) -> std::result::Result<RemoteHomeboyIdentity, String> {
    let command = remote_homeboy_identity_command(homeboy);
    let timeout = deadline.saturating_duration_since(std::time::Instant::now());
    if timeout.is_zero() {
        return Err(
            "runner admission observation deadline exhausted before remote Homeboy identity"
                .to_string(),
        );
    }
    let started = std::time::Instant::now();
    let output = client.execute_with_timeout(&command, timeout);
    let degraded = crate::readonly_probe::record_probe_outcome(
        "runner_homeboy_identity",
        runner_id,
        started,
        timeout,
        &output,
    );
    if output.success {
        if let Some(identity) = parse_self_identity_output(&output.stdout) {
            return Ok(identity);
        }
    }
    Err(command_failure_message(
        if degraded {
            "remote Homeboy identity probe did not complete within its read-only bound"
        } else {
            "remote Homeboy identity probe failed"
        },
        &output,
    ))
}

fn remote_homeboy_identity_command(homeboy: &str) -> String {
    format!("{} self identity", posix_quote_arg(homeboy))
}

pub(super) fn parse_self_identity_output(output: &str) -> Option<RemoteHomeboyIdentity> {
    let body: Value = parse_json_from_mixed_stdout(output).ok()?;
    let data = body.get("data").unwrap_or(&body);
    let version = data["version"].as_str()?.trim();
    let display = data["display"]
        .as_str()
        .map(str::trim)
        .filter(|value| immutable_build_identity(value));
    if version.is_empty() {
        return None;
    }
    let build_identity = display.map(str::to_string).or_else(|| {
        let commit = data["git_commit"].as_str()?.trim();
        if commit.is_empty() {
            return None;
        }
        let dirty = data["git_dirty"].as_bool().unwrap_or(false);
        Some(format!(
            "homeboy {}+{}{}",
            homeboy_core::build_identity::canonical(version),
            commit,
            if dirty { "-dirty" } else { "" }
        ))
    });
    Some(RemoteHomeboyIdentity {
        version: version.to_string(),
        machine_id: data["machine_id"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        build_identity,
        handoff: Some((
            homeboy_lab_contract::LabRuntimeIdentity {
                build_identity: data["display"].as_str().unwrap_or_default().to_string(),
                lab_contract_version: serde_json::from_value(data["lab_contract_version"].clone())
                    .unwrap_or(None),
                source_revision: data["git_commit"].as_str().unwrap_or_default().to_string(),
                clean: data["git_dirty"].as_bool() == Some(false),
            },
            serde_json::from_value(data["lab_handoff_capabilities"].clone()).unwrap_or_default(),
        )),
    })
}

fn immutable_build_identity(identity: &str) -> bool {
    homeboy_core::build_identity::canonical(identity)
        .split_once('+')
        .is_some_and(|(version, commit)| !version.is_empty() && !commit.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IdentityComparison {
    Match,
    Mismatch,
    Unverifiable,
}

pub(super) fn compare_identities(left: Option<&str>, right: Option<&str>) -> IdentityComparison {
    match (left, right) {
        (Some(left), Some(right))
            if immutable_build_identity(left) && immutable_build_identity(right) =>
        {
            if left.trim() == right.trim() {
                IdentityComparison::Match
            } else {
                IdentityComparison::Mismatch
            }
        }
        _ => IdentityComparison::Unverifiable,
    }
}

pub(super) struct SshTunnelOutput {
    pub(super) pid: Option<u32>,
    pub(super) process_start_identity: Option<RunnerTunnelProcessStartIdentity>,
    pub(super) stderr: String,
    pub(super) success: bool,
    child: Option<std::process::Child>,
}

impl SshTunnelOutput {
    pub(super) fn release_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            // Child::wait closes stdin before waiting. Retain the owner pipe
            // until exit (or explicit close), not merely until this reaper starts.
            let owner_pipe = child.stdin.take();
            std::thread::spawn(move || {
                let _ = child.wait();
                drop(owner_pipe);
            });
        }
    }

    pub(super) fn contain_child(&mut self) {
        if let (Some(mut child), Some(identity)) =
            (self.child.take(), self.process_start_identity.as_ref())
        {
            let _ = homeboy_core::process::terminate_verified_isolated_process_group_and_reap(
                &mut child,
                &into_process_start_identity(identity),
                Duration::from_millis(200),
            );
        }
    }
}

fn into_process_start_identity(
    identity: &RunnerTunnelProcessStartIdentity,
) -> homeboy_core::process::ProcessStartIdentity {
    match identity {
        RunnerTunnelProcessStartIdentity::Linux { starttime_ticks } => {
            homeboy_core::process::ProcessStartIdentity::Linux {
                starttime_ticks: *starttime_ticks,
            }
        }
        RunnerTunnelProcessStartIdentity::Macos {
            start_seconds,
            start_microseconds,
        } => homeboy_core::process::ProcessStartIdentity::Macos {
            start_seconds: *start_seconds,
            start_microseconds: *start_microseconds,
        },
    }
}

pub(super) fn capture_tunnel_identity(
    child: &mut std::process::Child,
) -> std::result::Result<RunnerTunnelProcessStartIdentity, String> {
    let pid = child.id();
    match homeboy_core::process::process_start_identity(pid) {
        Ok(Some(homeboy_core::process::ProcessStartIdentity::Linux { starttime_ticks })) => {
            Ok(RunnerTunnelProcessStartIdentity::Linux { starttime_ticks })
        }
        Ok(Some(homeboy_core::process::ProcessStartIdentity::Macos {
            start_seconds,
            start_microseconds,
        })) => Ok(RunnerTunnelProcessStartIdentity::Macos {
            start_seconds,
            start_microseconds,
        }),
        Ok(None) => Err("new SSH forward exited before identity capture".to_string()),
        Err(error) => Err(format!("capture SSH forward identity: {error}")),
    }
}

fn contain_tunnel_child(child: &mut std::process::Child) {
    if let Ok(Some(identity)) = homeboy_core::process::process_start_identity(child.id()) {
        let _ = homeboy_core::process::terminate_verified_isolated_process_group_and_reap(
            child,
            &identity,
            Duration::from_millis(200),
        );
    }
}

/// SSH option args shared by every controller-owned runner tunnel. Tunnels are
/// long-lived `-N` sessions, so ServerAlive probes make SSH notice a dead peer
/// instead of holding a half-open forward forever.
fn tunnel_ssh_option_args(server: &Server) -> Vec<String> {
    homeboy_core::server::ssh_args::server_option_args(
        server,
        homeboy_core::server::ssh_args::SshArgOptions {
            batch_mode: true,
            connect_timeout: true,
            exit_on_forward_failure: true,
            disable_multiplexing: true,
            keepalive: true,
            port_flag: Some(homeboy_core::server::ssh_args::SshPortFlag::Lowercase),
            ..homeboy_core::server::ssh_args::SshArgOptions::default()
        },
    )
}

pub(super) fn open_loopback_tunnel_with_lifetime(
    server: &Server,
    local_port: u16,
    remote_host: &str,
    remote_port: u16,
    loopback_transport: bool,
    owner_bound: bool,
) -> SshTunnelOutput {
    if loopback_transport {
        return SshTunnelOutput {
            pid: None,
            process_start_identity: None,
            stderr: String::new(),
            success: true,
            child: None,
        };
    }

    let mut args = tunnel_ssh_option_args(server);
    args.extend([
        "-N".to_string(),
        "-L".to_string(),
        format!("127.0.0.1:{}:{}:{}", local_port, remote_host, remote_port),
        format!("{}@{}", server.user, server.host),
    ]);

    let mut command = std::process::Command::new("ssh");
    command
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let child = if owner_bound {
        // The sole writer is Child::stdin in the controller. EOF also arrives
        // on SIGKILL/exec/exit, unlike a destructor or an inherited process group.
        // Keep the shell as the recorded identity; it owns and reaps only its
        // exact SSH child. No process discovery or command-line matching.
        let mut guard = std::process::Command::new("sh");
        guard
            .args([
                "-c",
                "ssh \"$@\" & child=$!; trap 'kill \"$child\" 2>/dev/null; wait \"$child\"; exit' TERM INT HUP; read ignored; kill \"$child\" 2>/dev/null; wait \"$child\"",
                "homeboy-tunnel",
            ])
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        spawn_tunnel_process(&mut guard)
    } else {
        spawn_tunnel_process(&mut command)
    };
    match child {
        Ok(mut child) => match capture_tunnel_identity(&mut child) {
            Ok(identity) => SshTunnelOutput {
                pid: Some(child.id()),
                process_start_identity: Some(identity),
                stderr: String::new(),
                success: true,
                child: Some(child),
            },
            Err(error) => {
                contain_tunnel_child(&mut child);
                SshTunnelOutput {
                    pid: None,
                    process_start_identity: None,
                    stderr: error,
                    success: false,
                    child: None,
                }
            }
        },
        Err(err) => SshTunnelOutput {
            pid: None,
            process_start_identity: None,
            stderr: format!("SSH tunnel error: {}", err),
            success: false,
            child: None,
        },
    }
}

/// Open a controller-owned reverse forward. sshd allocates the runner-loopback
/// port, so parallel runner sessions cannot collide on a fixed proxy port.
pub(super) fn open_reverse_proxy_tunnel(
    server: &Server,
    proxy_host: &str,
    proxy_port: u16,
) -> SshTunnelOutput {
    let mut args = tunnel_ssh_option_args(server);
    args.extend([
        "-v".to_string(),
        "-N".to_string(),
        "-R".to_string(),
        format!("127.0.0.1:0:{proxy_host}:{proxy_port}"),
        format!("{}@{}", server.user, server.host),
    ]);
    let mut command = std::process::Command::new("ssh");
    command
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let Ok(mut child) = spawn_tunnel_process(&mut command) else {
        return SshTunnelOutput {
            pid: None,
            process_start_identity: None,
            stderr: "SSH proxy forward could not start".to_string(),
            success: false,
            child: None,
        };
    };
    let pid = child.id();
    let identity = match capture_tunnel_identity(&mut child) {
        Ok(identity) => identity,
        Err(error) => {
            contain_tunnel_child(&mut child);
            return SshTunnelOutput {
                pid: None,
                process_start_identity: None,
                stderr: error,
                success: false,
                child: None,
            };
        }
    };
    let Some(stderr) = child.stderr.take() else {
        contain_tunnel_child(&mut child);
        return SshTunnelOutput {
            pid: None,
            process_start_identity: None,
            stderr: "SSH proxy forward did not expose stderr".to_string(),
            success: false,
            child: None,
        };
    };
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut output = String::new();
        for line in BufReader::new(stderr).lines().map_while(|line| line.ok()) {
            output.push_str(&line);
            output.push('\n');
            if let Some(port) = allocated_remote_port(&line) {
                let _ = sender.send(Ok(port));
                return;
            }
        }
        let _ = sender.send(Err(output));
    });
    match receiver.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(port)) => SshTunnelOutput {
            pid: Some(pid),
            process_start_identity: Some(identity),
            stderr: port.to_string(),
            success: true,
            child: Some(child),
        },
        Ok(Err(stderr)) => {
            contain_tunnel_child(&mut child);
            SshTunnelOutput {
                pid: None,
                process_start_identity: None,
                stderr,
                success: false,
                child: None,
            }
        }
        Err(_) => {
            contain_tunnel_child(&mut child);
            SshTunnelOutput {
                pid: None,
                process_start_identity: None,
                stderr: "SSH proxy forward did not report an allocated remote port".to_string(),
                success: false,
                child: None,
            }
        }
    }
}

pub(super) fn allocated_remote_port(line: &str) -> Option<u16> {
    let port = line
        .split_once("Allocated port ")?
        .1
        .split_whitespace()
        .next()?;
    port.parse().ok()
}

#[cfg(test)]
mod proxy_forward_tests {
    use super::{
        allocated_remote_port, contain_tunnel_child, spawn_tunnel_process, tunnel_ssh_option_args,
    };
    use std::time::Duration;

    #[test]
    fn ssh_tunnel_owns_its_connection_and_enables_keepalives() {
        let server: homeboy_core::server::Server = serde_json::from_value(serde_json::json!({
            "host": "lab.example", "user": "runner", "runner": {},
            "auth": { "mode": "key_controlmaster", "control_path": "/tmp/lab-control", "persist": "24h" }
        })).unwrap();
        let args = tunnel_ssh_option_args(&server);
        assert!(!args.iter().any(|arg| arg.contains("/tmp/lab-control")));
        for option in [
            "ServerAliveInterval=15",
            "ServerAliveCountMax=3",
            "ControlPath=none",
            "ControlMaster=no",
        ] {
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == "-o" && pair[1] == option),
                "missing -o {option} in {args:?}"
            );
        }
    }

    #[test]
    fn reads_the_port_allocated_by_openssh() {
        assert_eq!(
            allocated_remote_port("Allocated port 42731 for remote forward to 127.0.0.1:8080"),
            Some(42731)
        );
        assert_eq!(
            allocated_remote_port("debug1: forwarding established"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_proxy_forward_setup_reaps_its_dedicated_group() {
        let descendant = tempfile::NamedTempFile::new().expect("descendant pid file");
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            &format!("sleep 60 & echo $! > {}; wait", descendant.path().display()),
        ]);
        let mut child = spawn_tunnel_process(&mut command).expect("spawn child");
        let pid = child.id();
        assert!(homeboy_engine_primitives::command::process_is_running(pid));

        let descendant_pid = (0..20)
            .find_map(|_| {
                let pid = std::fs::read_to_string(descendant.path())
                    .ok()
                    .and_then(|value| value.trim().parse().ok());
                std::thread::sleep(Duration::from_millis(10));
                pid
            })
            .expect("descendant PID");

        contain_tunnel_child(&mut child);

        assert!(!homeboy_engine_primitives::command::process_is_running(pid));
        assert!(!homeboy_engine_primitives::command::process_is_running(
            descendant_pid
        ));
    }
}

#[cfg(all(test, unix))]
#[test]
fn temporary_tunnel_exits_when_owner_pipe_closes() {
    use std::os::unix::fs::PermissionsExt;
    crate::test_support::with_isolated_home(|root| {
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let ssh = bin.join("ssh");
        let pid_file = root.path().join("ssh.pid");
        std::fs::write(
            &ssh,
            format!(
                // Publish the pid atomically: the test polls for the file, and
                // `echo > file` creates it before the pid is written.
                "#!/bin/sh\necho $$ > {pid}.tmp\nmv {pid}.tmp {pid}\nexec /bin/sleep 300\n",
                pid = pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let original = std::env::var_os("PATH").unwrap();
        std::env::set_var(
            "PATH",
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&original)))
                .unwrap(),
        );
        let server: Server =
            serde_json::from_value(serde_json::json!({"host": "lab", "user": "test"})).unwrap();
        let mut tunnel =
            open_loopback_tunnel_with_lifetime(&server, 1234, "127.0.0.1", 5678, false, true);
        std::env::set_var("PATH", original);
        assert!(tunnel.success);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !pid_file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid: u32 = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut child = tunnel.child.take().unwrap();
        let pipe = child.stdin.take();
        assert!(child.try_wait().unwrap().is_none());
        assert!(homeboy_engine_primitives::command::process_is_running(pid));
        drop(pipe); // Same EOF the kernel delivers when the controller dies.
        let deadline = Instant::now() + Duration::from_secs(3);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let exited = child.try_wait().unwrap().is_some();
        let _ = child.kill();
        let _ = child.wait();
        assert!(exited, "owner-bound tunnel survived EOF");
        assert!(!homeboy_engine_primitives::command::process_is_running(pid));
    });
}

pub(super) fn spawn_tunnel_process(
    command: &mut std::process::Command,
) -> std::io::Result<std::process::Child> {
    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    command.spawn()
}

#[derive(Debug, Clone)]
pub(super) struct RemoteDaemon {
    pub(super) address: String,
    pub(super) pid: Option<u32>,
    pub(super) lease_id: Option<String>,
    pub(super) version: Option<String>,
    pub(super) build_identity: Option<String>,
    /// The daemon's lease records a service manager as its owner. A daemon that
    /// a controller started directly records none.
    pub(super) service_managed: bool,
}

#[derive(Debug, Clone)]
pub(super) struct RemoteDaemonStatus {
    pub(super) runtime_paths: Option<homeboy_core::daemon::DaemonRuntimeSnapshot>,
    pub(super) daemon: Option<RemoteDaemon>,
    pub(super) stale_reason: Option<String>,
    pub(super) stale_reason_code: Option<DaemonStaleReasonCode>,
    pub(super) fresh: bool,
    pub(super) reachable: bool,
    pub(super) active_jobs: usize,
    /// The typed `/jobs` view is independently required before replacing a
    /// reachable stale daemon. Missing or malformed evidence fails closed.
    pub(super) work_evidence: RemoteDaemonWorkEvidence,
    pub(super) endpoint_probe_error: Option<String>,
    pub(super) termination_evidence: Option<homeboy_core::daemon::DaemonTerminationEvidence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoteDaemonWorkEvidence {
    Unknown,
    ActiveOrUnresolved(usize),
    AuthoritativelyIdle,
}

/// The remote daemon is the authority for lifecycle decisions. Consumers must
/// derive zero-job and rotation decisions from this snapshot rather than
/// interpreting a persisted controller session as current daemon state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RemoteDaemonAuthoritySnapshot {
    pub(super) source: &'static str,
    pub(super) active_jobs: usize,
    pub(super) active_lease_id: Option<String>,
    pub(super) proven_idle: bool,
    pub(super) safe_to_rotate: bool,
}

pub(super) fn authority_snapshot(status: &RemoteDaemonStatus) -> RemoteDaemonAuthoritySnapshot {
    let proven_idle = status.reachable
        && status.endpoint_probe_error.is_none()
        && status.active_jobs == 0
        && status.work_evidence.is_authoritatively_idle();
    let daemon = status.daemon.as_ref();
    let active_lease_id = daemon.and_then(|daemon| daemon.lease_id.clone());
    let safe_to_rotate = proven_idle
        && daemon.is_some_and(|daemon| daemon.pid.is_some())
        && active_lease_id
            .as_deref()
            .is_some_and(|lease| !lease.is_empty());
    RemoteDaemonAuthoritySnapshot {
        source: "remote daemon SSH status and typed /jobs probe",
        active_jobs: status.active_jobs,
        active_lease_id,
        proven_idle,
        safe_to_rotate,
    }
}

impl RemoteDaemonWorkEvidence {
    fn from_unresolved_count(count: usize) -> Self {
        if count == 0 {
            Self::AuthoritativelyIdle
        } else {
            Self::ActiveOrUnresolved(count)
        }
    }

    fn is_authoritatively_idle(self) -> bool {
        self == Self::AuthoritativelyIdle
    }

    #[cfg(test)]
    pub(in crate::connection) fn idle() -> Self {
        Self::AuthoritativelyIdle
    }
}

pub(super) fn remote_daemon_recovery_freshness_from_status(
    runner_id: &str,
    status: &RemoteDaemonStatus,
) -> DaemonFreshnessReport {
    let daemon = status.daemon.as_ref();
    let lease_id = daemon.and_then(|daemon| daemon.lease_id.clone());
    let pid = daemon.and_then(|daemon| daemon.pid);
    let proven_dead = status.stale_reason_code == Some(DaemonStaleReasonCode::PidDead)
        && lease_id.is_some()
        && pid.is_some();
    let leaseless_reconciliation_available = status.active_jobs > 0
        && matches!(
            status.stale_reason_code,
            Some(DaemonStaleReasonCode::LeaseMissing | DaemonStaleReasonCode::LeaseCorrupt)
        );
    // A remote daemon that self-reports fresh and authoritatively idle (zero
    // active jobs proven via its typed `/jobs` view) is not a recovery hazard:
    // the controller simply lost its session to a healthy daemon. Reconnecting
    // is the safe, deterministic recovery. Without this case such a daemon fell
    // into the generic "lease evidence unavailable; active jobs are protected"
    // branch below, which produced no adoption command and left Lab placement
    // waiting for controller generation admission (#8694). "Protected active
    // jobs" is also nonsensical when there are provably zero.
    let authority = authority_snapshot(status);
    let recoverable_fresh_idle = !proven_dead
        && !leaseless_reconciliation_available
        && status.fresh
        && authority.proven_idle;
    let mut ownership_evidence = if proven_dead {
        Some(format!(
            "remote daemon status over SSH proved PID {} is dead for lease `{}`",
            pid.expect("proven dead PID"),
            lease_id.as_deref().expect("proven dead lease")
        ))
    } else if leaseless_reconciliation_available {
        Some("active durable jobs outlived their daemon lease; starting the runner daemon recovers them under its owner lock".to_string())
    } else if recoverable_fresh_idle {
        Some(format!(
            "{} proved the remote daemon is fresh with zero authoritatively idle jobs; the controller session can be safely reconnected",
            authority.source
        ))
    } else {
        Some("remote daemon lease evidence is unavailable; active jobs are protected from implicit replacement".to_string())
    };
    if let Some(error) = &status.endpoint_probe_error {
        ownership_evidence = Some(format!(
            "{}; reachable endpoint identity probe failed: {error}",
            ownership_evidence.unwrap_or_default()
        ));
    }
    if let Some(stale_reason) = &status.stale_reason {
        ownership_evidence = Some(format!(
            "{}; inspected stale reason: {stale_reason}",
            ownership_evidence.unwrap_or_default()
        ));
    }
    // A dead generation, or durable jobs that outlived their lease, is
    // repaired by starting the runner daemon: its startup recovery reconciles
    // every in-scope job its predecessor left (#17429). A remote runner
    // is exactly the daemon an operator cannot look at, so leaving this empty
    // and falling back to generic reconnect prose discards the evidence the SSH
    // probe just paid for (#10302).
    let repair_step = if proven_dead || leaseless_reconciliation_available || recoverable_fresh_idle
    {
        Some(homeboy_core::daemon::DaemonRepairStep::executable(
            daemon_repair::RUNNER_CONNECT,
            daemon_repair::connect_action(runner_id),
        ))
    } else {
        None
    };
    let repair_plan: Vec<_> = repair_step.into_iter().collect();
    DaemonFreshnessReport {
        fresh: status.fresh,
        stale_reason_code: status.stale_reason_code,
        restartable: false,
        lease_id,
        pid,
        recovery_evidence: Some(if proven_dead {
            DaemonRecoveryEvidence::ProvenDead
        } else if recoverable_fresh_idle {
            DaemonRecoveryEvidence::Recoverable
        } else {
            DaemonRecoveryEvidence::Unavailable
        }),
        ownership_evidence,
        daemon_version: daemon.and_then(|daemon| daemon.version.clone()),
        daemon_build_identity: daemon.and_then(|daemon| daemon.build_identity.clone()),
        runtime_paths: status.runtime_paths.clone().map(|mut paths| {
            if let Ok(runner) = crate::load(runner_id) {
                paths.apply_pressure_thresholds(runner.settings.pressure_thresholds);
            }
            paths
        }),
        active_jobs: status.active_jobs,
        termination_evidence: status.termination_evidence.clone(),
        repair_plan,
    }
}

pub(super) fn unavailable_recovery_freshness(
    _runner_id: &str,
    error: impl Into<String>,
) -> DaemonFreshnessReport {
    DaemonFreshnessReport {
        fresh: false,
        stale_reason_code: Some(DaemonStaleReasonCode::TransportUnreachable),
        restartable: false,
        lease_id: None,
        pid: None,
        recovery_evidence: Some(DaemonRecoveryEvidence::Unavailable),
        ownership_evidence: Some(format!(
            "remote daemon recovery evidence unavailable: {}",
            error.into()
        )),
        // No lease, PID, or job count survived the transport failure, so no
        // controller mutation is authorized. A later probe must establish typed
        // ownership before any reconnect can be proposed.
        daemon_version: None,
        daemon_build_identity: None,
        runtime_paths: None,
        active_jobs: 0,
        termination_evidence: None,
        repair_plan: Vec::new(),
    }
}

/// The bounded observation did not complete. Nothing was learned about the
/// daemon, so this is a retryable observation result: it carries no ownership
/// claim and authorizes no mutation (#17648).
pub(super) fn observation_unavailable_freshness(error: impl Into<String>) -> DaemonFreshnessReport {
    DaemonFreshnessReport {
        stale_reason_code: Some(DaemonStaleReasonCode::ObservationUnavailable),
        ownership_evidence: Some(format!(
            "runner observation unavailable (retryable): {}",
            error.into()
        )),
        ..unavailable_recovery_freshness("", "")
    }
}

pub(super) fn remote_daemon_status(
    client: &SshClient,
    homeboy: &str,
    runner_id: &str,
) -> std::result::Result<RemoteDaemonStatus, String> {
    remote_daemon_status_with_timeout(client, homeboy, runner_id, REMOTE_DAEMON_STATUS_TIMEOUT)
}

pub(super) fn bounded_remote_daemon_status_with_timeout(
    client: &SshClient,
    homeboy: &str,
    runner_id: &str,
    timeout: Duration,
) -> std::result::Result<RemoteDaemonStatus, String> {
    remote_daemon_status_with_timeout(client, homeboy, runner_id, timeout)
}

fn remote_daemon_status_with_timeout(
    client: &SshClient,
    homeboy: &str,
    runner_id: &str,
    timeout: Duration,
) -> std::result::Result<RemoteDaemonStatus, String> {
    remote_daemon_status_command(
        client,
        runner_id,
        &format!(
            "HOMEBOY_DAEMON_STATE_DIR=\"{}\" {} daemon status --full",
            remote_daemon_state_dir(),
            posix_quote_arg(homeboy),
        ),
        timeout,
    )
}

fn remote_daemon_status_command(
    client: &SshClient,
    runner_id: &str,
    command: &str,
    timeout: Duration,
) -> std::result::Result<RemoteDaemonStatus, String> {
    let started = std::time::Instant::now();
    let output = client.execute_with_timeout(command, timeout);
    crate::readonly_probe::record_probe_outcome(
        "runner_remote_daemon_status",
        Some(runner_id),
        started,
        timeout,
        &output,
    );
    if !output.success {
        return Err(command_failure_message(
            "remote daemon status failed",
            &output,
        ));
    }
    let envelope = parse_envelope(&output.stdout)
        .map_err(|err| format!("remote daemon status returned invalid JSON: {}", err))?;
    if !envelope.success {
        return Err(format!(
            "remote daemon status returned an error: {}",
            envelope.error.unwrap_or(Value::Null)
        ));
    }
    let data = envelope
        .data
        .ok_or_else(|| "remote daemon status returned no data".to_string())?;
    Ok(remote_daemon_status_from_data(&data))
}

/// Status normally uses the compact projection, while older remotes and
/// diagnostics may return the full lease state. Both expose the same daemon
/// coordinates; keep that representation detail at this boundary so lifecycle
/// selection always receives one authoritative lease/PID view.
pub(super) fn remote_daemon_status_from_data(data: &Value) -> RemoteDaemonStatus {
    let stale_reason = data
        .get("stale_reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    // Full status nests the code under `freshness`; the compact projection
    // (the default) omits `freshness` and reports it under `recovery`.
    let stale_reason_code = data
        .pointer("/freshness/stale_reason_code")
        .filter(|code| !code.is_null())
        .or_else(|| data.pointer("/recovery/stale_reason_code"))
        .cloned()
        .and_then(|code| serde_json::from_value(code).ok());
    let runtime_paths = data
        .pointer("/freshness/runtime_paths")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok());
    let termination_evidence = data
        .get("termination_evidence")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok());
    let daemon = data
        .get("state")
        .filter(|state| !state.is_null())
        .or_else(|| data.get("daemon").filter(|daemon| !daemon.is_null()))
        .map(remote_daemon_from_status)
        // Compact status always has a daemon summary, including an unleased
        // cold start with null coordinates. Desired-build metadata is not a
        // daemon lease. Preserve reachable/running ambiguous owners fail-closed.
        .filter(|daemon| {
            data.get("running").and_then(Value::as_bool) == Some(true)
                || data.get("reachable").and_then(Value::as_bool) == Some(true)
                || daemon.pid.is_some()
                || daemon
                    .lease_id
                    .as_deref()
                    .is_some_and(|lease| !lease.is_empty())
        });
    if !data
        .get("running")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return RemoteDaemonStatus {
            runtime_paths,
            daemon,
            stale_reason,
            stale_reason_code,
            fresh: data.get("fresh").and_then(Value::as_bool).unwrap_or(false),
            reachable: data
                .get("reachable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            active_jobs: remote_daemon_active_jobs(&data),
            work_evidence: RemoteDaemonWorkEvidence::Unknown,
            endpoint_probe_error: None,
            termination_evidence,
        };
    }
    let Some(daemon) = daemon else {
        return RemoteDaemonStatus {
            runtime_paths,
            daemon: None,
            stale_reason: Some(
                stale_reason
                    .unwrap_or_else(|| "remote daemon status has no lease state".to_string()),
            ),
            stale_reason_code,
            fresh: data.get("fresh").and_then(Value::as_bool).unwrap_or(false),
            reachable: data
                .get("reachable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            active_jobs: remote_daemon_active_jobs(&data),
            work_evidence: RemoteDaemonWorkEvidence::Unknown,
            endpoint_probe_error: None,
            termination_evidence,
        };
    };
    RemoteDaemonStatus {
        runtime_paths,
        daemon: Some(daemon),
        stale_reason,
        stale_reason_code,
        fresh: data.get("fresh").and_then(Value::as_bool).unwrap_or(false),
        reachable: data
            .get("reachable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        active_jobs: remote_daemon_active_jobs(&data),
        work_evidence: RemoteDaemonWorkEvidence::Unknown,
        endpoint_probe_error: None,
        termination_evidence,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use homeboy_core::server;

    use std::time::Instant;

    #[test]
    fn staging_identity_scope_keys_observations_and_retries_failures() {
        crate::test_support::with_isolated_home(|home| {
            let binary = home.path().join("homeboy");
            let calls = home.path().join("calls");
            homeboy_test_support::write_executable(&binary, format!(
                "#!/bin/sh\necho probe >> '{}'\necho '{{\"version\":\"1.2.3\",\"display\":\"homeboy 1.2.3+first\"}}'\n", calls.display()), 0o755).unwrap();
            server::create(
                r#"{"id":"identity-lab","host":"localhost","user":"test"}"#,
                false,
            )
            .unwrap();
            let server = server::load("identity-lab").unwrap();
            let mut client = SshClient::from_server(&server, "identity-lab").unwrap();
            let path = binary.to_str().unwrap();
            let scope = StagingIdentityScope::enter();
            assert!(bounded_remote_homeboy_identity_until(
                &client,
                path,
                Some("a"),
                Instant::now()
            )
            .is_err());
            // A failed probe is not reused: the next stage observes the identity.
            assert!(bounded_remote_homeboy_identity(&client, path, Some("a")).is_ok());
            assert!(bounded_remote_homeboy_identity(&client, path, Some("a")).is_ok());
            assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
            drop(scope);
            let _scope = StagingIdentityScope::enter();
            assert!(bounded_remote_homeboy_identity(&client, path, Some("a")).is_ok());
            {
                let _nested = StagingIdentityScope::enter();
                assert!(bounded_remote_homeboy_identity(&client, path, Some("a")).is_ok());
            }
            assert!(bounded_remote_homeboy_identity(&client, path, Some("a")).is_ok());
            assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 2);
            assert!(bounded_remote_homeboy_identity(&client, path, Some("b")).is_ok());
            let other = home.path().join("other-homeboy");
            std::fs::copy(&binary, &other).unwrap();
            assert!(
                bounded_remote_homeboy_identity(&client, other.to_str().unwrap(), Some("a"))
                    .is_ok()
            );
            client.user = "other-target".to_string();
            assert!(bounded_remote_homeboy_identity(&client, path, Some("a")).is_ok());
            assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 5);
        });
    }

    #[test]
    fn bounded_status_records_a_timed_out_remote_daemon_probe() {
        crate::test_support::with_isolated_home(|home| {
            let daemon = home.path().join("slow-homeboy");
            homeboy_test_support::write_executable(&daemon, "#!/bin/sh\nsleep 1\n", 0o755)
                .expect("write slow remote Homeboy shim");

            server::create(
                &serde_json::json!({ "id": "slow-runner", "host": "localhost", "user": "test" })
                    .to_string(),
                false,
            )
            .expect("create local server");
            let server_config = server::load("slow-runner").expect("load local server");
            let client = SshClient::from_server(&server_config, "slow-runner").expect("SSH client");

            crate::readonly_probe::clear_degradations();
            let started = Instant::now();
            let result = remote_daemon_status_with_timeout(
                &client,
                daemon.to_str().expect("daemon path"),
                "slow-runner",
                Duration::from_millis(100),
            );

            assert!(result.is_err());
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "bounded status probe exceeded its deadline"
            );
            let degradations = crate::readonly_probe::take_degradations();
            assert_eq!(degradations.len(), 1);
            assert_eq!(degradations[0].probe, "runner_remote_daemon_status");
            assert_eq!(degradations[0].runner_id.as_deref(), Some("slow-runner"));
        });
    }

    #[test]
    fn every_daemon_lifecycle_command_targets_the_one_host_state_directory() {
        // No controller segment: every controller reaches the same daemon (#18063).
        let pinned = "HOMEBOY_DAEMON_STATE_DIR=\"$HOME/.config/homeboy/runner-daemons/host\"";
        assert_eq!(
            remote_daemon_command("/opt/homeboy", "daemon stop --lease-id lease-a"),
            format!("{pinned} /opt/homeboy daemon stop --lease-id lease-a")
        );
    }

    #[test]
    fn the_remote_lifecycle_plan_parser_pins_its_schema() {
        let attest = serde_json::json!({
            "schema": "homeboy/daemon-lifecycle-plan/v1",
            "plan": {
                "plan": "needs_attestation",
                "state_dir": "/lab/runner-daemons/lab/ctrl",
                "job_ids": [uuid::Uuid::nil()]
            },
            "view": {}
        });
        assert!(matches!(
            parse_remote_lifecycle_plan(&attest).expect("parse"),
            homeboy_core::daemon::lifecycle_plan::Plan::NeedsAttestation(attestation)
                if attestation.job_ids == vec![uuid::Uuid::nil()]
        ));
        let foreign = serde_json::json!({ "schema": "other", "plan": { "plan": "converged" } });
        assert!(parse_remote_lifecycle_plan(&foreign)
            .expect_err("foreign")
            .contains("unexpected schema"));
    }

    #[test]
    fn the_attested_reconcile_command_targets_the_exact_state_dir() {
        let first = uuid::Uuid::from_u128(1);
        let second = uuid::Uuid::from_u128(2);
        let command = remote_daemon_attested_reconcile_command(
            "/opt/homeboy",
            "/home/lab/.config/homeboy/runner-daemons/lab/ctrl",
            &[first, second],
        );
        assert_eq!(
            command,
            format!(
                "HOMEBOY_DAEMON_STATE_DIR=/home/lab/.config/homeboy/runner-daemons/lab/ctrl /opt/homeboy daemon recover --attest-absent {first} {second}"
            )
        );
    }

    /// The state directory comes verbatim from the runner's plan, so shell
    /// metacharacters in it must never break out of the environment assignment.
    #[test]
    fn the_attested_reconcile_command_quotes_hostile_state_directories() {
        let command = remote_daemon_attested_reconcile_command(
            "/opt/homeboy",
            "/opt/evil dir'; daemon stop --lease-id other; '",
            &[uuid::Uuid::nil()],
        );
        assert!(
            command.starts_with(
                "HOMEBOY_DAEMON_STATE_DIR='/opt/evil dir'\\''; daemon stop --lease-id other; '\\''"
            ),
            "state directory must stay one quoted argv/environment token: {command}"
        );
        assert!(command.ends_with(&format!("--attest-absent {}", uuid::Uuid::nil())));
    }
}

pub(super) fn probe_remote_daemon_endpoint_until(
    client: &SshClient,
    status: &mut RemoteDaemonStatus,
    runner_id: Option<&str>,
    deadline: std::time::Instant,
) {
    if !status.reachable {
        return;
    }
    let Some(daemon) = status.daemon.as_mut() else {
        return;
    };
    if parse_loopback_daemon_addr(&daemon.address).is_err() {
        status.endpoint_probe_error = Some(
            "remote daemon status reported a non-loopback endpoint; refusing identity probe"
                .to_string(),
        );
        return;
    }
    let command = format!(
        "curl --fail --silent --show-error --max-time 2 {}/version",
        posix_quote_arg(&format!("http://{}", daemon.address))
    );
    let timeout = deadline.saturating_duration_since(std::time::Instant::now());
    if timeout.is_zero() {
        status.endpoint_probe_error = Some(
            "runner admission observation deadline exhausted before endpoint identity probe"
                .to_string(),
        );
        return;
    }
    let started = std::time::Instant::now();
    let output = client.execute_with_timeout(&command, timeout);
    crate::readonly_probe::record_probe_outcome(
        "runner_remote_endpoint_identity",
        runner_id,
        started,
        timeout,
        &output,
    );
    if !output.success {
        status.endpoint_probe_error = Some(command_failure_message(
            "remote daemon endpoint identity probe failed",
            &output,
        ));
        return;
    }
    let body: Value = match parse_json_from_mixed_stdout(&output.stdout) {
        Ok(body) => body,
        Err(error) => {
            status.endpoint_probe_error = Some(format!(
                "remote daemon endpoint identity probe returned invalid JSON: {error}"
            ));
            return;
        }
    };
    daemon.version = body
        .get("version")
        .and_then(Value::as_str)
        .or_else(|| body.pointer("/data/version").and_then(Value::as_str))
        .map(str::to_string);
    daemon.build_identity = body
        .pointer("/build_identity/display")
        .and_then(Value::as_str)
        .or_else(|| {
            body.pointer("/data/build_identity/display")
                .and_then(Value::as_str)
        })
        .map(str::to_string);
    if daemon.version.is_none() || daemon.build_identity.is_none() {
        status.endpoint_probe_error = Some(
            "remote daemon endpoint identity probe did not return both version and build identity"
                .to_string(),
        );
    }
    let command = format!(
        "curl --fail --silent --show-error --max-time 2 {}",
        posix_quote_arg(&format!(
            "http://{}{}",
            daemon.address,
            crate::connection::RUNNER_JOB_INVENTORY_PATH
        ))
    );
    let timeout = deadline.saturating_duration_since(std::time::Instant::now());
    if timeout.is_zero() {
        status.endpoint_probe_error = Some(
            "runner admission observation deadline exhausted before endpoint job probe".to_string(),
        );
        return;
    }
    let started = std::time::Instant::now();
    let output = client.execute_with_timeout(&command, timeout);
    crate::readonly_probe::record_probe_outcome(
        "runner_remote_typed_jobs",
        runner_id,
        started,
        timeout,
        &output,
    );
    if !output.success {
        status.endpoint_probe_error = Some(command_failure_message(
            "remote daemon typed job probe failed",
            &output,
        ));
        return;
    }
    let body: Value = match parse_json_from_mixed_stdout(&output.stdout) {
        Ok(body) => body,
        Err(error) => {
            status.endpoint_probe_error = Some(format!(
                "remote daemon typed job probe returned invalid JSON: {error}"
            ));
            return;
        }
    };
    let jobs = body
        .pointer("/data/body")
        .or_else(|| body.get("body"))
        .unwrap_or(&body);
    let Some(active) = jobs.get("active_runner_jobs").and_then(Value::as_array) else {
        status.endpoint_probe_error =
            Some("remote daemon typed job probe did not return active_runner_jobs".to_string());
        return;
    };
    let Some(stale) = jobs.get("stale_runner_jobs").and_then(Value::as_array) else {
        status.endpoint_probe_error =
            Some("remote daemon typed job probe did not return stale_runner_jobs".to_string());
        return;
    };
    status.work_evidence =
        RemoteDaemonWorkEvidence::from_unresolved_count(active.len().saturating_add(stale.len()));
}

fn remote_daemon_from_status(state: &Value) -> RemoteDaemon {
    RemoteDaemon {
        address: state
            .get("address")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        pid: state
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok()),
        lease_id: state
            .get("lease_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        version: state
            .get("active_version")
            .and_then(Value::as_str)
            .or_else(|| {
                state
                    .pointer("/build_identity/version")
                    .and_then(Value::as_str)
            })
            .map(str::to_string),
        build_identity: state
            .get("active_build")
            .and_then(Value::as_str)
            .or_else(|| {
                state
                    .pointer("/build_identity/display")
                    .and_then(Value::as_str)
            })
            .map(str::to_string),
        service_managed: state
            .get("service_manager")
            .is_some_and(|manager| !manager.is_null()),
    }
}

pub(super) fn remote_daemon_active_jobs(data: &Value) -> usize {
    let count = |value: Option<&Value>| {
        value
            .and_then(Value::as_u64)
            .map(|count| usize::try_from(count).unwrap_or(usize::MAX))
            .unwrap_or(0)
    };
    // Compact daemon-status/v1 retains shown and omitted work outside the full
    // freshness object. Absence of that object must not authorize cold start
    // over retained work, even when lease coordinates are missing.
    let shown = data
        .get("active_jobs")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let compact = shown.saturating_add(count(data.pointer("/truncation/active_jobs/omitted")));
    count(data.pointer("/freshness/active_jobs")).max(compact)
}

fn remote_daemon_command(homeboy: &str, args: &str) -> String {
    let state_dir = remote_daemon_state_dir();
    format!(
        "HOMEBOY_DAEMON_STATE_DIR=\"{state_dir}\" {} {args}",
        posix_quote_arg(homeboy),
    )
}

fn remote_daemon_state_dir() -> String {
    format!("$HOME/{}", crate::connection::daemon_state_dir())
}

/// Schema of `homeboy daemon plan` data (#15557 C5).
pub(crate) const REMOTE_DAEMON_PLAN_SCHEMA: &str = "homeboy/daemon-lifecycle-plan/v1";

/// Run the runner daemon's own lifecycle planner in its router frame.
///
/// The remote daemon observes and plans itself with the same planner
/// `daemon recover` follows locally, so controller and runner never disagree
/// on what a generation's state means.
pub(crate) fn remote_daemon_lifecycle_plan(
    client: &SshClient,
    homeboy: &str,
) -> std::result::Result<homeboy_core::daemon::lifecycle_plan::Plan, String> {
    let command = remote_daemon_command(homeboy, "daemon plan");
    let output = client.execute_with_timeout(&command, REMOTE_DAEMON_STATUS_TIMEOUT);
    if !output.success {
        return Err(command_failure_message(
            "remote daemon lifecycle plan failed",
            &output,
        ));
    }
    let envelope = parse_envelope(&output.stdout)
        .map_err(|error| format!("remote daemon lifecycle plan returned invalid JSON: {error}"))?;
    if !envelope.success {
        return Err(format!(
            "remote daemon lifecycle plan returned an error: {}",
            envelope.error.unwrap_or(Value::Null)
        ));
    }
    let data = envelope
        .data
        .ok_or_else(|| "remote daemon lifecycle plan returned no data".to_string())?;
    parse_remote_lifecycle_plan(&data)
}

/// Parse `daemon plan` data, refusing any other schema.
pub(crate) fn parse_remote_lifecycle_plan(
    data: &Value,
) -> std::result::Result<homeboy_core::daemon::lifecycle_plan::Plan, String> {
    if data.get("schema").and_then(Value::as_str) != Some(REMOTE_DAEMON_PLAN_SCHEMA) {
        return Err(format!(
            "remote daemon lifecycle plan has unexpected schema {:?}",
            data.get("schema")
                .and_then(Value::as_str)
                .unwrap_or("missing")
        ));
    }
    serde_json::from_value(data.get("plan").cloned().unwrap_or(Value::Null))
        .map_err(|error| format!("remote daemon lifecycle plan is unreadable: {error}"))
}

/// Hard wall clock for one attested dead-lease recovery. The remote command
/// re-proves PID death under the owner lock, terminalizes the exact job set,
/// and starts a replacement daemon, so it legitimately outlives a status probe.
pub(crate) const REMOTE_ATTESTED_RECONCILE_TIMEOUT: Duration = Duration::from_secs(120);

/// One daemon command bound to an exact remote state directory, taken
/// verbatim from the runner's own lifecycle plan, never derived.
pub(crate) fn remote_state_dir_daemon_command(
    homeboy: &str,
    state_dir: &str,
    args: &str,
) -> String {
    format!(
        "HOMEBOY_DAEMON_STATE_DIR={} {} {args}",
        posix_quote_arg(state_dir),
        posix_quote_arg(homeboy),
    )
}

/// The state-dir-bound workload-absence attestation, as one shell command.
///
/// `daemon recover --attest-absent` executed on the runner in the exact state
/// directory the runner's lifecycle plan named. The remote store owns every
/// refusal — a recorded child identity, a live generation, an out-of-scope
/// job — and refuses the whole set if any one fails, so this frame only binds
/// the attestation to one exact scope.
pub(crate) fn remote_daemon_attested_reconcile_command(
    homeboy: &str,
    state_dir: &str,
    job_ids: &[uuid::Uuid],
) -> String {
    let mut args = vec![
        "daemon".to_string(),
        "recover".to_string(),
        "--attest-absent".to_string(),
    ];
    args.extend(job_ids.iter().map(ToString::to_string));
    let rendered_args = args
        .iter()
        .map(|arg| posix_quote_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");
    remote_state_dir_daemon_command(homeboy, state_dir, &rendered_args)
}

/// Execute one already-constructed attested reconcile command over SSH.
pub(crate) fn execute_attested_reconcile_command(
    client: &SshClient,
    command: &str,
) -> std::result::Result<Value, String> {
    let output = client.execute_with_timeout(command, REMOTE_ATTESTED_RECONCILE_TIMEOUT);
    if !output.success {
        if let Ok(envelope) = parse_envelope(&output.stdout) {
            if !envelope.success {
                return Err(attested_reconcile_refusal(
                    command,
                    envelope.error.as_ref(),
                    &output,
                ));
            }
        }
        return Err(command_failure_message(
            "remote attested dead-lease reconcile failed",
            &output,
        ));
    }
    let envelope = parse_envelope(&output.stdout).map_err(|error| {
        format!("remote attested dead-lease reconcile returned invalid JSON: {error}")
    })?;
    if !envelope.success {
        return Err(attested_reconcile_refusal(
            command,
            envelope.error.as_ref(),
            &output,
        ));
    }
    envelope
        .data
        .ok_or_else(|| "remote attested dead-lease reconcile returned no data".to_string())
}

/// Prefix a remote store refusal with just enough context to locate the
/// command, keeping the refusal text itself verbatim.
fn attested_reconcile_refusal(
    command: &str,
    error: Option<&Value>,
    output: &homeboy_core::server::CommandOutput,
) -> String {
    let detail = match error {
        Some(Value::String(text)) => text.clone(),
        Some(value) => value.to_string(),
        None => command_failure_message("remote attested dead-lease reconcile failed", output),
    };
    format!("remote attested dead-lease reconcile refused: {detail}; command: {command}")
}

pub(super) fn remote_daemon_force_stop(
    client: &SshClient,
    homeboy: &str,
    lease_id: &str,
) -> std::result::Result<(), String> {
    let command = remote_daemon_command(
        homeboy,
        &format!("daemon stop --lease-id {}", posix_quote_arg(lease_id),),
    );
    let output = client.execute_with_timeout(&command, REMOTE_DAEMON_STATUS_TIMEOUT);
    if !output.success {
        return Err(command_failure_message(
            "remote daemon stop failed",
            &output,
        ));
    }
    let envelope = parse_envelope(&output.stdout)
        .map_err(|error| format!("remote daemon stop returned invalid JSON: {error}"))?;
    if !envelope.success {
        return Err("remote daemon stop returned an error envelope".to_string());
    }
    if envelope
        .data
        .as_ref()
        .and_then(|data| data.get("action"))
        .and_then(Value::as_str)
        != Some("stop")
    {
        return Err("remote daemon stop returned an unexpected response".to_string());
    }
    Ok(())
}

pub(super) fn parse_envelope(stdout: &str) -> serde_json::Result<CliEnvelope> {
    parse_json_from_mixed_stdout(stdout)
}

pub(crate) fn parse_json_from_mixed_stdout<T>(stdout: &str) -> serde_json::Result<T>
where
    T: serde::de::DeserializeOwned,
{
    match serde_json::from_str(stdout.trim()) {
        Ok(value) => Ok(value),
        Err(original) => {
            for (index, ch) in stdout.char_indices() {
                if ch != '{' {
                    continue;
                }
                let mut stream = serde_json::Deserializer::from_str(&stdout[index..]).into_iter();
                if let Some(Ok(value)) = stream.next() {
                    return Ok(value);
                }
            }
            Err(original)
        }
    }
}

pub(super) fn parse_loopback_daemon_addr(address: &str) -> std::result::Result<SocketAddr, ()> {
    let addr: SocketAddr = address.parse().map_err(|_| ())?;
    if addr.ip().is_loopback() {
        Ok(addr)
    } else {
        Err(())
    }
}

pub(super) fn reserve_loopback_port() -> Result<u16> {
    let listener = TcpListener::bind((IpAddr::from([127, 0, 0, 1]), 0)).map_err(|err| {
        Error::internal_io(
            err.to_string(),
            Some("reserve local tunnel port".to_string()),
        )
    })?;
    let port = listener
        .local_addr()
        .map_err(|err| {
            Error::internal_io(err.to_string(), Some("read local tunnel port".to_string()))
        })?
        .port();
    drop(listener);
    Ok(port)
}

pub(super) fn wait_for_tcp(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}
