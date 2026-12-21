use homeboy_core::error::posix_quote_arg;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use sha2::Digest;

use homeboy_core::error::{Error, ErrorCode, Result};
use homeboy_core::server::{self, Server, SshClient, TRANSIENT_SSH_STDERR_PATTERNS};

use super::super::Runner;

/// Interpreter used for every workspace shell program, chosen so a pipeline's
/// exit status reflects *every* stage rather than only the last one.
///
/// Snapshot materialization hands the shell a program shaped like
/// `(cd src && prepare && tar -cf - .) | ssh runner 'tar -xf -'`, with two
/// further pipelines nested inside `prepare`. A POSIX shell reports only the
/// last element's status, so a failing local `tar` — disk full, an unreadable
/// file, a failed `mktemp`, a bad exclude — produced a truncated stream that
/// the remote `tar -xf -` consumed happily and exited 0. The materialization
/// was reported successful and the loss surfaced minutes later on the runner as
/// an unrelated build or test failure, which is the most expensive shape a
/// failure can take: the evidence points at the wrong subsystem (#11100).
///
/// `pipefail` cannot live in the program text. It is not POSIX, `dash` rejects
/// it at runtime, and the materialization command is held to a
/// `dash`-parseable contract precisely because a shell-syntax regression once
/// reached `sh -c` unobserved (#10399). Selecting the interpreter keeps the
/// emitted program byte-identical and portable.
const PIPEFAIL_SHELL: &str = "bash";

/// Fallback for hosts without `bash`. Pipelines then report last-stage status
/// only, which is the pre-#11100 behavior — degraded, not broken.
const POSIX_SHELL: &str = "sh";

/// Run one shell program under a pipefail-capable interpreter.
///
/// Falls back to `sh` only when `bash` is genuinely absent, so a missing
/// interpreter degrades to the historical behavior instead of failing the
/// operation outright.
fn shell_output(command: &str) -> std::io::Result<std::process::Output> {
    match Command::new(PIPEFAIL_SHELL)
        .args(["-o", "pipefail", "-c", command])
        .output()
    {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Command::new(POSIX_SHELL).args(["-c", command]).output()
        }
        other => other,
    }
}

pub(super) fn validate_absolute_path(field: &str, path: &str) -> Result<()> {
    if path.starts_with('/') {
        return Ok(());
    }
    Err(Error::validation_invalid_argument(
        field,
        format!("{field} must be an absolute path"),
        Some(path.to_string()),
        None,
    ))
}

pub(super) fn deterministic_remote_path(
    workspace_root: &str,
    local_path: &Path,
    snapshot: &str,
    run_isolation_token: Option<&str>,
) -> String {
    let mut hasher = homeboy_engine_primitives::content_hash::Sha256::default();
    hasher.update(local_path.display().to_string().as_bytes());
    hasher.update(snapshot.as_bytes());
    // Fold a per-run isolation token (when present) into the digest so two
    // distinct runs at the same source HEAD never resolve to the same remote
    // workspace directory. This prevents cross-run contamination where a later
    // run observes an earlier run's leftover untracked artifacts (#4393).
    if let Some(token) = run_isolation_token.filter(|token| !token.trim().is_empty()) {
        hasher.update(b"\0run-isolation\0");
        hasher.update(token.as_bytes());
    }
    let digest = hex_prefix(&hasher.finalize(), 12);
    format!(
        "{}/_lab_workspaces/{}-{}",
        workspace_root.trim_end_matches('/'),
        snapshot_directory_prefix(local_path),
        digest
    )
}

pub(super) fn snapshot_directory_prefix(local_path: &Path) -> String {
    sanitize_path_segment(
        local_path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("workspace"),
    )
}

/// Render a failed Git evidence read with the directory it ran in, its exit
/// status, and its stderr. `git config --get` exits 1 with *empty* stderr when
/// a key is unset, so the previous `git … failed: ` message carried no usable
/// evidence at all — not even the directory the command executed in (#16166).
pub(crate) fn git_failure_evidence(
    local_path: &Path,
    args: &[&str],
    output: &std::process::Output,
) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    format!(
        "git {} failed in `{}` (exit status {}): {}",
        args.join(" "),
        local_path.display(),
        output
            .status
            .code()
            .map_or_else(|| "signal".to_string(), |code| code.to_string()),
        if stderr.is_empty() {
            "<no stderr>"
        } else {
            stderr
        }
    )
}

