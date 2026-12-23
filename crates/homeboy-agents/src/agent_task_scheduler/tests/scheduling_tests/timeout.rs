//! Scheduler dispatch, concurrency, retry, dependency-binding, matrix, and
//! cancellation behavior.

use homeboy_core::git::run_git_trimmed;

use super::shared::*;
use homeboy_lifecycle_contract::RunExecutionState;

mod timeout_tests {
    use super::super::concurrency::concurrency_tests::init_git_workspace;
    use super::*;

    struct ReturnedTimeoutOnceExecutor {
        calls: Arc<AtomicUsize>,
        running: Arc<AtomicUsize>,
        max_running: Arc<AtomicUsize>,
    }

    impl AgentTaskExecutorAdapter for ReturnedTimeoutOnceExecutor {
        fn execute(
            &self,
            request: AgentTaskRequest,
            _context: AgentTaskExecutionContext,
        ) -> AgentTaskOutcome {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_running.fetch_max(running, Ordering::SeqCst);
            self.running.fetch_sub(1, Ordering::SeqCst);
            let mut result = outcome(
                request.task_id,
                if call == 0 {
                    AgentTaskOutcomeStatus::Timeout
                } else {
                    AgentTaskOutcomeStatus::Succeeded
                },
            );
            if call == 0 {
                result.failure_classification = Some(AgentTaskFailureClassification::Timeout);
            }
            result
        }
    }

    struct ReturnedTimeoutExecutor;

    impl AgentTaskExecutorAdapter for ReturnedTimeoutExecutor {
        fn execute(
            &self,
            request: AgentTaskRequest,
            _context: AgentTaskExecutionContext,
        ) -> AgentTaskOutcome {
            let mut result = outcome(request.task_id, AgentTaskOutcomeStatus::Timeout);
            result.failure_classification = Some(AgentTaskFailureClassification::Timeout);
            result
        }
    }

    #[test]
    fn retries_a_returned_provider_timeout_with_declared_budget() {
        let calls = Arc::new(AtomicUsize::new(0));
        let max_running = Arc::new(AtomicUsize::new(0));
        let scheduler = AgentTaskScheduler::new(Arc::new(ReturnedTimeoutOnceExecutor {
            calls: Arc::clone(&calls),
            running: Arc::new(AtomicUsize::new(0)),
            max_running: Arc::clone(&max_running),
        }));
        let mut plan = plan_with_tasks(1);
        plan.options.retry.max_attempts = 2;
        plan.options.execution_budget = AgentTaskExecutionBudget::new(2, 1, 0);
        plan.options.retry.retryable_failure_classifications =
            vec![AgentTaskFailureClassification::Timeout];

        let aggregate = scheduler.run(plan);

        assert_eq!(
            aggregate.status(),
            RunExecutionState::Succeeded,
            "{aggregate:#?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(max_running.load(Ordering::SeqCst), 1);
        assert!(aggregate.events.iter().any(|event| {
            event.task_id == "task-1"
                && event.state == ControlPlaneState::Queued
                && event.attempt == 2
        }));
        let retry = aggregate.outcomes[0]
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.class == "agent_task.retry_attempt")
            .expect("timeout retry evidence");
        assert_eq!(retry.data["status"], "timeout");
    }

