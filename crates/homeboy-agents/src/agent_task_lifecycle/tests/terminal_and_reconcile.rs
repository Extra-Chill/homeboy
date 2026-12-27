//! Split partition of agent_task_lifecycle tests (see mod.rs for shared setup).
#![cfg(test)]

use super::*;
use crate::agent_task::{AgentTaskArtifact, AgentTaskEvidenceRef, AgentTaskOutcomeStatus};
use crate::agent_task_scheduler::{
    AgentTaskAggregate, AgentTaskAggregateTotals, AGENT_TASK_AGGREGATE_SCHEMA,
};
use crate::agent_task_service::{reconcile_run, reconcile_stale_active_runs};
use homeboy_core::api_jobs::{JobEventKind, JobStore};
use homeboy_core::test_support::with_isolated_home;
use sha2::Digest;
use std::process::Command;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// The tests below drive the store-rooted lifecycle entry points. Resolving the
/// store once here keeps the ambient lookup in a single place instead of at
/// every call site, and lets the ambient wrappers be deleted (#7505).
fn test_lifecycle_store() -> AgentTaskLifecycleStore {
    AgentTaskLifecycleStore::from_environment().expect("lifecycle store")
}

#[test]
fn reconcile_pruned_lab_job() {
    use super::handoff_and_proxy::{accepted_detached_handoff, retained_terminal_run};

    struct PrunedJob {
        job_read: std::sync::atomic::AtomicBool,
        run: Result<Option<homeboy_core::observation::RunRecord>>,
    }

    impl RunnerContinuationProvider for PrunedJob {
        fn runner_job_log_snapshot(
            &self,
            runner_id: &str,
            job_id: &str,
        ) -> Result<homeboy_core::api_jobs::RunnerJobLogSnapshot> {
            assert_eq!(runner_id, "homeboy-lab");
            self.job_read
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let mut error = Error::invalid_argument_for("job_id", "job not found", job_id);
            error.details["runner_job_absence"] = json!("ledger_absent");
            Err(error)
        }

        fn runner_run_record(
            &self,
            runner_id: &str,
            run_id: &str,
        ) -> Result<Option<homeboy_core::observation::RunRecord>> {
            assert_eq!(runner_id, "homeboy-lab");
            assert_eq!(run_id, "pruned-lab-attempt");
            // The job probe has reattached the runner after the controller
            // was offline. A run read on the old transport cannot see it.
            if !self.job_read.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(Error::internal_unexpected("runner not yet reattached"));
            }
            self.run.clone()
        }

        fn is_runner_connected(&self, _: &str) -> bool {
            true
        }

        fn run_continuation_exec(&self, _: &str, _: &str, _: &[String], _: &str) -> Result<i32> {
            panic!("reconciliation must not dispatch provider work")
        }
    }

    for (case, expected) in [
        ("passed", RunExecutionState::Succeeded),
        ("failed", RunExecutionState::Failed),
        ("missing", RunExecutionState::Failed),
        ("unreachable", RunExecutionState::Running),
    ] {
        with_isolated_home(|_| {
            let run_id = "pruned-lab-attempt";
            let accepted = accepted_detached_handoff(run_id);
            rewrite_record_for_test(run_id, |record| {
                record.set_runner_pid_for_test(999_999u32);
                record.updated_at = Some("2000-01-01T00:00:00Z".into());
            })
            .unwrap();
            let store = test_lifecycle_store();
            let mut retained = retained_terminal_run(&accepted);
            let candidate = json!({
                "base_sha": "a".repeat(40),
                "candidate_sha": "b".repeat(40),
                "tree_sha": "c".repeat(40),
            });
            if case == "passed" {
                retained.status = "pass".into();
                retained.metadata_json["agent_task_run"]["lifecycle"]["execution"]["state"] =
                    json!("succeeded");
                let plan = store.read_controller_plan(run_id).unwrap();
                let mut aggregate = serde_json::to_value(succeeded_aggregate(&plan)).unwrap();
                aggregate["outcomes"][0]["candidate"] = candidate.clone();
                retained.metadata_json["agent_task_aggregate"] = aggregate;
            }
            let run = match case {
                "passed" | "failed" => Ok(Some(retained)),
                "missing" => Ok(None),
                _ => Err(Error::internal_unexpected("runner run lookup unreachable")),
            };
            let _provider = RunnerContinuationTestGuard::install(Box::new(PrunedJob {
                job_read: false.into(),
                run,
            }));
            // Keep the candidate local for this test of reconcile, not of
            // remote bundle transfer.
            let _runner = homeboy_core::test_support::EnvVarGuard::set(
                homeboy_core::lab_contract::LAB_EXECUTION_RUNNER_ID_ENV,
                "homeboy-lab",
            );
            let report = reconcile_run(run_id, false).expect("apply scoped reconcile");
            assert_eq!(report.runs[0].authoritative_state, expected, "{case}");
            let record = store.read_record(run_id).unwrap();
            assert_eq!(record.state(), expected, "{case}");
            assert!(
                record.runner_phase().pre_execution_failure.is_none(),
                "{case}"
            );
            match case {
                "passed" => assert_eq!(
                    serde_json::to_value(store.read_aggregate(run_id).unwrap()).unwrap()
                        ["outcomes"][0]["candidate"],
                    candidate,
                ),
                "failed" => assert_eq!(
                    store.read_aggregate(run_id).unwrap().outcomes[0]
                        .summary
                        .as_deref(),
                    Some("Retained real provider failure"),
                ),
                "missing" => assert_eq!(
                    record.runner_phase().reconciliation.as_ref().unwrap()["evidence"]
                        ["error_code"],
                    "runner.job_lost",
                ),
                _ => assert_eq!(report.runs[0].action, "no-op"),
            }
        });
    }
}

#[test]
fn reconcile_releases_recorded_cook_reservations_without_reading_payloads() {
    use crate::agent_task_service::{admit_task_cook, TaskCookAdmission};
    use homeboy_core::observation::store::metadata_payloads::payload_file_reads_for_test;

    with_isolated_home(|_| {
        const COOKS: usize = 8;
        let store = test_lifecycle_store();
        for i in 0..COOKS {
            let cook = format!("recorded-cook-{i}");
            let task = format!("https://github.com/Extra-Chill/homeboy/issues/{i}");
            admit_task_cook(TaskCookAdmission {
                task_url: &task,
                own_cook_id: Some(&cook),
                ..Default::default()
            })
            .unwrap();
            let mut record =
                AgentTaskRunRecord::new_queued(&cook, "plan", "/plan", now_timestamp());
            record.set_state_for_test(RunExecutionState::Cancelled);
            store.write_record(&record).unwrap();
        }
        // Seed cold payloads directly through the observation writer, so the
        // lifecycle write's read-back cannot warm the content cache.
        let observations = store.open_observation_initialized().unwrap();
        for i in 0..COOKS {
            let cook = format!("recorded-cook-{i}");
            let mut row = observations.get_run(&cook).unwrap().unwrap().metadata_json;
            row["agent_task_run"]["cook_delivery"]["artifacts"]["promotion"]
                ["gate_feedback_baseline"]["current_diff"] =
                json!(format!("{cook}: {}", "x".repeat(64 * 1024)));
            let stored = observations.update_run_metadata(&cook, row).unwrap();
            assert!(
                stored.metadata_json["agent_task_run"]["cook_delivery"]["artifacts"]["promotion"]
                    ["metadata_payload"]
                    .is_object()
            );
        }
        let data = store.roots().data();
        let reservations = data.join("agent-task-task-reservations");
        let count_reservations = || {
            std::fs::read_dir(&reservations)
                .unwrap()
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .path()
                        .extension()
                        .is_some_and(|e| e == "json")
                })
                .count()
        };
        assert_eq!(count_reservations(), COOKS);
        let before = payload_file_reads_for_test();
        reconcile_stale_active_runs(false).unwrap();
        let first = payload_file_reads_for_test() - before;
        let remaining = count_reservations();
        reconcile_stale_active_runs(false).unwrap();
        let second = payload_file_reads_for_test() - before - first;
        eprintln!("reconcile payload file reads: {first} then {second}; reservation files after first sweep: {remaining}");
        assert_eq!((first, second, remaining), (0, 0, 0));
        #[cfg(unix)]
        assert_eq!(std::fs::read_dir(&reservations).unwrap().count(), 0);

        // Positive control: a payload consumer still reads and hydrates it.
        let record = store.read_record_bounded("recorded-cook-0").unwrap();
        assert!(record
            .cook_delivery()
            .artifacts()
            .promotion
            .as_ref()
            .unwrap()["gate_feedback_baseline"]["current_diff"]
            .is_string());
        assert!(payload_file_reads_for_test() > before);
    });
}

struct TerminalSnapshotProvider {
    snapshot: Mutex<Option<homeboy_core::api_jobs::RunnerJobLogSnapshot>>,
}

struct ServiceRunnerFixture {
    commands: Arc<Mutex<Vec<Vec<String>>>>,
}

fn with_strict_config_lock(test: impl FnOnce()) {
    homeboy_core::config::with_strict_config_lock_for_test(test);
}

struct FixtureAcceptanceVerifier;

/// The drift fixture rewrites the candidate *from inside* verification, so it
/// carries the store that rewrite has to land in. Reaching for the ambient
/// `record_promotion` here would drift a record in whatever home the process
/// environment names, while the verdict it is racing was read from — and is
/// about to be written back into — the store the test injected (#7505).
struct PromotionDriftVerifier {
    lifecycle_store: AgentTaskLifecycleStore,
    run_id: String,
}

impl AgentTaskAcceptanceVerifier for FixtureAcceptanceVerifier {
    fn provenance(&self) -> AgentTaskAcceptanceVerifierProvenance {
        AgentTaskAcceptanceVerifierProvenance {
            verifier: "fixture-independent-review".to_string(),
            configuration: "policy-revision-7".to_string(),
        }
    }

    fn verify_acceptance(
        &self,
        request: &AgentTaskAcceptanceVerificationRequest,
    ) -> Result<AgentTaskAcceptanceAttestation> {
        if request.token != "fixture-token" {
            return Err(Error::validation_invalid_argument(
                "token",
                "fixture verifier rejected token",
                None,
                None,
            ));
        }
        Ok(AgentTaskAcceptanceAttestation {
            actor: "fixture-reviewer".to_string(),
            authority: request.requirement.authority.clone(),
            policy: request.requirement.policy.clone(),
            issued_at: "2026-07-30T00:00:00Z".to_string(),
            provider_ref: "fixture://acceptance/7".to_string(),
            signature: "fixture-signature".to_string(),
            key_id: "fixture-key".to_string(),
        })
    }

    fn revalidate_attestation(
        &self,
        request: &AgentTaskAcceptanceVerificationRequest,
        attestation: &AgentTaskAcceptanceAttestation,
    ) -> Result<()> {
        if attestation.signature != "fixture-signature"
            || attestation.key_id != "fixture-key"
            || attestation.authority != request.requirement.authority
            || attestation.policy != request.requirement.policy
        {
            return Err(Error::validation_invalid_argument(
                "acceptance",
                "fixture attestation did not match the signed request",
                None,
                None,
            ));
        }
        Ok(())
    }
}

impl AgentTaskAcceptanceVerifier for PromotionDriftVerifier {
    fn provenance(&self) -> AgentTaskAcceptanceVerifierProvenance {
        FixtureAcceptanceVerifier.provenance()
    }

    fn verify_acceptance(
        &self,
        request: &AgentTaskAcceptanceVerificationRequest,
    ) -> Result<AgentTaskAcceptanceAttestation> {
        record_promotion_in_store(
            &self.lifecycle_store,
            &self.run_id,
            applied_acceptance_promotion("candidate-b", &request.base_sha),
        )?;
        FixtureAcceptanceVerifier.verify_acceptance(request)
    }

    fn revalidate_attestation(
        &self,
        request: &AgentTaskAcceptanceVerificationRequest,
        attestation: &AgentTaskAcceptanceAttestation,
    ) -> Result<()> {
        FixtureAcceptanceVerifier.revalidate_attestation(request, attestation)
    }
}

fn applied_acceptance_promotion(candidate: &str, base: &str) -> Value {
    applied_acceptance_promotion_with_fingerprint(candidate, base, "candidate-tree")
}

fn applied_acceptance_promotion_with_fingerprint(candidate: &str, base: &str, tree: &str) -> Value {
    json!({
        "status": "applied",
        "verified_base": { "sha": base },
        "provenance": { "candidate": { "fingerprint": {
            "schema": "homeboy/agent-task-candidate-fingerprint/v2",
            "target_path": "/repo",
            "head": candidate,
            "changed_files": ["src/lib.rs"],
            "tree": tree,
        } } },
    })
}

impl RunnerContinuationProvider for TerminalSnapshotProvider {
    fn runner_job_log_snapshot(
        &self,
        _runner_id: &str,
        _job_id: &str,
    ) -> Result<homeboy_core::api_jobs::RunnerJobLogSnapshot> {
        self.snapshot
            .lock()
            .expect("terminal snapshot")
            .take()
            .ok_or_else(|| Error::internal_unexpected("terminal snapshot was already consumed"))
    }

    fn is_runner_connected(&self, _runner_id: &str) -> bool {
        true
    }

    fn runner_authority(&self, _runner_id: &str) -> RunnerAuthority {
        RunnerAuthority::Configured
    }

    fn run_continuation_exec(
        &self,
        _runner_id: &str,
        _cwd: &str,
        _command: &[String],
        _run_id: &str,
    ) -> Result<i32> {
        Err(Error::internal_unexpected(
            "not used by terminal reconciliation",
        ))
    }
}

impl RunnerContinuationProvider for ServiceRunnerFixture {
    fn runner_job_log_snapshot(
        &self,
        _runner_id: &str,
        _job_id: &str,
    ) -> Result<homeboy_core::api_jobs::RunnerJobLogSnapshot> {
        Err(Error::internal_unexpected("not used by service fixture"))
    }

    fn is_runner_connected(&self, _runner_id: &str) -> bool {
        true
    }

    fn runner_authority(&self, _runner_id: &str) -> RunnerAuthority {
        RunnerAuthority::Configured
    }

    fn run_continuation_exec(
        &self,
        runner_id: &str,
        _cwd: &str,
        command: &[String],
        run_id: &str,
    ) -> Result<i32> {
        assert_eq!(runner_id, "fixture-lab");
        assert_eq!(run_id, "service-runner-cancel");
        self.commands
            .lock()
            .expect("service commands")
            .push(command.to_vec());
        Ok(0)
    }
}

#[test]
fn aggregate_transition_commits_record_aggregate_and_terminal_artifact_projection() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    let mut record = stub_lab_offload_submission(&lifecycle_store, &plan, "aggregate-transition")
        .expect("submit aggregate transition run");
    let aggregate = succeeded_aggregate(&plan);

    let completed = record_aggregate_in_store(&lifecycle_store, &mut record, &plan, &aggregate)
        .expect("apply aggregate transition");
    let persisted = lifecycle_store
        .read_record("aggregate-transition")
        .expect("persisted transitioned record");
    let persisted_aggregate = lifecycle_store
        .read_aggregate("aggregate-transition")
        .expect("persisted transitioned aggregate");

    assert_eq!(completed.state(), RunExecutionState::Succeeded);
    assert_eq!(persisted.state(), RunExecutionState::Succeeded);
    assert_eq!(
        persisted.lifecycle.execution.state,
        homeboy_core::run_lifecycle_record::RunExecutionState::Succeeded
    );
    assert_eq!(persisted_aggregate, aggregate);
    assert!(matches!(
        persisted.terminal_evidence().artifact_projection,
        Some(crate::agent_task_lifecycle::ArtifactProjection::Complete)
    ));
}

#[test]
fn cancellation_routes_managed_service_cleanup_to_its_lab_owner() {
    with_isolated_home(|_| {
        ensure_runner_continuation_provider_reset_hook();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let _provider = RunnerContinuationTestGuard::install(Box::new(ServiceRunnerFixture {
            commands: Arc::clone(&commands),
        }));
        let mut plan = test_plan();
        plan.services.push(
            serde_json::from_value(json!({
                "id": "fixture-service", "command": ["fixture-service"],
                "secret_env": ["FIXTURE_SERVICE_SECRET"]
            }))
            .expect("managed service contract"),
        );
        record_lab_offload_planned(LabOffloadProxyPlan {
            run_id: "service-runner-cancel",
            runner_id: "fixture-lab",
            remote_workspace: "/fixture/workspace",
            remote_command: &["agent-task".to_string(), "run-plan".to_string()],
            durable_plan: Some(&plan),
        })
        .expect("persist Lab service owner");

        let cancelled = cancel_run("service-runner-cancel", Some("fixture cancellation"))
            .expect("cancel routed service");
        assert_eq!(
            cancelled.metadata()["managed_service_cleanup"]["transport"],
            "runner_command"
        );
        assert_eq!(
            cancelled.metadata()["managed_service_cleanup"]["state_ref"],
            "homeboy://runner/fixture-lab/agent-task-runs/service-runner-cancel/service-supervisor/state"
        );
        assert_eq!(
            *commands.lock().expect("service commands"),
            vec![
                vec![
                    "self",
                    "service-supervisor-worker",
                    "--run-id",
                    "service-runner-cancel",
                    "--operation",
                    "status"
                ],
                vec![
                    "self",
                    "service-supervisor-worker",
                    "--run-id",
                    "service-runner-cancel",
                    "--operation",
                    "stop"
                ],
                vec![
                    "self",
                    "service-supervisor-worker",
                    "--run-id",
                    "service-runner-cancel",
                    "--operation",
                    "reconcile"
                ],
            ]
        );
    });
}

#[test]
fn detached_handoff_persists_redacted_submission_intent_before_broker_ack() {
    with_isolated_home(|_| {
        let command = vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
        ];
        record_lab_offload_planned(LabOffloadProxyPlan {
            run_id: "intent-before-post",
            runner_id: "homeboy-lab",
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
            durable_plan: None,
        })
        .expect("controller proxy");
        record_lab_offload_submission_intent_in_store(
            &test_lifecycle_store(),
            "intent-before-post",
            "homeboy-lab",
        )
        .expect("persist intent");

        let pending = reconcile_status("intent-before-post").expect("preparing intent status");
        assert!(pending.runner_submission_open());
        assert_eq!(
            pending.lab_handoff().unwrap().submission_key.as_deref(),
            Some("agent-task:v1:homeboy-lab:intent-before-post")
        );
        assert!(pending
            .lab_handoff()
            .and_then(|handoff| handoff.payload_fingerprint.as_deref())
            .is_none());
        assert_eq!(
            pending.runner_phase().phase.as_deref(),
            Some("waiting_for_runner_capacity")
        );
        assert!(!serde_json::to_string(&pending)
            .expect("serialize record")
            .contains("secret-value"));

        let accepted = record_detached_lab_run(DetachedLabRunRecord {
            run_id: "intent-before-post",
            runner_id: "homeboy-lab",
            runner_job_id: "job-replayed",
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
        })
        .expect("ack binds intent");
        assert!(!accepted.runner_submission_open());
        assert_eq!(accepted.runner_job_id(), Some("job-replayed"));
    });
}

/// Cancel a run owned by a staging controller job whose daemon reports
/// `statuses` on successive cancel requests, one cancel call per status.
fn cancel_through_staging_controller(
    statuses: &'static [&'static str],
    runner_child: bool,
) -> Vec<AgentTaskRunRecord> {
    staging_controller_cancellation_fixture(statuses, runner_child, false)
}

fn staging_controller_cancellation_fixture(
    statuses: &'static [&'static str],
    runner_child: bool,
    reconcile: bool,
) -> Vec<AgentTaskRunRecord> {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "rooted-controller-staging-cancel-pending";
    lifecycle_store
        .submit_plan_with_runtime_admission(
            &AgentTaskPlan::new("rooted-staging-cancel", Vec::new()),
            run_id,
            |_| Ok(json!({})),
        )
        .expect("durable pending run");
    if runner_child {
        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        let runner_job_id = uuid::Uuid::new_v4().to_string();
        record_detached_lab_run_in_store(
            &lifecycle_store,
            DetachedLabRunRecord {
                run_id,
                runner_id: "homeboy-lab",
                runner_job_id: &runner_job_id,
                remote_workspace: "/runner/workspace/homeboy",
                remote_command: &command,
            },
        )
        .expect("bind runner child to its staging controller");
    }

    let controller_job_id = uuid::Uuid::new_v4();
    let listener = TcpListener::bind("127.0.0.1:0").expect("mock controller endpoint");
    let address = listener.local_addr().expect("mock endpoint address");
    let server = std::thread::spawn(move || {
        for status in statuses {
            let (mut stream, _) = listener.accept().expect("controller cancel request");
            let mut request = [0_u8; 4096];
            let count = stream.read(&mut request).expect("read cancel request");
            let request = String::from_utf8_lossy(&request[..count]);
            assert!(request.starts_with(&format!(
                "POST /controller/jobs/{controller_job_id}/cancel "
            )));
            let body = json!({
                "success": true,
                "data": {
                    "body": {
                        "success": true,
                        "job": {
                            "id": controller_job_id,
                            "operation": "agent_task",
                            "status": status,
                            "created_at_ms": 1,
                            "updated_at_ms": 2,
                            "event_count": 1
                        }
                    }
                }
            })
            .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .expect("write cancellation acknowledgement");
        }
    });

    // The root's serving lease is the controller job's only route. The daemon
    // state override outranks an injected root, and every parallel test's
    // isolated home sets it, so pin it absent under the env lock rather than
    // routing to whichever home is current (#14832).
    let _env = (!reconcile).then(homeboy_core::test_support::env_lock);
    let _daemon_state_dir =
        homeboy_core::test_support::EnvVarGuard::unset(homeboy_core::paths::DAEMON_STATE_DIR_ENV);
    let daemon_dir = lifecycle_store.roots().config().join("daemon");
    std::fs::create_dir_all(&daemon_dir).expect("create rooted daemon dir");
    let state_path = daemon_dir.join("state.json");
    let lease = homeboy_core::daemon::DaemonState {
        schema: homeboy_core::daemon::DAEMON_LEASE_SCHEMA.to_string(),
        lease_id: "rooted-controller-test-lease".to_string(),
        startup_token: String::new(),
        address: address.to_string(),
        pid: std::process::id(),
        state_path: state_path.display().to_string(),
        started_at: "now".to_string(),
        last_seen_at: "now".to_string(),
        build_identity: homeboy_core::build_identity::current(),
        lab_contract_version: homeboy_lab_contract::LAB_CONTRACT_VERSION,
        service_manager: None,
        executable: homeboy_core::daemon::ExecutableIdentity::of(
            &std::env::current_exe().expect("test executable"),
        )
        .expect("test executable identity"),
        runtime_paths: homeboy_core::daemon::DaemonRuntimeSnapshot {
            pressure: None,
            pressure_thresholds: Default::default(),
            loaded_at: "now".to_string(),
            paths: Vec::new(),
        },
    };
    std::fs::write(
        &state_path,
        serde_json::to_vec(&lease).expect("serialize rooted serving lease"),
    )
    .expect("write rooted serving lease");
    lifecycle_store
        .advance_runner_phase(run_id, |record, write| {
            record.controller_record_for_test().staging_job =
                Some(crate::agent_task_lifecycle::LabStagingJob {
                    job_id: controller_job_id.to_string(),
                    runner_id: "homeboy-lab".to_string(),
                });
            if reconcile {
                record.runner_phase_mut(write).kind =
                    Some(crate::agent_task_lifecycle::LabRecordKind::LabOffloadControllerProxy);
                record.provider_execution_mut(write).state = Some(ProviderState::Pending);
                record.updated_at = Some("2020-01-01T00:00:00Z".into());
            }
            true
        })
        .expect("bind staging job to exact run");
    let _runner_cancel = super::cancellation::test_cancel_hook::install(Box::new(|_, _, _| {
        panic!("controller-owned runner child must not be cancelled separately")
    }));

    let records = statuses
        .iter()
        .map(|_| {
            if reconcile {
                let report = crate::agent_task_service::reconcile_run_in_store(
                    &lifecycle_store,
                    run_id,
                    false,
                )
                .expect("reconcile apply settles inline-cancelled staging job");
                assert_eq!(report.failed, 0);
                assert_eq!(report.reconciled, 1);
                return exact_record_in_store(&lifecycle_store, run_id).unwrap();
            }
            cancel_exact_run_in_store(
                &lifecycle_store,
                run_id,
                Some("operator cancellation"),
                None,
            )
            .expect("controller-owned staging cancellation is routed in this root")
        })
        .collect();
    server.join().expect("controller endpoint finished");
    let cancelled = logs_in_store(&lifecycle_store, run_id)
        .expect("event stream remains inspectable")
        .events
        .iter()
        .any(|event| event.kind == "run.cancelled");
    assert_eq!(cancelled, statuses.last() != Some(&"queued"));
    records
}

#[test]
fn reconcile_queued_never_launched_provider_after_inline_controller_cancellation() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let records = staging_controller_cancellation_fixture(&["cancelled"], false, true);
        let terminal = &records[0];
        assert!(terminal.state().is_terminal());
        assert_eq!(terminal.cancellation_reason(), Some("provider_launch_lost"));
        assert_eq!(
            terminal.runner_phase().reconciliation.as_ref().unwrap()["reason"],
            "provider_launch_lost"
        );
        assert_eq!(terminal.runner_phase().retryable, Some(true));
    });
}

