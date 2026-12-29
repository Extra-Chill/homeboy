//! Durable custody of a runner exec child (#16681).
//!
//! A runner exec child writes stdout and stderr to files under its job's
//! artifact directory, and a wrapper shell, which stays the workload's parent,
//! records the workload's exit status there. The child leads its own session,
//! so it outlives the daemon that spawned it.
//!
//! The daemon supervising a child holds the directory's custody lock. A daemon
//! that starts and finds a running runner exec job whose custody is free
//! re-adopts the child by PID and kernel start identity — it never spawns it
//! again — and terminalizes the job from the output files and exit record.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use homeboy_runner_contract::{RunnerResourceGuardLimits, RunnerResourceMetrics};
use serde_json::{json, Value};
use uuid::Uuid;

use super::runner_exec_driver::{AdoptedResourceGuard, RunnerChildIdentity};
use super::runner_exec_liveness::{self, ExecLiveness};
use crate::api_jobs::{JobHandle, JobStore, LocalChildStartDiscriminator, RunnerJobLiveOutput};
use crate::engine::command::{
    capture_file_tail, CommandCaptureMetadata, DEFAULT_CAPTURE_LIMIT_BYTES,
};
use crate::engine::temp::WorkloadScratch;
use crate::error::{Error, Result};
use crate::process::{
    process_identity_state_with_start_identity, ProcessIdentityState, ProcessStartIdentity,
};

/// Child stdout lines carrying structured progress, not command output.
pub const PROGRESS_LINE_PREFIX: &str = "HOMEBOY_RUNNER_PROGRESS ";
const STDOUT_FILE: &str = "stdout.log";
const STDERR_FILE: &str = "stderr.log";
const EXIT_FILE: &str = "exit.json";
const REDACTION_FILE: &str = "redaction.json";
const REDACTION_SCHEMA: &str = "homeboy/runner-exec-redaction/v1";
const SUPERVISION_FILE: &str = "supervision.json";
const CUSTODY_FILE: &str = "custody.lock";
const SCRATCH_FILE: &str = "scratch-path";
pub const SCRATCH_PURPOSE: &str = "runner exec";

/// Transfer the workload lease to custody before starting the child, so a
/// replacement daemon can release it after adopting the job.
pub fn attach_scratch(dir: &Path, scratch: WorkloadScratch) -> Result<()> {
    let scratch = scratch.into_lease()?;
    let path = dir.join(SCRATCH_FILE);
    fs::write(&path, scratch.display().to_string()).map_err(|error| {
        let _ = crate::engine::temp::release_scratch(&scratch.display().to_string());
        io_error(error, &path)
    })
}
const EXIT_SCHEMA: &str = "homeboy/runner-exec-exit/v1";
/// Bytes of each stream a live output read returns.
const LIVE_OUTPUT_TAIL_BYTES: usize = 16 * 1024;
const SUPERVISE_POLL: Duration = Duration::from_millis(100);
const CANCEL_GRACE: Duration = Duration::from_secs(5);
/// Runs the workload, then records its exit status where any daemon can read it.
const WRAPPER: &str = r#"exit_file=$1; shift; "$@"; status=$?; printf '{"schema":"homeboy/runner-exec-exit/v1","exit_code":%d}' "$status" > "$exit_file"; exit "$status""#;

/// Exclusive supervision of one runner exec job's child. Dropping it after the
/// job's outcome is captured removes the job's output files.
pub struct RunnerExecCustody {
    dir: PathBuf,
    lock: Option<File>,
}

impl RunnerExecCustody {
    /// Take custody before spawning the job's child.
    pub(crate) fn acquire(job_id: Uuid) -> Result<Self> {
        let dir = job_dir(job_id)?;
        fs::create_dir_all(&dir).map_err(|error| io_error(error, &dir))?;
        // The output files may hold secrets until the outcome is redacted.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                .map_err(|error| io_error(error, &dir))?;
        }
        Self::lock(dir)?.ok_or_else(|| {
            Error::internal_unexpected(format!(
                "runner exec job {job_id} is already supervised by another daemon"
            ))
        })
    }

    /// Custody of a job spawned under this model whose supervisor is gone.
    fn try_acquire(job_id: Uuid) -> Result<Option<Self>> {
        let dir = job_dir(job_id)?;
        if !dir.join(STDOUT_FILE).exists() {
            return Ok(None);
        }
        Self::lock(dir)
    }

    fn lock(dir: PathBuf) -> Result<Option<Self>> {
        let path = dir.join(CUSTODY_FILE);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| io_error(error, &path))?;
        Ok(
            super::try_lock_file_exclusive(&file, "runner exec custody")?.then_some(Self {
                dir,
                lock: Some(file),
            }),
        )
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Release supervision without tearing down files or scratch for a child
    /// whose exit has not been confirmed.
    pub(crate) fn abandon(mut self) {
        self.lock = None;
    }
}

