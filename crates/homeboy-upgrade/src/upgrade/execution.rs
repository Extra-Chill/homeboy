use homeboy_core::defaults;
use homeboy_core::engine::shell::quote_path;
use homeboy_core::error::{Error, ErrorCode, Result};
use homeboy_core::git::{pull_repo, run_git, run_git_output};
use homeboy_core::stream_capture::{bound_captured_stream, StreamCaptureMetadata};
use homeboy_engine_primitives::command::{
    supports_process_tree_isolation, wait_with_bounded_output_supervised_owned, ExecutionOwner,
    SupervisedCommandTermination,
};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
#[cfg(unix)]
use std::{io, os::fd::RawFd};

use super::constants::{VERIFY_READBACK_ATTEMPTS, VERIFY_READBACK_DELAY};
use super::helpers::{current_version, source_promotion_decision};
use super::operation::UpgradePhase;
use super::planning::resolve_binary_on_path;
use super::release_catalog::{self, SelectedRelease};
use super::types::InstallMethod;

/// Maximum number of bytes retained per captured stream when surfacing an
/// upgrade-command failure. The upgrade command's stdout/stderr are
/// attacker-influenced and otherwise unbounded, so the retained evidence is
/// capped with truncation metadata.
const UPGRADE_CAPTURE_LIMIT_BYTES: usize = 65_536;
const SOURCE_UPGRADE_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const INSTALLER_UPGRADE_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const INSTALLER_SUPERVISION_POLL_INTERVAL: Duration = Duration::from_millis(100);
const CLEANUP_ERROR_CONTEXT_LIMIT_CHARS: usize = 1_024;

/// Environment variable set in the shell child's environment and checked at the
/// start of `execute_upgrade` to prevent nested / re-entrant source upgrades.
/// A custom upgrade command that indirectly spawns `homeboy upgrade` would
/// otherwise loop indefinitely (#9686).
const REENTRANCY_GUARD_ENV: &str = "HOMEBOY_UPGRADE_IN_PROGRESS";
const SOURCE_BUILD_ONLY_ENV: &str = "HOMEBOY_UPGRADE_BUILD_ONLY";

/// RAII guard that removes a temporary file on drop, guaranteeing cleanup
/// even when the caller returns early via `?`, panics, or is interrupted by a
/// signal. This prevents stale `.homeboy-upgrade.*.tmp` files from accumulating
/// in the bin directory after failed or killed source installs (#9686).
struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Consume the guard without deleting the file, indicating the caller has
    /// taken ownership of the file (e.g. via a successful rename).
    fn into_owned(self) {
        // Leak the path so Drop does not remove it.
        let _ = std::mem::ManuallyDrop::new(self);
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveBinaryInfo {
    pub version: Option<String>,
    pub build_identity: Option<String>,
}

type UpgradeExecutionResult = Result<(bool, Option<String>, Option<String>, Option<String>, bool)>;

struct SourceSwapVerification<'a> {
    method: InstallMethod,
    success: bool,
    new_version: Option<&'a str>,
    new_build_identity: Option<&'a str>,
    source_workspace: Option<&'a Path>,
    built_binary: Option<&'a Path>,
    replacement_target: Option<&'a Path>,
    built_binary_identity: Option<&'a str>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReplacementEvidence {
    pub target: PathBuf,
    pub expected_version: Option<String>,
    pub expected_build_identity: Option<String>,
    pub expected_sha256: String,
}

impl ReplacementEvidence {
    pub(crate) fn new(
        target: &Path,
        expected_version: Option<&str>,
        expected_build_identity: Option<&str>,
        expected_sha256: String,
    ) -> Result<Self> {
        Ok(Self {
            target: target.to_path_buf(),
            expected_version: expected_version.map(str::to_string),
            expected_build_identity: expected_build_identity.map(str::to_string),
            expected_sha256,
        })
    }
}

/// Append a human-readable truncation note when the retained capture dropped
/// bytes, so a surfaced failure detail makes the truncation observable rather
/// than silently hiding the dropped output.
pub(crate) fn annotate_truncation(detail: &str, capture: &StreamCaptureMetadata) -> String {
    if capture.truncated {
        format!(
            "{detail} [output truncated: retained {} of {} bytes]",
            capture.retained_bytes, capture.seen_bytes
        )
    } else {
        detail.to_string()
    }
}