/// Confirm a materialized workspace has a Git representation Git itself can
/// use: a `.git` directory, or a gitdir pointer file whose target exists, with
/// a resolvable HEAD. Linked worktrees use the pointer-file form; a copied
/// gitfile whose gitdir was not materialized is not valid.
pub(crate) fn verify_valid_git_representation(workspace: &Path) -> Result<()> {
    let git_path = workspace.join(".git");
    let metadata = std::fs::symlink_metadata(&git_path).map_err(|error| {
        Error::internal_io(
            format!("workspace is missing a valid .git representation: {error}"),
            Some(git_path.display().to_string()),
        )
    })?;
    if metadata.file_type().is_symlink() {
        return Err(Error::validation_invalid_argument(
            "workspace",
            "workspace .git must be a regular pointer file or directory",
            Some(git_path.display().to_string()),
            None,
        ));
    }
    if metadata.file_type().is_file() {
        let content = std::fs::read_to_string(&git_path).map_err(|error| {
            Error::internal_io(error.to_string(), Some(git_path.display().to_string()))
        })?;
        let target = content
            .strip_prefix("gitdir:")
            .map(str::trim)
            .filter(|target| !target.is_empty())
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "workspace",
                    "workspace .git pointer must reference an existing Git directory",
                    Some(git_path.display().to_string()),
                    None,
                )
            })?;
        let resolved = if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else {
            workspace.join(target)
        };
        let canonical = std::fs::canonicalize(&resolved).map_err(|error| {
            Error::validation_invalid_argument(
                "workspace",
                format!("workspace .git pointer must reference an existing Git directory: {error}"),
                Some(git_path.display().to_string()),
                None,
            )
        })?;
        if !canonical.is_dir() {
            return Err(Error::validation_invalid_argument(
                "workspace",
                "workspace .git pointer must reference an existing Git directory",
                Some(git_path.display().to_string()),
                None,
            ));
        }
    } else if !metadata.file_type().is_dir() {
        return Err(Error::validation_invalid_argument(
            "workspace",
            "workspace .git must be a regular pointer file or directory",
            Some(git_path.display().to_string()),
            None,
        ));
    }
    if homeboy_core::git::run_git_trimmed(workspace, &["rev-parse", "--is-inside-work-tree"])?
        != "true"
    {
        return Err(Error::validation_invalid_argument(
            "workspace",
            "workspace .git representation is not a Git work tree",
            Some(workspace.display().to_string()),
            None,
        ));
    }
    homeboy_core::git::run_git_trimmed(workspace, &["rev-parse", "--verify", "-q", "HEAD"])
        .map(|_| ())
}

pub(super) fn owner_capture_shell(reference: &str) -> String {
    format!(
        "owner_path={reference}; while [ ! -e \"$owner_path\" ] && [ \"$owner_path\" != \"/\" ]; do owner_path=$(dirname \"$owner_path\"); done; owner=\"\"; if [ -e \"$owner_path\" ]; then owner=$(stat -c '%u:%g' \"$owner_path\" 2>/dev/null || stat -f '%u:%g' \"$owner_path\" 2>/dev/null || true); fi",
    )
}

pub(super) fn owner_restore_shell(parent: &str, dest: &str) -> String {
    format!(
        "if [ \"$(id -u)\" = \"0\" ] && [ -n \"$owner\" ] && [ \"$owner\" != \"0:0\" ]; then chown \"$owner\" {parent} && {}; fi",
        owner_restore_path_shell(dest),
    )
}

pub(super) fn owner_restore_path_shell(path: &str) -> String {
    format!(
        "if [ \"$(id -u)\" = \"0\" ] && [ -n \"$owner\" ] && [ \"$owner\" != \"0:0\" ]; then chown -R \"$owner\" {path}; fi",
    )
}