#[test]
fn rooted_controller_staging_cancel_retains_blocker_until_job_is_terminal() {
    let records = cancel_through_staging_controller(&["queued", "cancelled"], true);
    let (pending, cancellation) = (&records[0], &records[1]);
    assert_eq!(pending.state(), RunExecutionState::Running);
    assert_eq!(cancellation.state(), RunExecutionState::Cancelled);
    assert_eq!(
        pending
            .cancellation()
            .unwrap()
            .controller_job
            .as_ref()
            .unwrap()
            .phase,
        ControllerCancellationPhase::Requested
    );
    assert_eq!(
        pending
            .cancellation()
            .unwrap()
            .controller_job
            .as_ref()
            .unwrap()
            .request
            .recovery_action
            .as_deref(),
        Some(format!("homeboy agent-task cancel {}", pending.run_id).as_str())
    );
}

/// A staging job that settled on its own before any runner handoff owns no
/// work: exact cancellation (reconcile's path) settles the run rather than
/// leaving it queued behind a request the daemon can never act on.
#[test]
fn rooted_cancel_settles_run_whose_staging_job_settled_before_handoff() {
    for statuses in [&["succeeded"], &["failed"]] {
        let records = cancel_through_staging_controller(statuses, false);
        assert_eq!(
            records[0].state(),
            RunExecutionState::Cancelled,
            "{statuses:?}"
        );
        assert_eq!(
            records[0]
                .cancellation()
                .unwrap()
                .controller_job
                .as_ref()
                .unwrap()
                .phase,
            ControllerCancellationPhase::Settled
        );
    }
}

#[test]
fn detached_cook_preacceptance_failure_terminalizes_attempt_proxy() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let attempt_run_id = "cook-7970-attempt-1-staging-failure";
    let plan = test_plan();
    record_lab_offload_phase_with_submission_in_store(
        &lifecycle_store,
        LabOffloadPhaseRecord {
            requested_run_id: attempt_run_id,
            runner_id: "homeboy-lab",
            phase: "materializing",
            remote_workspace: None,
            source_checkout: None,
            durable_plan: Some(&plan),
        },
        &stub_lab_offload_submission,
    )
    .expect("pre-acceptance attempt record");

    record_pre_execution_failure_in_store(
        &lifecycle_store,
        attempt_run_id,
        &plan,
        "lab_workspace_stage",
        &Error::internal_unexpected("workspace materialization failed").with_hint(format!(
            "Retry: homeboy agent-task retry {attempt_run_id} --run"
        )),
    )
    .expect("terminal staging failure");

    let record = reconcile_status_in_store(
        &lifecycle_store,
        attempt_run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("terminal attempt record")
    .record;
    assert_eq!(record.state(), RunExecutionState::Failed);
    assert_eq!(
        record.runner_phase().failure()["phase"],
        "lab_workspace_stage"
    );
    assert!(record.runner_phase().failure()["hints"]
        .as_array()
        .expect("failure hints")
        .iter()
        .any(|hint| hint
            == "Retry: homeboy agent-task retry cook-7970-attempt-1-staging-failure --run"));
    assert!(record.runner_job_id().is_none());
}

#[test]
fn failed_lab_preacceptance_reconstructs_only_authenticated_zero_execution_recovery() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "cook-preacceptance-recovery";
    let plan = test_plan();
    record_lab_offload_phase_with_submission_in_store(
        &lifecycle_store,
        LabOffloadPhaseRecord {
            requested_run_id: run_id,
            runner_id: "homeboy-lab",
            phase: "materializing",
            remote_workspace: None,
            source_checkout: None,
            durable_plan: Some(&plan),
        },
        &stub_lab_offload_submission,
    )
    .expect("pre-acceptance attempt record");
    record_pre_execution_failure_in_store(
        &lifecycle_store,
        run_id,
        &plan,
        "lab_handoff_preacceptance",
        &Error::internal_unexpected("truncated Lab handoff payload"),
    )
    .expect("terminal preacceptance failure");

    let mut record = reconcile_status_in_store(
        &lifecycle_store,
        run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("failed record")
    .record;
    record.runner_phase_for_test().phase = Some("lab_handoff_preacceptance".into());
    assert_eq!(record.state(), RunExecutionState::Failed);
    assert!(record.totals.is_some());
    assert!(!record.artifact_refs.is_empty());
    let runtime = record.provider_runtime();
    assert_eq!(runtime.len(), 1);
    assert_eq!(
        runtime[0].metadata["evidence_source"],
        "canonical_executor_outcome"
    );
    assert!(candidate_adoption_recovery_outcome(&record, &plan.tasks[0]).is_some());

    let mut wrong_phase = record.clone();
    wrong_phase
        .runner_phase_for_test()
        .pre_execution_failure
        .as_mut()
        .unwrap()["phase"] = json!("provider_dispatch");
    assert!(candidate_adoption_recovery_outcome(&wrong_phase, &plan.tasks[0]).is_none());

    let mut consumed_execution = record.clone();
    consumed_execution.set_provider_execution_for_test(ProviderExecutionState::Succeeded);
    assert!(candidate_adoption_recovery_outcome(&consumed_execution, &plan.tasks[0]).is_none());

    let mut provider_handle = record.clone();
    provider_handle
        .provider_handles_for_test()
        .push(AgentTaskRunProviderHandle {
            kind: Default::default(),
            task_id: "task-a".to_string(),
            backend: "test".to_string(),
            provider_run_id: "provider-actual-run".to_string(),
            stream_uri: None,
            state: Some(ControlPlaneState::Failed),
            metadata: Value::Null,
        });
    assert!(candidate_adoption_recovery_outcome(&provider_handle, &plan.tasks[0]).is_none());

    let mut runner_job = record.clone();
    let runner = runner_job.runner_id().unwrap_or("homeboy-lab").to_owned();
    runner_job.set_runner_binding_for_test(Some(&runner), Some("job-actual-provider"));
    assert!(candidate_adoption_recovery_outcome(&runner_job, &plan.tasks[0]).is_none());

    let mut changed_recovery = record;
    changed_recovery
        .runner_phase_for_test()
        .pre_execution_failure
        .as_mut()
        .unwrap()["candidate_adoption_recovery"]["reason"] = json!("provider_failure");
    assert!(candidate_adoption_recovery_outcome(&changed_recovery, &plan.tasks[0]).is_none());
}

#[test]
fn failed_lab_handoff_retry_recovers_the_materialized_user_plan() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let mut plan = test_plan();
    plan.plan_id = "materialized-cook-plan".to_string();
    plan.tasks[0].instructions = "implement the original user task".to_string();
    plan.tasks[0].workspace.root = Some("/materialized/worktree".to_string());
    plan.rebuild_homeboy_plan();
    let record = record_lab_offload_phase_with_submission_in_store(
        &lifecycle_store,
        LabOffloadPhaseRecord {
            requested_run_id: "failed-lab-cook",
            runner_id: "homeboy-lab",
            phase: "materializing",
            remote_workspace: Some("pending"),
            source_checkout: None,
            durable_plan: Some(&plan),
        },
        &stub_lab_offload_submission,
    )
    .expect("controller records user plan before pending handoff");
    let persisted =
        load_plan_in_store(&lifecycle_store, &record.run_id).expect("persisted user plan");
    record_pre_execution_failure_in_store(
        &lifecycle_store,
        &record.run_id,
        &persisted,
        "lab_handoff",
        &Error::internal_unexpected("runner daemon restarted"),
    )
    .expect("terminal handoff failure");

    let retry = retry_with_runtime_admission_in_store(
        &lifecycle_store,
        &record.run_id,
        Some("failed-lab-cook-retry"),
        false,
        false,
        |_| Ok(json!({})),
    )
    .expect("retry record");
    let recovered = load_plan_in_store(&lifecycle_store, &retry.run_id).expect("recovered plan");

    assert_eq!(recovered, plan);
    assert_eq!(
        recovered.tasks[0].workspace.root.as_deref(),
        Some("/materialized/worktree")
    );
    assert!(!serde_json::to_string(&recovered)
        .expect("plan json")
        .contains("pending"));
    let origin = retry.retry_lineage().unwrap().origin.as_ref().unwrap();
    assert_eq!(origin["runner_id"], "homeboy-lab");
    assert_eq!(origin["remote_workspace"], "pending");
    assert_eq!(origin["pre_execution_failure"]["phase"], "lab_handoff");
}

#[test]
fn controller_proxy_records_pre_execution_phase_progress() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let source = SourceCheckout::at_path_for_test("/controller/repo");
    let materializing = record_lab_offload_phase_with_submission_in_store(
        &lifecycle_store,
        LabOffloadPhaseRecord {
            requested_run_id: "agent-task-pre-execution",
            runner_id: "homeboy-lab",
            phase: "materializing",
            remote_workspace: None,
            source_checkout: Some(&source),
            durable_plan: None,
        },
        &stub_lab_offload_submission,
    )
    .expect("materialization phase persisted");

    assert_eq!(materializing.state(), RunExecutionState::Queued);
    assert_eq!(
        materializing.runner_phase().phase.as_deref(),
        Some("materializing")
    );
    assert_eq!(
        materializing.provider_execution().state,
        Some(ProviderState::Pending)
    );
    assert_eq!(
        materializing.materialization().source_checkout.as_ref(),
        Some(&source)
    );
    assert!(materializing.runner_job_id().is_none());

    let hydrating = record_lab_offload_phase_with_submission_in_store(
        &lifecycle_store,
        LabOffloadPhaseRecord {
            requested_run_id: "agent-task-pre-execution",
            runner_id: "homeboy-lab",
            phase: "hydrating",
            remote_workspace: Some("/runner/workspace/repo"),
            source_checkout: Some(&source),
            durable_plan: None,
        },
        &stub_lab_offload_submission,
    )
    .expect("hydration phase persisted");
    assert_eq!(hydrating.runner_phase().phase.as_deref(), Some("hydrating"));
    assert_eq!(
        hydrating.remote_workspace().unwrap_or_default(),
        "/runner/workspace/repo"
    );

    let loaded = reconcile_status_in_store(
        &lifecycle_store,
        "agent-task-pre-execution",
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("status resolves during setup")
    .record;
    assert_eq!(loaded.runner_phase().phase.as_deref(), Some("hydrating"));
    assert_eq!(
        loaded.provider_execution().state,
        Some(ProviderState::Pending)
    );
    let report = lifecycle_store
        .open_observation_initialized()
        .unwrap()
        .phase_spans(&loaded.run_id)
        .unwrap();
    assert!(report
        .spans
        .iter()
        .any(|span| span.id == "stage.lab.materializing"));
    assert!(loaded.metadata().get("phase_history").is_none());
    assert!(loaded.runner_phase().phase_started_at.is_some());
}

#[test]
fn long_pre_submission_setup_survives_reconciliation_and_terminal_phase_writes_are_noops() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "long-pre-submission-materialization";
    let plan = test_plan();
    let materializing = record_lab_offload_phase_with_submission_in_store(
        &lifecycle_store,
        LabOffloadPhaseRecord {
            requested_run_id: run_id,
            runner_id: "homeboy-lab",
            phase: "materializing",
            remote_workspace: None,
            source_checkout: None,
            durable_plan: Some(&plan),
        },
        &stub_lab_offload_submission,
    )
    .expect("persist pre-submission materialization");

    // A setup phase may run longer than the handoff lease because no complete
    // request has crossed the durable submission boundary yet.
    assert!(materializing.lab_handoff().is_none());
    let hydrating = record_lab_offload_phase_with_submission_in_store(
        &lifecycle_store,
        LabOffloadPhaseRecord {
            requested_run_id: run_id,
            runner_id: "homeboy-lab",
            phase: "hydrating",
            remote_workspace: Some("/runner/workspace/homeboy"),
            source_checkout: None,
            durable_plan: Some(&plan),
        },
        &stub_lab_offload_submission,
    )
    .expect("long setup remains controller-owned");
    assert_eq!(hydrating.state(), RunExecutionState::Queued);
    assert_eq!(hydrating.runner_phase().phase.as_deref(), Some("hydrating"));

    let cancelled = cancel_run_in_store(
        &lifecycle_store,
        run_id,
        Some("controller cancelled during setup"),
    )
    .expect("terminalize setup record");
    let after_terminal_phase = record_lab_offload_phase_with_submission_in_store(
        &lifecycle_store,
        LabOffloadPhaseRecord {
            requested_run_id: run_id,
            runner_id: "homeboy-lab",
            phase: "provider_dispatch",
            remote_workspace: Some("/runner/workspace/homeboy"),
            source_checkout: None,
            durable_plan: Some(&plan),
        },
        &stub_lab_offload_submission,
    )
    .expect("terminal phase write is a no-op");
    assert_eq!(after_terminal_phase, cancelled);
    assert!(after_terminal_phase.lab_handoff().is_none());
}

#[test]
fn terminal_lab_artifact_attachment_skips_missing_controller_plan_and_preserves_runner_identity() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id: "agent-task-late-artifact",
            runner_id: "homeboy-lab",
            runner_job_id: "job-original",
            remote_workspace: "/home/lab/agent-task-runs/agent-task-late-artifact",
            remote_command: &command,
        },
    )
    .expect("running proxy");
    let mut record = reconcile_status_in_store(
        &lifecycle_store,
        "agent-task-late-artifact",
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("status")
    .record;
    apply_runner_job_terminal_state(
        &mut record,
        homeboy_core::api_jobs::JobStatus::Succeeded,
        &[],
    );
    lifecycle_store
        .write_record(&record)
        .expect("terminal record");
    std::fs::remove_file(&record.plan_path).expect("remove controller plan");

    let attached = record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id: "agent-task-late-artifact",
            runner_id: "homeboy-lab",
            runner_job_id: "job-original",
            remote_workspace: "/home/lab/agent-task-runs/agent-task-late-artifact",
            remote_command: &command,
        },
    )
    .expect("late attachment leaves terminal proxy intact");

    assert_eq!(attached.state(), RunExecutionState::Succeeded);
    assert_eq!(attached.runner_id(), Some("homeboy-lab"));
    assert_eq!(attached.runner_job_id(), Some("job-original"));
}

#[test]
fn queued_runner_child_reports_fifo_capacity_ownership_before_its_claim() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    let mut record = record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id: "agent-task-queued-capacity",
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
        },
    )
    .expect("queued proxy");
    let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
    snapshot.job.status = homeboy_core::api_jobs::JobStatus::Queued;
    snapshot.job.target_runner_id = Some("homeboy-lab".to_string());
    snapshot.events.clear();

    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("queued reconciliation");

    assert_eq!(record.state(), RunExecutionState::Running);
    assert_eq!(
        record.runner_phase().phase.as_deref(),
        Some("waiting_for_capacity")
    );
    let execution = record.provider_execution();
    assert_eq!(execution.state, Some(ProviderState::Queued));
    assert_eq!(execution.runner_job_last_seen_at, record.updated_at);
    assert_eq!(
        execution.runner_queue,
        Some(RunnerQueue {
            state: RunnerQueueState::WaitingForCapacity,
            owner_runner_id: Some("homeboy-lab".to_string()),
        })
    );
    assert!(record.waiting_for_runner_capacity());

    snapshot.job.status = homeboy_core::api_jobs::JobStatus::Running;
    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("claim reconciliation");
    assert_eq!(record.runner_phase().phase.as_deref(), Some("executing"));
    assert_eq!(
        record.provider_execution().state,
        Some(ProviderState::Active)
    );
    assert!(!record.waiting_for_runner_capacity());
}

/// An accepted handoff names one run and one job. A snapshot naming another is
/// refused before anything is written, whatever else the snapshot proves.
#[test]
fn runner_snapshot_of_another_job_or_run_is_refused_without_mutation() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    let mut record = record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id: "agent-task-disconnected-child",
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
        },
    )
    .expect("accepted detached handoff");
    let before = record.clone();

    let another_job =
        uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000999").expect("job id");
    let mut running_job = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
    running_job.job.id = another_job;
    running_job.job.status = homeboy_core::api_jobs::JobStatus::Running;
    running_job.job.target_runner_id = Some("homeboy-lab".to_string());
    running_job.events.clear();
    let mut cancelled_job = pre_provider_cancellation_snapshot();
    cancelled_job.job.id = another_job;
    for event in &mut cancelled_job.events {
        event.job_id = another_job;
    }
    let mut child_of_another_run = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
    child_of_another_run.events[0]
        .data
        .as_mut()
        .expect("event data")["identity"]["persisted_run_id"] = json!("another-controller-run");

    for (name, snapshot, field) in [
        ("another running job", running_job, "runner_job_id"),
        (
            "another job cancelled before its provider",
            cancelled_job,
            "runner_job_id",
        ),
        (
            "terminal child of another run",
            child_of_another_run,
            "runner_lifecycle_identity",
        ),
    ] {
        let error = match reconcile_runner_job_snapshot_in_store(
            &lifecycle_store,
            &mut record,
            &snapshot,
        ) {
            Ok(()) => panic!("{name}: snapshot must be refused"),
            Err(error) => error,
        };
        assert_eq!(error.code, ErrorCode::ValidationInvalidArgument, "{name}");
        assert_eq!(error.details["field"], field, "{name}");
        if field == "runner_job_id" {
            assert!(
                error.message.contains("does not match controller job"),
                "{name}: {}",
                error.message
            );
        }
        assert_eq!(record, before, "{name}");
        assert_eq!(
            lifecycle_store
                .read_record(&record.run_id)
                .expect("stored run"),
            before,
            "{name}"
        );
        assert!(
            lifecycle_store.read_aggregate(&record.run_id).is_err(),
            "{name}"
        );
    }
}

#[test]
fn transport_only_reconciliation_stays_pending_until_foreground_projection_or_inner_aggregate() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "foreground-transport-only";
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    let inner_patch = b"late aggregate patch";
    let inner_patch_sha256 = format!("{:x}", sha2::Sha256::digest(inner_patch));
    let finalized_dir = lifecycle_store.artifact_root().join("executor-finalized");
    std::fs::create_dir_all(&finalized_dir).expect("controller finalized artifact directory");
    std::fs::write(finalized_dir.join("inner-patch"), inner_patch)
        .expect("controller finalized artifact bytes");
    let mut record = record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
        },
    )
    .expect("running proxy");

    // The outer daemon envelope has no captured patch, so its terminal
    // transport result alone cannot represent the inner agent-task output.
    let mut transport_only = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
    transport_only.events.clear();
    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &transport_only)
        .expect("transport-only terminal result");
    assert_eq!(record.state(), RunExecutionState::Running);
    assert_eq!(
        record.runner_phase().phase.as_deref(),
        Some("awaiting_runner_synchronization")
    );
    assert!(matches!(
        record.runner_synchronization(),
        Some(RunnerSynchronization::Pending)
    ));
    assert!(artifacts_in_store(&lifecycle_store, &record.run_id)
        .expect("transport-only artifacts")
        .artifacts
        .is_empty());

    assert!(project_terminal_runner_result_in_store(
        &lifecycle_store,
        &record.run_id,
        &transport_only
    )
    .expect("foreground transport result projects the explicit run"));
    assert_eq!(record.state(), RunExecutionState::Running);
    let projected = reconcile_status_in_store(
        &lifecycle_store,
        &record.run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("foreground terminal projection")
    .record;
    assert_eq!(projected.state(), RunExecutionState::Succeeded);
    assert!(matches!(
        projected.runner_synchronization(),
        Some(RunnerSynchronization::Projected { .. })
    ));
    record = projected;

    let mut aggregate = succeeded_aggregate(&test_plan());
    aggregate.outcomes[0].artifacts.push(AgentTaskArtifact {
        schema: crate::agent_task::AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
        id: "inner-patch".to_string(),
        kind: "patch".to_string(),
        name: Some("candidate.patch".to_string()),
        label: None,
        role: Some("patch".to_string()),
        semantic_key: None,
        path: Some("artifacts/candidate.patch".to_string()),
        url: Some(format!(
            "homeboy://agent-task/run/{run_id}/artifacts#task=task-a&artifact=inner-patch"
        )),
        mime: Some("text/x-diff".to_string()),
        size_bytes: Some(inner_patch.len() as u64),
        sha256: Some(inner_patch_sha256.clone()),
        metadata: Value::Null,
    });
    let mut lifecycle_snapshot = terminal_child_snapshot(&aggregate);
    let identity = &mut lifecycle_snapshot.events[0]
        .data
        .as_mut()
        .expect("lifecycle event data")["identity"];
    identity["run_id"] = json!(run_id);
    identity["persisted_run_id"] = json!(run_id);
    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &lifecycle_snapshot)
        .expect("late inner lifecycle evidence is adopted");

    let artifacts =
        artifacts_in_store(&lifecycle_store, &record.run_id).expect("controller-visible artifacts");
    assert_eq!(artifacts.artifacts.len(), 1);
    assert_eq!(artifacts.artifacts[0].id, "inner-patch");
    assert_eq!(
        artifacts.artifacts[0].size_bytes,
        Some(inner_patch.len() as u64)
    );
    assert_eq!(
        artifacts.artifacts[0].sha256.as_deref(),
        Some(inner_patch_sha256.as_str())
    );
    assert_eq!(
        lifecycle_store
            .read_aggregate(&record.run_id)
            .expect("persisted inner aggregate")
            .outcomes[0]
            .artifacts[0]
            .sha256
            .as_deref(),
        Some(inner_patch_sha256.as_str())
    );
}

#[test]
fn foreground_terminal_daemon_projection_finishes_success_and_failure_runs_once() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    for (run_id, daemon_status, expected_run, expected_task, expected_execution_status) in [
        (
            "foreground-daemon-success",
            homeboy_core::api_jobs::JobStatus::Succeeded,
            RunExecutionState::Succeeded,
            ControlPlaneState::Succeeded,
            "succeeded",
        ),
        (
            "foreground-daemon-failure",
            homeboy_core::api_jobs::JobStatus::Failed,
            RunExecutionState::Failed,
            ControlPlaneState::Failed,
            "failed",
        ),
    ] {
        record_detached_lab_run_in_store(
            &lifecycle_store,
            DetachedLabRunRecord {
                run_id,
                runner_id: "homeboy-lab",
                runner_job_id: "00000000-0000-0000-0000-000000000123",
                remote_workspace: "/runner/workspace/repo",
                remote_command: &command,
            },
        )
        .expect("accepted detached handoff");
        let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
        snapshot.job.status = daemon_status;
        snapshot.events.clear();

        assert!(
            project_terminal_runner_result_in_store(&lifecycle_store, run_id, &snapshot)
                .expect("foreground daemon result is projected")
        );
        assert!(
            !project_terminal_runner_result_in_store(&lifecycle_store, run_id, &snapshot)
                .expect("repeated terminal result is idempotent")
        );

        let projected = reconcile_status_in_store(
            &lifecycle_store,
            run_id,
            AgentTaskStatusOptions::default(),
            false,
        )
        .expect("terminal durable run")
        .record;
        assert_eq!(projected.state(), expected_run);
        assert_eq!(projected.tasks[0].state(), expected_task);
        assert_eq!(projected.lifecycle.execution.state, expected_run.into());
        assert!(projected.lifecycle.execution.finished_at.is_some());
        assert_eq!(
            projected
                .runner_job_status()
                .map(|status| status.as_str())
                .unwrap_or_default(),
            json!(daemon_status)
        );
        assert_eq!(
            projected.runner_execution_status().unwrap_or_default(),
            expected_execution_status
        );
        assert!(projected.state().is_terminal());
        assert!(matches!(
            projected.runner_synchronization(),
            Some(RunnerSynchronization::Projected { .. })
        ));
    }
}

#[test]
fn runner_disconnect_adopts_terminal_receipt() {
    use homeboy_core::api_jobs::{JobStatus, RunnerJobLogSnapshot};

    struct DroppedTransport {
        job: Arc<Mutex<RunnerJobLogSnapshot>>,
        // None is down; Some(false) can reconnect; Some(true) is connected.
        transport: Arc<Mutex<Option<bool>>>,
    }

    impl RunnerContinuationProvider for DroppedTransport {
        fn runner_job_log_snapshot(
            &self,
            runner_id: &str,
            job_id: &str,
        ) -> Result<RunnerJobLogSnapshot> {
            assert_eq!(runner_id, "homeboy-lab");
            if !self.is_runner_connected(runner_id) {
                return Err(Error::internal_unexpected("transport down"));
            }
            let snapshot = self.job.lock().unwrap().clone();
            assert_eq!(snapshot.job.id.to_string(), job_id);
            Ok(snapshot)
        }

        fn is_runner_connected(&self, _: &str) -> bool {
            *self.transport.lock().unwrap() == Some(true)
        }

        fn reconnect_runner(&self, runner_id: &str) -> bool {
            assert_eq!(runner_id, "homeboy-lab");
            let mut transport = self.transport.lock().unwrap();
            if transport.is_none() {
                return false;
            }
            *transport = Some(true);
            true
        }

        fn run_continuation_exec(&self, _: &str, _: &str, _: &[String], _: &str) -> Result<i32> {
            panic!("reconciliation must not submit replacement work")
        }
    }

    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let run_id = "agent-task-disconnected-child";
        let mut aggregate = succeeded_aggregate(&test_plan());
        aggregate.totals.succeeded = 0;
        aggregate.totals.failed = 1;
        aggregate.outcomes[0].status = AgentTaskOutcomeStatus::Failed;
        aggregate.outcomes[0].summary = Some("runner gate verdict".into());
        let mut terminal = terminal_child_snapshot(&aggregate);
        terminal.job.status = JobStatus::Failed;
        let job_id = terminal.job.id.to_string();
        record_detached_lab_run_in_store(
            &store,
            DetachedLabRunRecord {
                run_id,
                runner_id: "homeboy-lab",
                runner_job_id: &job_id,
                remote_workspace: "/runner/workspace/repo",
                remote_command: &["homeboy".into(), "agent-task".into()],
            },
        )
        .expect("accepted Lab job");
        let mut running = terminal.clone();
        running.job.status = JobStatus::Running;
        running.events.clear();
        let job = Arc::new(Mutex::new(running));
        let transport = Arc::new(Mutex::new(Some(true)));
        let _provider = RunnerContinuationTestGuard::install(Box::new(DroppedTransport {
            job: Arc::clone(&job),
            transport: Arc::clone(&transport),
        }));
        let reconcile = || {
            reconcile_status_in_store(&store, run_id, Default::default(), true)
                .expect("reconcile original accepted job")
                .record
        };
        assert_eq!(reconcile().state(), RunExecutionState::Running);
        *transport.lock().unwrap() = None;
        *job.lock().unwrap() = terminal;
        assert!(reconcile().runner_disconnected());
        assert!(store.read_aggregate(run_id).is_err());

        // Network access returns, but no controller tunnel exists until the
        // next reconciliation pass reconnects on its own.
        *transport.lock().unwrap() = Some(false);
        let record = reconcile();
        assert_eq!(record.state(), RunExecutionState::Failed);
        assert_eq!(record.runner_job_id(), Some(job_id.as_str()));
        assert!(!record.runner_disconnected());
        assert_eq!(store.read_aggregate(run_id).unwrap(), aggregate);
    });
}

