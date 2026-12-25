//! Finishing generic runner execs after a controller interruption.
//!
//! A detached `runner exec`, or one whose controller process died, has no local
//! process left to record its result. The controller daemon runs this pass to do
//! it, through the same finishing code an attached exec uses.

use super::request::{finish_execution, DeclaredOutputs};
use super::*;
use homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore;
use homeboy_core::api_jobs::RunnerJobLogSnapshot;
use homeboy_core::observation::RunRecord;
use std::time::Instant;

/// Bound on reading one job, so one unreachable runner delays the others by
/// little and the daemon's helper drain still covers a read at shutdown.
const READ_DEADLINE: Duration = Duration::from_secs(8);

struct InterruptedExecs;

impl homeboy_core::daemon::runner_exec_recovery::RunnerExecRecoveryProvider for InterruptedExecs {
    fn finish_interrupted(&self, stopping: &dyn Fn() -> bool) -> Result<()> {
        finish_interrupted_with(stopping, &read_terminal_job)
    }
}

/// Let the controller daemon finish interrupted runner execs.
pub fn register_runner_exec_recovery_provider() {
    homeboy_core::daemon::runner_exec_recovery::register_runner_exec_recovery_provider(Box::new(
        InterruptedExecs,
    ));
}

/// Read a job's result, or `None` while it has not ended.
fn read_terminal_job(runner_id: &str, job_id: &str) -> Result<Option<RunnerJobLogSnapshot>> {
    // A runner that is no longer registered fails here as `RunnerNotFound`.
    crate::load(runner_id)?;
    let deadline = Instant::now() + READ_DEADLINE;
    let session = crate::persisted_status_until(runner_id, deadline)?
        .session
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "runner",
                "runner has no persisted daemon session",
                Some(runner_id.to_string()),
                None,
            )
        })?;
    crate::evidence::terminal_job_snapshot_until(&session, job_id, deadline)
}

/// Visit every interrupted exec once. A source that fails keeps its record for
/// the next pass and never stops the others; the failures are reported together.
fn finish_interrupted_with(
    stopping: &dyn Fn() -> bool,
    read: &dyn Fn(&str, &str) -> Result<Option<RunnerJobLogSnapshot>>,
) -> Result<()> {
    let candidates =
        ObservationStore::open_readonly()?.list_runner_exec_recovery_candidates(i64::MAX)?;
    let mut failures = Vec::new();
    for run in candidates {
        if stopping() {
            return Ok(());
        }
        if let Err(error) = finish_interrupted_exec(&run, stopping, read) {
            failures.push(format!("{}: {}", run.id, error.message));
        }
    }
    if failures.is_empty() || stopping() {
        return Ok(());
    }
    Err(Error::internal_unexpected(format!(
        "{} interrupted runner exec(s) not finished; retrying: {}",
        failures.len(),
        failures.join("; ")
    )))
}

fn finish_interrupted_exec(
    run: &RunRecord,
    stopping: &dyn Fn() -> bool,
    read: &dyn Fn(&str, &str) -> Result<Option<RunnerJobLogSnapshot>>,
) -> Result<()> {
    let required = "recovery candidate query requires runner_id, runner_job_id, and cwd";
    let runner_id = run.metadata_json["runner_id"].as_str().expect(required);
    let job_id = run.metadata_json["runner_job_id"].as_str().expect(required);
    let cwd = run.cwd.as_deref().expect(required);
    let snapshot = match read(runner_id, job_id) {
        Ok(None) => return Ok(()),
        Ok(Some(snapshot)) => Ok(snapshot),
        // The job, or its whole runner, is gone. No later read can succeed.
        Err(error) if error.code == homeboy_core::ErrorCode::RunnerNotFound => {
            Err("runner_no_longer_registered")
        }
        Err(error) if error.details["http_status"] == 404 => Err("daemon_evicted_job"),
        Err(error) => return Err(error),
    };

    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    let store = lifecycle_store.open_observation_maintained()?;
    let token = uuid::Uuid::new_v4().to_string();
    if !store.claim_running_runner_exec_recovery_source(
        &run.id,
        "runner-exec-recovery",
        &token,
        job_id,
    )? {
        // Settled or claimed by another process since the listing.
        return Ok(());
    }
    let result = (|| {
        // Read again under the claim: another owner may have promoted outputs.
        let run = store.get_run(&run.id)?.unwrap_or_else(|| run.clone());
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(reason) => return record_evidence_loss(&store, &run, &token, job_id, reason),
        };
        let mut output = recovered_output(&run, &snapshot, runner_id, cwd);
        let exit_code = output.exit_code;
        finish_execution(
            &lifecycle_store,
            &run.id,
            &DeclaredOutputs::recorded(&run),
            &mut output,
            exit_code,
            &|| {
                if stopping() {
                    return Err(Error::internal_unexpected("the daemon is stopping"));
                }
                if store.renew_running_runner_exec_source_lease(&run.id, &token)? {
                    return Ok(());
                }
                Err(Error::internal_unexpected(
                    "another process took over this runner exec",
                ))
            },
        )
    })();
    // A settled run has no claim left to release.
    store.release_running_runner_exec_source_lease(&run.id, &token)?;
    result
}