pub(crate) fn ssh_client_for_runner(runner: &Runner) -> Result<(Server, SshClient)> {
    let server_id = runner.server_id.as_deref().ok_or_else(|| {
        Error::validation_invalid_argument(
            "server_id",
            "SSH runner requires server_id",
            Some(runner.id.clone()),
            None,
        )
    })?;
    let server = server::load(server_id)?;
    let mut client = SshClient::from_server(&server, server_id)?;
    client.env.extend(runner.env.clone());
    Ok((server, client))
}

/// Best-effort capture of a shell command's trimmed stdout. Returns `None` on
/// spawn failure or non-zero exit. Used for advisory provenance reads (e.g.
/// reading a synthetic snapshot checkout's HEAD over SSH) where a failure must
/// not abort the surrounding operation.
pub(crate) fn run_shell_capture(command: &str) -> Option<String> {
    let output = shell_output(command).ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

pub(crate) fn run_shell_command(command: &str, action: &str) -> Result<()> {
    let output = shell_output(command)
        .map_err(|err| Error::internal_io(err.to_string(), Some(action.to_string())))?;
    shell_output_failure(output, action)
}

pub(super) fn shell_output_failure(output: std::process::Output, action: &str) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    let stdout = bounded_command_output(&output.stdout);
    let stderr = bounded_command_output(&output.stderr);
    let storage = Error::internal_io(format!("{stdout}\n{stderr}"), Some(action.to_string()));
    if storage.is_storage_exhausted() {
        return Err(storage.with_retryable(true));
    }
    // The command is typically a local `tar ... | ssh <runner> <extract>`
    // pipe, so an SSH transport that drops mid-materialization surfaces here
    // as a signal death (`sh` returns no exit code, reported as -1) or an
    // SSH connection error (exit 255 / transient connection stderr) rather
    // than a genuine remote command failure. Classify that as a retryable
    // transport failure with structured evidence so the caller can resume
    // from a deterministic phase instead of terminalizing an opaque
    // `invalid_input` with no diagnosable cause (#8803).
    if let Some(error) = classify_transport_failure(action, &output.status, &stdout, &stderr) {
        return Err(error);
    }
    let evidence = match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => "the command exited without stdout or stderr".to_string(),
        (false, true) => format!("stdout: {stdout}"),
        (true, false) => format!("stderr: {stderr}"),
        (false, false) => format!("stdout: {stdout}; stderr: {stderr}"),
    };
    let (exit_code, signal) = exit_status_evidence(&output.status);
    let mut error = Error::internal_unexpected(format!(
        "{action} failed during command execution ({}): {evidence}",
        describe_exit_status(exit_code, signal),
    ));
    error.details = serde_json::json!({
        "action": action,
        "exit_code": exit_code,
        "signal": signal,
        "stdout": stdout,
        "stderr": stderr,
    });
    Err(error)
}

/// The exit code (`-1` when the child had none) and terminating signal of a
/// finished child process.
fn exit_status_evidence(status: &std::process::ExitStatus) -> (i32, Option<i32>) {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(status);
    #[cfg(not(unix))]
    let signal = None;
    (status.code().unwrap_or(-1), signal)
}

fn describe_exit_status(exit_code: i32, signal: Option<i32>) -> String {
    match signal {
        Some(signal) => format!("exit status {exit_code}, terminated by signal {signal}"),
        None => format!("exit status {exit_code}"),
    }
}

/// Execute a workspace transport command within the runner-exec preparation
/// deadline. Reusable workspace callers pass no deadline and retain their
/// existing unbounded semantics.
pub(crate) fn run_shell_command_before(
    command: &str,
    action: &str,
    deadline: Option<Instant>,
) -> Result<()> {
    let Some(timeout) = deadline.map(remaining_timeout).transpose()? else {
        return run_shell_command(command, action);
    };
    let output = server::execute_local_command_in_dir_with_timeout(command, None, None, timeout);
    if output.success {
        return Ok(());
    }
    if output.timed_out {
        return Err(workspace_preparation_timeout(action, timeout));
    }
    let stdout = bounded_command_output(output.stdout.as_bytes());
    let stderr = bounded_command_output(output.stderr.as_bytes());
    if output.exit_code == 255
        || output.exit_code == -1
        || TRANSIENT_SSH_STDERR_PATTERNS
            .iter()
            .any(|pattern| stderr.to_lowercase().contains(pattern))
    {
        return Err(Error::new(
            ErrorCode::RunnerLabTransportFailure,
            format!(
                "{action} failed (exit status {}): {stderr}",
                output.exit_code
            ),
            serde_json::json!({
                "action": action,
                "exit_code": output.exit_code,
                "signal_death": output.exit_code == -1,
                "stdout": stdout,
                "stderr": stderr,
            }),
        )
        .with_retryable(true));
    }
    let evidence = match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => "the command exited without stdout or stderr".to_string(),
        (false, true) => format!("stdout: {stdout}"),
        (true, false) => format!("stderr: {stderr}"),
        (false, false) => format!("stdout: {stdout}; stderr: {stderr}"),
    };
    Err(Error::internal_unexpected(format!(
        "{action} failed during command execution (exit status {}): {evidence}",
        output.exit_code
    )))
}