#[test]
fn gate_terminal_wait_adopts_succeeded_receipt_after_disconnect() {
    use crate::agent_task_gate::placement::{
        LabGateReceipt, LabGateRequest, LAB_GATE_RECEIPT_SCHEMA,
    };
    use crate::agent_task_gate::AgentTaskGateStatus;
    use homeboy_core::api_jobs::{JobStatus, RunnerJobLogSnapshot};
    use homeboy_core::runner_job_execution_context::RunnerJobExecutionContext;

    struct GateTransport {
        state: Mutex<GateTransportState>,
        terminal: RunnerJobLogSnapshot,
    }

    enum GateTransportState {
        DisconnectedWhileRunning,
        FinishedWhileDisconnected,
        Reconnected,
    }

    impl RunnerContinuationProvider for GateTransport {
        fn runner_job_log_snapshot(
            &self,
            runner_id: &str,
            job_id: &str,
        ) -> Result<RunnerJobLogSnapshot> {
            assert_eq!(runner_id, "homeboy-lab");
            assert_eq!(job_id, self.terminal.job.id.to_string());
            let mut state = self.state.lock().unwrap();
            match *state {
                GateTransportState::Reconnected => Ok(self.terminal.clone()),
                _ => {
                    *state = GateTransportState::FinishedWhileDisconnected;
                    Err(Error::internal_unexpected("transport down"))
                }
            }
        }

        fn is_runner_connected(&self, _: &str) -> bool {
            matches!(*self.state.lock().unwrap(), GateTransportState::Reconnected)
        }

        fn reconnect_runner(&self, runner_id: &str) -> bool {
            assert_eq!(runner_id, "homeboy-lab");
            let mut state = self.state.lock().unwrap();
            assert!(matches!(
                *state,
                GateTransportState::FinishedWhileDisconnected
            ));
            *state = GateTransportState::Reconnected;
            true
        }

        fn run_continuation_exec(&self, _: &str, _: &str, _: &[String], _: &str) -> Result<i32> {
            panic!("terminal_wait must not resubmit the gate")
        }
    }

    let request: LabGateRequest = serde_json::from_value(json!({
        "schema": "homeboy/agent-task-lab-gate-request/v2",
        "runner_id": "homeboy-lab", "candidate": {"kind": "non_git", "disposition": "fixture"},
        "index": 1, "argv": ["true"], "label": "gate", "visibility": "visible",
        "reveal_policy": "full_evidence", "environment": {}, "package_artifacts": [],
        "timeout_seconds": 30, "no_progress_timeout_seconds": 30,
    }))
    .unwrap();
    let mut terminal = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
    let job_id = terminal.job.id.to_string();
    let context = RunnerJobExecutionContext::direct_daemon(
        Some("lab-gate-reconnect"),
        &request.runner_id,
        &job_id,
        "homeboy",
        "reservation",
    )
    .unwrap();
    let receipt = json!({
        "schema": LAB_GATE_RECEIPT_SCHEMA, "request_sha256": request.identity().unwrap(),
        "candidate": request.candidate, "execution_context": context.evidence_record().unwrap(),
        "report": {"id": "gate-1", "status": "succeeded", "command": ["true"], "exit_code": 0},
    });
    terminal.events[0].kind = JobEventKind::Result;
    terminal.events[0].data = Some(json!({"exit_code": 0, "receipt": receipt}));

    // The original gate finishes during the outage. No snapshot is readable
    // until the provider restores the transport in terminal_wait.
    let _provider = RunnerContinuationTestGuard::install(Box::new(GateTransport {
        state: Mutex::new(GateTransportState::DisconnectedWhileRunning),
        terminal,
    }));
    let observed = read_in_flight_gate_job(&request.runner_id, &job_id)
        .expect("terminal_wait reconciles the gate")
        .expect("reconnect makes the original job readable");
    assert_eq!(observed.job.status, JobStatus::Succeeded);
    let receipt: LabGateReceipt =
        serde_json::from_value(observed.events[0].data.as_ref().unwrap()["receipt"].clone())
            .unwrap();
    request
        .verify_terminal_receipt(
            &receipt,
            &observed.job,
            &job_id,
            "lab-gate-reconnect",
            observed.events[0].data.as_ref().unwrap()["exit_code"].as_i64(),
        )
        .unwrap();
    assert_eq!(receipt.report.status, AgentTaskGateStatus::Succeeded);
}

#[test]
fn scoped_reconcile_repairs_authoritative_terminal_runner_projection_idempotently() {
    with_isolated_home(|_| {
        let run_id = "cook-9773-attempt-1-caller-loss";
        let plan = test_plan();
        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        record_detached_lab_run(DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        })
        .expect("daemon acceptance persists the runner identity before caller loss");

        let mut aggregate = succeeded_aggregate(&plan);
        aggregate.totals.succeeded = 0;
        aggregate.totals.candidate_recoverable = 1;
        aggregate.outcomes[0].status = AgentTaskOutcomeStatus::CandidateRecoverable;
        aggregate.outcomes[0].summary = Some("one recoverable patch candidate".to_string());
        let mut snapshot = terminal_child_snapshot(&aggregate);
        snapshot.events[0].data.as_mut().expect("event data")["identity"]["run_id"] = json!(run_id);
        snapshot.events[0].data.as_mut().expect("event data")["identity"]["persisted_run_id"] =
            json!(run_id);
        let _provider = RunnerContinuationTestGuard::install(Box::new(TerminalSnapshotProvider {
            snapshot: Mutex::new(Some(snapshot)),
        }));

        // The controller process disappeared after acceptance and before it
        // received the aggregate. The local aggregate is intentionally absent.
        assert!(store::read_aggregate(run_id).is_err());

        let report = reconcile_run(run_id, false).expect("reconcile stale projection");
        assert_eq!(report.considered, 0);
        assert_eq!(report.reconciled, 0);

        let terminal = reconcile_status(run_id).expect("authoritative aggregate imported");
        assert_eq!(terminal.state(), RunExecutionState::CandidateRecoverable);
        assert_eq!(terminal.runner_id(), Some("homeboy-lab"));
        assert_eq!(
            terminal.runner_job_id(),
            Some("00000000-0000-0000-0000-000000000123")
        );
        assert!(store::read_aggregate(run_id).is_ok());
        assert!(artifacts(run_id)
            .expect("terminal artifacts mirrored")
            .evidence_refs
            .iter()
            .any(|evidence| evidence.kind == "executor-input"));

        let repeated = reconcile_run(run_id, false).expect("idempotent terminal reconcile");
        assert_eq!(repeated.considered, 0);
        assert_eq!(
            reconcile_status(run_id)
                .expect("terminal state retained")
                .state(),
            RunExecutionState::CandidateRecoverable
        );
    });
}

#[test]
fn status_recovers_evicted_terminal_runner_job_from_durable_observation_once() {
    with_isolated_home(|_| {
        let run_id = "cook-9969-evicted-terminal-observation";
        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        record_detached_lab_run(DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        })
        .expect("accepted runner handoff");

        let mut aggregate = succeeded_aggregate(&test_plan());
        aggregate.outcomes[0]
            .evidence_refs
            .push(AgentTaskEvidenceRef {
                kind: "transcript".to_string(),
                uri: "file:///runner/private/transcript.json".to_string(),
                label: Some("Runner transcript".to_string()),
            });
        let mut snapshot = terminal_child_snapshot(&aggregate);
        // The record keeps the terminal result, which carries the lifecycle event.
        snapshot.events[0].kind = JobEventKind::Result;
        snapshot.events[0].data.as_mut().expect("event data")["identity"]["run_id"] = json!(run_id);
        snapshot.events[0].data.as_mut().expect("event data")["identity"]["persisted_run_id"] =
            json!(run_id);
        rewrite_record_for_test(run_id, |record| {
            record.set_runner_status_for_test(snapshot.job.status);
            record.observe_runner_job_events(
                &crate::agent_task_lifecycle::SealedWrite::for_test(),
                &snapshot.events,
            );
        })
        .expect("persist terminal daemon observation before controller restart");

        // The active daemon store no longer has this job. Recovery must use the
        // terminal observation persisted before eviction rather than terminalizing
        // the controller projection as a missing live job.
        let _provider = RunnerContinuationTestGuard::install(Box::new(ConnectedRunnerProvider));
        let recovered = reconcile_status(run_id).expect("recover terminal observation");
        assert_eq!(recovered.state(), RunExecutionState::Succeeded);
        assert!(store::read_aggregate(run_id).is_ok());

        let recovered_aggregate = store::read_aggregate(run_id).expect("recovered aggregate");
        assert!(recovered_aggregate.outcomes[0].evidence_refs[0]
            .uri
            .starts_with("homeboy://agent-task/run/"));
        let mut repeated_record = store::read_record(run_id).expect("recovered record");
        assert!(!project_persisted_terminal_runner_events_in_store(
            &test_lifecycle_store(),
            &mut repeated_record
        )
        .expect("terminal projection is exactly once"));
        let repeated = reconcile_status(run_id).expect("idempotent recovery");
        assert_eq!(repeated.state(), RunExecutionState::Succeeded);
        assert_eq!(
            store::read_aggregate(run_id).expect("recovered aggregate remains stable"),
            recovered_aggregate
        );
    });
}

#[test]
fn lifecycle_runner_projection_compacts_remote_result_after_crash_recovery() {
    with_isolated_home(|_| {
        let run_id = "cook-remote-result-crash-window";
        let aggregate = succeeded_aggregate(&test_plan());
        let snapshot = terminal_child_snapshot(&aggregate);
        let job_id = snapshot.job.id;
        record_detached_lab_run(DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: &job_id.to_string(),
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &["homeboy".into(), "agent-task".into(), "run-plan".into()],
        })
        .expect("accepted remote runner job");

        let stdout = serde_json::to_string_pretty(&json!({
            "schema": "homeboy/command-result/v3",
            "command": "agent-task",
            "success": true,
            "exit_code": 0,
            "data": aggregate,
            "runner_diagnostic_output": "runner diagnostic line\n".repeat(4000),
        }))
        .unwrap();
        assert!(stdout.len() >= 80 * 1024);
        let mut result = snapshot.events[0].clone();
        result.kind = JobEventKind::Result;
        result.data = Some(json!({"stdout": stdout, "exit_code": 0, "status": "succeeded"}));
        rewrite_record_for_test(run_id, |record| {
            record.set_runner_status_for_test(snapshot.job.status);
            record.observe_runner_job_events(
                &crate::agent_task_lifecycle::SealedWrite::for_test(),
                std::slice::from_ref(&result),
            );
        })
        .expect("persist terminal result before aggregate projection");

        let store = test_lifecycle_store();
        assert!(store.job_ledger().unwrap().job(job_id).unwrap().is_none());
        assert!(store.read_aggregate(run_id).is_err());
        let pending = store.read_record(run_id).unwrap();
        let terminal = pending.runner_job_terminal().unwrap();
        assert_eq!(
            terminal.result.as_ref().unwrap().data.as_ref().unwrap()["stdout"],
            stdout
        );

        let _provider = RunnerContinuationTestGuard::install(Box::new(ConnectedRunnerProvider));
        assert_eq!(
            reconcile_status(run_id).unwrap().state(),
            RunExecutionState::Succeeded
        );
        assert_eq!(store.read_aggregate(run_id).unwrap(), aggregate);
        let stored = store
            .open_observation_readonly()
            .unwrap()
            .get_run(run_id)
            .unwrap()
            .unwrap();
        let bytes = serde_json::to_vec(&stored.metadata_json).unwrap().len();
        assert!(
            bytes < 16 * 1024,
            "recovered metadata_json is {bytes} bytes"
        );
        let settled = store.read_record(run_id).unwrap();
        let terminal = settled.runner_job_terminal().unwrap();
        let result = terminal.result.as_ref().unwrap().data.as_ref().unwrap();
        assert_eq!(result["exit_code"], 0);
        assert_eq!(result["status"], "succeeded");
        let tail = result["stdout"].as_str().unwrap();
        assert!(!tail.is_empty() && tail.len() <= 2048 && stdout.ends_with(tail));
    });
}

fn typed_pre_provider_runner_failure_snapshot(
    status: homeboy_core::api_jobs::JobStatus,
) -> homeboy_core::api_jobs::RunnerJobLogSnapshot {
    let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
    snapshot.job.status = status;
    snapshot.job.finished_at_ms = None;
    snapshot.events = vec![homeboy_core::api_jobs::JobEvent {
        sequence: 7,
        job_id: snapshot.job.id,
        kind: JobEventKind::Error,
        timestamp_ms: 2,
        message: Some("failed to materialize runner workspace".to_string()),
        data: Some(json!({
            "phase": "local_child_worker_failed_before_child_identity",
            "error": "IO error: failed to materialize runner workspace",
            "error_code": "internal.io_error",
            "error_details": {
                "context": "persist runner execution context",
            },
        })),
    }];
    snapshot
}

fn pre_provider_cancellation_snapshot() -> homeboy_core::api_jobs::RunnerJobLogSnapshot {
    let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
    snapshot.job.status = homeboy_core::api_jobs::JobStatus::Cancelled;
    snapshot.job.target_runner_id = Some("homeboy-lab".to_string());
    snapshot.events = vec![
        homeboy_core::api_jobs::JobEvent {
            sequence: 1,
            job_id: snapshot.job.id,
            kind: JobEventKind::Status,
            timestamp_ms: 1,
            message: Some("remote runner job queued".to_string()),
            data: Some(json!({ "status": "queued" })),
        },
        homeboy_core::api_jobs::JobEvent {
            sequence: 2,
            job_id: snapshot.job.id,
            kind: JobEventKind::Status,
            timestamp_ms: 2,
            message: Some("cancel requested via HTTP API".to_string()),
            data: Some(json!({ "status": "cancelled" })),
        },
    ];
    snapshot.job.event_count = snapshot.events.len();
    snapshot
}

#[test]
fn verified_pre_provider_runner_cancellation_terminalizes_and_replays_idempotently() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    let run_id = "cook-14599-attempt-cancelled-before-provider";
    let mut record = record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        },
    )
    .expect("accepted detached handoff");
    let snapshot = pre_provider_cancellation_snapshot();

    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("verified pre-provider cancellation projects");
    let first = record.clone();

    assert_eq!(record.state(), RunExecutionState::Cancelled);
    assert_eq!(record.tasks[0].state(), ControlPlaneState::Cancelled);
    assert_eq!(
        record
            .runner_job_status()
            .map(|status| status.as_str())
            .unwrap_or_default(),
        "cancelled"
    );
    assert!(matches!(
        record.runner_synchronization(),
        Some(RunnerSynchronization::Projected { .. })
    ));
    assert!(record.state().is_terminal());
    assert_eq!(
        record
            .runner_job_terminal()
            .expect("runner job terminal")
            .event_count,
        snapshot.events.len()
    );
    assert!(record.metadata().get("runner_job_events").is_none());
    assert_eq!(
        record.cancellation().unwrap().provenance.as_ref().unwrap()["cause"],
        "pre_provider_cancellation"
    );
    let events = logs_in_store(&lifecycle_store, run_id)
        .expect("cancellation event projection")
        .events;
    assert!(events.iter().any(|event| {
        event.kind == "run.cancelled"
            && event.data["provenance"]["cause"] == "pre_provider_cancellation"
    }));
    assert!(lifecycle_store.read_aggregate(run_id).is_err());

    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("terminal cancellation replay is a no-op");
    assert_eq!(record, first);
    assert_eq!(
        reconcile_status_in_store(
            &lifecycle_store,
            run_id,
            AgentTaskStatusOptions::default(),
            false,
        )
        .expect("terminal status")
        .record
        .state(),
        RunExecutionState::Cancelled
    );
}

/// #15718: the reconciler holds a snapshot read before another writer
/// terminalized the run. Projecting a verified pre-provider cancellation from
/// that stale snapshot used to commit it whole, replacing the concurrent
/// terminal outcome and its evidence: a `Cancelled` write over a `Failed` row
/// is terminal-over-terminal, which the SQL `running` guard never refused.
#[test]
fn stale_snapshot_pre_provider_cancellation_cannot_overwrite_a_concurrent_terminal_failure() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    let run_id = "cook-15718-stale-cancellation-snapshot";
    let mut stale = record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        },
    )
    .expect("accepted detached handoff");
    assert_eq!(stale.state(), RunExecutionState::Running);

    // Another writer terminalizes the run after the reconciler's read.
    lifecycle_store
        .rewrite_record_for_test(run_id, |record| {
            record.controller_record_for_test().failure =
                Some(crate::agent_task_lifecycle::CookControllerFailure::new(
                    json!({ "reason": "concurrent writer: controller failure" }),
                ));
            set_run_state(record, RunExecutionState::Failed);
        })
        .expect("concurrent terminal write");

    reconcile_runner_job_snapshot_in_store(
        &lifecycle_store,
        &mut stale,
        &pre_provider_cancellation_snapshot(),
    )
    .expect("a superseded projection is not an error");

    let stored = lifecycle_store.read_record(run_id).expect("settled record");
    assert_eq!(
        stored.state(),
        RunExecutionState::Failed,
        "lost update: a stale runner snapshot replaced the concurrent terminal state"
    );
    assert_eq!(
        stored.controller_failure().unwrap().diagnostic["reason"],
        "concurrent writer: controller failure",
        "lost update: the concurrent terminal evidence was erased"
    );
    assert!(
        stored
            .cancellation()
            .and_then(|c| c.provenance.as_ref())
            .is_none(),
        "the stale cancellation must write nothing: {:?}",
        stored.cancellation().and_then(|c| c.provenance.as_ref())
    );
    assert_eq!(
        stale, stored,
        "the caller adopts the stored terminal record instead of its stale copy"
    );
}

/// A cancellation snapshot that does not prove the provider never started
/// (the runner reported a start, or the event history is truncated) stays
/// pending instead of terminalizing without an inner aggregate.
#[test]
fn unproven_pre_provider_cancellation_stays_pending_without_an_inner_aggregate() {
    type Mutate = fn(&mut homeboy_core::api_jobs::RunnerJobLogSnapshot);
    let cases: [(&str, Mutate); 2] = [
        ("cook-14599-cancelled-after-start", |snapshot| {
            snapshot.events.insert(
                1,
                homeboy_core::api_jobs::JobEvent {
                    sequence: 2,
                    job_id: snapshot.job.id,
                    kind: JobEventKind::Status,
                    timestamp_ms: 2,
                    message: Some("runner job started".to_string()),
                    data: Some(json!({ "status": "running" })),
                },
            );
            snapshot.events[2].sequence = 3;
            snapshot.job.event_count = snapshot.events.len();
        }),
        ("cook-14599-truncated-cancellation-history", |snapshot| {
            snapshot.job.event_count = 3;
        }),
    ];
    for (run_id, mutate) in cases {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        let mut record = record_detached_lab_run_in_store(
            &lifecycle_store,
            DetachedLabRunRecord {
                run_id,
                runner_id: "homeboy-lab",
                runner_job_id: "00000000-0000-0000-0000-000000000123",
                remote_workspace: "/runner/workspace/homeboy",
                remote_command: &command,
            },
        )
        .expect("accepted detached handoff");
        let mut snapshot = pre_provider_cancellation_snapshot();
        mutate(&mut snapshot);

        reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
            .expect("ambiguous terminal transport stays pending");
        assert_eq!(record.state(), RunExecutionState::Running, "{run_id}");
        assert!(matches!(
            record.runner_synchronization(),
            Some(RunnerSynchronization::Pending)
        ));
        assert!(lifecycle_store.read_aggregate(&record.run_id).is_err());
    }
}

#[test]
fn typed_pre_provider_failure_outranks_stale_runner_status_and_terminalizes_once() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];

    for (run_id, stale_status, reservation_expired) in [
        (
            "cook-13965-attempt-queued",
            homeboy_core::api_jobs::JobStatus::Queued,
            false,
        ),
        (
            "cook-13965-attempt-running",
            homeboy_core::api_jobs::JobStatus::Running,
            false,
        ),
        (
            "cook-18353-reservation-expired",
            homeboy_core::api_jobs::JobStatus::Failed,
            true,
        ),
    ] {
        let mut record = record_detached_lab_run_in_store(
            &lifecycle_store,
            DetachedLabRunRecord {
                run_id,
                runner_id: "homeboy-lab",
                runner_job_id: "00000000-0000-0000-0000-000000000123",
                remote_workspace: "/runner/workspace/homeboy",
                remote_command: &command,
            },
        )
        .expect("accepted detached handoff");
        let mut snapshot = typed_pre_provider_runner_failure_snapshot(stale_status);
        if reservation_expired {
            snapshot.events[0].kind = homeboy_core::api_jobs::JobEventKind::Result;
            snapshot.events[0].data = Some(json!({
                "status": "failed",
                "reason": "local_child_reservation_expired",
                "retryable": true,
                "reservation_id": "expired-reservation",
                "reservation_expires_at_ms": 1,
            }));
        }

        reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
            .expect("typed terminal failure outranks stale status");
        let aggregate = lifecycle_store
            .read_aggregate(run_id)
            .expect("failed aggregate is durable");

        assert_eq!(record.state(), RunExecutionState::Failed);
        assert_eq!(record.tasks[0].state(), ControlPlaneState::Failed);
        assert_eq!(
            record.runner_phase().phase.as_deref(),
            Some("lab_runner_job_pre_provider")
        );
        assert_eq!(
            record.runner_phase().failure()["error_code"],
            if reservation_expired {
                "internal.unexpected"
            } else {
                "internal.io_error"
            }
        );
        assert_eq!(
            crate::agent_task_lifecycle::CookRunState::of(&record)
                .status
                .cook_status(),
            Some(homeboy_core::cook_status::CookStatus::PreExecutionFailure)
        );
        assert_eq!(record.provider_executions_consumed(), 0);
        assert_eq!(
            record
                .runner_job_status()
                .map(|status| status.as_str())
                .unwrap_or_default(),
            "failed"
        );
        assert!(matches!(
            record.runner_synchronization(),
            Some(RunnerSynchronization::Projected {
                error_sequence: Some(_)
            })
        ));
        assert_eq!(
            record
                .runner_phase()
                .managed_recovery
                .as_ref()
                .unwrap()
                .command,
            format!("homeboy agent-task retry {run_id} --run")
        );

        reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
            .expect("repeated terminal snapshot is a no-op");
        assert_eq!(
            lifecycle_store
                .read_aggregate(run_id)
                .expect("aggregate remains durable"),
            aggregate
        );
        assert_eq!(
            record
                .runner_job_terminal()
                .expect("runner job terminal")
                .event_count,
            1
        );
    }
}

#[test]
fn typed_runner_failure_preserves_existing_provider_progress() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    let run_id = "cook-13965-attempt-provider-progress";
    let mut record = record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        },
    )
    .expect("accepted detached handoff");
    record
        .provider_handles_for_test()
        .push(AgentTaskRunProviderHandle {
            kind: Default::default(),
            task_id: "task-a".to_string(),
            backend: "test".to_string(),
            provider_run_id: "provider-already-started".to_string(),
            stream_uri: None,
            state: Some(ControlPlaneState::Running),
            metadata: Value::Null,
        });
    lifecycle_store
        .write_record(&record)
        .expect("provider progress is durable");
    let snapshot =
        typed_pre_provider_runner_failure_snapshot(homeboy_core::api_jobs::JobStatus::Running);

    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("late transport failure preserves provider work");

    assert_eq!(record.state(), RunExecutionState::Running);
    assert_eq!(
        record.provider_handles()[0].provider_run_id,
        "provider-already-started"
    );
    assert!(record.candidate_acceptance().candidate_preserved);
    assert!(matches!(
        record.runner_synchronization(),
        Some(RunnerSynchronization::CandidatePreserved { .. })
    ));
    assert_ne!(
        record.runner_phase().phase.as_deref(),
        Some("lab_runner_job_pre_provider")
    );
    assert!(lifecycle_store.read_aggregate(run_id).is_err());

    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("repeated transport failure is a no-op");
    assert_eq!(record.state(), RunExecutionState::Running);
    assert_eq!(
        record.provider_handles()[0].provider_run_id,
        "provider-already-started"
    );
    assert!(record.candidate_acceptance().candidate_preserved);
    assert_eq!(
        record.runner_synchronization(),
        Some(RunnerSynchronization::CandidatePreserved { error_sequence: 7 })
    );
    assert!(lifecycle_store.read_aggregate(run_id).is_err());
}