fn upgrade_failure_detail(stderr: &[u8], stdout: &[u8]) -> Option<String> {
    let (stderr, stderr_capture) = bound_captured_stream(stderr, UPGRADE_CAPTURE_LIMIT_BYTES);
    let (stdout, stdout_capture) = bound_captured_stream(stdout, UPGRADE_CAPTURE_LIMIT_BYTES);
    let stderr =
        (!stderr.trim().is_empty()).then(|| annotate_truncation(stderr.trim(), &stderr_capture));
    let stdout =
        (!stdout.trim().is_empty()).then(|| annotate_truncation(stdout.trim(), &stdout_capture));

    match (stderr, stdout) {
        (Some(stderr), Some(stdout)) => Some(format!("stderr:\n{stderr}\nstdout:\n{stdout}")),
        (Some(stderr), None) => Some(stderr),
        (None, Some(stdout)) => Some(stdout),
        (None, None) => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_upgrade(
    method: InstallMethod,
    source_path: Option<&Path>,
    explicit_source_path: bool,
    force: bool,
    deliberate_replacement: bool,
    previous_build_identity: Option<&str>,
    selected_release: Option<&SelectedRelease>,
    promotion_lease: Option<&homeboy_core::runtime_promotion::RuntimePromotionLease>,
    phase: &mut dyn FnMut(UpgradePhase) -> Result<()>,
    replacement_evidence: &mut dyn FnMut(&ReplacementEvidence) -> Result<()>,
) -> UpgradeExecutionResult {
    let selected_binary_version = selected_release.map(|release| release.version.as_str());
    let defaults = defaults::load_defaults();
    // Slot acquisition never selects a binary. Capture the PATH destination
    // before acquisition; admission and fenced promotion still happen here.
    let release_binary = method == InstallMethod::Binary;
    let binary_destination = release_binary.then(active_binary_path).transpose()?;
    if release_binary {
        validate_binary_replacement_eligibility(
            deliberate_replacement,
            selected_binary_version.expect("release upgrades select a release"),
            installed_target_build_identity_from_disk(
                binary_destination
                    .as_deref()
                    .expect("release upgrades capture a destination"),
            )?,
        )?;
    }
    if method != InstallMethod::Source {
        phase(UpgradePhase::AdmitCandidate)?;
        phase(UpgradePhase::InstallController)?;
    }
    let staged_release_binary = if release_binary {
        Some(super::release_slot::acquire_release_slot(
            &selected_release
                .expect("release upgrades select a release")
                .tag,
            &super::release_slot::binaries_dir()?,
        )?)
    } else {
        None
    };
    let output = match method {
        InstallMethod::Homebrew => {
            let cmd = &defaults.install_methods.homebrew.upgrade_command;
            Some(run_installer_shell_command(
                cmd,
                promotion_lease,
                INSTALLER_UPGRADE_TIMEOUT,
                "run homebrew upgrade",
                |_| {},
            )?)
        }
        InstallMethod::Binary => None,
        InstallMethod::Source => {
            if env::var_os(REENTRANCY_GUARD_ENV).is_some() {
                return Err(Error::internal_unexpected(
                    "nested source upgrade detected (HOMEBOY_UPGRADE_IN_PROGRESS is set); \
                     refusing to recurse to prevent an upgrade loop (#9686)",
                )
                .with_hint(
                    "A custom upgrade command appears to have spawned another \
                     `homeboy upgrade` invocation. Check the source upgrade \
                     command for indirect invocations.",
                ));
            }
            let workspace_root = resolve_source_workspace(source_path)?;
            let source_revision =
                prepare_source_workspace_for_upgrade(&workspace_root, explicit_source_path)?;
            // Keep this lease alive through the build and promotion. Cleanup can
            // reclaim a terminal target, but cannot remove this live output.
            let cargo_target = homeboy_core::acquire_isolated_cargo_target(
                "source-upgrade",
                &workspace_root,
                env::var("CARGO_TARGET_DIR").ok().as_deref(),
            )?;
            let built_binary = source_built_binary_path(cargo_target.target_dir());

            // Execute the upgrade command from defaults
            let cmd = source_upgrade_command_for_prepared_workspace(
                &defaults.install_methods.source.upgrade_command,
                source_revision.is_some(),
            );
            phase(UpgradePhase::BuildCandidate)?;
            run_source_upgrade_command(
                &cmd,
                &workspace_root,
                SOURCE_UPGRADE_TIMEOUT,
                Some((cargo_target.target_dir(), cargo_target.resolution())),
            )?;
            let replacement_target = active_binary_path().ok();
            // Source command output is streamed to the invoking process so
            // controller timeouts can distinguish a build from a stalled run.
            // It has already returned a precise error for non-zero exits.
            return complete_source_upgrade(
                workspace_root,
                built_binary,
                replacement_target.as_deref(),
                method,
                force,
                previous_build_identity,
                source_revision,
                promotion_lease,
                phase,
                replacement_evidence,
            );
        }
        InstallMethod::Unknown => {
            return Err(Error::validation_invalid_argument(
                "install_method",
                "Cannot upgrade: unknown installation method",
                None,
                None,
            ));
        }
    };

    if let Some(output) = output.filter(|output| !output.status.success()) {
        // Keep both bounded streams: installers may log progress to stderr while
        // a staged candidate returns the actionable failure contract on stdout.
        let error_detail = upgrade_failure_detail(&output.stderr, &output.stdout)
            .unwrap_or_else(|| format!("exit code {}", output.status.code().unwrap_or(1)));
        return Err(upgrade_failure_error(
            method,
            &error_detail,
            selected_release,
        ));
    }

    if release_binary {
        let staged = staged_release_binary
            .as_deref()
            .expect("release upgrades acquire a slot");
        let selected_version =
            selected_binary_version.expect("release upgrades select a release version");
        let destination = binary_destination
            .as_deref()
            .expect("release upgrades capture a destination");
        // Admit the slot binary, never the live destination. A cache hit skips
        // acquisition work, not today's candidate admission or promotion fence.
        let candidate = verify_staged_release_candidate(selected_version, staged)?;
        let replacement = ReplacementEvidence::new(
            destination,
            candidate.version.as_deref(),
            candidate.build_identity.as_deref(),
            sha256_file(staged)?,
        )?;
        replacement_evidence(&replacement)?;
        // Copy into the destination filesystem before the fenced atomic rename.
        let parent = destination
            .parent()
            .ok_or_else(|| Error::internal_unexpected("release destination has no parent"))?;
        let temporary = parent.join(format!(".homeboy-upgrade.{}.tmp", std::process::id()));
        let _guard = TempFileGuard::new(temporary.clone());
        std::fs::copy(staged, &temporary).map_err(|e| Error::internal_io(e.to_string(), None))?;
        make_source_install_executable(&temporary)?;
        File::open(&temporary)
            .and_then(|file| file.sync_all())
            .map_err(|e| Error::internal_io(e.to_string(), None))?;
        promotion_lease
            .expect("release replacement requires promotion ownership")
            .assert_generation()?;
        std::fs::rename(&temporary, destination)
            .map_err(|e| Error::internal_io(e.to_string(), None))?;
        sync_source_install_parent(parent)?;
        if !replacement_was_applied(&replacement)? {
            return Err(binary_swap_failure(
                selected_version,
                Some(destination),
                None,
            ));
        }
        phase(UpgradePhase::VerifyInstall)?;
        return Ok((
            true,
            candidate.version,
            candidate.build_identity,
            None,
            false,
        ));
    }

    phase(UpgradePhase::VerifyInstall)?;

    // The upgrade command above succeeded, so the new binary is already on
    // disk. Reading the version back can race the just-replaced binary (atomic
    // rename not yet observable on PATH, stale resolution, the process failing
    // for a moment right after the swap), which previously produced a
    // false-negative `upgraded: false` / `new_version: null` on a successful
    // upgrade. Retry the read-back until it reports a verifiable version before
    // giving up. See issue #3463.
    let (success, active_binary) = verify_upgrade_with_retry(
        method,
        force,
        current_version(),
        previous_build_identity,
        VERIFY_READBACK_ATTEMPTS,
        VERIFY_READBACK_DELAY,
        || active_binary_info().ok().flatten(),
        std::thread::sleep,
    );

    let new_version = active_binary.as_ref().and_then(|info| info.version.clone());
    let new_build_identity = active_binary
        .as_ref()
        .and_then(|info| info.build_identity.clone());

    // A source upgrade's command is responsible for swapping the freshly built
    // artifact into the active binary on disk. When that command exits 0 but the
    // read-back proves the active binary is unchanged, the swap silently
    // no-op'd (e.g. the artifact was built but never installed over the active
    // path, or `command -v` resolved a different binary than the one running).
    // Reporting a soft `upgraded: false` "completed" here lets operators
    // believe the roll-forward succeeded. Fail loudly with an actionable reason
    // so urgent source fixes are not silently dropped (#5772).
    Ok((success, new_version, new_build_identity, None, false))
}

/// The canonical installer published as the `homeboy-installer.sh` release
/// asset. Bootstrap (`curl | sh`), `homeboy upgrade`, and runner release
/// acquisition (`runner refresh-homeboy`) share this one source for the
/// platform asset mapping, checksum, and archive-member checks.
pub const RELEASE_INSTALLER_SCRIPT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/homeboy-installer.sh"
));

fn run_installer_shell_command(
    script: &str,
    promotion_lease: Option<&homeboy_core::runtime_promotion::RuntimePromotionLease>,
    timeout: Duration,
    context: &str,
    configure: impl FnOnce(&mut Command),
) -> Result<std::process::Output> {
    let promotion_lease = promotion_lease.ok_or_else(|| {
        Error::internal_unexpected("installer mutation requires controller promotion ownership")
    })?;
    promotion_lease.assert_generation()?;
    supervise_installer_shell_command(
        script,
        timeout,
        context,
        |command| promotion_lease.authorize_mutating_subprocess(command),
        configure,
    )
}

pub(super) fn supervise_installer_shell_command<A>(
    script: &str,
    timeout: Duration,
    context: &str,
    authorize_before_spawn: impl FnOnce(&mut Command) -> Result<A>,
    configure: impl FnOnce(&mut Command),
) -> Result<std::process::Output> {
    if !supports_process_tree_isolation() {
        return Err(Error::internal_unexpected(
            "installer supervision requires native process-tree containment on this platform",
        ));
    }
    let mut start_gate = InstallerStartGate::new()
        .map_err(|error| Error::internal_io(error.to_string(), Some(context.to_string())))?;
    let mut command = start_gate.command(script);
    configure(&mut command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let prep = ExecutionOwner::prepare(&mut command)
        .map_err(|error| Error::internal_io(error.to_string(), Some(context.to_string())))?;
    // The capability is intentionally scoped to this exact supervised spawn.
    let mutation_fence = authorize_before_spawn(&mut command)?;
    let child = command
        .spawn()
        .map_err(|error| Error::internal_io(error.to_string(), Some(context.to_string())))?;
    drop(mutation_fence);
    #[cfg(test)]
    if let Some(ready) = std::env::var_os("HOMEBOY_INSTALLER_BEFORE_ATTACH_READY") {
        if let Some(pid_file) = std::env::var_os("HOMEBOY_INSTALLER_GATE_PID_FILE") {
            std::fs::write(pid_file, child.id().to_string()).map_err(|error| {
                Error::internal_io(error.to_string(), Some(context.to_string()))
            })?;
        }
        std::fs::write(ready, b"spawned before guard attachment")
            .map_err(|error| Error::internal_io(error.to_string(), Some(context.to_string())))?;
        loop {
            std::thread::park_timeout(Duration::from_secs(30));
        }
    }
    let mut owner = prep.attach(child).map_err(|error| {
        Error::internal_io(
            format!("failed to attach installer process guard: {error}"),
            Some(context.to_string()),
        )
    })?;
    if let Err(error) = start_gate.release() {
        return Err(append_cleanup_failure_context(
            Error::internal_io(error.to_string(), Some(context.to_string())),
            owner
                .drain_and_reap()
                .and_then(homeboy_engine_primitives::command::ExecutionOutcome::into_root_status)
                .err(),
        ));
    }
    let supervised = wait_with_bounded_output_supervised_owned(
        &mut owner,
        UPGRADE_CAPTURE_LIMIT_BYTES,
        timeout,
        INSTALLER_SUPERVISION_POLL_INTERVAL,
        || false,
        |_, _| Ok(()),
    );
    let supervised = match supervised {
        Ok(supervised) => supervised,
        Err(error) => {
            return Err(append_cleanup_failure_context(
                Error::internal_io(error.to_string(), Some(context.to_string())),
                owner
                    .drain_and_reap()
                    .and_then(
                        homeboy_engine_primitives::command::ExecutionOutcome::into_root_status,
                    )
                    .err(),
            ));
        }
    };
    match supervised.termination {
        SupervisedCommandTermination::Completed => Ok(supervised.output.into_output()),
        SupervisedCommandTermination::TimedOut => Err(Error::internal_io(
            format!("installer timed out after {}s", timeout.as_secs()),
            Some(context.to_string()),
        )),
        termination => Err(Error::internal_io(
            format!("installer terminated before completion: {termination:?}"),
            Some(context.to_string()),
        )),
    }
}

#[cfg(unix)]
struct InstallerStartGate {
    read_fd: RawFd,
    write_fd: RawFd,
}

#[cfg(unix)]
impl InstallerStartGate {
    fn new() -> io::Result<Self> {
        let mut fds = [-1; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn command(&self, script: &str) -> Command {
        use std::os::unix::process::CommandExt;
        let read_fd = self.read_fd;
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "IFS= read -r _ <&3 || exit 125; exec 3<&-; exec sh -c \"$HOMEBOY_INSTALLER_SCRIPT\"",
            ])
            .env("HOMEBOY_INSTALLER_SCRIPT", script);
        // POSIX shells need not accept multi-digit redirection descriptors.
        // Bind only in the child: the parent's gate still owns its original FD.
        unsafe {
            command.pre_exec(move || {
                if read_fd != 3 {
                    if libc::dup2(read_fd, 3) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    libc::close(read_fd);
                }
                Ok(())
            });
        }
        command
    }

    fn release(&mut self) -> io::Result<()> {
        let bytes = b"1\n";
        let written = unsafe { libc::write(self.write_fd, bytes.as_ptr().cast(), bytes.len()) };
        if written != bytes.len() as isize {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
        self.read_fd = -1;
        self.write_fd = -1;
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for InstallerStartGate {
    fn drop(&mut self) {
        unsafe {
            if self.read_fd >= 0 {
                libc::close(self.read_fd);
            }
            if self.write_fd >= 0 {
                libc::close(self.write_fd);
            }
        }
    }
}

#[cfg(not(unix))]
struct InstallerStartGate {
    path: PathBuf,
}

#[cfg(not(unix))]
impl InstallerStartGate {
    fn new() -> std::io::Result<Self> {
        let gate = tempfile::Builder::new()
            .prefix("homeboy-installer-start-")
            .tempfile()?;
        let path = gate.path().to_path_buf();
        gate.close()?;
        Ok(Self { path })
    }

    fn command(&self, script: &str) -> Command {
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "attempt=0; while [ ! -f \"$HOMEBOY_INSTALLER_START_GATE\" ]; do attempt=$((attempt + 1)); [ \"$attempt\" -ge 500 ] && exit 125; sleep 0.01; done; exec sh -c \"$HOMEBOY_INSTALLER_SCRIPT\"",
            ])
            .env("HOMEBOY_INSTALLER_START_GATE", &self.path)
            .env("HOMEBOY_INSTALLER_SCRIPT", script);
        command
    }

    fn release(&mut self) -> std::io::Result<()> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.path)
            .map(|_| ())
    }
}

