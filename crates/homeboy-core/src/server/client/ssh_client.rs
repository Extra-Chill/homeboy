use crate::error::posix_quote_arg;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::engine::shell;
use crate::engine::shell::{quote_runner_env_value, remote_shell_path_preamble};
use crate::error::{Error, Result};

use super::super::session::ensure_control_path_parent;
use super::super::ssh_args::{client_ssh_args, SshArgOptions, SshPortFlag};
use super::super::{ManagedSshSession, ManagedSshSessionOutput, Server};
use super::host::{is_local_host, is_transient_ssh_error};
use super::local_exec::{
    execute_local_command, execute_local_command_in_dir_with_timeout,
    execute_local_command_interactive, execute_local_command_with_piped_stdin,
    execute_local_command_with_piped_stdin_and_timeout, execute_local_command_with_stdin,
    execute_local_command_with_stdin_and_timeout, piped_stdin_file, spawn_stdin_pump, StdinSource,
};
use super::runner_session::BATCH_TIMEOUT;
use super::{CommandOutput, SshClient};

const MANAGED_SESSION_OPERATION_TIMEOUT: Duration = Duration::from_secs(10);

/// Sentinel terminating the secret-env block streamed over the SSH channel's
/// stdin. Chosen to never collide with an env var name or a `NAME=VALUE` line.
pub(crate) const SECRET_ENV_STDIN_SENTINEL: &str = "__HOMEBOY_SECRET_ENV_END__";

/// Values at or below this length are `export`ed as before. Above it, Linux's
/// `MAX_ARG_STRLEN` (32 pages, 128KiB) makes `export`ing the value unsafe: it
/// would break every later `execve()` in the same shell, including probes
/// that never reference the value (homeboy#15001). Comfortably below the
/// 128KiB kernel limit to leave headroom for the `NAME=` prefix and whatever
/// else is already exported in the shell.
const SECRET_ENV_ARGV_SAFE_VALUE_LEN: usize = 100_000;