impl Drop for RunnerExecCustody {
    fn drop(&mut self) {
        if self.lock.is_some() {
            if let (Some(job_id), Ok(path)) = (
                self.dir.file_name().and_then(|id| id.to_str()),
                fs::read_to_string(self.dir.join(SCRATCH_FILE)),
            ) {
                WorkloadScratch::release_owned(Path::new(&path), job_id, SCRATCH_PURPOSE);
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn job_dir(job_id: Uuid) -> Result<PathBuf> {
    super::step_job::step_job_dir(&job_id.to_string())
}

/// A command that runs `argv` with output to `dir`'s files and its exit status
/// recorded there, leading its own session so it survives the daemon. The
/// caller sets cwd and environment.
pub fn command(dir: &Path, argv: &[String]) -> Result<Command> {
    let open = |name: &str| {
        let path = dir.join(name);
        File::create(&path).map_err(|error| io_error(error, &path))
    };
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(WRAPPER)
        .arg("homeboy-runner-exec")
        .arg(dir.join(EXIT_FILE))
        .args(argv)
        .stdin(Stdio::null())
        .stdout(open(STDOUT_FILE)?)
        .stderr(open(STDERR_FILE)?);
    crate::process::detach_from_caller_session(&mut command);
    Ok(command)
}

/// Spawn a [`command`], capturing the child's identity while it is unreaped.
pub fn spawn(command: &mut Command) -> io::Result<(Child, RunnerChildIdentity)> {
    let child = command.spawn()?;
    let pid = child.id();
    let identity = RunnerChildIdentity::capture(pid, Some(pid));
    Ok((child, identity))
}

/// Durable stderr file, available for incremental attached output observation.
pub fn stderr_path(dir: &Path) -> PathBuf {
    dir.join(STDERR_FILE)
}

pub fn stdout_path(dir: &Path) -> PathBuf {
    dir.join(STDOUT_FILE)
}

/// Record what a recovering daemon must redact from the output. Secret values
/// never reach disk: only each value's byte length and SHA-256 digest are
/// written, and recovery redacts every output span whose digest matches.
pub fn write_redaction_values(dir: &Path, values: &[String]) -> Result<()> {
    let path = dir.join(REDACTION_FILE);
    let mut digests = values
        .iter()
        .filter(|value| !value.is_empty())
        .map(|value| SecretDigest {
            len: value.len(),
            sha256: sha256_hex(value.as_bytes()),
        })
        .collect::<Vec<_>>();
    digests.sort_by(|a, b| b.len.cmp(&a.len).then_with(|| a.sha256.cmp(&b.sha256)));
    digests.dedup();
    let bytes = serde_json::to_vec(&json!({ "schema": REDACTION_SCHEMA, "secrets": digests }))
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    fs::write(&path, bytes).map_err(|error| io_error(error, &path))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedSupervision {
    stall_timeout_seconds: u64,
    resource_guard: SavedResourceGuard,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum SavedResourceGuard {
    Disabled,
    Limits(RunnerResourceGuardLimits),
}

/// Save the effective policy before spawn. Zero explicitly disables the stall timeout.
pub fn write_supervision_policy(
    dir: &Path,
    stall_timeout_seconds: u64,
    limits: Option<&RunnerResourceGuardLimits>,
) -> Result<()> {
    let path = dir.join(SUPERVISION_FILE);
    let record = SavedSupervision {
        stall_timeout_seconds,
        resource_guard: limits
            .cloned()
            .map_or(SavedResourceGuard::Disabled, SavedResourceGuard::Limits),
    };
    let bytes = serde_json::to_vec(&record)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    fs::write(&path, bytes).map_err(|error| io_error(error, &path))
}

fn read_supervision_policy(dir: &Path) -> Option<SavedSupervision> {
    serde_json::from_slice(&fs::read(dir.join(SUPERVISION_FILE)).ok()?).ok()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SecretDigest {
    len: usize,
    sha256: String,
}

use homeboy_engine_primitives::content_hash::sha256_hex;

fn read_redaction_digests(dir: &Path) -> Option<Vec<SecretDigest>> {
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join(REDACTION_FILE)).ok()?).ok()?;
    if record["schema"] != REDACTION_SCHEMA {
        return None;
    }
    serde_json::from_value(record["secrets"].clone()).ok()
}

/// Secret masking for live events, using the same record as recovered results.
/// No record means no output can safely be published. Apply the general
/// redaction policy after masking secrets in the decoded text.
pub fn output_secret_mask(dir: &Path) -> Option<impl Fn(&str) -> String + use<>> {
    let secrets = read_redaction_digests(dir)?;
    let policy = crate::redaction::RedactionPolicy::default();
    Some(move |text: &str| redact_digests(text, &secrets, policy.replacement()))
}

/// Replace every span of `text` whose SHA-256 matches a recorded secret,
/// longest secret first.
fn redact_digests(text: &str, digests: &[SecretDigest], replacement: &str) -> String {
    if digests.is_empty() {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut redacted = String::with_capacity(text.len());
    let mut index = 0;
    'scan: while index < bytes.len() {
        for digest in digests {
            let end = index + digest.len;
            if end <= bytes.len()
                && text.is_char_boundary(end)
                && sha256_hex(&bytes[index..end]) == digest.sha256
            {
                redacted.push_str(replacement);
                index = end;
                continue 'scan;
            }
        }
        let ch = text[index..]
            .chars()
            .next()
            .expect("index is a char boundary");
        redacted.push(ch);
        index += ch.len_utf8();
    }
    redacted
}

/// Raw bounded stdout and stderr with their capture metadata.
pub fn read_output(dir: &Path) -> Result<(Vec<u8>, Vec<u8>, CommandCaptureMetadata)> {
    let read = |name: &str| {
        let path = dir.join(name);
        capture_file_tail(&path, DEFAULT_CAPTURE_LIMIT_BYTES)
            .map_err(|error| io_error(error, &path))
    };
    let (stdout, stdout_capture) = read(STDOUT_FILE)?;
    let (stderr, stderr_capture) = read(STDERR_FILE)?;
    Ok((
        stdout,
        stderr,
        CommandCaptureMetadata {
            stdout: stdout_capture,
            stderr: stderr_capture,
        },
    ))
}

fn recorded_exit_code(dir: &Path) -> Option<i32> {
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join(EXIT_FILE)).ok()?).ok()?;
    (record["schema"] == EXIT_SCHEMA)
        .then(|| record["exit_code"].as_i64())
        .flatten()
        .and_then(|code| i32::try_from(code).ok())
}

/// Re-adopt every running runner exec child whose supervising daemon is gone.
pub(crate) fn recover_runner_exec_jobs(store: &JobStore) -> Result<()> {
    for (job_id, pid, identity) in store.foreign_runner_exec_children() {
        let cause = match RunnerExecCustody::try_acquire(job_id) {
            Ok(Some(custody)) => match store.adopt_runner_exec_job(job_id) {
                Ok(liveness) => {
                    let store = store.clone();
                    std::thread::spawn(move || {
                        let _cpu = crate::daemon::self_report::ThreadGroup::Jobs.enter();
                        // Held until the supervisor returns or unwinds.
                        let _liveness = liveness;
                        supervise_adopted(&store, job_id, pid, identity, custody)
                    });
                    continue;
                }
                Err(error) => {
                    custody.abandon();
                    error.message
                }
            },
            Ok(None) => "runner exec output or exclusive supervision is unavailable".to_string(),
            Err(error) => error.message,
        };
        store.fail_with_data(
            job_id,
            format!("runner exec cannot continue after daemon restart: {cause}"),
            Some(serde_json::json!({"reason": "runner_exec_readoption_failed", "cause": cause})),
        )?;
    }
    Ok(())
}

/// Supervise a child this daemon did not spawn and cannot reap.
fn supervise_adopted(
    store: &JobStore,
    job_id: Uuid,
    pid: u32,
    identity: ProcessStartIdentity,
    custody: RunnerExecCustody,
) {
    let adopted_at = Instant::now();
    let job = store.handle(job_id);
    let policy = read_supervision_policy(custody.dir());
    if policy.is_none() {
        let _ = job.progress(json!({
            "phase": "runner_exec_supervision_policy_unavailable",
            "message": "Saved stall timeout and resource limits are missing or unreadable; neither protection resumed. Existing kernel cgroup limits still apply, if present.",
        }));
    }
    let stall_timeout = policy.as_ref().and_then(|policy| {
        crate::server::HeartbeatOnlyStallPolicy {
            timeout_seconds: policy.stall_timeout_seconds,
        }
        .timeout()
    });
    let liveness = stall_timeout.map(|_| {
        let mut liveness = ExecLiveness::new(adopted_at);
        let discriminator = LocalChildStartDiscriminator::from(identity.clone());
        liveness.record_child(pid, Some(pid), format!("{discriminator:?}"));
        Arc::new(Mutex::new(liveness))
    });
    // Recover by job identity, not by the PID's current cgroup (PID reuse
    // must never grant custody of another job's processes).
    let cgroup = crate::job_cgroup::JobCgroup::for_job(&job_id.to_string())
        .ok()
        .flatten()
        .map(Arc::new);
    let elapsed = store.get(job_id).ok().and_then(|job| job.started_at_ms);
    let elapsed = Duration::from_millis(elapsed.map_or(0, |start| {
        crate::api_jobs::timestamp_ms().saturating_sub(start)
    }));
    let progress_job = job.clone();
    let progress_liveness = liveness.clone();
    let driver = super::runner_exec_driver::active_driver();
    let mut output = driver.follow_adopted_output(
        custody.dir(),
        pid,
        elapsed,
        cgroup.clone(),
        Arc::new(move |data| {
            if let Some(liveness) = &progress_liveness {
                liveness
                    .lock()
                    .expect("runner exec liveness lock")
                    .observe(&data, Instant::now());
            }
            progress_job.progress(data).map(|_| ())
        }),
    );
    let root_state = || process_identity_state_with_start_identity(pid, None, Some(&identity));
    let mut limits = policy.and_then(|policy| match policy.resource_guard {
        SavedResourceGuard::Disabled => None,
        SavedResourceGuard::Limits(limits) => Some(limits),
    });
    let mut guard: Option<Box<dyn AdoptedResourceGuard>> = None;
    let stop = loop {
        match root_state() {
            ProcessIdentityState::Dead | ProcessIdentityState::IdentityMismatch => break None,
            ProcessIdentityState::Live
                if super::replacement_stop::cancellation_actionable(&job) =>
            {
                let _ = crate::process::terminate_isolated_process_group(pid, CANCEL_GRACE);
                if matches!(
                    root_state(),
                    ProcessIdentityState::Live | ProcessIdentityState::Unverifiable
                ) {
                    custody.abandon();
                }
                return;
            }
            ProcessIdentityState::Live => {
                if let Some(poll) = &mut output {
                    poll(false);
                }
                if let Some(limits) = limits.take() {
                    guard = driver.resume_resource_guard(pid, cgroup.clone(), limits);
                }
                if guard.as_ref().is_some_and(|guard| guard.violated()) {
                    break Some(AdoptedStop::Guard);
                }
                if let Some((timeout, evidence)) =
                    stall_timeout
                        .zip(liveness.as_ref())
                        .and_then(|(timeout, liveness)| {
                            liveness
                                .lock()
                                .expect("runner exec liveness lock")
                                .stall_evidence(timeout)
                                .map(|evidence| (timeout, evidence))
                        })
                {
                    runner_exec_liveness::cancellation_requested(&job, &evidence);
                    break Some(AdoptedStop::Stall { timeout, evidence });
                }
                std::thread::sleep(SUPERVISE_POLL);
            }
            ProcessIdentityState::Unverifiable => std::thread::sleep(SUPERVISE_POLL),
        }
    };
    // A just-exited wrapper's PID/PGID may already belong to unrelated work.
    // The cgroup below is keyed by job ID and does not depend on the PID.
    let stopped = stop.as_ref().map(|_| match root_state() {
        ProcessIdentityState::Live => {
            crate::process::terminate_isolated_process_group(pid, CANCEL_GRACE).map(|_| ())
        }
        ProcessIdentityState::Dead | ProcessIdentityState::IdentityMismatch => Ok(()),
        ProcessIdentityState::Unverifiable => Err(Error::internal_unexpected(
            "cannot verify runner child identity before stopping it",
        )),
    });
    let metrics = guard.map(|guard| guard.finish(elapsed.saturating_add(adopted_at.elapsed())));
    let cgroup_stop = cgroup
        .as_deref()
        .map_or(Ok(()), |cgroup| stop_adopted_cgroup(cgroup, custody.dir()));
    if let Some(poll) = &mut output {
        poll(true);
    }
    if let Some(stopped) = stopped {
        let confirmed = stopped.and(cgroup_stop).and_then(|()| match root_state() {
            ProcessIdentityState::Dead | ProcessIdentityState::IdentityMismatch => Ok(()),
            _ => Err(Error::internal_unexpected(
                "runner child exit could not be confirmed",
            )),
        });
        if let Err(error) = confirmed {
            if let Some(AdoptedStop::Stall { evidence, .. }) = &stop {
                runner_exec_liveness::reap_unconfirmed(&job, evidence, error);
            }
            custody.abandon();
            return;
        }
    }
    if let Some(AdoptedStop::Stall { timeout, evidence }) = stop {
        if runner_exec_liveness::reap_confirmed(
            &job,
            &evidence,
            recorded_exit_code(custody.dir()).unwrap_or(1),
        )
        .is_ok()
        {
            let _ = store.cancel(
                job_id,
                runner_exec_liveness::heartbeat_only_stall_reason(timeout),
            );
        }
        return;
    }
    let _ = terminalize(store, &job, custody.dir(), metrics);
}

fn stop_adopted_cgroup(cgroup: &crate::job_cgroup::JobCgroup, dir: &Path) -> Result<()> {
    let evidence = cgroup.stop_with_evidence().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("stop runner job cgroup".to_string()),
        )
    })?;
    if let Some(message) = evidence {
        use std::io::Write;
        if let Ok(mut stderr) = OpenOptions::new().append(true).open(stderr_path(dir)) {
            let _ = writeln!(stderr, "\n{message}");
        }
    }
    Ok(())
}