#[cfg(not(unix))]
impl Drop for InstallerStartGate {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn validate_binary_replacement_eligibility(
    deliberate_replacement: bool,
    selected_version: &str,
    installed: Option<homeboy_core::build_identity::BuildIdentity>,
) -> Result<()> {
    if deliberate_replacement {
        return Ok(());
    }
    let installed = installed.ok_or_else(|| {
        Error::internal_unexpected(
            "cannot revalidate the installed controller before binary replacement",
        )
        .with_hint("Retry after the PATH-active controller reports a readable build identity.")
    })?;
    if installed.version == selected_version
        || homeboy_core::build_identity::is_newer(&installed.version, selected_version)
    {
        return Err(Error::validation_invalid_argument(
            "selected_release",
            format!(
                "Selected controller {selected_version} is no longer newer than installed controller {}",
                installed.version
            ),
            Some(selected_version.to_string()),
            Some(vec![
                "A queued upgrade must not reinstall or downgrade a controller promoted by an earlier owner. Re-run update discovery against the active controller."
                    .to_string(),
            ]),
        ));
    }
    Ok(())
}

/// Verify a source-built candidate while it is still staged, then let that
/// candidate decide whether durable ownership permits replacement. This is the
/// source equivalent of the release installer's verified-target admission.
fn verify_source_candidate_target_admission(
    workspace_root: &Path,
    built_binary: &Path,
    source_revision: Option<&str>,
) -> Result<ActiveBinaryInfo> {
    let expected_version = source_workspace_package_version(workspace_root)?;
    if let Some(revision) = source_revision {
        let observed = source_workspace_revision(workspace_root)?;
        if observed != revision {
            return Err(Error::validation_invalid_argument(
                "source_path",
                "Source checkout revision changed while building the staged candidate",
                Some(workspace_root.display().to_string()),
                None,
            ));
        }
        ensure_clean_source_workspace(workspace_root)?;
    }

    let candidate = active_binary_info_at(built_binary)?.ok_or_else(|| {
        Error::internal_unexpected(format!(
            "source-built candidate did not report a verifiable version: {}",
            built_binary.display()
        ))
    })?;
    let candidate_version = candidate.version.clone().ok_or_else(|| {
        Error::internal_unexpected(format!(
            "source-built candidate did not report a version: {}",
            built_binary.display()
        ))
    })?;
    if candidate_version != expected_version {
        return Err(Error::internal_unexpected(format!(
            "source-built candidate version {candidate_version} does not match selected source version {expected_version}"
        )));
    }

    if let (Some(revision), Some(identity)) = (
        source_revision,
        candidate
            .build_identity
            .as_deref()
            .and_then(homeboy_core::build_identity::parse),
    ) {
        if identity.git_dirty == Some(true)
            || identity
                .git_commit
                .as_deref()
                .is_some_and(|commit| !revision.starts_with(commit))
        {
            return Err(Error::internal_unexpected(format!(
                "source-built candidate identity {} does not match selected source revision {revision}",
                identity.display
            )));
        }
    }

    run_verified_target_admission(built_binary)?;
    Ok(candidate)
}

fn source_workspace_package_version(workspace_root: &Path) -> Result<String> {
    let manifest = std::fs::read_to_string(workspace_root.join("Cargo.toml")).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("verify source candidate version".to_string()),
        )
    })?;
    manifest
        .split("[package]")
        .nth(1)
        .and_then(|package| {
            package.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("version = ")
                    .map(|version| version.trim_matches('"').to_string())
            })
        })
        .filter(|version| !version.is_empty())
        .ok_or_else(|| Error::internal_unexpected("source workspace has no package version"))
}

/// The candidate's observation schema, or `None` when it cannot say (a
/// release older than the query). An unknown schema is treated as a change.
fn run_verified_target_admission(candidate: &Path) -> Result<()> {
    let schema = command_output_with_timeout(
        Command::new(candidate).arg("--observation-schema-version"),
        Duration::from_secs(5),
        "query candidate observation schema",
    )
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| String::from_utf8(output.stdout).ok())
    .and_then(|value| value.trim().parse::<i64>().ok());
    ensure_candidate_schema(schema)
}

fn ensure_candidate_schema(schema: Option<i64>) -> Result<()> {
    let store = homeboy_core::observation::store::status()?;
    if store.exists && store.schema_version > 0 && schema == Some(store.schema_version) {
        return Ok(());
    }
    let agent_task_runs = super::admission::with_controller_upgrade_admission(|provider| {
        provider.non_terminal_work()
    })?;
    let jobs = homeboy_core::api_jobs::JobStore::active_jobs_at_path(Path::new(&store.path))?;
    schema_change_admission(schema, agent_task_runs, jobs)
}

fn schema_change_admission(
    schema: Option<i64>,
    agent_task_runs: Vec<String>,
    jobs: Vec<homeboy_core::api_jobs::Job>,
) -> Result<()> {
    if agent_task_runs.is_empty() && jobs.is_empty() {
        return Ok(());
    }
    let (live, diagnostic_references): (Vec<_>, Vec<_>) = agent_task_runs
        .into_iter()
        .map(|run| {
            let command = format!("homeboy agent-task status {run}");
            (run, command)
        })
        .chain(jobs.into_iter().map(|job| {
            (
                format!("{} ({})", job.id, job.operation),
                format!("homeboy daemon jobs show {}", job.id),
            )
        }))
        .unzip();
    let mut error =
        Error::validation_invalid_argument(
            "controller_upgrade",
            format!(
            "observation schema change to {} would hide live work: {}; no binaries were replaced",
            schema.map_or_else(|| "an unknown version".to_string(), |schema| schema.to_string()),
            live.join(", ")
        ),
            None,
            None,
        );
    error.details["kind"] = serde_json::json!("schema_change");
    error.details["live_work"] = serde_json::json!(live);
    error.details["diagnostic_references"] = serde_json::json!(diagnostic_references);
    Err(error)
}

pub(super) fn bounded_upgrade_cause(detail: &str) -> String {
    const MAX_CHARS: usize = 4000;
    let mut chars = detail.chars();
    let mut result: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        result.push_str(" [cause truncated; full evidence retained with upgrade operation]");
    }
    result
}