/// Where a command's stdin bytes come from when it is dispatched over SSH (or
/// the localhost fast path).
#[derive(Clone, Copy)]
enum SshStdin<'a> {
    /// No stdin payload — the remote command inherits an empty stdin.
    None,
    /// Stream a local file as the command's stdin (used by `upload_file`).
    File(&'a str),
    /// Stream in-memory bytes as the command's stdin (used to deliver the
    /// secret-env block without placing secrets in the command argv).
    Inline(&'a [u8]),
}

/// POSIX-sh prologue that imports a secret-env block streamed over stdin.
///
/// Each line before the sentinel is a literal `NAME=VALUE` pair. Names and
/// values arrive on the SSH channel's stdin, so neither the controller-local
/// `ssh` argv nor the remote login-shell argv (both visible in `ps`) ever carry
/// the secret. A value containing a literal newline is the one unsupported
/// shape; OAuth/API tokens never contain one.
///
/// Values at or below [`SECRET_ENV_ARGV_SAFE_VALUE_LEN`] are applied with the
/// `export` builtin, exactly as before: `export "$key=$value"` treats its
/// dynamically-named operand as data, not shell syntax, so metacharacters in
/// a value are inert (no command injection, no `eval`).
///
/// Larger values are never `export`ed. Once a value is exported it becomes
/// part of every later `execve()`'s envp in that shell, and Linux enforces
/// `MAX_ARG_STRLEN` (32 pages, 128KiB) per argv/envp string — an oversized
/// exported value makes *every subsequent command* in the composed script
/// fail with "Argument list too long", including probes that never reference
/// it (homeboy#15001). Instead the value is round-tripped through a private
/// `mktemp` file into a plain (unexported) shell variable via `read`, which —
/// like `export` — treats its operand as a variable name to bind, not shell
/// syntax to parse, so this is injection-safe the same way. The variable
/// stays usable via ordinary parameter expansion (`$KEY`, `${#KEY}`, …) in
/// this shell; it just never reaches a child process's own environment,
/// because there was never a safe way to deliver a value this large through
/// `execve()`'s envp in the first place.
fn secret_env_stdin_read_loop() -> String {
    format!(
        "while IFS= read -r __homeboy_env_line; do \
[ \"$__homeboy_env_line\" = \"{sentinel}\" ] && break; \
__homeboy_env_key=${{__homeboy_env_line%%=*}}; \
__homeboy_env_val=${{__homeboy_env_line#*=}}; \
if [ ${{#__homeboy_env_val}} -gt {threshold} ]; then \
__homeboy_env_tmp=$(mktemp) || exit 1; \
printf '%s\\n' \"$__homeboy_env_val\" > \"$__homeboy_env_tmp\" || exit 1; \
IFS= read -r \"$__homeboy_env_key\" < \"$__homeboy_env_tmp\" || exit 1; \
rm -f \"$__homeboy_env_tmp\"; \
else \
export \"$__homeboy_env_key=$__homeboy_env_val\"; \
fi; \
done",
        sentinel = SECRET_ENV_STDIN_SENTINEL,
        threshold = SECRET_ENV_ARGV_SAFE_VALUE_LEN,
    )
}

/// Prepend the secret-env read loop to an already-composed command line so the
/// secrets are imported before the command runs.
pub(crate) fn wrap_command_with_secret_env_read_loop(command_line: &str) -> String {
    format!("{} && {}", secret_env_stdin_read_loop(), command_line)
}

/// Serialize the secret env map into the stdin block consumed by
/// [`secret_env_stdin_read_loop`]. Sorted for deterministic output.
pub(crate) fn build_secret_env_stdin_block(secret_env: &BTreeMap<String, String>) -> Vec<u8> {
    let mut block = String::new();
    for (key, value) in secret_env {
        block.push_str(key);
        block.push('=');
        block.push_str(value);
        block.push('\n');
    }
    block.push_str(SECRET_ENV_STDIN_SENTINEL);
    block.push('\n');
    block.into_bytes()
}

fn write_inline_stdin(writer: &mut impl Write, stdin: &[u8]) -> std::io::Result<()> {
    writer.write_all(stdin)
}

fn collect_ssh_child_output(
    child: &mut std::process::Child,
    pid: u32,
    status: Option<std::io::Result<std::process::ExitStatus>>,
    stdin_failed: bool,
    interrupted_signal: Option<i32>,
    stdout: Option<Receiver<Vec<u8>>>,
    stderr: Option<Receiver<Vec<u8>>>,
) -> CommandOutput {
    let wait_failed = status.as_ref().is_some_and(|status| status.is_err());
    let deadline = Instant::now() + PROCESS_CLEANUP_ALLOWANCE;
    if wait_failed {
        let _ = terminate_process_group_with_deadline(child, pid, deadline);
    } else if status
        .as_ref()
        .and_then(|status| status.as_ref().ok())
        .is_some_and(std::process::ExitStatus::success)
    {
        // A remote shell can exit successfully while a descendant still owns
        // the SSH pipes. Reap our process group before waiting for EOF so that
        // successful bounded commands cannot become false transport failures.
        terminate_unreaped_process_group(pid);
    }
    let (stdout, mut stderr, streams_stalled) = collect_streams_before(stdout, stderr, deadline);
    if streams_stalled {
        terminate_unreaped_process_group(pid);
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str("Homeboy SSH stream drain exceeded its cleanup deadline.");
    }
    if stdin_failed {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str("Homeboy SSH stdin delivery failed before command completion.");
    }
    if status.is_none() {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str("Homeboy SSH cleanup outcome is indeterminate after its bounded deadline.");
    }
    let stderr =
        crate::server::process_cleanup::stderr_with_interruption(stderr, interrupted_signal);
    match status {
        Some(Ok(status)) => CommandOutput {
            stdout,
            stderr,
            success: status.success()
                && !stdin_failed
                && !streams_stalled
                && interrupted_signal.is_none(),
            exit_code: if streams_stalled {
                124
            } else if stdin_failed && status.code().unwrap_or(-1) == 0 {
                1
            } else {
                crate::server::process_cleanup::interrupted_exit_code(
                    interrupted_signal,
                    status.code().unwrap_or(-1),
                )
            },
            timed_out: streams_stalled,
            observation: if stdin_failed {
                super::CommandObservation::StdinDeliveryFailed
            } else if interrupted_signal.is_some() {
                super::CommandObservation::Cancelled
            } else if streams_stalled {
                super::CommandObservation::StreamDrainTimedOut
            } else {
                super::CommandObservation::Complete
            },
            child_resource: None,
        },
        Some(Err(error)) => CommandOutput {
            stdout,
            stderr: format!("{stderr}\nSSH error: {error}"),
            success: false,
            exit_code: -1,
            timed_out: false,
            observation: if stdin_failed {
                super::CommandObservation::StdinDeliveryFailed
            } else {
                super::CommandObservation::TransportObservationFailed
            },
            child_resource: None,
        },
        None => CommandOutput {
            stdout,
            stderr,
            success: false,
            exit_code: -1,
            timed_out: false,
            observation: if stdin_failed {
                super::CommandObservation::StdinDeliveryFailed
            } else {
                super::CommandObservation::TransportObservationFailed
            },
            child_resource: None,
        },
    }
}

pub(super) fn run_ssh_with_child(mut cmd: Command) -> CommandOutput {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    crate::server::process_cleanup::configure_process_group_cleanup(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => return ssh_process_error(error),
    };
    let pid = child.id();
    let stdout = child.stdout.take().map(read_stream);
    let stderr = child.stderr.take().map(read_stream);
    let (status, interrupted_signal) = wait_ssh_child_or_cleanup_signal(&mut child, pid);
    collect_ssh_child_output(
        &mut child,
        pid,
        status,
        false,
        interrupted_signal,
        stdout,
        stderr,
    )
}

/// Wait for an untimed SSH child while honoring a cancelled caller.
///
/// `configure_process_group_cleanup` replaced the default SIGINT/SIGTERM
/// disposition with a recording handler, so the signal no longer terminates
/// this process. A blocking `wait()` therefore outlived its caller's deadline
/// (for example `timeout 180 homeboy ssh ...`) until something SIGKILLed it
/// (#20343). Poll the recorded signal the same way the bounded loops do
/// (#10418) and terminate the child's process group when it arrives.
fn wait_ssh_child_or_cleanup_signal(
    child: &mut std::process::Child,
    pid: u32,
) -> (
    Option<std::io::Result<std::process::ExitStatus>>,
    Option<i32>,
) {
    loop {
        if let Some(signal) = crate::server::process_cleanup::active_cleanup_signal() {
            let deadline = Instant::now() + PROCESS_CLEANUP_ALLOWANCE;
            let status = terminate_process_group_with_deadline(child, pid, deadline)
                .ok()
                .flatten()
                .map(Ok);
            return (status, Some(signal));
        }
        match child.try_wait() {
            Ok(Some(status)) => return (Some(Ok(status)), None),
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(error) => return (Some(Err(error)), None),
        }
    }
}

impl SshClient {
    pub fn from_server(server: &Server, server_id: &str) -> Result<Self> {
        let identity_file = match &server.identity_file {
            Some(path) if !path.is_empty() => {
                let expanded = shellexpand::tilde(path).to_string();
                if !std::path::Path::new(&expanded).exists() {
                    return Err(Error::ssh_identity_file_not_found(
                        server_id.to_string(),
                        expanded,
                    ));
                }
                Some(expanded)
            }
            _ => None,
        };

        let is_local = is_local_host(&server.host);
        if is_local {
            log_status!(
                "ssh",
                "Server '{}' is localhost — using local execution",
                server_id
            );
        }

        let session = ManagedSshSession::from_server(server);

        Ok(Self {
            host: server.host.clone(),
            user: server.user.clone(),
            port: server.port,
            identity_file,
            auth: session,
            is_local,
            env: server.env.clone(),
        })
    }

    /// A client for this machine: every command and file operation runs
    /// locally, the same mode a localhost server selects.
    pub fn local() -> Self {
        Self {
            host: "localhost".to_string(),
            user: String::new(),
            port: 22,
            identity_file: None,
            auth: None,
            is_local: true,
            env: Default::default(),
        }
    }

    /// Apply bounded execution only to a sequence of short diagnostic probes.
    /// Ordinary runner commands retain their existing execution semantics.
    pub fn scoped_probe_limits(
        &self,
        per_probe: Duration,
        overall: Duration,
        progress_prefix: Option<&str>,
    ) -> ProbeLimitsGuard {
        ACTIVE_PROBE_LIMITS.with(|limits| {
            limits.borrow_mut().push(ProbeLimits {
                per_probe,
                overall,
                started: Instant::now(),
                progress_prefix: progress_prefix.map(str::to_owned),
                timed_out: Arc::new(Mutex::new(Vec::new())),
            });
        });
        ProbeLimitsGuard {}
    }

    pub fn timed_out_probes(&self) -> Vec<BoundedProbeTimeout> {
        ACTIVE_PROBE_LIMITS.with(|limits| {
            limits
                .borrow()
                .last()
                .map(ProbeLimits::timed_out_probes)
                .unwrap_or_default()
        })
    }

    pub fn remaining_probe_budget(&self) -> Option<Duration> {
        ACTIVE_PROBE_LIMITS.with(|limits| {
            limits
                .borrow()
                .last()
                .map(|limits| limits.overall.saturating_sub(limits.started.elapsed()))
        })
    }

    pub(crate) fn build_ssh_args(&self, command: Option<&str>, interactive: bool) -> Vec<String> {
        self.build_ssh_args_with_multiplexing(command, interactive, false)
    }

    fn build_ssh_args_with_multiplexing(
        &self,
        command: Option<&str>,
        interactive: bool,
        disable_multiplexing: bool,
    ) -> Vec<String> {
        client_ssh_args(
            self,
            SshArgOptions {
                interactive,
                batch_mode: true,
                connect_timeout: true,
                keepalive: true,
                disable_multiplexing,
                port_flag: Some(SshPortFlag::Lowercase),
                command,
                ..SshArgOptions::default()
            },
        )
    }

    fn managed_session(&self) -> Result<&ManagedSshSession> {
        self.auth.as_ref().ok_or_else(|| {
            Error::validation_invalid_argument(
                "auth.mode",
                "Server is not configured for managed SSH sessions",
                None,
                Some(vec![
                    "Run: homeboy server connect <server> after configuring server auth"
                        .to_string(),
                ]),
            )
        })
    }

    fn session_args(&self) -> Result<Vec<String>> {
        let mut args = super::super::ssh_args::client_connection_args(
            &self.user,
            &self.host,
            self.port,
            self.identity_file.as_deref(),
            None,
            SshArgOptions {
                interactive: true, // No deploy-scoped mux or noninteractive defaults.
                port_flag: Some(SshPortFlag::Lowercase),
                ..SshArgOptions::default()
            },
        );
        args.extend([
            "-S".to_string(),
            self.managed_session()?.control_path.clone(),
        ]);
        Ok(args)
    }

    pub(super) fn build_session_control_args(&self, operation: &str) -> Result<Vec<String>> {
        let mut args = self.session_args()?;
        args.extend([
            "-O".to_string(),
            operation.to_string(),
            self.session_target(),
        ]);
        Ok(args)
    }

    fn session_target(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }

    pub(super) fn resolve_session_socket(&self, batch: bool) -> Result<Option<std::path::PathBuf>> {
        let mut args = self.session_args()?;
        args.extend(["-G".to_string(), self.session_target()]);
        let output = self.run_session_ssh(args, BATCH_TIMEOUT, true, false, "ssh");
        if !output.success
            || (batch
                && output.stdout.lines().any(|line| {
                    line.strip_prefix("proxycommand ")
                        .or_else(|| line.strip_prefix("proxyjump "))
                        .is_some_and(|value| value != "none")
                }))
        {
            // A proxy runs a user-configured command (or another ssh) whose
            // authentication and prompt settings we do not control.
            return Ok(None);
        }
        Ok(output.stdout.lines().find_map(|line| {
            line.strip_prefix("controlpath ")
                .filter(|path| *path != "none")
                .map(Into::into)
        }))
    }

    pub(super) fn open_managed_session(&self, batch: bool) -> Result<ManagedSshSessionOutput> {
        let session = self.managed_session()?;
        let mut args = self.session_args()?;
        args.extend([
            "-M".to_string(),
            "-N".to_string(),
            "-f".to_string(),
            "-o".to_string(),
            "ControlMaster=yes".to_string(),
            "-o".to_string(),
            format!("ControlPersist={}", session.persist),
        ]);
        if batch {
            for option in [
                "BatchMode=yes",
                "ConnectTimeout=2",
                "ConnectionAttempts=1",
                "NumberOfPasswordPrompts=0",
                "StrictHostKeyChecking=yes",
                "UpdateHostKeys=no",
                "IdentityAgent=none",
                "AddKeysToAgent=no",
                "PKCS11Provider=none",
                "SecurityKeyProvider=none",
                "IgnoreUnknown=UseKeychain",
                "UseKeychain=no",
                "PermitLocalCommand=no",
                "KnownHostsCommand=none",
                "ClearAllForwardings=yes",
            ] {
                args.extend(["-o".to_string(), option.to_string()]);
            }
        }
        args.push(self.session_target());
        let timeout = if batch {
            BATCH_TIMEOUT
        } else {
            MANAGED_SESSION_OPERATION_TIMEOUT
        };
        let output = self.run_session_ssh(args, timeout, batch, batch, "ssh");
        Ok(self.session_output(output, true))
    }

    pub fn connect_managed_session(&self) -> Result<ManagedSshSessionOutput> {
        if self.is_local {
            return Ok(self.local_managed_session_output(true));
        }
        let session = self.managed_session()?;
        let mut lock = self.lock_runner_session()?;
        if lock.is_none() {
            ensure_control_path_parent(std::path::Path::new(&session.control_path))?;
        }
        let output = if let Some(lock) = &mut lock {
            let check = self.check_session(BATCH_TIMEOUT)?;
            let output = if check.live {
                check
            } else {
                self.open_managed_session(false)?
            };
            // A failed explicit attempt permits auto-open again, after the same
            // cooldown as an unsuccessful automatic attempt.
            lock.write(if output.live { "" } else { "retry" })?;
            output
        } else {
            self.open_managed_session(false)?
        };
        drop(lock);
        if output.exit_code == 0 {
            return Ok(output);
        }
        Ok(self.with_per_command_connect_fallback(output, self.execute("true")))
    }

    pub(crate) fn with_per_command_connect_fallback(
        &self,
        mut output: ManagedSshSessionOutput,
        probe: CommandOutput,
    ) -> ManagedSshSessionOutput {
        if probe.success {
            output.live = false;
            output.exit_code = 0;
            if !output.stderr.is_empty() && !output.stderr.ends_with('\n') {
                output.stderr.push('\n');
            }
            output.stderr.push_str("Persistent SSH control-master setup failed, but per-command SSH succeeded. This server may close master sessions after authentication; Homeboy will continue without a live control socket.");
        }
        output
    }

    pub fn check_managed_session(&self) -> Result<ManagedSshSessionOutput> {
        if self.is_local {
            return Ok(self.local_managed_session_output(true));
        }
        let timeout = if self.managed_session()?.runner {
            BATCH_TIMEOUT
        } else {
            MANAGED_SESSION_OPERATION_TIMEOUT
        };
        self.check_session(timeout)
    }

    pub(super) fn check_session(&self, timeout: Duration) -> Result<ManagedSshSessionOutput> {
        let args = self.build_session_control_args("check")?;
        Ok(self.run_managed_session_command_with_program(args, true, timeout, "ssh"))
    }

    pub fn disconnect_managed_session(&self) -> Result<ManagedSshSessionOutput> {
        if self.is_local {
            return Ok(self.local_managed_session_output(false));
        }
        let mut lock = self.lock_runner_session()?;
        if let Some(lock) = &mut lock {
            lock.disconnect()?;
        }
        let args = self.build_session_control_args("exit")?;
        Ok(self.run_managed_session_command_with_program(
            args,
            false,
            MANAGED_SESSION_OPERATION_TIMEOUT,
            "ssh",
        ))
    }

    pub(super) fn run_managed_session_command_with_program(
        &self,
        args: Vec<String>,
        expect_live_on_success: bool,
        timeout: Duration,
        program: impl AsRef<std::ffi::OsStr>,
    ) -> ManagedSshSessionOutput {
        let output = self.run_session_ssh(args, timeout, true, false, program);
        self.session_output(output, expect_live_on_success)
    }

    fn run_session_ssh(
        &self,
        args: Vec<String>,
        timeout: Duration,
        unattended: bool,
        discard_output: bool,
        program: impl AsRef<std::ffi::OsStr>,
    ) -> CommandOutput {
        let mut command = Command::new(program);
        command.args(args);
        if discard_output {
            // The persistent child must not hold the controller's pipes open.
            command.stdout(Stdio::null()).stderr(Stdio::null());
        } else {
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
        }
        if unattended {
            command
                .stdin(Stdio::null())
                .env("SSH_ASKPASS_REQUIRE", "never")
                .env("LC_ALL", "C");
        }
        crate::server::process_cleanup::configure_process_group_cleanup(&mut command);
        execute_command_with_writer_factory(
            command,
            None,
            timeout,
            Duration::from_millis(2),
            |_, _| (std::sync::mpsc::channel().1, None),
        )
    }

    fn session_output(&self, output: CommandOutput, expect_live: bool) -> ManagedSshSessionOutput {
        let mut stderr = output.stderr;
        if output.timed_out {
            let control_path = &self.auth.as_ref().expect("managed session").control_path;
            stderr.push_str(&format!(
                "\nManaged SSH control operation timed out during mux control; target={}; configured_host={}; control_path={control_path}.",
                self.session_target(), self.host,
            ));
        }
        ManagedSshSessionOutput {
            session: self.output_session_config(),
            live: output.success && expect_live,
            stdout: output.stdout,
            stderr,
            exit_code: output.exit_code,
        }
    }

    fn local_managed_session_output(&self, live: bool) -> ManagedSshSessionOutput {
        ManagedSshSessionOutput {
            session: self.output_session_config(),
            live,
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        }
    }

    pub(crate) fn output_session_config(&self) -> ManagedSshSession {
        self.auth
            .clone()
            .expect("managed session output requires managed session authentication")
    }

    pub fn execute(&self, command: &str) -> CommandOutput {
        if let Some(limits) = ACTIVE_PROBE_LIMITS.with(|limits| limits.borrow().last().cloned()) {
            return limits.execute(self, command);
        }
        let effective = self.prepend_env(command);
        self.execute_with_stdin(&effective, SshStdin::None)
    }

    /// Execute a mutation once, without replaying it after an ambiguous SSH failure.
    pub fn execute_without_retry(&self, command: &str) -> CommandOutput {
        self.execute_once(&self.prepend_env(command), SshStdin::None)
    }

    /// Execute a command with bytes read directly from the controller's stdin.
    ///
    /// This is intentionally separate from [`execute`]: callers must opt in
    /// after establishing that stdin is piped. Input-bearing commands are never
    /// retried because a partial stream cannot be replayed safely.
    pub fn execute_with_piped_stdin(&self, command: &str) -> CommandOutput {
        let effective = self.prepend_env(command);
        if self.is_local {
            return execute_local_command_with_piped_stdin(&effective);
        }

        let stdin = match piped_stdin_file() {
            Ok(stdin) => stdin,
            Err(error) => return ssh_process_error(error),
        };

        let remote_command = wrap_owned_remote_command(&effective);
        let args = self.build_ssh_args(Some(&remote_command), false);
        let mut cmd = Command::new("ssh");
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        run_command_with_stdin_source(cmd, StdinSource::Piped(stdin))
    }

    /// Execute a stdin-streaming command with a hard wall-clock deadline.
    pub fn execute_with_piped_stdin_and_timeout(
        &self,
        command: &str,
        timeout: Duration,
    ) -> CommandOutput {
        if self.is_local {
            return execute_local_command_with_piped_stdin_and_timeout(
                &self.prepend_env(command),
                timeout,
            );
        }
        let stdin = match piped_stdin_file() {
            Ok(stdin) => stdin,
            Err(error) => return ssh_process_error(error),
        };
        self.execute_with_stream_and_timeout(command, stdin, timeout)
    }

    /// Execute an owned command with a caller-supplied input stream.
    pub fn execute_with_stream_and_timeout(
        &self,
        command: &str,
        stdin: std::fs::File,
        timeout: Duration,
    ) -> CommandOutput {
        let effective = self.prepend_env(command);
        let mut cmd = if self.is_local {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", &effective]);
            cmd
        } else {
            let remote_command = wrap_owned_remote_command(&effective);
            let mut cmd = Command::new("ssh");
            cmd.args(self.build_ssh_args(Some(&remote_command), false));
            cmd
        };
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::server::process_cleanup::configure_process_group_cleanup(&mut cmd);
        execute_command_with_stdin_source_timeout(cmd, StdinSource::Piped(stdin), timeout)
    }

    /// Execute a short, read-only probe with a hard wall-clock deadline.
    ///
    /// Status/version checks must return partial diagnostics instead of allowing
    /// an unavailable remote command to block the entire dashboard.
    pub fn execute_with_timeout(&self, command: &str, timeout: Duration) -> CommandOutput {
        let effective = self.prepend_env(command);
        if self.is_local {
            return execute_local_command_in_dir_with_timeout(&effective, None, None, timeout);
        }
        self.execute_ssh_with_timeout(&effective, None, timeout)
    }

    /// Read binary command output through an observer, with bounded diagnostic
    /// capture and an invocation-owned process tree. The observer can request
    /// early termination (for example, when a download exceeds its byte cap).
    pub fn stream_read_with_timeout(
        &self,
        command: &str,
        timeout: Duration,
        observer: Option<homeboy_engine_primitives::command::StreamChunkObserver>,
        mut stop: impl FnMut() -> bool,
    ) -> std::io::Result<homeboy_engine_primitives::command::SupervisedCommandOutput> {
        use homeboy_engine_primitives::command::{
            wait_with_bounded_output_supervised_with_progress_owned, ExecutionOwner,
        };

        let effective = self.prepend_env(command);
        let mut child = if self.is_local {
            let mut child = Command::new("sh");
            child.args(["-c", &effective]);
            child
        } else {
            let mut child = Command::new("ssh");
            // Preserve explicitly managed authentication sessions. Otherwise
            // own the connection and do not create a persistent SSH master.
            child.args(self.build_ssh_args_with_multiplexing(
                Some(&wrap_owned_remote_command(&effective)),
                false,
                self.auth.is_none(),
            ));
            child
        };
        child
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (signals_at_entry, _) = crate::server::process_cleanup::termination_signals();
        crate::server::process_cleanup::install_termination_observer();
        let mut cancelled = || {
            stop()
                || crate::server::process_cleanup::termination_signals().0 != signals_at_entry
                || crate::foreground_wait::stop_requested().is_some()
        };
        if cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "interrupted by caller",
            ));
        }
        let mut owner = ExecutionOwner::spawn(&mut child)?;
        wait_with_bounded_output_supervised_with_progress_owned(
            &mut owner,
            4096,
            timeout,
            None,
            Duration::from_secs(10),
            observer,
            cancelled,
            |_| Ok(()),
        )
    }

    /// Execute with this client's environment delivered over stdin instead of
    /// interpolated into the remote command argv.
    ///
    /// This preserves the configured environment while keeping request-sized
    /// values out of the controller and remote shell command lines.
    pub fn execute_with_materialized_env(&self, command: &str) -> CommandOutput {
        let env = self
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let command = wrap_command_with_secret_env_read_loop(&format!(
            "{} && {}",
            remote_shell_path_preamble(),
            command
        ));
        let input = build_secret_env_stdin_block(&env);
        if self.is_local {
            return execute_local_command_with_stdin(&command, &input);
        }
        self.execute_with_stdin(&command, SshStdin::Inline(&input))
    }

    /// Execute with a materialized environment and a hard wall-clock deadline.
    pub fn execute_with_materialized_env_and_timeout(
        &self,
        command: &str,
        timeout: Duration,
    ) -> CommandOutput {
        let env = self
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let command = wrap_command_with_secret_env_read_loop(&format!(
            "{} && {}",
            remote_shell_path_preamble(),
            command
        ));
        let input = build_secret_env_stdin_block(&env);
        if self.is_local {
            return execute_local_command_with_stdin_and_timeout(&command, &input, timeout);
        }
        self.execute_ssh_with_timeout(&command, Some(&input), timeout)
    }

    /// Execute a command with replayable bytes delivered over stdin and a hard
    /// wall-clock deadline.
    pub fn execute_with_input_and_timeout(
        &self,
        command: &str,
        input: &[u8],
        timeout: Duration,
    ) -> CommandOutput {
        let effective = self.prepend_env(command);
        if self.is_local {
            return execute_local_command_with_stdin_and_timeout(&effective, input, timeout);
        }
        self.execute_ssh_with_timeout(&effective, Some(input), timeout)
    }

    /// Execute `command` with secret env vars delivered over stdin instead of
    /// interpolated into the SSH command argv.
    ///
    /// Non-secret env (PATH and other public config) is still exported inline by
    /// [`prepend_env`], preserving `$PATH`-style shell expansion. The secret
    /// values are streamed as a `NAME=VALUE` block (terminated by a sentinel)
    /// over the SSH channel's stdin and imported by a read loop, so OAuth/API
    /// tokens never appear in the controller-local `ssh` argv or the remote
    /// login-shell argv (both visible in `ps`). When `secret_env` is empty this
    /// is identical to [`execute`].
    pub fn execute_with_secret_env(
        &self,
        command: &str,
        secret_env: &BTreeMap<String, String>,
    ) -> CommandOutput {
        let effective = self.prepend_env(command);
        if secret_env.is_empty() {
            return self.execute_with_stdin(&effective, SshStdin::None);
        }
        let wrapped = wrap_command_with_secret_env_read_loop(&effective);
        let block = build_secret_env_stdin_block(secret_env);
        self.execute_with_stdin(&wrapped, SshStdin::Inline(&block))
    }

    /// Execute stdin-delivered secrets under a hard deadline. The stdin path
    /// preserves secret isolation while the SSH child process group is killed
    /// if the remote command fails to return in time.
    pub fn execute_with_secret_env_and_timeout(
        &self,
        command: &str,
        secret_env: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> CommandOutput {
        let effective = self.prepend_env(command);
        let (command, stdin) = if secret_env.is_empty() {
            (effective, None)
        } else {
            let stdin = build_secret_env_stdin_block(secret_env);
            (
                wrap_command_with_secret_env_read_loop(&effective),
                Some(stdin),
            )
        };
        if self.is_local {
            return match stdin {
                Some(stdin) => {
                    execute_local_command_with_stdin_and_timeout(&command, &stdin, timeout)
                }
                None => execute_local_command_in_dir_with_timeout(&command, None, None, timeout),
            };
        }
        self.execute_ssh_with_timeout(&command, stdin.as_deref(), timeout)
    }

    fn execute_ssh_with_timeout(
        &self,
        command: &str,
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> CommandOutput {
        let remote_command = wrap_owned_remote_command(command);
        self.execute_ssh_with_timeout_and_multiplexing(&remote_command, stdin, timeout, false)
    }

    fn execute_ssh_with_timeout_and_multiplexing(
        &self,
        remote_command: &str,
        stdin: Option<&[u8]>,
        timeout: Duration,
        disable_multiplexing: bool,
    ) -> CommandOutput {
        let args = self.build_ssh_args_with_multiplexing(
            Some(remote_command),
            false,
            disable_multiplexing,
        );
        let mut cmd = Command::new("ssh");
        cmd.args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin.is_some() {
            cmd.stdin(Stdio::piped());
        }
        crate::server::process_cleanup::configure_process_group_cleanup(&mut cmd);
        execute_command_with_stdin_timeout(cmd, stdin, timeout)
    }
}

pub(super) fn run_command_with_stdin_source(
    mut cmd: Command,
    source: StdinSource,
) -> CommandOutput {
    crate::server::process_cleanup::configure_process_group_cleanup(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => return ssh_process_error(error),
    };
    let pid = child.id();
    let writer = child
        .stdin
        .take()
        .map(|pipe| spawn_stdin_pump(pipe, source));
    let stdout = child.stdout.take().map(read_stream);
    let stderr = child.stderr.take().map(read_stream);
    let (status, interrupted_signal) = wait_ssh_child_or_cleanup_signal(&mut child, pid);
    let stdin_failed = writer
        .and_then(|writer| writer.finish_after_child())
        .is_some_and(|result: std::io::Result<()>| result.is_err());
    collect_ssh_child_output(
        &mut child,
        pid,
        status,
        stdin_failed,
        interrupted_signal,
        stdout,
        stderr,
    )
}

pub(super) fn read_stream(mut pipe: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        // Signal EOF before decoding potentially large output. Snapshot metadata
        // can be hundreds of megabytes, and UTF-8 conversion must not consume the
        // process cleanup allowance after the SSH child has already succeeded.
        let _ = sender.send(bytes);
    });
    receiver
}