fn remaining_timeout(deadline: Instant) -> Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| workspace_preparation_timeout("workspace synchronization", Duration::ZERO))
}

pub(crate) fn workspace_preparation_timeout(action: &str, timeout: Duration) -> Error {
    Error::new(
        ErrorCode::RunnerLabTransportFailure,
        format!(
            "{action} timed out before runner command dispatch after {} ms",
            timeout.as_millis()
        ),
        serde_json::json!({
            "workspace_sync": {
                "action": action,
                "timeout_ms": timeout.as_millis(),
                "timed_out": true,
            }
        }),
    )
    .with_retryable(true)
}

/// Return a retryable [`ErrorCode::RunnerLabTransportFailure`] when a piped
/// materialization command failed because its SSH transport dropped, or `None`
/// when the failure is an ordinary non-transport command error.
fn classify_transport_failure(
    action: &str,
    status: &std::process::ExitStatus,
    stdout: &str,
    stderr: &str,
) -> Option<Error> {
    // `code() == None` means the process was killed by a signal (e.g. SIGPIPE
    // when the remote SSH end closed), reported to callers as exit status -1.
    let signal_death = status.code().is_none();
    // SSH itself exits 255 on a connection-level error, distinct from a remote
    // command's own non-zero exit code.
    let ssh_connection_exit = status.code() == Some(255);
    let lower_stderr = stderr.to_lowercase();
    let matched_transient = TRANSIENT_SSH_STDERR_PATTERNS
        .iter()
        .find(|pattern| lower_stderr.contains(**pattern))
        .copied();

    if !signal_death && !ssh_connection_exit && matched_transient.is_none() {
        return None;
    }

    let (exit_code, signal) = exit_status_evidence(status);
    let close_reason = stderr
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(str::to_string)
        .or_else(|| matched_transient.map(str::to_string))
        .unwrap_or_else(|| {
            if signal_death {
                "the command was terminated by a signal without stderr".to_string()
            } else {
                "SSH connection error (exit 255) without stderr".to_string()
            }
        });

    Some(
        Error::new(
            ErrorCode::RunnerLabTransportFailure,
            format!(
                "{action} failed ({}): {close_reason}",
                describe_exit_status(exit_code, signal)
            ),
            serde_json::json!({
                "action": action,
                "exit_code": exit_code,
                "signal": signal,
                "signal_death": signal_death,
                "transport_close_reason": close_reason,
                "stdout": stdout,
                "stderr": stderr,
            }),
        )
        .with_retryable(true),
    )
}

const COMMAND_FAILURE_OUTPUT_LIMIT: usize = 4 * 1024;