fn binary_swap_failure(
    selected_version: &str,
    destination: Option<&Path>,
    observed: Option<&ActiveBinaryInfo>,
) -> Error {
    let destination = destination
        .map(display_path)
        .unwrap_or_else(|| "unresolved".to_string());
    let observed_version = observed
        .and_then(|info| info.version.as_deref())
        .unwrap_or("unverifiable");
    let observed_identity = observed
        .and_then(|info| info.build_identity.as_deref())
        .unwrap_or("unverifiable");
    // When the versions agree the version is not the discrepancy: the bytes
    // are. Say so instead of printing `selected X (observed X)` (#15733).
    let reason = if observed_version == selected_version {
        format!(
            "; the destination reports `{observed_identity}` but its bytes were not proven to be the staged release artifact"
        )
    } else {
        String::new()
    };

    let mut error = Error::internal_unexpected(format!(
        "binary upgrade did not activate the selected release {selected_version} at {destination} (observed {observed_version}){reason}"
    ));
    error.details = serde_json::json!({
        "selected_version": selected_version,
        "destination": destination,
        "observed_version": observed_version,
        "observed_build_identity": observed_identity,
    });
    error
    .with_hint(format!(
        "The PATH-active destination was not verified after the installer exited: {destination}"
    ))
    .with_hint(if observed_version == selected_version {
        format!(
            "`{destination} --version` reports {selected_version}, but the installed bytes did not match the staged {selected_version} artifact; compare `sha256sum {destination}` with the release asset."
        )
    } else {
        format!(
            "Expected `{destination} --version` to report {selected_version}, but it reported {observed_version}."
        )
    })
    .with_hint("Inspect PATH shadowing with: type -a homeboy")
    .with_hint("Retry explicitly after correcting the active destination: homeboy upgrade --force --method binary")
}

#[allow(clippy::too_many_arguments)]
fn complete_source_upgrade(
    workspace_root: PathBuf,
    built_binary: PathBuf,
    replacement_target: Option<&Path>,
    method: InstallMethod,
    force: bool,
    previous_build_identity: Option<&str>,
    source_revision: Option<String>,
    promotion_lease: Option<&homeboy_core::runtime_promotion::RuntimePromotionLease>,
    phase: &mut dyn FnMut(UpgradePhase) -> Result<()>,
    replacement_evidence: &mut dyn FnMut(&ReplacementEvidence) -> Result<()>,
) -> UpgradeExecutionResult {
    let replacement_target = replacement_target.ok_or_else(|| {
        Error::internal_unexpected("active binary path unavailable for source upgrade install")
    })?;
    // Builds may finish in any order. Only promotion is serialized, and the
    // installed target is re-read while holding that lease before the rename.
    let owned_promotion_lease;
    let promotion_lease = match promotion_lease {
        Some(lease) => lease,
        None => {
            owned_promotion_lease = homeboy_core::runtime_promotion::acquire(
                "controller source promotion",
                replacement_target.display().to_string(),
            )?;
            &owned_promotion_lease
        }
    };
    let active_identity = installed_target_build_identity()?;
    if source_promotion_is_superseded(force, active_identity.as_ref(), &workspace_root)? {
        let active = active_identity.expect("identity checked above");
        return Ok((
            false,
            Some(active.version),
            Some(active.display),
            source_revision,
            true,
        ));
    }
    // The promotion decision above verifies source ancestry against the final
    // installed target. The staged binary owns recovery and admission before
    // this lease permits a byte change.
    phase(UpgradePhase::AdmitCandidate)?;
    let candidate_identity = verify_source_candidate_target_admission(
        &workspace_root,
        &built_binary,
        source_revision.as_deref(),
    )?;
    promotion_lease.assert_generation()?;
    phase(UpgradePhase::InstallController)?;
    let replacement = ReplacementEvidence::new(
        replacement_target,
        candidate_identity.version.as_deref(),
        candidate_identity.build_identity.as_deref(),
        sha256_file(&built_binary)?,
    )?;
    replacement_evidence(&replacement)?;
    upgrade_phase("installing source-built binary");
    install_source_built_binary(&built_binary, replacement_target)?;
    if !replacement_was_applied(&replacement)? {
        return Err(Error::internal_unexpected(
            "source installer completed without an observable controller byte transition",
        ));
    }
    phase(UpgradePhase::VerifyInstall)?;
    upgrade_phase("verifying installed source binary");

    let (_verified_version, active_binary) = verify_upgrade_with_retry(
        method,
        force,
        current_version(),
        previous_build_identity,
        VERIFY_READBACK_ATTEMPTS,
        VERIFY_READBACK_DELAY,
        || active_binary_info().ok().flatten(),
        std::thread::sleep,
    );
    let new_version = active_binary.as_ref().and_then(|info| info.version.clone());
    let new_build_identity = active_binary.and_then(|info| info.build_identity);
    let success = verify_source_install_with_retry(
        Some(&built_binary),
        VERIFY_READBACK_ATTEMPTS,
        VERIFY_READBACK_DELAY,
        std::thread::sleep,
    );

    if let Some(error) = source_swap_failure(SourceSwapVerification {
        method,
        success,
        new_version: new_version.as_deref(),
        new_build_identity: new_build_identity.as_deref(),
        source_workspace: Some(&workspace_root),
        built_binary: Some(&built_binary),
        replacement_target: Some(replacement_target),
        built_binary_identity: candidate_identity.build_identity.as_deref(),
    }) {
        return Err(error);
    }

    upgrade_phase("source binary installation verified");
    Ok((
        success,
        new_version,
        new_build_identity,
        source_revision,
        false,
    ))
}

fn source_promotion_is_superseded(
    force: bool,
    active: Option<&homeboy_core::build_identity::BuildIdentity>,
    workspace_root: &Path,
) -> Result<bool> {
    if force {
        return Ok(false);
    }
    let active = active.ok_or_else(|| {
        Error::internal_unexpected(
            "cannot revalidate the installed controller before source replacement",
        )
        .with_hint("Retry after the PATH-active controller reports a readable build identity.")
    })?;
    Ok(!source_promotion_decision(active, workspace_root).upgrades())
}

fn upgrade_phase(phase: &str) {
    super::operation::emit_upgrade_phase(phase);
}

fn run_source_upgrade_command(
    command: &str,
    workspace_root: &Path,
    timeout: Duration,
    cargo_target: Option<(&Path, &str)>,
) -> Result<()> {
    if !supports_process_tree_isolation() {
        return Err(Error::internal_unexpected(
            "source upgrade supervision requires native process-tree containment on this platform",
        ));
    }
    upgrade_phase("building source workspace");
    let mut child_command = Command::new("sh");
    child_command
        .args(["-c", command])
        .current_dir(workspace_root)
        .env(REENTRANCY_GUARD_ENV, "1")
        .env(SOURCE_BUILD_ONLY_ENV, "1")
        .stdin(Stdio::null());
    if let Some((cargo_target_dir, resolution)) = cargo_target {
        child_command
            .env("CARGO_TARGET_DIR", cargo_target_dir)
            .env("HOMEBOY_CARGO_TARGET_RESOLUTION", resolution);
    }
    let mut owner = ExecutionOwner::spawn(&mut child_command).map_err(|error| {
        Error::internal_io(error.to_string(), Some("run source upgrade".to_string()))
    })?;
    let supervised = wait_with_bounded_output_supervised_owned(
        &mut owner,
        0,
        timeout,
        INSTALLER_SUPERVISION_POLL_INTERVAL,
        || false,
        |_, _| Ok(()),
    );
    let supervised = match supervised {
        Ok(supervised) => supervised,
        Err(error) => {
            return Err(append_cleanup_failure_context(
                Error::internal_io(error.to_string(), Some("run source upgrade".to_string())),
                owner
                    .drain_and_reap()
                    .and_then(
                        homeboy_engine_primitives::command::ExecutionOutcome::into_root_status,
                    )
                    .err(),
            ));
        }
    };
    match supervised.termination {
        SupervisedCommandTermination::Completed if supervised.output.status.success() => Ok(()),
        SupervisedCommandTermination::Completed => Err(source_upgrade_command_failure(
            supervised.output.status,
            cargo_target.map(|(path, _)| path),
        )),
        SupervisedCommandTermination::TimedOut => Err(source_upgrade_timeout_error(timeout)),
        termination => Err(Error::internal_io(
            format!("source upgrade terminated before completion: {termination:?}"),
            Some("run source upgrade".to_string()),
        )),
    }
}

fn source_upgrade_timeout_error(timeout: Duration) -> Error {
    let message = format!(
        "source candidate build timed out after {}ms (configured deadline)",
        timeout.as_millis()
    );
    Error::new(
        ErrorCode::InternalUnexpected,
        message.clone(),
        serde_json::json!({
            "error": message,
            "kind": "source_build_deadline_exceeded",
            "phase": "building_candidate",
            "budget_ms": timeout.as_millis(),
            "retryable": true,
            "recovery": "Retry the source upgrade after checking compiler progress and capacity. Controller promotion was not attempted."
        }),
    )
    .with_hint(format!(
        "The source candidate build exceeded its configured {}ms deadline; retry after addressing the build cause.",
        timeout.as_millis()
    ))
    .with_retryable(true)
}