fn collect_stream_before(receiver: Option<Receiver<Vec<u8>>>, deadline: Instant) -> (String, bool) {
    match receiver {
        Some(receiver) => {
            match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(output) => (String::from_utf8_lossy(&output).into_owned(), false),
                Err(RecvTimeoutError::Timeout) => (String::new(), true),
                Err(RecvTimeoutError::Disconnected) => (String::new(), false),
            }
        }
        None => (String::new(), false),
    }
}

fn collect_streams_before(
    stdout: Option<Receiver<Vec<u8>>>,
    stderr: Option<Receiver<Vec<u8>>>,
    deadline: Instant,
) -> (String, String, bool) {
    let (stdout, stdout_stalled) = collect_stream_before(stdout, deadline);
    let (stderr, stderr_stalled) = collect_stream_before(stderr, deadline);
    (stdout, stderr, stdout_stalled || stderr_stalled)
}

fn ssh_process_error(error: std::io::Error) -> CommandOutput {
    CommandOutput {
        stdout: String::new(),
        stderr: format!("SSH error: {error}"),
        success: false,
        exit_code: -1,
        timed_out: false,
        observation: super::CommandObservation::SpawnFailed,
        child_resource: None,
    }
}

#[derive(Clone)]
pub(crate) struct ProbeLimits {
    per_probe: Duration,
    overall: Duration,
    started: Instant,
    progress_prefix: Option<String>,
    timed_out: Arc<Mutex<Vec<BoundedProbeTimeout>>>,
}