#[test]
fn restart_recovers_persisted_typed_runner_failure_before_live_reconciliation() {
    with_isolated_home(|_| {
        let run_id = "cook-13965-attempt-restart";
        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        record_detached_lab_run(DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        })
        .expect("accepted detached handoff");
        let snapshot =
            typed_pre_provider_runner_failure_snapshot(homeboy_core::api_jobs::JobStatus::Queued);
        rewrite_record_for_test(run_id, |record| {
            record.set_runner_status_for_test(snapshot.job.status);
            record.observe_runner_job_events(
                &crate::agent_task_lifecycle::SealedWrite::for_test(),
                &snapshot.events,
            );
            record.runner_phase_for_test().phase = Some("provider_start".into());
        })
        .expect("persist contradictory pre-restart observation");

        let outcome = reconcile_status_in_store(
            &test_lifecycle_store(),
            run_id,
            AgentTaskStatusOptions::default(),
            false,
        )
        .expect("restart consumes durable terminal event");
        assert_eq!(outcome.record.state(), RunExecutionState::Failed);
        assert!(!outcome.runner_probe.performed);
        assert_eq!(
            outcome
                .record
                .runner_phase()
                .terminal_transport_recovery
                .as_ref()
                .unwrap(),
            "persisted_runner_job_error"
        );
        assert_eq!(
            outcome.record.runner_phase().failure()["phase"],
            outcome.record.runner_phase().phase.as_deref().unwrap()
        );
        assert_eq!(outcome.record.runner_phase().failure()["retryable"], true);

        for dry_run in [true, false] {
            let report = reconcile_run(run_id, dry_run).expect("terminal reconcile is a no-op");
            assert_eq!(report.considered, 0);
            assert_eq!(report.reconciled, 0);
            assert_eq!(report.failed, 0);
        }
        let repeated = reconcile_status(run_id).expect("terminal status remains stable");
        assert_eq!(repeated.state(), RunExecutionState::Failed);
        assert_eq!(
            repeated.runner_phase().phase.as_deref(),
            Some("lab_runner_job_pre_provider")
        );
    });
}

#[test]
fn stale_reconcile_keeps_an_accepted_runner_job_active_after_controller_owner_exit() {
    with_isolated_home(|_| {
        let run_id = "cook-9969-active-runner-after-owner-exit";
        let plan = test_plan();
        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        record_detached_lab_run(DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000009969",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        })
        .expect("daemon acceptance persists runner identity before owner exit");

        let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&plan));
        snapshot.job.id = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000009969")
            .expect("valid runner job id");
        snapshot.job.status = homeboy_core::api_jobs::JobStatus::Running;
        snapshot.events.clear();
        let _provider = RunnerContinuationTestGuard::install(Box::new(TerminalSnapshotProvider {
            snapshot: Mutex::new(Some(snapshot)),
        }));

        rewrite_record_for_test(run_id, |record| {
            record.set_runner_pid_for_test(u32::MAX);
        })
        .expect("persist dead controller owner");

        let report = reconcile_stale_active_runs(false).expect("reconcile active runner job");
        assert_eq!(report.considered, 0);
        assert_eq!(report.reconciled, 0);

        let active = store::read_record(run_id).expect("active runner projection retained");
        assert_eq!(active.state(), RunExecutionState::Running);
        assert_eq!(active.runner_id(), Some("homeboy-lab"));
        assert_eq!(
            active.runner_job_id(),
            Some("00000000-0000-0000-0000-000000009969")
        );
        assert!(!active.is_stale_running());
    });
}

#[test]
fn cancellation_race_projects_runner_success_instead_of_cancelling_controller_projection() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "cook-9969-cancel-success-race";
    let plan = test_plan();
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        },
    )
    .expect("accepted runner handoff");

    let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&plan));
    snapshot.events[0].data.as_mut().expect("event data")["identity"]["run_id"] = json!(run_id);
    snapshot.events[0].data.as_mut().expect("event data")["identity"]["persisted_run_id"] =
        json!(run_id);
    let expected_job_id = snapshot.job.id;
    let _cancel = super::cancellation::test_cancel_hook::install(Box::new(
        move |runner_id, runner_job_id, durable_run_id| {
            assert_eq!(runner_id, "homeboy-lab");
            assert_eq!(runner_job_id, expected_job_id.to_string());
            assert_eq!(durable_run_id, run_id);
            Ok((snapshot.job.clone(), snapshot.events.clone()))
        },
    ));

    let terminal = cancel_run_in_store(&lifecycle_store, run_id, Some("operator cancellation"))
        .expect("daemon terminal result wins cancellation race");
    assert_eq!(terminal.state(), RunExecutionState::Succeeded);
    assert_eq!(terminal.tasks[0].state(), ControlPlaneState::Succeeded);
    assert!(terminal
        .cancellation()
        .and_then(|c| c.reason.as_ref())
        .is_none());
    assert!(lifecycle_store.read_aggregate(run_id).is_ok());
}

#[test]
fn accepted_runner_cancellation_does_not_signal_a_controller_local_pid() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "cook-9969-runner-cancellation-authority";
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000009970",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        },
    )
    .expect("accepted runner handoff");

    let mut local_controller = Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("start controller-local sentinel");
    homeboy_core::test_support::with_isolated_home(|_| {
        let _config = homeboy_core::test_support::EnvVarGuard::set(
            homeboy_core::paths::HOMEBOY_CONFIG_ROOT_ENV,
            lifecycle_store.roots().config(),
        );
        let _data = homeboy_core::test_support::EnvVarGuard::set(
            homeboy_core::paths::HOMEBOY_DATA_DIR_ENV,
            lifecycle_store.roots().data(),
        );
        rewrite_record_for_test(run_id, |record| {
            record.set_runner_pid_for_test(local_controller.id());
        })
    })
    .expect("persist stale controller pid");

    let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
    snapshot.job.id =
        uuid::Uuid::parse_str("00000000-0000-0000-0000-000000009970").expect("valid runner job id");
    snapshot.job.status = homeboy_core::api_jobs::JobStatus::Cancelled;
    let _cancel = super::cancellation::test_cancel_hook::install(Box::new(
        move |runner_id, runner_job_id, durable_run_id| {
            assert_eq!(runner_id, "homeboy-lab");
            assert_eq!(runner_job_id, snapshot.job.id.to_string());
            assert_eq!(durable_run_id, run_id);
            Ok((snapshot.job.clone(), snapshot.events.clone()))
        },
    ));

    let cancelled = cancel_run_in_store(&lifecycle_store, run_id, Some("operator cancellation"))
        .expect("runner cancellation succeeds");
    let controller_was_not_signalled = local_controller
        .try_wait()
        .expect("inspect controller-local sentinel")
        .is_none();
    let _ = local_controller.kill();
    let _ = local_controller.wait();

    assert!(controller_was_not_signalled);
    assert_eq!(cancelled.state(), RunExecutionState::Cancelled);
    assert_eq!(
        cancelled.cancellation().unwrap().live.as_ref().unwrap()["cancellation"],
        "runner_job_cancel"
    );
}

#[test]
fn finished_lab_cook_attempt_fits_metadata_budget() {
    with_isolated_home(|_| {
        let run_id = "cook-ssi-510-after-9849-v5-attempt-1-4f0b66a4";
        let runner_job_id = "00000000-0000-0000-0000-000000000123";
        let command = vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "run-plan".to_string(),
            "--record-run-id".to_string(),
            run_id.to_string(),
        ];
        record_detached_lab_run(DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id,
            remote_workspace: "/runner/workspace/static-site-importer",
            remote_command: &command,
        })
        .expect("accepted historical Lab handoff");
        let lifecycle_store = test_lifecycle_store();
        record_cook_attempt_in_store(&lifecycle_store, "cook-ssi-510-after-9849-v5", 1, run_id)
            .expect("register Cook attempt");
        let mut record = lifecycle_store
            .read_record(run_id)
            .expect("registered attempt");
        apply_runner_job_terminal_state(
            &mut record,
            homeboy_core::api_jobs::JobStatus::Succeeded,
            &[],
        );
        lifecycle_store
            .write_record(&record)
            .expect("legacy terminal controller projection");

        let mut lossy = succeeded_aggregate(&test_plan());
        lossy.outcomes.clear();
        store::write_aggregate(run_id, &lossy).expect("legacy zero-outcome aggregate");

        let compact = json!({
            "schema": "homeboy/agent-task-aggregate/v1",
            "view": "summary",
            "plan_id": "plan-a",
            "status": "succeeded",
            "totals": { "skipped": 0, "succeeded": 1, "failed": 0 },
            "tasks": [{
                "task_id": "task-a",
                "status": "succeeded",
                "summary": "implemented WooCommerce registration",
                "artifacts": [{
                    "schema": "homeboy/agent-task-artifact/v1",
                    "id": "patch",
                    "kind": "patch",
                    "name": "patch",
                    "url": "homeboy://agent-task/run/cook-ssi-510-after-9849-v5-attempt-1-4f0b66a4/artifacts#task=cook-static-site-importer&artifact=patch",
                    "size_bytes": 12704,
                    "sha256": "b86157f2c3735b453880c486455b263dfdbd8e77541cb5846b89754065fc9d9a"
                }, {
                    "schema": "homeboy/agent-task-artifact/v1",
                    "id": "transcript",
                    "kind": "transcript",
                    "name": "transcript",
                    "size_bytes": 856519,
                    "sha256": "52ba42791eed934b05ca8d1ead6e2520b31b1ec9a2477564d2cc7c41b34f759f"
                }, {
                    "schema": "homeboy/agent-task-artifact/v1",
                    "id": "agent_result",
                    "kind": "json",
                    "name": "agent_result",
                    "size_bytes": 516,
                    "sha256": "b5a1e03af63b59f17b365cb00891ac488559edb928bf93879052ecfd8bf2e7dc"
                }, {
                    "schema": "homeboy/agent-task-artifact/v1",
                    "id": "pi-runtime-stdout",
                    "kind": "runtime_log",
                    "name": "pi-runtime-stdout",
                    "size_bytes": 856519,
                    "sha256": "52ba42791eed934b05ca8d1ead6e2520b31b1ec9a2477564d2cc7c41b34f759f"
                }],
                "evidence_refs": [{
                    "kind": "git-diff",
                    "uri": "file:///home/chubes/.local/share/homeboy/artifacts/agent-task/ssi.patch"
                }, {
                    "kind": "agent-runtime-transcript",
                    "uri": "file:///home/chubes/.local/share/homeboy/artifacts/agent-task/transcript.txt"
                }, {
                    "kind": "json",
                    "uri": "file:///home/chubes/.local/share/homeboy/artifacts/agent-task/result.json"
                }, {
                    "kind": "pi-runtime-log",
                    "uri": "file:///home/chubes/.local/share/homeboy/artifacts/agent-task/runtime.log"
                }, {
                    "kind": "executor-input",
                    "uri": "file:///home/chubes/.local/share/homeboy/artifacts/agent-task/executor-input.json"
                }, {
                    "kind": "executor-result",
                    "uri": "file:///home/chubes/.local/share/homeboy/artifacts/agent-task/executor-result.json"
                }]
            }],
            "tasks_omitted": 0,
            "run_id": run_id,
        });
        let mut authoritative = succeeded_aggregate(&test_plan());
        authoritative.outcomes[0].summary =
            compact["tasks"][0]["summary"].as_str().map(str::to_string);
        authoritative.outcomes[0].artifacts =
            serde_json::from_value(compact["tasks"][0]["artifacts"].clone())
                .expect("authoritative artifacts");
        authoritative.outcomes[0].evidence_refs =
            serde_json::from_value(compact["tasks"][0]["evidence_refs"].clone())
                .expect("authoritative evidence refs");
        let retained_content = |kind: &str| {
            if kind == "json" {
                json!({"format": "json", "value": {"message": "retained evidence"}})
            } else {
                let line = match kind {
                    "git-diff" => 'd',
                    "pi-runtime-log" => 'l',
                    _ => 'x',
                };
                json!({"format": "text", "text": line.to_string().repeat(16 * 1024)})
            }
        };
        for reference in &authoritative.outcomes[0].evidence_refs.clone() {
            let digest =
                crate::agent_task_service::runner_evidence_digest(&reference.kind, &reference.uri);
            authoritative.outcomes[0].metadata["runner_evidence_projection"][digest] = json!({
                "content": retained_content(&reference.kind),
                "truncated": true,
                "bytes_read": 16 * 1024,
                "omitted_bytes": 512,
            });
        }
        let stdout = format!(
            "HOMEBOY_RUNNER_PROGRESS {{\"phase\":\"finished\"}}\n{}",
            json!({
                "schema": "homeboy/command-result/v3",
                "command": "agent-task",
                "success": true,
                "exit_code": 0,
                "data": authoritative,
            })
        );
        assert!(
            stdout.len() >= 80 * 1024,
            "run-plan stdout is only {} bytes",
            stdout.len()
        );
        let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
        snapshot.events[0].kind = JobEventKind::Result;
        snapshot.events[0].data = Some(json!({
            "exit_code": 0,
            "status": "succeeded",
            "command": command,
            "stdout": stdout,
            "stderr": "",
        }));
        rewrite_record_for_test(run_id, |record| {
            record.set_runner_status_for_test(homeboy_core::api_jobs::JobStatus::Succeeded);
            record.observe_runner_job_events(
                &crate::agent_task_lifecycle::SealedWrite::for_test(),
                &snapshot.events,
            );
        })
        .expect("persist historical daemon events");
        let _provider = RunnerContinuationTestGuard::install(Box::new(TerminalSnapshotProvider {
            snapshot: Mutex::new(None),
        }));

        assert!(recover_terminal_transport_proxy_evidence(run_id)
            .expect("authenticated terminal evidence replayed"));

        assert!(
            !project_terminal_runner_result_in_store(&lifecycle_store, run_id, &snapshot)
                .expect("repeated transport result matches the stored references")
        );
        let (finalization, expected_gates, expected_commands) =
            crate::agent_task_finalization::tests::finalize_with_three_reverified_gates(
                &lifecycle_store,
                run_id,
            );
        let finished = record_cook_finalization_in_store(
            &lifecycle_store,
            run_id,
            serde_json::to_value(finalization).expect("serialize finalization"),
        )
        .expect("persist Cook finalization");
        assert_eq!(finished.state(), RunExecutionState::Succeeded);

        let observation = lifecycle_store
            .open_observation_readonly()
            .expect("observations");
        let stored = observation
            .get_run(run_id)
            .expect("read run")
            .expect("stored run");
        let bytes = stored.metadata_json.to_string().len();
        // Measured 32,637 bytes with three verified commands whose output is
        // bound to its proof gate rather than restated (39,203 bytes before #20564).
        assert!(
            bytes < 34 * 1024,
            "finished attempt metadata_json is {bytes} bytes"
        );
        let stored_bytes = serde_json::to_vec(&stored.metadata_json["agent_task_aggregate"])
            .expect("serialize stored aggregate")
            .len();
        assert!(
            stored_bytes < 8 * 1024,
            "stored aggregate is {stored_bytes} bytes"
        );
        let aggregate = store::read_aggregate(run_id).expect("recovered aggregate persisted");
        assert_eq!(aggregate.outcomes.len(), 1);
        let review =
            crate::orchestration::review_from_current_environment(run_id, &Default::default())
                .expect("review imported runner evidence");
        let rendered_finalization =
            &review.evidence["record"]["cook_delivery"]["artifacts"]["finalization"];
        assert_eq!(
            rendered_finalization["normalized_gate_results"],
            expected_gates
        );
        assert_eq!(
            rendered_finalization["review_dossier"]["verified_commands"],
            expected_commands
        );
        assert_eq!(
            rendered_finalization["publication_intent"]["proof"]["gates"],
            expected_gates
        );
        let rendered = review.evidence["aggregate"]["outcomes"][0]["metadata"]
            ["runner_evidence_projection"]
            .as_object()
            .expect("review renders the evidence projection");
        assert_eq!(rendered.len(), aggregate.outcomes[0].evidence_refs.len());
        assert!(rendered.values().all(|entry| {
            entry["content"] == retained_content(entry["kind"].as_str().expect("kind"))
        }));
        let mut uris = std::collections::HashSet::new();
        for evidence in &aggregate.outcomes[0].evidence_refs {
            let reference = review
                .resource
                .artifacts
                .iter()
                .find(|artifact| artifact.uri == evidence.uri)
                .expect("review retains the specific evidence selector");
            assert!(reference.uri.starts_with("homeboy://"));
            assert!(uris.insert(&reference.uri));
            let hydrated = crate::agent_task_service::hydrate_evidence_ref(
                run_id,
                evidence,
                None,
                None,
                Some(&aggregate),
            );
            assert_eq!(hydrated.status, "ok", "{}", evidence.uri);
            assert_eq!(hydrated.content, retained_content(&evidence.kind));
            assert!(hydrated.truncated);
            assert_eq!(hydrated.bytes_read, Some(16 * 1024));
            assert_eq!(hydrated.omitted_bytes, Some(512));
        }
        let projections = aggregate.outcomes[0].metadata["runner_evidence_projection"]
            .as_object()
            .expect("runner evidence projection metadata");
        assert_eq!(projections.len(), 6);
        let payloads = projections
            .values()
            .map(|projection| {
                let payload = &projection["content"]["metadata_payload"];
                let expected =
                    retained_content(projection["kind"].as_str().expect("evidence kind"));
                let bytes = serde_json::to_vec(&expected).expect("content bytes");
                let sha = payload["sha256"].as_str().expect("content hash");
                assert_eq!(payload["content_type"], expected["format"]);
                assert_eq!(payload["bytes"], bytes.len());
                assert_eq!(
                    sha,
                    homeboy_engine_primitives::content_hash::sha256_hex(&bytes)
                );
                assert_eq!(
                    std::fs::read(
                        lifecycle_store
                            .artifact_root()
                            .join("metadata-payloads")
                            .join(sha)
                    )
                    .expect("retained blob"),
                    bytes
                );
                sha
            })
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            payloads.len(),
            4,
            "identical evidence shares a content hash"
        );
        assert!(projections.values().all(|projection| {
            projection["source_runner_id"] == "homeboy-lab"
                && projection["source_runner_job_id"] == runner_job_id
                && projection["retention"] == "controller_aggregate"
                && projection["redaction"] == "producer_redacted"
        }));
        let report = artifacts(run_id).expect("recovered artifact projection");
        assert_eq!(report.artifacts.len(), 4);
        assert_eq!(report.artifacts[0].id, "patch");
        assert_eq!(report.artifacts[0].size_bytes, Some(12_704));
        assert_eq!(
            report.artifacts[0].sha256.as_deref(),
            Some("b86157f2c3735b453880c486455b263dfdbd8e77541cb5846b89754065fc9d9a")
        );

        // A failed attempt stores the selected runner's status once, on the
        // run-level failure; its outcome and its retry render or reference it.
        let failed_run_id = "cook-ssi-510-after-9849-v5-attempt-2-4f0b66a4";
        let plan = test_plan();
        let failed = record_lab_offload_phase_with_submission_in_store(
            &lifecycle_store,
            LabOffloadPhaseRecord {
                requested_run_id: failed_run_id,
                runner_id: "homeboy-lab",
                phase: "materializing",
                remote_workspace: Some("pending"),
                source_checkout: None,
                durable_plan: Some(&plan),
            },
            &stub_lab_offload_submission,
        )
        .expect("pending Lab handoff");
        let runner_status = json!({
            "id": "homeboy-lab",
            "daemon": "s".repeat(70 * 1024),
        });
        let error = Error::new(
            homeboy_core::ErrorCode::ValidationInvalidArgument,
            "Invalid argument 'runner': runner is stale",
            json!({ "field": "runner", "runner_status": runner_status }),
        );
        record_pre_execution_failure_in_store(
            &lifecycle_store,
            &failed.run_id,
            &plan,
            "lab_handoff",
            &error,
        )
        .expect("terminal handoff failure");
        let retry = retry_with_runtime_admission_in_store(
            &lifecycle_store,
            &failed.run_id,
            Some("cook-ssi-510-after-9849-v5-attempt-3-4f0b66a4"),
            false,
            false,
            |_| Ok(json!({})),
        )
        .expect("retry record");
        let marker = "s".repeat(70 * 1024);
        let stored_copies = [&failed.run_id, &retry.run_id]
            .into_iter()
            .map(|id| {
                let run = observation
                    .get_run(id)
                    .expect("read run")
                    .expect("stored run");
                let mut stored = run.metadata_json.to_string();
                if let Ok(aggregate) = lifecycle_store.read_aggregate(id) {
                    stored.push_str(&serde_json::to_string(&aggregate).expect("aggregate"));
                }
                stored.matches(&marker).count()
            })
            .sum::<usize>();
        assert_eq!(stored_copies, 1, "runner_status is stored once");
        let failed_bytes = observation
            .get_run(&failed.run_id)
            .expect("read failed run")
            .expect("stored failed run")
            .metadata_json
            .to_string()
            .len();
        // One runner_status (70 KiB) plus the record, not three copies.
        assert!(
            failed_bytes < 80 * 1024,
            "failed attempt metadata_json is {failed_bytes} bytes"
        );
        let read = exact_durable_local_read_in_store(&lifecycle_store, &failed.run_id)
            .expect("durable read");
        let outcome = &read.aggregate.expect("failed aggregate").outcomes[0];
        assert_eq!(outcome.outputs["details"], error.details);
        assert_eq!(outcome.diagnostics[0].data["details"], error.details);
        assert_eq!(
            retry.retry_lineage().unwrap().origin.as_ref().unwrap()["pre_execution_failure"]
                ["details"]["field"],
            "runner"
        );
    });
}

#[test]
fn terminal_transport_recovery_accepts_a_verified_older_controller_pin() {
    with_isolated_home(|_| {
        let run_id = "terminal-recovery-older-controller";
        let runner_job_id = "00000000-0000-0000-0000-000000000123";
        let command = vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "run-plan".to_string(),
            "--record-run-id".to_string(),
            run_id.to_string(),
        ];
        let mut record = record_detached_lab_run(DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id,
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
        })
        .expect("accepted Lab handoff");
        apply_runner_job_terminal_state(
            &mut record,
            homeboy_core::api_jobs::JobStatus::Succeeded,
            &[],
        );
        let temporary = tempfile::tempdir().expect("temporary controller directory");
        let pinned = temporary.path().join("older-homeboy");
        let identity = "homeboy verified-older-controller";
        let digest = fake_controller_artifact(&pinned, identity, "older controller");
        record.metadata_for_test()
            [homeboy_core::controller_runtime::CONTROLLER_RUNTIME_METADATA_KEY]["originating"]
            ["build_identity"] = json!(identity);
        record.metadata_for_test()
            [homeboy_core::controller_runtime::CONTROLLER_RUNTIME_METADATA_KEY]["current"] =
            json!(identity);
        record.metadata_for_test()
            [homeboy_core::controller_runtime::CONTROLLER_RUNTIME_METADATA_KEY]["executed"] =
            json!(identity);
        record.metadata_for_test()
            [homeboy_core::controller_runtime::CONTROLLER_RUNTIME_METADATA_KEY]["requested"] =
            json!(identity);
        record.metadata_for_test()
            [homeboy_core::controller_runtime::CONTROLLER_RUNTIME_METADATA_KEY]["originating"]
            ["executable"] = json!(&pinned);
        record.metadata_for_test()
            [homeboy_core::controller_runtime::CONTROLLER_RUNTIME_METADATA_KEY]["originating"]
            ["pinned_executable"] = json!(&pinned);
        record.metadata_for_test()
            [homeboy_core::controller_runtime::CONTROLLER_RUNTIME_METADATA_KEY]["originating"]
            ["sha256"] = json!(digest);
        test_lifecycle_store()
            .write_record(&record)
            .expect("older controller projection");

        let mut lossy = succeeded_aggregate(&test_plan());
        lossy.outcomes.clear();
        store::write_aggregate(run_id, &lossy).expect("lossy aggregate");
        let authoritative = succeeded_aggregate(&test_plan());
        let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
        snapshot.events[0].kind = JobEventKind::Result;
        snapshot.events[0].data = Some(json!({
            "exit_code": 0,
            "command": command,
            "stdout": json!({
                "schema": "homeboy/command-result/v3",
                "command": "agent-task",
                "success": true,
                "exit_code": 0,
                "data": authoritative,
            }).to_string(),
            "stderr": "",
        }));
        rewrite_record_for_test(run_id, |record| {
            record.set_runner_status_for_test(homeboy_core::api_jobs::JobStatus::Succeeded);
            record.observe_runner_job_events(
                &crate::agent_task_lifecycle::SealedWrite::for_test(),
                &snapshot.events,
            );
        })
        .expect("persist older controller daemon events");
        let _provider = RunnerContinuationTestGuard::install(Box::new(TerminalSnapshotProvider {
            snapshot: Mutex::new(None),
        }));

        assert!(recover_terminal_transport_proxy_evidence(run_id)
            .expect("current controller replays verified historical evidence"));
        assert_eq!(
            store::read_aggregate(run_id)
                .expect("recovered aggregate")
                .outcomes
                .len(),
            1
        );
    });
}

#[test]
fn controller_proxy_becomes_terminal_when_handoff_fails_before_child_creation() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    record_lab_offload_planned_with_submission_in_store(
        &lifecycle_store,
        LabOffloadProxyPlan {
            run_id: "agent-task-handoff-failure",
            runner_id: "homeboy-lab",
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
            durable_plan: None,
        },
        &stub_lab_offload_submission,
    )
    .expect("planned proxy");
    let plan =
        load_plan_in_store(&lifecycle_store, "agent-task-handoff-failure").expect("proxy plan");
    record_pre_execution_failure_in_store(
        &lifecycle_store,
        "agent-task-handoff-failure",
        &plan,
        "lab_handoff",
        &Error::internal_unexpected("runner rejected handoff"),
    )
    .expect("handoff failure recorded");

    let record = reconcile_status_in_store(
        &lifecycle_store,
        "agent-task-handoff-failure",
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("terminal status")
    .record;
    assert_eq!(record.state(), RunExecutionState::Failed);
    assert_eq!(record.runner_id().unwrap_or_default(), "homeboy-lab");
    assert_eq!(record.runner_phase().failure()["phase"], "lab_handoff");
}