fn source_upgrade_command_failure(
    status: std::process::ExitStatus,
    cargo_target_dir: Option<&Path>,
) -> Error {
    if let Some(target) = cargo_target_dir.filter(|target| !target.exists()) {
        return Error::internal_unexpected(format!(
            "source upgrade build output was deleted while its lifecycle lease was active: {}",
            target.display()
        ))
        .with_hint(
            "The leased Cargo target vanished before the build process exited. This is external deletion, not target filesystem capacity exhaustion.",
        );
    }
    upgrade_failure_error(
        InstallMethod::Source,
        &format!("source upgrade command exited with {status}"),
        None,
    )
}

/// Keep the command failure actionable while retaining bounded cleanup evidence.
fn append_cleanup_failure_context(
    mut primary: Error,
    cleanup_error: Option<std::io::Error>,
) -> Error {
    let Some(cleanup_error) = cleanup_error else {
        return primary;
    };
    let cleanup_message = cleanup_error.to_string();
    let mut bounded = cleanup_message
        .chars()
        .take(CLEANUP_ERROR_CONTEXT_LIMIT_CHARS)
        .collect::<String>();
    if cleanup_message.chars().count() > CLEANUP_ERROR_CONTEXT_LIMIT_CHARS {
        bounded.push_str("... [truncated]");
    }
    primary.message.push_str(&format!(
        "; source-upgrade process cleanup also failed: {bounded}"
    ));
    primary
}

/// Detect a source upgrade whose command exited successfully but left the
/// active binary unchanged (the swap silently no-op'd), and surface it as a
/// loud, actionable failure instead of a soft `upgraded: false` "completed".
///
/// Returns `None` for every other case (verified swap, or a non-source method
/// where a soft unverified result is reported by the caller).
fn source_swap_failure(verification: SourceSwapVerification<'_>) -> Option<Error> {
    if verification.method != InstallMethod::Source || verification.success {
        return None;
    }

    let observed = verification
        .new_build_identity
        .or(verification.new_version)
        .unwrap_or("an unverifiable version");

    let diagnostics = source_swap_failure_diagnostics(
        verification.source_workspace,
        verification.built_binary,
        verification.replacement_target,
        verification.built_binary_identity,
        verification.new_build_identity,
    );
    let mut error = Error::internal_unexpected(format!(
        "source upgrade command exited successfully but the active binary was not replaced (still {observed})"
    ))
    .with_hint("The source build succeeded, but replacing the active binary did not take effect.")
    .with_hint(format!("Active binary path: {}", diagnostics.active_path))
    .with_hint(format!(
        "Built source binary: {}",
        diagnostics.built_binary_path
    ))
    .with_hint(format!(
        "Replacement target path: {}",
        diagnostics.replacement_path
    ))
    .with_hint(format!("Permissions: {}", diagnostics.permissions))
    .with_hint(format!(
        "Built identity: {} | Installed identity: {}",
        diagnostics.built_identity, diagnostics.installed_identity
    ));

    if let Some(command) = diagnostics.built_binary_command {
        error = error.with_hint(format!("Retry through just-built Homeboy: {command}"));
    }

    if let Some(command) = diagnostics.copy_command {
        error = error.with_hint(format!("Last-resort manual replacement: {command}"));
    }

    Some(error)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceSwapFailureDiagnostics {
    active_path: String,
    built_binary_path: String,
    replacement_path: String,
    permissions: String,
    copy_command: Option<String>,
    built_binary_command: Option<String>,
    built_identity: String,
    installed_identity: String,
}

fn source_swap_failure_diagnostics(
    source_workspace: Option<&Path>,
    built_binary: Option<&Path>,
    replacement_target: Option<&Path>,
    built_identity: Option<&str>,
    installed_identity: Option<&str>,
) -> SourceSwapFailureDiagnostics {
    let active_path = replacement_target
        .map(Path::to_path_buf)
        .or_else(|| active_binary_path().ok());
    source_swap_failure_diagnostics_for_paths(
        source_workspace,
        built_binary,
        active_path.as_deref(),
        built_identity,
        installed_identity,
    )
}

fn source_swap_failure_diagnostics_for_paths(
    source_workspace: Option<&Path>,
    built_binary: Option<&Path>,
    active_path: Option<&Path>,
    built_identity: Option<&str>,
    installed_identity: Option<&str>,
) -> SourceSwapFailureDiagnostics {
    let active_path_text = active_path.map(display_path).unwrap_or_else(|| {
        "unresolved (command -v homeboy and current executable unavailable)".to_string()
    });
    let built_binary_text = built_binary
        .map(display_path)
        .unwrap_or_else(|| "unresolved (source workspace unavailable)".to_string());
    let replacement_path_text = active_path
        .map(display_path)
        .unwrap_or_else(|| "unresolved".to_string());
    let permissions = active_path
        .map(binary_replacement_permission_context)
        .unwrap_or_else(|| "active binary path unresolved; cannot inspect writability".to_string());

    let copy_command = built_binary.zip(active_path).map(|(built, active)| {
        let prefix = if replacement_target_may_be_writable(active) {
            "install"
        } else {
            "sudo install"
        };
        format!(
            "{prefix} -m 0755 {} {}",
            quote_path(&built.display().to_string()),
            quote_path(&active.display().to_string())
        )
    });

    let built_binary_command = built_binary.map(|built| {
        let mut command = format!(
            "{} upgrade --method source --source-path {} --force",
            quote_path(&built.display().to_string()),
            quote_path(
                &source_workspace
                    .unwrap_or_else(|| Path::new("."))
                    .display()
                    .to_string()
            )
        );
        command.push_str(" --skip-extensions");
        command
    });

    SourceSwapFailureDiagnostics {
        active_path: active_path_text,
        built_binary_path: built_binary_text,
        replacement_path: replacement_path_text,
        permissions,
        copy_command,
        built_binary_command,
        built_identity: built_identity.unwrap_or("unknown").to_string(),
        installed_identity: installed_identity.unwrap_or("unknown").to_string(),
    }
}

fn binary_replacement_permission_context(path: &Path) -> String {
    let parent = path.parent();
    let parent_context = parent
        .map(path_permission_context)
        .unwrap_or_else(|| "parent=<none>".to_string());
    format!(
        "active={}; parent={}",
        path_permission_context(path),
        parent_context
    )
}

fn path_permission_context(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(metadata) => {
            let writable = !metadata.permissions().readonly();
            format!(
                "{} exists=true writable={}{}",
                display_path(path),
                writable,
                unix_mode_suffix(&metadata)
            )
        }
        Err(err) => format!(
            "{} exists=false writable=false metadata_error={}",
            display_path(path),
            err
        ),
    }
}

#[cfg(unix)]
fn unix_mode_suffix(metadata: &std::fs::Metadata) -> String {
    use std::os::unix::fs::PermissionsExt;
    format!(" mode={:o}", metadata.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn unix_mode_suffix(_metadata: &std::fs::Metadata) -> String {
    String::new()
}

fn replacement_target_may_be_writable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|metadata| !metadata.permissions().readonly())
        .unwrap_or(false)
        || path
            .parent()
            .and_then(|parent| std::fs::metadata(parent).ok())
            .map(|metadata| !metadata.permissions().readonly())
            .unwrap_or(false)
}

fn install_source_built_binary(built_binary: &Path, replacement_target: &Path) -> Result<()> {
    let parent = replacement_target.parent().ok_or_else(|| {
        Error::internal_io(
            format!(
                "replacement target has no parent directory: {}",
                replacement_target.display()
            ),
            Some("install source-built binary".to_string()),
        )
    })?;
    let temp_target = parent.join(format!(".homeboy-upgrade.{}.tmp", std::process::id()));
    let guard = TempFileGuard::new(temp_target.clone());

    std::fs::copy(built_binary, &temp_target).map_err(|e| {
        Error::internal_io(
            format!(
                "copy {} to {} failed: {}",
                built_binary.display(),
                temp_target.display(),
                e
            ),
            Some("install source-built binary".to_string()),
        )
    })?;

    make_source_install_executable(&temp_target)?;

    std::fs::File::open(&temp_target)
        .and_then(|file| file.sync_all())
        .map_err(|e| {
            Error::internal_io(
                format!("sync {} failed: {}", temp_target.display(), e),
                Some("install source-built binary".to_string()),
            )
        })?;

    std::fs::rename(&temp_target, replacement_target).map_err(|err| {
        Error::internal_io(
            format!(
                "rename {} to {} failed: {}",
                temp_target.display(),
                replacement_target.display(),
                err
            ),
            Some("install source-built binary".to_string()),
        )
    })?;

    sync_source_install_parent(parent)?;

    // Rename succeeded; the file is at its final path. Prevent the guard from
    // deleting it on drop.
    guard.into_owned();
    Ok(())
}

#[cfg(unix)]
fn sync_source_install_parent(parent: &Path) -> Result<()> {
    std::fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|e| {
            Error::internal_io(
                format!("sync directory {} failed: {}", parent.display(), e),
                Some("install source-built binary".to_string()),
            )
        })
}