thread_local! {
    static ACTIVE_PROBE_LIMITS: RefCell<Vec<ProbeLimits>> = const { RefCell::new(Vec::new()) };
}

pub struct ProbeLimitsGuard {}

impl Drop for ProbeLimitsGuard {
    fn drop(&mut self) {
        ACTIVE_PROBE_LIMITS.with(|limits| {
            limits.borrow_mut().pop();
        });
    }
}

#[derive(Debug, Clone)]
pub struct BoundedProbeTimeout {
    pub command: String,
    pub reason_code: &'static str,
}

impl ProbeLimits {
    fn execute(&self, client: &SshClient, command: &str) -> CommandOutput {
        let elapsed = self.started.elapsed();
        let remaining = self.overall.saturating_sub(elapsed);
        let (timeout, reason_code) = if remaining.is_zero() {
            (Duration::ZERO, "runner_doctor.overall_timeout")
        } else if remaining < self.per_probe {
            (remaining, "runner_doctor.overall_timeout")
        } else {
            (self.per_probe, "runner_doctor.probe_timeout")
        };
        if let Some(prefix) = &self.progress_prefix {
            eprintln!(
                "[{prefix}] probing: {}",
                crate::redaction::redact_string(command)
            );
        }
        if timeout.is_zero() {
            self.record_timeout(command, reason_code);
            return CommandOutput {
                stdout: String::new(),
                stderr: "Homeboy remote diagnostic overall deadline was exhausted before this probe started.".to_string(),
                success: false,
                exit_code: 124,
                timed_out: true,
                observation: super::CommandObservation::StreamDrainTimedOut,
                child_resource: None,
            };
        }
        let started = Instant::now();
        let mut output = client.execute_with_timeout(command, timeout);
        if is_ssh_mux_message_too_long(&output) {
            let remaining = timeout.saturating_sub(started.elapsed());
            if !remaining.is_zero() {
                output = client.execute_ssh_with_timeout_and_multiplexing(
                    &wrap_owned_remote_command(&client.prepend_env(command)),
                    None,
                    remaining,
                    true,
                );
                if output.success {
                    output.stderr.push_str(
                        "Homeboy diagnostic probe bypassed the SSH control socket after mux overflow.\n",
                    );
                }
            }
        }
        if output.timed_out {
            self.record_timeout(command, reason_code);
        }
        output
    }