#[test]
fn detached_lab_handoff_upgrades_existing_observation_record() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let observation_store = homeboy_core::observation::ObservationStore::open_initialized_in_roots(
        &context.path_roots(),
    )
    .expect("observation store");
    observation_store
        .upsert_imported_run(&homeboy_core::observation::RunRecord {
            id: "agent-task-detached".to_string(),
            kind: "agent-task".to_string(),
            component_id: Some("homeboy".to_string()),
            started_at: "2026-07-12T00:00:00Z".to_string(),
            finished_at: None,
            status: "running".to_string(),
            command: Some("homeboy agent-task cook".to_string()),
            cwd: None,
            homeboy_version: Some("test".to_string()),
            git_sha: None,
            rig_id: None,
            metadata_json: json!({
                "lab": {
                    "remote_job_id": "job-123",
                    "remote_job_status": "running"
                }
            }),
        })
        .expect("pre-existing observation");

    record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id: "agent-task-detached",
            runner_id: "homeboy-lab",
            runner_job_id: "job-123",
            remote_workspace: "/runner/workspace/repo",
            remote_command: &["homeboy".to_string(), "agent-task".to_string()],
        },
    )
    .expect("detached handoff recorded");

    let loaded = reconcile_status_in_store(
        &lifecycle_store,
        "agent-task-detached",
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("typed status resolves")
    .record;
    let observation = observation_store
        .get_run("agent-task-detached")
        .expect("read observation")
        .expect("observation exists");
    assert_eq!(loaded.state(), RunExecutionState::Running);
    assert_eq!(observation.metadata_json["lab"]["remote_job_id"], "job-123");
    assert!(observation.metadata_json.get("agent_task_run").is_some());
}

fn prove_runner_artifact_record_serves_persisted_id(
    run_id: &str,
    task_id: &str,
    logical_id: &str,
    bytes: &[u8],
    sha256: &str,
) {
    let persisted_id = persisted_observation_artifact_id(run_id, task_id, logical_id);
    let source = tempfile::NamedTempFile::new().expect("producer patch");
    std::fs::write(source.path(), bytes).expect("write producer patch");
    let store = homeboy_core::observation::ObservationStore::open_initialized().expect("store");
    store
        .upsert_imported_run(&homeboy_core::observation::RunRecord {
            id: run_id.to_string(),
            kind: "agent-task".to_string(),
            started_at: "2026-09-26T00:00:00Z".to_string(),
            status: "fail".to_string(),
            metadata_json: json!({}),
            ..Default::default()
        })
        .expect("producer run");
    let recorded = store
        .record_artifact_with_id(
            run_id,
            "patch",
            source.path(),
            &persisted_id,
            json!({
                "name": logical_id,
                "agent_task": {
                    "task_id": task_id,
                    "logical_artifact_id": logical_id
                }
            }),
        )
        .expect("producer artifact");
    assert_eq!(recorded.id, persisted_id);
    assert_eq!(recorded.sha256.as_deref(), Some(sha256));
    assert_eq!(
        recorded.metadata_json["agent_task"]["logical_artifact_id"],
        logical_id
    );

    let jobs = homeboy_core::api_jobs::JobStore::default();
    let fetched = homeboy_core::daemon::route_with_body(
        "GET",
        &format!("/runs/{run_id}/artifacts/{persisted_id}/content"),
        None,
        &jobs,
    );
    assert_eq!(fetched.status_code, 200, "{:?}", fetched.body);
    assert_eq!(fetched.body["sha256"], sha256);
    let download = fetched.artifact.expect("authenticated artifact bytes");
    assert_eq!(std::fs::read(&download.path).expect("fetched bytes"), bytes);

    let logical = homeboy_core::daemon::route_with_body(
        "GET",
        &format!("/runs/{run_id}/artifacts/{logical_id}/content"),
        None,
        &jobs,
    );
    assert_eq!(logical.status_code, 404, "{:?}", logical.body);
    assert!(
        logical.body["message"]
            .as_str()
            .unwrap_or_default()
            .contains(&format!("artifact record not found: {logical_id}")),
        "{:?}",
        logical.body
    );

    store
        .delete_artifact_record(&persisted_id)
        .expect("drop producer record before the controller imports the same id");
}

#[test]
fn timed_out_recoverable_lab_candidate_hydrates_a_pathless_patch_idempotently() {
    with_isolated_home(|_| {
        use sha2::Digest;
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let patch = b"patch bytes";
        let sha256 = format!("{:x}", sha2::Sha256::digest(patch));
        let response_sha256 = sha256.clone();
        let persisted_id = persisted_observation_artifact_id("detached-run", "task-a", "patch");
        let expected_ref =
            canonical_runner_artifact_ref("local", "detached-run", "task-a", "patch");
        prove_runner_artifact_record_serves_persisted_id(
            "producer-patch-run",
            "task-a",
            "patch",
            patch,
            &sha256,
        );
        let served_id = persisted_id.clone();
        let listener = TcpListener::bind("127.0.0.1:0").expect("runner daemon listener");
        let address = listener.local_addr().expect("runner daemon address");
        std::thread::spawn(move || {
            let persisted_content =
                format!("GET /runs/detached-run/artifacts/{served_id}/content ");
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().expect("runner daemon request");
                let mut request = [0; 2048];
                let read = stream.read(&mut request).expect("read runner request");
                if read == 0 {
                    continue;
                }
                let request = String::from_utf8_lossy(&request[..read]);
                if request.starts_with(&persisted_content) {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-Homeboy-Artifact-Sha256: {response_sha256}\r\nConnection: close\r\n\r\n{}",
                        patch.len(),
                        String::from_utf8_lossy(patch),
                    )
                    .expect("write artifact response");
                } else if request.contains("/artifacts/patch/") {
                    let body = "artifact record not found: patch";
                    write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len(),
                    )
                    .expect("write logical-name miss");
                } else {
                    write!(
                        stream,
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .expect("write jobs response");
                }
            }
        });
        let session = homeboy_runner_contract::RunnerSession {
            runner_id: "local".to_string(),
            mode: homeboy_runner_contract::RunnerTunnelMode::DirectSsh,
            role: homeboy_runner_contract::RunnerSessionRole::Controller,
            server_id: None,
            controller_id: None,
            broker_url: None,
            remote_daemon_address: None,
            local_port: Some(address.port()),
            local_url: Some(format!("http://{address}")),
            tunnel_pid: None,
            tunnel_process_start_identity: None,
            proxy_forward: None,
            remote_daemon_pid: None,
            remote_daemon_lease_id: None,
            homeboy_version: "test".to_string(),
            homeboy_build_identity: None,
            machine_id: None,
            connected_at: now_timestamp(),
            worker_identity: None,
            worker_pid: None,
            last_seen_at: None,
        };
        let session_path = homeboy_core::paths::runner_session_file("local").expect("session path");
        std::fs::create_dir_all(session_path.parent().expect("session parent"))
            .expect("create session parent");
        std::fs::write(
            session_path,
            serde_json::to_string(&session).expect("session JSON"),
        )
        .expect("write session");
        struct FakeRunnerEvidence {
            expected_ref: String,
            persisted_id: String,
        }
        impl homeboy_core::observation::runs_service::RunnerEvidenceProvider for FakeRunnerEvidence {
            fn mirror_connected_runner_run(
                &self,
                _: &str,
            ) -> Result<Option<homeboy_core::observation::RunRecord>> {
                Ok(None)
            }
            fn statuses(
                &self,
            ) -> Vec<homeboy_core::observation::runs_service::RunnerConnectionInfo> {
                Vec::new()
            }
            fn daemon_api_get(&self, _: &str, _: &str) -> Result<Value> {
                Ok(Value::Null)
            }
            fn download_remote_artifact(
                &self,
                path: &str,
                output: Option<std::path::PathBuf>,
            ) -> Result<homeboy_core::observation::runs_service::RemoteArtifactDownloadInfo>
            {
                assert_eq!(path, self.expected_ref);
                assert!(
                    !path.ends_with("/patch"),
                    "logical name is metadata, not the fetch key"
                );
                let output_path = output.unwrap_or_else(|| {
                    homeboy_core::paths::artifact_root()
                        .expect("artifact root")
                        .join("fake-runner-patch")
                });
                std::fs::write(&output_path, b"patch bytes").expect("write fake runner bytes");
                Ok(
                    homeboy_core::observation::runs_service::RemoteArtifactDownloadInfo {
                        output_path,
                        content_type: Some("text/x-patch".to_string()),
                        size_bytes: Some(11),
                        sha256: Some(format!("{:x}", sha2::Sha256::digest(b"patch bytes"))),
                        artifact_ref: homeboy_runner_contract::RunnerArtifactRef {
                            artifact_id: self.persisted_id.clone(),
                            name: Some("patch".to_string()),
                            path: Some(path.to_string()),
                            url: None,
                            mime: Some("text/x-patch".to_string()),
                            size_bytes: Some(11),
                            sha256: Some(format!("{:x}", sha2::Sha256::digest(b"patch bytes"))),
                            transport: Some("test".to_string()),
                        },
                    },
                )
            }
        }
        homeboy_core::observation::runs_service::register_runner_evidence_provider(Box::new(
            FakeRunnerEvidence {
                expected_ref: expected_ref.clone(),
                persisted_id: persisted_id.clone(),
            },
        ));

        let plan = test_plan();
        let mut aggregate = succeeded_aggregate(&plan);
        aggregate.totals.succeeded = 0;
        aggregate.totals.candidate_recoverable = 1;
        aggregate.outcomes[0].status = AgentTaskOutcomeStatus::CandidateRecoverable;
        aggregate.outcomes[0].artifacts.push(AgentTaskArtifact {
            schema: crate::agent_task::AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
            id: "patch".to_string(),
            kind: "patch".to_string(),
            name: None,
            label: None,
            role: None,
            semantic_key: None,
            // The production #11006 aggregate retained the typed runner artifact
            // identity and integrity fields but omitted its producer-local path.
            path: None,
            url: None,
            mime: Some("text/x-patch".to_string()),
            size_bytes: Some(patch.len() as u64),
            sha256: Some(sha256),
            metadata: json!({
                "executor_artifact_finalized": true,
                "source_provenance": { "runner_id": "local" }
            }),
        });
        submit_plan(&plan, Some("detached-run")).expect("submit");
        record_runner_job_identity("detached-run", "local", "job-1").expect("runner setup");
        record_run_aggregate("detached-run", &plan, &aggregate).expect("reconcile aggregate");

        // Match the pre-#8562 persisted shape: terminal and claimed complete,
        // but without a controller projection or record-level runner identity.
        let mut legacy = store::read_record("detached-run").expect("legacy record");
        legacy.set_runner_binding_for_test(None, None);
        legacy.terminal_evidence_for_test().artifact_projection =
            Some(ArtifactProjection::Complete);
        test_lifecycle_store()
            .write_record(&legacy)
            .expect("persist legacy record");
        let observation = homeboy_core::observation::ObservationStore::open_initialized()
            .expect("observation store");
        for artifact in observation
            .list_artifacts("detached-run")
            .expect("existing projections")
        {
            observation
                .delete_artifact_record(&artifact.id)
                .expect("remove unverified projection");
        }

        let record = reconcile_status("detached-run").expect("status");
        assert_eq!(record.state(), RunExecutionState::CandidateRecoverable);
        assert_eq!(record.runner_id().unwrap_or_default(), "local");
        assert!(matches!(
            record.terminal_evidence().artifact_projection,
            Some(crate::agent_task_lifecycle::ArtifactProjection::Complete)
        ));
        assert_eq!(
            terminal_artifact_projection_readiness_in_store(
                &test_lifecycle_store(),
                "detached-run"
            )
            .expect("projection readiness"),
            None,
            "a verified controller mirror makes a pathless runner declaration continuable"
        );
        let store = homeboy_core::observation::ObservationStore::open_initialized().expect("store");
        let artifact = homeboy_core::observation::runs_service::resolve_artifact_for_run(
            &store,
            "detached-run",
            "patch",
        )
        .expect("controller projection");
        assert_eq!(artifact.artifact_type, "file");
        assert_eq!(
            std::fs::read(artifact.path).expect("projection bytes"),
            patch
        );
        let mirrored = store
            .list_artifacts("detached-run")
            .expect("mirrored projections")
            .into_iter()
            .find(|artifact| artifact.path.starts_with("runner-artifact://"))
            .expect("canonical runner ref");
        assert_eq!(mirrored.id, persisted_id);
        assert_eq!(mirrored.path, expected_ref);
        assert_eq!(
            mirrored.metadata_json["agent_task"]["logical_artifact_id"],
            "patch"
        );
        let projection_count = store
            .list_artifacts("detached-run")
            .expect("initial projections")
            .len();
        let replay = reconcile_status("detached-run").expect("idempotent status");
        assert_eq!(replay.metadata, record.metadata);
        assert_eq!(
            store
                .list_artifacts("detached-run")
                .expect("idempotent projections")
                .len(),
            projection_count
        );
    });
}

#[cfg(unix)]
#[test]
fn timed_out_gate_retains_start_of_log() {
    use crate::agent_task_gate::{
        run_gate_command_with_supervision, AgentTaskGateEnvironmentPolicy,
        AgentTaskGateRevealPolicy, AgentTaskGateTermination, AgentTaskGateVisibility,
        GateSupervision,
    };
    use std::{sync::Arc, time::Duration};

    with_isolated_home(|_| {
        let lifecycle = AgentTaskLifecycleStore::from_environment().expect("lifecycle store");
        let worktree = tempfile::tempdir().expect("worktree");
        let supervision = GateSupervision {
            timeout: Duration::from_secs(1),
            no_progress_timeout: Duration::ZERO,
            heartbeat_interval: Duration::from_millis(50),
            on_spawn: Arc::new(|_, _| Ok(())),
            on_heartbeat: Arc::new(|_| Ok(())),
            placement_override: Arc::new(|| None),
            is_cancelled: Arc::new(|| false),
        };
        for (run_id, filler, truncated) in [
            ("gate-log-fits", "", false),
            (
                "gate-log-overflows",
                "yes stdout-filler | head -c 600000; yes stderr-filler | head -c 600000 >&2;",
                true,
            ),
        ] {
            lifecycle
                .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
                .expect("submitted");
            let command = format!(
                "echo first-stdout; echo first-stderr >&2; \
             i=0; while [ \"$i\" -lt 50 ]; do echo \"line $i\"; i=$((i+1)); done; \
             {filler} printf '\\nlast-stdout\\n'; printf '\\nlast-stderr\\n' >&2; sleep 30"
            );
            let report = run_gate_command_with_supervision(
                worktree.path(),
                1,
                &command,
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
                None,
                Some(&supervision),
                &AgentTaskGateEnvironmentPolicy::default(),
                &[],
            )
            .expect("gate report");
            assert_eq!(report.termination, AgentTaskGateTermination::TimedOut);
            let run = lifecycle
                .record_promotion(run_id, json!({"deterministic_gates": [report]}))
                .expect("promotion recorded");
            let log_ref = run.cook_delivery().artifacts().promotion.as_ref().unwrap()
                ["deterministic_gates"][0]["log_artifact_ref"]
                .as_str()
                .expect("retained log reference");
            let (_, id) =
                homeboy_core::artifact_ref::parse_artifact_uri(log_ref).expect("artifact URI");
            let artifact = lifecycle
                .open_observation_initialized()
                .expect("observation store")
                .get_artifact(&id)
                .expect("artifact lookup")
                .expect("log artifact");
            let log = std::fs::read_to_string(artifact.path).expect("retained gate log");
            assert!(log.starts_with("first-stdout\n"), "missing stdout head");
            assert!(log.contains("first-stderr\n"), "missing stderr head");
            assert!(log.contains("last-stdout\n"), "missing stdout tail");
            assert!(log.ends_with("last-stderr\n"), "missing stderr tail");
            if !truncated {
                assert_eq!(
                    log.lines().filter(|line| line.starts_with("line ")).count(),
                    50
                );
            }
            assert!(log.len() <= 1024 * 1024);
            assert_eq!(artifact.metadata_json["truncated"], truncated);
            assert_eq!(log.contains("[Earlier gate output truncated]"), truncated);
        }
    });
}

#[test]
fn gate_log_survives_reclaimed_inherited_temp_root() {
    with_isolated_home(|_| {
        let lifecycle = AgentTaskLifecycleStore::from_environment().expect("lifecycle store");
        lifecycle
            .submit_plan_with_runtime_admission(&test_plan(), "orphaned-tmp-run", |_| Ok(json!({})))
            .expect("submitted");
        // A detached worker inherited the step's temp root as TMPDIR; the step
        // then ended and released that root while the worker kept running.
        let inherited =
            homeboy_core::engine::temp::WorkloadScratch::allocate("allocating-step", "step")
                .expect("inherited temp root");
        let inherited_path = inherited.path().to_path_buf();
        let _tmpdir = homeboy_core::test_support::EnvVarGuard::set("TMPDIR", &inherited_path);
        drop(inherited);
        assert!(!inherited_path.exists(), "allocator released its root");

        let run = lifecycle
            .record_promotion(
                "orphaned-tmp-run",
                json!({"deterministic_gates": [{
                    "id": "verify",
                    "status": "passed",
                    "exit_code": 0,
                    "stdout": "gate passed\n",
                    "stderr": "",
                }]}),
            )
            .expect("gate log recorded without the inherited temp root");
        let log_ref = run.cook_delivery().artifacts().promotion.as_ref().unwrap()
            ["deterministic_gates"][0]["log_artifact_ref"]
            .as_str()
            .expect("retained log reference");
        let (_, id) =
            homeboy_core::artifact_ref::parse_artifact_uri(log_ref).expect("artifact URI");
        let artifact = lifecycle
            .open_observation_initialized()
            .expect("observation store")
            .get_artifact(&id)
            .expect("artifact lookup")
            .expect("log artifact");
        assert_eq!(
            std::fs::read_to_string(artifact.path).expect("retained gate log"),
            "gate passed\n"
        );
    });
}

#[test]
fn record_promotion_persists_latest_event_on_run_metadata() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, "run-promotion-status", |_| Ok(json!({})))
        .expect("submitted");

    let promotion = json!({
        "schema": "homeboy/agent-task-promotion-status/v1",
        "status": "applied",
        "source_run_id": "run-promotion-status",
        "candidate_sha": "candidate",
        "to_worktree": "homeboy@fix-5055",
        "target": {
            "worktree": "homeboy@fix-5055",
            "branch": "fix/5055",
            "head": "abc123"
        },
        "operator_notification": {
            "status": "completed",
            "message": "patch promoted into homeboy@fix-5055"
        }
    });

    let updated =
        record_promotion_in_store(&lifecycle_store, "run-promotion-status", promotion.clone())
            .expect("promotion recorded");
    let loaded = reconcile_status_in_store(
        &lifecycle_store,
        "run-promotion-status",
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("status loaded")
    .record;

    assert_eq!(
        updated.cook_delivery().artifacts().promotion,
        Some(promotion)
    );
    assert_eq!(
        loaded
            .cook_delivery()
            .artifacts()
            .promotion
            .as_ref()
            .unwrap()["candidate_sha"],
        "candidate"
    );
    assert_eq!(loaded.cook_delivery().artifacts().promotions.len(), 1);
}

#[test]
fn acceptance_is_created_after_green_promotion_and_persists_verifier_provenance() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let mut plan = test_plan();
    plan.metadata = json!({
        "acceptance": { "authority": "independent-review", "policy": "release-v1" },
    });
    let submitted = lifecycle_store
        .submit_plan_with_runtime_admission(&plan, "acceptance-lifecycle", |_| Ok(json!({})))
        .expect("submitted");
    assert!(
        submitted.acceptance().is_none(),
        "submission is not acceptance-ready"
    );

    let before_gates = record_promotion_in_store(
        &lifecycle_store,
        "acceptance-lifecycle",
        json!({
            "status": "verification_pending",
            "verified_base": { "sha": "base-a" },
            "provenance": { "candidate": { "fingerprint": { "head": "candidate-a" } } },
        }),
    )
    .expect("pending promotion recorded");
    assert_eq!(
        before_gates.state(),
        RunExecutionState::CandidateRecoverable
    );
    assert!(before_gates.acceptance().is_none());

    let pending = record_promotion_in_store(
        &lifecycle_store,
        "acceptance-lifecycle",
        applied_acceptance_promotion("candidate-a", "base-a"),
    )
    .expect("applied promotion recorded");
    assert_eq!(
        pending.acceptance().expect("acceptance pending").verdict,
        AgentTaskAcceptanceVerdict::Pending
    );

    let _verifier = AcceptanceVerifierTestGuard::install(Box::new(FixtureAcceptanceVerifier));
    let accepted = record_acceptance_verdict_with_feedback_in_store(
        &lifecycle_store,
        "acceptance-lifecycle",
        AgentTaskAcceptanceVerdict::Accepted,
        vec!["review://fixture/7".to_string()],
        "fixture-token".to_string(),
        None,
    )
    .expect("acceptance recorded");
    let acceptance = accepted.acceptance().expect("acceptance record");
    assert_eq!(acceptance.verdict, AgentTaskAcceptanceVerdict::Accepted);
    assert_eq!(
        acceptance
            .verifier
            .as_ref()
            .expect("verifier provenance")
            .configuration,
        "policy-revision-7"
    );
    assert_eq!(acceptance.signature.as_deref(), Some("fixture-signature"));
    assert_eq!(acceptance.key_id.as_deref(), Some("fixture-key"));
    assert_eq!(
        acceptance
            .attestation
            .as_ref()
            .expect("canonical attestation")
            .provider_ref,
        "fixture://acceptance/7"
    );
    // Reloading models controller restart: the evidence remains available
    // for later cryptographic revalidation rather than living in memory.
    let restarted = reconcile_status_in_store(
        &lifecycle_store,
        "acceptance-lifecycle",
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("durable restart evidence")
    .record;
    let restarted = restarted.acceptance().expect("durable acceptance");
    assert_eq!(restarted.signature.as_deref(), Some("fixture-signature"));
    assert_eq!(restarted.key_id.as_deref(), Some("fixture-key"));

    let replay = record_acceptance_verdict_with_feedback_in_store(
        &lifecycle_store,
        "acceptance-lifecycle",
        AgentTaskAcceptanceVerdict::Accepted,
        vec!["review://fixture/7".to_string()],
        "fixture-token".to_string(),
        None,
    )
    .expect("idempotent acceptance replay");
    assert!(replay.acceptance().expect("acceptance").history.is_empty());

    let invalidated = record_promotion_in_store(
        &lifecycle_store,
        "acceptance-lifecycle",
        applied_acceptance_promotion("candidate-b", "base-a"),
    )
    .expect("changed candidate recorded");
    let acceptance = invalidated.acceptance().expect("invalidated acceptance");
    assert_eq!(acceptance.verdict, AgentTaskAcceptanceVerdict::Pending);
    assert_eq!(acceptance.candidate.head, "candidate-b");
    assert_eq!(acceptance.history.len(), 1);
}

#[test]
fn acceptance_rejects_a_promotion_that_changes_during_authority_verification() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let mut plan = test_plan();
    plan.metadata = json!({
        "acceptance": { "authority": "independent-review", "policy": "release-v1" },
    });
    let run_id = "acceptance-promotion-drift";
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(json!({})))
        .expect("submitted");
    record_promotion_in_store(
        &lifecycle_store,
        run_id,
        applied_acceptance_promotion("candidate-a", "base-a"),
    )
    .expect("promotion recorded");
    let _verifier = AcceptanceVerifierTestGuard::install(Box::new(PromotionDriftVerifier {
        lifecycle_store: lifecycle_store.clone(),
        run_id: run_id.to_string(),
    }));

    let error = record_acceptance_verdict_with_feedback_in_store(
        &lifecycle_store,
        run_id,
        AgentTaskAcceptanceVerdict::Accepted,
        vec!["review://fixture/7".to_string()],
        "fixture-token".to_string(),
        None,
    )
    .expect_err("stale verdict must not apply");
    assert!(error.message.contains("candidate changed"));
    let acceptance = reconcile_status_in_store(
        &lifecycle_store,
        run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("durable status")
    .record
    .acceptance()
    .cloned()
    .expect("acceptance record");
    assert_eq!(acceptance.verdict, AgentTaskAcceptanceVerdict::Pending);
    assert_eq!(acceptance.candidate.head, "candidate-b");
}