#[cfg(not(unix))]
fn sync_source_install_parent(_parent: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn make_source_install_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let permissions = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(path, permissions).map_err(|e| {
        Error::internal_io(
            format!("chmod 0755 {} failed: {}", path.display(), e),
            Some("install source-built binary".to_string()),
        )
    })
}

#[cfg(not(unix))]
fn make_source_install_executable(path: &Path) -> Result<()> {
    let mut permissions = std::fs::metadata(path)
        .map_err(|e| {
            Error::internal_io(
                format!("read permissions for {} failed: {}", path.display(), e),
                Some("install source-built binary".to_string()),
            )
        })?
        .permissions();
    permissions.set_readonly(false);
    std::fs::set_permissions(path, permissions).map_err(|e| {
        Error::internal_io(
            format!("make {} writable failed: {}", path.display(), e),
            Some("install source-built binary".to_string()),
        )
    })
}

fn display_path(path: &Path) -> String {
    path.display().to_string()
}

use homeboy_engine_primitives::content_hash::sha256_file;

pub(crate) fn replacement_was_applied(replacement: &ReplacementEvidence) -> Result<bool> {
    Ok(sha256_file(&replacement.target)? == replacement.expected_sha256)
}

/// Read back the active binary version after a successful swap, retrying while
/// the read-back races the just-replaced binary. Returns the verification
/// result alongside the last observed binary info.
///
/// `read_active` reads the current active binary info (e.g. by exec'ing
/// `homeboy --version`); `sleep` waits between attempts. Both are injected so
/// this can be exercised without spawning processes or real delays in tests.
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_upgrade_with_retry<R, S>(
    method: InstallMethod,
    force: bool,
    previous_version: &str,
    previous_build_identity: Option<&str>,
    attempts: u32,
    delay: std::time::Duration,
    mut read_active: R,
    mut sleep: S,
) -> (bool, Option<ActiveBinaryInfo>)
where
    R: FnMut() -> Option<ActiveBinaryInfo>,
    S: FnMut(std::time::Duration),
{
    let attempts = attempts.max(1);
    let mut last_seen: Option<ActiveBinaryInfo> = None;

    for attempt in 0..attempts {
        let active_binary = read_active();
        let new_version = active_binary.as_ref().and_then(|info| info.version.clone());
        let new_build_identity = active_binary
            .as_ref()
            .and_then(|info| info.build_identity.clone());

        let success = upgrade_verification_result(
            method,
            force,
            previous_version,
            new_version.as_deref(),
            previous_build_identity,
            new_build_identity.as_deref(),
        );

        if success {
            return (true, active_binary);
        }

        // Hold onto the most informative read so the caller can still report a
        // version even if verification never flips to success.
        if active_binary
            .as_ref()
            .and_then(|info| info.version.as_deref())
            .is_some()
            || last_seen.is_none()
        {
            last_seen = active_binary;
        }

        if attempt + 1 < attempts {
            sleep(delay);
        }
    }

    (false, last_seen)
}

/// Build the error for a failed upgrade command.
///
/// A binary 404 previously named neither the asset URL it fetched nor the
/// target triple it looked for, so diagnosing one meant listing release assets
/// by hand (#11750). `selected_release` carries both, and is `None` only when
/// the failure did not come from a resolved release download.
fn upgrade_failure_error(
    method: InstallMethod,
    error_detail: &str,
    selected_release: Option<&SelectedRelease>,
) -> Error {
    let mut error = Error::internal_io(
        format!("{} upgrade failed: {}", method.as_str(), error_detail),
        Some("execute upgrade".to_string()),
    );
    error.message = format!(
        "{} upgrade failed: {}",
        method.as_str(),
        bounded_upgrade_cause(error_detail)
    );
    error.details["kind"] = serde_json::json!("upgrade_command_failed");
    error.details["phase"] = serde_json::json!("candidate_execution");
    error.details["cause"] = serde_json::json!(error.message);

    if method == InstallMethod::Binary && error_detail.contains("404") {
        error = error.with_hint("No release asset was found for this Homeboy version.");

        if let Some(release) = selected_release {
            error = error.with_hint(format!("Resolved release: {}", release.tag));
            match (release.target.as_deref(), release.asset_url()) {
                (Some(target), Some(url)) => {
                    error = error
                        .with_hint(format!("Target triple looked for: {target}"))
                        .with_hint(format!("Resolved asset URL: {url}"));
                }
                _ => {
                    error = error.with_hint(format!(
                        "The running target triple could not be determined ({}), so no asset name could be resolved.",
                        release_catalog::running_platform_description()
                    ));
                }
            }
        }

        error = error
            .with_hint("List which releases can install here with: homeboy upgrade --check")
            .with_hint(
                "Pin a release that has this target's asset with: homeboy upgrade --version <TAG>",
            )
            .with_hint("Try: homeboy upgrade --method source --source-path <PATH>");
    }

    error
}

/// Use the primary registration, not an attachment in the active project.
pub(super) fn registered_source_workspace() -> Result<Option<PathBuf>> {
    Ok(
        homeboy_core::component::inventory::registered_primary_by_id("homeboy")?
            .filter(|component| !component.local_path.trim().is_empty())
            .and_then(|component| find_homeboy_source_checkout(Path::new(&component.local_path))),
    )
}

fn source_default_branch(workspace: &Path) -> String {
    homeboy_core::git::default_branch_name(workspace).unwrap_or_else(|| "main".to_string())
}

pub(super) fn source_rebuild_notice(workspace: &Path) -> String {
    let branch = source_default_branch(workspace);
    let path = homeboy_engine_primitives::shell::shell_arg(&workspace.to_string_lossy());
    format!("Update the Homeboy checkout on its default branch ({branch}), then run: cargo install --locked --path {path}")
}

pub(crate) fn resolve_source_workspace(source_path: Option<&Path>) -> Result<PathBuf> {
    let mut candidates = Vec::new();

    if let Some(path) = source_path {
        candidates.push(path.to_path_buf());
    } else {
        if let Some(workspace) = registered_source_workspace()? {
            let branch = source_default_branch(&workspace);
            if homeboy_core::git::current_branch(&workspace).as_deref() != Some(branch.as_str()) {
                return Err(Error::validation_invalid_argument(
                    "source_path",
                    format!("Switch the registered Homeboy checkout to its default branch ({branch}) before upgrading"),
                    Some(workspace.display().to_string()),
                    None,
                )
                .with_hint(source_rebuild_notice(&workspace)));
            }
            return Ok(workspace);
        }
        if let Ok(current_dir) = std::env::current_dir() {
            candidates.push(current_dir);
        }

        if let Ok(exe_path) = std::env::current_exe() {
            if let Some(workspace_root) = workspace_from_exe_path(&exe_path) {
                candidates.push(workspace_root);
            }
        }
    }

    for candidate in candidates {
        if let Some(checkout) = find_homeboy_source_checkout(&candidate) {
            return Ok(checkout);
        }
    }

    let id = source_path
        .map(|path| path.to_string_lossy().to_string())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|path| path.to_string_lossy().to_string())
        });

    Err(Error::validation_invalid_argument(
        "source_path",
        "Could not find a Homeboy source workspace for source build",
        id,
        None,
    )
    .with_hint("Register the Homeboy checkout, run from it, or pass: homeboy upgrade --method source --source-path <PATH>"))
}

pub(crate) fn prepare_source_workspace_for_upgrade(
    workspace_root: &Path,
    explicit_source_path: bool,
) -> Result<Option<String>> {
    if !run_git_output(
        workspace_root,
        &["rev-parse", "--is-inside-work-tree"],
        "prepare source checkout",
    )?
    .status
    .success()
    {
        return Ok(None);
    }

    ensure_clean_source_workspace(workspace_root)?;
    // A caller-selected checkout is built as-is, as are detached checkouts
    // and branches without an upstream.
    if !explicit_source_path && source_checkout_has_upstream(workspace_root)? {
        // This uses the shared bounded fetch and fast-forward-only merge.
        pull_repo(workspace_root)?;
    }
    source_workspace_revision(workspace_root).map(Some)
}

fn source_checkout_has_upstream(workspace_root: &Path) -> Result<bool> {
    let branch = run_git_output(
        workspace_root,
        &["symbolic-ref", "--quiet", "HEAD"],
        "resolve source checkout branch",
    )?;
    if !branch.status.success() {
        return Ok(false);
    }
    // Read the configured tracking ref even if it has not been fetched yet
    // or was pruned. The update itself should report a missing remote ref.
    let branch = String::from_utf8_lossy(&branch.stdout);
    let upstream = run_git(
        workspace_root,
        &["for-each-ref", "--format=%(upstream)", branch.trim_end()],
        "resolve source checkout upstream",
    )?;
    Ok(!upstream.trim().is_empty())
}