    fn timed_out_probes(&self) -> Vec<BoundedProbeTimeout> {
        self.timed_out
            .lock()
            .map(|probes| probes.clone())
            .unwrap_or_default()
    }

    fn record_timeout(&self, command: &str, reason_code: &'static str) {
        if let Ok(mut probes) = self.timed_out.lock() {
            probes.push(BoundedProbeTimeout {
                command: command.to_string(),
                reason_code,
            });
        }
    }
}

pub fn is_ssh_mux_message_too_long(output: &CommandOutput) -> bool {
    !output.success
        && output
            .stderr
            .to_ascii_lowercase()
            .contains("mm_send_fd: sendmsg(0): message too long")
}

pub fn used_clean_ssh_session(output: &CommandOutput) -> bool {
    output
        .stderr
        .contains("Homeboy diagnostic probe bypassed the SSH control socket after mux overflow.")
}

pub(super) fn execute_command_with_stdin_timeout(
    cmd: Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> CommandOutput {
    execute_command_with_writer_factory(
        cmd,
        stdin,
        timeout,
        Duration::from_millis(25),
        |pipe, bytes| {
            let (writer_tx, writer_rx) = std::sync::mpsc::channel();
            let writer = bytes.zip(pipe).map(|(bytes, mut pipe)| {
                let bytes = bytes.to_vec();
                thread::spawn(move || {
                    let result = pipe.write_all(&bytes);
                    let _ = writer_tx.send(result.map_err(|error| error.kind()));
                })
            });
            (writer_rx, writer)
        },
    )
}

pub(super) fn execute_command_with_stdin_source_timeout(
    mut cmd: Command,
    source: StdinSource,
    timeout: Duration,
) -> CommandOutput {
    // A caller supplies bytes specifically for this child. Command defaults to
    // inheriting stdin, which leaves no ChildStdin for the pump to write.
    cmd.stdin(std::process::Stdio::piped());
    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => return ssh_process_error(error),
    };
    let pid = child.id();
    let writer = child
        .stdin
        .take()
        .map(|pipe| spawn_stdin_pump(pipe, source));
    let stdout = child.stdout.take().map(read_stream);
    let stderr = child.stderr.take().map(read_stream);
    let mut timed_out = false;
    let mut transport_observation_failed = false;
    let mut interrupted_signal = None;
    let mut cleanup_deadline = None;
    let status = loop {
        if let Some(signal) = crate::server::process_cleanup::active_cleanup_signal() {
            interrupted_signal = Some(signal);
            let deadline = Instant::now() + PROCESS_CLEANUP_ALLOWANCE;
            cleanup_deadline = Some(deadline);
            break match terminate_process_group_with_deadline(&mut child, pid, deadline) {
                Ok(status) => status,
                Err(()) => {
                    transport_observation_failed = true;
                    None
                }
            };
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(25)),
            Ok(None) => {
                timed_out = true;
                let deadline = Instant::now() + PROCESS_CLEANUP_ALLOWANCE;
                cleanup_deadline = Some(deadline);
                break match terminate_process_group_with_deadline(&mut child, pid, deadline) {
                    Ok(status) => status,
                    Err(()) => {
                        transport_observation_failed = true;
                        None
                    }
                };
            }
            Err(_) => {
                transport_observation_failed = true;
                break None;
            }
        }
    };
    let stdin_failed = writer
        .and_then(|writer| writer.finish_after_child())
        .is_some_and(|result| result.is_err());
    let (stdout, mut stderr, streams_stalled) = collect_streams_before(
        stdout,
        stderr,
        cleanup_deadline.unwrap_or_else(|| Instant::now() + PROCESS_CLEANUP_ALLOWANCE),
    );
    if streams_stalled {
        timed_out = true;
        terminate_unreaped_process_group(pid);
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str("Homeboy SSH stream drain exceeded its cleanup deadline; terminated child process group.");
    }
    bounded_probe_output(
        stdout,
        stderr,
        BoundedProbeOutcome {
            exit_code: status.and_then(|status| status.code()),
            succeeded: status.is_some_and(|status| status.success()),
            timed_out,
            stdin_failed,
            transport_observation_failed,
            interrupted_signal,
        },
        timeout,
    )
}

#[cfg(test)]
mod bounded_probe_tests {
    use super::*;

    fn localhost_client() -> SshClient {
        SshClient::from_server(
            &Server {
                id: "local".to_string(),
                aliases: Vec::new(),
                host: "localhost".to_string(),
                user: "tester".to_string(),
                port: 22,
                identity_file: None,
                kind: None,
                auth: None,
                env: Default::default(),
                runner: None,
            },
            "local",
        )
        .expect("localhost client")
    }

    #[test]
    fn bounded_probes_preserve_healthy_output_and_record_stalled_command() {
        let _limits = localhost_client().scoped_probe_limits(
            Duration::from_millis(50),
            Duration::from_secs(1),
            None,
        );
        let client = localhost_client();

        let healthy = client.execute("printf healthy");
        let stalled = client.execute("sleep 1");

        assert!(healthy.success);
        assert_eq!(healthy.stdout, "healthy");
        assert!(stalled.timed_out);
        let timed_out = client.timed_out_probes();
        assert_eq!(timed_out.len(), 1);
        assert_eq!(timed_out[0].command, "sleep 1");
        assert_eq!(timed_out[0].reason_code, "runner_doctor.probe_timeout");
    }