    #[test]
    fn persistent_timeout_stops_after_declared_same_provider_budget() {
        let scheduler = AgentTaskScheduler::new(Arc::new(ReturnedTimeoutExecutor));
        let mut plan = plan_with_tasks(1);
        plan.options.retry.max_attempts = 3;
        plan.options.execution_budget = AgentTaskExecutionBudget::new(3, 1, 0);
        plan.options.retry.retryable_failure_classifications =
            vec![AgentTaskFailureClassification::Timeout];

        let aggregate = scheduler.run(plan);

        assert_eq!(aggregate.status(), RunExecutionState::Failed);
        assert_eq!(
            aggregate.outcomes[0].status,
            AgentTaskOutcomeStatus::Timeout
        );
        assert_eq!(
            aggregate
                .events
                .iter()
                .filter(|event| event.state == ControlPlaneState::Running)
                .map(|event| event.attempt)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            2
        );
        assert_eq!(
            aggregate.outcomes[0]
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.class == "agent_task.retry_attempt")
                .count(),
            1
        );
    }

    #[test]
    fn normalizes_slow_task_to_timeout() {
        let scheduler = AgentTaskScheduler::new(Arc::new(RecordingExecutor::new(
            HashMap::new(),
            Duration::from_millis(25),
        )));
        let mut plan = plan_with_tasks(1);
        plan.tasks[0].limits.timeout_ms = Some(1);

        let aggregate = scheduler.run(plan);

        assert_eq!(
            aggregate.status(),
            homeboy_lifecycle_contract::RunExecutionState::Failed
        );
        assert_eq!(aggregate.totals.timed_out, 1);
        assert_eq!(
            aggregate.outcomes[0].status,
            AgentTaskOutcomeStatus::Timeout
        );
        assert_eq!(
            aggregate.outcomes[0].failure_classification,
            Some(AgentTaskFailureClassification::ProviderTimeoutNoProgress)
        );
        assert!(aggregate.outcomes[0].artifacts.is_empty());
        assert_eq!(aggregate.totals.candidate_recoverable, 0);
    }

    /// A provider that edits its workspace and then times out leaves an
    /// incomplete recoverable candidate, pinned at the producing run's ref,
    /// rather than discarding a non-empty attempt diff.
    #[test]
    fn timeout_after_workspace_edits_preserves_a_recoverable_candidate_pinned_to_its_run() {
        struct EditThenTimeout;

        impl AgentTaskExecutorAdapter for EditThenTimeout {
            fn execute(
                &self,
                request: AgentTaskRequest,
                _context: AgentTaskExecutionContext,
            ) -> AgentTaskOutcome {
                let workspace = request.workspace.root.expect("attempt workspace");
                fs::write(
                    std::path::Path::new(&workspace).join("provider-change.txt"),
                    "partial work survives timeout\n",
                )
                .expect("write attempt workspace change");
                thread::sleep(Duration::from_millis(25));
                outcome(request.task_id, AgentTaskOutcomeStatus::Succeeded)
            }
        }

        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().expect("tempdir");
            let source = temp.path().join("source");
            init_git_workspace(&source);
            let mut plan = plan_with_tasks(1);
            plan.tasks[0].workspace.root = Some(source.display().to_string());
            plan.tasks[0].executor.config = json!({
                "workspace": { "root": source.display().to_string() },
                "workspace_root": source.display().to_string(),
            });
            plan.tasks[0].limits.timeout_ms = Some(1);
            crate::agent_task_lifecycle::submit_plan(&plan, Some("timeout-dirty-fingerprint"))
                .expect("submit run");
            crate::agent_task_service::run_submitted(
                "timeout-dirty-fingerprint".to_string(),
                Arc::new(EditThenTimeout),
            )
            .expect("run timed-out provider");
            let aggregate =
                crate::agent_task_lifecycle::read_aggregate("timeout-dirty-fingerprint")
                    .expect("persisted aggregate");
            assert_eq!(aggregate.status(), RunExecutionState::CandidateRecoverable);
            let outcome = &aggregate.outcomes[0];
            assert_eq!(outcome.status, AgentTaskOutcomeStatus::CandidateRecoverable);
            assert_eq!(
                outcome.metadata["timeout_recovery"]["incomplete"],
                Value::Bool(true)
            );
            let candidate = outcome.candidate.as_ref().expect("immutable candidate");
            assert_retained_candidate_patch(outcome, candidate);
            assert!(run_git_trimmed(
                &source,
                &[
                    "show",
                    &format!("{}:provider-change.txt", candidate.candidate_sha)
                ]
            )
            .unwrap()
            .contains("partial work"));
            assert_eq!(
                run_git_trimmed(
                    &source,
                    &[
                        "rev-parse",
                        "refs/homeboy/candidates/timeout-dirty-fingerprint"
                    ]
                )
                .unwrap(),
                candidate.candidate_sha
            );
        });
    }

    /// Task 2's whole execution budget, so it must outlast scheduling delays on
    /// a busy host.
    const QUEUED_TASK_BUDGET_MS: u64 = 1_000;

    struct SlowFirstTaskExecutor;

    impl AgentTaskExecutorAdapter for SlowFirstTaskExecutor {
        fn execute(
            &self,
            request: AgentTaskRequest,
            _context: AgentTaskExecutionContext,
        ) -> AgentTaskOutcome {
            if request.task_id == "task-1" {
                std::thread::sleep(Duration::from_millis(QUEUED_TASK_BUDGET_MS + 100));
            }
            outcome(request.task_id, AgentTaskOutcomeStatus::Succeeded)
        }
    }

    /// #19213: a task held in the scheduler queue for capacity past its
    /// execution deadline has not executed, so it has not timed out. Its
    /// deadline starts at spawn, not at enqueue.
    #[test]
    fn task_queued_for_capacity_past_its_deadline_has_not_timed_out() {
        let scheduler = AgentTaskScheduler::new(Arc::new(SlowFirstTaskExecutor));
        let mut plan = plan_with_tasks(2);
        plan.options.max_concurrency = 1;
        plan.tasks[1].limits.execution_deadline_unix_ms =
            Some(crate::agent_task_timeout::now_unix_ms() + QUEUED_TASK_BUDGET_MS);

        let aggregate = scheduler.run(plan);

        let task_2 = aggregate
            .outcomes
            .iter()
            .find(|outcome| outcome.task_id == "task-2")
            .expect("task-2 outcome");
        assert_eq!(task_2.status, AgentTaskOutcomeStatus::Succeeded);
        assert_eq!(aggregate.status(), RunExecutionState::Succeeded);
    }

    #[test]
    fn expired_execution_deadline_skips_materialization_and_provider_dispatch() {
        let executor = RecordingExecutor::new(HashMap::new(), Duration::ZERO);
        let started = Arc::clone(&executor.max_seen);
        let scheduler = AgentTaskScheduler::new(Arc::new(executor));
        let mut plan = plan_with_tasks(1);
        plan.options.execution_budget.deadline_unix_ms =
            Some(crate::agent_task_timeout::now_unix_ms().saturating_sub(1));

        let aggregate = scheduler.run(plan);

        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert_eq!(
            aggregate.outcomes[0].status,
            AgentTaskOutcomeStatus::Timeout
        );
        let diagnostic = aggregate.outcomes[0]
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.class == "agent_task.execution_deadline_exceeded")
            .expect("deadline diagnostic");
        assert_eq!(diagnostic.data["completed_phase"], "provider_readiness");
        assert_eq!(diagnostic.data["remaining_budget_ms"], 0);
    }

    #[test]
    fn earliest_execution_deadline_is_propagated_to_the_executor_request() {
        for (task_budget, expected_budget) in [(None, 60_000u64), (Some(30_000), 30_000)] {
            let observed = Arc::new(Mutex::new(Vec::new()));
            let scheduler = AgentTaskScheduler::new(Arc::new(ConceptPacketExecutor {
                observed: Arc::clone(&observed),
                emit_concept_packet: false,
            }));
            let mut plan = plan_with_tasks(1);
            let now = crate::agent_task_timeout::now_unix_ms();
            plan.options.execution_budget.deadline_unix_ms = Some(now.saturating_add(60_000));
            plan.tasks[0].limits.execution_deadline_unix_ms =
                task_budget.map(|budget| now.saturating_add(budget));

            let aggregate = scheduler.run(plan);

            assert_eq!(
                aggregate.outcomes[0].status,
                AgentTaskOutcomeStatus::Succeeded
            );
            let observed = observed.lock().expect("observed request");
            let limits = &observed[0].limits;
            // The deadline starts at spawn: it carries the budget forward by
            // the (here negligible) time the task spent queued.
            let deadline = limits.execution_deadline_unix_ms.expect("deadline");
            assert!(
                (now.saturating_add(expected_budget)..now.saturating_add(expected_budget + 1_000))
                    .contains(&deadline),
                "task budget {task_budget:?}: deadline {deadline}"
            );
            let timeout_ms = limits.timeout_ms.expect("resolved timeout");
            assert!(
                (expected_budget - 1_000..=expected_budget).contains(&timeout_ms),
                "task budget {task_budget:?}: expected deadline-bounded timeout, got {timeout_ms}"
            );
        }
    }

    #[test]
    fn timeout_runtime_artifacts_are_evidence_not_a_candidate() {
        let temp = tempfile::tempdir().expect("tempdir");
        let artifact_root = temp.path().join("task-1-artifacts");
        fs::create_dir_all(&artifact_root).expect("artifact root");
        let patch_path = artifact_root.join("fix.patch");
        fs::write(&patch_path, "diff --git a/a.txt b/a.txt\n").expect("patch");
        fs::write(artifact_root.join("transcript.log"), "runtime completed").expect("log");
        let agent_result_path = artifact_root.join("agent-result.json");
        fs::write(
            &agent_result_path,
            serde_json::to_string(&AgentTaskOutcome {
                task_id: "task-1".to_string(),
                status: AgentTaskOutcomeStatus::Succeeded,
                summary: Some("patch ready".to_string()),
                artifacts: vec![AgentTaskArtifact {
                    schema: AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
                    id: "fix".to_string(),
                    kind: "patch".to_string(),
                    name: Some("fix.patch".to_string()),
                    label: None,
                    role: None,
                    semantic_key: None,
                    path: Some(patch_path.display().to_string()),
                    url: None,
                    mime: Some("text/x-patch".to_string()),
                    size_bytes: None,
                    sha256: None,
                    metadata: json!({ "role": "patch" }),
                }],
                evidence_refs: vec![AgentTaskEvidenceRef {
                    kind: "runtime_bundle".to_string(),
                    uri: artifact_root.display().to_string(),
                    label: Some("runtime bundle".to_string()),
                }],
                metadata: json!({}),
                ..Default::default()
            })
            .expect("agent result json"),
        )
        .expect("agent result");

        let scheduler = AgentTaskScheduler::new(Arc::new(RecordingExecutor::new(
            HashMap::new(),
            Duration::from_millis(25),
        )));
        let mut plan = plan_with_tasks(1);
        plan.tasks[0].limits.timeout_ms = Some(1);
        plan.tasks[0].metadata = json!({ "artifact_root": artifact_root });

        let aggregate = scheduler.run(plan);

        let outcome = &aggregate.outcomes[0];
        assert!(outcome.outcome_candidate().is_none());
        assert_ne!(outcome.status, AgentTaskOutcomeStatus::CandidateRecoverable);
        assert!(outcome.artifacts.iter().any(|artifact| {
            artifact.kind == "patch"
                && artifact.path.as_deref() == Some(&patch_path.to_string_lossy())
        }));
        assert!(outcome
            .artifacts
            .iter()
            .any(|artifact| artifact.kind == "transcript"));
        assert!(outcome
            .evidence_refs
            .iter()
            .any(|evidence| evidence.kind == "agent_result"
                && evidence.uri == agent_result_path.display().to_string()));
        assert!(!outcome.diagnostics.iter().any(|diagnostic| {
            diagnostic
                .data
                .get("candidate_recoverable")
                .and_then(Value::as_bool)
                == Some(true)
        }));
    }

    /// A provider that edits its attempt workspace and then outlives its
    /// timeout leaves one immutable candidate commit, not a patch artifact:
    /// the required runtime artifacts are reconciled and the harvested
    /// candidate is bound to the task base.
    #[test]
    fn timeout_after_editing_workspace_reconciles_required_artifacts_and_records_candidate_commit()
    {
        #[derive(Default)]
        struct EditThenTimeout;

        impl AgentTaskExecutorAdapter for EditThenTimeout {
            fn execute(
                &self,
                request: AgentTaskRequest,
                context: AgentTaskExecutionContext,
            ) -> AgentTaskOutcome {
                let root = request
                    .workspace
                    .root
                    .as_deref()
                    .expect("attempt workspace");
                fs::write(std::path::Path::new(root).join("base.txt"), "new\n")
                    .expect("edit workspace before timeout");
                let artifact_root = request.metadata["artifact_root"]
                    .as_str()
                    .expect("artifact root");
                fs::write(
                    std::path::Path::new(artifact_root).join("transcript.log"),
                    "workspace edited before provider timeout",
                )
                .expect("write transcript before timeout");
                // Outlive the deadline, but return once cancellation is
                // requested so the scheduler harvests the workspace.
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                while !context.cancellation.is_cancelled() && std::time::Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
                AgentTaskOutcome {
                    task_id: request.task_id,
                    status: AgentTaskOutcomeStatus::Succeeded,
                    summary: Some("provider completed late".to_string()),
                    ..Default::default()
                }
            }
        }

        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().expect("tempdir");
            let workspace = temp.path().join("workspace");
            init_git_workspace(&workspace);
            let base_sha = homeboy_test_support::git::output(&workspace, &["rev-parse", "HEAD"]);
            let artifact_root = temp.path().join("task-1-artifacts");
            fs::create_dir_all(&artifact_root).expect("artifact root");
            let mut plan = plan_with_required_artifacts(&["agent_result", "transcript"]);
            plan.tasks[0].workspace.root = Some(workspace.display().to_string());
            plan.tasks[0].limits.timeout_ms = Some(1);
            plan.tasks[0].metadata = json!({ "artifact_root": artifact_root });
            crate::agent_task_lifecycle::submit_plan(&plan, Some("timeout-candidate-run"))
                .expect("submit run");
            crate::agent_task_service::run_submitted(
                "timeout-candidate-run".to_string(),
                Arc::new(EditThenTimeout::default()),
            )
            .expect("run timed-out provider");
            let aggregate = crate::agent_task_lifecycle::read_aggregate("timeout-candidate-run")
                .expect("persisted aggregate");

            assert_eq!(
                aggregate.status(),
                homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
                "{aggregate:#?}"
            );
            let outcome = &aggregate.outcomes[0];
            assert_eq!(outcome.status, AgentTaskOutcomeStatus::CandidateRecoverable);
            let mut typed = outcome
                .typed_artifacts
                .iter()
                .map(|artifact| artifact.name.as_str())
                .collect::<Vec<_>>();
            typed.sort_unstable();
            assert_eq!(typed, vec!["agent_result", "transcript"]);
            let candidate = outcome.candidate.as_ref().expect("candidate commit");
            assert_eq!(candidate.base_sha, base_sha);
            assert_ne!(candidate.candidate_sha, base_sha);
            assert_eq!(
                homeboy_test_support::git::output(
                    &workspace,
                    &["show", &format!("{}:base.txt", candidate.candidate_sha)]
                ),
                "new"
            );
            assert_eq!(
                homeboy_test_support::git::output(
                    &workspace,
                    &[
                        "rev-parse",
                        &format!("{}^{{tree}}", candidate.candidate_sha)
                    ]
                ),
                candidate.tree_sha
            );
            let bytes = assert_retained_candidate_patch(outcome, candidate);
            assert!(String::from_utf8_lossy(&bytes).contains("+new"));
            assert!(!outcome.diagnostics.iter().any(|diagnostic| {
                diagnostic.class == "agent_task.required_typed_artifacts_missing"
            }));
        });
    }

    /// A timed-out candidate keeps its immutable base..candidate diff as the
    /// one durable patch artifact.
    fn assert_retained_candidate_patch(
        outcome: &AgentTaskOutcome,
        candidate: &crate::agent_task::AgentTaskCandidate,
    ) -> Vec<u8> {
        let patches = outcome
            .artifacts
            .iter()
            .filter(|artifact| artifact.kind == "patch")
            .collect::<Vec<_>>();
        assert_eq!(patches.len(), 1, "retain candidate diff as evidence");
        let patch = patches[0];
        assert_eq!(patch.metadata["candidate_sha"], candidate.candidate_sha);
        let bytes = std::fs::read(patch.path.as_ref().expect("patch path"))
            .expect("retained timeout patch");
        assert!(!bytes.is_empty());
        assert_eq!(patch.size_bytes, Some(bytes.len() as u64));
        bytes
    }

    #[test]
    fn timeout_with_empty_change_evidence_and_actionable_false_stays_timed_out() {
        let temp = tempfile::tempdir().expect("tempdir");
        let artifact_root = temp.path().join("task-1-artifacts");
        fs::create_dir_all(&artifact_root).expect("artifact root");
        let patch_path = artifact_root.join("patch.diff");
        let mounted_patch_path = artifact_root.join("mount-5.patch");
        fs::write(&patch_path, "").expect("patch diff");
        fs::write(&mounted_patch_path, "").expect("mounted patch");
        fs::write(artifact_root.join("transcript.log"), "runtime completed").expect("log");
        fs::write(
            artifact_root.join("agent-result.json"),
            serde_json::to_string(&json!({
                "schema": AGENT_TASK_OUTCOME_SCHEMA,
                "task_id": "task-1",
                "status": "succeeded",
                "summary": "runtime produced no actionable patch",
                "actionable": false,
                "artifacts": [
                    {
                        "schema": AGENT_TASK_ARTIFACT_SCHEMA,
                        "id": "patch",
                        "kind": "patch",
                        "name": "patch.diff",
                        "path": patch_path.display().to_string(),
                        "mime": "text/x-diff",
                        "metadata": { "role": "patch" }
                    },
                    {
                        "schema": AGENT_TASK_ARTIFACT_SCHEMA,
                        "id": "mount-5",
                        "kind": "patch",
                        "name": "mount-5.patch",
                        "path": mounted_patch_path.display().to_string(),
                        "mime": "text/x-patch",
                        "metadata": { "role": "patch" }
                    }
                ],
                "evidence_refs": [],
                "diagnostics": [],
                "metadata": {}
            }))
            .expect("agent result json"),
        )
        .expect("agent result");

        let scheduler = AgentTaskScheduler::new(Arc::new(RecordingExecutor::new(
            HashMap::new(),
            Duration::from_millis(25),
        )));
        let mut plan = plan_with_tasks(1);
        plan.tasks[0].limits.timeout_ms = Some(1);
        plan.tasks[0].metadata = json!({ "artifact_root": artifact_root });

        let aggregate = scheduler.run(plan);

        assert_eq!(
            aggregate.status(),
            homeboy_lifecycle_contract::RunExecutionState::Failed
        );
        assert_eq!(aggregate.totals.succeeded, 0);
        assert_eq!(aggregate.totals.timed_out, 1);
        assert!(aggregate
            .events
            .iter()
            .any(|event| event.task_id == "task-1" && event.state == ControlPlaneState::TimedOut));
        let outcome = &aggregate.outcomes[0];
        assert_eq!(outcome.status, AgentTaskOutcomeStatus::Timeout);
        assert_eq!(
            outcome.failure_classification,
            Some(AgentTaskFailureClassification::ProviderTimeoutNoProgress)
        );
        assert!(outcome.artifacts.iter().any(|artifact| {
            artifact.kind == "patch"
                && artifact.path.as_deref() == Some(&patch_path.to_string_lossy())
        }));
        assert!(outcome.diagnostics.iter().any(|diagnostic| {
            diagnostic.class == "completed_runtime_late_provider_race"
                && diagnostic
                    .data
                    .get("actionable_patch")
                    .and_then(Value::as_bool)
                    == Some(false)
        }));
    }
}