fn ensure_clean_source_workspace(workspace_root: &Path) -> Result<()> {
    let status = run_git(
        workspace_root,
        &["status", "--porcelain"],
        "prepare source checkout",
    )?;
    if status.trim().is_empty() {
        return Ok(());
    }

    Err(Error::validation_invalid_argument(
        "source_path",
        "Source checkout has uncommitted changes; refusing to prepare upgrade workspace",
        Some(workspace_root.display().to_string()),
        None,
    )
    .with_hint("Commit, stash, or discard local changes before running source upgrade."))
}

fn source_workspace_revision(workspace_root: &Path) -> Result<String> {
    let output = run_git_output(
        workspace_root,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        "resolve source checkout revision",
    )?;
    let revision = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || revision.is_empty() {
        return Err(Error::validation_invalid_argument(
            "source_path",
            "Source checkout does not resolve HEAD to an immutable commit",
            Some(workspace_root.display().to_string()),
            None,
        ));
    }

    Ok(revision)
}

const SOURCE_GIT_UPDATE_GUARD: &str = r#"HOMEBOY_REAL_GIT="$(command -v git)"
HOMEBOY_GIT_GUARD_DIR="$(mktemp -d "${TMPDIR:-/tmp}/homeboy-git-guard.XXXXXX")"
cat > "$HOMEBOY_GIT_GUARD_DIR/git" <<'HOMEBOY_GIT_GUARD'
#!/bin/sh
# Homeboy has already prepared and recorded the revision to build. Skip Git
# updates in existing upgrade commands so they build that exact revision.
# `switch`/`checkout` are skipped too so an upgrade command that runs
# `git switch main` does not collide with another worktree that already has
# main checked out (#6987) — the source stays on its current ref.
for homeboy_git_arg in "$@"; do
  case "$homeboy_git_arg" in
    pull|fetch|reset|switch|checkout)
      echo "Skipping git $homeboy_git_arg for prepared source checkout"
      exit 0
      ;;
  esac
done
exec "$HOMEBOY_REAL_GIT" "$@"
HOMEBOY_GIT_GUARD
chmod 700 "$HOMEBOY_GIT_GUARD_DIR/git"
export HOMEBOY_REAL_GIT
PATH="$HOMEBOY_GIT_GUARD_DIR:$PATH"
export PATH"#;

fn source_upgrade_command_for_prepared_workspace(
    upgrade_command: &str,
    git_checkout: bool,
) -> String {
    if !git_checkout {
        return upgrade_command.to_string();
    }

    format!(
        "{SOURCE_GIT_UPDATE_GUARD}\n\n(\n{upgrade_command}\n)\nhomeboy_upgrade_status=$?\nrm -rf \"$HOMEBOY_GIT_GUARD_DIR\"\nexit $homeboy_upgrade_status"
    )
}

fn workspace_from_exe_path(exe_path: &Path) -> Option<PathBuf> {
    let parent = exe_path.parent()?;
    let build_dir = parent.file_name()?.to_string_lossy();
    if build_dir != "release" && build_dir != "debug" {
        return None;
    }
    let target_dir = parent.parent()?;
    if target_dir.file_name()?.to_string_lossy() != "target" {
        return None;
    }
    target_dir.parent().map(Path::to_path_buf)
}

fn is_homeboy_source_checkout(path: &Path) -> bool {
    let manifest = path.join("homeboy.json");
    let Ok(contents) = std::fs::read_to_string(manifest) else {
        return false;
    };

    let is_homeboy_manifest = serde_json::from_str::<serde_json::Value>(&contents)
        .ok()
        .and_then(|value| {
            value
                .get("id")
                .and_then(|id| id.as_str())
                .map(str::to_string)
        })
        .as_deref()
        == Some("homeboy");

    is_homeboy_manifest && is_homeboy_build_package(path)
}

fn is_homeboy_build_package(path: &Path) -> bool {
    let defaults = defaults::load_defaults();
    let Some(package_manifest) = defaults
        .version_candidates
        .iter()
        .map(|candidate| candidate.file.as_str())
        .find(|file| file.ends_with(".toml"))
    else {
        return false;
    };
    let Ok(contents) = std::fs::read_to_string(path.join(package_manifest)) else {
        return false;
    };

    toml::from_str::<toml::Value>(&contents)
        .ok()
        .and_then(|value| {
            value
                .get("package")
                .and_then(|package| package.get("name"))
                .and_then(|name| name.as_str())
                .map(str::to_string)
        })
        .as_deref()
        == Some("homeboy")
}

fn find_homeboy_source_checkout(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|candidate| is_homeboy_source_checkout(candidate))
        .map(Path::to_path_buf)
}

/// Resolve the Homeboy source checkout that produced the *running* binary,
/// using only the executable's own path — never the caller's working
/// directory.
///
/// A caller-cwd probe (`git merge-base` invoked with no `-C`) answers a
/// question the operator's shell position has no bearing on: which checkout
/// built this controller. A source build's executable always lives inside its
/// checkout (`<checkout>/target/{debug,release}/homeboy`), so walking the
/// executable path's own ancestors for the checkout marker resolves this
/// deterministically regardless of the invoking directory (#14736). Installs
/// with no local checkout (Homebrew, a bare binary download) correctly resolve
/// to `None` — there is no ancestry to compare against.
pub fn controller_source_checkout() -> Option<PathBuf> {
    let exe_path = std::env::current_exe().ok()?;
    controller_source_checkout_from(&exe_path)
}

/// [`controller_source_checkout`] against an explicit executable path, so the
/// exe-path-based resolution is testable without depending on the test
/// binary's own on-disk location.
fn controller_source_checkout_from(exe_path: &Path) -> Option<PathBuf> {
    let exe_path = exe_path
        .canonicalize()
        .unwrap_or_else(|_| exe_path.to_path_buf());
    find_homeboy_source_checkout(&exe_path)
}

fn active_binary_info() -> Result<Option<ActiveBinaryInfo>> {
    let exe_path = active_binary_path()?;
    active_binary_info_at(&exe_path)
}

fn active_binary_info_at(exe_path: &Path) -> Result<Option<ActiveBinaryInfo>> {
    let mut command = Command::new(exe_path);
    command.arg("--version");
    let output = command_output_with_timeout(
        &mut command,
        Duration::from_secs(5),
        "verify active binary version",
    )?;

    if !output.status.success() {
        return Ok(None);
    }

    Ok(Some(parse_cli_version_info(&String::from_utf8_lossy(
        &output.stdout,
    ))))
}

pub(crate) fn command_output_with_timeout(
    command: &mut Command,
    timeout: Duration,
    purpose: &str,
) -> Result<std::process::Output> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let program = PathBuf::from(command.get_program());

    let mut child = command
        .spawn()
        .map_err(|e| verify_active_binary_io_error(&program, e))?;
    let start = Instant::now();

    loop {
        if child
            .try_wait()
            .map_err(|e| verify_active_binary_io_error(&program, e))?
            .is_some()
        {
            return child
                .wait_with_output()
                .map_err(|e| verify_active_binary_io_error(&program, e));
        }

        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(verify_active_binary_io_error(
                &program,
                format!("{purpose} did not finish within {}s", timeout.as_secs()),
            ));
        }

        std::thread::sleep(Duration::from_millis(25));
    }
}

fn verify_active_binary_io_error(program: &Path, error: impl std::fmt::Display) -> Error {
    Error::internal_io(
        format!("{}: {error}", program.display()),
        Some("verify active binary version".to_string()),
    )
}

/// Verify the candidate the release installer placed in the isolated stage
/// before it is admitted or promoted over the live destination.
fn verify_staged_release_candidate(
    expected_version: &str,
    staged: &Path,
) -> Result<ActiveBinaryInfo> {
    if !staged.is_file() {
        return Err(staged_candidate_error(
            "release installer exited without staging a candidate",
            staged,
        ));
    }
    let info = active_binary_info_at(staged)?.ok_or_else(|| {
        staged_candidate_error(
            "staged release candidate did not report a verifiable version",
            staged,
        )
    })?;
    if info.version.as_deref() != Some(expected_version) {
        return Err(binary_swap_failure(
            expected_version,
            Some(staged),
            Some(&info),
        ));
    }
    run_verified_target_admission(staged)?;
    Ok(info)
}

fn staged_candidate_error(summary: &str, staged: &Path) -> Error {
    let mut error = Error::internal_unexpected(format!("{summary} at {}", staged.display()));
    error.details = serde_json::json!({
        "context": "verify staged release candidate",
        "staged_candidate": staged.display().to_string(),
    });
    error
}

/// The controller binary `homeboy upgrade` inspects and replaces: the binary
/// this process was invoked as (#17241). Reading the first `homeboy` on `PATH`
/// instead let a current runner slot earlier on `PATH` stand in for the
/// controller, so an older invoked binary concluded `controller_unchanged`.
///
/// A source build candidate (`<checkout>/target/{debug,release}/homeboy`) is
/// not an installed controller; it still addresses the `PATH` controller it is
/// bootstrapping over (#9371).
pub(crate) fn active_binary_path() -> Result<PathBuf> {
    let path_resolved = || resolve_binary_on_path().filter(|path| path.is_file());
    if let Some(path) = select_controller_binary(invoked_binary_path(), path_resolved) {
        return Ok(path);
    }

    std::env::current_exe()
        .map(replaced_executable_pathname)
        .map_err(|e| {
            Error::internal_io(
                e.to_string(),
                Some("get current executable path".to_string()),
            )
        })
}