fn recovered_output(
    run: &RunRecord,
    snapshot: &RunnerJobLogSnapshot,
    runner_id: &str,
    cwd: &str,
) -> RunnerExecOutput {
    RunnerExecOutput {
        variant: "exec",
        command: "runner.exec",
        runner_id: runner_id.to_string(),
        dry_run: false,
        mode: RunnerTransport::Daemon,
        argv: run
            .metadata_json
            .get("remote_command")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        remote_cwd: cwd.to_string(),
        exit_code: if snapshot.job.status == JobStatus::Succeeded {
            0
        } else {
            1
        },
        stdout: String::new(),
        stderr: String::new(),
        source_snapshot: None,
        job: Some(snapshot.job.clone()),
        runner_job: None,
        job_id: Some(snapshot.job.id.to_string()),
        job_events: Some(snapshot.events.clone()),
        mirror_run_id: None,
        patch: None,
        mutation_artifacts: None,
        artifacts: Vec::new(),
        promoted_outputs: Vec::new(),
        structured_summaries: Vec::new(),
        metrics: None,
        capture: None,
        execution_record: None,
        runner_result: None,
        handoff: None,
        diagnostics: None,
    }
}

/// Settle a run whose result can never be read again as failed.
fn record_evidence_loss(
    store: &ObservationStore,
    run: &RunRecord,
    token: &str,
    runner_job_id: &str,
    reason: &str,
) -> Result<()> {
    let mut metadata = run.metadata_json.clone();
    metadata["runner_terminal_projection"] = json!({
        "state": "unrecoverable_evidence_loss",
        "classification": reason,
        "runner_id": run.metadata_json["runner_id"],
        "runner_job_id": run.metadata_json["runner_job_id"],
    });
    store.fail_running_runner_exec_recovery_source(&run.id, token, runner_job_id, metadata)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::with_isolated_home;
    use homeboy_agents::agent_task_lifecycle as lifecycle;
    use homeboy_core::observation::{ArtifactRecord, RunStatus};
    use homeboy_core::ErrorCode;
    use std::cell::{Cell, RefCell};

    const KEEP_RUNNING: &dyn Fn() -> bool = &|| false;

    fn job_id(index: u8) -> String {
        format!("7f0b7a7e-2f0e-4c4e-9a37-7a3e3c1f00{index:02}")
    }

    fn ended(job_id: &str) -> Result<Option<RunnerJobLogSnapshot>> {
        let job = serde_json::from_value(json!({
            "id": job_id,
            "operation": "runner.exec",
            "status": "succeeded",
            "created_at_ms": 1,
            "updated_at_ms": 2,
            "finished_at_ms": 2,
            "event_count": 0,
            // A daemon's own jobs name their runner here, not in `target_runner_id`.
            "runner_job_projection": {
                "runner_id": "lab", "command": "true", "source": "daemon", "kind": "runner-exec",
            },
        }))
        .expect("job fixture");
        Ok(Some(RunnerJobLogSnapshot {
            job,
            events: Vec::new(),
        }))
    }

    fn read_error(details: Value) -> Error {
        Error::new(
            ErrorCode::ValidationInvalidArgument,
            "job could not be read",
            details,
        )
    }

    /// A running exec bound to a job. This live test process is its recorded
    /// owner until `orphan` replaces it with a PID that cannot be running.
    fn exec(run_id: &str, job_id: &str, cwd: &std::path::Path, artifacts: &[&str]) {
        lifecycle::record_runner_exec_job_identity(
            run_id,
            "lab",
            job_id,
            &cwd.display().to_string(),
            &["true".to_string()],
        )
        .expect("bound run");
        let artifacts: Vec<String> = artifacts.iter().map(|path| path.to_string()).collect();
        lifecycle::record_runner_exec_artifact_declarations_in_store(
            &AgentTaskLifecycleStore::from_environment().unwrap(),
            run_id,
            &artifacts,
            &[],
            &[],
        )
        .expect("declarations");
    }

    fn orphan(run_id: &str) {
        let mut metadata = run(run_id).metadata_json;
        metadata["homeboy_run_owner"] = json!({ "pid": u32::MAX });
        store().update_run_metadata(run_id, metadata).unwrap();
    }

    fn store() -> ObservationStore {
        ObservationStore::open_initialized().expect("store")
    }

    fn run(run_id: &str) -> RunRecord {
        store().get_run(run_id).expect("read").expect("run")
    }

    fn artifacts(run_id: &str) -> Vec<ArtifactRecord> {
        store().list_artifacts(run_id).expect("artifacts")
    }

    /// A local runner whose workspace holds the declared outputs.
    fn workspace(home: &std::path::Path) -> std::path::PathBuf {
        let workspace = home.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        crate::create(
            &json!({"id": "lab", "kind": "local", "workspace_root": workspace}).to_string(),
            false,
        )
        .expect("runner");
        workspace
    }

    #[test]
    fn one_pass_finishes_ended_execs_and_retries_failed_reads_later() {
        with_isolated_home(|home| {
            let cwd = workspace(home.path());
            std::fs::write(cwd.join("report.txt"), "done").unwrap();
            for (index, run_id) in ["ended", "unreachable", "active"].into_iter().enumerate() {
                exec(run_id, &job_id(index as u8), &cwd, &["report.txt"]);
                orphan(run_id);
            }
            let before = ["unreachable", "active"].map(|id| run(id).metadata_json);
            let error = finish_interrupted_with(KEEP_RUNNING, &|_, job| {
                if job == job_id(0) {
                    ended(job)
                } else if job == job_id(1) {
                    Err(read_error(json!({"http_status": 503})))
                } else {
                    Ok(None)
                }
            })
            .expect_err("the failed read is reported");
            assert!(error.message.contains("unreachable"), "{}", error.message);
            assert_eq!(run("ended").status, RunStatus::Pass.as_str());
            assert_eq!(artifacts("ended").len(), 1);
            assert_eq!(
                ["unreachable", "active"].map(|id| run(id).metadata_json),
                before,
                "an unread or unfinished job changes nothing"
            );

            // There is no attempt limit: the source stays eligible until read.
            for _ in 0..4 {
                finish_interrupted_with(KEEP_RUNNING, &|_, _| Err(read_error(json!({}))))
                    .expect_err("still unreachable");
            }
            finish_interrupted_with(KEEP_RUNNING, &|_, job| ended(job)).expect("later pass");
            for run_id in ["unreachable", "active"] {
                assert_eq!(run(run_id).status, RunStatus::Pass.as_str());
                assert_eq!(artifacts(run_id).len(), 1);
            }
        });
    }

    #[test]
    fn live_owners_and_active_claims_are_skipped_until_they_lapse() {
        with_isolated_home(|home| {
            let cwd = workspace(home.path());
            exec("live", &job_id(0), &cwd, &[]);
            exec("claimed", &job_id(1), &cwd, &[]);
            orphan("claimed");
            assert!(store()
                .claim_running_runner_exec_recovery_source(
                    "claimed",
                    "foreground-runner-exec",
                    "foreground",
                    &job_id(1),
                )
                .unwrap());
            finish_interrupted_with(KEEP_RUNNING, &|_, job| panic!("read {job}")).unwrap();

            orphan("live");
            let mut metadata = run("claimed").metadata_json;
            metadata["runner_exec_source_lease"]["expires_at_ms"] = json!(0);
            store().update_run_metadata("claimed", metadata).unwrap();
            finish_interrupted_with(KEEP_RUNNING, &|_, job| ended(job)).unwrap();
            assert_eq!(run("live").status, RunStatus::Pass.as_str());
            assert_eq!(run("claimed").status, RunStatus::Pass.as_str());
        });
    }

    #[test]
    fn a_stopped_pass_resumes_without_promoting_an_output_twice() {
        with_isolated_home(|home| {
            let cwd = workspace(home.path());
            std::fs::write(cwd.join("first.txt"), "first").unwrap();
            std::fs::write(cwd.join("second.txt"), "second").unwrap();
            exec("large", &job_id(0), &cwd, &["first.txt", "second.txt"]);
            orphan("large");
            // Asked before the read, then before each promotion.
            let asked = Cell::new(0);
            let stop_before_second = || {
                asked.set(asked.get() + 1);
                asked.get() > 2
            };
            finish_interrupted_with(&stop_before_second, &|_, job| ended(job)).unwrap();
            let stopped = run("large");
            assert_eq!(stopped.status, RunStatus::Running.as_str());
            assert!(stopped.metadata_json["runner_exec_source_lease"].is_null());
            assert_eq!(artifacts("large").len(), 1);

            // The first output is gone, so promoting it again would fail.
            std::fs::remove_file(cwd.join("first.txt")).unwrap();
            finish_interrupted_with(KEEP_RUNNING, &|_, job| ended(job)).unwrap();
            assert_eq!(run("large").status, RunStatus::Pass.as_str());
            assert_eq!(artifacts("large").len(), 2);
        });
    }

    #[test]
    fn an_evicted_job_settles_unless_its_result_was_already_recorded() {
        with_isolated_home(|home| {
            let cwd = workspace(home.path());
            exec("declared", &job_id(0), &cwd, &["report.txt"]);
            exec("settled", &job_id(1), &cwd, &["report.txt"]);
            exec("undeclared", &job_id(2), &cwd, &[]);
            for run_id in ["declared", "settled", "undeclared"] {
                orphan(run_id);
            }
            let read = RefCell::new(Vec::new());
            finish_interrupted_with(KEEP_RUNNING, &|_, job| {
                read.borrow_mut().push(job.to_string());
                if job == job_id(1) {
                    // Another process records the result during this read.
                    store()
                        .finish_run("settled", RunStatus::Pass, None)
                        .unwrap();
                }
                Err(read_error(json!({"http_status": 404})))
            })
            .expect("a job that is gone is settled, not retried");
            assert_eq!(read.borrow().len(), 3);
            for run_id in ["declared", "undeclared"] {
                let lost = run(run_id);
                assert_eq!(lost.status, RunStatus::Fail.as_str());
                assert_eq!(
                    lost.metadata_json["runner_terminal_projection"]["classification"],
                    "daemon_evicted_job"
                );
            }
            assert_eq!(run("settled").status, RunStatus::Pass.as_str());
        });
    }

    /// Without this a removed runner's runs would be retried forever and keep
    /// an on-demand daemon alive. A registered runner may still come back.
    #[test]
    fn a_removed_runner_settles_its_runs_and_a_disconnected_one_does_not() {
        with_isolated_home(|home| {
            let cwd = workspace(home.path());
            exec("waiting", &job_id(0), &cwd, &[]);
            orphan("waiting");
            finish_interrupted_with(KEEP_RUNNING, &read_terminal_job)
                .expect_err("a registered runner without a session is retried");
            assert_eq!(run("waiting").status, RunStatus::Running.as_str());

            crate::delete_safe("lab").expect("remove runner");
            finish_interrupted_with(KEEP_RUNNING, &read_terminal_job).expect("settled");
            let lost = run("waiting");
            assert_eq!(lost.status, RunStatus::Fail.as_str());
            assert_eq!(
                lost.metadata_json["runner_terminal_projection"]["classification"],
                "runner_no_longer_registered"
            );
        });
    }

    /// The same race after the claim: the terminal write itself is fenced.
    #[test]
    fn evidence_loss_cannot_overwrite_a_source_settled_after_the_claim() {
        with_isolated_home(|home| {
            exec("raced", &job_id(0), home.path(), &["report.txt"]);
            let stale = run("raced");
            assert!(store()
                .claim_running_runner_exec_recovery_source("raced", "pass", "token", &job_id(0))
                .unwrap());
            store().finish_run("raced", RunStatus::Pass, None).unwrap();
            record_evidence_loss(&store(), &stale, "token", &job_id(0), "daemon_evicted_job")
                .unwrap();
            assert_eq!(run("raced").status, RunStatus::Pass.as_str());
        });
    }
}