enum AdoptedStop {
    Stall { timeout: Duration, evidence: Value },
    Guard,
}

fn terminalize(
    store: &JobStore,
    job: &JobHandle,
    dir: &Path,
    metrics: Option<RunnerResourceMetrics>,
) -> Result<()> {
    let job_id = job.job_id();
    if job.is_terminal() {
        return Ok(());
    }
    let fail = |message: &str, reason: &str| {
        store
            .fail_with_data(job_id, message, Some(json!({ "reason": reason })))
            .map(|_| ())
    };
    let guard_violation = metrics
        .as_ref()
        .and_then(|metrics| metrics.guard_violation.as_ref());
    // A guard stop can kill the wrapper before it writes an exit record.
    let Some(exit_code) = recorded_exit_code(dir).or_else(|| guard_violation.map(|_| 1)) else {
        return fail(
            "runner exec child exited while no daemon supervised it and left no exit record",
            "runner_exec_exit_unrecorded",
        );
    };
    let output = read_redaction_digests(dir).map(|secrets| {
        let (stdout, stderr, capture) = read_output(dir)?;
        Ok((
            redact_output(&stdout, &secrets),
            redact_output(&stderr, &secrets),
            capture,
        ))
    });
    let (stdout, stderr, capture) = match output {
        Some(Ok((stdout, stderr, capture))) => (stdout, stderr, Some(capture)),
        // Keep the violation even when output cannot safely be published.
        _ if guard_violation.is_some() => (String::new(), String::new(), None),
        Some(Err(error)) => return Err(error),
        None => {
            return fail(
                "runner exec output cannot be redacted: its redaction record is missing",
                "runner_exec_redaction_unrecorded",
            );
        }
    };
    if !stdout.is_empty() {
        job.stdout(stdout.clone())?;
    }
    if !stderr.is_empty() {
        job.stderr(stderr.clone())?;
    }
    let mut result = json!({
        "exit_code": exit_code,
        "stdout": stdout,
        "stderr": stderr,
        "capture": capture,
        "recovery": "runner_exec_child_readopted",
    });
    if let Some(violation) = guard_violation {
        result["metrics"] = json!(metrics);
        job.result(result)?;
        store.fail(job_id, violation.operator_message())?;
    } else if exit_code == 0 {
        store.complete(job_id, Some(result))?;
    } else {
        job.result(result)?;
        store.fail_with_data(
            job_id,
            format!("runner exec child exited with status {exit_code}"),
            Some(json!({ "reason": "runner_exec_exit_nonzero", "exit_code": exit_code })),
        )?;
    }
    Ok(())
}