/// Locate the controller executable on disk and verify that it is the exact
/// build the upgrade selected, not merely another binary with the same version.
pub fn verified_controller_binary(
    expected: &homeboy_core::build_identity::BuildIdentity,
) -> Result<Option<PathBuf>> {
    let path = std::path::absolute(active_binary_path()?).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("resolve controller executable path".into()),
        )
    })?;
    let identity = installed_target_build_identity_from_disk(&path)?;
    Ok(identity
        .filter(|actual| {
            homeboy_core::build_identity::same_build(&actual.display, &expected.display)
        })
        .map(|_| path))
}

/// The pathname this process was invoked as, captured once so it stays stable
/// after an upgrade replaces the running image.
fn invoked_binary_path() -> Option<PathBuf> {
    static INVOKED: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    INVOKED
        .get_or_init(|| {
            let exe = std::env::current_exe()
                .ok()
                .map(replaced_executable_pathname)?;
            invoked_path_from(
                std::env::args_os().next().as_deref(),
                &exe,
                std::env::current_dir().ok().as_deref(),
                resolve_binary_on_path,
            )
        })
        .clone()
}

/// Resolve `argv[0]` to the pathname that names the running image `exe`.
///
/// `argv[0]` keeps a symlinked install such as `~/.local/bin/homeboy`
/// addressable as itself: replacing it renames over the link instead of
/// rewriting the immutable slot it points into, while its identity is read
/// through the link. A bare command name was found through `PATH`, so the
/// `PATH` lookup recovers it. An `argv[0]` that does not resolve to the running
/// image falls back to the image itself.
pub(crate) fn invoked_path_from(
    argv0: Option<&std::ffi::OsStr>,
    exe: &Path,
    cwd: Option<&Path>,
    path_lookup: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let candidate = argv0.map(Path::new).and_then(|arg| {
        if arg.is_absolute() {
            Some(arg.to_path_buf())
        } else if arg.as_os_str().to_string_lossy().contains('/') {
            cwd.map(|cwd| cwd.join(arg))
        } else {
            path_lookup()
        }
    });
    Some(
        candidate
            .filter(|candidate| paths_identify_same_binary(candidate, exe))
            .unwrap_or_else(|| exe.to_path_buf()),
    )
}

/// Choose the invoked binary when it is an installed controller; otherwise
/// (a source build candidate, a test harness, an unknown image) keep the
/// `PATH` controller.
pub(crate) fn select_controller_binary(
    invoked: Option<PathBuf>,
    path_resolved: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    match invoked {
        Some(invoked) if is_installed_controller_binary(&invoked) => Some(invoked),
        invoked => path_resolved().or(invoked),
    }
}

fn is_installed_controller_binary(path: &Path) -> bool {
    let named_homeboy = path.file_name().is_some_and(|name| name == "homeboy");
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    named_homeboy
        && path.is_file()
        && workspace_from_exe_path(path).is_none()
        && workspace_from_exe_path(&resolved).is_none()
}

/// After an upgrade renames the new binary over the running one, Linux reports
/// the running image as `<path> (deleted)`. The pathname itself now holds the
/// installed binary, which is the one every post-install step must address.
fn replaced_executable_pathname(path: PathBuf) -> PathBuf {
    match path
        .to_str()
        .and_then(|path| path.strip_suffix(" (deleted)"))
    {
        Some(pathname) if !path.exists() => PathBuf::from(pathname),
        _ => path,
    }
}

/// Resolve the build identity of the *installed target* controller binary — the
/// one `active_binary_path` selects on PATH — rather than the in-process
/// candidate returned by `build_identity::current()`.
///
/// A source-built candidate that invokes *itself* must compare its source
/// against the installed binary it is trying to replace. Comparing against the
/// candidate's own identity always reports "same identity" and produces a no-op
/// upgrade (#9371). This queries the installed target's `--version` so the
/// source-upgrade decision evaluates the real replacement target.
///
/// Returns `None` when the installed target cannot be identified (missing binary,
/// unverifiable `--version`, or an identity string that does not parse), which
/// keeps the decision on the safe `IdentityUnavailable` path.
pub(crate) fn installed_target_build_identity(
) -> Result<Option<homeboy_core::build_identity::BuildIdentity>> {
    let target_path = active_binary_path()?;
    let candidate_path = std::env::current_exe().ok();

    // When the invoking binary *is* the installed target, the in-process
    // identity is authoritative and needs no re-exec. This also preserves the
    // normal installed-binary invocation contract unchanged.
    if let Some(candidate) = candidate_path.as_deref() {
        if paths_identify_same_binary(candidate, &target_path) {
            return Ok(Some(homeboy_core::build_identity::current()));
        }
    }

    installed_target_build_identity_from_disk(&target_path)
}

/// Execute the selected on-disk target so replacement at the current process's
/// pathname cannot be mistaken for the still-running process identity.
pub(crate) fn installed_target_build_identity_from_disk(
    target_path: &Path,
) -> Result<Option<homeboy_core::build_identity::BuildIdentity>> {
    let Some(info) = active_binary_info_at(target_path)? else {
        return Ok(None);
    };
    Ok(info
        .build_identity
        .as_deref()
        .and_then(homeboy_core::build_identity::parse))
}

/// Treat two paths as the same binary when they canonicalize to the same file.
/// Falls back to a raw comparison when canonicalization fails (e.g. a path that
/// no longer exists), which biases toward the safe "re-exec the target" branch.
fn paths_identify_same_binary(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

pub(crate) fn upgrade_verification_result(
    method: InstallMethod,
    force: bool,
    previous_version: &str,
    active_version: Option<&str>,
    previous_build_identity: Option<&str>,
    active_build_identity: Option<&str>,
) -> bool {
    let Some(active_version) = active_version else {
        return false;
    };

    if homeboy_core::build_identity::is_newer(active_version, previous_version) {
        return true;
    }

    if !force || active_version != previous_version {
        return false;
    }

    if method == InstallMethod::Source {
        match (previous_build_identity, active_build_identity) {
            (Some(previous), Some(active)) => active != previous,
            _ => true,
        }
    } else {
        true
    }
}

fn verify_source_install_with_retry<S>(
    built_binary: Option<&Path>,
    attempts: u32,
    delay: Duration,
    mut sleep: S,
) -> bool
where
    S: FnMut(Duration),
{
    let attempts = attempts.max(1);
    for attempt in 0..attempts {
        if source_install_matches_shell_resolved_binary(built_binary).unwrap_or(false) {
            return true;
        }

        if attempt + 1 < attempts {
            sleep(delay);
        }
    }

    false
}

fn source_install_matches_shell_resolved_binary(built_binary: Option<&Path>) -> Result<bool> {
    let Some(built_binary) = built_binary else {
        return Ok(false);
    };
    let active_binary = active_binary_path()?;

    source_install_matches_binary_path(built_binary, &active_binary)
}

fn source_install_matches_binary_path(built_binary: &Path, active_binary: &Path) -> Result<bool> {
    binary_files_match(built_binary, active_binary)
}

fn source_built_binary_path(cargo_target_dir: &Path) -> PathBuf {
    cargo_target_dir.join("release/homeboy")
}

fn binary_files_match(left: &Path, right: &Path) -> Result<bool> {
    let left_metadata = match std::fs::metadata(left) {
        Ok(metadata) => metadata,
        Err(_) => return Ok(false),
    };
    let right_metadata = match std::fs::metadata(right) {
        Ok(metadata) => metadata,
        Err(_) => return Ok(false),
    };
    if left_metadata.len() != right_metadata.len() {
        return Ok(false);
    }

    let left_contents = std::fs::read(left).map_err(|e| {
        Error::internal_io(
            e.to_string(),
            Some("verify source-built binary install".to_string()),
        )
    })?;
    let right_contents = std::fs::read(right).map_err(|e| {
        Error::internal_io(
            e.to_string(),
            Some("verify source-built binary install".to_string()),
        )
    })?;

    Ok(left_contents == right_contents)
}

fn parse_cli_version_info(output: &str) -> ActiveBinaryInfo {
    ActiveBinaryInfo {
        version: parse_cli_version_output(output),
        build_identity: parse_cli_build_identity_output(output),
    }
}

fn parse_cli_version_output(output: &str) -> Option<String> {
    let re = regex::Regex::new(r"(\d+\.\d+\.\d+)").ok()?;
    re.find(output).map(|m| m.as_str().to_string())
}

fn parse_cli_build_identity_output(output: &str) -> Option<String> {
    let identity = output.trim();
    if identity.is_empty() {
        None
    } else {
        Some(identity.to_string())
    }
}

#[cfg(test)]
mod tests;