pub(super) fn bounded_command_output(output: &[u8]) -> String {
    if output.len() <= COMMAND_FAILURE_OUTPUT_LIMIT {
        return String::from_utf8_lossy(output).trim().to_string();
    }

    let prefix = match std::str::from_utf8(output) {
        Ok(output) => {
            let end = output
                .char_indices()
                .map(|(index, _)| index)
                .take_while(|index| *index <= COMMAND_FAILURE_OUTPUT_LIMIT)
                .last()
                .unwrap_or(0);
            output[..end].to_string()
        }
        Err(_) => String::from_utf8_lossy(&output[..COMMAND_FAILURE_OUTPUT_LIMIT]).into_owned(),
    };
    format!("{}... [truncated]", prefix.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn staging_enospc_is_top_level_retryable_storage_with_runner_path() {
        let path = "/runner/workspaces/.homeboy-tmp/.tmp123";
        let output = std::process::Command::new("sh")
            .args([
                "-c",
                &format!(
                    "printf '%s' 'No space left on device (os error 28) at {path}' >&2; exit 20"
                ),
            ])
            .output()
            .unwrap();
        let error = shell_output_failure(output, "runner materialization call").unwrap_err();
        assert_eq!(error.code.as_str(), "storage.exhausted");
        assert_eq!(error.retryable, Some(true));
        assert!(error.details.to_string().contains(path));
    }

    #[cfg(unix)]
    #[test]
    fn deadline_kills_workspace_transport_process_group() {
        let pid_file = tempfile::NamedTempFile::new().expect("pid file");
        let pid_path = pid_file.path().to_string_lossy().to_string();
        let command = format!(
            "sleep 30 & child=$!; printf '%s' \"$child\" > {}; wait",
            posix_quote_arg(&pid_path)
        );
        let error = run_shell_command_before(
            &command,
            "materialize local workspace snapshot",
            Some(Instant::now() + Duration::from_millis(50)),
        )
        .expect_err("stalled transport must time out");

        assert_eq!(error.details["workspace_sync"]["timed_out"], true);
        let pid: u32 = std::fs::read_to_string(&pid_path)
            .expect("transport recorded descendant pid")
            .parse()
            .expect("numeric descendant pid");
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            !homeboy_engine_primitives::command::process_is_running(pid),
            "timed workspace transport leaked descendant {pid}"
        );
    }

    #[test]
    fn deadline_path_preserves_retryable_ssh_transport_classification() {
        let error = run_shell_command_before(
            "sh -c 'printf \"connection reset\\n\" >&2; exit 255'",
            "materialize SSH workspace snapshot",
            Some(Instant::now() + Duration::from_secs(1)),
        )
        .expect_err("dropped SSH transport must fail");

        assert_eq!(error.code, ErrorCode::RunnerLabTransportFailure);
        assert_eq!(error.retryable, Some(true));
    }
}

/// Controller-side archive creation for runner transfer. macOS `bsdtar` would
/// otherwise emit an AppleDouble `._<name>` member (and pax xattr records) for
/// every entry carrying an extended attribute such as `com.apple.provenance`;
/// GNU tar on a Linux runner extracts those as ordinary files, changing the
/// materialized tree and its content digest.
pub(crate) const PORTABLE_TAR_CREATE: &str = "COPYFILE_DISABLE=1 tar --no-xattrs";

pub(crate) fn shell_command_for_runner(runner: &Runner, command: &str) -> Result<String> {
    match runner.kind {
        super::super::RunnerKind::Local => Ok(command.to_string()),
        super::super::RunnerKind::Ssh => {
            let (_server, client) = ssh_client_for_runner(runner)?;
            if client.is_local {
                return Ok(command.to_string());
            }
            let remote = format!("{}@{}", client.user, client.host);
            Ok(format!(
                "ssh {ssh_args} {remote} {command}",
                ssh_args = ssh_args(&client),
                remote = posix_quote_arg(&remote),
                command = posix_quote_arg(command),
            ))
        }
    }
}

pub(super) fn ssh_args(client: &SshClient) -> String {
    homeboy_core::server::ssh_args::shell_join_args(
        &homeboy_core::server::ssh_args::client_option_args(
            client,
            homeboy_core::server::ssh_args::SshArgOptions {
                batch_mode: true,
                connect_timeout: true,
                keepalive: true,
                port_flag: Some(homeboy_core::server::ssh_args::SshPortFlag::Lowercase),
                ..homeboy_core::server::ssh_args::SshArgOptions::default()
            },
        ),
    )
}

pub(crate) fn parent_remote_path(path: &str) -> String {
    path.rsplit_once('/')
        .map(|(parent, _)| if parent.is_empty() { "/" } else { parent })
        .unwrap_or("/")
        .to_string()
}

pub(crate) fn sanitize_path_segment(value: &str) -> String {
    let segment = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    if segment.is_empty() {
        "workspace".to_string()
    } else {
        segment
    }
}

pub(super) fn hex_prefix(bytes: &[u8], chars: usize) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        .chars()
        .take(chars)
        .collect()
}