    #[test]
    #[cfg(unix)]
    fn timed_out_local_probe_terminates_descendants() {
        use std::os::unix::fs::OpenOptionsExt;

        let fixture = tempfile::tempdir().expect("probe fixture");
        let marker = fixture.path().join("leaked");
        let release = fixture.path().join("release");
        assert!(Command::new("mkfifo")
            .arg(&release)
            .status()
            .expect("create FIFO")
            .success());
        let client = localhost_client();
        let _limits =
            client.scoped_probe_limits(Duration::from_millis(50), Duration::from_secs(1), None);

        let output = client.execute(&format!(
            "(exec 3<>{}; printf child-ready; read release <&3; touch {}) & wait",
            crate::engine::shell::quote_path(&release.to_string_lossy()),
            crate::engine::shell::quote_path(&marker.to_string_lossy())
        ));

        assert!(output.timed_out);
        assert_eq!(
            output.stdout, "child-ready",
            "descendant must execute before cancellation"
        );
        // No wall-clock race: a surviving child still holds the FIFO reader.
        let reader = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&release)
            .expect_err("timed-out probe descendant still holds its FIFO");
        assert_eq!(reader.raw_os_error(), Some(libc::ENXIO));
        assert!(!marker.exists(), "timed-out probe child leaked");
    }

    #[test]
    fn unreachable_ssh_probe_returns_a_result_within_its_budget() {
        let mut client = localhost_client();
        client.is_local = false;
        client.port = 1;
        let _limits = client.scoped_probe_limits(
            Duration::from_millis(100),
            Duration::from_millis(200),
            None,
        );

        let output = client.execute("printf unreachable");

        assert!(!output.success);
    }

    #[test]
    fn mux_message_too_long_is_classified_for_clean_session_retry() {
        let output = CommandOutput {
            stdout: String::new(),
            stderr: "mux_client_request_session: read from master failed: Broken pipe\nmm_send_fd: sendmsg(0): Message too long".to_string(),
            success: false,
            exit_code: 255,
            timed_out: false,
            observation: Default::default(),
            child_resource: None,
        };

        assert!(is_ssh_mux_message_too_long(&output));
    }

    #[test]
    fn clean_session_fallback_does_not_reuse_the_control_socket() {
        let mut client = localhost_client();
        client.is_local = false;
        client.auth = Some(ManagedSshSession {
            control_path: "/tmp/homeboy-control".to_string(),
            persist: "1h".to_string(),
            runner: false,
        });

        let args = client.build_ssh_args_with_multiplexing(Some("printf ok"), false, true);

        assert!(args.contains(&"ControlMaster=no".to_string()));
        assert!(args.contains(&"ControlPath=none".to_string()));
        assert!(!args.iter().any(|arg| arg.contains("/tmp/homeboy-control")));
    }

    /// A configured identity must be the only identity offered.
    ///
    /// Without `IdentitiesOnly=yes`, ssh presents every key the agent holds
    /// before reaching `-i`. An agent carrying as many keys as the server's
    /// `MaxAuthTries` (6 by default) exhausts the budget first, so a reachable
    /// host with a correct configured key still fails to authenticate, and the
    /// failure surfaces far away as an unrelated command timeout (#14881).
    /// Without a configured identity, agent-based auth stays untouched.
    #[test]
    fn a_configured_identity_file_is_the_only_identity_offered() {
        let mut client = localhost_client();
        client.is_local = false;
        client.identity_file = Some("/home/operator/.ssh/id_ed25519".to_string());

        let args = client.build_ssh_args_with_multiplexing(Some("printf ok"), false, true);

        let identity_position = args
            .iter()
            .position(|arg| arg == "/home/operator/.ssh/id_ed25519")
            .expect("configured identity file is passed to ssh");
        assert_eq!(args[identity_position - 1], "-i");
        assert!(
            args.contains(&"IdentitiesOnly=yes".to_string()),
            "a configured identity must not be racing the agent's other keys: {args:?}"
        );

        client.identity_file = None;
        let args = client.build_ssh_args_with_multiplexing(Some("printf ok"), false, true);
        assert!(!args.contains(&"-i".to_string()));
        assert!(!args.contains(&"IdentitiesOnly=yes".to_string()));
    }
}

pub(super) fn execute_command_with_writer_factory<Factory>(
    mut cmd: Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
    poll_interval: Duration,
    writer_factory: Factory,
) -> CommandOutput
where
    Factory: FnOnce(
        Option<std::process::ChildStdin>,
        Option<&[u8]>,
    ) -> (
        std::sync::mpsc::Receiver<std::result::Result<(), std::io::ErrorKind>>,
        Option<thread::JoinHandle<()>>,
    ),
{
    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return CommandOutput {
                stdout: String::new(),
                stderr: format!("SSH error: {err}"),
                success: false,
                exit_code: -1,
                timed_out: false,
                observation: super::CommandObservation::SpawnFailed,
                child_resource: None,
            }
        }
    };
    let pid = child.id();
    let (writer_rx, writer) = writer_factory(child.stdin.take(), stdin);
    let stdout = child.stdout.take().map(read_stream);
    let stderr = child.stderr.take().map(read_stream);
    let mut timed_out = false;
    let mut stdin_failed = false;
    let mut transport_observation_failed = false;
    let mut interrupted_signal = None;
    let mut status = None;
    let mut cleanup_deadline = None;
    loop {
        // `configure_process_group_cleanup` replaced the default SIGINT/SIGTERM
        // disposition with a recording handler, so a cancelled caller does not
        // terminate this process implicitly. Poll the recorded signal the same
        // way the local executor does (#10418): without this the child keeps
        // running to the full probe deadline and the `homeboy` process survives
        // the operator's cancellation.
        if let Some(signal) = crate::server::process_cleanup::active_cleanup_signal() {
            interrupted_signal = Some(signal);
            let deadline = Instant::now() + PROCESS_CLEANUP_ALLOWANCE;
            cleanup_deadline = Some(deadline);
            match terminate_process_group_with_deadline(&mut child, pid, deadline) {
                Ok(observed) => status = observed,
                Err(()) => transport_observation_failed = true,
            }
            break;
        }
        if matches!(writer_rx.try_recv(), Ok(Err(_))) {
            stdin_failed = true;
            let deadline = Instant::now() + PROCESS_CLEANUP_ALLOWANCE;
            cleanup_deadline = Some(deadline);
            match terminate_process_group_with_deadline(&mut child, pid, deadline) {
                Ok(observed) => status = observed,
                Err(()) => transport_observation_failed = true,
            }
            break;
        }
        match child.try_wait() {
            Ok(Some(observed)) => {
                status = Some(observed);
                break;
            }
            Ok(None) if started.elapsed() < timeout => thread::sleep(poll_interval),
            Ok(None) => {
                timed_out = true;
                let deadline = Instant::now() + PROCESS_CLEANUP_ALLOWANCE;
                cleanup_deadline = Some(deadline);
                match terminate_process_group_with_deadline(&mut child, pid, deadline) {
                    Ok(observed) => status = observed,
                    Err(()) => transport_observation_failed = true,
                }
                break;
            }
            Err(_) => {
                transport_observation_failed = true;
                break;
            }
        }
    }
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let (stdout, mut stderr, streams_stalled) = collect_streams_before(
        stdout,
        stderr,
        cleanup_deadline.unwrap_or_else(|| Instant::now() + PROCESS_CLEANUP_ALLOWANCE),
    );
    if streams_stalled {
        timed_out = true;
        terminate_unreaped_process_group(pid);
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str("Homeboy SSH stream drain exceeded its cleanup deadline; terminated child process group.");
    }
    bounded_probe_output(
        stdout,
        stderr,
        BoundedProbeOutcome {
            exit_code: status.and_then(|status| status.code()),
            succeeded: status.is_some_and(|status| status.success()),
            timed_out,
            stdin_failed,
            transport_observation_failed,
            interrupted_signal,
        },
        timeout,
    )
}

/// How a bounded remote probe finished. Kept separate from the wait loop so the
/// operator-visible shape of a timed-out or cancelled probe is unit-testable
/// without spawning a real child (#10418).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct BoundedProbeOutcome {
    pub(super) exit_code: Option<i32>,
    pub(super) succeeded: bool,
    pub(super) timed_out: bool,
    pub(super) stdin_failed: bool,
    pub(super) transport_observation_failed: bool,
    pub(super) interrupted_signal: Option<i32>,
}

/// Assemble the labelled `CommandOutput` for a bounded probe.
///
/// Every non-success mode is named in `stderr` so a caller can distinguish "the
/// remote is wedged" (timeout) from "the operator cancelled" (interruption)
/// from "the command genuinely failed".
pub(super) fn bounded_probe_output(
    stdout: String,
    stderr: String,
    outcome: BoundedProbeOutcome,
    timeout: Duration,
) -> CommandOutput {
    let mut stderr = stderr;
    if outcome.timed_out {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str(&format!(
            "Homeboy remote probe timed out after {}ms; terminated child process group.",
            timeout.as_millis()
        ));
    }
    if outcome.stdin_failed {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str("Homeboy SSH stdin delivery failed before command completion.");
    }
    let stderr = crate::server::process_cleanup::stderr_with_interruption(
        stderr,
        outcome.interrupted_signal,
    );
    CommandOutput {
        stdout,
        stderr,
        success: !outcome.timed_out
            && !outcome.stdin_failed
            && !outcome.transport_observation_failed
            && outcome.interrupted_signal.is_none()
            && outcome.succeeded,
        exit_code: if outcome.timed_out {
            124
        } else {
            crate::server::process_cleanup::interrupted_exit_code(
                outcome.interrupted_signal,
                outcome.exit_code.unwrap_or(-1),
            )
        },
        timed_out: outcome.timed_out,
        observation: if outcome.transport_observation_failed {
            super::CommandObservation::TransportObservationFailed
        } else if outcome.stdin_failed {
            super::CommandObservation::StdinDeliveryFailed
        } else if outcome.interrupted_signal.is_some() {
            super::CommandObservation::Cancelled
        } else if outcome.timed_out {
            super::CommandObservation::StreamDrainTimedOut
        } else {
            super::CommandObservation::Complete
        },
        child_resource: None,
    }
}