/// Command output as a reader may see it: progress protocol lines removed and
/// every recorded secret and policy-matched value redacted.
fn redact_output(bytes: &[u8], secrets: &[SecretDigest]) -> String {
    let policy = crate::redaction::RedactionPolicy::default();
    let text = String::from_utf8_lossy(bytes)
        .split_inclusive('\n')
        .filter(|line| !line.starts_with(PROGRESS_LINE_PREFIX))
        .collect::<String>();
    policy.redact_string(&redact_digests(&text, secrets, policy.replacement()))
}

/// The redacted output tail of a runner exec job whose child is still
/// supervised. A finished job's custody removes these files and its output
/// lives in its result event instead, so `None` means there is no live output:
/// the job never spawned here, it already finished, or its redaction record is
/// missing and the output cannot be shown safely.
pub fn live_output(job_id: Uuid) -> Option<RunnerJobLiveOutput> {
    let dir = job_dir(job_id).ok()?;
    if !dir.join(STDOUT_FILE).exists() {
        return None;
    }
    let secrets = read_redaction_digests(&dir)?;
    let read = |name: &str| -> Option<String> {
        let (bytes, capture) = capture_file_tail(&dir.join(name), LIVE_OUTPUT_TAIL_BYTES).ok()?;
        // A cut tail may start inside a line, and so inside a secret whose
        // digest no longer matches; drop that partial line.
        let bytes = if capture.truncated {
            bytes
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(&[][..], |newline| &bytes[newline + 1..])
        } else {
            &bytes[..]
        };
        Some(redact_output(bytes, &secrets))
    };
    Some(RunnerJobLiveOutput {
        stdout: read(STDOUT_FILE)?,
        stderr: read(STDERR_FILE)?,
    })
}