#[test]
fn rejection_allows_one_repair_and_restart_revalidates_before_finalization() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let mut plan = test_plan();
    plan.metadata = json!({
        "acceptance": { "authority": "independent-review", "policy": "release-v1" },
    });
    let run_id = "acceptance-repair-and-restart";
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(json!({})))
        .expect("submitted");
    record_promotion_in_store(
        &lifecycle_store,
        run_id,
        applied_acceptance_promotion("candidate-a", "base-a"),
    )
    .expect("green promotion recorded");
    let _verifier = AcceptanceVerifierTestGuard::install(Box::new(FixtureAcceptanceVerifier));

    let rejected = record_acceptance_verdict_with_feedback_in_store(
        &lifecycle_store,
        run_id,
        AgentTaskAcceptanceVerdict::Rejected,
        vec!["review://fixture/rejection".to_string()],
        "fixture-token".to_string(),
        Some("Handle the reviewer concern.".to_string()),
    )
    .expect("rejection recorded");
    assert_eq!(
        rejected.acceptance().expect("acceptance").repair_attempts,
        1
    );

    let repair =
        retry_with_runtime_admission_in_store(&lifecycle_store, run_id, None, false, false, |_| {
            Ok(json!({}))
        })
        .expect("one rejection repair is available");
    let persisted_repair_plan =
        load_plan_in_store(&lifecycle_store, &repair.run_id).expect("restart loads repair plan");
    assert!(persisted_repair_plan.tasks[0]
        .instructions
        .contains("Handle the reviewer concern."));
    assert_eq!(
        persisted_repair_plan.tasks[0].inputs["cook_loop"]["reviewer_remediation"]["feedback"],
        "Handle the reviewer concern."
    );
    assert_eq!(
        rejected
            .acceptance()
            .expect("acceptance")
            .rejection_feedback(),
        Some("Handle the reviewer concern."),
        "reviewer feedback remains durable for the Cook repair planner"
    );
    let error = retry_with_runtime_admission_in_store(
        &lifecycle_store,
        &repair.run_id,
        None,
        false,
        false,
        |_| Ok(json!({})),
    )
    .expect_err("repair is bounded to one attempt");
    assert!(error.message.contains("repair budget is exhausted"));

    record_promotion_in_store(
        &lifecycle_store,
        run_id,
        applied_acceptance_promotion("candidate-b", "base-a"),
    )
    .expect("replacement promotion invalidates rejection");
    let accepted = record_acceptance_verdict_with_feedback_in_store(
        &lifecycle_store,
        run_id,
        AgentTaskAcceptanceVerdict::Accepted,
        vec!["review://fixture/acceptance".to_string()],
        "fixture-token".to_string(),
        None,
    )
    .expect("acceptance recorded");
    let acceptance = accepted.acceptance().cloned().expect("acceptance");
    let attestation = acceptance
        .attestation
        .as_ref()
        .expect("durable attestation")
        .clone();
    let request = AgentTaskAcceptanceVerificationRequest {
        requirement: acceptance.requirement,
        verdict: AgentTaskAcceptanceVerdict::Accepted,
        candidate: acceptance.candidate,
        base_sha: acceptance.base_sha,
        evidence_refs: vec!["review://fixture/acceptance".to_string()],
        token: String::new(),
    };
    // Rebuilding the request from disk models a fresh controller process;
    // revalidation depends only on the durable signed evidence.
    revalidate_durable_attestation(&request, &attestation)
        .expect("restart revalidates durable acceptance");
}

#[test]
fn acceptance_invalidates_a_dirty_candidate_replacement_at_the_same_head() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let mut plan = test_plan();
    plan.metadata = json!({
        "acceptance": { "authority": "independent-review", "policy": "release-v1" },
    });
    let run_id = "acceptance-dirty-same-head";
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(json!({})))
        .expect("submitted");
    record_promotion_in_store(
        &lifecycle_store,
        run_id,
        applied_acceptance_promotion_with_fingerprint("unchanged-head", "base-a", "clean-tree"),
    )
    .expect("clean promotion recorded");
    let _verifier = AcceptanceVerifierTestGuard::install(Box::new(FixtureAcceptanceVerifier));
    record_acceptance_verdict_with_feedback_in_store(
        &lifecycle_store,
        run_id,
        AgentTaskAcceptanceVerdict::Accepted,
        vec!["review://fixture/7".to_string()],
        "fixture-token".to_string(),
        None,
    )
    .expect("clean candidate accepted");

    let replaced = record_promotion_in_store(
        &lifecycle_store,
        run_id,
        applied_acceptance_promotion_with_fingerprint(
            "unchanged-head",
            "base-a",
            "dirty-replacement-tree",
        ),
    )
    .expect("dirty replacement recorded");
    let acceptance = replaced.acceptance().expect("acceptance record");
    assert_eq!(acceptance.verdict, AgentTaskAcceptanceVerdict::Pending);
    assert_eq!(acceptance.candidate.head, "unchanged-head");
    assert_eq!(acceptance.candidate.tree, "dirty-replacement-tree");
    assert_eq!(acceptance.history.len(), 1);
}

#[test]
fn aggregate_only_remote_dispatch_failure_preserves_lab_outcome_details() {
    with_isolated_home(|_| {
        let aggregate = AgentTaskAggregate {
            schema: AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
            plan_id: "remote-plan".to_string(),
            totals: AgentTaskAggregateTotals {
                failed: 1,
                ..AgentTaskAggregateTotals::default()
            },
            outcomes: vec![AgentTaskOutcome {
                task_id: "cook-conductor".to_string(),
                status: crate::agent_task::AgentTaskOutcomeStatus::Failed,
                summary: Some("Remote provider agent task failed.".to_string()),
                failure_classification: Some(AgentTaskFailureClassification::Provider),
                evidence_refs: vec![AgentTaskEvidenceRef {
                    kind: "provider-run".to_string(),
                    uri: "homeboy://provider/runs/provider-run-1".to_string(),
                    label: Some("Provider run".to_string()),
                }],
                outputs: serde_json::json!({
                    "provider_run_result": {
                        "schema": "custom-provider/agent-task-run-result/v1",
                        "run_id": "provider-run-1",
                        "status": "failed",
                        "failure_classification": "runtime",
                        "metadata": {
                            "remote_plan_ref": "remote-plan",
                            "remote_run_ref": "remote-run"
                        }
                    }
                }),
                metadata: serde_json::json!({
                    "provider": "fixture.agent-task-executor",
                    "remote_run_id": "provider-run-1",
                }),
                ..Default::default()
            }],
            events: Vec::new(),
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: AgentTaskQueueStatus {
                max_concurrency: 1,
                completed: 1,
                ..AgentTaskQueueStatus::default()
            },
        };
        let envelope = serde_json::json!({
            "schema": "homeboy/agent-task-dispatch/v1",
            "run_id": "remote-run",
            "plan_id": "remote-plan",
            "state": "failed",
            "aggregate": aggregate,
        });

        let record = record_remote_dispatch_failure(
            AgentTaskRemoteDispatchFailure {
                identity: RunDispatchIdentity {
                    run_id: "conductor-full-loop-proof-retry2-20260611",
                    runner_id: "lab-a",
                },
                local_command: vec![
                    "homeboy".to_string(),
                    "agent-task".to_string(),
                    "cook".to_string(),
                ],
                remote_command: vec![
                    "homeboy".to_string(),
                    "agent-task".to_string(),
                    "cook".to_string(),
                ],
                remote_workspace: "/runner/workspace/conductor",
                stdout: &envelope.to_string(),
                stderr: "",
                exit_code: 1,
            },
            &envelope,
        )
        .expect("aggregate-only dispatch failure recorded")
        .expect("dispatch envelope recognized");

        let loaded =
            reconcile_status("conductor-full-loop-proof-retry2-20260611").expect("status loaded");
        let log = logs("conductor-full-loop-proof-retry2-20260611").expect("logs loaded");
        let artifacts =
            artifacts("conductor-full-loop-proof-retry2-20260611").expect("artifacts loaded");
        let raw_aggregate = test_lifecycle_store()
            .aggregate_source("conductor-full-loop-proof-retry2-20260611")
            .expect("aggregate source");

        assert_eq!(record.run_id, "conductor-full-loop-proof-retry2-20260611");
        assert_eq!(loaded.state(), RunExecutionState::Failed);
        assert_eq!(loaded.tasks[0].task_id, "cook-conductor");
        assert_eq!(loaded.tasks[0].state(), ControlPlaneState::Failed);
        assert_eq!(loaded.tasks[0].backend, "fixture.agent-task-executor");
        assert_eq!(loaded.provider_handles().len(), 1);
        assert_eq!(
            loaded.provider_handles()[0].provider_run_id,
            "provider-run-1"
        );
        assert_eq!(loaded.remote_run_id().unwrap_or_default(), "remote-run");
        assert!(
            log.events.iter().any(|event| event.data["message"].as_str()
                == Some("Remote provider agent task failed.")),
            "canonical logs retain the remote dispatch failure"
        );
        assert_eq!(artifacts.evidence_refs[0].kind, "provider-run");
        assert!(raw_aggregate.contains("custom-provider/agent-task-run-result/v1"));
        assert!(raw_aggregate.contains("failure_classification"));
        assert!(raw_aggregate.contains("remote_plan_ref"));
    });
}

#[test]
fn completed_generic_executor_outcome_preserves_runtime_evidence_without_provider_run_id() {
    with_isolated_home(|_| {
        let mut plan = test_plan();
        let workspace = TempDir::new().expect("workspace");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .execute(&["init", "-b", "main"]);
        std::fs::write(
            workspace.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\n",
        )
        .expect("manifest");
        std::fs::write(workspace.path().join(".gitignore"), "target/\n").expect("ignore target");
        std::fs::create_dir_all(workspace.path().join("target/debug")).expect("target");
        std::fs::write(workspace.path().join("target/debug/app"), "artifact").expect("artifact");
        plan.tasks[0].workspace.root = Some(workspace.path().display().to_string());
        plan.tasks[0].executor.backend = "pi".to_string();
        plan.tasks[0].executor.model = None;
        let mut aggregate = succeeded_aggregate(&plan);
        aggregate.outcomes[0].metadata = json!({ "model": "openai/gpt-5.6-terra" });

        let record = record_completed_run(&plan, &aggregate, Some("generic-executor-outcome"))
            .expect("recorded");
        let runtime = record
            .provider_runtime()
            .into_iter()
            .next()
            .expect("canonical executor runtime evidence");

        assert!(record.provider_handles().is_empty());
        assert_eq!(runtime.backend, "pi");
        assert_eq!(runtime.state, ProviderRuntimeState::Succeeded);
        // The task keeps what was requested; the runtime names what ran.
        assert_eq!(record.tasks[0].model, None);
        assert!(runtime.external_runtime_ids.is_empty());
        assert_eq!(
            runtime.metadata["evidence_source"],
            "canonical_executor_outcome"
        );
        assert_eq!(
            runtime.metadata["executor"]["model"],
            "openai/gpt-5.6-terra"
        );
        assert!(record
            .metadata()
            .get("automatic_artifact_retention")
            .is_none());
    });
}

#[test]
fn cancel_settles_queued_and_running_runs_with_paired_execution_state() {
    with_isolated_home(|_| {
        let plan = test_plan();
        for (run_id, running) in [("run-cancel", false), ("run-cancel-pairing", true)] {
            submit_plan(&plan, Some(run_id)).expect("submitted");
            if running {
                mark_running(run_id).expect("marked running");
            }

            let cancelled = cancel(run_id).expect("cancelled");

            assert_eq!(cancelled.state(), RunExecutionState::Cancelled, "{run_id}");
            assert_eq!(
                cancelled.lifecycle.execution.state,
                RunExecutionState::Cancelled,
                "{run_id}"
            );
            assert_eq!(cancelled.tasks[0].state(), ControlPlaneState::Cancelled);
            assert!(cancelled.cancellation().unwrap().requested_at.is_some());
        }
    });
}

/// The aggregate source is served from the run's SQLite row, the single
/// aggregate store; there is no run-directory file to fall back to.
#[test]
fn aggregate_source_loads_completed_run_from_the_run_row() {
    with_isolated_home(|_| {
        let lifecycle_store = test_lifecycle_store();
        let plan = test_plan();
        let aggregate = AgentTaskAggregate {
            schema: AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
            plan_id: plan.plan_id.clone(),
            totals: AgentTaskAggregateTotals {
                queued: 1,
                succeeded: 1,
                ..AgentTaskAggregateTotals::default()
            },
            outcomes: vec![AgentTaskOutcome {
                task_id: "task-a".to_string(),
                status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
                summary: Some("ok".to_string()),
                ..Default::default()
            }],
            events: Vec::new(),
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: Default::default(),
        };
        record_completed_run(&plan, &aggregate, Some("run-source")).expect("recorded");
        assert!(!lifecycle_store
            .run_dir("run-source")
            .join("aggregate.json")
            .exists());

        let raw = lifecycle_store
            .aggregate_source("run-source")
            .expect("aggregate source");

        assert!(raw.contains("task-a"));
    });
}

/// A run started through the production `Start` advance.
fn running_run(store: &AgentTaskLifecycleStore, run_id: &str) -> AgentTaskRunRecord {
    store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submit exact run");
    let mut record = store.read_record(run_id).expect("queued record");
    set_run_state(&mut record, RunExecutionState::Running);
    record.tasks[0].set_state_for_test(ControlPlaneState::Running);
    store
        .advance_record(&mut record, AgentTaskAdvance::Start, |_, _| Ok(()))
        .expect("start the run");
    let record = store.read_record(run_id).expect("running record");
    assert_eq!(record.state(), RunExecutionState::Running);
    record
}

/// Commit a runner-observed cancellation the way the runner projection does:
/// one terminal record commit that sets `Cancelled` and stamps its provenance.
fn commit_runner_cancellation(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
    provenance: &Value,
) -> AgentTaskRunRecord {
    let mut prepared = store.read_record(run_id).expect("live record");
    set_run_state(&mut prepared, RunExecutionState::Cancelled);
    for task in &mut prepared.tasks {
        if matches!(
            task.state(),
            ControlPlaneState::Queued | ControlPlaneState::Running
        ) {
            task.set_state_for_test(ControlPlaneState::Cancelled);
        }
    }
    match store
        .commit_cancelled_record(
            &prepared,
            RunCancellation {
                provenance: Some(provenance.clone()),
                ..RunCancellation::default()
            },
        )
        .expect("runner cancellation commits")
    {
        crate::agent_task_lifecycle::terminal_transition::TerminalRecordCommit::Committed(
            committed,
        ) => committed,
        other => panic!("runner cancellation was superseded: {other:?}"),
    }
}

fn run_cancelled_receipts(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Vec<homeboy_control_plane_contract::ControlPlaneEvent> {
    logs_in_store(store, run_id)
        .expect("events")
        .events
        .into_iter()
        .filter(|event| event.kind == "run.cancelled")
        .collect()
}

/// The stored snapshot is the only read: a runner cancellation is committed
/// as `Cancelled`, and every read surface reports it without writing.
#[test]
fn runner_cancellation_is_stored_and_every_read_agrees_without_writing() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "run-15276-pruned-runner-cancellation";
    running_run(&store, run_id);
    // The runner's job is gone; no read may need it.
    store
        .rewrite_record_for_test(run_id, |record| {
            record.set_runner_binding_for_test(Some("missing-runner"), Some("pruned-job"));
        })
        .unwrap();
    assert_eq!(
        store.read_record(run_id).unwrap().state(),
        RunExecutionState::Running
    );

    let provenance = json!({
        "actor": "runner", "cause": "runner_job_cancelled",
        "reason": "runner job was cancelled", "timestamp": "2026-09-29T11:34:49+00:00",
        "recovery_action": "inspect retained runner cancellation evidence"
    });
    commit_runner_cancellation(&store, run_id, &provenance);
    let receipts = run_cancelled_receipts(&store, run_id);
    assert_eq!(receipts.len(), 1);

    let stored_snapshot = || {
        store
            .open_observation_readonly()
            .unwrap()
            .get_run(run_id)
            .unwrap()
            .unwrap()
    };
    let before = stored_snapshot();
    assert_eq!(before.metadata_json["agent_task_run"]["state"], "cancelled");
    assert_eq!(
        before.status,
        homeboy_core::observation::RunStatus::Skipped.as_str(),
        "`runs.status` agrees with the stored cancellation"
    );

    for _ in 0..2 {
        let cancelled = store.read_record(run_id).unwrap();
        assert_eq!(cancelled.state(), RunExecutionState::Cancelled);
        assert_eq!(cancelled.tasks[0].state(), ControlPlaneState::Cancelled);
        assert_eq!(
            cancelled
                .cancellation()
                .unwrap()
                .provenance
                .as_ref()
                .unwrap(),
            &provenance
        );
        assert_eq!(
            cancelled.lifecycle.execution.state,
            RunExecutionState::from(RunExecutionState::Cancelled)
        );
        assert_eq!(
            store.read_record_bounded(run_id).unwrap().state(),
            RunExecutionState::Cancelled
        );
    }
    let (listed, _) = store.read_all_records_with_health().unwrap();
    assert_eq!(
        listed
            .iter()
            .find(|listed| listed.run_id == run_id)
            .map(|listed| listed.state()),
        Some(RunExecutionState::Cancelled),
        "registry listings read the same stored snapshot"
    );
    assert_eq!(status_state(&store, run_id), RunExecutionState::Cancelled);
    // Reads never write: the stored row is untouched and no new receipt was
    // appended.
    assert_eq!(stored_snapshot().metadata_json, before.metadata_json);
    assert_eq!(run_cancelled_receipts(&store, run_id), receipts);
}

/// Append `count` runner job events for `run_id` through the production
/// runner-projection path: the record the controller commits observes the
/// events, and the single write path derives one canonical `runner.progress`
/// event per entry.
fn append_runner_progress_events(store: &AgentTaskLifecycleStore, run_id: &str, count: u64) {
    let job_id = uuid::Uuid::from_u128(15718);
    let events = (1..=count)
        .map(|sequence| homeboy_core::api_jobs::JobEvent {
            sequence,
            job_id,
            kind: JobEventKind::Progress,
            timestamp_ms: 1_790_000_000_000 + sequence,
            message: Some(format!("runner tick {sequence}")),
            data: None,
        })
        .collect::<Vec<_>>();
    store
        .advance_runner_phase(run_id, |record, write| {
            record.observe_runner_job_events(write, &events);
            true
        })
        .expect("runner progress events appended");
}

fn status_state(store: &AgentTaskLifecycleStore, run_id: &str) -> RunExecutionState {
    reconcile_status_in_store(store, run_id, AgentTaskStatusOptions::default(), true)
        .expect("status")
        .record
        .state()
}

/// A runner-observed cancellation's `run.cancelled` receipt outlives
/// the bounded progress window. After more than 100 newer events the bounded
/// stream no longer carries it, the durable receipt still does, and a later operator
/// cancellation reuses the runner's provenance from that receipt.
#[test]
fn runner_cancellation_receipt_survives_payload_pruning_and_a_stale_write() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "run-15718-receipt-outlives-pruning";
    running_run(&store, run_id);

    let provenance = json!({
        "actor": "runner", "cause": "runner_job_cancelled",
        "reason": "runner job was cancelled", "timestamp": "2026-10-09T11:00:00+00:00",
        "recovery_action": "inspect retained runner cancellation evidence"
    });
    commit_runner_cancellation(&store, run_id, &provenance);
    let before = run_cancelled_receipts(&store, run_id);
    let cancelled = cancel_run_in_store(&store, run_id, Some("operator requested stop"))
        .expect("operator cancellation converges before pruning");
    assert_eq!(
        cancelled
            .cancellation()
            .unwrap()
            .provenance
            .as_ref()
            .unwrap(),
        &provenance
    );
    assert_eq!(run_cancelled_receipts(&store, run_id), before);

    let receipt = before
        .into_iter()
        .next()
        .expect("canonical cancellation receipt");

    append_runner_progress_events(&store, run_id, 150);
    assert!(
        run_cancelled_receipts(&store, run_id).is_empty(),
        "the bounded progress stream no longer carries the receipt"
    );
    let durable = store
        .open_observation_readonly()
        .unwrap()
        .durable_control_plane_event(
            &homeboy_control_plane_contract::RunId::new(run_id).unwrap(),
            "run.cancelled",
        )
        .unwrap()
        .expect("the receipt payload is exempt from pruning");
    assert_eq!(durable.data, receipt.data);

    assert_eq!(status_state(&store, run_id), RunExecutionState::Cancelled);
    let read = store.read_record(run_id).unwrap();
    assert_eq!(read.state(), RunExecutionState::Cancelled);
    assert_eq!(read.tasks[0].state(), ControlPlaneState::Cancelled);
    assert_eq!(
        read.cancellation().unwrap().provenance.as_ref().unwrap(),
        &provenance
    );
    assert_eq!(
        read.cancellation().unwrap().provenance.as_ref().unwrap(),
        &durable.data["provenance"]
    );

    let cancelled = cancel_run_in_store(&store, run_id, Some("operator requested stop"))
        .expect("operator cancellation converges after pruning");
    assert_eq!(
        cancelled
            .cancellation()
            .unwrap()
            .provenance
            .as_ref()
            .unwrap(),
        &provenance
    );
}

#[test]
fn cancel_run_reclaims_stale_running_record() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, "run-cancel-stale", |_| Ok(json!({})))
        .expect("submitted");
    reserve_provider_execution_in_store(&lifecycle_store, "run-cancel-stale", &plan.tasks[0], 1)
        .expect("provider execution reserved");
    let mut record = lifecycle_store
        .read_record("run-cancel-stale")
        .expect("record");
    record.set_state_for_test(RunExecutionState::Running);
    record.tasks[0].set_state_for_test(ControlPlaneState::Running);
    record.set_runner_pid_for_test(u32::MAX);
    // Reserving provider execution records the libtest process as its owner.
    // Leaving that live PID in this stale-owner fixture makes cancellation
    // terminate every subprocess owned by parallel peer tests (#11897).
    record.set_run_owner_for_test(StoredRunOwner::for_test(
        RunOwnerRole::Provider,
        u32::MAX,
        None,
    ));
    lifecycle_store
        .write_record(&record)
        .expect("stored stale record");

    let cancelled = cancel_run_in_store(&lifecycle_store, "run-cancel-stale", None)
        .expect("stale run cancelled");

    assert_eq!(cancelled.state(), RunExecutionState::Cancelled);
    assert_eq!(cancelled.tasks[0].state(), ControlPlaneState::Cancelled);
    assert!(cancelled.terminal_evidence().cancelled_stale_running);
    assert_eq!(
        cancelled.provider_executions()[0].state,
        ProviderExecutionState::Cancelled
    );
    assert!(cancelled.provider_executions()[0].finished_at.is_some());
    assert!(!cancelled.is_stale_running());
    let recovery = cancelled
        .cancellation()
        .unwrap()
        .live_unsupported
        .as_ref()
        .unwrap();
    assert_eq!(
        recovery["reason"],
        json!("recorded owner pid is not running on this host")
    );
    assert!(
        recovery["recovery_commands"]
            .as_array()
            .expect("recovery commands")
            .is_empty(),
        "a PID already proved absent must not receive signal advice"
    );
}

#[test]
fn replaying_cancel_repairs_stale_provider_execution() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, "run-cancel-replay", |_| Ok(json!({})))
        .expect("submitted");
    reserve_provider_execution_in_store(&lifecycle_store, "run-cancel-replay", &plan.tasks[0], 1)
        .expect("provider execution reserved");
    let mut record = lifecycle_store
        .read_record("run-cancel-replay")
        .expect("record");
    record.set_state_for_test(RunExecutionState::Cancelled);
    record.tasks[0].set_state_for_test(ControlPlaneState::Cancelled);
    lifecycle_store
        .write_record(&record)
        .expect("legacy cancelled record");

    let repaired = cancel_run_in_store(&lifecycle_store, "run-cancel-replay", None)
        .expect("replayed cancellation");

    assert_eq!(repaired.state(), RunExecutionState::Cancelled);
    assert_eq!(
        repaired.provider_executions()[0].state,
        ProviderExecutionState::Cancelled
    );
    assert!(repaired.provider_executions()[0].finished_at.is_some());
}

#[test]
fn replaying_cancel_recovers_stale_released_and_orphaned_scratch_before_bounded_cleanup() {
    with_isolated_home(|_| {
        let run_id = "run-cancel-scratch-replay";
        let plan = test_plan();
        submit_plan(&plan, Some(run_id)).expect("submitted");
        reserve_provider_execution_in_store(&test_lifecycle_store(), run_id, &plan.tasks[0], 1)
            .expect("provider execution reserved");

        let released = crate::controller_scratch::allocate_attempt_at(
            &homeboy_core::paths::homeboy_data().expect("data root"),
            run_id,
            &plan.plan_id,
            &plan.tasks[0].task_id,
            1,
        )
        .expect("released scratch");
        let orphaned = crate::controller_scratch::allocate_attempt_at(
            &homeboy_core::paths::homeboy_data().expect("data root"),
            run_id,
            &plan.plan_id,
            &plan.tasks[0].task_id,
            2,
        )
        .expect("orphaned scratch");
        prepare_dirty_scheduler_workspace(&released.path);
        prepare_dirty_scheduler_workspace(&orphaned.path);
        // Model the reported retained-byte incident without allocating physical
        // disk. `path_size` reports this logical sparse-file size.
        std::fs::File::create(released.path.join("retained-scratch.bin"))
            .expect("retained scratch")
            .set_len(178_650_000_000)
            .expect("sparse retained scratch");
        crate::controller_scratch::abandon_attempt_for_test(&released)
            .expect("dead released owner");
        crate::controller_scratch::abandon_attempt_for_test(&orphaned).expect("dead orphan owner");
        crate::controller_scratch::release_attempt(
            &released,
            "legacy_provider_release",
            json!({ "legacy": true }),
        )
        .expect("record stale released resource");

        let mut record = store::read_record(run_id).expect("record");
        record.set_state_for_test(RunExecutionState::Cancelled);
        record.tasks[0].set_state_for_test(ControlPlaneState::Cancelled);
        test_lifecycle_store()
            .write_record(&record)
            .expect("legacy cancelled record");

        // A terminal cleanup pass made this dead allocation look orphaned before
        // cancellation replay could project its tracked source state.
        let orphaned_preview = crate::controller_scratch::cleanup(
            crate::controller_scratch::ControllerScratchCleanupOptions {
                apply: false,
                limit: 2,
                full: false,
                retention_override_seconds: Some(0),
            },
            None,
            None,
        )
        .expect("orphan stale resource");
        assert_eq!(orphaned_preview.candidate_count, 0);

        let repaired = cancel_run(run_id, None).expect("replayed cancellation");
        assert_eq!(
            repaired.provider_executions()[0].state,
            ProviderExecutionState::Cancelled
        );

        let preview = crate::controller_scratch::cleanup(
            crate::controller_scratch::ControllerScratchCleanupOptions {
                apply: false,
                limit: 1,
                full: false,
                retention_override_seconds: Some(0),
            },
            None,
            None,
        )
        .expect("recovery-backed cleanup preview");
        assert_eq!(preview.candidate_count, 1);
        assert_eq!(preview.candidates.len(), 1);
        assert_eq!(preview.uninspected_resource_count, 1);
        assert!(preview.estimated_bytes > 0);

        let first = crate::controller_scratch::cleanup(
            crate::controller_scratch::ControllerScratchCleanupOptions {
                apply: true,
                limit: 1,
                full: false,
                retention_override_seconds: Some(0),
            },
            None,
            None,
        )
        .expect("first bounded cleanup");
        assert_eq!(first.applied_count, 1);
        let second = crate::controller_scratch::cleanup(
            crate::controller_scratch::ControllerScratchCleanupOptions {
                apply: true,
                limit: 1,
                full: false,
                retention_override_seconds: Some(0),
            },
            first.next_cursor.as_deref(),
            None,
        )
        .expect("second bounded cleanup");
        assert_eq!(second.applied_count, 1);
        assert!(first.reclaimed_bytes + second.reclaimed_bytes >= 178_650_000_000);
        assert!(!released.path.exists());
        assert!(!orphaned.path.exists());
    });
}