#[cfg(test)]
mod bounded_probe_output_tests {
    use super::*;

    #[test]
    fn a_cancelled_probe_reports_the_signal_and_never_succeeds() {
        let output = bounded_probe_output(
            String::new(),
            "partial".to_string(),
            BoundedProbeOutcome {
                exit_code: Some(0),
                succeeded: true,
                interrupted_signal: Some(15),
                ..BoundedProbeOutcome::default()
            },
            Duration::from_secs(15),
        );

        assert!(!output.success);
        assert!(!output.timed_out);
        assert_eq!(output.exit_code, 143);
        assert!(output.stderr.contains("interrupted by signal 15"));
        assert!(output.stderr.contains("terminated child process group"));
    }

    #[test]
    fn a_timed_out_probe_names_its_deadline() {
        let output = bounded_probe_output(
            String::new(),
            String::new(),
            BoundedProbeOutcome {
                timed_out: true,
                ..BoundedProbeOutcome::default()
            },
            Duration::from_secs(15),
        );

        assert!(!output.success);
        assert!(output.timed_out);
        assert_eq!(output.exit_code, 124);
        assert!(output.stderr.contains("timed out after 15000ms"));
    }

    #[test]
    fn a_lost_transport_wait_is_indeterminate_and_overrides_timeout_and_cancellation() {
        let output = bounded_probe_output(
            "partial".to_string(),
            "remote stderr".to_string(),
            BoundedProbeOutcome {
                transport_observation_failed: true,
                ..BoundedProbeOutcome::default()
            },
            Duration::from_secs(15),
        );
        assert!(!output.success);
        assert_eq!(output.exit_code, -1);
        assert_eq!(output.stderr, "remote stderr");
        assert_eq!(
            output.observation,
            super::super::CommandObservation::TransportObservationFailed
        );

        for outcome in [
            BoundedProbeOutcome {
                timed_out: true,
                transport_observation_failed: true,
                ..BoundedProbeOutcome::default()
            },
            BoundedProbeOutcome {
                interrupted_signal: Some(15),
                transport_observation_failed: true,
                ..BoundedProbeOutcome::default()
            },
        ] {
            assert_eq!(
                bounded_probe_output(
                    String::new(),
                    String::new(),
                    outcome,
                    Duration::from_secs(1)
                )
                .observation,
                super::super::CommandObservation::TransportObservationFailed
            );
        }
    }
}

/// One shared allowance covers process termination and both output streams after
/// a timed SSH command's deadline. It is deliberately smaller than the polling
/// interval callers commonly use for their own process deadlines.
const PROCESS_CLEANUP_ALLOWANCE: Duration = Duration::from_millis(250);
const PROCESS_TERMINATION_GRACE: Duration = Duration::from_millis(100);

/// Run an SSH command in a remote session that Homeboy explicitly owns.
/// The remote shell, rather than the controller's local `ssh` process group,
/// owns cleanup of descendants that inherit the SSH output pipes.
///
/// The wrapper must also preserve the SSH channel's stdin. A non-job-control
/// shell redirects the standard input of an asynchronous command to /dev/null
/// before applying any explicit redirections, so a backgrounded `setsid` child
/// would otherwise read EOF even though the controller is pumping bytes into
/// the local `ssh` process. We copy the remote shell's fd 0 to fd 3 before
/// backgrounding and then explicitly redirect the child's fd 0 from fd 3,
/// restoring the original stdin stream.
///
/// A non-pty SSH session never delivers SIGHUP when the client goes away:
/// sshd exits, the wrapper is reparented, and the `HUP INT TERM` trap never
/// fires, so a SIGKILLed controller or a dropped network left the command
/// running indefinitely (#20343). A watcher therefore polls the wrapper's
/// original parent (the SSH session) and signals the wrapper into the same
/// cleanup once that parent is gone. The watcher reads /dev/null and writes
/// nowhere, so it neither consumes the command's stdin nor holds the SSH
/// output pipes open. It is skipped when the parent cannot be probed (for
/// example a parent owned by another user) and is reaped before a normal
/// exit so the command's exit status is unchanged.
///
/// The watcher is stopped with SIGKILL, never a catchable signal. A forked
/// subshell briefly inherits the wrapper's `TERM` trap until it resets its
/// traps, and a SIGTERM landing in that window is recorded as a pending trap
/// and then discarded (dash). The watcher then polled forever while the wrapper
/// blocked in `wait`, so a fast-exiting command hung until the controller's
/// deadline (#20352). SIGKILL cannot be caught or lost, and an in-flight
/// `sleep` it orphans holds only /dev/null and exits on its own.
pub(super) fn wrap_owned_remote_command(command: &str) -> String {
    // Bind the payload once. Embedding it separately in the setsid and Perl
    // branches doubled every remote command inside a single `exec` argv, and
    // large payloads (capability probes composed from runner env plus required
    // tool, command, and capability entries) reached the exec limit and failed
    // with `Argument list too long` before any branch ran. See #14304, and
    // #8855, #8951, #9009, #10492 for the same limit at other sites.
    format!(
        "exec 3<&0 || {{ printf '%s\\n' 'Homeboy SSH execution could not preserve remote stdin.' >&2; exit 1; }}; __homeboy_remote_command={}; if command -v setsid >/dev/null 2>&1; then setsid sh -c \"$__homeboy_remote_command\" <&3 & elif command -v perl >/dev/null 2>&1; then perl -MPOSIX -e {} sh -c \"$__homeboy_remote_command\" <&3 & else printf '%s\\n' 'Homeboy SSH execution requires remote session authority (setsid or Perl POSIX).' >&2; exec 3<&-; exit 127; fi; __homeboy_remote_pid=$!; exec 3<&-; __homeboy_remote_cleanup() {{ kill -TERM -\"$__homeboy_remote_pid\" 2>/dev/null || true; __homeboy_remote_attempt=0; while kill -0 -\"$__homeboy_remote_pid\" 2>/dev/null && [ \"$__homeboy_remote_attempt\" -lt 10 ]; do sleep 0.01; __homeboy_remote_attempt=$((__homeboy_remote_attempt + 1)); done; kill -KILL -\"$__homeboy_remote_pid\" 2>/dev/null || true; }}; __homeboy_watcher_pid=; __homeboy_watcher_stop() {{ if [ -n \"$__homeboy_watcher_pid\" ]; then kill -KILL \"$__homeboy_watcher_pid\" 2>/dev/null; wait \"$__homeboy_watcher_pid\" 2>/dev/null; __homeboy_watcher_pid=; fi; }}; trap '__homeboy_watcher_stop; __homeboy_remote_cleanup; exit 143' HUP INT TERM; __homeboy_session_ppid=$PPID; if kill -0 \"$__homeboy_session_ppid\" 2>/dev/null; then ( while kill -0 \"$__homeboy_session_ppid\" 2>/dev/null; do sleep 1; done; kill -TERM $$ 2>/dev/null ) </dev/null >/dev/null 2>&1 & __homeboy_watcher_pid=$!; fi; wait \"$__homeboy_remote_pid\"; __homeboy_remote_status=$?; __homeboy_watcher_stop; __homeboy_remote_cleanup; exit \"$__homeboy_remote_status\"",
        posix_quote_arg(command),
        posix_quote_arg("POSIX::setsid() >= 0 or die \"setsid: $!\\n\"; exec @ARGV or die \"exec: $!\\n\";"),
    )
}

fn terminate_process_group_with_deadline(
    child: &mut std::process::Child,
    pid: u32,
    deadline: Instant,
) -> std::result::Result<Option<std::process::ExitStatus>, ()> {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(pid as i32), libc::SIGTERM);
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
    let graceful_deadline = std::cmp::min(deadline, Instant::now() + PROCESS_TERMINATION_GRACE);
    let mut observation_failed = false;
    match poll_child_until(child, graceful_deadline) {
        Ok(Some(status)) => return Ok(Some(status)),
        Ok(None) => {}
        Err(()) => observation_failed = true,
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
    match poll_child_until(child, deadline) {
        Ok(_) if observation_failed => Err(()),
        result => result,
    }
}

fn terminate_unreaped_process_group(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

fn poll_child_until(
    child: &mut std::process::Child,
    deadline: Instant,
) -> std::result::Result<Option<std::process::ExitStatus>, ()> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => return Ok(None),
            Err(_) => return Err(()),
        }
    }
}