fn io_error(error: io::Error, path: &Path) -> Error {
    Error::internal_io(error.to_string(), Some(path.display().to_string()))
}

#[cfg(test)]
mod redaction_tests {
    use super::*;

    #[test]
    fn redaction_record_holds_no_secret_value_and_still_redacts() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = ["s3cret".to_string(), "tok-é-long".to_string()];
        write_redaction_values(dir.path(), &secrets).unwrap();
        let on_disk = fs::read_to_string(dir.path().join(REDACTION_FILE)).unwrap();
        for secret in &secrets {
            assert!(
                !on_disk.contains(secret.as_str()),
                "secret value reached disk"
            );
        }
        let digests = read_redaction_digests(dir.path()).unwrap();
        assert_eq!(
            redact_digests("a s3cret b tok-é-long c s3cre", &digests, "[R]"),
            "a [R] b [R] c s3cre"
        );
    }

    #[test]
    fn live_output_is_redacted_while_supervised_and_gone_after_custody() {
        crate::test_support::with_isolated_home(|_| {
            let job_id = Uuid::new_v4();
            assert_eq!(live_output(job_id), None);

            let custody = RunnerExecCustody::acquire(job_id).unwrap();
            write_redaction_values(custody.dir(), &["s3cret".to_string()]).unwrap();
            fs::write(
                stdout_path(custody.dir()),
                format!("building\ntoken=s3cret\n{PROGRESS_LINE_PREFIX}{{}}\n"),
            )
            .unwrap();
            fs::write(stderr_path(custody.dir()), "warn\n").unwrap();

            let live = live_output(job_id).expect("supervised output is live");
            assert!(live.stdout.contains("building"));
            assert!(!live.stdout.contains("s3cret"));
            assert!(!live.stdout.contains(PROGRESS_LINE_PREFIX));
            assert_eq!(live.stderr, "warn\n");

            drop(custody);
            assert_eq!(live_output(job_id), None);
        });
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::api_jobs::{DaemonScope, JobEventKind, JobStatus};
    use crate::test_support::with_isolated_home;
    use std::time::Instant;

    fn scope(name: &str) -> DaemonScope {
        DaemonScope::from_state_dir(Path::new(&format!("/state/controllers/{name}")))
    }

    /// A child spawned the way the daemon spawns it, by a daemon that then
    /// died: its custody is released and its store handle is gone.
    fn spawn_then_lose_daemon(path: &Path, script: &str) -> (Uuid, Child) {
        spawn_then_lose_scoped_daemon(path, script, Some(scope("own")), None)
    }

    fn spawn_then_lose_scoped_daemon(
        path: &Path,
        script: &str,
        daemon_scope: Option<DaemonScope>,
        stall_timeout_seconds: Option<u64>,
    ) -> (Uuid, Child) {
        let store = JobStore::open_without_reconciliation(path)
            .unwrap()
            .with_daemon_lease("dead-daemon".to_string());
        let store = match daemon_scope {
            Some(daemon_scope) => store.with_daemon_scope(daemon_scope),
            None => store,
        };
        let job = store.create("runner.exec");
        store
            .reserve_local_child_at_with_runner_capacity(
                job.id,
                crate::api_jobs::timestamp_ms(),
                None,
            )
            .unwrap();
        let custody = RunnerExecCustody::acquire(job.id).unwrap();
        write_redaction_values(custody.dir(), &["s3cret".to_string()]).unwrap();
        if let Some(timeout) = stall_timeout_seconds {
            write_supervision_policy(custody.dir(), timeout, None).unwrap();
        }
        let argv = ["/bin/sh", "-c", script].map(String::from);
        let (child, identity) = spawn(&mut command(custody.dir(), &argv).unwrap()).unwrap();
        store
            .start_with_reserved_child_identity(
                job.id,
                identity.pid,
                identity.process_group_id,
                identity.start_identity.unwrap().into(),
            )
            .unwrap();
        custody.abandon();
        (job.id, child)
    }

    /// The same daemon scope restarted in place: a new lease, the same scope.
    fn restarted_daemon(path: &Path) -> JobStore {
        JobStore::open_without_reconciliation(path)
            .unwrap()
            .with_daemon_lease("restarted-daemon".to_string())
            .with_daemon_scope(scope("own"))
    }

    fn wait_terminal(store: &JobStore, job_id: Uuid) -> crate::api_jobs::Job {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let job = store.get(job_id).unwrap();
            if job.status.is_terminal() {
                return job;
            }
            assert!(Instant::now() < deadline, "job never terminalized");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn result(store: &JobStore, job_id: Uuid) -> serde_json::Value {
        store
            .events(job_id)
            .unwrap()
            .into_iter()
            .rev()
            .find(|event| event.kind == JobEventKind::Result)
            .and_then(|event| event.data)
            .expect("result event")
    }

    #[test]
    fn a_re_adopted_child_that_stalls_is_cancelled_with_the_same_evidence() {
        with_isolated_home(|home| {
            let path = home.path().join("jobs.sqlite");
            let (job_id, child) =
                spawn_then_lose_scoped_daemon(&path, "exec sleep 60", Some(scope("own")), Some(1));
            let mut child = crate::child_reaper::ReapingChild::from(child);
            let store = restarted_daemon(&path);
            recover_runner_exec_jobs(&store).unwrap();
            assert_eq!(wait_terminal(&store, job_id).status, JobStatus::Cancelled);
            assert!(!child.wait().unwrap().success());
            let events = store.events(job_id).unwrap();
            let stall = |phase: &str| {
                events
                    .iter()
                    .enumerate()
                    .find_map(|(i, event)| {
                        let data = event.data.as_ref()?;
                        (data["phase"] == phase).then_some((i, data))
                    })
                    .expect("stall event")
            };
            let (selected, request) = stall("heartbeat_only_stall_cancellation_requested");
            let (confirmed, reap) = stall("heartbeat_only_stall_reap_confirmed");
            assert!(selected < confirmed);
            assert_eq!(request["evidence"], reap["evidence"]);
            assert_eq!(
                request["evidence"]["classification"],
                "heartbeat_only_stall"
            );
            assert_eq!(request["evidence"]["timeout_ms"], 1000);
            assert_eq!(request["evidence"]["child"]["pid"], child.id());
            assert_eq!(reap["reap"]["confirmed"], true);
            let reason = runner_exec_liveness::heartbeat_only_stall_reason(Duration::from_secs(1));
            assert!(events
                .iter()
                .any(|event| event.message.as_deref() == Some(&reason)));
        });
    }

    #[test]
    fn a_re_adopted_child_without_saved_limits_says_so_and_keeps_running() {
        with_isolated_home(|home| {
            let path = home.path().join("jobs.sqlite");
            let release = home.path().join("release");
            let script = format!(
                "while [ -d '{}' ] && [ ! -f '{}' ]; do sleep 0.05; done",
                home.path().display(),
                release.display()
            );
            let (job_id, child) = spawn_then_lose_daemon(&path, &script);
            let mut child = crate::child_reaper::ReapingChild::from(child);
            let store = restarted_daemon(&path);
            recover_runner_exec_jobs(&store).unwrap();
            let notices = || {
                store
                    .events(job_id)
                    .unwrap()
                    .iter()
                    .filter(|event| {
                        event.data.as_ref().is_some_and(|data| {
                            data["phase"] == "runner_exec_supervision_policy_unavailable"
                        })
                    })
                    .count()
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            while notices() == 0 {
                assert!(Instant::now() < deadline, "missing supervision notice");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(store.get(job_id).unwrap().status, JobStatus::Running);
            assert!(child.try_wait().unwrap().is_none());
            fs::write(release, "").unwrap();
            assert!(child.wait().unwrap().success());
            assert_eq!(wait_terminal(&store, job_id).status, JobStatus::Succeeded);
            assert_eq!(notices(), 1);
        });
    }

    #[test]
    fn restart_mid_run_re_adopts_the_child_without_a_second_spawn() {
        with_isolated_home(|home| {
            let path = home.path().join("jobs.sqlite");
            let counter = home.path().join("spawns");
            let release = home.path().join("release");
            let script = format!(
                "echo spawn >> '{}'; echo 'out s3cret'; \
                 while [ -d '{}' ] && [ ! -f '{}' ]; do sleep 0.05; done; echo err >&2; exit 3",
                counter.display(),
                home.path().display(),
                release.display()
            );
            let (job_id, child) = spawn_then_lose_daemon(&path, &script);
            let mut child = crate::child_reaper::ReapingChild::from(child);
            let store = restarted_daemon(&path);
            recover_runner_exec_jobs(&store).unwrap();
            let running = store.get(job_id).unwrap();
            assert_eq!(running.status, JobStatus::Running);
            assert_eq!(running.daemon_lease_id.as_deref(), Some("restarted-daemon"));
            assert!(store.active_runner_jobs()[0].re_adoptable);
            let evidence = store.active_daemon_job_recovery_evidence(Some("restarted-daemon"));
            assert_eq!(evidence.len(), 1);
            assert_eq!(evidence[0].job_id, job_id);
            assert_eq!(
                evidence[0].disposition,
                crate::api_jobs::DaemonActiveJobRecoveryDisposition::ChildAdoption,
            );
            assert!(!evidence[0].disposition.blocks_daemon_replacement());
            assert!(child.try_wait().unwrap().is_none());
            // The supervisor reads the redaction record only after the child
            // exits and before it settles the job. As a FIFO, that read holds
            // it in exactly that window until this test writes the record.
            let redaction = job_dir(job_id).unwrap().join(REDACTION_FILE);
            let record = fs::read(&redaction).unwrap();
            fs::remove_file(&redaction).unwrap();
            assert!(Command::new("mkfifo")
                .arg(&redaction)
                .status()
                .unwrap()
                .success());
            fs::write(release, "").unwrap();
            // The child's real parent is gone with the daemon; reap it as init would.
            child.wait().unwrap();
            // Opening the write end returns once the supervisor is reading.
            let mut held = OpenOptions::new().write(true).open(&redaction).unwrap();
            store.reconcile_dead_local_children().unwrap();
            assert_eq!(
                store.get(job_id).unwrap().status,
                JobStatus::Running,
                "the supervisor still owns the exited child's result (#21039)"
            );
            io::Write::write_all(&mut held, &record).unwrap();
            drop(held);
            let job = wait_terminal(&store, job_id);

            assert_eq!(job.status, JobStatus::Failed);
            let result = result(&store, job_id);
            assert_eq!(result["exit_code"], 3);
            assert_eq!(
                result["stdout"],
                format!(
                    "out {}\n",
                    crate::redaction::RedactionPolicy::default().replacement()
                )
            );
            assert_eq!(result["stderr"], "err\n");
            assert_eq!(
                std::fs::read_to_string(&counter).unwrap().lines().count(),
                1,
                "re-adoption must not spawn the child again"
            );
            // Terminal status is persisted before the supervisor returns and
            // drops custody. Wait for that asynchronous cleanup as well, rather
            // than racing the supervisor immediately after observing status.
            let custody_dir = job_dir(job_id).unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while custody_dir.exists() {
                assert!(Instant::now() < deadline, "custody files are released");
                std::thread::sleep(Duration::from_millis(20));
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancelling_a_re_adopted_job_stops_its_process_tree() {
        with_isolated_home(|home| {
            let path = home.path().join("jobs.sqlite");
            let grandchild = home.path().join("grandchild");
            let script = format!("sleep 60 & echo $! > {}; wait", grandchild.display());
            let (job_id, mut child) = spawn_then_lose_daemon(&path, &script);
            let store = restarted_daemon(&path);
            let reaper = std::thread::spawn(move || child.wait());
            recover_runner_exec_jobs(&store).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            let grandchild_pid = loop {
                if let Some(pid) = std::fs::read_to_string(&grandchild)
                    .ok()
                    .and_then(|pid| pid.trim().parse::<u32>().ok())
                {
                    break pid;
                }
                assert!(Instant::now() < deadline, "grandchild never started");
                std::thread::sleep(Duration::from_millis(20));
            };

            store.cancel(job_id, "operator cancelled").unwrap();
            reaper.join().unwrap().unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while crate::process::linux_process_starttime_ticks(grandchild_pid)
                .unwrap()
                .is_some()
                && !std::fs::read_to_string(format!("/proc/{grandchild_pid}/stat"))
                    .unwrap_or_default()
                    .contains(") Z ")
            {
                assert!(
                    Instant::now() < deadline,
                    "grandchild survived cancellation"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(store.get(job_id).unwrap().status, JobStatus::Cancelled);
        });
    }

    #[test]
    fn a_child_that_exited_while_no_daemon_ran_gets_its_recorded_status() {
        with_isolated_home(|home| {
            let path = home.path().join("jobs.sqlite");
            let (recorded, mut child) = spawn_then_lose_daemon(&path, "echo done");
            child.wait().unwrap();
            let (unrecorded, mut child) = spawn_then_lose_daemon(&path, "true");
            child.wait().unwrap();
            fs::remove_file(job_dir(unrecorded).unwrap().join(EXIT_FILE)).unwrap();
            let (unsettled, mut child) = spawn_then_lose_daemon(&path, "true");
            child.wait().unwrap();
            let unreadable = job_dir(unsettled).unwrap().join(STDERR_FILE);
            fs::remove_file(&unreadable).unwrap();
            fs::create_dir(&unreadable).unwrap();

            // Both exit while no daemon supervises them (#18109); startup
            // recovery must re-adopt before reconciling the dead lease.
            let store = restarted_daemon(&path);
            super::super::recover_dead_generations(&store, "restarted-daemon").unwrap();

            let job = wait_terminal(&store, recorded);
            assert_eq!(job.status, JobStatus::Succeeded);
            assert_eq!(result(&store, recorded)["exit_code"], 0);
            assert_eq!(result(&store, recorded)["stdout"], "done\n");
            let job = wait_terminal(&store, unrecorded);
            assert_eq!(job.status, JobStatus::Failed);
            let error = store
                .events(unrecorded)
                .unwrap()
                .into_iter()
                .find(|event| event.kind == JobEventKind::Error)
                .and_then(|event| event.data)
                .unwrap();
            assert_eq!(error["reason"], "runner_exec_exit_unrecorded");

            // Unreadable output makes the supervisor leave without settling;
            // the reconciler then fails the job it no longer owns.
            let deadline = Instant::now() + Duration::from_secs(20);
            while !store.get(unsettled).unwrap().status.is_terminal() {
                assert!(Instant::now() < deadline, "abandoned job never failed");
                store.reconcile_dead_local_children().unwrap();
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(store.get(unsettled).unwrap().status, JobStatus::Failed);
            assert!(store.events(unsettled).unwrap().iter().any(|event| {
                event.message.as_deref()
                    == Some("local child exited without a worker to collect its result")
            }));
        });
    }

    /// Another controller's daemon shares the ledger but never adopts this
    /// scope's child, even while its owner is down and custody is free
    /// (#16104). Nor does any daemon adopt a scope-less (pre-scope) child.
    /// The owning scope, restarted with a new lease, adopts it exactly once.
    #[test]
    fn only_the_owning_scope_re_adopts_a_child() {
        with_isolated_home(|home| {
            let path = home.path().join("jobs.sqlite");
            let counter = home.path().join("spawns");
            let script = format!("echo spawn >> {}; sleep 1; exit 0", counter.display());
            let (job_id, mut child) = spawn_then_lose_daemon(&path, &script);
            let (legacy_id, mut legacy_child) =
                spawn_then_lose_scoped_daemon(&path, "sleep 1; exit 0", None, None);
            let reaper = std::thread::spawn(move || child.wait());
            let legacy_reaper = std::thread::spawn(move || legacy_child.wait());

            let other = JobStore::open_without_reconciliation(&path)
                .unwrap()
                .with_daemon_lease("other-controller-daemon".to_string())
                .with_daemon_scope(scope("other"));
            assert!(other.foreign_runner_exec_children().is_empty());
            recover_runner_exec_jobs(&other).unwrap();
            assert!(other.adopt_runner_exec_job(job_id).is_err());
            let untouched = other.get(job_id).unwrap();
            assert_eq!(untouched.status, JobStatus::Running);
            assert_eq!(untouched.daemon_lease_id.as_deref(), Some("dead-daemon"));

            let store = restarted_daemon(&path);
            let foreign = store.foreign_runner_exec_children();
            assert_eq!(
                foreign.iter().map(|(id, _, _)| *id).collect::<Vec<_>>(),
                vec![job_id],
                "the owning scope sees only its own child, never the scope-less one"
            );
            recover_runner_exec_jobs(&store).unwrap();
            recover_runner_exec_jobs(&store).unwrap();
            let job = wait_terminal(&store, job_id);
            reaper.join().unwrap().unwrap();
            legacy_reaper.join().unwrap().unwrap();

            assert_eq!(job.status, JobStatus::Succeeded);
            assert_eq!(
                std::fs::read_to_string(&counter).unwrap().lines().count(),
                1,
                "re-adoption must not spawn the child again"
            );
            assert_eq!(store.get(legacy_id).unwrap().status, JobStatus::Running);
        });
    }
}