fn prepare_dirty_scheduler_workspace(scratch: &std::path::Path) {
    let workspace = scratch.join("workspace");
    std::fs::create_dir(&workspace).expect("workspace");
    run_git(&workspace, &["init", "-b", "main"]);
    std::fs::write(workspace.join("tracked.txt"), "base\n").expect("base file");
    run_git(&workspace, &["add", "."]);
    run_git(
        &workspace,
        &[
            "-c",
            "user.name=Homeboy",
            "-c",
            "user.email=homeboy@example.test",
            "commit",
            "-m",
            "base",
        ],
    );
    std::fs::write(workspace.join("tracked.txt"), "candidate\n").expect("tracked candidate");

    let fixture = scratch.join("hb-test-generated-fixture");
    std::fs::create_dir(&fixture).expect("generated fixture");
    run_git(&fixture, &["init", "-b", "main"]);
    std::fs::write(fixture.join("untracked.txt"), "generated\n").expect("fixture state");
}

use homeboy_test_support::git::run as run_git;

#[test]
fn local_provider_reservation_persists_reusable_owner_identity_before_execution() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, "owner-identity", |_| Ok(json!({})))
        .expect("submitted");
    reserve_provider_execution_in_store(&lifecycle_store, "owner-identity", &plan.tasks[0], 1)
        .expect("reserved");

    let record = lifecycle_store
        .read_record("owner-identity")
        .expect("record");
    let owner = record
        .run_owner(RunOwnerRole::Provider)
        .expect("provider owner");
    assert_eq!(owner.pid(), Some(std::process::id()));
    assert!(owner.process_owner().unwrap().start_identity.is_some());
    let execution = &record.provider_executions()[0];
    assert_eq!(execution.owner_identity, "owner-identity:task-a:1");
    assert_eq!(
        execution.execution_identity,
        "owner-identity:task-a:1:execution"
    );
    assert!(execution.is_running());
}

#[test]
fn status_does_not_terminalize_a_live_owner_after_provider_success() {
    with_isolated_home(|_| {
        let plan = test_plan();
        submit_plan(&plan, Some("owner-live-late-import")).expect("submitted");
        mark_running("owner-live-late-import").expect("running");
        reserve_provider_execution_in_store(
            &test_lifecycle_store(),
            "owner-live-late-import",
            &plan.tasks[0],
            1,
        )
        .expect("reserved");
        record_provider_execution_terminal_in_store(
            &test_lifecycle_store(),
            "owner-live-late-import",
            "task-a",
            1,
            ProviderExecutionState::Succeeded,
        )
        .expect("provider success recorded");

        // Repeated status reads keep a live owner running.
        for _ in 0..2 {
            let record =
                reconcile_status("owner-live-late-import").expect("status before aggregate import");
            assert_eq!(record.state(), RunExecutionState::Running);
        }
    });
}

#[test]
fn legacy_provider_reservation_without_owner_proof_remains_joinable() {
    with_isolated_home(|_| {
        let plan = test_plan();
        submit_plan(&plan, Some("owner-legacy")).expect("submitted");
        mark_running("owner-legacy").expect("running");
        reserve_provider_execution_in_store(
            &test_lifecycle_store(),
            "owner-legacy",
            &plan.tasks[0],
            1,
        )
        .expect("reserved");
        rewrite_record_for_test("owner-legacy", |record| {
            record.release_run_owner(&SealedWrite::for_test(), RunOwnerRole::Provider);
        })
        .expect("legacy reservation fixture");

        let record = reconcile_status("owner-legacy").expect("legacy status");
        assert_eq!(record.state(), RunExecutionState::Running);
    });
}

#[cfg(target_os = "linux")]
#[test]
fn pid_starttime_mismatch_reclaims_a_reused_provider_pid_without_signalling_it() {
    with_isolated_home(|_| {
        let plan = test_plan();
        submit_plan(&plan, Some("owner-pid-reused")).expect("submitted");
        mark_running("owner-pid-reused").expect("running");
        reserve_provider_execution_in_store(
            &test_lifecycle_store(),
            "owner-pid-reused",
            &plan.tasks[0],
            1,
        )
        .expect("reserved");
        rewrite_record_for_test("owner-pid-reused", |record| {
            record.set_runner_pid_for_test(u32::MAX);
            record.set_run_owner_for_test(StoredRunOwner::for_test(
                RunOwnerRole::Provider,
                std::process::id(),
                Some(homeboy_core::process::ProcessStartIdentity::Linux { starttime_ticks: 0 }),
            ));
        })
        .expect("reused PID fixture");

        let record = reconcile_status("owner-pid-reused").expect("reconcile PID reuse");
        assert_eq!(record.state(), RunExecutionState::Failed);
        assert!(homeboy_engine_primitives::command::process_is_running(
            std::process::id()
        ));
    });
}

/// An observer lost before any provider started produced no work; its
/// interrupted owner says so instead of claiming provider execution.
#[test]
fn interrupted_owner_without_provider_execution_reports_before_provider_start() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let plan = test_plan();
        let run_id = "observer-interrupted-before-provider";
        submit_plan(&plan, Some(run_id)).expect("submitted");
        mark_running(run_id).expect("running");
        rewrite_record_for_test(run_id, |record| {
            record.release_run_owner(
                &crate::agent_task_lifecycle::SealedWrite::for_test(),
                crate::agent_task_lifecycle::RunOwnerRole::Runner,
            );
        })
        .expect("unverifiable observer");

        let failed = record_interrupted_local_owner_in_store(&store, run_id)
            .expect("record interrupted observer");
        assert_eq!(failed.state(), RunExecutionState::Failed);
        assert_eq!(failed.provider_executions_consumed(), json!(0));
        assert_eq!(
            failed
                .terminal_evidence()
                .interrupted_owner
                .as_ref()
                .expect("interrupted owner")
                .stop_reason,
            "local Cook observer was interrupted before the provider started; no work was produced"
        );
        assert_eq!(
            failed
                .terminal_evidence()
                .interrupted_owner
                .as_ref()
                .expect("interrupted owner")
                .cause,
            "observer_interrupted_before_provider_execution"
        );
        assert!(
            !failed
                .terminal_evidence()
                .interrupted_owner
                .as_ref()
                .expect("interrupted owner")
                .provider_budget_consumed
        );
    });
}

#[cfg(unix)]
#[test]
fn dead_local_provider_owner_terminalizes_running_reservation_once() {
    with_isolated_home(|_| {
        let plan = test_plan();
        submit_plan(&plan, Some("owner-dead")).expect("submitted");
        mark_running("owner-dead").expect("running");
        reserve_provider_execution_in_store(
            &test_lifecycle_store(),
            "owner-dead",
            &plan.tasks[0],
            1,
        )
        .expect("reserved");
        let mut owner = Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("start provider owner");
        rewrite_record_for_test("owner-dead", |record| {
            record.set_runner_pid_for_test(u32::MAX);
            record.set_run_owner_for_test(StoredRunOwner::for_test(
                RunOwnerRole::Provider,
                owner.id(),
                None,
            ));
        })
        .expect("provider owner fixture");
        owner.kill().expect("interrupt provider owner");
        owner.wait().expect("reap provider owner");

        let terminal = reconcile_status("owner-dead").expect("reconciled status");
        let replay = reconcile_status("owner-dead").expect("idempotent status");
        assert_eq!(terminal.state(), RunExecutionState::Failed);
        assert_eq!(replay.state(), RunExecutionState::Failed);
        assert_eq!(replay.runner_phase().retryable, Some(true));
        assert!(replay
            .cancellation()
            .and_then(|c| c.reason.as_ref())
            .is_none());
        assert_eq!(
            replay.provider_executions()[0].state,
            ProviderExecutionState::Failed
        );
        assert_eq!(
            replay
                .provider_execution()
                .local_ownership
                .as_ref()
                .map(|ownership| ownership.state),
            Some(LocalProviderOwnershipState::OwnerDead)
        );
        assert_eq!(
            replay
                .terminal_evidence()
                .interrupted_owner
                .as_ref()
                .expect("interrupted owner")
                .stop_reason,
            "local Cook observer was interrupted during provider execution"
        );
        assert_eq!(replay.provider_executions_consumed(), json!(1));
        assert!(
            replay
                .terminal_evidence()
                .interrupted_owner
                .as_ref()
                .expect("interrupted owner")
                .provider_budget_consumed
        );
        assert!(
            replay
                .terminal_evidence()
                .interrupted_owner
                .as_ref()
                .expect("interrupted owner")
                .in_flight_work_may_be_duplicated
        );
        let aggregate = test_lifecycle_store()
            .read_aggregate("owner-dead")
            .expect("interrupted-owner aggregate");
        assert_eq!(
            aggregate.outcomes[0].diagnostics[0].class,
            "interrupted_owner"
        );
        assert!(aggregate.outcomes[0]
            .evidence_refs
            .iter()
            .any(|reference| { reference.kind == "interrupted-owner-candidate" }));
    });
}

#[test]
fn observer_interruption_is_retryable_but_operator_cancellation_stays_terminal() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let plan = test_plan();
        for run_id in ["observer-interrupted", "operator-cancelled"] {
            submit_plan(&plan, Some(run_id)).expect("submitted");
            mark_running(run_id).expect("running");
            reserve_provider_execution_in_store(&store, run_id, &plan.tasks[0], 1)
                .expect("reserved");
            rewrite_record_for_test(run_id, |record| {
                record.release_run_owner(
                    &crate::agent_task_lifecycle::SealedWrite::for_test(),
                    crate::agent_task_lifecycle::RunOwnerRole::Runner,
                );
                record.release_run_owner(&SealedWrite::for_test(), RunOwnerRole::Provider);
            })
            .expect("unverifiable owner");
        }

        let failed = record_interrupted_local_owner_in_store(&store, "observer-interrupted")
            .expect("record interrupted observer");
        assert_eq!(failed.state(), RunExecutionState::Failed);
        assert_eq!(failed.tasks[0].state(), ControlPlaneState::Failed);
        assert_eq!(failed.runner_phase().retryable, Some(true));
        assert!(failed
            .cancellation()
            .and_then(|c| c.reason.as_ref())
            .is_none());
        let aggregate = store
            .read_aggregate("observer-interrupted")
            .expect("aggregate");
        assert_eq!(aggregate.outcomes[0].status, AgentTaskOutcomeStatus::Failed);
        assert_eq!(
            aggregate.outcomes[0].failure_classification,
            Some(AgentTaskFailureClassification::ExecutionFailed)
        );
        let replay = record_interrupted_local_owner_in_store(&store, "observer-interrupted")
            .expect("replay interruption");
        assert_eq!(replay.revision, failed.revision);

        let cancelled = cancel_run_in_store(&store, "operator-cancelled", Some("operator stop"))
            .expect("operator cancellation");
        assert_eq!(cancelled.state(), RunExecutionState::Cancelled);
        let observed = record_interrupted_local_owner_in_store(&store, "operator-cancelled")
            .expect("observe after cancellation");
        assert_eq!(observed.state(), RunExecutionState::Cancelled);
        assert_eq!(observed.revision, cancelled.revision);
        assert!(observed.terminal_evidence().interrupted_owner.is_none());
    });
}

/// A runner job or controller staging job owns a Lab attempt. A local
/// observer exiting (detached launcher, execution step) must not interrupt it.
#[test]
fn interrupted_local_owner_leaves_remotely_owned_attempts_running() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        for (run_id, key) in [
            ("remote-runner-job", "runner_job_id"),
            ("remote-staging-job", "staging_job"),
        ] {
            submit_plan(&test_plan(), Some(run_id)).expect("submitted");
            mark_running(run_id).expect("running");
            rewrite_record_for_test(run_id, |record| {
                if key == "runner_job_id" {
                    record.set_runner_binding_for_test(Some("homeboy-lab"), Some("remote-owner"));
                } else {
                    record.controller_record_for_test().staging_job =
                        Some(crate::agent_task_lifecycle::LabStagingJob {
                            job_id: "remote-owner".to_string(),
                            runner_id: "homeboy-lab".to_string(),
                        });
                }
            })
            .expect("remote owner fixture");
            let before = store.read_record(run_id).expect("record");
            let after = record_interrupted_local_owner_in_store(&store, run_id).expect("observed");
            assert_eq!(after.state(), RunExecutionState::Running, "{key}");
            assert_eq!(after.revision, before.revision, "{key}");
        }
    });
}

#[cfg(unix)]
#[test]
fn dead_owner_does_not_call_late_provider_success_a_candidate_without_artifact() {
    with_isolated_home(|_| {
        let plan = test_plan();
        submit_plan(&plan, Some("owner-late-success")).expect("submitted");
        mark_running("owner-late-success").expect("running");
        reserve_provider_execution_in_store(
            &test_lifecycle_store(),
            "owner-late-success",
            &plan.tasks[0],
            1,
        )
        .expect("reserved");
        record_provider_execution_terminal_in_store(
            &test_lifecycle_store(),
            "owner-late-success",
            "task-a",
            1,
            ProviderExecutionState::Succeeded,
        )
        .expect("provider success recorded");
        let mut owner = Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("start provider owner");
        rewrite_record_for_test("owner-late-success", |record| {
            record.set_runner_pid_for_test(u32::MAX);
            record.set_run_owner_for_test(StoredRunOwner::for_test(
                RunOwnerRole::Provider,
                owner.id(),
                None,
            ));
        })
        .expect("provider owner fixture");
        owner.kill().expect("interrupt provider owner");
        owner.wait().expect("reap provider owner");

        let recovered = reconcile_status("owner-late-success").expect("recovered status");
        assert_ne!(
            recovered.state(),
            RunExecutionState::CandidateRecoverable,
            "provider completion without a harvested artifact is not a recoverable candidate"
        );
        assert_eq!(
            recovered.provider_executions()[0].state,
            ProviderExecutionState::Succeeded
        );
        assert_eq!(
            recovered
                .terminal_evidence()
                .interrupted_owner
                .as_ref()
                .expect("interrupted owner")
                .candidate_status,
            InterruptedCandidate::Unavailable
        );
        test_lifecycle_store()
            .read_aggregate("owner-late-success")
            .expect("interrupted-owner aggregate");
    });
}

// A terminal provider result remains authoritative when the observer exits
// before importing it. Reconciliation must persist the aggregate once.
#[cfg(unix)]
#[test]
fn terminal_provider_results_converge_once_without_a_live_owner() {
    with_isolated_home(|_| {
        let plan = test_plan();
        let store = test_lifecycle_store();
        // A released owner is unverifiable; a reaped one is proven dead.
        for (owner, provider_state, run_state, task_state, ownership) in [
            (
                "dead",
                ProviderExecutionState::Failed,
                RunExecutionState::Failed,
                ControlPlaneState::Failed,
                "provider_failed",
            ),
            (
                "released",
                ProviderExecutionState::Failed,
                RunExecutionState::Failed,
                ControlPlaneState::Failed,
                "provider_failed",
            ),
            (
                "released",
                ProviderExecutionState::Cancelled,
                RunExecutionState::Cancelled,
                ControlPlaneState::Cancelled,
                "provider_cancelled",
            ),
        ] {
            let run_id = format!("provider-{}-{owner}-owner", provider_state.as_str());
            submit_plan(&plan, Some(&run_id)).expect("submitted");
            mark_running(&run_id).expect("running");
            reserve_provider_execution_in_store(&store, &run_id, &plan.tasks[0], 1)
                .expect("reserved");
            record_provider_execution_terminal_in_store(
                &store,
                &run_id,
                "task-a",
                1,
                provider_state,
            )
            .expect("provider result recorded");
            let dead_owner = (owner == "dead").then(|| {
                let mut owner = Command::new("sleep")
                    .arg("60")
                    .spawn()
                    .expect("start foreground owner");
                let stored = StoredRunOwner::for_test(RunOwnerRole::Provider, owner.id(), None);
                owner.kill().expect("interrupt foreground owner");
                owner.wait().expect("reap foreground owner");
                stored
            });
            rewrite_record_for_test(&run_id, |record| {
                record.set_runner_pid_for_test(u32::MAX);
                match &dead_owner {
                    Some(owner) => record.set_run_owner_for_test(owner.clone()),
                    None => {
                        record.release_run_owner(&SealedWrite::for_test(), RunOwnerRole::Provider);
                    }
                }
            })
            .expect("interrupted foreground owner fixture");

            for _ in 0..2 {
                let record = reconcile_status(&run_id).expect("reconciled status");
                assert_eq!(record.state(), run_state, "{run_id}");
                assert_eq!(record.tasks[0].state(), task_state, "{run_id}");
                assert_eq!(
                    json!(record.provider_execution().local_ownership)["state"],
                    ownership,
                    "{run_id}"
                );
                assert_eq!(
                    record.provider_executions()[0].state,
                    provider_state,
                    "{run_id}"
                );
            }
            let aggregate = store
                .read_aggregate(&run_id)
                .expect("interrupted-owner aggregate");
            assert_eq!(aggregate.status(), run_state, "{run_id}");
            if run_state == RunExecutionState::Failed {
                assert_eq!(
                    aggregate.outcomes[0].diagnostics[0].class,
                    "interrupted_owner"
                );
            }
        }
    });
}

#[test]
fn cancellation_race_defers_to_a_durable_provider_success() {
    with_isolated_home(|_| {
        let plan = test_plan();
        submit_plan(&plan, Some("cancel-race")).expect("submitted");
        mark_running("cancel-race").expect("running");
        reserve_provider_execution_in_store(
            &test_lifecycle_store(),
            "cancel-race",
            &plan.tasks[0],
            1,
        )
        .expect("reserved");
        record_provider_execution_terminal_in_store(
            &test_lifecycle_store(),
            "cancel-race",
            "task-a",
            1,
            ProviderExecutionState::Succeeded,
        )
        .expect("provider success recorded");

        let deferred = cancel_run("cancel-race", Some("operator cancel"))
            .expect("cancellation defers to terminal provider");
        let replay = cancel_run("cancel-race", Some("operator cancel"))
            .expect("idempotent cancellation deferral");
        assert_eq!(deferred.state(), RunExecutionState::Running);
        assert_eq!(replay.state(), RunExecutionState::Running);
        assert_eq!(
            replay.provider_executions()[0].state,
            ProviderExecutionState::Succeeded
        );
        assert_eq!(replay.provider_executions_consumed(), json!(1));
    });
}

#[test]
fn provider_terminalization_observes_cancellation_that_won_the_race() {
    with_isolated_home(|_| {
        let plan = test_plan();
        submit_plan(&plan, Some("provider-terminal-cancel-race")).expect("submitted");
        mark_running("provider-terminal-cancel-race").expect("running");
        reserve_provider_execution_in_store(
            &test_lifecycle_store(),
            "provider-terminal-cancel-race",
            &plan.tasks[0],
            1,
        )
        .expect("reserved");
        rewrite_record_for_test("provider-terminal-cancel-race", |record| {
            // The test covers durable ordering, not process signalling. Remove
            // the reservation's libtest PID so cancelling this fixture cannot
            // kill subprocesses belonging to parallel tests (#11897).
            let write = &SealedWrite::for_test();
            record.release_run_owner(write, RunOwnerRole::Provider);
            record.release_run_owner(write, RunOwnerRole::Runner);
        })
        .expect("remove ambient test-harness owner");
        cancel_run("provider-terminal-cancel-race", Some("stale owner"))
            .expect("cancellation recorded");

        let terminal = record_provider_execution_terminal_in_store(
            &test_lifecycle_store(),
            "provider-terminal-cancel-race",
            "task-a",
            1,
            ProviderExecutionState::TimedOut,
        )
        .expect("provider timeout observes the durable cancellation");

        assert_eq!(terminal.state(), RunExecutionState::Cancelled);
        assert_eq!(
            terminal.provider_executions()[0].state,
            ProviderExecutionState::Cancelled
        );
        assert_eq!(terminal.provider_executions_consumed(), json!(1));
    });
}

#[test]
fn provider_terminalization_rejects_invalid_requests_without_writing() {
    with_isolated_home(|_| {
        let plan = test_plan();
        let store = test_lifecycle_store();
        submit_plan(&plan, Some("invalid-provider-terminal-state")).expect("submitted");
        reserve_provider_execution_in_store(
            &store,
            "invalid-provider-terminal-state",
            &plan.tasks[0],
            1,
        )
        .expect("reserved");

        let error = record_provider_execution_terminal_in_store(
            &store,
            "invalid-provider-terminal-state",
            "task-a",
            1,
            ProviderExecutionState::Running,
        )
        .expect_err("running is not a terminal provider state");
        assert_eq!(error.code, ErrorCode::ValidationInvalidArgument);
        assert_eq!(
            reconcile_status("invalid-provider-terminal-state")
                .expect("durable record")
                .provider_executions()[0]
                .state,
            ProviderExecutionState::Running
        );

        submit_plan(&plan, Some("missing-provider-terminal-attempt")).expect("submitted");
        let error = record_provider_execution_terminal_in_store(
            &store,
            "missing-provider-terminal-attempt",
            "task-a",
            1,
            ProviderExecutionState::TimedOut,
        )
        .expect_err("a terminal result needs a reserved execution attempt");
        assert_eq!(error.code, ErrorCode::InternalUnexpected);
    });
}

#[test]
fn record_health_reports_current_records_without_repairing_invalid_snapshots() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, "repairable-metadata", |_| Ok(json!({})))
        .expect("submitted");
    let store = homeboy_core::observation::ObservationStore::open_initialized_in_roots(
        &context.path_roots(),
    )
    .expect("store");
    let mut observation = store
        .get_run("repairable-metadata")
        .expect("read")
        .expect("observation");
    let current = observation.metadata_json.clone();
    let mut old_run_schema = current.clone();
    old_run_schema["agent_task_run"]["schema"] = json!("old-run-schema");
    let mut old_lifecycle_schema = current.clone();
    old_lifecycle_schema["agent_task_run"]["lifecycle"]["schema"] = json!("old-lifecycle-schema");
    // Every variant the decoder refuses is listed in
    // `malformed_typed_handoff_variants_fail_closed`.
    let malformed_handoff = AgentTaskLabHandoff::pending(
        "homeboy-lab",
        "invalid".to_string(),
        "2026-01-01T00:02:00+00:00".to_string(),
    );
    let mut stored_malformed_handoff = current.clone();
    stored_malformed_handoff["agent_task_run"]["lab_handoff"] = json!(malformed_handoff);
    // The validated writer refuses the same handoff, so only a raw row can hold it (#11446).
    let refused = lifecycle_store
        .rewrite_record_for_test("repairable-metadata", |record| {
            record.set_lab_handoff(&SealedWrite::for_test(), Some(malformed_handoff));
        })
        .expect_err("validated writer rejects a malformed handoff");
    assert_eq!(refused.code, ErrorCode::InternalJsonError);

    use AgentTaskRecordHealthReason::{MalformedMetadata, MissingMetadata};
    for (name, metadata, reason) in [
        ("current", current, None),
        ("missing", json!({}), Some(MissingMetadata)),
        (
            "malformed",
            json!({ "agent_task_run": [] }),
            Some(MalformedMetadata),
        ),
        ("old run schema", old_run_schema, Some(MalformedMetadata)),
        (
            "old lifecycle schema",
            old_lifecycle_schema,
            Some(MalformedMetadata),
        ),
        (
            "malformed typed handoff",
            stored_malformed_handoff,
            Some(MalformedMetadata),
        ),
    ] {
        observation.metadata_json = metadata;
        store
            .upsert_imported_run(&observation)
            .expect("store fixture");
        let (records, health) =
            list_records_with_health_in_store(&lifecycle_store).expect("health");
        assert_eq!(records.len(), usize::from(reason.is_none()), "{name}");
        assert_eq!(health.healthy, records.len(), "{name}");
        assert_eq!(health.malformed, usize::from(reason.is_some()), "{name}");
        assert_eq!(
            health
                .samples
                .into_iter()
                .map(|sample| sample.reason)
                .collect::<Vec<_>>(),
            reason.into_iter().collect::<Vec<_>>(),
            "{name}"
        );
        // A plan is present for every case but never used to reconstruct the row (#15742).
        let stored = store.get_run(&observation.id).expect("read").expect("row");
        assert_eq!(stored.metadata_json, observation.metadata_json, "{name}");
    }
}