impl SshClient {
    /// Build an env preamble that normalizes runner command lookup and sets
    /// configured variables via `export`. PATH values allow shell expansion
    /// so configs can append/prepend `$PATH`.
    fn prepend_env(&self, command: &str) -> String {
        let mut exports = vec![remote_shell_path_preamble().to_string()];
        exports.extend(
            self.env
                .iter()
                .map(|(k, v)| format!("export {}={}", k, quote_runner_env_value(k, v))),
        );
        format!("{} && {}", exports.join(" && "), command)
    }

    pub fn upload_file(&self, local_path: &str, remote_path: &str) -> CommandOutput {
        let remote_command = format!("cat > {}", shell::quote_path(remote_path));
        self.execute_with_stdin(&remote_command, SshStdin::File(local_path))
    }

    /// Upload once so the caller can clean up and choose a fresh path before retrying.
    pub fn upload_file_private_once(&self, local_path: &str, remote_path: &str) -> CommandOutput {
        let remote_command = format!("umask 077; cat > {}", shell::quote_path(remote_path));
        self.execute_once(&remote_command, SshStdin::File(local_path))
    }

    pub fn download_file(&self, remote_path: &str, local_path: &str) -> CommandOutput {
        if self.is_local {
            return match std::fs::copy(remote_path, local_path) {
                Ok(_) => CommandOutput {
                    stdout: String::new(),
                    stderr: String::new(),
                    success: true,
                    exit_code: 0,
                    timed_out: false,
                    observation: super::CommandObservation::Complete,
                    child_resource: None,
                },
                Err(err) => CommandOutput {
                    stdout: String::new(),
                    stderr: format!(
                        "failed to copy local file '{}' to '{}': {}",
                        remote_path, local_path, err
                    ),
                    success: false,
                    exit_code: -1,
                    timed_out: false,
                    observation: super::CommandObservation::SpawnFailed,
                    child_resource: None,
                },
            };
        }

        let local_file = match std::fs::File::create(local_path) {
            Ok(file) => file,
            Err(err) => {
                return CommandOutput {
                    stdout: String::new(),
                    stderr: format!("failed to create download target '{}': {}", local_path, err),
                    success: false,
                    exit_code: -1,
                    timed_out: false,
                    observation: super::CommandObservation::SpawnFailed,
                    child_resource: None,
                };
            }
        };
        let remote_command = self.prepend_env(&format!("cat {}", shell::quote_path(remote_path)));
        let args = self.build_ssh_args(Some(&remote_command), false);
        let output = Command::new("ssh")
            .args(&args)
            .stdout(Stdio::from(local_file))
            .stderr(Stdio::piped())
            .output();
        match output {
            Ok(out) => CommandOutput {
                stdout: String::new(),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
                success: out.status.success(),
                exit_code: out.status.code().unwrap_or(-1),
                timed_out: false,
                observation: super::CommandObservation::Complete,
                child_resource: None,
            },
            Err(err) => CommandOutput {
                stdout: String::new(),
                stderr: format!("SSH download error: {}", err),
                success: false,
                exit_code: -1,
                timed_out: false,
                observation: super::CommandObservation::SpawnFailed,
                child_resource: None,
            },
        }
    }

    fn execute_with_stdin(&self, command: &str, stdin: SshStdin<'_>) -> CommandOutput {
        self.execute_with_retry(command, stdin, 3)
    }

    fn execute_with_retry(
        &self,
        command: &str,
        stdin: SshStdin<'_>,
        max_attempts: u32,
    ) -> CommandOutput {
        let backoff_secs = [0, 2, 5]; // delays before retry 1, 2, 3

        for attempt in 0..max_attempts {
            let result = self.execute_once(command, stdin);

            // Only retry on transient connection errors, not command failures
            if result.success || attempt + 1 >= max_attempts || !is_transient_ssh_error(&result) {
                return result;
            }

            let delay = backoff_secs.get(attempt as usize + 1).copied().unwrap_or(5);
            log_status!(
                "ssh",
                "Connection failed (attempt {}/{}), retrying in {}s...",
                attempt + 1,
                max_attempts,
                delay
            );
            std::thread::sleep(std::time::Duration::from_secs(delay));
        }

        // Unreachable, but satisfy the compiler
        CommandOutput {
            stdout: String::new(),
            stderr: "SSH retry exhausted".to_string(),
            success: false,
            exit_code: -1,
            timed_out: false,
            observation: super::CommandObservation::SpawnFailed,
            child_resource: None,
        }
    }

    fn execute_once(&self, command: &str, stdin: SshStdin<'_>) -> CommandOutput {
        // Local execution: run command directly instead of over SSH
        if self.is_local {
            return match stdin {
                SshStdin::File(stdin_file_path) => {
                    // Redirect the whole command, not only its first pipeline:
                    // `umask 077; cat > path` must read the file in `cat`.
                    let local_cmd =
                        format!("( {} ) < {}", command, shell::quote_path(stdin_file_path));
                    execute_local_command(&local_cmd)
                }
                SshStdin::Inline(bytes) => execute_local_command_with_stdin(command, bytes),
                SshStdin::None => execute_local_command(command),
            };
        }

        // The remote process group is distinct from the local `ssh` process
        // group. Give it an owned session so a successful shell can reap a
        // descendant that retains the SSH output pipes before EOF is awaited.
        let remote_command = wrap_owned_remote_command(command);
        let args = self.build_ssh_args(Some(&remote_command), false);

        let mut cmd = Command::new("ssh");
        cmd.args(&args);

        match stdin {
            SshStdin::File(stdin_file_path) => match std::fs::File::open(stdin_file_path) {
                Ok(file) => {
                    cmd.stdin(file);
                    run_ssh_with_child(cmd)
                }
                Err(err) => CommandOutput {
                    stdout: String::new(),
                    stderr: format!("Failed to open stdin file: {}", err),
                    success: false,
                    exit_code: -1,
                    timed_out: false,
                    observation: super::CommandObservation::SpawnFailed,
                    child_resource: None,
                },
            },
            SshStdin::Inline(bytes) => self.run_ssh_with_inline_stdin(cmd, bytes),
            SshStdin::None => run_ssh_with_child(cmd),
        }
    }

    /// Spawn `ssh`, stream `stdin` bytes to the channel, and collect output.
    ///
    /// Used for the secret-env block: the bytes carry `NAME=VALUE` secret pairs
    /// the remote read loop imports, so they stay off the `ssh` argv. The block
    /// is small (a handful of tokens) and fits the OS pipe buffer, so writing it
    /// before collecting the child cannot deadlock against captured stdout/stderr.
    fn run_ssh_with_inline_stdin(&self, mut cmd: Command, stdin: &[u8]) -> CommandOutput {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::server::process_cleanup::configure_process_group_cleanup(&mut cmd);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                return CommandOutput {
                    stdout: String::new(),
                    stderr: format!("SSH error: {}", err),
                    success: false,
                    exit_code: -1,
                    timed_out: false,
                    observation: super::CommandObservation::SpawnFailed,
                    child_resource: None,
                };
            }
        };
        let pid = child.id();
        let stdout = child.stdout.take().map(read_stream);
        let stderr = child.stderr.take().map(read_stream);
        if let Some(mut pipe) = child.stdin.take() {
            if write_inline_stdin(&mut pipe, stdin).is_err() {
                drop(pipe);
                let deadline = Instant::now() + PROCESS_CLEANUP_ALLOWANCE;
                let status = terminate_process_group_with_deadline(&mut child, pid, deadline)
                    .ok()
                    .flatten()
                    .map(Ok);
                return collect_ssh_child_output(
                    &mut child, pid, status, true, None, stdout, stderr,
                );
            }
            // Drop closes stdin (EOF) so the remote read loop terminates.
        }
        let (status, interrupted_signal) = wait_ssh_child_or_cleanup_signal(&mut child, pid);
        collect_ssh_child_output(
            &mut child,
            pid,
            status,
            false,
            interrupted_signal,
            stdout,
            stderr,
        )
    }

    pub fn execute_interactive(&self, command: Option<&str>) -> i32 {
        let effective = command.map(|c| self.prepend_env(c));
        let effective_ref = effective.as_deref();

        // Local execution: run command directly instead of opening SSH session
        if self.is_local {
            return match effective_ref {
                Some(cmd) => execute_local_command_interactive(cmd, None, None),
                None => {
                    // Interactive shell on localhost — just open a shell
                    execute_local_command_interactive("bash", None, None)
                }
            };
        }

        let args = self.build_ssh_args(effective_ref, true);

        let status = Command::new("ssh")
            .args(&args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status();

        match status {
            Ok(s) => s.code().unwrap_or(-1),
            Err(_) => -1,
        }
    }
}