#[test]
fn artifact_refs_omit_artifacts_with_empty_url_and_path() {
    let outcomes = vec![outcome_with_refs(
        "task-a",
        vec![
            artifact_ref_artifact(
                "dir-empty",
                "sample-runtime-artifact-directory",
                Some(""),
                Some(""),
            ),
            artifact_ref_artifact("dir-none", "sample-runtime-agent-task-input", None, None),
            artifact_ref_artifact("patch", "patch", None, Some("/tmp/patch.diff")),
        ],
        Vec::new(),
    )];

    let refs = artifact_refs_for_outcomes(&outcomes);

    assert_eq!(refs.len(), 1, "artifacts lacking a usable uri are dropped");
    assert_eq!(refs[0].kind, "patch");
    assert_eq!(refs[0].uri, "/tmp/patch.diff");
}

#[test]
fn status_is_a_non_writing_durable_read() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let plan = test_plan();
        let aggregate = succeeded_aggregate(&plan);
        let expected =
            record_completed_run(&plan, &aggregate, Some("pure-status-read")).expect("recorded");
        store::fail_next_record_write_for_test();

        let observed = status("pure-status-read").expect("pure status read");

        assert_eq!(observed, expected);
        assert!(
            test_lifecycle_store().write_record(&observed).is_err(),
            "status must leave the injected write failure unconsumed"
        );
    });
}

#[test]
fn cancellation_wins_the_retry_pre_execution_failure_race() {
    with_isolated_home(|_| {
        let run_id = "cook-retry-cancellation-race";
        let plan = test_plan();
        submit_plan(&plan, Some(run_id)).expect("submit retry reservation");
        cancel_run(run_id, Some("operator cancellation")).expect("cancel retry");

        let failure = record_pre_execution_failure_in_store(
            &AgentTaskLifecycleStore::from_environment().expect("lifecycle store"),
            run_id,
            &plan,
            "local_retry_supervisor",
            &Error::internal_unexpected("supervisor exited before execution"),
        )
        .expect("terminal arbitration preserves cancellation");

        assert_eq!(failure.state(), RunExecutionState::Cancelled);
        assert!(failure.runner_phase().pre_execution_failure.is_none());
    });
}

#[test]
fn controller_failure_cannot_terminalize_a_successful_aggregate() {
    with_isolated_home(|_| {
        let run_id = "controller-failure-terminalization";
        let plan = test_plan();
        let lifecycle_store = test_lifecycle_store();
        submit_plan(&plan, Some(run_id)).expect("submit");
        record_cook_controller_failure_in_store(
            &lifecycle_store,
            run_id,
            &json!({ "code": "controller_failure", "message": "artifact mirror missing" }),
        )
        .expect("persist controller failure");
        let mut record = lifecycle_store.read_record(run_id).expect("read record");

        let terminal = record_aggregate_in_store(
            &lifecycle_store,
            &mut record,
            &plan,
            &succeeded_aggregate(&plan),
        )
        .expect("retain aggregate evidence");

        assert_eq!(terminal.state(), RunExecutionState::Failed);
        assert!(terminal.totals.is_some());
        assert_eq!(
            terminal.controller_failure().unwrap().diagnostic["code"],
            "controller_failure"
        );
    });
}

/// A workspace snapshot fence invalidation never replaces an outcome it did
/// not cause: a cancellation, an unrelated pre-execution failure, or a
/// same-class diagnostic that lacks pre-provider identity.
#[test]
fn snapshot_fence_transition_preserves_an_existing_terminal_outcome() {
    type Setup = fn(&AgentTaskLifecycleStore, &str, &AgentTaskPlan);
    let unrelated_failure: Setup = |store, run_id, plan| {
        let original =
            Error::validation_invalid_argument("workspace", "unrelated failure", None, None);
        record_pre_execution_failure_in_store(store, run_id, plan, "unrelated_phase", &original)
            .expect("record unrelated failure");
    };
    let cases: [(&str, Setup, RunExecutionState, Option<&str>); 3] = [
        (
            "snapshot-fence-cancelled",
            |_, run_id, _| {
                cancel_run(run_id, Some("operator cancellation")).expect("cancel");
            },
            RunExecutionState::Cancelled,
            None,
        ),
        (
            "snapshot-fence-unrelated-failure",
            unrelated_failure,
            RunExecutionState::Failed,
            Some("unrelated_phase"),
        ),
        (
            "snapshot-fence-same-class-provider-outcome",
            |store, run_id, plan| {
                let original = Error::validation_invalid_argument(
                    "workspace",
                    "unrelated failure",
                    None,
                    None,
                );
                record_pre_execution_failure_in_store(
                    store,
                    run_id,
                    plan,
                    "unrelated_phase",
                    &original,
                )
                .expect("record unrelated failure");
                let mut aggregate = store.read_aggregate(run_id).expect("aggregate");
                aggregate.outcomes[0]
                    .diagnostics
                    .push(crate::agent_task::AgentTaskDiagnostic {
                        class: "agent_task.workspace_snapshot_invalidated".to_string(),
                        message: "provider-side diagnostic must not authorize replacement"
                            .to_string(),
                        data: json!({ "pre_provider": false }),
                    });
                store
                    .write_aggregate(run_id, &aggregate)
                    .expect("persist aggregate");
            },
            RunExecutionState::Failed,
            Some("unrelated_phase"),
        ),
    ];
    with_isolated_home(|_| {
        let plan = test_plan();
        let store = AgentTaskLifecycleStore::from_environment().expect("store");
        let fence =
            Error::validation_invalid_argument("workspace", "snapshot invalidated", None, None)
                .with_retryable(true);
        for (run_id, setup, state, phase) in cases {
            submit_plan(&plan, Some(run_id)).expect("submit");
            setup(&store, run_id, &plan);

            let record = store
                .record_workspace_snapshot_fence_invalidation(run_id, &plan, &fence)
                .expect("preserve existing outcome");

            assert_eq!(record.state(), state, "{run_id}");
            assert_eq!(
                record.runner_phase().failure()["phase"].as_str(),
                phase,
                "{run_id}"
            );
        }
    });
}

#[test]
fn dead_retry_launcher_persists_terminal_failure_under_strict_config_locking() {
    with_isolated_home(|_| {
        with_strict_config_lock(|| {
            let run_id = "cook-dead-retry-launcher-strict-attempt-2";
            let plan = test_plan();
            submit_plan(&plan, Some(run_id)).expect("persist retry reservation");

            let store = AgentTaskLifecycleStore::from_environment().expect("lifecycle store");
            let failed = record_pre_execution_failure_in_store(
                &store,
                run_id,
                &plan,
                "local_retry_supervisor",
                &Error::internal_unexpected(
                    "local Cook retry launcher exited before provider execution",
                )
                .with_retryable(true),
            )
            .expect("strict lock must not re-enter during terminal persistence");

            assert_eq!(failed.state(), RunExecutionState::Failed);
            assert_eq!(failed.runner_phase().failure()["retryable"], true);
            assert_eq!(
                store.read_aggregate(run_id).expect("aggregate").status(),
                RunExecutionState::Failed
            );
            assert!(matches!(
                store
                    .read_record(run_id)
                    .expect("durable record")
                    .terminal_evidence()
                    .artifact_projection,
                Some(ArtifactProjection::Complete)
            ));
        })
    });
}

#[test]
fn post_provider_transport_failure_preserves_the_succeeded_candidate() {
    with_isolated_home(|_| {
        // Reproduces #9377: a Cook attempt completes its provider execution on Lab
        // (accepted handoff, recorded runner job, succeeded candidate), then a
        // detached post-provider handoff cannot resolve the controller-only runner
        // ("runner is not connected to a daemon"). The transport error must NOT be
        // recorded as a pre-execution failure — doing so would overwrite the
        // succeeded candidate with a Failed, zero-artifact,
        // provider_executions_consumed:0 terminal record and strand the work.
        let lifecycle_store = test_lifecycle_store();
        let run_id = "cook-9377-post-provider-transport";
        let plan = test_plan();

        // Provider dispatched + succeeded on the runner: accepted handoff with a
        // recorded runner job and a succeeded aggregate.
        record_detached_lab_run_in_store(
            &lifecycle_store,
            DetachedLabRunRecord {
                run_id,
                runner_id: "homeboy-lab",
                runner_job_id: "job-9377",
                remote_workspace: "/runner/workspace/wp-build",
                remote_command: &["agent-task".to_string(), "run-plan".to_string()],
            },
        )
        .expect("accepted runner handoff");
        record_completed_run(&plan, &succeeded_aggregate(&plan), Some(run_id))
            .expect("succeeded candidate");

        let before = reconcile_status_in_store(
            &lifecycle_store,
            run_id,
            AgentTaskStatusOptions::default(),
            false,
        )
        .expect("candidate record")
        .record;
        assert_eq!(before.state(), RunExecutionState::Succeeded);
        assert!(before.has_recorded_provider_progress());

        // The exact failure from the field: post-provider detached handoff
        // re-resolves the controller-only runner and fails.
        let transport_error = Error::validation_invalid_argument(
            "runner",
            "runner is not connected to a daemon; run `homeboy runner connect <runner-id>` first",
            Some("homeboy-lab".to_string()),
            None,
        );
        let preserved = record_pre_execution_failure_in_store(
            &lifecycle_store,
            run_id,
            &plan,
            "detached_lab_handoff_preacceptance",
            &transport_error,
        )
        .expect("transport failure recorded without terminalizing the candidate");

        // Candidate preserved: state stays Succeeded, never regressed to Failed,
        // and the pre-execution failure shape (zero-artifact, consumed:0) is NOT
        // stamped over it.
        assert_eq!(preserved.state(), RunExecutionState::Succeeded);
        assert!(preserved.runner_phase().pre_execution_failure.is_none());
        let marker = preserved
            .runner_phase()
            .transport_follow_up_failure
            .as_ref()
            .unwrap();
        assert_eq!(marker["reason"], "post_provider_transport_failure");
        assert_eq!(marker["phase"], "detached_lab_handoff_preacceptance");
        assert_eq!(marker["candidate_preserved"], true);
        assert_eq!(marker["retryable"], true);
        assert!(preserved.candidate_acceptance().candidate_preserved);

        // The durable record on disk agrees — recovery can adopt this candidate
        // without rerunning the provider.
        let reloaded = reconcile_status_in_store(
            &lifecycle_store,
            run_id,
            AgentTaskStatusOptions::default(),
            false,
        )
        .expect("reloaded candidate")
        .record;
        assert_eq!(reloaded.state(), RunExecutionState::Succeeded);
        assert_eq!(
            reloaded
                .runner_phase()
                .transport_follow_up_failure
                .as_ref()
                .unwrap()["reason"],
            "post_provider_transport_failure"
        );
    });
}

#[test]
fn accepted_runner_cancel_only_settles_proven_ledger_absence() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "accepted-runner-ledger-absence";
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    record_lab_offload_planned_in_store(
        &lifecycle_store,
        LabOffloadProxyPlan {
            run_id,
            runner_id: "homeboy-lab",
            remote_workspace: "runner/workspace/homeboy",
            remote_command: &command,
            durable_plan: None,
        },
    )
    .unwrap();
    record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: "missing-job",
            remote_workspace: "runner/workspace/homeboy",
            remote_command: &command,
        },
    )
    .unwrap();
    let mut other_scope = Error::validation_invalid_argument("job_id", "other scope", None, None);
    other_scope.details["runner_job_ownership"] = json!("owned_by_other_scope");
    for error in [
        Error::internal_unexpected("transport failed"),
        Error::validation_invalid_argument("job_id", "job not found", None, None),
        other_scope,
    ] {
        let expected = error.code;
        let _hook = super::cancellation::test_cancel_hook::install(Box::new(move |_, _, _| {
            Err(error.clone())
        }));
        let failure = cancel_exact_run_in_store(&lifecycle_store, run_id, None, None)
            .expect_err("accepted handoff must propagate unproven absence");
        assert_eq!(failure.code, expected);
        assert!(!lifecycle_store
            .read_record(run_id)
            .unwrap()
            .state()
            .is_terminal());
    }
    let _hook = super::cancellation::test_cancel_hook::install(Box::new(move |_, _, _| {
        let mut error = Error::validation_invalid_argument("job_id", "job not found", None, None);
        error.details["runner_job_absence"] = json!("ledger_absent");
        Err(error)
    }));
    let cancelled = cancel_exact_run_in_store(&lifecycle_store, run_id, None, None)
        .expect("proven absence settles locally");
    assert_eq!(cancelled.state(), RunExecutionState::Cancelled);
    assert_eq!(
        cancelled.cancellation().unwrap().live.as_ref().unwrap()["runner_job_absence"],
        "ledger_absent"
    );
}

#[test]
fn accepted_runner_cancel_stays_nonterminal_until_runner_confirms_cancellation() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "accepted-runner-cancel-confirmation";
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    record_lab_offload_planned_in_store(
        &lifecycle_store,
        LabOffloadProxyPlan {
            run_id,
            runner_id: "homeboy-lab",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
            durable_plan: None,
        },
    )
    .expect("runner proxy");
    let runner_jobs = JobStore::default();
    let accepted_job = runner_jobs
        .submit_runner_api_request(replay_request(run_id, &command))
        .expect("accepted runner job");
    record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: &accepted_job.id.to_string(),
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        },
    )
    .expect("bind accepted runner owner");

    let pending_job = {
        let mut job = accepted_job.clone();
        job.status = homeboy_core::api_jobs::JobStatus::Running;
        job
    };
    let cancellation_store = runner_jobs.clone();
    let job_id = accepted_job.id;
    let mut first = true;
    let _cancel = super::cancellation::test_cancel_hook::install(Box::new(
        move |runner_id, runner_job_id, durable_run_id| {
            assert_eq!(runner_id, "homeboy-lab");
            assert_eq!(runner_job_id, job_id.to_string());
            assert_eq!(durable_run_id, run_id);
            if std::mem::take(&mut first) {
                Ok((pending_job.clone(), Vec::new()))
            } else {
                Ok((
                    cancellation_store
                        .cancel(job_id, "runner confirms cancellation")
                        .expect("cancel runner job"),
                    Vec::new(),
                ))
            }
        },
    ));

    let pending = cancel_exact_run_in_store(
        &lifecycle_store,
        run_id,
        Some("operator cancellation"),
        None,
    )
    .expect("asynchronous runner cancellation request");
    assert_eq!(pending.state(), RunExecutionState::Running);
    assert!(pending.cancellation().unwrap().runner_pending.is_some());
    assert_eq!(
        pending
            .cancellation()
            .unwrap()
            .runner_pending
            .as_ref()
            .unwrap()
            .recovery_action,
        format!("homeboy runner job cancel homeboy-lab {job_id}")
    );
    assert!(logs_in_store(&lifecycle_store, run_id)
        .expect("pending event stream")
        .events
        .iter()
        .all(|event| event.kind != "run.cancelled"));

    let cancelled = cancel_exact_run_in_store(
        &lifecycle_store,
        run_id,
        Some("operator cancellation"),
        None,
    )
    .expect("retry until runner confirms cancellation");
    assert_eq!(cancelled.state(), RunExecutionState::Cancelled);
    assert!(cancelled
        .cancellation()
        .and_then(|c| c.runner_pending.as_ref())
        .is_none());
    assert_eq!(
        runner_jobs.get(job_id).unwrap().status,
        homeboy_core::api_jobs::JobStatus::Cancelled
    );
    assert!(logs_in_store(&lifecycle_store, run_id)
        .expect("terminal event stream")
        .events
        .iter()
        .any(|event| event.kind == "run.cancelled"));
}

/// A runner that settles on its own while cancellation is in flight
/// wins on every entry point. Its terminal result is the run outcome, the
/// cancellation request is kept beside it as evidence, and nobody errors.
#[test]
fn cancellation_imports_a_result_the_runner_settles_mid_cancel_on_every_entry_point() {
    type Entry = fn(&AgentTaskLifecycleStore, &str) -> Result<AgentTaskRunRecord>;
    let entries: [(&str, Entry, Option<Value>); 3] = [
        (
            "cancel",
            |store, run_id| cancel_run_in_store(store, run_id, Some("operator cancellation")),
            None,
        ),
        (
            "cancel --exact",
            |store, run_id| {
                cancel_exact_run_in_store(store, run_id, Some("operator cancellation"), None)
            },
            None,
        ),
        (
            "reconcile",
            |store, run_id| {
                cancel_exact_run_in_store(
                    store,
                    run_id,
                    Some("operator cancellation"),
                    Some(json!({ "actor": "reconciler", "cause": "stale_run" })),
                )
            },
            Some(json!({ "actor": "reconciler", "cause": "stale_run" })),
        ),
    ];
    for (entry, cancel, expected_provenance) in entries {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
        let run_id = "runner-settles-mid-cancel";
        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        record_lab_offload_planned_in_store(
            &lifecycle_store,
            LabOffloadProxyPlan {
                run_id,
                runner_id: "homeboy-lab",
                remote_workspace: "/runner/workspace/homeboy",
                remote_command: &command,
                durable_plan: None,
            },
        )
        .expect("runner proxy");
        let runner_jobs = JobStore::default();
        let accepted_job = runner_jobs
            .submit_runner_api_request(replay_request(run_id, &command))
            .expect("accepted runner job");
        record_detached_lab_run_in_store(
            &lifecycle_store,
            DetachedLabRunRecord {
                run_id,
                runner_id: "homeboy-lab",
                runner_job_id: &accepted_job.id.to_string(),
                remote_workspace: "/runner/workspace/homeboy",
                remote_command: &command,
            },
        )
        .expect("bind accepted runner owner");

        let settling_store = AgentTaskLifecycleStore::new(context.path_roots());
        let job_id = accepted_job.id;
        let _cancel = super::cancellation::test_cancel_hook::install(Box::new(move |_, _, _| {
            // The runner publishes its own terminal result while the
            // cancellation request is in flight.
            settling_store
                .mutate_record(run_id, |record| {
                    set_run_state(record, RunExecutionState::Succeeded);
                    true
                })
                .expect("runner settles the run");
            Ok((
                runner_jobs
                    .cancel(job_id, "cancel arrives after the result")
                    .expect("cancel runner job"),
                Vec::new(),
            ))
        }));

        let record = cancel(&lifecycle_store, run_id)
            .unwrap_or_else(|error| panic!("{entry}: settled run must not error: {error:?}"));
        assert_eq!(record.state(), RunExecutionState::Succeeded, "{entry}");
        let stored = lifecycle_store.read_record(run_id).expect("stored record");
        assert_eq!(stored.state(), RunExecutionState::Succeeded, "{entry}");
        let request = stored.cancellation().unwrap().request.as_ref().unwrap();
        assert_eq!(request.reason, "operator cancellation", "{entry}");
        assert_eq!(request.provenance, expected_provenance, "{entry}");
        assert!(
            stored
                .cancellation()
                .and_then(|c| c.provenance.as_ref())
                .is_none(),
            "{entry}"
        );
        assert!(
            logs_in_store(&lifecycle_store, run_id)
                .expect("event stream")
                .events
                .iter()
                .all(|event| event.kind != "run.cancelled"),
            "{entry}"
        );
    }
}

/// #20771: a succeeded runner result whose stdout yields no aggregate keeps
/// its full result (no compaction) and records why projection failed.
#[test]
fn foreground_succeeded_result_without_aggregate_is_retained_with_projection_reason() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "foreground-unprojected-result";
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
        },
    )
    .expect("running proxy");

    // A run-plan envelope cut short, as redaction once left it.
    let stdout = format!(
        "{{\"success\":true,\"data\":{{\"schema\":\"homeboy/agent-task-aggregate/v1\",\"transcript\":\"{}=[REDACTED]",
        "x".repeat(4096)
    );
    let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
    snapshot.events[0].kind = JobEventKind::Result;
    snapshot.events[0].data = Some(json!({ "exit_code": 0, "stdout": stdout, "stderr": "" }));

    assert!(
        project_terminal_runner_result_in_store(&lifecycle_store, run_id, &snapshot)
            .expect("foreground result projects")
    );
    let record = lifecycle_store.read_record(run_id).expect("record");
    assert_eq!(record.state(), RunExecutionState::Succeeded);
    assert_eq!(
        json!(record.controller_record().result_projection),
        json!({ "reason": "stdout_not_json", "stdout_bytes": stdout.len() })
    );
    let terminal = record.runner_job_terminal().expect("runner job terminal");
    assert!(terminal.has_uncompacted_result());
    assert_eq!(
        terminal.result.as_ref().unwrap().data.as_ref().unwrap()["stdout"],
        stdout
    );
}

/// Drives the shared work-job supervisor through a terminal continuation that
/// is polled `POLLS` times in each state before the durable record moves on.
struct PolledContinuation {
    polls: std::sync::atomic::AtomicUsize,
}

const POLLS: usize = 4;

impl crate::agent_task_service::WorkJobHandler for PolledContinuation {
    fn work_type(&self) -> &'static str {
        "test_polled_continuation"
    }
    fn version(&self) -> u32 {
        1
    }
    fn public_request(&self, request: &Value) -> Result<Value> {
        Ok(request.clone())
    }
    fn public_progress(&self, progress: &Value) -> Result<Value> {
        Ok(progress.clone())
    }
    fn public_result(&self, result: &Value) -> Result<Value> {
        Ok(result.clone())
    }
    fn validate_secret_references(&self, _: &Value) -> Result<()> {
        Ok(())
    }
    fn prepare(&self, request: Value) -> Result<Value> {
        Ok(request)
    }
    fn initial_progress(&self, _: &Value) -> Result<Value> {
        Ok(json!({"phase": "terminal_continuation"}))
    }
    fn terminal_result(&self, _: &Value) -> Result<Option<Value>> {
        Ok(None)
    }
    fn cancelled(&self, checkpoint: Value) -> Result<Value> {
        Ok(checkpoint)
    }
    fn cancel(&self, _: &Value) -> Result<()> {
        Ok(())
    }
    fn advance(
        &self,
        checkpoint: Value,
        _: crate::agent_task_service::WorkJobInvocation,
    ) -> Result<crate::agent_task_service::WorkJobStep> {
        use crate::agent_task_service::{
            terminal_cook_supervision_step, terminal_cook_worker_progress, CookRecipeStore,
            WorkJobStep,
        };
        let poll = self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let recipes = CookRecipeStore::from_current_data_root()?;
        let lifecycle = recipes.lifecycle_store();
        let stage = match poll / POLLS {
            // A live worker, observed a second later on each poll.
            0 => {
                let live = cook_live_phase_at(
                    &lifecycle.read_record("polled")?,
                    chrono::Utc::now() + chrono::Duration::seconds(poll as i64),
                )
                .expect("claimed continuation is live");
                return Ok(WorkJobStep::Continue {
                    progress: terminal_cook_worker_progress(
                        self.initial_progress(&checkpoint)?,
                        &live,
                    ),
                    checkpoint,
                    wait: std::time::Duration::ZERO,
                });
            }
            1 => None,
            2 => Some(CookContinuationStage::Pending {
                next_attempt_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                diagnostic: None,
            }),
            _ => Some(CookContinuationStage::Completed),
        };
        if let Some(stage) = stage.filter(|_| poll % POLLS == 0) {
            lifecycle.rewrite_record_for_test("polled", |record| {
                let mut continuation = record.cook_continuation().cloned().unwrap();
                continuation.work.as_mut().unwrap().stage = stage;
                record.set_cook_continuation_for_test(Some(continuation));
            })?;
        }
        Ok(
            match terminal_cook_supervision_step(&recipes, "polled-cook", "polled")?
                .expect("continuation is held, backing off or settled")
            {
                WorkJobStep::Continue { progress, .. } => WorkJobStep::Continue {
                    checkpoint,
                    progress,
                    wait: std::time::Duration::ZERO,
                },
                done => done,
            },
        )
    }
}

/// #21074: a quiet continuation is polled without saving an event, and each
/// change of what it waits on is still saved.
#[test]
fn polled_continuation_saves_progress_only_when_it_changes() {
    use crate::agent_task_service::{
        register_work_job_handler, work_job_submission, WorkJobDriver,
    };
    use homeboy_core::daemon::controller_job_driver::ControllerJobDriver;

    with_isolated_home(|_| {
        let lifecycle = test_lifecycle_store();
        lifecycle
            .submit_plan_with_runtime_admission(&test_plan(), "polled", |_| Ok(json!({})))
            .unwrap();
        lifecycle
            .rewrite_record_for_test("polled", |record| {
                record.set_cook_continuation_for_test(Some(
                    CookContinuation::claimed_by_this_process_for_test("polled-cook"),
                ));
            })
            .unwrap();
        let handler = Arc::new(PolledContinuation {
            polls: Default::default(),
        });
        register_work_job_handler(handler.clone()).unwrap();
        let request = work_job_submission(handler.as_ref(), "polled".into(), json!({})).unwrap()
            ["request"]
            .clone();
        let harness = homeboy_core::test_support::ControllerJobHarness::new(
            Arc::new(WorkJobDriver),
            request.clone(),
        )
        .unwrap();
        WorkJobDriver
            .execute(WorkJobDriver.prepare(request).unwrap(), harness.handle())
            .unwrap();

        assert_eq!(
            handler.polls.load(std::sync::atomic::Ordering::SeqCst),
            3 * POLLS + 1
        );
        let saved: Vec<_> = harness
            .events()
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == JobEventKind::Progress)
            .map(|event| {
                let data = event.data.unwrap();
                (
                    data["live_phase"]["phase"].clone(),
                    data["waiting_for"].clone(),
                )
            })
            .collect();
        assert_eq!(
            saved,
            [
                (Value::Null, Value::Null),
                (json!("continuing"), Value::Null),
                (Value::Null, json!("cook_driver_or_claim")),
                (Value::Null, json!("retry_backoff")),
            ]
        );
    });
}
