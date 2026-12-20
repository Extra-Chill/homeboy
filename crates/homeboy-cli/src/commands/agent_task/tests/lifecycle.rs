//! Agent-task command run submission, status, queue claims, cancel, retry, and resume tests.

use super::support::*;
use homeboy_lifecycle_contract::RunExecutionState;

fn execute_retry_step_fixture(
    run_id: &str,
    executor: homeboy::agents::agent_task_scheduler::SharedAgentTaskExecutor,
    dispatcher: impl Fn(
        &Value,
    ) -> homeboy::core::Result<
        Option<Arc<dyn homeboy::agents::agent_task_service::AgentTaskCookAttemptDispatcher>>,
    >,
) -> homeboy::core::Result<i32> {
    struct Transport;
    impl homeboy::agents::agent_task_service::ExecutionStepTransport for Transport {
        fn admission(&self, _: Vec<String>, _: Option<String>) -> homeboy::core::Result<i32> {
            panic!("queued retry only")
        }
    }
    let record = agent_task_lifecycle::exact_record(run_id)?;
    let id = record.metadata["execution_scheduling"]["current_intent_id"]
        .as_str()
        .unwrap();
    homeboy::agents::agent_task_service::execute_execution_step(
        id, executor, dispatcher, &Transport,
    )
}

#[derive(Parser)]
struct RecoverCli {
    #[command(flatten)]
    args: super::super::RecoverArgs,
}

#[test]
fn recover_parses_supplied_review_form_spec() {
    for spec in [
        r#"{"tool":"Pi","model":"openai/gpt-5.6-terra","author":"operator@example.test"}"#,
        "@/tmp/review-form.json",
        "-",
    ] {
        let cli =
            RecoverCli::try_parse_from(["homeboy", "cook-9866-attempt-1", "--review-form", spec])
                .expect("parse supplied review form");
        assert_eq!(cli.args.review_form.as_deref(), Some(spec));
    }
}

#[test]
fn validate_plan_reports_invalid_input_without_creating_a_lifecycle_record() {
    with_isolated_home(|_| {
        let (value, status) = validate_plan(ValidatePlanArgs {
            plan: "{".to_string(),
        })
        .expect("validation report");

        assert_eq!(status, 1);
        assert_eq!(value["schema"], "homeboy/agent-task-plan-validation/v1");
        assert_eq!(value["scope"], "local_controller");
        assert_eq!(value["valid"], false);
        assert_eq!(value["failures"][0]["kind"], "invalid_input");
        assert!(
            homeboy::agents::agent_task_lifecycle::list_records_in_store(
                &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap()
            )
            .expect("records")
            .is_empty()
        );
    });
}

/// #17812: an unmaterialized Cook's ID is its own exact attempt, so an
/// explicit `retry --force` of it retries that attempt instead of refusing
/// with "pass the exact attempt `<the same id>`".
#[test]
fn explicit_retry_of_an_unmaterialized_cook_is_not_refused_toward_itself() {
    with_isolated_home(|_| {
        let cook_id = "cook-cli-unmaterialized-force-retry";
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store,
            cook_id,
            json!({ "admission_inputs": { "argv": ["homeboy", "agent-task", "cook"] } }),
            "queued",
            "eligible",
        )
        .expect("admission");
        store
            .transition(
                cook_id,
                store.read_record(cook_id).unwrap().revision,
                homeboy::agents::agent_task_lifecycle::AgentTaskTransition::Terminate {
                    outcome: RunExecutionState::Failed,
                    metadata: serde_json::Map::new(),
                },
            )
            .unwrap();
        let outcome = super::super::run::retry(super::super::RetryArgs {
            run_id: cook_id.to_string(),
            new_run_id: None,
            run: false,
            force: true,
            idempotency_key: None,
        });

        if let Err(error) = outcome {
            assert!(
                !error.message.contains("pass the exact attempt"),
                "retry --force refused toward its own id: {}",
                error.message
            );
        }
    });
}

#[test]
fn diagnose_recorded_pressure_refusal() {
    with_isolated_home(|_| {
        let run_id = "recorded-pressure";
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store,
            run_id,
            json!({"request_ref": "sha256:pressure"}),
            "queued",
            "eligible",
        )
        .unwrap();
        // November 14 Lab observation: load 86 on 32 logical CPUs.
        let error = homeboy::core::runner_pressure::RunnerPressure {
            observed_load_per_cpu: Some(26875),
            logical_cpus: Some(32),
            admission_reason: Some("pressure".into()),
            ..Default::default()
        }
        .capacity_refusal(Some("homeboy-lab"));
        assert_eq!(error.code.as_str(), "runner.capacity_busy");
        store.transition(run_id, store.read_record(run_id).unwrap().revision,
            homeboy::agents::agent_task_lifecycle::AgentTaskTransition::Terminate {
                outcome: RunExecutionState::Failed,
                metadata: serde_json::Map::from_iter([("execution_step_failure".into(), json!({
                    "message": error.message,
                    "diagnostic": {"code": error.code.as_str(), "message": error.message, "details": error.details},
                    "classification": "failed"
                }))]),
            }).unwrap();
        let (value, _) = diagnose(DiagnoseArgs {
            run_id: run_id.into(),
            full: true,
        })
        .unwrap();
        assert_eq!(value["root_cause"]["class"], "runner.capacity_busy");
        assert!(value["root_cause"]["message"]
            .as_str()
            .unwrap()
            .contains("load 86/32 CPUs"));
        assert_eq!(value["root_cause"]["details"]["runner_id"], "homeboy-lab");
        assert!(value["placement"]["ran"].is_null());
        assert_eq!(value["next_action_basis"], "diagnosis");
        assert!(value["_homeboy_actionable"]["next_actions"]
            .to_string()
            .contains("runner status homeboy-lab"));
    });
}

#[test]
fn diagnose_requires_a_recorded_cause_for_lab_unavailable() {
    with_isolated_home(|_| {
        for (run_id, details, expected) in [
            (
                "run-cli-lab-refusal-unknown",
                json!({"runner_id": "homeboy-lab", "runner_eligible": "homeboy-lab"}),
                "root_cause_unknown",
            ),
            (
                "run-cli-lab-refusal-known",
                json!({"refused_by": "readiness", "refusal_reason": "not connected", "refusal_transient": true, "runner_state": {"connected": false}}),
                "root_cause_identified",
            ),
        ] {
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
                &store,
                run_id,
                json!({ "request_ref": "sha256:fixture" }),
                "queued",
                "eligible",
            )
            .unwrap();
            store.transition(
                run_id, store.read_record(run_id).unwrap().revision,
                homeboy::agents::agent_task_lifecycle::AgentTaskTransition::Terminate {
                    outcome: RunExecutionState::Failed,
                    metadata: serde_json::Map::from_iter([("execution_step_failure".to_string(), json!({
                        "message": "Lab handoff refused",
                        "diagnostic": {"code": "runner.lab_unavailable", "details": details},
                        "classification": "failed",
                    }))]),
                },
            ).unwrap();
            let (diagnosis, _) = diagnose(DiagnoseArgs {
                run_id: run_id.into(),
                full: false,
            })
            .unwrap();
            assert_eq!(diagnosis["diagnosis_outcome"], expected, "{diagnosis}");
            if expected == "root_cause_unknown" {
                assert!(diagnosis["root_cause"].is_null());
                assert!(diagnosis["summary"]
                    .as_str()
                    .unwrap()
                    .contains("the refusing check and its reason were not recorded"));
            }
        }
    });
}

#[test]
fn admission_failure_is_visible_in_status_and_diagnose_without_provider_evidence() {
    with_isolated_home(|_| {
        let run_id = "run-cli-replay-admission-diagnostic";
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().expect("store"),
            run_id,
            json!({ "request_ref": "sha256:fixture" }),
            "queued",
            "eligible",
        )
        .expect("admission");
        let message = "native task worktree registration no longer matches the requested branch";
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        let mut error = Error::validation_invalid_argument("to_worktree", message, None, None);
        error.details = json!({"cook_phase": "controller_target_preparation", "field": "to_worktree", "api_key": "fixture-private-key"});
        store.transition(
            run_id,
            store.read_record(run_id).unwrap().revision,
            homeboy::agents::agent_task_lifecycle::AgentTaskTransition::Terminate {
                outcome: RunExecutionState::Failed,
                metadata: serde_json::Map::from_iter([("execution_step_failure".to_string(), json!({
                    "message": error.message,
                    "diagnostic": {"code": "validation.invalid_argument", "message": error.message, "details": error.details},
                    "classification": "failed",
                }))]),
            },
        )
        .unwrap();

        let (diagnosis, exit) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnosis");
        assert_eq!(exit, 0);
        assert_eq!(diagnosis["diagnosis_outcome"], "root_cause_identified");
        assert_eq!(
            diagnosis["root_cause"]["class"],
            "validation.invalid_argument"
        );
        assert_eq!(diagnosis["root_cause"]["message"], error.message);
        assert_eq!(
            diagnosis["root_cause"]["cook_phase"],
            "controller_target_preparation"
        );
        let (report, exit) = status(StatusArgs {
            summary: false,
            json: false,
            run_id: run_id.to_string(),
            batch: None,
            more_run_ids: Vec::new(),
            all: false,
            full: false,
            exact: true,
            strict_subject_exit: false,
            watch: false,
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
        })
        .expect("status");
        assert_eq!(exit, 0);
        let rendered = serde_json::to_string(&report).expect("status JSON");
        assert!(rendered.contains(message));
        assert!(!rendered.contains("fixture-private-key"));
        assert!(!rendered.contains("agent-task recover"));
    });
}

/// #20075: a Cook that failed on an input error (unresolvable base, merged or
/// closed PR, duplicate Cook) is `not_recoverable`; diagnose names why and the
/// operator step instead of a `recover` that would fail the same way.
#[test]
fn diagnose_classifies_input_errors_as_not_recoverable_with_the_operator_step() {
    with_isolated_home(|_| {
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        let pr = "https://github.com/example/repo/pull/7";
        let mut base = Error::invalid_argument_for(
            "base",
            "resolved Cook base `trunk` is unavailable before worktree provisioning",
            "trunk",
        );
        base.details["pull_request"] = json!(pr);
        let mut merged = Error::validation_invalid_argument(
            "cook_feedback",
            "Published PR is \"MERGED\"",
            Some(pr.into()),
            None,
        );
        merged.details["pull_request_state"] = json!("MERGED");
        let mut closed = merged.clone();
        closed.message = "Pull request is closed".into();
        closed.details["pull_request_state"] = json!("CLOSED");
        let mut duplicate = Error::validation_invalid_argument(
            "admission_key",
            "admission key is held by in-flight Cook `cook-owner`",
            Some("key".into()),
            None,
        );
        duplicate.details["admission_key_admitted_cook"] = json!({"cook_id": "cook-owner"});
        // #20235: a visible gate that cannot produce a reviewer-safe command.
        let unsafe_gate = homeboy::agents::agent_task_service::validate_reviewer_visible_gates(
            [("--verify", "bash /Users/me/x")],
            None,
        )
        .unwrap_err();
        for (run_id, error, why, operator_step) in [
            (
                "cook-20075-base",
                base,
                "base cannot be resolved",
                "gh pr edit https://github.com/example/repo/pull/7 --base <BRANCH>",
            ),
            (
                "cook-20075-merged",
                merged,
                "is merged",
                "gh pr view https://github.com/example/repo/pull/7",
            ),
            (
                "cook-20075-closed",
                closed,
                "is closed",
                "gh pr reopen https://github.com/example/repo/pull/7",
            ),
            (
                "cook-20075-duplicate",
                duplicate,
                "Cook `cook-owner` already owns this work",
                "homeboy agent-task status cook-owner --watch",
            ),
            (
                "cook-20235-unsafe-gate",
                unsafe_gate,
                "--verify: `/Users/me/x` (rule: machine-local absolute path)",
                "homeboy agent-task cook --gate-env NAME=<path> --verify '<command using $NAME>'",
            ),
        ] {
            agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
                &store,
                run_id,
                json!({ "admission_inputs": { "argv": ["homeboy", "agent-task", "cook"] } }),
                "queued",
                "eligible",
            )
            .unwrap();
            store
                .transition(
                    run_id,
                    store.read_record(run_id).unwrap().revision,
                    homeboy::agents::agent_task_lifecycle::AgentTaskTransition::Terminate {
                        outcome: RunExecutionState::Failed,
                        metadata: serde_json::Map::from_iter([(
                            "execution_step_failure".to_string(),
                            json!({
                                "message": error.message,
                                "diagnostic": {"code": error.code.as_str(), "message": error.message, "details": error.details},
                                "classification": "failed",
                            }),
                        )]),
                    },
                )
                .unwrap();

            let (diagnosis, _) = diagnose(DiagnoseArgs {
                run_id: run_id.to_string(),
                full: false,
            })
            .unwrap();
            let step = &diagnosis["recovery_step"];
            assert_eq!(step["kind"], "not_recoverable", "{run_id}: {diagnosis:#}");
            assert!(
                step["reason"].as_str().unwrap().contains(why),
                "{run_id}: {step:#}"
            );
            assert_eq!(step["operator_step"], operator_step, "{run_id}");
            let next = diagnosis["_homeboy_actionable"]["next_actions"].to_string();
            assert!(next.contains(operator_step), "{run_id}: {next}");
            assert!(!next.contains("agent-task recover"), "{run_id}: {next}");
            assert!(!next.contains("agent-task diagnose"), "{run_id}: {next}");
        }
    });
}

#[test]
fn diagnose_projects_causal_pre_execution_provider_evidence() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-provider-pre-execution";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("submit plan");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["pre_execution_failure"] = serde_json::json!({
                "phase": "worktree_provider_lookup",
                "error_code": "validation.invalid_argument",
                "message": "worktree provider `fixture` ensure command failed with exit code 1",
                "details": {
                    "worktree_provider_operation": "ensure",
                    "worktree_provider_replay_command": "fixture-provider ensure fixture@task",
                    "command_evidence": {
                        "command": "fixture-provider ensure fixture@task",
                        "exit_code": 1,
                        "stderr": "Error: Primary checkout for \"php-transformer\" does not exist. Clone it first.\nextra context",
                    },
                },
            });
        })
        .expect("record provider failure");

        let (diagnosis, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose provider failure");

        assert_eq!(exit_code, 0);
        assert_eq!(diagnosis["root_cause"]["source"], "pre_execution_failure");
        assert_eq!(
            diagnosis["root_cause"]["details"]["error_code"],
            "validation.invalid_argument"
        );
    });
}

/// #20094: a run queued behind Lab admission names that queue as its root
/// cause, with its standing and the live owner `recover` can take over.
#[test]
fn diagnose_names_the_admission_queue_a_queued_run_waits_in() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-lab-admission-wait";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("submit plan");
        let owner = std::process::id();
        let identity = homeboy::core::process::process_start_identity(owner)
            .unwrap()
            .expect("start identity");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["lab_admission_wait"] = json!({
                "status": "pending_resource_admission",
                "started_at": (chrono::Utc::now() - chrono::Duration::minutes(75)).to_rfc3339(),
                "blocker": "runner homeboy-lab cannot accept jobs (capacity_reached)",
                "owner": {"pid": owner, "start_identity": identity},
            });
        })
        .expect("record admission wait");

        let (diagnosis, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose queued run");

        assert_eq!(exit_code, 0);
        assert_eq!(diagnosis["diagnosis_outcome"], "root_cause_identified");
        assert_eq!(
            diagnosis["root_cause"]["class"],
            "agent_task.admission_wait"
        );
        let message = diagnosis["root_cause"]["message"].as_str().unwrap();
        for expected in [
            "Lab admission",
            "capacity_reached",
            "not in the Lab queue",
            "ETA unknown",
            &format!("owner pid {owner}"),
            &format!("homeboy agent-task recover {run_id}"),
        ] {
            assert!(message.contains(expected), "{expected}: {message}");
        }
    });
}

/// #17758: a finished workflow's cook item run id is the Cook id it launched,
/// so it diagnoses that Cook from its durable record instead of asking the
/// daemon for a workflow instance of that name.
#[test]
fn diagnose_reads_a_finished_workflow_cook_item_as_its_cook() {
    with_temp_home(|| {
        let run_id = "wf-import-findings-loop-264a174f0248-cook-i1-n3-a1";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("submit plan");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["cook_id"] = json!(run_id);
            record.metadata["pre_execution_failure"] = json!({
                "phase": "worktree_provider_lookup",
                "error_code": "validation.invalid_argument",
                "message": "worktree provider `fixture` ensure command failed with exit code 1",
                "details": {
                    "worktree_provider_operation": "ensure",
                    "command_evidence": {
                        "command": "fixture-provider ensure fixture@task",
                        "exit_code": 1,
                        "stderr": "Error: Primary checkout does not exist.",
                    },
                },
            });
        })
        .expect("record Cook failure");

        let (diagnosis, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose the cook item's Cook");

        assert_eq!(exit_code, 0);
        assert_ne!(
            diagnosis["schema"],
            super::super::cook_batch::COOK_BATCH_STATUS_SCHEMA
        );
        assert_eq!(diagnosis["root_cause"]["source"], "pre_execution_failure");
    });
}

/// #18461: `runs show` reads a workflow-launched Cook attempt as its run
/// record, not as a workflow instance, while a bare instance id stays one.
#[test]
fn runs_show_reads_a_workflow_cook_attempt_as_its_run() {
    with_temp_home(|| {
        let attempt = "wf-import-findings-loop-a5638435f0f1-cook-i2-n1-a1-attempt-2-277772d7";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(attempt)).expect("submit plan");
        let reader = |id: &str| {
            use clap::Parser;
            let cli =
                homeboy::cli_surface::Cli::try_parse_from(["homeboy", "runs", "show", id]).unwrap();
            let homeboy::cli_surface::Commands::Runs(args) = cli.command else {
                unreachable!()
            };
            args.workflow_reader_id().map(str::to_string)
        };
        assert_eq!(reader(attempt), None);
        assert_eq!(
            reader("wf-import-findings-loop-a5638435f0f1").as_deref(),
            Some("wf-import-findings-loop-a5638435f0f1")
        );
    });
}

#[test]
fn cancelled_lab_json_failure_is_compactly_visible_in_status_and_diagnose() {
    with_temp_home(|| {
        let run_id = "run-cli-cancelled-lab-json-error";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("submit plan");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["lab_staging_diagnostic"] = json!({
                "schema": "homeboy/lab-staging-diagnostic/v1",
                "phase": "loading_recipe",
                "cause": "json_parse",
                "field": null,
                "field_status": "unknown",
                "attachment_kind": "lab-staging-recipe",
                "attachment": { "run_id": run_id, "kind": "lab-staging-recipe" },
                "parse": { "category": "data", "line": 4, "column": 17 },
                "fixture_secret": "never-render-this-secret",
                "fixture_path": "/private/lab-staging-recipe.json",
            });
        })
        .expect("persist bounded fixture diagnostic");
        agent_task_lifecycle::cancel_run(run_id, Some("runner cancelled after staging error"))
            .expect("cancel run");

        let (diagnosis, diagnosis_exit) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose cancelled Lab run");
        assert_eq!(diagnosis_exit, 0);
        assert_eq!(diagnosis["root_cause"]["class"], "lab_staging.json_parse");
        assert_eq!(diagnosis["root_cause"]["source"], "current_lifecycle");
        assert_eq!(
            diagnosis["root_cause"]["details"]["phase"],
            "loading_recipe"
        );
        assert_eq!(diagnosis["root_cause"]["details"]["category"], "data");
        assert_eq!(diagnosis["root_cause"]["details"]["line"], 4);
        assert_eq!(diagnosis["root_cause"]["details"]["column"], 17);
        assert_eq!(diagnosis["diagnosis_outcome"], "root_cause_identified");
        assert!(diagnosis["next_commands"][0]
            .as_str()
            .is_some_and(|command| command.contains("agent-task retry")));
        let compact_diagnosis = serde_json::to_string(&diagnosis).expect("diagnose JSON");
        assert!(!compact_diagnosis.contains("never-render-this-secret"));
        assert!(!compact_diagnosis.contains("/private/lab-staging-recipe.json"));

        let (status_value, status_exit) = status(StatusArgs {
            summary: false,
            json: false,
            run_id: run_id.to_string(),
            batch: None,
            more_run_ids: Vec::new(),
            all: false,
            full: false,
            exact: true,
            strict_subject_exit: false,
            watch: false,
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
        })
        .expect("status cancelled Lab run");
        assert_eq!(status_exit, 0);
        assert!(status_value["blocker_summary"]
            .as_str()
            .is_some_and(|summary| summary.contains("JSON could not be parsed")));
        assert!(status_value["next_action"]["command"]
            .as_str()
            .is_some_and(|command| command.contains("agent-task retry")));
        let compact_status = serde_json::to_string(&status_value).expect("status JSON");
        assert!(!compact_status.contains("never-render-this-secret"));
        assert!(!compact_status.contains("/private/lab-staging-recipe.json"));

        let unrelated_run = "run-cli-unrelated-cancellation";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(unrelated_run))
            .expect("submit unrelated plan");
        agent_task_lifecycle::cancel_run(unrelated_run, Some("operator cancellation"))
            .expect("cancel unrelated run");
        let (unrelated, _) = diagnose(DiagnoseArgs {
            run_id: unrelated_run.to_string(),
            full: false,
        })
        .expect("diagnose unrelated cancellation");
        assert_ne!(unrelated["root_cause"]["class"], "lab_staging.json_parse");
    });
}

/// #18206: a terminal continuation that the runner refused for a build skew
/// read as `internal.unexpected` with no next step. Diagnose names the skew,
/// both builds, and the commands that converge the runner.
#[test]
fn continuation_lost_to_runner_build_skew_diagnoses_as_version_skew() {
    with_temp_home(|| {
        let run_id = "run-cli-continuation-build-skew";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("submit plan");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["cook_id"] = json!("cook-build-skew");
            record.metadata["pre_execution_failure"] = json!({
                "phase": "pre_provider",
                "error_code": "internal.unexpected",
                "message": "terminal Cook continuation exited with status 1",
                "details": {},
            });
            record.set_cook_continuation_for_test(Some(agent_task_lifecycle::CookContinuation {
                work: Some(agent_task_lifecycle::CookContinuationWork {
                    cook_id: "cook-build-skew".into(),
                    stage: agent_task_lifecycle::CookContinuationStage::Failed {
                        diagnostic: "Invalid argument 'provenance_transport': cannot safely bound child provenance environment: child build `homeboy 0.465.1+3bc87452` does not support provenance references from runner build `homeboy 0.465.6+4b7c87df`".into(),
                    },
                    retries: 0,
                    generation: 0,
                }),
                scheduler: None,
            }));
        })
        .expect("record continuation failure");

        let (diagnosis, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose build skew");

        assert_eq!(exit_code, 0);
        assert_eq!(diagnosis["diagnosis_outcome"], "root_cause_identified");
        assert_eq!(diagnosis["root_cause"]["class"], "runner.version_skew");
        assert_eq!(
            diagnosis["root_cause"]["details"]["child_build_identity"],
            "homeboy 0.465.1+3bc87452"
        );
        assert_eq!(
            diagnosis["root_cause"]["details"]["runner_build_identity"],
            "homeboy 0.465.6+4b7c87df"
        );
        let next_action = diagnosis["root_cause"]["details"]["next_action"]
            .as_str()
            .expect("next action");
        assert!(next_action.contains("homeboy 0.465.1+3bc87452"));
        assert!(next_action.contains("homeboy 0.465.6+4b7c87df"));
        assert!(diagnosis["summary"]
            .as_str()
            .is_some_and(|summary| summary.starts_with("runner.version_skew")));
        let next_commands = diagnosis["next_commands"]
            .as_array()
            .expect("next commands")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        assert!(next_commands[0].starts_with("homeboy runner refresh-homeboy "));
        assert!(next_commands[1].starts_with("homeboy runner doctor "));
        assert!(next_commands[1].ends_with(" --repair"));
        assert_eq!(
            next_commands.last().copied(),
            Some("homeboy agent-task retry cook-build-skew")
        );
        assert!(diagnosis["diagnostic_chain"]
            .as_array()
            .expect("chain")
            .iter()
            .any(|item| item["class"] == "internal.unexpected"));
    });
}

/// #19593: a terminal continuation that exited on the Cook's own declared
/// policy failure read as `internal.unexpected` and suggested `recover`, which
/// the declared legal set (status, diagnose) rules out.
#[test]
fn continuation_policy_failure_diagnoses_declared_cause_and_dead_end() {
    with_temp_home(|| {
        let run_id = "run-cli-continuation-policy-failure";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("submit plan");
        let legal_actions = json!([
            {"action": "status", "command": format!("homeboy agent-task status {run_id}")},
            {"action": "diagnose", "command": format!("homeboy agent-task diagnose {run_id}")},
        ]);
        let declared = "Cook policy_failure: candidate_recoverable; Legal recovery actions for this Cook state: status, diagnose.";
        let mut error = homeboy::core::Error::internal_unexpected(format!(
            "terminal Cook continuation exited with status 1: {declared}"
        ));
        error.details["exit_code"] = json!(1);
        error.details["failure"] = json!({
            "code": "agent_task.candidate_recoverable",
            "message": declared,
            "details": {
                "reason_code": "candidate_recoverable",
                "recovery_legal": true,
                "recovery_reason": "Legal recovery actions for this Cook state: status, diagnose.",
                "legal_actions": legal_actions,
            },
        });
        let diagnostic = json!({
            "code": error.code.as_str(),
            "message": error.message,
            "details": error.details,
            "phase": "terminal_continuation",
            "deepest_cause": homeboy::agents::agent_task_service::terminal_continuation_declared_cause(&error),
        });
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["cook_id"] = json!("cook-policy-failure");
            record.metadata["cook_controller_failure"] = diagnostic.clone();
        })
        .expect("record continuation failure");

        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose policy failure");

        assert_eq!(
            diagnosis["root_cause"]["class"],
            "agent_task.candidate_recoverable"
        );
        assert_eq!(diagnosis["diagnosis_outcome"], "root_cause_identified");
        assert!(diagnosis["summary"]
            .as_str()
            .is_some_and(|summary| summary.starts_with("agent_task.candidate_recoverable: ")));
        assert_eq!(
            diagnosis["recovery_dead_end"]["state"],
            "candidate_recoverable"
        );
        let commands = diagnosis["next_commands"]
            .as_array()
            .expect("next commands")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        assert!(
            commands
                .iter()
                .all(|command| !command.contains(" recover ")),
            "{commands:?}"
        );
        assert!(commands
            .iter()
            .any(|command| command.contains(" candidate checkout ")));
        assert!(commands.iter().any(|command| command.contains(" cancel ")));
        let actions = diagnosis["_homeboy_actionable"]["next_actions"]
            .as_array()
            .expect("next actions");
        assert!(actions
            .iter()
            .all(|action| !action["command"].as_str().unwrap().contains(" recover ")));
    });
}

/// An `internal.unexpected` root cause is a failed classification, and the
/// diagnosis says so instead of reporting a root cause as identified.
#[test]
fn unclassified_root_cause_is_reported_as_unclassified() {
    with_temp_home(|| {
        let run_id = "run-cli-unclassified-root-cause";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("submit plan");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["cook_controller_failure"] = json!({
                "code": "internal.unexpected",
                "message": "terminal Cook continuation exited with status 1",
            });
        })
        .expect("record continuation failure");

        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose unclassified failure");

        assert_eq!(diagnosis["root_cause"]["class"], "internal.unexpected");
        assert_eq!(diagnosis["diagnosis_outcome"], "root_cause_unclassified");
    });
}

#[test]
fn historical_cook_snapshot_failure_projects_lifecycle_admission() {
    with_temp_home(|| {
        let run_id = "run-cli-cook-snapshot-failure";
        let workspace = tempfile::tempdir().expect("workspace");
        let mut plan = test_plan();
        plan.metadata["generic_lab_command_replay"] = serde_json::json!({
            "schema": "homeboy/generic-lab-command-replay/v1",
            "normalized_args": ["homeboy", "bench"],
            "materialization": {
                "canonical_root": workspace.path(),
                "content_identity": "snapshot:recorded",
            },
        });
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit Cook attempt");
        let error = Error::validation_invalid_argument(
            "workspace_snapshot",
            "Lab workspace snapshot construction failed before SSH transport",
            None,
            None,
        )
        .with_retryable(false);
        agent_task_lifecycle::record_pre_execution_failure(
            run_id,
            &plan,
            "lab_workspace_stage",
            &error,
        )
        .expect("record snapshot failure");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["cook_id"] = serde_json::json!("cook-snapshot-parent");
            record.metadata["pre_execution_failure"]["details"] = serde_json::json!({
                "classification": "snapshot_construction",
                "recovery": {
                    "owner": "homeboy_snapshot_staging",
                    "action": "rebuild_snapshot_staging_and_replay_cook",
                    "command": "homeboy agent-task retry <run-id> --run",
                },
            });
        })
        .expect("mark Cook ownership and snapshot recovery");

        let (status_value, _) = status(StatusArgs {
            run_id: run_id.to_string(),
            ..Default::default()
        })
        .expect("status snapshot failure");
        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: true,
        })
        .expect("diagnose snapshot failure");

        let expected = &diagnosis["lab_snapshot_failure"];
        assert_eq!(&status_value["lab_snapshot_failure"], expected);
        assert_eq!(expected["owner"]["cook_id"], "cook-snapshot-parent");
        assert_eq!(expected["owner"]["attempt_run_id"], run_id);
        assert_eq!(expected["owner"]["lifecycle"], "cook");
        assert_eq!(expected["readiness"], "unavailable");
        assert_eq!(expected["admission"]["admitted"], false);
        assert!(expected["action"].is_null());
        assert_eq!(diagnosis["retry_replay"]["readiness"], "unavailable");
        assert!(diagnosis["retry_replay"]["action"].is_null());
        assert!(!diagnosis
            .to_string()
            .contains("homeboy agent-task retry <run-id> --run"));
        assert!(!status_value
            .to_string()
            .contains("homeboy agent-task retry <run-id> --run"));
        assert!(homeboy::agents::agent_task_service::retry(
            run_id,
            homeboy::agents::agent_task_service::AgentTaskRetryOptions::default()
        )
        .is_err());
        assert_eq!(
            agent_task_lifecycle::exact_record(run_id)
                .expect("durable attempt")
                .provider_executions_consumed(),
            0
        );
    });
}

#[test]
fn current_non_cook_snapshot_failure_keeps_admitted_lab_replay_actionable() {
    with_temp_home(|| {
        let run_id = "run-cli-generic-snapshot-failure";
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("workspace.txt"), "recorded")
            .expect("write workspace");
        let identity = homeboy::runner::generic_lab_replay_artifact_identity(workspace.path())
            .expect("record identity");
        let mut plan = test_plan();
        plan.metadata["generic_lab_command_replay"] = serde_json::json!({
            "schema": "homeboy/generic-lab-command-replay/v1",
            "normalized_args": ["homeboy", "bench"],
            "materialization": {
                "canonical_root": workspace.path(),
                "content_identity": identity,
            },
        });
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit generic replay");
        let error = Error::internal_unexpected("snapshot staging unavailable").with_retryable(true);
        agent_task_lifecycle::record_pre_execution_failure(
            run_id,
            &plan,
            "lab_workspace_stage",
            &error,
        )
        .expect("record snapshot failure");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["pre_execution_failure"]["details"] = serde_json::json!({
                "classification": "snapshot_construction",
                "recovery": {
                    "owner": "durable_lifecycle",
                    "action": "project_lifecycle_recovery",
                    "reason": "No safe in-place recovery is known until the durable lifecycle owner evaluates this failed snapshot record.",
                    "remediation": "Correct the controller-side snapshot inputs, then start the replacement lifecycle run selected by its owner.",
                },
            });
        })
        .expect("mark current snapshot recovery");

        let (status_value, _) = status(StatusArgs {
            run_id: run_id.to_string(),
            ..Default::default()
        })
        .expect("status snapshot failure");
        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: true,
        })
        .expect("diagnose snapshot failure");

        assert_eq!(
            status_value["lab_snapshot_failure"],
            diagnosis["lab_snapshot_failure"]
        );
        assert_eq!(status_value["lab_snapshot_failure"]["readiness"], "ready");
        assert_eq!(
            diagnosis["lab_snapshot_failure"]["action"]["id"],
            "agent-task.retry.lab-replay.v1"
        );
        let command = diagnosis["retry_replay"]["action"]["args"]
            .as_array()
            .expect("admitted retry args");
        assert_eq!(command[3], "retry");
        assert_eq!(command[4], run_id);
        assert!(diagnosis["_homeboy_actionable"]["next_actions"]
            .as_array()
            .expect("actionable retry")
            .iter()
            .any(|action| action["action"]["id"] == "agent-task.retry.lab-replay.v1"));
    });
}

#[test]
fn status_projects_detached_staging_phase_and_failure_cause() {
    with_temp_home(|| {
        let run_id = "run-cli-detached-staging-failure";
        let plan = test_plan();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit plan");
        agent_task_lifecycle::record_lab_offload_phase(
            run_id,
            "homeboy-lab",
            "materializing",
            None,
            None,
            None,
            Some(&plan),
        )
        .expect("record staging phase");
        let error = Error::validation_invalid_argument(
            "rig",
            "runner dispatch cannot materialize selected rig package",
            Some("fixture-rig".to_string()),
            None,
        );
        agent_task_lifecycle::record_pre_execution_failure(
            run_id,
            &plan,
            "lab_staging_controller",
            &error,
        )
        .expect("record staging failure");

        let (status_value, exit_code) = status(StatusArgs {
            run_id: run_id.to_string(),
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
            ..Default::default()
        })
        .expect("status projects staging failure");

        assert_eq!(exit_code, 0);
        assert_eq!(status_value["state"], "failed");
        // A terminal pre-execution failure outranks the stale staging phase (#17957).
        assert_eq!(status_value["phase"], "pre_execution_failure");
        assert_eq!(
            status_value["blocker"]["code"],
            "validation.invalid_argument"
        );
        assert_eq!(
            status_value["blocker"]["message"],
            "Invalid argument 'rig': runner dispatch cannot materialize selected rig package"
        );
    });
}

/// #19774: a failed Lab dependency install is a runner environment fault, and
/// status and diagnose show the provider's output tail, not only its exit.
#[test]
fn status_and_diagnose_project_lab_dependency_hydration_failure_output() {
    with_temp_home(|| {
        let run_id = "run-cli-lab-dependency-hydration-failure";
        let plan = test_plan();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit plan");
        let workspace = format!(
            "/runner/_lab_workspaces/jetpack-repo-fix-issue-{}",
            "x".repeat(60)
        );
        let error = homeboy::runner::hydration_failure_error(
            &workspace,
            &homeboy::runner::LabWorkspaceHydrationStep {
                provider_id: "pnpm".to_string(),
                command: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "pnpm install --frozen-lockfile".to_string(),
                ],
                package_root: None,
                cache: None,
                exit_code: 1,
                stdout: String::new(),
                stderr: format!(
                    "{}ERR_PNPM_OUTDATED_LOCKFILE Cannot install with frozen-lockfile\n",
                    "Progress: resolved 4200, reused 4100\n".repeat(80)
                ),
                job_id: None,
                event_count: 0,
            },
        );
        agent_task_lifecycle::record_pre_execution_failure(
            run_id,
            &plan,
            "lab_workspace_dependency_hydration",
            &error,
        )
        .expect("record hydration failure");

        let (status_value, _) = status(StatusArgs {
            run_id: run_id.to_string(),
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
            ..Default::default()
        })
        .expect("status projects hydration failure");
        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose hydration failure");

        let cause = "ERR_PNPM_OUTDATED_LOCKFILE Cannot install with frozen-lockfile";
        assert_eq!(
            status_value["blocker"]["code"],
            "dependency_hydration_failed"
        );
        assert!(
            status_value["blocker"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(cause)),
            "{status_value}"
        );
        assert_eq!(
            diagnosis["root_cause"]["details"]["error_code"],
            "dependency_hydration_failed"
        );
        assert!(
            diagnosis["root_cause"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(cause)),
            "{diagnosis}"
        );
    });
}

/// #20634: a Cook stopped by a deterministic dependency install names the
/// failing step and where it ran, a command that reproduces it, and a fresh
/// Cook that skips hydration, instead of "admits no recovery step".
#[test]
fn diagnose_dependency_hydration_failed_cook_offers_reproduce_and_skip_hydration_actions() {
    with_temp_home(|| {
        let cook_id = "cook-dependency-hydration-failed";
        let run_id = "cook-dependency-hydration-failed-attempt-1";
        persist_recipe_only_cook(cook_id, run_id);
        let recipes =
            homeboy::agents::agent_task_service::CookRecipeStore::from_current_data_root().unwrap();
        let plan = recipes.load_recipe(cook_id).unwrap().attempts[0]
            .plan
            .clone();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit plan");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .unwrap();
        let package_root = "/runner/_lab_workspaces/php-toolkit/components/Blueprints";
        let error = homeboy::runner::hydration_failure_error(
            "/runner/_lab_workspaces/php-toolkit",
            &homeboy::runner::LabWorkspaceHydrationStep {
                provider_id: "composer".to_string(),
                command: vec![
                    "composer".to_string(),
                    "install".to_string(),
                    "--no-interaction".to_string(),
                ],
                package_root: Some(package_root.to_string()),
                cache: None,
                exit_code: 2,
                stdout: String::new(),
                stderr: "wp-php-toolkit/zip ^0.11 does not match\n".to_string(),
                job_id: None,
                event_count: 0,
            },
        );
        agent_task_lifecycle::record_pre_execution_failure(
            run_id,
            &plan,
            "lab_workspace_dependency_hydration",
            &error,
        )
        .expect("record hydration failure");

        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose hydration failure");

        let actions = diagnosis[crate::commands::utils::response::ACTIONABLE_METADATA_KEY]
            ["next_actions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let commands = actions
            .iter()
            .filter_map(|action| action["command"].as_str())
            .collect::<Vec<_>>();
        assert!(
            commands.contains(
                &format!("cd {package_root} && composer install --no-interaction").as_str()
            ),
            "{diagnosis:#}"
        );
        assert!(
            commands.iter().any(|command| command.starts_with("homeboy --skip-deps-hydration agent-task cook")),
            "{diagnosis:#}"
        );
        assert!(
            actions
                .iter()
                .any(|action| action["label"].as_str().is_some_and(|label| label
                    .contains(&format!("manifest in `{package_root}`"))
                    && label.contains("lab_workspace_dependency_hydration")
                    && label.contains("`composer`"))),
            "{diagnosis:#}"
        );
        assert!(
            !diagnosis.to_string().contains("admits no recovery step"),
            "{diagnosis:#}"
        );
    });
}

#[test]
fn diagnose_preserves_controller_admission_hash_io_without_provider_replay() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-controller-admission-hash-io";
        let plan = test_plan();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit plan");
        let error = Error::internal_io(
            "Permission denied (os error 13)",
            Some("hash pinned controller executable".to_string()),
        );
        agent_task_lifecycle::record_pre_execution_failure(
            run_id,
            &plan,
            "controller_admission",
            &error,
        )
        .expect("persist controller admission hash failure");

        let record = agent_task_lifecycle::reconcile_status(run_id).expect("load failed run");
        assert_eq!(
            record.metadata["pre_execution_failure"]["phase"],
            "controller_admission"
        );
        assert_eq!(
            record.metadata["pre_execution_failure"]["error_code"],
            "internal.io_error"
        );
        assert_eq!(
            record.metadata["pre_execution_failure"]["details"]["context"],
            "hash pinned controller executable"
        );
        assert_eq!(record.provider_executions_consumed(), 0);

        let (diagnosis, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose controller admission failure");

        assert_eq!(exit_code, 0);
        assert_eq!(diagnosis["root_cause"]["class"], "internal.io_error");
        assert_eq!(diagnosis["root_cause"]["owner"], "controller_runtime");
        assert_eq!(
            diagnosis["root_cause"]["details"]["details"]["context"],
            "hash pinned controller executable"
        );
    });
}

#[test]
fn lab_preacceptance_io_is_structured_in_diagnose_and_durable_evidence() {
    with_temp_home(|| {
        let run_id = "run-cli-lab-preacceptance-io";
        let plan = test_plan();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit plan");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["runner_id"] = serde_json::json!("homeboy-lab");
        })
        .expect("persist selected runner");
        let long_path_root = tempfile::tempdir().expect("long evidence path root");
        let mut evidence_parent = long_path_root.path().to_path_buf();
        for index in 0..6 {
            evidence_parent.push(format!("segment-{index}-{}", "p".repeat(76)));
            std::fs::create_dir(&evidence_parent).expect("create long path component");
        }
        evidence_parent.push("Authorization: Bearer status-fixture-secret");
        std::fs::create_dir(&evidence_parent).expect("create credential-bearing path component");
        let missing_evidence = evidence_parent.join("missing-evidence.json");
        assert!(missing_evidence.to_string_lossy().len() > 512);
        assert!(missing_evidence
            .to_string_lossy()
            .contains("status-fixture-secret"));
        let redacted_missing_evidence =
            homeboy_core::redaction::redact_string(&missing_evidence.to_string_lossy());
        let io_error = std::fs::File::open(&missing_evidence)
            .expect_err("fixture exercises a real filesystem open failure");
        assert_eq!(io_error.kind(), std::io::ErrorKind::NotFound);
        let source = homeboy_lab_contract::lab::transport_failure::provider_evidence_io_error(
            io_error,
            format!("private evidence upload {}", missing_evidence.display()),
        )
        .with_retryable(true);
        assert_eq!(source.retryable, Some(true));
        let error = preacceptance_transport_error(
            run_id,
            "homeboy-lab",
            LabTransportOperation::DispatchCookAttempt,
            LabJobAcceptanceDisposition::NoJobAccepted,
            source,
        );
        assert_eq!(error.details["source_error"]["retryable"], true);
        let persisted = agent_task_lifecycle::record_pre_execution_failure(
            run_id,
            &plan,
            "lab_handoff_preacceptance",
            &error,
        )
        .expect("persist Lab transport failure");
        assert_eq!(
            persisted.metadata["pre_execution_failure"]["details"]["source_error"]["retryable"],
            true
        );

        let record = agent_task_lifecycle::reconcile_status(run_id).expect("durable failed record");
        let aggregate = test_lifecycle_store()
            .read_aggregate(run_id)
            .expect("durable aggregate");
        assert!(record.lab_handoff().is_none());
        assert!(record.runner_job_id().is_none());
        assert_eq!(record.runner_id(), Some("homeboy-lab"));
        assert!(record.provider_handles.is_empty());
        assert_eq!(record.provider_executions_consumed(), 0);
        assert_eq!(
            record.metadata["pre_execution_failure"]["details"]["lab_transport_attempt_receipt"]
                ["acceptance"],
            "no_job_accepted"
        );
        assert_eq!(
            aggregate.outcomes[0].diagnostics[0].data["details"]["lab_transport_attempt_receipt"]
                ["error"]["kind"],
            "not_found"
        );
        let persisted_receipt =
            &record.metadata["pre_execution_failure"]["details"]["lab_transport_attempt_receipt"];
        assert!(persisted_receipt["error"]["message"]
            .as_str()
            .is_some_and(
                |message| message.contains("No such file") || message.contains("not found")
            ));
        let source_error = &record.metadata["pre_execution_failure"]["details"]["source_error"];
        assert_eq!(source_error["code"], "internal.io_error");
        assert_eq!(source_error["retryable"], true);
        assert!(source_error["details"]["context"]
            .as_str()
            .is_some_and(|context| context.chars().count() > 512));
        assert_eq!(
            source_error["details"]["context"],
            format!(
                "private evidence upload {}",
                redacted_missing_evidence.clone()
            )
        );
        assert_eq!(
            source_error["details"]["error"],
            "No such file or directory (os error 2)"
        );
        assert_eq!(source_error["causes"][0]["kind"], "not_found");
        assert_eq!(source_error["causes"][0]["raw_os_error"], 2);
        assert_eq!(
            source_error["causes"][0]["message"],
            "No such file or directory (os error 2)"
        );
        assert!(!serde_json::to_string(&(record.clone(), aggregate.clone()))
            .expect("serialize durable source evidence")
            .contains("status-fixture-secret"));
        assert!(persisted_receipt["error"]["context"]
            .as_str()
            .is_some_and(|context| context.len() <= 4 * 1024
                && context.contains(&redacted_missing_evidence)
                && context.contains("[REDACTED]")));

        let (compact_diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("compact diagnosis");
        let (full_diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: true,
        })
        .expect("full diagnosis");
        let (full_evidence, _) = evidence(EvidenceArgs {
            run_id: run_id.to_string(),
            kind: None,
            task: None,
            failure_only: false,
            full: true,
        })
        .expect("full evidence projection");
        let (status_output, _) = status(StatusArgs {
            run_id: run_id.to_string(),
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
            ..Default::default()
        })
        .expect("terminal status projection");

        assert!(compact_diagnosis["root_cause"]["message"]
            .as_str()
            .is_some_and(
                |message| message.contains("No such file") || message.contains("not found")
            ));
        assert!(
            compact_diagnosis["root_cause"]["details"]["lab_transport_attempt_receipt"]["error"]
                ["causes"]
                .as_array()
                .is_some_and(|causes| causes.iter().any(|cause| {
                    cause["kind"] == "not_found"
                        && cause["message"].as_str().is_some_and(|message| {
                            message.contains("No such file") || message.contains("not found")
                        })
                }))
        );
        assert!(status_output["blocker"]["message"]
            .as_str()
            .is_some_and(
                |message| message.contains("No such file") || message.contains("not found")
            ));
        for receipt in [
            &compact_diagnosis["lab_transport_failure"]["receipt"],
            &full_diagnosis["lab_transport_failure"]["receipt"],
        ] {
            assert_eq!(receipt["operation"], "dispatch_cook_attempt");
            assert_eq!(receipt["selected_runner"], "homeboy-lab");
            assert_eq!(receipt["acceptance"], "no_job_accepted");
            assert_eq!(receipt["error"]["kind"], "not_found");
            assert!(receipt["error"]["message"]
                .as_str()
                .is_some_and(
                    |message| message.contains("No such file") || message.contains("not found")
                ));
            assert!(receipt["error"]["context"]
                .as_str()
                .is_some_and(|context| context.contains("private evidence upload")
                    && context.contains(&redacted_missing_evidence)
                    && context.contains("[REDACTED]")));
            assert_eq!(receipt["retryable"], true);
            assert!(receipt["error"]["causes"]
                .as_array()
                .is_some_and(|causes| causes.len() <= 4));
            assert!(receipt["error"]["context"]
                .as_str()
                .is_some_and(|context| context.len() <= 4 * 1024
                    && context.contains(&redacted_missing_evidence)));
        }
        assert_eq!(
            compact_diagnosis["root_cause"]["class"],
            "runner.lab_transport_failure"
        );
        assert!(compact_diagnosis["root_cause"]["message"]
            .as_str()
            .is_some_and(
                |message| message.contains("No such file") || message.contains("not found")
            ));
        // Both compact and full diagnosis route through the same
        // `attach_diagnose_actionable` and carry their one remediation
        // exclusively under `_homeboy_actionable.next_actions`; there is no
        // separate top-level `next_action` field on either output.
        for output in [&compact_diagnosis, &full_diagnosis] {
            let actions = output["_homeboy_actionable"]["next_actions"]
                .as_array()
                .expect("one actionable remediation");
            assert_eq!(actions.len(), 1);
            assert_eq!(
                actions[0]["command"],
                "homeboy runner doctor homeboy-lab --scope lab-offload --repair"
            );
        }
        for output in [&compact_diagnosis, &full_diagnosis] {
            assert!(!serde_json::to_string(output)
                .expect("serialize command output")
                .contains("status-fixture-secret"));
        }
        let full_evidence_text = serde_json::to_string(&full_evidence).expect("serialize evidence");
        assert!(
            full_evidence_text.contains("No such file") || full_evidence_text.contains("not found")
        );
        assert!(full_evidence_text.contains(&redacted_missing_evidence));
        assert!(!full_evidence_text.contains("status-fixture-secret"));
        assert_eq!(
            full_diagnosis["root_cause"]["details"]["source_error"]["details"]["context"],
            source_error["details"]["context"]
        );
        assert!(full_evidence_text.contains(
            source_error["details"]["context"]
                .as_str()
                .expect("full source context")
        ));
        let summary_message = record.metadata["pre_execution_failure"]["message"]
            .as_str()
            .expect("bounded durable failure summary");
        assert!(summary_message.chars().count() <= 512);
        assert_eq!(compact_diagnosis["root_cause"]["message"], summary_message);
        assert_eq!(full_diagnosis["root_cause"]["message"], summary_message);
        assert_eq!(status_output["blocker"]["message"], summary_message);
        for output in [
            serde_json::to_string(&record).expect("record JSON"),
            serde_json::to_string(&aggregate).expect("aggregate JSON"),
            serde_json::to_string(&compact_diagnosis).expect("compact diagnosis JSON"),
            serde_json::to_string(&full_diagnosis).expect("full diagnosis JSON"),
            full_evidence_text,
            serde_json::to_string(&status_output).expect("status JSON"),
        ] {
            assert!(!output.contains("status-fixture-secret"));
        }
        let status_bytes = serde_json::to_vec(&status_output)
            .expect("serialize default status")
            .len();
        let full_diagnosis_bytes = serde_json::to_vec(&full_diagnosis)
            .expect("serialize full diagnosis")
            .len();
        let full_evidence_bytes = serde_json::to_vec(&full_evidence)
            .expect("serialize full evidence")
            .len();
        assert!(status_bytes <= 16 * 1024, "status_bytes={status_bytes}");
        eprintln!(
            "long-context diagnostic output bytes: status={status_bytes}, full_diagnosis={full_diagnosis_bytes}, full_evidence={full_evidence_bytes}"
        );
        assert!(!serde_json::to_string(&(record, aggregate))
            .expect("serialize durable evidence")
            .contains("status-fixture-secret"));
    });
}

use clap::Parser;
use homeboy::agents::agent_task_service::{
    AgentTaskCookAttemptDispatcher, DerivedCookBaselineCapability,
};
use homeboy::core::{Error, Result};
use homeboy_lab_contract::lab::transport_failure::{
    preacceptance_transport_error, LabJobAcceptanceDisposition, LabTransportOperation,
};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Barrier;

use crate::cli_surface::{Cli, Commands};

use super::super::AgentTaskCommand;

/// The tests below drive the store-rooted entry points. Resolving the store
/// once here keeps the ambient lookup in one place and lets the ambient
/// wrappers be deleted (#7505).
fn test_lifecycle_store() -> homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore {
    homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
        .expect("lifecycle store")
}

#[test]
fn canonical_status_refs_hydrate_through_the_agent_task_resolver() {
    with_isolated_home(|_| {
        let run_id = "bounded-status-ref";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("submitted");
        let evidence = AgentTaskEvidenceRef {
            kind: "status".to_string(),
            uri: format!("homeboy://agent-task/run/{run_id}/status"),
            label: None,
        };
        let hydrated = homeboy::agents::agent_task_service::hydrate_evidence_ref(
            run_id, &evidence, None, None, None,
        );

        assert_eq!(hydrated.status, "ok");
        assert_eq!(hydrated.content["run"], run_id);
    });
}

/// #13144: an intentional-no-change Cook that finalized an existing immutable
/// candidate behind two green deterministic gates and opened a PR reports one
/// coherent finalized status in the compact, full and machine-readable
/// projections, whether read by attempt or by Cook.
#[test]
fn finalized_existing_candidate_status_reads_one_durable_scope() {
    with_isolated_home(|_| {
        let cook_id = "cook-13144-existing-candidate";
        let run_id = "cook-13144-existing-candidate-attempt-1";
        let pr_url = "https://github.com/Automattic/static-site-importer/pull/1227";
        let plan = test_plan();
        let store = test_lifecycle_store();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("Cook attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(&store, cook_id, 1, run_id)
            .expect("Cook index attempt");
        let aggregate = AgentTaskAggregate {
            schema: "homeboy/agent-task-aggregate/v1".to_string(),
            plan_id: plan.plan_id.clone(),
            totals: Default::default(),
            outcomes: vec![AgentTaskOutcome {
                task_id: "task-a".to_string(),
                status: AgentTaskOutcomeStatus::Succeeded,
                summary: Some("existing candidate already satisfies the task".to_string()),
                outputs: json!({
                    "provider_run_result": { "intentional_no_change": {
                        "schema": "homeboy/agent-task-intentional-no-change/v1",
                        "verdict": "already_satisfied",
                        "inspected_revision": "candidate",
                        "source_evidence": ["fixture"]
                    }}
                }),
                ..Default::default()
            }],
            events: Vec::new(),
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: Default::default(),
        };
        agent_task_lifecycle::record_run_aggregate(run_id, &plan, &aggregate)
            .expect("provider aggregate");
        // The existing candidate is verified without a new patch: the
        // promotion proves it behind two green deterministic gates.
        agent_task_lifecycle::record_promotion(
            run_id,
            json!({
                "schema": "homeboy/agent-task-promotion-report/v1",
                "status": "verified_no_changes",
                "task_id": "task-a",
                "changed_files": ["lib.rs"],
                "deterministic_gates": [
                    {"id": "cargo-test", "command": ["cargo", "test"], "status": "succeeded"},
                    {"id": "cargo-clippy", "command": ["cargo", "clippy"], "status": "succeeded"}
                ]
            }),
        )
        .expect("verified existing candidate");
        agent_task_lifecycle::record_cook_finalization_in_store(
            &store,
            run_id,
            json!({"status": "review_ready", "pr_number": 1227, "pr_url": pr_url}),
        )
        .expect("finalized PR");

        let read = |requested: &str, full: bool, exact: bool| {
            let (value, exit) = status(StatusArgs {
                run_id: requested.to_string(),
                full,
                exact,
                strict_subject_exit: true,
                interval: "5s".to_string(),
                timeout: "30m".to_string(),
                ..Default::default()
            })
            .expect("status");
            assert_eq!(exit, 0, "{value}");
            value
        };
        // Cook-wide selection resolves the Cook to the finalized attempt.
        let selection = homeboy::agents::agent_task_lifecycle::resolve_cook_reader_target_in_store(
            &store, cook_id,
        )
        .expect("Cook-wide selection")
        .selection
        .expect("Cook index selection");
        assert_eq!(selection.run_id, run_id);
        assert!(!selection.incomplete);

        for (requested, exact) in [(run_id, true), (run_id, false), (cook_id, false)] {
            for full in [false, true] {
                // The machine-readable (`--output json`) projection.
                let value = read(requested, full, exact);
                assert_eq!(value["schema"], "homeboy/control-plane-run/v1");
                assert_eq!(value["run"], run_id, "{value}");
                assert_eq!(value["state"], "succeeded", "{value}");
                assert!(value["blocker"].is_null(), "{value}");
                assert!(value.get("reason").is_none(), "{value}");
                assert_eq!(value["recovery"]["step"], "none", "{value}");
                assert_eq!(value["candidate"]["id"], "task-a", "{value}");
                assert_eq!(value["candidate"]["state"], "verified_no_changes");
                assert_eq!(
                    value["gates"],
                    json!([
                        {"id": "cargo-test", "state": "succeeded"},
                        {"id": "cargo-clippy", "state": "succeeded"}
                    ]),
                    "{value}"
                );
                assert_eq!(
                    value["publication"],
                    json!({"id": pr_url, "state": "review_ready"}),
                    "{value}"
                );
                let next = format!("review the published PR: {pr_url}");
                if full {
                    let available = value["action_eligibility"]["actions"]
                        .as_array()
                        .expect("eligibility")
                        .iter()
                        .filter(|action| action["availability"] == "available")
                        .count();
                    assert_eq!(available, 0, "{value}");
                } else {
                    assert_eq!(value["next_action"]["command"], next.as_str());
                    assert_eq!(value["action_eligibility"]["available_action_count"], 0);
                }

                // The compact human projection reads the same durable scope.
                let summary = crate::commands::agent_task_summary::render_agent_task_summary(
                    crate::commands::agent_task_summary::AgentTaskSummaryKind::Status,
                    &value,
                )
                .expect("status renders");
                for line in [
                    "Agent task succeeded\n".to_string(),
                    "Candidate: verified_no_changes\n".to_string(),
                    "Gates: succeeded, succeeded\n".to_string(),
                    "Publication: review_ready\n".to_string(),
                    format!("PR: {pr_url}\n"),
                    format!("Next: {next}\n"),
                ] {
                    assert!(summary.contains(&line), "{summary}");
                }
                for contradiction in [
                    "Blocker:",
                    "Reason:",
                    "Retry:",
                    "not_run",
                    "not_requested",
                    "pending",
                    "diagnose",
                    "recover",
                ] {
                    assert!(!summary.contains(contradiction), "{summary}");
                }
            }
        }

        // The review read model agrees: gates passed, PR finalization completed.
        let review = homeboy::agents::orchestration::review_from_current_environment(
            run_id,
            &Default::default(),
        )
        .expect("review");
        let states = &review.evidence["execution_states"];
        assert_eq!(states["gate"]["state"], "passed", "{states}");
        assert_eq!(states["promotion"]["state"], "verified_no_changes");
        assert_eq!(
            states["finalization"],
            json!({"state": "completed", "finalized": true})
        );
        assert_eq!(states["publication"]["id"], pr_url);
        assert_eq!(review.evidence["canonical_candidate"]["state"], "finalized");
    });
}

#[test]
fn status_returns_control_plane_run_for_a_cancelled_retry() {
    with_isolated_home(|_| {
        let cook_id = "status-scope-cook";
        let source_run_id = "status-scope-attempt-1";
        let retry_run_id = "status-scope-attempt-2";
        let plan = test_plan();
        let task_id = plan.tasks[0].task_id.clone();
        let artifact_dir = tempfile::tempdir().expect("artifact directory");
        let patch = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+new\n";
        let patch_path = artifact_dir.path().join("candidate.patch");
        std::fs::write(&patch_path, patch).expect("candidate patch");

        agent_task_lifecycle::submit_plan(&plan, Some(source_run_id)).expect("source attempt");
        agent_task_lifecycle::submit_plan(&plan, Some(retry_run_id)).expect("retry attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            source_run_id,
        )
        .expect("source Cook identity");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            2,
            retry_run_id,
        )
        .expect("retry Cook identity");
        let artifact = AgentTaskArtifact {
            id: "historical-patch".to_string(),
            kind: "patch".to_string(),
            path: Some(patch_path.display().to_string()),
            size_bytes: Some(patch.len() as u64),
            sha256: Some(format!("{:x}", Sha256::digest(patch.as_bytes()))),
            metadata: json!({
                "task_id": task_id,
                "run_id": source_run_id,
                "producer_attempt": 1,
                "base_ref": "main",
                "provider_backend": "fixture",
                "repository_identity": "fixture",
                "workspace_identity": "fixture",
            }),
            ..Default::default()
        };
        let aggregate = AgentTaskAggregate {
            schema: "homeboy/agent-task-aggregate/v1".to_string(),
            plan_id: plan.plan_id.clone(),
            totals: Default::default(),
            outcomes: vec![AgentTaskOutcome {
                task_id: task_id.clone(),
                status: AgentTaskOutcomeStatus::Succeeded,
                summary: Some("historical patch".to_string()),
                artifacts: vec![artifact.clone()],
                ..Default::default()
            }],
            events: Vec::new(),
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: Default::default(),
        };
        agent_task_lifecycle::record_run_aggregate(source_run_id, &plan, &aggregate)
            .expect("source aggregate");
        let mut hash = Sha256::new();
        hash.update(source_run_id.as_bytes());
        hash.update([0]);
        hash.update(task_id.as_bytes());
        hash.update([0]);
        hash.update(b"historical-patch");
        let artifact_id = format!("agent-task-{:x}", hash.finalize());
        homeboy::core::observation::ObservationStore::open_initialized()
            .expect("observation store")
            .record_verified_artifact_with_id(
                source_run_id,
                "patch",
                &patch_path,
                &artifact_id,
                Some(patch.len() as i64),
                Some(&format!("{:x}", Sha256::digest(patch.as_bytes()))),
                json!({"agent_task":{"task_id":task_id,"logical_artifact_id":"historical-patch"}}),
            )
            .expect("controller artifact");
        homeboy::agents::agent_task_lifecycle::reconcile_terminal_artifact_projection(
            source_run_id,
        )
        .expect("controller projection");
        agent_task_lifecycle::record_cook_finalization_in_store(
            &test_lifecycle_store(),
            source_run_id,
            json!({"status":"review_ready","pr_url":"https://example.test/pull/12971"}),
        )
        .expect("historical finalization");
        agent_task_lifecycle::rewrite_record_for_test(retry_run_id, |record| {
            record.set_state_for_test(RunExecutionState::Cancelled);
        })
        .expect("cancel retry");

        let status_args = || StatusArgs {
            summary: false,
            json: false,
            run_id: retry_run_id.to_string(),
            batch: None,
            more_run_ids: Vec::new(),
            all: false,
            full: false,
            exact: true,
            strict_subject_exit: false,
            watch: false,
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
        };
        let value = status(status_args()).expect("canonical status").0;
        assert_eq!(value["schema"], "homeboy/control-plane-run/v1");
        assert_eq!(value["run"], retry_run_id);
        assert_eq!(value["state"], "cancelled");
        assert!(value.get("status_scope").is_none());
        assert!(value.get("control_plane_run").is_none());
    });
}

#[test]
fn status_returns_control_plane_run_when_cook_selection_is_bounded() {
    with_isolated_home(|_| {
        let cook_id = "status-scope-degraded-cook";
        let plan = test_plan();
        let run_ids = (1..=65)
            .map(|attempt| format!("status-scope-degraded-{attempt}"))
            .collect::<Vec<_>>();
        for (index, run_id) in run_ids.iter().enumerate() {
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("Cook attempt");
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                (index + 1) as u32,
                run_id,
            )
            .expect("Cook index attempt");
        }
        let retry_run_id = run_ids.last().expect("latest attempt");
        agent_task_lifecycle::rewrite_record_for_test(retry_run_id, |record| {
            record.set_state_for_test(RunExecutionState::Cancelled);
        })
        .expect("cancel retry");

        let value = status(StatusArgs {
            run_id: retry_run_id.clone(),
            exact: true,
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
            ..Default::default()
        })
        .expect("canonical status")
        .0;
        assert_eq!(value["schema"], "homeboy/control-plane-run/v1");
        assert_eq!(value["run"], retry_run_id.as_str());
        assert_eq!(value["state"], "cancelled");
        assert!(value.get("status_scope").is_none());
    });
}

#[test]
fn status_omits_scope_for_an_ordinary_non_cook_attempt() {
    with_isolated_home(|_| {
        let run_id = "ordinary-status-attempt";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("submitted");

        let (value, _) = status(StatusArgs {
            run_id: run_id.to_string(),
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
            ..Default::default()
        })
        .expect("status");

        assert_eq!(value["schema"], "homeboy/control-plane-run/v1");
        assert_eq!(value["run"], run_id);
        assert_eq!(value["state"], "queued");
        assert!(value.get("status_scope").is_none());
    });
}

#[test]
fn actual_status_command_renders_an_unpromoted_recoverable_candidate() {
    with_isolated_home(|_| {
        let run_id = "agent-task-17390-attempt-1";
        let plan = test_plan();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
        let aggregate = AgentTaskAggregate {
            schema: "homeboy/agent-task-aggregate/v1".to_string(),
            plan_id: plan.plan_id.clone(),
            totals: Default::default(),
            outcomes: vec![AgentTaskOutcome {
                task_id: "candidate-task".to_string(),
                status: AgentTaskOutcomeStatus::CandidateRecoverable,
                artifacts: vec![AgentTaskArtifact {
                    id: "patch".to_string(),
                    kind: "patch".to_string(),
                    path: Some("/durable/artifacts/patch.diff".to_string()),
                    size_bytes: Some(17_000),
                    sha256: Some("a".repeat(64)),
                    url: Some(format!("homeboy://agent-task/run/{run_id}/artifacts#patch")),
                    metadata: json!({
                        "executor_artifact_finalized": true,
                        "changed_files": ["src/lib.rs"],
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            events: Vec::new(),
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: Default::default(),
        };
        agent_task_lifecycle::record_run_aggregate(run_id, &plan, &aggregate)
            .expect("persist recoverable aggregate");

        // The observation store has no copy of this lifecycle-owned patch.
        // The public runs command must still return it for a Cook attempt id.
        let cli = crate::cli_surface::Cli::try_parse_from([
            "homeboy",
            "runs",
            "artifacts",
            run_id,
            "--full",
        ])
        .expect("parse runs artifacts");
        let crate::cli_surface::Commands::Runs(args) = cli.command else {
            panic!("runs command");
        };
        let (output, code) = crate::commands::runs::run(args).expect("runs artifacts");
        let output = serde_json::to_value(output).expect("artifact payload");
        assert_eq!(code, 0);
        assert_eq!(output["source"], "agent_task_lifecycle");
        assert!(output["artifacts"]
            .as_array()
            .expect("lifecycle artifacts")
            .iter()
            .any(|artifact| artifact["id"] == "patch"));

        let (value, exit_code) = status(StatusArgs {
            run_id: run_id.to_string(),
            full: true,
            exact: true,
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
            ..Default::default()
        })
        .expect("actual status command");
        let rendered = crate::commands::agent_task_summary::render_agent_task_summary(
            crate::commands::agent_task_summary::AgentTaskSummaryKind::Status,
            &value,
        )
        .expect("actual status payload renders");

        // An aggregate whose outcomes are all recoverable candidates derives
        // `candidate_recoverable` (the scheduler rule, #15718).
        assert_eq!(exit_code, 0);
        assert_eq!(value["state"], "candidate_recoverable");
        assert_eq!(value["candidate"]["state"], "patch_available");
        assert!(value.get("durable_candidate").is_none());
        assert!(
            rendered.contains("Agent task candidate_recoverable\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Candidate: patch_available"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Artifacts: homeboy runs artifact list --human "),
            "{rendered}"
        );

        let report = json!({
            "schema": "homeboy/agent-task-cook/v1",
            "cook_id": "cook-unpromoted-recoverable-candidate",
            "latest_run_id": run_id,
            "status": "candidate_recoverable",
            "attempts": [{
                "attempt": 1,
                "run_id": run_id,
                "run_state": "candidate_recoverable",
            }],
            "selected_candidate": {
                "run_id": run_id,
                "selected_task_id": "candidate-task",
                "selected_candidate_sha": "patch",
            },
        });
        let compact = super::super::status::compact_cook_report(report.clone(), false);
        let full = super::super::status::compact_cook_report(report, true);
        let render_cook = |payload: &Value| {
            crate::commands::agent_task_summary::render_agent_task_summary(
                crate::commands::agent_task_summary::AgentTaskSummaryKind::Cook,
                payload,
            )
            .expect("Cook payload renders")
        };
        for summary in [render_cook(&compact), render_cook(&full)] {
            assert!(
                summary.contains("Candidate state: patch_available"),
                "{summary}"
            );
            assert!(
                summary.contains("Patch candidates: 1 non-empty / 0 empty"),
                "{summary}"
            );
            assert!(
                summary.contains("Retained candidate: task candidate-task, artifact patch"),
                "{summary}"
            );
        }
        assert_eq!(compact["durable_candidate"]["artifact_count"], 1);
        let shipped_full = super::super::status::bounded_full_operation_report(full, "cook");
        let shipped_summary = render_cook(&shipped_full);
        assert!(
            shipped_summary.contains("Candidate state: patch_available"),
            "{shipped_summary}"
        );
        assert!(
            shipped_summary.contains("Retained candidate: task candidate-task, artifact patch"),
            "{shipped_summary}"
        );
        assert!(
            shipped_summary.contains("Tasks attempted: 1"),
            "{shipped_summary}"
        );
    });
}

#[test]
fn canonical_status_omits_unrelated_high_cardinality_cleanup_inventory() {
    with_isolated_home(|_| {
        let run_id = "status-scoped-cleanup";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("submitted");
        let worktrees = (0..10_000)
            .map(|index| format!("/workspace/unrelated-{index}"))
            .collect::<Vec<_>>();
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["automatic_artifact_retention"] = json!({
                "status": "completed",
                "worktree_count": worktrees.len(),
                "worktrees": worktrees,
            });
        })
        .expect("persist unrelated cleanup inventory");

        let (value, _) = status(StatusArgs {
            run_id: run_id.to_string(),
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
            ..Default::default()
        })
        .expect("canonical status");

        assert_eq!(value["run"], run_id);
        assert!(!value.to_string().contains("/workspace/unrelated-9999"));
        assert!(value.to_string().len() < 16 * 1024);

        // The inventory exceeds the run-metadata cap, so the row keeps a
        // content-addressed reference and the full list stays resolvable.
        let persisted = agent_task_lifecycle::reconcile_status(run_id).expect("persisted record");
        let retention =
            homeboy::core::observation::store::metadata_payloads::resolve_metadata_payload(
                &persisted.metadata["automatic_artifact_retention"],
                &homeboy::core::paths::artifact_root().expect("artifact root"),
            )
            .expect("resolve retention inventory");
        assert_eq!(
            retention["worktrees"].as_array().map(Vec::len),
            Some(10_000)
        );
    });
}

#[derive(Debug)]
struct RecoverableRunnerDispatcher {
    unavailable: AtomicBool,
}

#[derive(Debug, Default)]
struct CountingCookDispatcher {
    prepared: AtomicUsize,
    dispatched: AtomicUsize,
}

static RETRY_RUN_DISPATCHES: AtomicUsize = AtomicUsize::new(0);

fn filesystem_snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn collect(root: &Path, path: &Path, entries: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(path).expect("read snapshot directory") {
            let entry = entry.expect("snapshot entry");
            let path = entry.path();
            if path.is_dir() {
                collect(root, &path, entries);
            } else {
                entries.push((
                    path.strip_prefix(root)
                        .expect("snapshot path under root")
                        .display()
                        .to_string(),
                    std::fs::read(path).expect("snapshot file bytes"),
                ));
            }
        }
    }

    let mut entries = Vec::new();
    if root.exists() {
        collect(root, root, &mut entries);
    }
    entries.sort();
    entries
}

#[derive(Debug)]
struct RetryRunDispatcher;

impl AgentTaskCookAttemptDispatcher for RetryRunDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        Ok(json!({ "kind": "retry-run-dispatcher" }))
    }

    fn prepare_for_cook(&self) -> Result<()> {
        Ok(())
    }

    fn dispatch_attempt(
        &self,
        _plan: AgentTaskPlan,
        _run_id: &str,
        _derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        RETRY_RUN_DISPATCHES.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl AgentTaskCookAttemptDispatcher for CountingCookDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        Ok(json!({ "kind": "counting-cook-dispatcher" }))
    }

    fn prepare_for_cook(&self) -> Result<()> {
        self.prepared.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn dispatch_attempt(
        &self,
        _plan: AgentTaskPlan,
        _run_id: &str,
        _derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        self.dispatched.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Clone, Default)]
struct CountingCookExecutor {
    executions: Arc<AtomicUsize>,
    patch_path: Option<String>,
}

impl AgentTaskExecutorAdapter for CountingCookExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        self.executions.fetch_add(1, Ordering::SeqCst);
        if let Some(patch) = &self.patch_path {
            let root = request
                .workspace
                .root
                .as_deref()
                .expect("candidate workspace");
            assert!(Command::new("git")
                .args(["apply", patch])
                .current_dir(root)
                .status()
                .unwrap()
                .success());
        }
        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::Succeeded,
            summary: Some("unexpected execution".to_string()),
            artifacts: self
                .patch_path
                .as_ref()
                .map(|path| {
                    vec![AgentTaskArtifact {
                        id: "candidate".to_string(),
                        kind: "patch".to_string(),
                        path: Some(path.clone()),
                        ..Default::default()
                    }]
                })
                .unwrap_or_default(),
            ..Default::default()
        }
    }
}

fn cook_args_from_cli(args: Vec<String>) -> AgentTaskCookArgs {
    let cli = Cli::parse_from(args);
    let Commands::AgentTask(agent_task) = cli.command else {
        panic!("agent-task command");
    };
    let AgentTaskCommand::Cook(cook) = agent_task.command else {
        panic!("cook command");
    };
    *cook
}

#[test]
fn invalid_cook_sources_stop_before_worktree_provider_runner_executor_or_budget() {
    with_temp_home(|| {
        let destination = tempfile::tempdir()
            .expect("destination parent")
            .path()
            .join("missing");
        let cases = [
            (
                vec!["--goal", "Frame the work", "--task", "Do the work"],
                "--goal and --task conflict",
            ),
            (
                vec!["--task", "First task", "--task", "Second task"],
                "repeated --task",
            ),
            (vec!["--tasks", r#"["Wave task"]"#], "--tasks JSON"),
        ];

        for (index, (source, diagnostic)) in cases.into_iter().enumerate() {
            let run_id = format!("invalid-cook-source-{index}");
            let mut command = vec![
                "homeboy".to_string(),
                "agent-task".to_string(),
                "cook".to_string(),
            ];
            command.extend(source.into_iter().map(str::to_string));
            command.extend([
                "--to-worktree".to_string(),
                destination.display().to_string(),
                "--backend".to_string(),
                "unconfigured-provider".to_string(),
                "--run-id".to_string(),
                run_id.clone(),
                "--no-finalize".to_string(),
            ]);
            let executor = Arc::new(CountingCookExecutor::default());
            let dispatcher = Arc::new(CountingCookDispatcher::default());

            let error = run_cook(
                cook_args_from_cli(command),
                CookEntryContext {
                    executor: executor.clone(),
                    attempt_dispatcher: Some(dispatcher.clone()),
                    progress: None,
                    provenance: None,
                },
            )
            .expect_err(diagnostic);

            assert!(error.message.contains(diagnostic), "{error}");
            assert!(
                error.details["tried"].as_array().is_some_and(|hints| hints
                    .iter()
                    .any(|hint| hint
                        .as_str()
                        .is_some_and(|hint| hint.contains("homeboy agent-task cook")))),
                "diagnostic must include a complete replacement command: {error}"
            );
            assert!(
                !destination.exists(),
                "invalid source must not materialize a worktree"
            );
            assert_eq!(dispatcher.prepared.load(Ordering::SeqCst), 0);
            assert_eq!(dispatcher.dispatched.load(Ordering::SeqCst), 0);
            assert_eq!(executor.executions.load(Ordering::SeqCst), 0);
            assert!(
                lifecycle_status(&run_id).is_err(),
                "invalid source must not create a lifecycle record or consume budget"
            );
        }
    });
}

#[test]
fn goal_and_prompt_remain_a_valid_single_source_cook_shape() {
    let args = cook_args_from_cli(vec![
        "homeboy".to_string(),
        "agent-task".to_string(),
        "cook".to_string(),
        "--goal".to_string(),
        "Frame the outcome".to_string(),
        "--prompt".to_string(),
        "Implement the outcome".to_string(),
        "--to-worktree".to_string(),
        "sample-plugin@fix-issue".to_string(),
        "--backend".to_string(),
        "fixture".to_string(),
        "--no-finalize".to_string(),
    ]);

    validate_cook_admission(&mut args.clone(), None)
        .expect("goal plus prompt is one valid Cook source");
}

#[test]
fn cook_preflight_scans_at_file_content_not_its_absolute_source_path() {
    let file = tempfile::NamedTempFile::new().expect("prompt file");
    std::fs::write(file.path(), "Implement the outcome.\n").expect("write prompt");
    let args = cook_args_from_cli(vec![
        "homeboy".to_string(),
        "agent-task".to_string(),
        "cook".to_string(),
        "--prompt".to_string(),
        format!("@{}", file.path().display()),
        "--to-worktree".to_string(),
        "sample-plugin@fix-issue".to_string(),
        "--backend".to_string(),
        "fixture".to_string(),
        "--no-finalize".to_string(),
    ]);

    validate_cook_admission(&mut args.clone(), None)
        .expect("absolute @file source is not provider evidence");

    std::fs::write(file.path(), "Read /private/evidence.json before editing.\n")
        .expect("rewrite prompt");
    let error = validate_cook_admission(&mut args.clone(), None)
        .expect_err("absolute path in prompt content is evidence");
    assert_eq!(error.details["field"], "prompt");
    assert!(error.message.contains("undeclared absolute evidence path"));
}

#[test]
fn cook_preflight_rejects_contradictory_retry_budget_with_corrected_command() {
    let args = cook_args_from_cli(vec![
        "homeboy".to_string(),
        "agent-task".to_string(),
        "cook".to_string(),
        "--prompt".to_string(),
        "Implement the outcome".to_string(),
        "--to-worktree".to_string(),
        "sample-plugin@fix-issue".to_string(),
        "--backend".to_string(),
        "fixture".to_string(),
        "--no-finalize".to_string(),
        "--max-attempts".to_string(),
        "2".to_string(),
        "--max-provider-executions".to_string(),
        "1".to_string(),
    ]);

    let error = validate_cook_admission(&mut args.clone(), None)
        .expect_err("unfunded retry intent fails preflight");
    assert_eq!(error.details["field"], "max-provider-executions");
    assert!(
        error
            .message
            .contains("--max-attempts 2 --max-provider-executions 2 --max-same-provider-retries 1"),
        "{error}"
    );
}

#[test]
fn cook_preflight_rejects_execution_caps_that_remove_configured_rotations() {
    with_isolated_home(|_| {
        let mut config = homeboy::core::defaults::load_config();
        config.agent_task.rotation = Some(
            serde_json::to_value(
                homeboy::agents::agent_task_scheduler::AgentTaskProviderRotationPolicy {
                    entries: vec![
                        homeboy::agents::agent_task_scheduler::AgentTaskProviderRotationEntry {
                            model: Some("fallback-one".to_string()),
                            ..Default::default()
                        },
                        homeboy::agents::agent_task_scheduler::AgentTaskProviderRotationEntry {
                            model: Some("fallback-two".to_string()),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
            )
            .expect("serialize configured rotation"),
        );
        homeboy::core::defaults::save_config(&config).expect("save configured rotation");
        let args = cook_args_from_cli(vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
            "--prompt".to_string(),
            "Implement the outcome".to_string(),
            "--to-worktree".to_string(),
            "sample-plugin@fix-issue".to_string(),
            "--backend".to_string(),
            "fixture".to_string(),
            "--no-finalize".to_string(),
            "--max-attempts".to_string(),
            "1".to_string(),
            "--max-provider-executions".to_string(),
            "1".to_string(),
        ]);

        let error = validate_cook_admission(&mut args.clone(), None)
            .expect_err("an execution cap cannot remove configured fallbacks");
        assert_eq!(error.details["field"], "max-provider-executions");
        assert!(error.message.contains("--max-provider-executions 3"));
    });
}

impl AgentTaskCookAttemptDispatcher for RecoverableRunnerDispatcher {
    fn durable_recipe(&self) -> Result<Value> {
        Ok(json!({ "kind": "test-recoverable-runner" }))
    }

    fn prepare_for_cook(&self) -> Result<()> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(
                Error::internal_unexpected("fixture runner is unavailable").with_retryable(true)
            );
        }
        Ok(())
    }

    fn dispatch_attempt(
        &self,
        _plan: AgentTaskPlan,
        run_id: &str,
        _derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> Result<()> {
        agent_task_lifecycle::record_detached_lab_run(
            agent_task_lifecycle::DetachedLabRunRecord {
                run_id,
                runner_id: "fixture-lab",
                runner_job_id: "fixture-job",
                remote_workspace: "/runner/workspace",
                remote_command: &["homeboy".to_string(), "agent-task".to_string()],
            },
        )?;
        Ok(())
    }
}

fn recoverable_runner_cook_args(source: &std::path::Path) -> AgentTaskCookArgs {
    let args = vec![
        "homeboy".to_string(),
        "agent-task".to_string(),
        "cook".to_string(),
        "--prompt".to_string(),
        "exercise durable runner recovery".to_string(),
        "--cwd".to_string(),
        source.display().to_string(),
        "--to-worktree".to_string(),
        source.display().to_string(),
        "--repo".to_string(),
        "fixture".to_string(),
        "--backend".to_string(),
        "fixture".to_string(),
        "--run-id".to_string(),
        "cook-cli-preflight-recovery".to_string(),
        "--verify".to_string(),
        "true".to_string(),
        "--no-finalize".to_string(),
    ];
    let cli = Cli::parse_from(args);
    let Commands::AgentTask(agent_task) = cli.command else {
        panic!("agent-task command");
    };
    let AgentTaskCommand::Cook(cook) = agent_task.command else {
        panic!("cook command");
    };
    *cook
}

fn recoverable_runner_worktree() -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::tempdir().expect("fixture root");
    let bare_remote_path = root.path().join("origin.git");
    let primary = root.path().join("primary");
    let source = root.path().join("worktree");
    std::fs::create_dir(&primary).expect("create primary checkout");
    let initialized = Command::new("git")
        .args(["init", "--bare"])
        .arg(&bare_remote_path)
        .status()
        .expect("create fixture remote");
    assert!(initialized.success());
    init_runtime_component_checkout(&primary);
    let remote_added = Command::new("git")
        .args([
            "remote",
            "add",
            "origin",
            bare_remote_path.to_str().expect("fixture remote path"),
        ])
        .current_dir(&primary)
        .status()
        .expect("configure fixture remote");
    assert!(remote_added.success());
    let pushed = Command::new("git")
        .args(["push", "-u", "origin", "main"])
        .current_dir(&primary)
        .status()
        .expect("push fixture main");
    assert!(pushed.success());
    let worktree = Command::new("git")
        .args(["worktree", "add", "-b", "fixture-recovery"])
        .arg(&source)
        .current_dir(&primary)
        .status()
        .expect("create fixture worktree");
    assert!(worktree.success());
    // Cook's destination-identity check (#14728 era) requires the checkout's
    // `origin` remote to canonicalize to the same identity as the registered
    // component's `remote_url`, and a canonical identity needs a
    // `host/owner/repo`-shaped URL, which a bare local filesystem path is
    // not. Real git operations above needed the actual bare-repo path to
    // push and add a worktree; once that is done, `origin` is repointed to
    // the same GitHub-shaped URL the component registers below. Worktrees
    // share the primary checkout's `.git/config`, so this is visible from
    // `source` too.
    let fixture_remote_url = "https://github.com/example/fixture.git";
    let remote_repointed = Command::new("git")
        .args(["remote", "set-url", "origin", fixture_remote_url])
        .current_dir(&primary)
        .status()
        .expect("repoint fixture remote to its canonical identity");
    assert!(remote_repointed.success());
    homeboy::core::component::write_standalone_component_config(
        &homeboy::core::component::Component {
            id: "fixture".to_string(),
            local_path: primary.display().to_string(),
            remote_url: Some(fixture_remote_url.to_string()),
            ..Default::default()
        },
    )
    .expect("register fixture primary");
    (root, source)
}

#[test]
fn cook_runner_preflight_failure_is_visible_through_public_commands() {
    with_temp_home(|| {
        let (_root, source) = recoverable_runner_worktree();
        let dispatcher = Arc::new(RecoverableRunnerDispatcher {
            unavailable: AtomicBool::new(true),
        });

        let (failed, exit_code) = run_cook(
            recoverable_runner_cook_args(&source),
            CookEntryContext {
                executor: Arc::new(CapturingExecutor::default()),
                attempt_dispatcher: Some(dispatcher.clone()),
                progress: None,
                provenance: None,
            },
        )
        .expect("runner preflight failure is durably reported");
        assert_eq!(exit_code, 1);
        assert_eq!(failed["status"], "pre_execution_failure");
        let (status_value, status_exit) = status(StatusArgs {
            run_id: "cook-cli-preflight-recovery".to_string(),
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
            ..Default::default()
        })
        .expect("cook status resolves through its public alias");
        assert_eq!(status_exit, 0);
        assert_eq!(status_value["state"], "failed");
    });
}

#[test]
fn recover_corrects_pre_provider_gates_and_reserves_one_successor() {
    for block_capacity in [false, true] {
        assert_cook_rearm_queue_ownership(block_capacity);
    }
}

fn assert_cook_rearm_queue_ownership(block_capacity: bool) {
    with_isolated_home(|home| {
        // This fixture verifies retry ownership and exactly-once execution.
        // Own the fixture's capacity policy instead of depending on the host's
        // free space. The blocked case below explicitly enables a failing guard.
        let config_path = home.path().join(".config/homeboy/homeboy.json");
        std::fs::create_dir_all(config_path.parent().expect("config parent"))
            .expect("config directory");
        std::fs::write(
            config_path,
            r#"{"retention":{"reconstructable_artifact_reserve_bytes":0}}"#,
        )
        .expect("fixture workspace reserve");
        homeboy::core::defaults::reset_config_cache_for_test();
        let cook_id = "cook-readiness-rearm";
        let source_run_id = "cook-readiness-rearm-attempt-1";
        let (root, source) = recoverable_runner_worktree();
        // `recoverable_runner_worktree` repoints `origin` to a github.com-shaped
        // URL for a destination-identity check that only applies to the CLI's
        // `--repo`-driven provisioning path (`validate_pending_cook_repository_identity`
        // is a no-op since 77cd349952, and `cook_repository_identity_component_id`
        // only matters when a plan carries `cook_repository_identity` metadata,
        // which this explicit-cwd plan never sets). This test drives Cook
        // directly through `CookRequest`, not the CLI's `--repo` resolution, so
        // it does not need the github.com-shaped identity, but it does need
        // `origin` to actually resolve: both preflight and promotion each run a
        // real `git ls-remote`/`fetch origin` to validate the declared `main`
        // base, and a github.com-shaped URL would send that at real GitHub
        // instead of this fixture. Point `origin` back at the fixture's own
        // bare repo so those git operations stay local and hermetic.
        let bare_remote_path = root.path().join("origin.git");
        let repointed = Command::new("git")
            .args(["remote", "set-url", "origin"])
            .arg(&bare_remote_path)
            .current_dir(&source)
            .status()
            .expect("repoint fixture remote to the local bare repo");
        assert!(repointed.success());
        let patch = root.path().join("candidate.patch");
        std::fs::write(
            &patch,
            "diff --git a/plugin.php b/plugin.php\nindex 5ed90c8..70525e4 100644\n--- a/plugin.php\n+++ b/plugin.php\n@@ -1 +1,2 @@\n <?php\n+// recovered readiness retry\n",
        )
        .expect("write candidate patch");
        let mut source_plan = AgentTaskPlan::new(
            "cook-readiness-rearm-plan",
            vec![serde_json::from_value(json!({
                "task_id": "provider",
                "executor": { "backend": "fixture", "model": "fixture-model" },
                "instructions": "retry readiness"
            }))
            .expect("provider task")],
        );
        source_plan.tasks[0].workspace.root = Some(source.display().to_string());
        source_plan.tasks[0].metadata = json!({
            "worktree_provision": { "kind": "explicit_cwd" }
        });
        let options = homeboy::agents::agent_task_service::CookRequest {
            identity: homeboy::agents::agent_task_service::CookIdentity {
                cook_id: cook_id.to_string(),
                initial_run_id: source_run_id.to_string(),
                initial_plan: source_plan.clone(),
            },
            workspace: homeboy::agents::agent_task_service::CookWorkspace {
                to_worktree: source.display().to_string(),
                source_worktree_path: Some(source),
                task_base_sha: None,
                source_refs: Vec::new(),
            },
            provider_transport: homeboy::agents::agent_task_service::CookProviderTransport {
                provider_invocation: None,
                attempt_dispatcher: None,
            },
            gates: homeboy::agents::agent_task_gate::VerifyGateOptions {
                verify: vec!["homeboy review test fixture".to_string()],
                ..Default::default()
            },
            retry_policy: homeboy::agents::agent_task_service::CookRetryPolicy { max_attempts: 2 },
            finalization: homeboy::agents::agent_task_service::CookFinalization {
                publish_mode: Default::default(),
                publish_incomplete_draft: false,
                no_finalize: true,
                draft_pr: false,
                base: "main".to_string(),
                head: None,
                title: "Readiness rearm".to_string(),
                commit_message: "Readiness rearm".to_string(),
                protected_branches: Vec::new(),
            },
            harvest_context: homeboy::agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()
                .expect("harvest context"),
        };
        homeboy::agents::agent_task_service::persist_initial_recipe(&options)
            .expect("persist Cook recipe");
        agent_task_lifecycle::submit_plan(&source_plan, Some(source_run_id))
            .expect("persist source attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            source_run_id,
        )
        .expect("bind source attempt to Cook");
        agent_task_lifecycle::record_pre_execution_failure(
            source_run_id,
            &source_plan,
            "gate_toolchain_preflight",
            &Error::internal_unexpected("Declare a gate that runs from the repository itself"),
        )
        .expect("persist retryable readiness failure");
        assert_eq!(
            agent_task_lifecycle::exact_record(source_run_id)
                .expect("source record")
                .provider_executions_consumed(),
            0
        );
        let (probe, probe_exit_code) = recover_preflight_probe(source_run_id);
        // A retryable pre-execution failure: recover names the retry step and
        // validates no continuation.
        assert_eq!(probe_exit_code, 0, "{probe:#}");
        assert_eq!(probe["status"], "pre_execution_failure");
        assert_eq!(
            probe["step"],
            json!({ "kind": "retry", "replaces_checkpoint": false })
        );
        assert!(probe["admission"].is_null(), "{probe:#}");
        let gate_file = root.path().join("corrected-gate.sh");
        std::fs::write(&gate_file, "true").expect("corrected gate file");
        let gate_spec = if block_capacity {
            vec!["--verify-file", gate_file.to_str().unwrap()]
        } else {
            vec!["--verify", "true"]
        };
        let mut argv = vec!["homeboy", cook_id];
        argv.extend(gate_spec);
        let args = RecoverCli::try_parse_from(argv.clone())
            .expect("public recover arguments")
            .args;
        let performer = FixtureCookRecoveryPerformer {
            executor: Arc::new(CountingCookExecutor::default()),
            ..Default::default()
        };
        argv.push("--preflight");
        let preflight = RecoverCli::try_parse_from(argv)
            .expect("correction preflight")
            .args;
        super::super::recover::recover_with(preflight, &performer)
            .expect("preflight validates correction without writing");
        assert_eq!(
            homeboy::agents::agent_task_service::load_recipe(cook_id)
                .unwrap()
                .gate_policy["verify"],
            json!(["homeboy review test fixture"])
        );
        let (recovered, continued_exit_code) =
            super::super::recover::recover_with(args, &performer)
                .expect("corrected recovery reserves a successor in the same Cook");
        let continued = recovered["result"].clone();
        let recipe =
            homeboy::agents::agent_task_service::load_recipe(cook_id).expect("corrected recipe");
        assert_eq!(recipe.gate_policy["verify"], json!(["true"]));

        assert_eq!(continued_exit_code, 0, "{continued:#}");
        let index =
            agent_task_lifecycle::cook_index(cook_id).expect("Cook index includes successor");
        let successor_run_id = index.latest_run_id;
        assert_ne!(successor_run_id, source_run_id, "{continued:#}");
        let successor = agent_task_lifecycle::exact_record(&successor_run_id)
            .expect("successor record is durable");
        assert_eq!(
            successor.state(),
            RunExecutionState::Queued,
            "{successor:#?}"
        );
        assert_eq!(successor.metadata["retry_of"], source_run_id);
        assert_eq!(successor.provider_executions_consumed(), 0);
        assert_eq!(recipe.attempts.len(), 2, "one Cook owns both attempts");
        // The successor is reserved through the control-plane Retry action, so
        // the source run carries an accepted retry action in its event log.
        homeboy::agents::orchestration::register();
        let events = homeboy::core::control_plane::events(
            &homeboy_control_plane_contract::RunId::new(source_run_id).expect("run id"),
            None,
        )
        .expect("source events");
        assert!(
            events.events.iter().any(|event| {
                event.kind == "action.accepted" && event.data["action"] == "retry"
            }),
            "Cook continuation must reserve its successor through the Retry action"
        );

        let executions = Arc::new(AtomicUsize::new(0));
        if block_capacity {
            // Reproduce a genuine admission failure after the queue has claimed
            // the successor, before its executor receives any work.
            std::fs::write(
                home.path().join(".config/homeboy/homeboy.json"),
                r#"{"retention":{"reconstructable_artifact_reserve_bytes":18446744073709551615}}"#,
            )
            .expect("constrained fixture capacity");
            homeboy::core::defaults::reset_config_cache_for_test();
            let exit_code = execute_retry_step_fixture(
                &successor_run_id,
                Arc::new(CountingCookExecutor {
                    executions: Arc::clone(&executions),
                    patch_path: Some(patch.display().to_string()),
                }),
                |_| Ok(None),
            )
            .expect("exact step reports its failed admission");
            let failed = serde_json::to_value(
                test_lifecycle_store()
                    .read_aggregate(&successor_run_id)
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(exit_code, 1, "{failed:#}");
            assert_eq!(failed["status"], "failed", "{failed:#}");
            assert_eq!(
                failed["outcomes"][0]["diagnostics"][0]["data"]["error_code"],
                "resource.capacity_reserve",
                "{failed:#}"
            );
            assert_eq!(failed["outcomes"][0]["failure_classification"], "capacity");
            let terminal = agent_task_lifecycle::exact_record(&successor_run_id)
                .expect("claimed successor has a durable failure");
            assert_eq!(terminal.state(), RunExecutionState::Failed, "{terminal:#?}");
            assert_eq!(terminal.provider_executions_consumed(), 0);
            assert_eq!(
                terminal.metadata["pre_execution_failure"]["error_code"],
                "resource.capacity_reserve"
            );
            assert_eq!(
                terminal.metadata["pre_execution_failure"]["retryable"],
                false
            );
            assert!(terminal.metadata["pre_execution_failure"]["message"]
                .as_str()
                .expect("specific cause")
                .contains("Filesystem reserve shortfall"));
            assert!(terminal.totals.is_some());
            assert_eq!(executions.load(Ordering::SeqCst), 0);
            let (idle, idle_exit) = run_next_queued(Arc::new(CapturingExecutor::default()))
                .expect("failed admission is not automatically replayed");
            assert_eq!(idle_exit, 0);
            assert_eq!(idle["claimed"], false);
            return;
        }
        let queued = execute_retry_step_fixture(
            &successor_run_id,
            Arc::new(CountingCookExecutor {
                executions: Arc::clone(&executions),
                patch_path: Some(patch.display().to_string()),
            }),
            |_| Ok(None),
        )
        .expect("queue owner executes the Cook successor through its lifecycle");

        let completed = agent_task_lifecycle::exact_record(&successor_run_id)
            .expect("successor completion is durable");
        assert_eq!(queued, 0, "{queued:#?}\n{completed:#?}");
        assert_eq!(executions.load(Ordering::SeqCst), 1, "{queued:#?}");
        assert_eq!(completed.provider_executions_consumed(), 1);
        assert!(
            completed.metadata["cook_delivery"]["artifacts"]["promotion"]["deterministic_gates"]
                .is_array(),
            "Cook promotion and gates must run instead of the generic plan runner: {completed:#?}"
        );
        assert_eq!(
            homeboy::agents::agent_task_service::CookOutcome::from_run_metadata(
                &completed.metadata
            )
            .and_then(|outcome| outcome.status),
            Some(homeboy::core::cook_status::CookStatus::GreenNoFinalize),
            "the Cook-owned no-finalize finalization decision must close the lifecycle: {completed:#?}"
        );
    });
}

#[test]
fn cli_cook_converges_recipe_lifecycle_and_index_after_transient_first_write_failure() {
    with_temp_home(|| {
        let (_root, source) = recoverable_runner_worktree();
        let dispatcher = Arc::new(RecoverableRunnerDispatcher {
            unavailable: AtomicBool::new(false),
        });
        agent_task_lifecycle::fail_next_record_write_for_test();

        let (failed, exit_code) = run_cook(
            recoverable_runner_cook_args(&source),
            CookEntryContext {
                executor: Arc::new(CapturingExecutor::default()),
                attempt_dispatcher: Some(dispatcher),
                progress: None,
                provenance: None,
            },
        )
        .expect("CLI Cook converges its durable admission");

        assert_eq!(exit_code, 1);
        assert_eq!(failed["status"], "pre_execution_failure");
        let run_id = failed["latest_run_id"]
            .as_str()
            .expect("report names the repaired attempt");
        assert!(agent_task_lifecycle::run_record_exists_readonly(run_id).expect("lifecycle exists"));
        let index = agent_task_lifecycle::cook_index("cook-cli-preflight-recovery")
            .expect("Cook index exists");
        assert_eq!(index.latest_run_id, run_id);
        assert_eq!(index.attempts.len(), 1);
        assert_eq!(
            agent_task_lifecycle::exact_record(run_id)
                .expect("recovered attempt")
                .provider_executions_consumed(),
            0
        );
    });
}

/// #20227: `status`, `diagnose` and the deadline enforcer read one verdict
/// for the same record, and once the enforcer acts that verdict is gone.
#[test]
fn status_diagnose_and_the_deadline_enforcer_share_one_verdict() {
    with_temp_home(|| {
        let cook = "deadline-verdict-cook";
        let run = "deadline-verdict-attempt-1";
        persist_recipe_only_cook(cook, run);
        let recipes =
            homeboy::agents::agent_task_service::CookRecipeStore::from_current_data_root().unwrap();
        let plan = recipes.load_recipe(cook).unwrap().attempts[0].plan.clone();
        agent_task_lifecycle::submit_plan(&plan, Some(run)).unwrap();
        agent_task_lifecycle::record_cook_attempt_in_store(&test_lifecycle_store(), cook, 1, run)
            .unwrap();
        agent_task_lifecycle::rewrite_record_for_test(run, |record| {
            record.set_state_for_test(RunExecutionState::CandidateRecoverable);
            record.set_cook_continuation_for_test(Some(
                agent_task_lifecycle::CookContinuation::claimed_by_this_process_for_test(cook),
            ));
            let now = chrono::Utc::now();
            let started = now
                - chrono::Duration::seconds(
                    agent_task_lifecycle::DEFAULT_COOK_CONTINUATION_DEADLINE_SECONDS as i64 + 600,
                );
            record.set_promotion_progress_for_test(Some(
                serde_json::from_value(json!({
                    "phase": "gate", "active": true,
                    "started_at": started.to_rfc3339(), "updated_at": now.to_rfc3339(),
                    "runner_job_id": "lab-gate-job"
                }))
                .unwrap(),
            ));
        })
        .unwrap();
        let read_status = || {
            status(StatusArgs {
                run_id: run.into(),
                interval: "5s".into(),
                timeout: "30m".into(),
                ..Default::default()
            })
            .unwrap()
            .0
        };
        let status_view = read_status();
        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run.into(),
            full: false,
        })
        .unwrap();
        let enforced = agent_task_lifecycle::enforce_cook_continuation_deadline_in_store(
            &test_lifecycle_store(),
            run,
        )
        .unwrap()
        .expect("enforcer verdict");
        for output in [&status_view, &diagnosis] {
            let observed = &output["continuation_stall"];
            assert_eq!(
                output["live_phase"]["continuation_deadline_seconds"],
                enforced.threshold_seconds
            );
            assert_eq!(observed["reason"], "deadline_exceeded", "{observed}");
            assert_eq!(
                observed["threshold_seconds"],
                agent_task_lifecycle::DEFAULT_COOK_CONTINUATION_DEADLINE_SECONDS
            );
            assert_eq!(observed["next_action"], enforced.next_action.as_str());
        }
        assert_eq!(
            enforced.reason,
            agent_task_lifecycle::CookStallReason::DeadlineExceeded
        );
        let record = test_lifecycle_store().read_record(run).unwrap();
        assert_eq!(
            record.metadata["cook_controller_failure"]["error_code"],
            "deadline_exceeded"
        );
        assert!(read_status()["continuation_stall"].is_null());
    });
}

/// Persist a Cook recipe whose single attempt never wrote its lifecycle
/// record: the state Cook continuation (`agent-task recover`) materializes before provider work.
fn persist_recipe_only_cook(cook_id: &str, run_id: &str) {
    let plan = AgentTaskPlan::new(
        "cook-cli-recipe-only-plan",
        vec![serde_json::from_value(json!({
            "task_id": "provider",
            "executor": { "backend": "fixture", "model": "fixture-model" },
            "instructions": "recover the durable Cook lifecycle only"
        }))
        .expect("provider task")],
    );
    persist_fixture_recipe(cook_id, run_id, plan, None);
}

pub(in crate::commands::agent_task) fn persist_fixture_recipe(
    cook_id: &str,
    run_id: &str,
    plan: AgentTaskPlan,
    base: Option<String>,
) {
    let options = homeboy::agents::agent_task_service::CookRequest {
        identity: homeboy::agents::agent_task_service::CookIdentity {
            cook_id: cook_id.to_string(),
            initial_run_id: run_id.to_string(),
            initial_plan: plan,
        },
        workspace: homeboy::agents::agent_task_service::CookWorkspace {
            to_worktree: "fixture@recipe-only".to_string(),
            source_worktree_path: None,
            task_base_sha: base,
            source_refs: Vec::new(),
        },
        provider_transport: homeboy::agents::agent_task_service::CookProviderTransport {
            provider_invocation: None,
            attempt_dispatcher: None,
        },
        gates: Default::default(),
        retry_policy: homeboy::agents::agent_task_service::CookRetryPolicy { max_attempts: 1 },
        finalization: homeboy::agents::agent_task_service::CookFinalization {
            publish_mode: Default::default(),
            publish_incomplete_draft: false,
            no_finalize: true,
            draft_pr: false,
            base: "main".to_string(),
            head: None,
            title: "Recipe-only Cook".to_string(),
            commit_message: "Recipe-only Cook".to_string(),
            protected_branches: Vec::new(),
        },
        harvest_context:
            homeboy::agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()
                .expect("harvest context"),
    };
    homeboy::agents::agent_task_service::persist_initial_recipe(&options)
        .expect("persist recipe without lifecycle record");
}

/// Same Cook continuation arguments `recover` builds for a continuation step.
fn cook_continue_args(id: &str) -> CookContinueArgs {
    let mut args = super::super::recover::continuation_args(id, false, &Default::default());
    args.full = true;
    args
}

/// `recover` admits continuation as a daemon execution step; the admitted
/// step then runs through the Cook continuation handler with the fixture
/// executor injected.
#[derive(Default)]
struct FixtureCookRecoveryPerformer {
    executor: Arc<CountingCookExecutor>,
    admitted: std::cell::RefCell<
        Option<(
            homeboy::agents::agent_task_service::CookRecoveryStep,
            homeboy::agents::agent_task_service::CookRecoveryOverrides,
        )>,
    >,
}

impl FixtureCookRecoveryPerformer {
    /// Execute the admitted step through the production execution-step
    /// adapter, as the daemon does.
    fn execute_admitted_step(&self, run_id: &str) -> homeboy::core::Result<(Value, i32)> {
        let (step, overrides) = self
            .admitted
            .borrow_mut()
            .take()
            .expect("a recovery step was admitted");
        super::super::recover::execute_admitted_step_with(
            run_id,
            &step,
            &overrides,
            &Default::default(),
            |mut args| {
                args.full = true;
                run_cook_continuation_with(args, self.executor.clone(), |_| Ok(None))
            },
        )
    }
}

impl homeboy::agents::agent_task_service::CookRecoveryPerformer for FixtureCookRecoveryPerformer {
    fn admit_step(
        &self,
        report: &homeboy::agents::agent_task_service::CookRecoveryReport,
        overrides: &homeboy::agents::agent_task_service::CookRecoveryOverrides,
    ) -> homeboy::core::Result<Option<Value>> {
        *self.admitted.borrow_mut() = Some((report.step.clone(), overrides.clone()));
        Ok(Some(json!({ "status": "admitted" })))
    }

    fn preflight_continue_cook(
        &self,
        run_id: &str,
        rearm: bool,
    ) -> homeboy::core::Result<(Value, i32)> {
        super::super::run::preflight_continue_cook(super::super::recover::continuation_args(
            run_id,
            rearm,
            &Default::default(),
        ))
    }

    fn retry(&self, run_id: &str) -> homeboy::core::Result<(Value, i32)> {
        super::super::run::retry_exact(super::super::RetryArgs {
            run_id: run_id.to_string(),
            new_run_id: None,
            run: false,
            force: false,
            idempotency_key: None,
        })
    }

    fn reconcile(&self, run_id: &str) -> homeboy::core::Result<(Value, i32)> {
        panic!("a recipe-only attempt holds no promotion claim: {run_id}")
    }

    fn adopt(&self, run_id: &str, candidate_ref: &str) -> homeboy::core::Result<(Value, i32)> {
        panic!("a recipe-only attempt adopts no worktree candidate {candidate_ref}: {run_id}")
    }
}

/// `agent-task recover --preflight` for `id`, through the same continuation
/// preflight handler the CLI performer calls. It never performs a step.
fn recover_preflight_probe(id: &str) -> (Value, i32) {
    let performer = FixtureCookRecoveryPerformer {
        executor: Arc::new(CountingCookExecutor::default()),
        ..Default::default()
    };
    let report = super::super::recover::recover_with(
        super::super::RecoverArgs {
            id: id.to_string(),
            preflight: true,
            ..Default::default()
        },
        &performer,
    )
    .expect("recover --preflight reports its step");
    assert_eq!(performer.executor.executions.load(Ordering::SeqCst), 0);
    assert_eq!(report.0["preflight"], true);
    assert!(report.0["result"].is_null(), "{:#}", report.0);
    report
}

/// Resume delegates recovery; retry resolves the mission to an attempt.
#[test]
fn resume_delegates_recovery_while_retry_resolves_the_cook_id() {
    let cook_id = "cook-cli-recover-delegation";
    let run_id = "cook-cli-recover-delegation-attempt-1";
    with_temp_home(|| {
        persist_recipe_only_cook(cook_id, run_id);
        let store =
            homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                .expect("lifecycle store");
        let plan = homeboy::agents::agent_task_service::cook_recovery_delegation(cook_id)
            .expect("a Cook ID with a recovery step is delegated");
        assert_eq!(plan.run_id, run_id);
        assert_eq!(
            plan.step,
            homeboy::agents::agent_task_service::CookRecoveryStep::Continue { rearm: false }
        );
        // The step `recover --preflight` reports is the one delegation hands over.
        let (preflight, _) = recover_preflight_probe(cook_id);
        assert_eq!(
            preflight["step"],
            json!({ "kind": "continue", "rearm": false })
        );
        assert!(
            homeboy::agents::agent_task_service::cook_recovery_delegation(run_id).is_none(),
            "an exact attempt ID keeps the verb's own behavior"
        );
        assert!(
            homeboy::agents::agent_task_service::cook_recovery_delegation("not-a-cook").is_none()
        );

        let before = homeboy::agents::agent_task_lifecycle::durable_state_for_test(&store);
        assert_eq!(
            homeboy::agents::agent_task_service::resolve_retry_run_id(cook_id)
                .expect("mission resolves for retry"),
            run_id
        );
        assert_eq!(
            homeboy::agents::agent_task_lifecycle::durable_state_for_test(&store),
            before,
            "resolving a Cook-ID retry must not mutate durable state"
        );
    });
}

#[test]
fn recover_detach_returns_before_blocking_gate_and_records_daemon_result() {
    use homeboy::agents::agent_task_service as service;
    use homeboy::core::daemon::step_job::StepJobDriver;
    use homeboy::core::test_support::ControllerJobHarness;
    with_temp_home(|| {
        let cook_id = "cook-background-recover";
        let run_id = "cook-background-recover-attempt-1";
        persist_candidateless_cook(cook_id, run_id, None);
        let root = tempfile::tempdir().unwrap();
        let release = root.path().join("release");
        let started = root.path().join("started");
        let gate = json!({"id": "gate-1", "status": "deferred", "command": ["sh", "-c", "true"], "exit_code": 1});
        let promotion = json!({
            "status": "gate_environment_unavailable", "source": {"kind": "run", "task_id": "provider", "run_id": run_id},
            "to_worktree": "fixture@recover", "target": {"worktree": "fixture@recover"},
            "candidate": null, "deterministic_gates": [gate],
            "operator_notification": {"status": "blocked", "message": "gate_environment_unavailable"}
        });
        let _: homeboy::agents::agent_task_promotion::AgentTaskPromotionReport =
            serde_json::from_value(promotion.clone()).unwrap();
        test_lifecycle_store()
            .record_promotion(run_id, promotion)
            .unwrap();
        assert_eq!(
            service::plan_cook_recovery(run_id).unwrap().step,
            service::CookRecoveryStep::Regate
        );
        service::register_execution_step_hooks();
        let harness = Arc::new(std::sync::Mutex::new(None));
        let captured = harness.clone();
        let gate_started = started.clone();
        let gate_release = release.clone();
        let job_store = root.path().join("jobs.sqlite");
        service::with_scheduling_daemon_start(
            || Ok(()),
            || {
                service::with_recovery_step_submit_for_test(
                    move |intent| {
                        assert!(matches!(
                            intent.mode,
                            service::ExecutionStepMode::Recovery {
                                step: service::CookRecoveryStep::Regate,
                                ..
                            }
                        ));
                        // The harness stands in for the daemon executable/transport,
                        // retaining the production step driver and terminal consumer.
                        let mut request = intent.step.clone();
                        request.program = "/bin/sh".into();
                        request.args = vec![
                            "-c".into(),
                            format!(
                                "touch '{}'; n=0; while [ ! -f '{}' ] && [ $n -lt 2400 ]; do sleep 0.05; n=$((n+1)); done; printf '{{\\n  \"success\": false,\\n  \"summary\": \"promotion resume refused\"\\n}}\\n'; exit 7",
                                gate_started.display(),
                                gate_release.display()
                            ),
                        ];
                        let owned = ControllerJobHarness::durable_queued(
                            Arc::new(StepJobDriver),
                            serde_json::to_value(request).unwrap(),
                            &job_store,
                            "recover-test",
                        )?;
                        let id = owned.job()?.id.to_string();
                        owned.start_via_controller_boundary()?;
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(5);
                        while !gate_started.exists() {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "gate never started during admission"
                            );
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        *captured.lock().unwrap() = Some(owned);
                        Ok(id)
                    },
                    || {
                        let cli = crate::cli_surface::Cli::try_parse_from([
                            "homeboy",
                            "agent-task",
                            "recover",
                            run_id,
                            "--detach",
                        ])
                        .unwrap();
                        let crate::cli_surface::Commands::AgentTask(args) = cli.command else {
                            panic!("agent-task")
                        };
                        let began = std::time::Instant::now();
                        let (report, code) = super::super::run(args).unwrap();
                        assert_eq!(code, 0, "{report:#}");
                        assert_eq!(report["status"], "admitted");
                        assert_eq!(report["step"]["kind"], "regate");
                        assert!(began.elapsed() < std::time::Duration::from_secs(5));
                        assert!(!release.exists());
                        assert!(started.exists(), "gate is blocked while recover returns");
                        assert!(report["admission"]["job_id"].is_string());
                        // #20475: `--detach` carries the `cook --detach` receipt.
                        assert_eq!(report["run_id"], run_id);
                        assert_eq!(
                            report["status_command"],
                            format!("homeboy agent-task status {run_id}")
                        );
                        assert_eq!(
                            report["watch_command"],
                            format!("homeboy agent-task status {run_id} --watch")
                        );
                    },
                );
            },
        );
        let owned = harness.lock().unwrap().take().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !started.exists() {
            assert!(std::time::Instant::now() < deadline, "gate never started");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(test_lifecycle_store().read_record(run_id).unwrap().metadata
            ["recovery_step_terminal"]
            .is_null());
        std::fs::write(&release, "release").unwrap();
        owned.wait_until_terminal().unwrap();
        owned.store().deliver_pending_step_terminals().unwrap();
        let record = test_lifecycle_store().read_record(run_id).unwrap();
        assert_eq!(record.metadata["recovery_step_terminal"]["exit_code"], 7);
        assert_eq!(
            record.metadata["recovery_step_terminal"]["error"]["message"],
            "promotion resume refused"
        );
        let job_id = owned.job().unwrap().id.to_string();
        std::fs::remove_file(
            homeboy::core::daemon::step_job::recorded_step_log_path(&job_id).unwrap(),
        )
        .unwrap();
        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.into(),
            full: false,
        })
        .unwrap();
        assert!(
            diagnosis.to_string().contains("promotion resume refused"),
            "{diagnosis:#}"
        );
        assert_eq!(
            record.metadata["recovery_step_terminal"]["job_id"],
            owned.job().unwrap().id.to_string()
        );
    });
}

#[test]
fn recover_readmits_a_recovery_step_whose_job_finished_before_its_delivery() {
    use homeboy::agents::agent_task_service as service;
    use homeboy::core::daemon::step_job::StepJobDriver;
    use homeboy::core::test_support::ControllerJobHarness;
    with_temp_home(|| {
        let cook_id = "cook-finished-recover";
        let run_id = "cook-finished-recover-attempt-1";
        persist_candidateless_cook(cook_id, run_id, None);
        let gate = json!({"id": "gate-1", "status": "deferred", "command": ["sh", "-c", "true"], "exit_code": 1});
        test_lifecycle_store()
            .record_promotion(
                run_id,
                json!({
                    "status": "gate_environment_unavailable", "source": {"kind": "run", "task_id": "provider", "run_id": run_id},
                    "to_worktree": "fixture@recover", "target": {"worktree": "fixture@recover"},
                    "candidate": null, "deterministic_gates": [gate],
                    "operator_notification": {"status": "blocked", "message": "gate_environment_unavailable"}
                }),
            )
            .unwrap();
        service::register_execution_step_hooks();
        let ledger = homeboy::core::paths::observation_db().unwrap();
        let jobs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recover = || {
            let (jobs, ledger) = (jobs.clone(), ledger.clone());
            service::with_scheduling_daemon_start(
                || Ok(()),
                || {
                    service::with_recovery_step_submit_for_test(
                        move |intent| {
                            let mut request = intent.step.clone();
                            request.program = "/bin/sh".into();
                            request.args = vec!["-c".into(), "exit 7".into()];
                            let mut jobs = jobs.lock().unwrap();
                            let owned = ControllerJobHarness::durable_queued(
                                Arc::new(StepJobDriver),
                                serde_json::to_value(request).unwrap(),
                                &ledger,
                                &format!("recover-finished-{}", jobs.len()),
                            )?;
                            let id = owned.job()?.id.to_string();
                            jobs.push(owned);
                            Ok(id)
                        },
                        || {
                            let cli =
                                Cli::try_parse_from(["homeboy", "agent-task", "recover", run_id])
                                    .unwrap();
                            let Commands::AgentTask(args) = cli.command else {
                                panic!("agent-task")
                            };
                            let (report, code) = super::super::run(args).unwrap();
                            assert_eq!(code, 0, "{report:#}");
                            report
                        },
                    )
                },
            )
        };
        let first = recover();
        assert_eq!(first["status"], "admitted", "{first:#}");
        {
            let jobs = jobs.lock().unwrap();
            jobs[0].start_via_controller_boundary().unwrap();
            jobs[0].wait_until_terminal().unwrap();
        }
        // The step's job finished; its terminal delivery has not landed yet.
        let second = recover();
        assert_eq!(second["status"], "admitted", "{second:#}");
        assert_ne!(second["admission"]["job_id"], first["admission"]["job_id"]);
    });
}

#[test]
fn diagnose_and_recover_share_the_gate_recovery_step() {
    // Exercise the public command path with the CLI's production stack budget.
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(assert_gate_recovery_steps)
        .unwrap()
        .join()
        .unwrap();
}

fn assert_gate_recovery_steps() {
    use homeboy::agents::{agent_task_feedback::CookFeedbackStore, agent_task_service as service};
    for (status, classification, override_gates, expected) in [
        ("failed", "candidate_code", false, "repair"),
        ("failed", "environment", false, "regate"),
        ("unavailable", "environment", false, "regate"),
        ("failed", "candidate_code", true, "regate"),
    ] {
        with_temp_home(|| {
            let cook_id = "cook-gate-recovery";
            let run_id = "cook-gate-recovery-attempt-1";
            persist_candidateless_cook(cook_id, run_id, None);
            let recipes = service::CookRecipeStore::from_current_data_root().unwrap();
            let mut recipe = recipes.load_recipe(cook_id).unwrap();
            recipe.retry_budget["max_attempts"] = json!(2);
            recipes.persist_recipe(&recipe).unwrap();
            let store = test_lifecycle_store();
            let sha = "b".repeat(40);
            let message = "fixture test failed: expected candidate to preserve the invariant";
            store.record_promotion(run_id, json!({
                "status": if status == "unavailable" { "gate_environment_unavailable" } else { "gate_failed" },
                "source": {"kind": "run", "task_id": "provider", "run_id": run_id},
                "to_worktree": "fixture@legacy-null-model",
                "target": {"worktree": "fixture@legacy-null-model"},
                "candidate": {"base_sha": "a".repeat(40), "candidate_sha": sha, "tree_sha": "c".repeat(40)},
                "deterministic_gates": [{
                    "id": "verify", "status": status, "command": ["sh", "-c", "false"], "exit_code": 1,
                    "failure_evidence": {"classification": classification, "summary": message,
                        "command": "false", "exit_code": 1, "agent_feedback": message}
                }],
                "operator_notification": {"status": "blocked", "message": message}
            })).unwrap();
            let invoke = |args: &[&str]| {
                let cli = Cli::try_parse_from(
                    ["homeboy", "agent-task"]
                        .into_iter()
                        .chain(args.iter().copied()),
                )
                .unwrap();
                let Commands::AgentTask(args) = cli.command else {
                    panic!("agent-task")
                };
                let (report, exit) = super::super::run(args).unwrap();
                assert_eq!(exit, 0, "{report:#}");
                report
            };
            let diagnosis = invoke(&["diagnose", run_id]);
            let command = diagnosis["next_action"]["command"].as_str().unwrap();
            let (regate, external) = service::CookRecoveryStep::candidate_regate_actions(cook_id);
            assert_eq!(
                command,
                regate.as_ref().unwrap_or(&external),
                "{diagnosis:#}"
            );
            assert!(diagnosis["next_commands"]
                .as_array()
                .unwrap()
                .contains(&json!(external)));
            let report = service::with_scheduling_daemon_start(
                || Ok(()),
                || {
                    service::with_recovery_step_submit_for_test(
                        |intent| {
                            assert!(matches!(
                                intent.mode,
                                service::ExecutionStepMode::Recovery {
                                    step: service::CookRecoveryStep::Regate,
                                    ..
                                }
                            ));
                            Ok("fixture-regate-job".into())
                        },
                        || {
                            if override_gates {
                                invoke(&["recover", run_id, "--regate", "--verify", "true"])
                            } else {
                                invoke(&["recover", run_id])
                            }
                        },
                    )
                },
            );
            assert_eq!(report["step"]["kind"], expected, "{report:#}");
            if !override_gates {
                assert_eq!(diagnosis["recovery_step"], report["step"]);
            } else {
                assert_eq!(diagnosis["recovery_step"]["kind"], "repair");
            }
            let feedback = CookFeedbackStore::from_current_data_root()
                .unwrap()
                .list(cook_id)
                .unwrap();
            if expected == "repair" {
                let successor = report["run_id"].as_str().unwrap();
                assert_ne!(successor, run_id);
                let plan = store.read_controller_plan(successor).unwrap();
                assert_eq!(plan.tasks[0].inputs["cook_loop"]["operator_feedback"], true);
                assert_eq!(feedback.len(), 1);
                assert_eq!(feedback[0].candidate_sha, sha);
                assert!(feedback[0].text.contains(message));
            } else {
                assert!(feedback.is_empty());
                assert_eq!(recipes.load_recipe(cook_id).unwrap().attempts.len(), 1);
            }
        });
    }
}

#[test]
fn status_and_diagnose_build_the_cook_recovery_plan_once() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(assert_one_recovery_plan_per_read)
        .unwrap()
        .join()
        .unwrap();
}

/// One status or diagnose read of a failed-gate Cook builds its recovery plan
/// once and hands it to every reader of that call (#20473).
fn assert_one_recovery_plan_per_read() {
    use homeboy::agents::agent_task_service as service;
    with_temp_home(|| {
        let cook_id = "cook-one-plan";
        let run_id = "cook-one-plan-attempt-1";
        persist_candidateless_cook(cook_id, run_id, None);
        let message = "fixture test failed";
        test_lifecycle_store()
            .record_promotion(run_id, json!({
                "status": "gate_failed",
                "source": {"kind": "run", "task_id": "provider", "run_id": run_id},
                "to_worktree": "fixture@one-plan",
                "target": {"worktree": "fixture@one-plan"},
                "candidate": {"base_sha": "a".repeat(40), "candidate_sha": "b".repeat(40), "tree_sha": "c".repeat(40)},
                "deterministic_gates": [{
                    "id": "verify", "status": "failed", "command": ["sh", "-c", "false"], "exit_code": 1,
                    "failure_evidence": {"classification": "candidate_code", "summary": message,
                        "command": "false", "exit_code": 1, "agent_feedback": message}
                }],
                "operator_notification": {"status": "blocked", "message": message}
            }))
            .unwrap();
        let invoke = |args: &[&str]| {
            let cli = Cli::try_parse_from(
                ["homeboy", "agent-task"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .unwrap();
            let Commands::AgentTask(args) = cli.command else {
                panic!("agent-task")
            };
            let before = service::recovery_plans_built_for_test();
            let (report, _) = super::super::run(args).unwrap();
            (report, service::recovery_plans_built_for_test() - before)
        };
        for args in [
            &["status", cook_id][..],
            &["status", run_id, "--exact"],
            &["diagnose", run_id],
        ] {
            let (report, built) = invoke(args);
            assert!(
                report["next_action"]["command"]
                    .as_str()
                    .is_some_and(|command| command.contains("agent-task recover")),
                "{args:?} names the planned recovery step: {report:#}"
            );
            assert_eq!(built, 1, "{args:?} built the recovery plan {built} times");
        }
    });
}

#[test]
fn status_reads_the_latest_attempt_record_at_most_three_times() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(assert_latest_attempt_read_bound)
        .unwrap()
        .join()
        .unwrap();
}

/// One status read of a three-attempt failed-gate Cook reads each run record
/// once per recovery plan, not once per helper that asks about it (#20473).
fn assert_latest_attempt_read_bound() {
    with_temp_home(|| {
        let cook_id = "cook-read-once";
        persist_candidateless_cook(cook_id, "cook-read-once-attempt-1", None);
        let recipes =
            homeboy::agents::agent_task_service::CookRecipeStore::from_current_data_root().unwrap();
        let plan = recipes.load_recipe(cook_id).unwrap().attempts[0]
            .plan
            .clone();
        let latest = "cook-read-once-attempt-3";
        for (number, run_id) in [(2, "cook-read-once-attempt-2"), (3, latest)] {
            recipes
                .record_recipe_attempt(cook_id, number, run_id, &plan)
                .unwrap();
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).unwrap();
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook_id,
                number,
                run_id,
            )
            .unwrap();
        }
        let message = "fixture test failed";
        test_lifecycle_store()
            .record_promotion(latest, json!({
                "status": "gate_failed",
                "source": {"kind": "run", "task_id": "provider", "run_id": latest},
                "to_worktree": "fixture@read-once",
                "target": {"worktree": "fixture@read-once"},
                "candidate": {"base_sha": "a".repeat(40), "candidate_sha": "b".repeat(40), "tree_sha": "c".repeat(40)},
                "deterministic_gates": [{
                    "id": "verify", "status": "failed", "command": ["sh", "-c", "false"], "exit_code": 1,
                    "failure_evidence": {"classification": "candidate_code", "summary": message,
                        "command": "false", "exit_code": 1, "agent_feedback": message}
                }],
                "operator_notification": {"status": "blocked", "message": message}
            }))
            .unwrap();
        let before = agent_task_lifecycle::record_reads_for_test(latest);
        let report = status(StatusArgs {
            run_id: cook_id.into(),
            interval: "5s".into(),
            timeout: "30m".into(),
            ..Default::default()
        })
        .unwrap()
        .0;
        let reads = agent_task_lifecycle::record_reads_for_test(latest) - before;
        assert_eq!(report["run"], latest, "{report:#}");
        assert!(
            report["next_action"]["command"]
                .as_str()
                .is_some_and(|command| command.contains("agent-task recover")),
            "status names the planned recovery step: {report:#}"
        );
        assert!(reads <= 3, "status read the latest attempt {reads} times");
    });
}

/// An unjudged candidate whose agent declared the task incomplete still offers
/// regate, and `--regate --verify` admits a regate step that runs the replaced
/// command (#17802).
#[test]
fn recover_regate_verify_replaces_gates_for_an_incomplete_unjudged_candidate() {
    use homeboy::agents::agent_task_service as service;
    with_temp_home(|| {
        let cook_id = "cook-regate-verify";
        let run_id = "cook-regate-verify-attempt-1";
        persist_candidateless_cook(cook_id, run_id, None);
        let store = test_lifecycle_store();
        let mut aggregate = store.read_aggregate(run_id).unwrap();
        aggregate.outcomes[0].outputs = json!({"review_form": {
            "summary": "Partial", "completion": "incomplete",
            "incomplete_reason": "gates never ran"
        }});
        let plan = store.read_controller_plan(run_id).unwrap();
        agent_task_lifecycle::record_run_aggregate(run_id, &plan, &aggregate).unwrap();
        let gate = json!({"id": "gate-1", "status": "deferred", "command": ["sh", "-c", "false"], "exit_code": 1});
        store
            .record_promotion(
                run_id,
                json!({
                    "status": "gate_environment_unavailable",
                    "source": {"kind": "run", "task_id": "provider", "run_id": run_id},
                    "to_worktree": "fixture@recover", "target": {"worktree": "fixture@recover"},
                    "candidate": {"base_sha": "a".repeat(40), "candidate_sha": "b".repeat(40), "tree_sha": "c".repeat(40)},
                    "deterministic_gates": [gate],
                    "operator_notification": {"status": "blocked", "message": "gate_environment_unavailable"}
                }),
            )
            .unwrap();

        let (preflight, exit) = recover_preflight_probe(run_id);
        assert_eq!(exit, 0, "{preflight:#}");
        assert_eq!(preflight["step"]["kind"], "regate", "{preflight:#}");
        // Status reports `recoverable` exactly when `recover` has a step (#18740).
        let (status_value, _) = status(StatusArgs {
            run_id: run_id.to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(status_value["recoverable"], true, "{status_value:#}");

        let captured = Arc::new(std::sync::Mutex::new(None));
        let capture = captured.clone();
        service::with_scheduling_daemon_start(
            || Ok(()),
            || {
                service::with_recovery_step_submit_for_test(
                    move |intent| {
                        *capture.lock().unwrap() = Some(intent.mode.clone());
                        Ok("regate-job".to_string())
                    },
                    || {
                        let cli = Cli::try_parse_from([
                            "homeboy",
                            "agent-task",
                            "recover",
                            run_id,
                            "--regate",
                            "--verify",
                            "test -f fixed.txt",
                            "--gate-timeout-seconds",
                            "90",
                        ])
                        .unwrap();
                        let Commands::AgentTask(args) = cli.command else {
                            panic!("agent-task")
                        };
                        let (report, code) = super::super::run(args).unwrap();
                        assert_eq!(code, 0, "{report:#}");
                        assert_eq!(report["status"], "admitted", "{report:#}");
                        assert_eq!(report["step"]["kind"], "regate");
                        assert_eq!(
                            report["regate"]["gates"]["verify"],
                            json!(["test -f fixed.txt"])
                        );
                    },
                )
            },
        );
        let Some(service::ExecutionStepMode::Recovery { step, regate, .. }) =
            captured.lock().unwrap().take()
        else {
            panic!("a recovery step was admitted")
        };
        assert_eq!(step, service::CookRecoveryStep::Regate);
        assert_eq!(regate.gate_timeout_seconds, Some(90));
        assert_eq!(
            regate.gates.as_ref().expect("replacement gates").verify,
            vec!["test -f fixed.txt".to_string()]
        );
        // The executed gates replace the declared command, and the recorded
        // proof authorization names the replacement.
        let executed = regate.apply(homeboy::agents::agent_task_gate::VerifyGateOptions {
            verify: vec!["cargo test missing".to_string()],
            ..Default::default()
        });
        assert_eq!(executed.verify, vec!["test -f fixed.txt".to_string()]);
        assert_eq!(executed.gate_timeout_seconds, 90);
        assert!(regate.authorization().contains("`test -f fixed.txt`"));
    });
}

/// #18556: a candidate whose gate was stopped for no progress plans `regate`
/// on a plain `recover --preflight`, and `recover --regate` carries explicit
/// gate budgets into the admitted step, even a timeout equal to the CLI
/// default and a disabled (`0`) no-progress window.
#[test]
fn recover_regate_carries_explicit_gate_budgets_for_a_no_progress_candidate() {
    use homeboy::agents::agent_task_service as service;
    with_temp_home(|| {
        let cook_id = "cook-regate-budgets";
        let run_id = "cook-regate-budgets-attempt-1";
        persist_candidateless_cook(cook_id, run_id, None);
        let gate = json!({"id": "gate-1", "status": "unavailable", "termination": "no_progress", "command": ["sh", "-c", "cargo test"], "exit_code": 1});
        test_lifecycle_store()
            .record_promotion(
                run_id,
                json!({
                    "status": "gate_environment_unavailable",
                    "source": {"kind": "run", "task_id": "provider", "run_id": run_id},
                    "to_worktree": "fixture@recover", "target": {"worktree": "fixture@recover"},
                    "candidate": {"base_sha": "a".repeat(40), "candidate_sha": "b".repeat(40), "tree_sha": "c".repeat(40)},
                    "deterministic_gates": [gate],
                    "operator_notification": {"status": "blocked", "message": "gate_environment_unavailable"}
                }),
            )
            .unwrap();

        let (preflight, exit) = recover_preflight_probe(run_id);
        assert_eq!(exit, 0, "{preflight:#}");
        assert_eq!(preflight["step"]["kind"], "regate", "{preflight:#}");

        let captured = Arc::new(std::sync::Mutex::new(None));
        let capture = captured.clone();
        service::with_scheduling_daemon_start(
            || Ok(()),
            || {
                service::with_recovery_step_submit_for_test(
                    move |intent| {
                        *capture.lock().unwrap() = Some(intent.mode.clone());
                        Ok("regate-job".to_string())
                    },
                    || {
                        let cli = Cli::try_parse_from([
                            "homeboy",
                            "agent-task",
                            "recover",
                            run_id,
                            "--regate",
                            "--gate-timeout-seconds",
                            "1800",
                            "--gate-no-progress-seconds",
                            "0",
                        ])
                        .unwrap();
                        let Commands::AgentTask(args) = cli.command else {
                            panic!("agent-task")
                        };
                        let (report, code) = super::super::run(args).unwrap();
                        assert_eq!(code, 0, "{report:#}");
                        assert_eq!(report["status"], "admitted", "{report:#}");
                        assert_eq!(report["regate"]["gate_timeout_seconds"], 1800);
                        assert_eq!(report["regate"]["gate_no_progress_timeout_seconds"], 0);
                    },
                )
            },
        );
        let Some(service::ExecutionStepMode::Recovery { step, regate, .. }) =
            captured.lock().unwrap().take()
        else {
            panic!("a recovery step was admitted")
        };
        assert_eq!(step, service::CookRecoveryStep::Regate);
        assert_eq!(regate.gate_timeout_seconds, Some(1800));
        assert_eq!(regate.gate_no_progress_timeout_seconds, Some(0));
        assert!(
            regate.gates.is_none(),
            "budgets alone keep the declared commands"
        );
    });
}

#[test]
fn recover_preflight_is_read_only_and_the_admitted_step_reaches_the_continuation_report() {
    let cook_id = "cook-cli-recover";
    let run_id = "cook-cli-recover-attempt-1-0c0ffee1";
    let mut expected = None;
    with_temp_home(|| {
        persist_recipe_only_cook(cook_id, run_id);
        let executor = Arc::new(CountingCookExecutor::default());
        expected = Some(
            run_cook_continuation_with(cook_continue_args(cook_id), executor.clone(), |_| Ok(None))
                .expect("Cook continuation materializes the attempt"),
        );
        assert_eq!(executor.executions.load(Ordering::SeqCst), 0);
    });
    let (expected, expected_exit_code) = expected.expect("Cook continuation report");

    with_temp_home(|| {
        persist_recipe_only_cook(cook_id, run_id);
        let executor = Arc::new(CountingCookExecutor::default());
        let performer = FixtureCookRecoveryPerformer {
            executor: executor.clone(),
            ..Default::default()
        };
        let store =
            homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                .expect("lifecycle store");
        // The first durable read initializes an empty lifecycle database; the
        // comparison below covers everything recover could change after it.
        assert_eq!(
            homeboy::agents::agent_task_service::resolve_cook_continuation_run_id(cook_id)
                .expect("resolve attempt"),
            run_id
        );
        assert!(!store.cook_index_exists(cook_id));
        let before = homeboy::agents::agent_task_lifecycle::durable_state_for_test(&store);
        assert!(
            before.keys().any(|path| path.contains("recipe.json")),
            "{before:?}"
        );

        let (preflight, preflight_exit_code) = super::super::recover::recover_with(
            super::super::RecoverArgs {
                id: cook_id.to_string(),
                preflight: true,
                ..Default::default()
            },
            &performer,
        )
        .expect("recover --preflight reports its step");
        assert_eq!(preflight_exit_code, 0, "{preflight:#}");
        assert_eq!(preflight["schema"], "homeboy/agent-task-cook-recovery/v1");
        assert_eq!(preflight["cook_id"], cook_id);
        assert_eq!(preflight["run_id"], run_id);
        assert_eq!(preflight["status"], "recipe_only_recovery_required");
        assert_eq!(
            preflight["step"],
            json!({ "kind": "continue", "rearm": false })
        );
        assert_eq!(preflight["preflight"], true);
        assert!(preflight["result"].is_null());
        assert_eq!(
            homeboy::agents::agent_task_lifecycle::durable_state_for_test(&store),
            before,
            "recover --preflight changed durable state (records, events, work intents or files)"
        );
        assert!(!agent_task_lifecycle::run_record_exists_readonly(run_id)
            .expect("preflight did not admit"));
        assert!(!agent_task_lifecycle::cook_index_exists_in_store(
            &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap(),
            cook_id
        )
        .expect("preflight did not index"));

        let (recovered, recovered_exit_code) = super::super::recover::recover_with(
            super::super::RecoverArgs {
                id: run_id.to_string(),
                ..Default::default()
            },
            &performer,
        )
        .expect("recover admits the continuation");
        assert_eq!(recovered_exit_code, 0, "{recovered:#}");
        assert_eq!(recovered["cook_id"], cook_id);
        assert_eq!(recovered["run_id"], run_id);
        assert_eq!(
            recovered["step"],
            json!({ "kind": "continue", "rearm": false })
        );
        assert_eq!(recovered["preflight"], false);
        assert_eq!(recovered["status"], "admitted", "{recovered:#}");
        let (continued, continued_exit_code) = performer
            .execute_admitted_step(run_id)
            .expect("the admitted step performs the continuation");
        assert_eq!(continued_exit_code, expected_exit_code, "{continued:#}");
        assert_eq!(
            continued, expected,
            "the admitted step must reach the Cook continuation report"
        );
        assert_eq!(continued["status"], "accepted_unscheduled");
        assert_eq!(executor.executions.load(Ordering::SeqCst), 0);
        let index = agent_task_lifecycle::cook_index(cook_id).expect("materialized index");
        assert_eq!(index.attempts.len(), 1);
        assert_eq!(index.latest_run_id, run_id);
    });
}

#[test]
fn status_and_continuation_materialize_recipe_only_attempt_without_provider_work() {
    with_temp_home(|| {
        let cook_id = "cook-cli-recipe-only";
        let run_id = "cook-cli-recipe-only-attempt-1-0c0ffee2";
        persist_recipe_only_cook(cook_id, run_id);
        let (status_value, status_exit) = status(StatusArgs {
            run_id: cook_id.to_string(),
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
            ..Default::default()
        })
        .expect("status reports recipe-only Cook without mutation");
        assert_eq!(status_exit, 0);
        assert_eq!(status_value["run_id"], run_id);
        assert_eq!(status_value["status"], "recipe_only_recovery_required");
        assert_eq!(
            status_value["guidance"]["command"],
            format!("homeboy agent-task recover {run_id}")
        );
        assert!(!agent_task_lifecycle::run_record_exists_readonly(run_id)
            .expect("status did not admit"));
        assert!(!agent_task_lifecycle::cook_index_exists_in_store(
            &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap(),
            cook_id
        )
        .expect("status did not index"));
        let executor = Arc::new(CountingCookExecutor::default());
        let continued = run_cook_continuation_with(
            CookContinueArgs {
                cook_or_attempt_id: cook_id.to_string(),
                rearm: false,
                timeout_ms: None,
                backend: None,
                selector: None,
                model: None,
                acknowledge_model_override: false,
                full: true,
            },
            executor.clone(),
            |_| Ok(None),
        )
        .expect("Cook continuation observes repaired queued attempt");
        assert_eq!(continued.0["status"], "accepted_unscheduled");
        assert_eq!(continued.0["latest_run_id"], run_id);
        assert_eq!(executor.executions.load(Ordering::SeqCst), 0);
        let index = agent_task_lifecycle::cook_index(cook_id).expect("single repaired index entry");
        assert_eq!(index.attempts.len(), 1);
        assert_eq!(index.latest_run_id, run_id);
    });
}

fn observation_row(run_id: &str) -> homeboy_core::observation::RunRecord {
    homeboy_core::observation::ObservationStore::open_initialized()
        .expect("observation store")
        .get_run(run_id)
        .expect("read row")
        .expect("row exists")
}

/// A detached Cook redirected to an attempt that never materialized, and no
/// controller drives it: status points at reconcile, and `reconcile --all`
/// never invents a row verdict its lifecycle did not record.
#[test]
fn abandoned_recipe_only_cook_is_reconciled_rather_than_recovered() {
    with_temp_home(|| {
        let cook_id = "cook-cli-abandoned-recipe-only";
        let attempt_id = "cook-cli-abandoned-recipe-only-attempt-1";
        persist_recipe_only_cook(cook_id, attempt_id);
        let recipe = homeboy::core::paths::homeboy_data()
            .unwrap()
            .join("agent-task-cooks")
            .join(cook_id)
            .join("recipe.json");
        std::fs::File::options()
            .write(true)
            .open(&recipe)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))
            .unwrap();
        agent_task_lifecycle::submit_plan(&test_plan(), Some(cook_id)).expect("Cook root");
        agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
            // Handoff bookkeeping does not make a Cook successful (#19398).
            record.set_state_for_test(RunExecutionState::Queued);
            record.detached_handoff_for_test().admission =
                agent_task_lifecycle::DetachedAdmission::Materialized;
            record.detached_handoff_for_test().attempt_run_id = Some(attempt_id.to_string());
            record.submitted_at = "2020-01-01T00:00:00Z".into();
            record.updated_at = Some("2020-01-01T00:00:00Z".into());
        })
        .expect("redirected root");
        assert_eq!(observation_row(cook_id).status, "running");

        let (status_value, _) = status(StatusArgs {
            run_id: cook_id.to_string(),
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
            ..Default::default()
        })
        .expect("status");
        assert_eq!(status_value["guidance"]["action"], "reconcile");
        assert_eq!(
            status_value["guidance"]["command"],
            "homeboy agent-task reconcile --all"
        );
        assert_eq!(
            status_value["guidance"]["recover_command"],
            format!("homeboy agent-task recover {attempt_id}")
        );

        let applied = reconcile_run(ReconcileArgs {
            all: true,
            run_id: None,
            dry_run: false,
            apply: true,
            idempotency_key: None,
        })
        .expect("fleet reconcile")
        .0;
        assert_eq!(applied["failed"], 0, "{applied:#}");
        assert!(applied.get("unsettled_rows").is_none());
    });
}

/// A Cook attempt that fails admission ends its lifecycle while its driver is
/// exiting; the driver-error settlement records the Cook's outcome, so no
/// `running` row is left behind.
#[test]
fn admission_failure_driver_exit_leaves_no_running_row() {
    with_temp_home(|| {
        let cook_id = "cook-cli-admission-failure";
        let run_id = "cook-cli-admission-failure-attempt-1";
        persist_recipe_only_cook(cook_id, run_id);
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("attempt");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(RunExecutionState::Failed);
            record.metadata["cook_id"] = json!(cook_id);
        })
        .expect("admission failure");

        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        store
            .record_cook_attempt(cook_id, 1, run_id)
            .expect("index attempt");
        homeboy::agents::agent_task_service::finish_cook_terminal(&store, cook_id)
            .expect("settle after driver error");

        assert_eq!(observation_row(run_id).status, "fail");
    });
}

/// A terminal candidate-recoverable Cook attempt whose outcome holds no
/// immutable candidate, with a local continuation placement decision.
/// `runtime_generation` overrides the Homeboy build the recipe records.
fn persist_candidateless_cook(cook_id: &str, run_id: &str, runtime_generation: Option<&str>) {
    let plan = AgentTaskPlan::new(
        "cook-legacy-null-model-plan",
        vec![serde_json::from_value(json!({
            "task_id": "provider",
            "executor": { "backend": "fixture" },
            "instructions": "legacy candidate"
        }))
        .expect("provider task")],
    );
    let options = homeboy::agents::agent_task_service::CookRequest {
        identity: homeboy::agents::agent_task_service::CookIdentity {
            cook_id: cook_id.to_string(),
            initial_run_id: run_id.to_string(),
            initial_plan: plan.clone(),
        },
        workspace: homeboy::agents::agent_task_service::CookWorkspace {
            to_worktree: "fixture@legacy-null-model".to_string(),
            source_worktree_path: None,
            task_base_sha: None,
            source_refs: Vec::new(),
        },
        provider_transport: homeboy::agents::agent_task_service::CookProviderTransport {
            provider_invocation: None,
            attempt_dispatcher: None,
        },
        gates: Default::default(),
        retry_policy: homeboy::agents::agent_task_service::CookRetryPolicy { max_attempts: 1 },
        finalization: homeboy::agents::agent_task_service::CookFinalization {
            publish_mode: Default::default(),
            publish_incomplete_draft: false,
            no_finalize: true,
            draft_pr: false,
            base: "main".to_string(),
            head: None,
            title: "Legacy candidate".to_string(),
            commit_message: "Legacy candidate".to_string(),
            protected_branches: Vec::new(),
        },

        harvest_context:
            homeboy::agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()
                .expect("harvest context"),
    };
    homeboy::agents::agent_task_service::persist_initial_recipe(&options)
        .expect("persist legacy recipe");
    agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit legacy attempt");
    agent_task_lifecycle::record_cook_attempt_in_store(&test_lifecycle_store(), cook_id, 1, run_id)
        .expect("bind attempt to recipe");
    agent_task_lifecycle::record_run_aggregate(
        run_id,
        &plan,
        &AgentTaskAggregate {
            schema: "homeboy/agent-task-aggregate/v1".to_string(),
            plan_id: plan.plan_id.clone(),
            totals: Default::default(),
            outcomes: vec![AgentTaskOutcome {
                task_id: "provider".to_string(),
                status: AgentTaskOutcomeStatus::CandidateRecoverable,
                summary: Some("legacy candidate".to_string()),
                ..Default::default()
            }],
            events: Vec::new(),
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: Default::default(),
        },
    )
    .expect("persist terminal legacy candidate");
    let identity = homeboy_lab_contract::ExecutionPlacementIdentity {
        repository: "fixture".to_string(),
        workspace: "fixture".to_string(),
        task: "provider".to_string(),
        candidate: None,
        base: None,
    };
    test_lifecycle_store()
        .adopt_execution_placement(
            run_id,
            &homeboy_lab_contract::ExecutionPlacementDecision::controller_local(
                "fixture",
                "v1",
                identity,
                homeboy_lab_contract::Placement::Local,
            ),
            homeboy::agents::agent_task_lifecycle::ExecutionPlacementSource::Route,
        )
        .expect("persist local continuation placement");
    if let Some(runtime_generation) = runtime_generation {
        let recipe_path = homeboy::core::paths::homeboy_data()
            .expect("data root")
            .join("agent-task-cooks")
            .join(cook_id)
            .join("recipe.json");
        let mut recipe: Value =
            serde_json::from_slice(&std::fs::read(&recipe_path).expect("read persisted recipe"))
                .expect("parse persisted recipe");
        recipe["runtime_generation"] = runtime_generation.into();
        std::fs::write(
            &recipe_path,
            serde_json::to_vec_pretty(&recipe).expect("encode recipe"),
        )
        .expect("persist recipe recorded by an older build");
    }
}

/// #16441: a Cook recorded by an older Homeboy build is not pinned to it.
/// Continuation preflight passes its recipe phase and the recipe reconstructs
/// through the same strict dispatcher-bound path continuation and retry use.
#[test]
fn recover_preflight_admits_a_candidate_recorded_by_an_older_homeboy_build() {
    with_temp_home(|| {
        let cook_id = "cook-older-runtime";
        let run_id = "cook-older-runtime-attempt-1";
        let older = "homeboy 0.433.16+880cf5ac";
        persist_candidateless_cook(cook_id, run_id, Some(older));
        let recipe =
            homeboy::agents::agent_task_service::load_recipe(cook_id).expect("load older recipe");
        assert_eq!(recipe.runtime_generation, older);
        assert_ne!(older, homeboy::core::build_identity::current().display);

        let (probe, _) = super::super::run::preflight_continue_cook(CookContinueArgs {
            cook_or_attempt_id: cook_id.to_string(),
            rearm: false,
            timeout_ms: None,
            backend: None,
            selector: None,
            model: None,
            acknowledge_model_override: false,
            full: false,
        })
        .expect("continuation preflight reports its phases");
        let phases = probe["phases"].as_array().expect("phases");
        assert!(
            phases
                .iter()
                .any(|phase| phase["phase"] == "recipe" && phase["status"] == "passed"),
            "{probe:#}"
        );
        assert!(
            phases
                .iter()
                .all(|phase| phase["phase"] != "recipe" || phase["status"] == "passed"),
            "the recipe phase must not block on the recorded runtime: {probe:#}"
        );
        assert!(!probe.to_string().contains("pinned to Homeboy runtime"));

        let transport = homeboy::agents::agent_task_service::cook_attempt_transport(
            &recipe,
            run_id,
            None,
            &|_| Ok(None),
        )
        .expect("recorded local transport");
        let options =
            homeboy::agents::agent_task_service::cook_attempt_request(&recipe, run_id, &transport)
                .expect("an older build's recipe reconstructs");
        assert_eq!(options.identity.cook_id, cook_id);
        assert_eq!(options.identity.initial_run_id, run_id);
        assert_eq!(
            homeboy::agents::agent_task_service::load_recipe(cook_id)
                .expect("recipe remains")
                .runtime_generation,
            older,
            "runtime_generation stays recorded as provenance"
        );
    });
}

/// A terminal attempt whose candidate continuation refuses has no recovery
/// step: `recover` performs nothing and its summary names the refusal
/// instead of planning a continuation that fails admission (#16441).
#[test]
fn recover_without_admissible_candidate_plans_no_step_and_names_the_refusal() {
    with_temp_home(|| {
        let cook_id = "cook-blocked-recover-summary";
        let run_id = "cook-blocked-recover-summary-attempt-1";
        persist_candidateless_cook(cook_id, run_id, None);
        let performer = FixtureCookRecoveryPerformer {
            executor: Arc::new(CountingCookExecutor::default()),
            ..Default::default()
        };
        let (probe, exit_code) = super::super::recover::recover_with(
            super::super::RecoverArgs {
                id: cook_id.to_string(),
                ..Default::default()
            },
            &performer,
        )
        .expect("recover reports its step");
        assert_eq!(performer.executor.executions.load(Ordering::SeqCst), 0);
        assert_eq!(exit_code, 1, "{probe:#}");
        assert_eq!(probe["step"]["kind"], "none", "{probe:#}");
        let blocker = "non-recoverable: outcome has no immutable candidate";
        assert_eq!(probe["failure"]["code"], "agent_task.recover_no_step");
        assert!(
            probe["failure"]["message"]
                .as_str()
                .expect("declared cause")
                .contains(blocker),
            "{probe:#}"
        );

        let response = crate::commands::utils::response::cli_response_for_json_result_for_identity(
            &Ok(probe),
            exit_code,
            &crate::commands::utils::response::CommandIdentity::with_operation(
                "agent-task",
                "recover",
            ),
            None,
        );
        let response = serde_json::to_value(response).expect("serialize response");
        let summary = response["summary"].as_str().expect("summary");
        assert!(summary.contains(blocker), "{summary}");
        assert!(
            !summary.contains("without reporting a failure cause"),
            "{summary}"
        );
    });
}

#[test]
fn continuation_preflight_rejects_legacy_patch_only_terminal_candidate() {
    with_temp_home(|| {
        let cook_id = "cook-legacy-null-model";
        let run_id = "cook-legacy-null-model-attempt-1";
        persist_candidateless_cook(cook_id, run_id, None);
        let before = filesystem_snapshot(&homeboy::core::paths::homeboy_data().expect("data root"));
        let (report, exit_code) = super::super::run::preflight_continue_cook(CookContinueArgs {
            cook_or_attempt_id: cook_id.to_string(),
            rearm: false,
            timeout_ms: None,
            backend: None,
            selector: None,
            model: None,
            acknowledge_model_override: false,
            full: false,
        })
        .expect("preflight reports provenance rejection");

        assert_eq!(exit_code, 1);
        assert_eq!(report["admitted"], false);
        assert_eq!(report["run_id"], run_id);
        assert_eq!(report["selected_attempt"]["run_id"], run_id);
        assert_eq!(
            report["continuation_command"],
            format!("homeboy --placement local agent-task recover {run_id}")
        );
        assert_eq!(
            report["failure_context"]["next_action"]["command"],
            format!("homeboy --placement local agent-task recover {run_id}")
        );
        assert!(
            report["failure_context"]["diagnostic"]["message"]
                .as_str()
                .expect("concrete blocker")
                .contains("non-recoverable: outcome has no immutable candidate"),
            "{report:#}"
        );
        assert_eq!(report["evidence_refs"][0]["run_id"], run_id);
        assert!(!report.to_string().contains("<run-id>"));
        assert_eq!(
            filesystem_snapshot(&homeboy::core::paths::homeboy_data().expect("data root")),
            before
        );
        let (probe, _) = recover_preflight_probe(cook_id);
        // Recovery plans from the same candidate admission, so it names no
        // continuation this preflight refuses.
        assert_eq!(probe["status"], "candidate_recoverable");
        assert_eq!(probe["step"]["kind"], "none", "{probe:#}");
        assert!(probe["step"]["reason"]
            .as_str()
            .expect("reason")
            .contains("non-recoverable: outcome has no immutable candidate"));
        assert_eq!(
            filesystem_snapshot(&homeboy::core::paths::homeboy_data().expect("data root")),
            before
        );
        use fs4::fs_std::FileExt;
        use std::io::Write;
        let driver_dir = homeboy::core::paths::homeboy_data()
            .expect("data root")
            .join("agent-task-cooks")
            .join(cook_id);
        std::fs::create_dir_all(&driver_dir).expect("driver lock directory");
        let mut driver_lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(driver_dir.join("driver.lock"))
            .expect("open Cook driver lock");
        write!(driver_lock, "{}", std::process::id()).expect("record driver PID");
        driver_lock
            .lock_exclusive()
            .expect("hold the live child Cook driver lock");
        test_lifecycle_store()
            .mutate_record(run_id, |record| {
                record.metadata["provider_executions"] = json!([{
                    "state": "succeeded",
                    "task_id": "provider"
                }]);
                record.set_runner_pid_for_test(std::process::id());
                true
            })
            .expect("persist live Cook owner");
        let (live_report, live_exit_code) =
            super::super::run::preflight_continue_cook(CookContinueArgs {
                cook_or_attempt_id: cook_id.to_string(),
                rearm: false,
                timeout_ms: None,
                backend: None,
                selector: None,
                model: None,
                acknowledge_model_override: false,
                full: false,
            })
            .expect("live owner preflight reports denial");
        assert_eq!(live_exit_code, 1);
        assert_eq!(live_report["admitted"], false);
        assert_eq!(
            live_report["failure_context"]["diagnostic"]["details"]["continuation_admission"]
                ["first_authoritative_denial"],
            "live_owner_in_progress"
        );
        assert!(live_report["continuation_command"].is_null());
        assert!(live_report["failure_context"]["next_action"]["command"].is_null());
        let bounded =
            super::super::status::bounded_full_operation_report(report.clone(), "recover");
        assert_eq!(bounded["run_id"], run_id);
        assert_eq!(
            bounded["actionable"]["next_action"]["command"],
            format!("homeboy --placement local agent-task recover {run_id}")
        );
        assert!(bounded["actionable"]["blocker"]
            .as_str()
            .expect("bounded concrete blocker")
            .contains("non-recoverable: outcome has no immutable candidate"));
        assert_eq!(bounded["evidence_refs"][0]["run_id"], run_id);
        assert!(!bounded.to_string().contains("<run-id>"));
        assert_eq!(
            report["phases"]
                .as_array()
                .expect("phases")
                .last()
                .expect("blocked")["phase"],
            "candidate_admission"
        );
        assert!(report["phases"]
            .as_array()
            .expect("phases")
            .last()
            .expect("blocked")["message"]
            .as_str()
            .expect("message")
            .contains("non-recoverable: outcome has no immutable candidate"));
    });
}

#[test]
fn continuation_preflight_bypasses_model_provenance_for_retryable_pre_execution_attempt() {
    with_temp_home(|| {
        let workspace = tempfile::tempdir().expect("workspace");
        init_runtime_component_checkout(workspace.path());
        let cook_id = "cook-pre-execution-null-model";
        let run_id = "cook-pre-execution-null-model-attempt-1";
        let plan = test_plan();
        let options = homeboy::agents::agent_task_service::CookRequest {
            identity: homeboy::agents::agent_task_service::CookIdentity {
                cook_id: cook_id.to_string(),
                initial_run_id: run_id.to_string(),
                initial_plan: plan.clone(),
            },
            workspace: homeboy::agents::agent_task_service::CookWorkspace {
                to_worktree: "fixture@pre-execution-null-model".to_string(),
                source_worktree_path: Some(workspace.path().to_path_buf()),
                task_base_sha: None,
                source_refs: Vec::new(),
            },
            provider_transport: homeboy::agents::agent_task_service::CookProviderTransport {
                provider_invocation: None,
                attempt_dispatcher: None,
            },
            gates: Default::default(),
            retry_policy: homeboy::agents::agent_task_service::CookRetryPolicy { max_attempts: 2 },
            finalization: homeboy::agents::agent_task_service::CookFinalization {
                publish_mode: Default::default(),
                publish_incomplete_draft: false,
                no_finalize: true,
                draft_pr: false,
                base: "main".to_string(),
                head: None,
                title: "Pre-execution retry".to_string(),
                commit_message: "Pre-execution retry".to_string(),
                protected_branches: Vec::new(),
            },
            harvest_context: homeboy::agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()
                .expect("harvest context"),
        };
        homeboy::agents::agent_task_service::persist_initial_recipe(&options)
            .expect("persist recipe");
        let recipe_path = homeboy::core::paths::homeboy_data()
            .expect("data root")
            .join("agent-task-cooks")
            .join(cook_id)
            .join("recipe.json");
        let mut persisted_recipe: Value =
            serde_json::from_slice(&std::fs::read(&recipe_path).expect("read persisted recipe"))
                .expect("parse persisted recipe");
        persisted_recipe["runtime_generation"] = "homeboy 0.1.0+historical".into();
        persisted_recipe["promotion_transport"]["attempt_dispatch"] = json!({ "kind": "local" });
        std::fs::write(
            &recipe_path,
            serde_json::to_vec_pretty(&persisted_recipe).expect("encode historical recipe"),
        )
        .expect("persist historical local recipe");
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .expect("bind attempt to Cook");
        agent_task_lifecycle::record_pre_execution_failure(
            run_id,
            &plan,
            "local_retry_supervisor",
            &Error::internal_unexpected("launcher exited before provider execution"),
        )
        .expect("record legacy pre-execution failure without retryable metadata");
        let (report, exit_code) = super::super::run::preflight_continue_cook(CookContinueArgs {
            cook_or_attempt_id: cook_id.to_string(),
            rearm: false,
            timeout_ms: None,
            backend: None,
            selector: None,
            model: None,
            acknowledge_model_override: false,
            full: false,
        })
        .expect("preflight evaluates pre-execution retry");

        assert_eq!(exit_code, 0, "{report:#}");
        assert_eq!(report["admitted"], true);
        assert_eq!(report["pre_dispatch_admitted"], true);
        assert_eq!(report["status"], "admitted");
        assert_eq!(report["execution_required"], true);
        assert_eq!(report["selected_attempt"]["run_id"], run_id);
        let phases = report["phases"].as_array().expect("phases");
        assert!(phases
            .iter()
            .all(|phase| phase["phase"] != "model_provenance"));
        assert_eq!(
            phases.last().expect("execution boundary")["phase"],
            "execution_only",
            "{report:#}"
        );
    });
}

#[test]
fn cook_retry_run_recovers_a_historical_transport_recipe_after_zero_provider_executions() {
    with_temp_home(|| {
        let root = tempfile::tempdir().expect("workspace root");
        let primary = root.path().join("primary");
        let workspace = root.path().join("runtime-recovery");
        std::fs::create_dir(&primary).expect("create primary checkout");
        init_runtime_component_checkout(&primary);
        let remote_status = std::process::Command::new("git")
            .args([
                "-C",
                primary.to_str().expect("UTF-8 primary path"),
                "remote",
                "add",
                "origin",
                primary.to_str().expect("UTF-8 primary path"),
            ])
            .status()
            .expect("git remote command runs");
        assert!(remote_status.success(), "configure fixture origin");
        let worktree_status = std::process::Command::new("git")
            .args([
                "-C",
                primary.to_str().expect("UTF-8 primary path"),
                "worktree",
                "add",
                "-b",
                "fixture-runtime-recovery",
                workspace.to_str().expect("UTF-8 worktree path"),
            ])
            .status()
            .expect("git worktree command runs");
        assert!(worktree_status.success(), "create linked worktree");
        let cook_id = "cook-pre-execution-runtime-recovery";
        let run_id = "cook-pre-execution-runtime-recovery-attempt-1";
        let plan = AgentTaskPlan::new(
            "cook-pre-execution-runtime-recovery-plan",
            vec![serde_json::from_value(json!({
                "task_id": "provider",
                "executor": { "backend": "fixture", "model": "fixture-model" },
                "instructions": "recover with the current controller runtime",
                "workspace": { "root": &workspace }
            }))
            .expect("provider task")],
        );
        let options = homeboy::agents::agent_task_service::CookRequest {
            identity: homeboy::agents::agent_task_service::CookIdentity {
                cook_id: cook_id.to_string(),
                initial_run_id: run_id.to_string(),
                initial_plan: plan.clone(),
            },
            workspace: homeboy::agents::agent_task_service::CookWorkspace {
                // The recovery must use the same verified linked worktree rather
                // than an unregistered legacy handle.
                to_worktree: workspace.to_string_lossy().into_owned(),
                source_worktree_path: Some(workspace.clone()),
                task_base_sha: None,
                source_refs: Vec::new(),
            },
            provider_transport: homeboy::agents::agent_task_service::CookProviderTransport {
                provider_invocation: None,
                attempt_dispatcher: None,
            },
            gates: Default::default(),
            retry_policy: homeboy::agents::agent_task_service::CookRetryPolicy { max_attempts: 1 },
            finalization: homeboy::agents::agent_task_service::CookFinalization {
                publish_mode: Default::default(),
                publish_incomplete_draft: false,
                no_finalize: true,
                draft_pr: false,
                base: "main".to_string(),
                head: None,
                title: "Pre-execution runtime recovery".to_string(),
                commit_message: "Pre-execution runtime recovery".to_string(),
                protected_branches: Vec::new(),
            },
            harvest_context: homeboy::agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()
                .expect("harvest context"),
        };
        homeboy::agents::agent_task_service::persist_initial_recipe(&options)
            .expect("persist recipe");
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .expect("bind attempt to Cook");
        agent_task_lifecycle::record_pre_execution_failure(
            run_id,
            &plan,
            "local_retry_supervisor",
            &Error::internal_unexpected("launcher exited before provider execution")
                .with_retryable(true),
        )
        .expect("record retryable pre-execution failure");
        let recipe_path = homeboy::core::paths::homeboy_data()
            .expect("data root")
            .join("agent-task-cooks")
            .join(cook_id)
            .join("recipe.json");
        let mut persisted_recipe: Value =
            serde_json::from_slice(&std::fs::read(&recipe_path).expect("read persisted recipe"))
                .expect("parse persisted recipe");
        persisted_recipe["runtime_generation"] = "homeboy 0.1.0+historical".into();
        persisted_recipe["promotion_transport"]["attempt_dispatch"] = json!({ "kind": "lab" });
        std::fs::write(
            &recipe_path,
            serde_json::to_vec_pretty(&persisted_recipe).expect("encode historical recipe"),
        )
        .expect("persist historical transport recipe");
        let executor = Arc::new(CountingCookExecutor::default());
        let dispatcher = Arc::new(CountingCookDispatcher::default());
        let (_, _) = retry_with(
            RetryArgs {
                run_id: run_id.to_string(),
                new_run_id: None,
                run: false,
                force: false,
                idempotency_key: Some("historical-retry-1".to_string()),
            },
            executor.clone(),
        )
        .expect("queued retry recovers under the current runtime");

        let recipe = homeboy::agents::agent_task_service::load_recipe(cook_id).unwrap();
        let exit_code = execute_retry_step_fixture(
            &recipe.attempts.last().unwrap().run_id,
            executor.clone(),
            |_| Ok(Some(dispatcher.clone())),
        )
        .unwrap();
        let retried = serde_json::to_value(
            agent_task_lifecycle::exact_record(&recipe.attempts.last().unwrap().run_id).unwrap(),
        )
        .unwrap();
        // This transport fixture returns without publishing an aggregate.
        // The exact child reports that controller diagnostic; it does not
        // synthesize a provider result or replay the old runtime.
        assert_eq!(exit_code, 1, "{retried:#?}");
        assert!(
            retried["metadata"]["cook_controller_failure"]["message"]
                .as_str()
                .unwrap()
                .contains("has no aggregate artifact yet"),
            "{retried:#?}"
        );
        assert_eq!(
            dispatcher.prepared.load(Ordering::SeqCst),
            1,
            "the current transport must be revalidated before recovery: {retried:#?}"
        );
        assert_eq!(dispatcher.dispatched.load(Ordering::SeqCst), 1);
        let recipe = homeboy::agents::agent_task_service::load_recipe(cook_id)
            .expect("read recovered recipe");
        let recovered = test_lifecycle_store()
            .read_record(&recipe.attempts.last().expect("replacement attempt").run_id)
            .expect("read recovered replacement");
        assert_eq!(recovered.metadata["retry_of"], run_id);
        assert_eq!(recovered.provider_executions_consumed(), 0);
        assert!(recovered
            .metadata
            .get("controller_runtime_recovery")
            .is_none());
        assert_eq!(
            recovered.metadata["controller_identity"],
            homeboy::core::build_identity::current().display
        );
    });
}

#[test]
fn diagnose_full_preserves_durable_promotion_io_details() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-promotion-io";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id))
            .expect("persist promotion attempt");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["cook_operation_claims"] = json!([{
                "operation_key": format!("promote:{run_id}"),
                "state": "failed",
                "result": {
                    "status": "failed",
                    "code": "internal.io_error",
                    "message": "IO error",
                    "details": {
                        "context": "hydrate Rust gate cache",
                        "path": "/tmp/promotion-verification/gate-1",
                        "source_error": "rustup proxy must live under CARGO_HOME"
                    },
                    "deepest_cause": {
                        "code": "internal.io_error",
                        "message": "IO error"
                    }
                }
            }]);
        })
        .expect("persist promotion I/O failure");

        let (diagnosis, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: true,
        })
        .expect("diagnose persists promotion I/O details");

        assert_eq!(exit_code, 0);
        assert_eq!(diagnosis["root_cause"]["class"], "internal.io_error");
        assert_eq!(
            diagnosis["root_cause"]["details"],
            json!({
                "context": "hydrate Rust gate cache",
                "path": "/tmp/promotion-verification/gate-1",
                "source_error": "rustup proxy must live under CARGO_HOME"
            })
        );
    });
}

#[test]
fn diagnose_prioritizes_the_current_gate_denial_after_a_repaired_controller_failure() {
    with_temp_home(|| {
        let cook_id = "cook-diagnose-current-gate";
        let run_id = "run-cli-diagnose-current-gate";
        let options = homeboy::agents::agent_task_service::CookRequest {
            identity: homeboy::agents::agent_task_service::CookIdentity {
                cook_id: cook_id.to_string(),
                initial_run_id: run_id.to_string(),
                initial_plan: test_plan(),
            },
            workspace: homeboy::agents::agent_task_service::CookWorkspace {
                to_worktree: "fixture@diagnose-current-gate".to_string(),
                source_worktree_path: None,
                task_base_sha: None,
                source_refs: Vec::new(),
            },
            provider_transport: homeboy::agents::agent_task_service::CookProviderTransport {
                provider_invocation: None,
                attempt_dispatcher: None,
            },
            gates: Default::default(),
            retry_policy: homeboy::agents::agent_task_service::CookRetryPolicy { max_attempts: 2 },
            finalization: homeboy::agents::agent_task_service::CookFinalization {
                publish_mode: Default::default(),
                publish_incomplete_draft: false,
                no_finalize: true,
                draft_pr: false,
                base: "main".to_string(),
                head: None,
                title: "Diagnose current gate".to_string(),
                commit_message: "Diagnose current gate".to_string(),
                protected_branches: Vec::new(),
            },
            harvest_context: homeboy::agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()
                .expect("harvest context"),
        };
        homeboy::agents::agent_task_service::persist_initial_recipe(&options)
            .expect("persist Cook recipe");
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id))
            .expect("persist initial controller attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            run_id,
        )
        .expect("record Cook attempt");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["cook_controller_failure"] = json!({
                "code": "provider.to_worktree_failed",
                "message": "the original provider could not resolve the worktree"
            });
        })
        .expect("persist original controller failure");

        // The repaired continuation applied its candidate, then a later gate
        // denial became the durable lifecycle authority.
        agent_task_lifecycle::record_promotion(
            run_id,
            json!({
                "schema": "homeboy/agent-task-promotion-report/v1",
                "status": "applied",
            }),
        )
        .expect("persist applied candidate");
        agent_task_lifecycle::record_promotion(
            run_id,
            json!({
                "schema": "homeboy/agent-task-promotion-report/v1",
                "status": "gate_failed",
                "deterministic_gates": [{
                    "name": "cargo test -p homeboy-cli",
                    "status": "failed",
                    "message": "gate proof failed"
                }]
            }),
        )
        .expect("persist gate failure");

        let (diagnosis, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: true,
        })
        .expect("diagnose current lifecycle denial");

        assert_eq!(exit_code, 0);
        assert_eq!(
            diagnosis["root_cause"]["class"],
            "agent_task.promotion_gate_failed"
        );
        assert_eq!(
            diagnosis["root_cause"]["message"],
            "deterministic gate `cargo test -p homeboy-cli` failed: gate proof failed"
        );
    });
}

#[test]
fn diagnose_drops_heartbeat_noise_when_the_provider_succeeded_and_no_gate_ran() {
    with_temp_home(|| {
        // The gate-priority path already covers a recorded gate failure. This
        // covers the case that path cannot reach: a provider that exited 0
        // leaving only progress heartbeats, and no promotion gate at all.
        // Without the stream-noise rejection the heartbeat excerpt becomes the
        // reported root cause, which is the shape observed in production
        // (#14735).
        let evidence_dir = tempfile::tempdir().expect("evidence dir");
        let stream_path = evidence_dir.path().join("executor.stdout");
        std::fs::write(
            &stream_path,
            "{\"category\":\"command.completed\",\"latest_activity_at\":\"2026-01-01T00:00:00Z\"}\n{\"category\":\"command.completed\",\"latest_activity_at\":\"2026-01-01T00:00:01Z\"}",
        )
        .expect("write heartbeat stream");
        let evidence_path = evidence_dir.path().join("executor-result.json");
        std::fs::write(
            &evidence_path,
            serde_json::to_string(&json!({
                "diagnostics": [{
                    "class": "provider",
                    "message": "Pi CLI exited with status 0."
                }],
                "stdout_uri": format!("file://{}", stream_path.display()),
            }))
            .expect("evidence json"),
        )
        .expect("write evidence");

        let run_id = "run-cli-diagnose-stream-noise-without-a-gate";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(ExecutorInputEvidenceExecutor {
                evidence_uris: vec![format!("file://{}", evidence_path.display())],
            }),
        )
        .expect("run completed with a succeeded provider outcome");

        let (diagnosis, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        assert_ne!(
            diagnosis["root_cause"]["class"], "provider.process_stream",
            "heartbeat noise was reported as the root cause: {diagnosis}"
        );
    });
}

#[test]
fn diagnose_reads_no_change_gate_results_as_the_current_denial() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-no-change-gate";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("persist attempt");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["cook_controller_failure"] = json!({
                "code": "provider.stale_failure",
                "message": "resolved controller failure"
            });
        })
        .expect("persist stale controller failure");
        agent_task_lifecycle::record_promotion(
            run_id,
            json!({
                "schema": "homeboy/agent-task-promotion-report/v1",
                "status": "no_changes_gate_failed",
                "gate_results": [{
                    "id": "gate-1",
                    "name": "cargo test --locked",
                    "kind": "command",
                    "status": "failed",
                    "message": "no-change gate proof failed"
                }]
            }),
        )
        .expect("persist no-change gate failure");

        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: true,
        })
        .expect("diagnose no-change gate failure");

        assert_eq!(
            diagnosis["root_cause"]["class"],
            "agent_task.promotion_gate_failed"
        );
        // The root cause is the delivery blocker: it names the failing step
        // as well as the gate's own summary.
        assert_eq!(
            diagnosis["root_cause"]["message"],
            "deterministic gate `gate-1` failed: no-change gate proof failed"
        );
        assert_eq!(
            diagnosis["root_cause"]["details"]["gate_results"][0]["id"],
            "gate-1"
        );
    });
}

#[test]
fn diagnose_names_the_gate_not_the_successful_provider_stream_noise() {
    with_temp_home(|| {
        let evidence_dir = tempfile::tempdir().expect("evidence dir");
        let stream_path = evidence_dir.path().join("executor.stdout");
        std::fs::write(
            &stream_path,
            "{\"category\":\"command.completed\",\"latest_activity_at\":\"2026-01-01T00:00:00Z\"}\n{\"category\":\"command.completed\",\"latest_activity_at\":\"2026-01-01T00:00:01Z\"}",
        )
        .expect("write heartbeat stream");
        let evidence_path = evidence_dir.path().join("executor-result.json");
        std::fs::write(
            &evidence_path,
            serde_json::to_string(&json!({
                "diagnostics": [{
                    "class": "provider",
                    "message": "Pi CLI exited with status 0."
                }],
                "stdout_uri": format!("file://{}", stream_path.display()),
            }))
            .expect("evidence json"),
        )
        .expect("write evidence");

        let run_id = "run-cli-diagnose-gate-over-successful-stream";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(ExecutorInputEvidenceExecutor {
                evidence_uris: vec![format!("file://{}", evidence_path.display())],
            }),
        )
        .expect("run completed with a succeeded provider outcome");
        agent_task_lifecycle::record_promotion(
            run_id,
            json!({
                "schema": "homeboy/agent-task-promotion-report/v1",
                "status": "gate_failed",
                "deterministic_gates": [{
                    "name": "cargo test -p homeboy-cli",
                    "status": "failed",
                    "message": "gate proof failed"
                }]
            }),
        )
        .expect("persist gate failure after a successful provider");

        let (diagnosis, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        // The provider exited 0 and only heartbeat noise came from its
        // process stream; the deterministic gate that actually failed after
        // the provider succeeded must be named, never a slice of the
        // progress-event stream (#14735).
        assert_eq!(
            diagnosis["root_cause"]["class"],
            "agent_task.promotion_gate_failed"
        );
        assert_eq!(
            diagnosis["root_cause"]["message"],
            "deterministic gate `cargo test -p homeboy-cli` failed: gate proof failed"
        );
        assert_ne!(diagnosis["root_cause"]["class"], "provider.process_stream");
    });
}

#[test]
fn logs_carry_gate_lifecycle_events_for_a_run_that_reached_the_gate_phase() {
    with_temp_home(|| {
        let run_id = "run-cli-logs-gate-lifecycle";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("persist attempt");
        agent_task_lifecycle::record_promotion(
            run_id,
            json!({
                "schema": "homeboy/agent-task-promotion-report/v1",
                "status": "gate_failed",
                "deterministic_gates": [{
                    "id": "gate-cargo-test",
                    "status": "failed",
                    "command": ["cargo", "test", "-p", "homeboy-cli"],
                    "exit_code": 101,
                    "failure_evidence": {
                        "classification": "candidate_code",
                        "summary": "2 tests failed",
                        "command": "cargo test -p homeboy-cli",
                        "exit_code": 101,
                        "stdout_tail": "test result: FAILED. 2 failed",
                        "stderr_tail": "",
                        "agent_feedback": "2 tests failed"
                    }
                }]
            }),
        )
        .expect("persist gate failure");

        let (value, exit_code) = logs(RunsLogsArgs {
            run_id: run_id.to_string(),
            cursor: None,
            from_start: false,
            include_heartbeats: false,
        })
        .expect("logs resolve");

        assert_eq!(exit_code, 0);
        let kinds: Vec<&str> = value["events"]
            .as_array()
            .expect("events array")
            .iter()
            .filter_map(|event| event["kind"].as_str())
            .collect();
        // The phase that failed the run must be present in its own log
        // (#14735): a gate start, a per-gate result, and a terminal outcome.
        assert!(
            kinds.contains(&"gate.started"),
            "expected a gate.started event, got {kinds:?}"
        );
        assert!(
            kinds.contains(&"gate.result"),
            "expected a gate.result event, got {kinds:?}"
        );
        assert!(
            kinds.contains(&"gate.failed"),
            "expected a gate.failed terminal event, got {kinds:?}"
        );
        let result_event = value["events"]
            .as_array()
            .expect("events array")
            .iter()
            .find(|event| event["kind"] == "gate.result")
            .expect("gate.result event");
        assert_eq!(result_event["data"]["gate"], "gate-cargo-test");
        assert_eq!(
            result_event["data"]["output"]["stdout_tail"],
            "test result: FAILED. 2 failed"
        );
    });
}

#[test]
fn diagnose_names_the_real_gate_command_and_failure_summary_from_a_production_shaped_report() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-production-shaped-gate";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("persist attempt");
        agent_task_lifecycle::record_promotion(
            run_id,
            json!({
                "schema": "homeboy/agent-task-promotion-report/v1",
                "status": "gate_failed",
                // The real `AgentTaskGateReport` shape has no `name`/`message`
                // fields: naming and the human summary live under `id` and
                // `failure_evidence`. A gate report with only these fields
                // must still name the gate and its failure, not fall back to
                // the generic "deterministic gate" placeholder (#14735).
                "deterministic_gates": [{
                    "id": "gate-cargo-test",
                    "status": "failed",
                    "command": ["cargo", "test", "-p", "homeboy-cli"],
                    "exit_code": 101,
                    "failure_evidence": {
                        "classification": "candidate_code",
                        "summary": "2 tests failed",
                        "command": "cargo test -p homeboy-cli",
                        "exit_code": 101,
                        "stdout_tail": "test result: FAILED. 2 failed",
                        "stderr_tail": "",
                        "agent_feedback": "2 tests failed"
                    }
                }]
            }),
        )
        .expect("persist production-shaped gate failure");

        let (diagnosis, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: true,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        assert_eq!(
            diagnosis["root_cause"]["class"],
            "agent_task.promotion_gate_failed"
        );
        assert_eq!(
            diagnosis["root_cause"]["message"],
            "deterministic gate `gate-cargo-test` failed: 2 tests failed"
        );
        assert!(
            diagnosis["root_cause"]["message"]
                .as_str()
                .unwrap()
                .contains("2 tests failed"),
            "root cause must name the actual gate failure, not a generic placeholder"
        );
        // The gate's own output must be resolvable from the diagnosis, not
        // just its message.
        assert_eq!(
            diagnosis["root_cause"]["details"]["deterministic_gates"][0]["failure_evidence"]
                ["stdout_tail"],
            "test result: FAILED. 2 failed"
        );
    });
}

#[test]
fn diagnose_prioritizes_current_finalization_failure_over_controller_history() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-finalization-failure";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("persist attempt");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["cook_controller_failure"] = json!({
                "code": "provider.to_worktree_failed",
                "message": "resolved controller failure"
            });
            homeboy_agents::agent_task_service::set_cook_delivery_artifact_for_test(
                &mut record.metadata,
                "/promotion",
                json!({ "status": "applied" }),
            );
            homeboy_agents::agent_task_service::set_cook_delivery_artifact_for_test(
                &mut record.metadata,
                "/finalization",
                json!({
                    "status": "failed",
                    "code": "finalization.pr_create_failed",
                    "message": "pull request creation was denied"
                }),
            );
        })
        .expect("persist finalization failure");

        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: true,
        })
        .expect("diagnose finalization failure");

        assert_eq!(
            diagnosis["root_cause"]["class"],
            "finalization.pr_create_failed"
        );
        assert_eq!(
            diagnosis["root_cause"]["message"],
            "pull request creation was denied"
        );
    });
}

#[test]
fn moving_base_blocker_is_the_reported_reason_without_a_finalization() {
    // #15017: a moving-base stop with no finalization must report the base
    // conflict, not a generic "not applied, verified and published".
    with_temp_home(|| {
        let run_id = "run-cli-moving-base-blocker";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("persist attempt");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(RunExecutionState::CandidateRecoverable);
            homeboy_agents::agent_task_service::set_cook_delivery_artifact_for_test(
                &mut record.metadata,
                "/promotion",
                json!({
                    "status": "applied",
                    "task_id": "task-a",
                    "deterministic_gates": [{ "id": "cargo-test", "status": "succeeded" }]
                }),
            );
            homeboy_agents::agent_task_service::record_cook_delivery_blocker_for_test(
                &mut record.metadata,
                homeboy_agents::agent_task_service::CookDeliveryBlockerCode::BaseConflict,
                "origin/main moved and src/lib.rs no longer applies cleanly",
                Some("homeboy agent-task recover run-cli-moving-base-blocker"),
            );
        })
        .expect("persist moving-base blocker");

        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: true,
        })
        .expect("diagnose moving-base blocker");
        assert_eq!(
            diagnosis["root_cause"]["class"],
            "cook_delivery.base_conflict"
        );
        assert_eq!(
            diagnosis["root_cause"]["message"],
            "origin/main moved and src/lib.rs no longer applies cleanly"
        );
        let expected = "base_conflict: origin/main moved and src/lib.rs no longer applies cleanly; next: homeboy agent-task recover run-cli-moving-base-blocker";
        assert_eq!(diagnosis["cook_verdict"]["reason"], expected);

        let (status_value, _) = status(StatusArgs {
            run_id: run_id.to_string(),
            exact: true,
            ..Default::default()
        })
        .expect("status moving-base blocker");
        assert_eq!(status_value["blocker"]["code"], "base_conflict");
        assert_eq!(status_value["reason"], expected);
    });
}

#[test]
fn diagnose_projects_missing_runner_pid_without_an_aggregate_and_keeps_replay_readiness() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-missing-runner-pid";
        let mut plan = test_plan();
        plan.tasks[0].workspace.root = Some("/runner/workspace/homeboy".to_string());
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("persist attempt");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(RunExecutionState::Cancelled);
            record.metadata["runner_id"] = json!("homeboy-lab");
            record.metadata["cancel_reason"] = json!("missing_runner_pid");
            record.metadata["runner_execution_record"] = json!({
                "status": "planned",
                "runner_id": "homeboy-lab"
            });
        })
        .expect("persist missing runner PID cancellation");

        let (diagnosis, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose cancellation");

        assert_eq!(exit_code, 0);
        assert_eq!(
            diagnosis["root_cause"]["class"],
            "agent_task.runner_missing_pid"
        );
        assert_eq!(diagnosis["causal_phase"], "runner_submission");
        assert_eq!(
            diagnosis["causal_chain"][0]["failure_classification"],
            "runner_cancellation"
        );
        assert_eq!(diagnosis["runner_diagnostic_probe"]["performed"], false);
        assert_eq!(
            diagnosis["runner_diagnostic_probe"]["skipped_reason"],
            "missing_runner_job_id"
        );
        assert_eq!(
            diagnosis["durable_read"]["unavailable_sources"][0]["source"],
            "aggregate"
        );
        assert_eq!(diagnosis["next_action_basis"], "diagnosis");
        assert_eq!(diagnosis["retry_replay"]["readiness"], "ready");
    });
}

#[test]
fn diagnose_reads_runner_owned_terminal_record_without_contacting_runner() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-runner-evidence";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("persist attempt");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(RunExecutionState::Cancelled);
            record.metadata["runner_id"] = json!("homeboy-lab");
            record.metadata["runner_job_id"] = json!("job-12506");
        })
        .expect("persist runner-owned cancellation");

        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose runner-owned terminal record");

        assert_eq!(diagnosis["runner_diagnostic_probe"]["performed"], false);
        assert_eq!(
            diagnosis["runner_diagnostic_probe"]["skipped_reason"],
            "recorded_evidence_only"
        );
    });
}

#[test]
fn queued_diagnosis_and_recovery_agree_on_driver_ownership() {
    with_temp_home(|| {
        // (live driver, runner selected, abandoned root cause): an abandoned
        // admission resumes before and after runner selection (#17793).
        for (live, lab, orphan_class) in [
            (true, true, ""),
            (false, true, "agent_task.runner_missing_pid"),
            (false, false, "agent_task.queued_driver_missing"),
        ] {
            let suffix = match (live, lab) {
                (true, _) => "lab-live",
                (false, true) => "lab-abandoned",
                (false, false) => "pre-runner-abandoned",
            };
            let run_id = &format!("run-{suffix}");
            let cook_id = &format!("cook-{suffix}");
            persist_recipe_only_cook(cook_id, run_id);
            agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).unwrap();
            use fs4::fs_std::FileExt;
            use std::io::Write;
            let dir = homeboy::core::paths::homeboy_data()
                .unwrap()
                .join("agent-task-cooks")
                .join(cook_id);
            std::fs::create_dir_all(&dir).unwrap();
            let mut lock = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(dir.join("driver.lock"))
                .unwrap();
            if live {
                write!(lock, "{}", std::process::id()).unwrap();
                lock.lock_exclusive().unwrap();
            }
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.updated_at = Some("2020-01-01T00:00:00Z".into());
                record.submitted_at = "2020-01-01T00:00:00Z".into();
                record.metadata["cook_id"] = json!(cook_id);
                if lab {
                    record.metadata["runner_id"] = json!("homeboy-lab");
                    record.metadata["runner_execution_record"] =
                        json!({"status": "planned", "runner_id": "homeboy-lab"});
                    record.metadata["lab_admission_wait"] = json!({"started_at": "2026-11-10T00:00:00Z", "blocker": "runner at capacity"});
                    record.metadata["cook_progress"] = json!({"phase": "provider_start"});
                } else {
                    record.metadata["cook_progress"] = json!({"phase": "durable_identity"});
                }
            })
            .unwrap();
            let (diagnosis, _) = diagnose(DiagnoseArgs {
                run_id: run_id.into(),
                full: false,
            })
            .unwrap();
            let (recovery, _) = recover_preflight_probe(cook_id);
            if live {
                assert_eq!(recovery["step"]["kind"], "none", "{recovery:#}");
                assert_eq!(diagnosis["waiting_for"], "lab_admission", "{diagnosis:#}");
                assert_ne!(
                    diagnosis["root_cause"]["class"],
                    "agent_task.runner_missing_pid"
                );
                assert_eq!(
                    diagnosis["lab_admission_wait"]["blocker"],
                    "runner at capacity"
                );
                assert_eq!(diagnosis["lab_admission_wait"]["runner_id"], "homeboy-lab");
                let wait = &diagnosis["lab_admission_wait"];
                let start =
                    chrono::DateTime::parse_from_rfc3339(wait["started_at"].as_str().unwrap())
                        .unwrap();
                let deadline =
                    chrono::DateTime::parse_from_rfc3339(wait["deadline"].as_str().unwrap())
                        .unwrap();
                assert_eq!(
                    (deadline - start).to_std().unwrap(),
                    homeboy::core::substrate_wait::SUBSTRATE_WAIT_DEADLINE
                );
                let (report, _) = status(StatusArgs {
                    run_id: run_id.into(),
                    exact: true,
                    ..Default::default()
                })
                .unwrap();
                assert_eq!(report["waiting_for"], "lab_admission", "{report:#}");
            } else {
                assert_eq!(
                    diagnosis["root_cause"]["class"], orphan_class,
                    "{diagnosis:#}"
                );
                assert_eq!(recovery["step"]["kind"], "continue", "{recovery:#}");
                let (report, _) = status(StatusArgs {
                    run_id: run_id.into(),
                    exact: true,
                    ..Default::default()
                })
                .unwrap();
                assert_eq!(
                    report["runner_ownership_diagnostic"]["class"], orphan_class,
                    "{report:#}"
                );
                assert_ne!(report["waiting_for"], "lab_admission", "{report:#}");
            }
        }
    });
}

/// #20296: a detached Cook is `running` while its execution step waits for
/// runner eligibility; status and diagnose still name that wait.
#[test]
fn running_cook_status_shows_execution_step_runner_wait() {
    use homeboy::core::daemon::step_job::{StepJobDriver, StepJobRequest};
    use homeboy::core::test_support::ControllerJobHarness;
    with_temp_home(|| {
        let cook_id = "cook-running-runner-wait";
        let run_id = "cook-running-runner-wait-attempt-1";
        let intent_id = format!("agent-task-exec:{run_id}:1:0");
        persist_recipe_only_cook(cook_id, run_id);
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).unwrap();
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(RunExecutionState::Running);
            record.metadata["cook_id"] = json!(cook_id);
            record.metadata["runner_id"] = json!("homeboy-lab");
            record.metadata["execution_scheduling"] = json!({"current_intent_id": intent_id});
        })
        .unwrap();
        let mut request = StepJobRequest::new(
            intent_id.clone(),
            "/bin/true",
            Vec::new(),
            "/",
            Default::default(),
            "agent-task",
        );
        request.wait.runner_eligible = Some("homeboy-lab".into());
        let harness = ControllerJobHarness::durable(
            Arc::new(StepJobDriver),
            serde_json::to_value(&request).unwrap(),
            &homeboy::core::paths::observation_db().unwrap(),
            "running-runner-wait",
        )
        .unwrap();
        harness
            .handle()
            .progress(json!({
                "phase": "waiting", "runner_eligible": "homeboy-lab", "reason": "pressure",
                "waiting_since": (chrono::Utc::now() - chrono::Duration::minutes(9)).to_rfc3339(),
                "builds": {
                    "pressure": {"io": 2400, "cpu": 100, "observed_load_per_cpu": 7300},
                    "pressure_thresholds": {"io": 2000},
                },
            }))
            .unwrap();
        assert_eq!(
            test_lifecycle_store().read_record(run_id).unwrap().state(),
            RunExecutionState::Running
        );

        let (report, _) = status(StatusArgs {
            run_id: run_id.into(),
            exact: true,
            ..Default::default()
        })
        .unwrap();
        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.into(),
            full: false,
        })
        .unwrap();
        for (command, value) in [("status", &report), ("diagnose", &diagnosis)] {
            assert_eq!(
                value["waiting_for"], "runner_eligible",
                "{command}: {value:#}"
            );
            let reason = value["reason"].as_str().unwrap_or_default();
            assert!(
                reason.starts_with("waiting for homeboy-lab: ") && reason.contains("pressure"),
                "{command}: {value:#}"
            );
        }
    });
}

#[test]
fn diagnose_keeps_running_runner_ownership_as_observation_not_root_cause() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-running-runner-ownership";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("persist attempt");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(RunExecutionState::Running);
            record.updated_at = Some(chrono::Utc::now().to_rfc3339());
            record.metadata["runner_id"] = json!("homeboy-lab");
            record.metadata["cook_progress"] = json!({ "phase": "provider_start" });
            record.metadata["phase"] = json!("provider_execution");
            record.provider_activity = Some(
                serde_json::from_value(json!({
                    "sub_phase": "tool",
                    "sampled_at": chrono::Utc::now(),
                    "last_activity_at": chrono::Utc::now(),
                    "last_activity": "tool started",
                    "last_tool_call": "edit src/foo.php",
                    "files_changed": 2,
                    "elapsed_ms": 1500,
                    "phase_elapsed_ms": {"tool": 500},
                    "tool_call_count": 1,
                    "turn_count": 1,
                }))
                .unwrap(),
            );
        })
        .expect("persist running runner ownership");

        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose running runner ownership");

        assert_eq!(diagnosis["state"], "running");
        assert_eq!(diagnosis["phase"], "provider_execution");
        assert_eq!(diagnosis["diagnosis_outcome"], "cook_in_flight");
        assert_eq!(diagnosis["provider_activity"]["sub_phase"], "tool");
        assert!(diagnosis["provider_activity"]["last_activity_age_ms"].is_number());
        let (status, _) = status(StatusArgs {
            run_id: run_id.into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            status["provider_activity"]["last_tool_call"],
            "edit src/foo.php"
        );
        assert_eq!(status["provider_activity"]["files_changed"], 2);
        let human = crate::commands::agent_task_summary::render_agent_task_summary(
            crate::commands::agent_task_summary::AgentTaskSummaryKind::StatusLine,
            &status,
        )
        .unwrap();
        assert!(
            human.contains("last tool: edit src/foo.php · 2 files changed"),
            "{human}"
        );
        assert!(diagnosis["root_cause"].is_null());
        assert_eq!(diagnosis["runner_diagnostic_probe"]["performed"], false);
        assert_eq!(
            diagnosis["runner_diagnostic_probe"]["skipped_reason"],
            "missing_runner_job_id"
        );
    });
}

#[test]
fn status_reports_the_running_gate_phase_instead_of_a_stale_provider_start() {
    with_temp_home(|| {
        let run_id = "run-cli-status-timeline-gate-phase";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("persist attempt");
        let now = chrono::Utc::now();
        let at = |minutes_ago: i64| {
            (now - chrono::Duration::minutes(minutes_ago))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(RunExecutionState::Running);
            record.submitted_at = at(20);
            record.updated_at = Some(at(15));
            record.metadata["runner_id"] = json!("homeboy-lab");
            record.metadata["cook_progress"] = json!({
                "phase": "provider_start",
                "phase_started_at": at(15),
                "updated_at": at(15),
            });
        })
        .expect("persist provider_start record");
        // The runner moved on: its materialization finished, then its gate
        // began; the enclosing gate span is still growing.
        let span = |id: &str, minutes_ago: i64, duration_ms: u64| {
            json!({"id": id, "status": "ok", "started_at": at(minutes_ago),
                   "duration_ms": duration_ms})
        };
        let report = serde_json::from_value(json!({"spans": [
            span("admit.queue", 19, 60_000),
            span("stage.lab.materialize", 14, 60_000),
            span("gate.lab", 12, 720_000),
            span("gate.lab.materialize.prepare.delta", 4, 234_000),
        ]}))
        .expect("timeline");
        agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
            .expect("store")
            .open_observation_initialized()
            .expect("observation")
            .record_phase_spans(run_id, "fixture", &report)
            .expect("record spans");

        let (value, _) = status(StatusArgs {
            run_id: run_id.into(),
            interval: "5s".into(),
            timeout: "30m".into(),
            ..Default::default()
        })
        .expect("status");

        assert_eq!(value["phase"], "gate", "{value:#}");
        let current = &value["current_phase"];
        assert_eq!(current["step"], "gate.lab.materialize.prepare.delta");
        assert_eq!(current["label"], "gate: lab.materialize.prepare.delta");
        assert_eq!(current["lifecycle_phase"], "provider_start");
        let elapsed = current["phase_elapsed_seconds"].as_u64().expect("elapsed");
        assert!((720..730).contains(&elapsed), "{current:#}");
        let total = current["total_elapsed_seconds"].as_u64().expect("total");
        assert!((1200..1210).contains(&total), "{current:#}");

        let human = crate::commands::agent_task_summary::render_agent_task_summary(
            crate::commands::agent_task_summary::AgentTaskSummaryKind::Status,
            &value,
        )
        .expect("human status");
        assert!(
            human.contains("Phase: gate: lab.materialize.prepare.delta for 12m0"),
            "{human}"
        );
        assert!(human.contains("(total 20m0"), "{human}");
        assert!(!human.contains("provider_start"), "{human}");
    });
}

#[test]
fn status_reports_base_gate_transfer_progress_before_command_start() {
    with_temp_home(|| {
        let run_id = "run-cli-status-base-gate-transfer";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).unwrap();
        let at = |seconds| (chrono::Utc::now() - chrono::Duration::seconds(seconds)).to_rfc3339();
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(RunExecutionState::Queued);
            record.metadata["cook_id"] = json!(run_id);
            record.metadata["cook_progress"] = json!({
                "phase": "baseline_gate_admission",
                "phase_started_at": at(600),
                "activity": {"baseline_gate_admission": {
                    "state": "running", "command": "yarn test-client", "gate_index": 1,
                    "gate_count": 1, "runner_id": "homeboy-lab"
                }}
            });
        })
        .unwrap();
        let observation = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
            .unwrap()
            .open_observation_initialized()
            .unwrap();
        let started_at = at(210);
        for sent in [0, 247_000_000] {
            let report = serde_json::from_value(json!({"spans": [{
                "id": "gate.lab.materialize.transfer", "status": "running", "started_at": started_at,
                "attributes": {"transfer": {
                    "bytes_sent": sent, "bytes_total": 1_520_000_000_u64, "elapsed_ms": 205_833
                }}
            }]})).unwrap();
            observation
                .record_phase_spans(run_id, &format!("transfer-{sent}"), &report)
                .unwrap();
        }
        assert_eq!(observation.phase_spans(run_id).unwrap().spans.len(), 1);

        let (value, _) = status(StatusArgs {
            run_id: run_id.into(),
            exact: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(value["state"], "running", "{value:#}");
        assert_eq!(value["phase"], "base_gates");
        assert_eq!(
            value["current_phase"]["transfer"]["bytes_sent"],
            247_000_000
        );
        let human = crate::commands::agent_task_summary::render_agent_task_summary(
            crate::commands::agent_task_summary::AgentTaskSummaryKind::Status,
            &value,
        )
        .unwrap();
        assert!(
            human.contains("base_gates: materializing source on homeboy-lab: transfer 247"),
            "{human}"
        );
        assert!(human.contains("1.2 MB/s, ETA"), "{human}");
        assert!(
            !human.contains("queued") && !human.contains("baseline gate"),
            "{human}"
        );
    });
}

#[test]
fn diagnose_keeps_a_successful_terminal_runner_record_healthy() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-successful-terminal-runner";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("persist attempt");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(RunExecutionState::Succeeded);
            record.metadata["runner_id"] = json!("homeboy-lab");
            record.metadata["runner_job_id"] = json!("job-success");
        })
        .expect("persist successful runner record");

        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose successful runner record");

        assert!(diagnosis["root_cause"].is_null());
        assert_eq!(diagnosis["runner_diagnostic_probe"]["performed"], false);
        assert_eq!(
            diagnosis["runner_diagnostic_probe"]["skipped_reason"],
            "healthy_terminal_record"
        );
    });
}

#[test]
fn controller_proxy_status_and_logs_resolve_before_runner_child_is_known() {
    with_temp_home(|| {
        let command = vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
        ];
        agent_task_lifecycle::record_lab_offload_planned(
            homeboy::agents::agent_task_lifecycle::LabOffloadProxyPlan {
                run_id: "run-cli-controller-proxy",
                runner_id: "homeboy-lab",
                remote_workspace: "/runner/workspace/repo",
                remote_command: &command,
                durable_plan: None,
            },
        )
        .expect("controller proxy persisted");

        let (status_value, status_exit) = status(StatusArgs {
            run_id: "run-cli-controller-proxy".to_string(),
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
            ..Default::default()
        })
        .expect("controller status resolves");
        let (logs_value, logs_exit) = logs(RunsLogsArgs {
            run_id: "run-cli-controller-proxy".to_string(),
            cursor: None,
            from_start: false,
            include_heartbeats: false,
        })
        .expect("controller logs resolve");

        assert_eq!(status_exit, 0);
        assert_eq!(logs_exit, 0);
        assert_eq!(status_value["state"], "queued");
        assert_eq!(logs_value["run"], "run-cli-controller-proxy");
    });
}

#[test]
fn logs_filter_heartbeats_and_page_from_preserved_start() {
    use homeboy_control_plane_contract::{
        ControlPlaneEventAppendRequest, ControlPlaneEventSource, RunId,
        CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA,
    };
    with_temp_home(|| {
        let run_id = "run-cli-paged-logs";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).unwrap();
        let run = RunId::new(run_id).unwrap();
        let store = homeboy::core::observation::ObservationStore::open_initialized().unwrap();
        for index in 0..105 {
            let digest = format!("{index:064x}");
            let (kind, phase) = match index {
                103 => ("runner.progress", "heartbeat"),
                104 => ("gate.heartbeat", "gate"),
                _ => ("runner.progress", "materialization"),
            };
            let request = ControlPlaneEventAppendRequest {
                schema: CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA.into(),
                idempotency_key: digest.clone(),
                actor: "controller".into(),
                kind: kind.into(),
                source: ControlPlaneEventSource {
                    component: "lab-runner".into(),
                    instance: None,
                },
                occurred_at: None,
                task: None,
                attempt: None,
                execution: None,
                data: json!({"phase": phase, "index": index}),
                artifacts: vec![],
                evidence: vec![],
            };
            store
                .append_control_plane_event(&run, &request, &digest, &digest)
                .unwrap();
        }
        let read = |cursor, from_start, include_heartbeats| {
            logs(RunsLogsArgs {
                run_id: run_id.into(),
                cursor,
                from_start,
                include_heartbeats,
            })
            .unwrap()
            .0
        };
        let tail = read(None, false, false);
        assert_eq!(tail["events"][99]["data"]["index"], 102);
        assert!(!tail["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |event| event["data"]["phase"] == "heartbeat" || event["kind"] == "gate.heartbeat"
            ));
        let included = read(None, false, true);
        assert_eq!(included["events"][98]["data"]["phase"], "heartbeat");
        assert_eq!(included["events"][99]["kind"], "gate.heartbeat");
        let first = read(None, true, false);
        assert_eq!(first["events"][0]["sequence"], 1);
        assert_eq!(first["has_more"], true);
        let next = read(
            first["next_cursor"].as_str().map(str::to_owned),
            false,
            false,
        );
        assert_eq!(next["has_more"], false);
        assert_eq!(
            next["events"].as_array().unwrap().last().unwrap()["data"]["index"],
            102
        );
    });
}

#[test]
fn controller_proxy_run_uses_transport_recovery_without_provider_dispatch() {
    with_temp_home(|| {
        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        agent_task_lifecycle::record_lab_offload_planned(
            homeboy::agents::agent_task_lifecycle::LabOffloadProxyPlan {
                run_id: "run-cli-transport-proxy",
                runner_id: "remote-runner-42",
                remote_workspace: "/runner/workspace/repo",
                remote_command: &command,
                durable_plan: None,
            },
        )
        .expect("controller proxy persisted");
        let executor = Arc::new(CapturingExecutor::default());

        let error = run_submitted_with_executor(
            "run-cli-transport-proxy".to_string(),
            None,
            executor.clone(),
        )
        .expect_err("transport proxy needs runner recovery");

        assert!(error
            .message
            .contains("provider execution was not attempted"));
        assert!(error
            .hints
            .iter()
            .any(|hint| hint.message == "Next: homeboy runner connect remote-runner-42"));
        assert!(executor
            .observed_request
            .lock()
            .expect("executor lock")
            .is_none());

        let record = agent_task_lifecycle::reconcile_status("run-cli-transport-proxy")
            .expect("proxy state preserved");
        assert_eq!(record.state(), RunExecutionState::Queued);
        assert_eq!(record.metadata["retryable"], true);
        assert_eq!(record.metadata["transport_recovery"], "required");
    });
}

#[test]
fn unmaterialized_cook_run_requires_resume_without_execution_or_mutation() {
    with_temp_home(|| {
        let run_id = "run-cli-unmaterialized-cook";
        agent_task_lifecycle::prepare_unmaterialized_cook_admission(
            run_id,
            serde_json::json!({ "request_ref": "sha256:fixture" }),
            "blocked_runner_unavailable",
            "runner disconnected",
        )
        .expect("record unmaterialized admission");
        let before = agent_task_lifecycle::exact_record(run_id).expect("admission record");
        let executor = Arc::new(CapturingExecutor::default());

        let error = run_submitted_with_executor(run_id.to_string(), None, executor.clone())
            .expect_err("unmaterialized parent requires fenced resume");

        assert!(error.message.contains("fenced resume path"));
        assert!(error
            .hints
            .iter()
            .any(|hint| hint.message == format!("Run `homeboy agent-task recover {run_id}`.")));
        assert!(executor
            .observed_request
            .lock()
            .expect("executor lock")
            .is_none());
        assert_eq!(
            agent_task_lifecycle::exact_record(run_id).expect("admission record after run"),
            before,
            "run must not create a runner job, mutate the parent, or consume provider work"
        );
    });
}

#[test]
fn unmaterialized_cook_resume_replays_the_canonical_action_result() {
    with_temp_home(|| {
        let run_id = "run-cli-unmaterialized-resume";
        agent_task_lifecycle::prepare_unmaterialized_cook_admission(
            run_id,
            serde_json::json!({ "request_ref": "sha256:fixture" }),
            "blocked_runner_unavailable",
            "runner disconnected",
        )
        .expect("record unmaterialized admission");
        let args = || RecoverArgs {
            id: run_id.to_string(),
            full: false,
            idempotency_key: Some("resume-unmaterialized-1".to_string()),
            ..Default::default()
        };

        let first = super::super::recover::recover(args()).expect("resume admission");
        let replay = super::super::recover::recover(args()).expect("replay admission resume");

        assert_eq!(replay, first);
        assert_eq!(
            first.0["schema"],
            homeboy_control_plane_contract::CONTROL_PLANE_ACTION_ACKNOWLEDGEMENT_SCHEMA
        );
        assert_eq!(first.0["action"], "recover");
        // Inline continuation records the original Recover idempotency key.
        assert_eq!(first.0["idempotency_key"], "resume-unmaterialized-1");
        assert_eq!(
            first.0["result"]["schema"],
            "homeboy/unmaterialized-cook-resume/v1"
        );
        assert_eq!(first.0["result"]["data"]["run_id"], run_id);
    });
}

#[test]
fn controller_proxy_resume_uses_transport_recovery_without_provider_dispatch() {
    with_temp_home(|| {
        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        agent_task_lifecycle::record_lab_offload_planned(
            homeboy::agents::agent_task_lifecycle::LabOffloadProxyPlan {
                run_id: "run-cli-resume-transport-proxy",
                runner_id: "remote-runner-42",
                remote_workspace: "/runner/workspace/repo",
                remote_command: &command,
                durable_plan: None,
            },
        )
        .expect("controller proxy persisted");
        let executor = Arc::new(CapturingExecutor::default());

        let error = run_recover_with_executor(
            "run-cli-resume-transport-proxy".to_string(),
            false,
            None,
            executor.clone(),
        )
        .expect_err("transport proxy needs runner recovery");

        assert!(
            error
                .message
                .contains("must be continued by its owning runner"),
            "{error:?}"
        );
        assert!(executor
            .observed_request
            .lock()
            .expect("executor lock")
            .is_none());
        assert_eq!(
            agent_task_lifecycle::reconcile_status("run-cli-resume-transport-proxy")
                .expect("proxy state preserved")
                .state(),
            RunExecutionState::Queued
        );
    });
}

#[test]
fn controller_proxy_run_resumes_on_its_recorded_runner_workspace() {
    with_temp_home(|| {
        let workspace = tempfile::tempdir().expect("runner workspace");
        let continuation = workspace.path().join("runner-continuation");
        homeboy::runner::runners::create(r#"{"id":"lab-local","kind":"local"}"#, false)
            .expect("local runner created");
        let command = vec![
            "sh".to_string(),
            "-c".to_string(),
            format!(
                "pwd > {} && touch {}",
                continuation.display(),
                continuation.display()
            ),
        ];
        agent_task_lifecycle::record_lab_offload_planned(
            homeboy::agents::agent_task_lifecycle::LabOffloadProxyPlan {
                run_id: "run-cli-runner-resume-proxy",
                runner_id: "lab-local",
                remote_workspace: &workspace.path().display().to_string(),
                remote_command: &command,
                durable_plan: None,
            },
        )
        .expect("controller proxy persisted");

        let executor = Arc::new(CapturingExecutor::default());
        let error = run_submitted_with_executor(
            "run-cli-runner-resume-proxy".to_string(),
            None,
            executor.clone(),
        )
        .expect_err("runner continuation awaits its durable result");
        assert!(
            !continuation.exists(),
            "runner transport was not registered"
        );
        assert!(error.message.contains("owned by runner transport recovery"));
        assert!(executor
            .observed_request
            .lock()
            .expect("executor lock")
            .is_none());
    });
}

#[test]
fn run_next_leaves_transport_proxy_queued_for_runner_recovery() {
    with_temp_home(|| {
        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        agent_task_lifecycle::record_lab_offload_planned(
            homeboy::agents::agent_task_lifecycle::LabOffloadProxyPlan {
                run_id: "run-cli-queued-proxy",
                runner_id: "remote-runner-42",
                remote_workspace: "/runner/workspace/repo",
                remote_command: &command,
                durable_plan: None,
            },
        )
        .expect("controller proxy persisted");
        let executor = Arc::new(CapturingExecutor::default());

        let (_, exit_code) = run_next_queued(executor.clone()).expect("run-next skips proxy");

        assert_eq!(exit_code, 0);
        assert!(executor
            .observed_request
            .lock()
            .expect("executor lock")
            .is_none());
        assert_eq!(
            agent_task_lifecycle::reconcile_status("run-cli-queued-proxy")
                .expect("proxy status")
                .state(),
            RunExecutionState::Queued
        );
    });
}

#[test]
fn submit_run_status_reports_terminal_state() {
    with_temp_home(|| {
        let plan = AgentTaskPlan::new(
            "plan-cli-terminal",
            vec![AgentTaskRequest {
                schema: AGENT_TASK_REQUEST_SCHEMA.to_string(),
                task_id: "task-cli-terminal".to_string(),
                group_key: None,
                parent_plan_id: None,
                executor: AgentTaskExecutor {
                    backend: "missing-provider-test".to_string(),
                    selector: None,
                    runtime_selection: None,
                    required_capabilities: Vec::new(),
                    secret_env: Vec::new(),
                    model: None,
                    config: Value::Null,
                },
                instructions: "exercise durable terminal status".to_string(),
                inputs: Value::Null,
                source_refs: Vec::new(),
                workspace: AgentTaskWorkspace::default(),
                component_contracts: Vec::new(),
                policy: AgentTaskPolicy::default(),
                limits: AgentTaskLimits::default(),
                expected_artifacts: Vec::new(),
                artifact_declarations: Vec::new(),
                output_declarations: Vec::new(),
                runtime_tools: Vec::new(),
                metadata: Value::Null,
            }],
        );
        let plan_file = tempfile::NamedTempFile::new().expect("plan file");
        std::fs::write(
            plan_file.path(),
            serde_json::to_string(&plan).expect("plan json"),
        )
        .expect("write plan");
        let plan_path = format!("@{}", plan_file.path().display());

        homeboy::agents::agent_task_service::submit_plan_spec(&plan_path, Some("run-cli-terminal"))
            .expect("submitted");
        let (_, run_exit_code) = run_submitted(RunArgs {
            run_id: "run-cli-terminal".to_string(),
            timeout_ms: None,
        })
        .expect("run completed");
        let (status_json, status_exit_code) = status(StatusArgs {
            run_id: "run-cli-terminal".to_string(),
            full: true,
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
            ..Default::default()
        })
        .expect("status loaded");
        assert_eq!(
            status_json["action_eligibility"]["schema"],
            "homeboy/control-plane-action-eligibility/v1"
        );
        assert_eq!(run_exit_code, 1);
        assert_eq!(status_exit_code, 0);
        assert_eq!(status_json["state"], "failed");
    });
}

#[test]
fn logs_return_canonical_events_while_diagnostics_stay_on_diagnose_and_review() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnostic-summary";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(DiagnosticFailureExecutor),
        )
        .expect("run completed with failed outcome");

        let (status_value, _) = status(StatusArgs {
            run_id: run_id.to_string(),
            interval: "5s".to_string(),
            timeout: "30m".to_string(),
            ..Default::default()
        })
        .expect("status loaded");
        let (logs_value, _) = logs(RunsLogsArgs {
            run_id: run_id.to_string(),
            cursor: None,
            from_start: false,
            include_heartbeats: false,
        })
        .expect("logs loaded");
        let (diagnose_value, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnosis loaded");
        let (review_value, _) = review::review(ReviewArgs {
            run_id: run_id.to_string(),
            full: true,
            to_worktree: None,
            provider_argv: Vec::new(),
        })
        .expect("review loaded");

        assert_eq!(
            diagnose_value["root_cause"]["message"],
            "Requested provider \"example-oauth\" is not registered. Registered provider plugins: []"
        );
        assert_eq!(diagnose_value["root_cause"]["class"], "provider_discovery");
        assert_eq!(diagnose_value["root_cause"]["task_id"], "task-a");
        assert_eq!(
            review_value["evidence"]["diagnostic_summary"]["message"],
            diagnose_value["root_cause"]["message"]
        );
        assert_eq!(
            logs_value["schema"],
            homeboy_control_plane_contract::CONTROL_PLANE_EVENT_PAGE_SCHEMA
        );
        assert!(logs_value.get("diagnostic_summary").is_none());
        assert!(status_value.get("diagnostic_summary").is_none());
    });
}

#[test]
fn evidence_command_hydrates_homeboy_and_file_refs_with_filters_and_redaction() {
    with_isolated_home(|home| {
        let file_path = home.path().join("executor-result.json");
        std::fs::write(
            &file_path,
            r#"{"message":"failed","api_key":"super-secret","details":"useful"}"#,
        )
        .expect("write evidence file");
        let run_id = "run-cli-evidence";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(EvidenceFixtureExecutor {
                run_id: run_id.to_string(),
                file_uri: format!("file://{}", file_path.display()),
            }),
        )
        .expect("run completed");

        let (value, exit_code) = evidence(EvidenceArgs {
            run_id: run_id.to_string(),
            kind: None,
            task: Some("task-a".to_string()),
            failure_only: true,
            full: false,
        })
        .expect("evidence loaded");

        assert_eq!(exit_code, 0);
        assert_eq!(value["schema"], "homeboy/agent-task-evidence/v1");
        assert_eq!(value["durable_read"]["phase"], "controller_local");
        assert!(value["durable_read"]["unavailable_sources"]
            .as_array()
            .expect("durable source availability")
            .is_empty());
        assert_eq!(value["count"], 4);
        let entries = value["evidence"].as_array().expect("evidence array");
        let file_entry = entries
            .iter()
            .find(|entry| entry["kind"] == "executor-result")
            .expect("file evidence");
        assert_eq!(file_entry["source"], "file");
        assert_eq!(file_entry["content"]["format"], "json");
        assert_eq!(file_entry["content"]["value"]["api_key"], "[REDACTED]");
        assert_eq!(file_entry["content"]["value"]["details"], "useful");
        let aggregate_entry = entries
            .iter()
            .find(|entry| entry["kind"] == "executor-normalized-output")
            .expect("homeboy evidence");
        assert_eq!(aggregate_entry["source"], "homeboy");
        assert_eq!(aggregate_entry["content"]["status"], "failed");
    });
}

#[test]
fn diagnose_hydrates_executor_result_evidence_root_cause() {
    with_temp_home(|| {
        let evidence_dir = tempfile::tempdir().expect("evidence dir");
        let evidence_path = evidence_dir.path().join("executor-result.json");
        std::fs::write(
            &evidence_path,
            serde_json::to_string(&json!({
                "status": "provider_error",
                "diagnostics": [
                    {
                        "class": "runtime.required_typed_artifacts_missing",
                        "message": "Agent runtime did not produce required typed artifacts: concept_packet, design_packet."
                    },
                    {
                        "class": "agent_runtime.task_run_failed",
                        "message": "RecipeValidationError: configured provider runtime path does not exist"
                    }
                ],
                "command": "agent-runtime task run",
                "exit_code": 1,
                "stderr": "ability unavailable\nsecret=raw-secret"
            }))
            .expect("evidence json"),
        )
        .expect("write evidence");

        run_loaded_plan(
            test_plan(),
            Some("run-cli-diagnose-evidence"),
            Arc::new(ExecutorResultEvidenceFailureExecutor {
                evidence_uri: format!("file://{}", evidence_path.display()),
            }),
        )
        .expect("run completed with failed outcome");

        let (value, exit_code) = diagnose(DiagnoseArgs {
            run_id: "run-cli-diagnose-evidence".to_string(),
            full: false,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        assert_eq!(value["schema"], "homeboy/agent-task-diagnose/v1");
        assert_eq!(
            value["root_cause"]["class"],
            "agent_runtime.task_run_failed"
        );
        assert_eq!(
            value["root_cause"]["message"],
            "RecipeValidationError: configured provider runtime path does not exist"
        );
        assert_eq!(
            value["hydrated_evidence"][0]["summary"]["command"],
            "agent-runtime task run"
        );
        assert_eq!(value["hydrated_evidence"][0]["summary"]["exit_code"], 1);
        assert!(value["hydrated_evidence"][0]["summary"]["stderr_excerpt"]
            .as_str()
            .expect("stderr excerpt")
            .contains("[REDACTED]"));
        assert_eq!(
            value["next_commands"][0],
            "homeboy --placement local agent-task diagnose run-cli-diagnose-evidence --full"
        );
    });
}

#[test]
fn diagnose_hydrates_and_redacts_structured_provider_runtime_errors() {
    with_temp_home(|| {
        let evidence_dir = tempfile::tempdir().expect("evidence dir");
        let runtime_stdout = evidence_dir
            .path()
            .join("cook-homeboy-pi-runtime-stdout.log");
        std::fs::write(
            &runtime_stdout,
            concat!(
                "set-cookie: session=fixture-secret\n",
                r#"{"type":"error","error":{"name":"APIError","data":{"message":"personal-team-blocked:spending-limit: You have run out of credits or need a Grok subscription.","statusCode":403,"isRetryable":false}}}"#,
                "\n"
            ),
        )
        .expect("write runtime stdout");
        let evidence_path = evidence_dir.path().join("executor-result.json");
        std::fs::write(
            &evidence_path,
            r#"{"status":"failed","exit_code":1,"diagnostics":[{"class":"provider.process_exit","message":"Pi CLI exited with status 1."}]}"#,
        )
        .expect("write executor result");

        let run_id = "run-cli-diagnose-structured-provider-error";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(ExecutorResultEvidenceFailureExecutor {
                evidence_uri: format!("file://{}", evidence_path.display()),
            }),
        )
        .expect("run completed with failed outcome");

        let (value, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        assert_eq!(
            value["root_cause"]["message"],
            "provider rejected the request (HTTP 403, not retryable): personal-team-blocked:spending-limit: You have run out of credits or need a Grok subscription."
        );
        assert_eq!(value["root_cause"]["details"]["status_code"], 403);
        assert_eq!(value["root_cause"]["details"]["retryable"], false);
        assert_eq!(
            value["root_cause"]["details"]["failure_classification"],
            // Explicit spending-limit/credit exhaustion is billing state. A
            // generic account block remains distinct for other 401/403 causes.
            "provider_billing_blocked"
        );
        assert!(value["hydrated_evidence"][0]["summary"]["stdout_excerpt"]
            .as_str()
            .expect("stdout excerpt")
            .contains("personal-team-blocked:spending-limit"));
        let output = value.to_string();
        assert!(!output.contains("fixture-secret"));
        assert!(output.contains("[REDACTED]"));
    });
}

#[test]
fn diagnose_prioritizes_structured_policy_denial_over_successful_provider_exit() {
    with_temp_home(|| {
        let evidence_dir = tempfile::tempdir().expect("evidence dir");
        let evidence_path = evidence_dir.path().join("executor-result.json");
        std::fs::write(
            &evidence_path,
            serde_json::to_string(&json!({
                "failure_classification": "policy_denied",
                "diagnostics": [
                    {
                        "class": "provider.runtime_unavailable",
                        "message": "Provider runtime reported an unavailable capability."
                    },
                    {
                        "class": "agent_task.provider_malformed_json",
                        "message": "Executor wrapper reported malformed provider output."
                    },
                    {
                        "class": "provider.process_exit",
                        "message": "Pi CLI exited with status 0"
                    },
                    {
                        "class": "agent_tool.command_denied",
                        "message": "Tool 'grep' was denied by the external-directory permission policy.",
                        "data": {
                            "tool": "grep",
                            "permission": "external_directory_read",
                            "requested_path": "/Users/chubes/Developer/homeboy",
                            "canonical_path": "/Users/chubes/Developer/homeboy@fix-11827-diagnose-policy-root-cause"
                        }
                    },
                    {
                        "class": "agent_task.required_output_missing",
                        "message": "Required output review_form was not produced."
                    },
                    {
                        "class": "agent_task.provider_outcome_contract_violation",
                        "message": "Provider result violates the required output contract."
                    }
                ]
            }))
            .expect("evidence json"),
        )
        .expect("write evidence");

        let run_id = "run-cli-diagnose-policy-denial";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(ExecutorResultEvidenceFailureExecutor {
                evidence_uri: format!("file://{}", evidence_path.display()),
            }),
        )
        .expect("run completed with failed outcome");

        let (value, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        assert_eq!(value["root_cause"]["class"], "agent_tool.command_denied");
        assert_eq!(value["root_cause"]["details"]["tool"], "grep");
        assert_eq!(
            value["root_cause"]["details"]["permission"],
            "external_directory_read"
        );
        assert_eq!(
            value["root_cause"]["details"]["requested_path"],
            "/Users/chubes/Developer/homeboy"
        );
        assert_eq!(
            value["root_cause"]["details"]["canonical_path"],
            "/Users/chubes/Developer/homeboy@fix-11827-diagnose-policy-root-cause"
        );
        assert!(value["diagnostic_chain"]
            .as_array()
            .expect("diagnostic chain")
            .iter()
            .any(|diagnostic| diagnostic["class"] == "agent_task.required_output_missing"));
        assert_eq!(
            value["diagnostic_chain"]
                .as_array()
                .expect("diagnostic chain")[0]["class"],
            "agent_tool.command_denied"
        );
        assert_ne!(value["root_cause"]["class"], "provider.process_exit");
    });
}

#[test]
fn diagnose_recorded_destination_owner_failure_outranks_hydrated_process_stream() {
    with_temp_home(|| {
        let evidence_dir = tempfile::tempdir().expect("evidence dir");
        let evidence_path = evidence_dir.path().join("executor-result.json");
        std::fs::write(
            &evidence_path,
            serde_json::to_vec(&json!({
                "diagnostics": [{
                    "class": "agent_task.provider_malformed_json",
                    "message": "executor wrapper returned malformed JSON",
                    "data": {
                        "stdout": "composer install: validating schema and installing dependencies"
                    }
                }]
            }))
            .expect("evidence json"),
        )
        .expect("write evidence");

        let run_id = "run-cli-diagnose-destination-owner";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(ExecutorResultEvidenceFailureExecutor {
                evidence_uri: format!("file://{}", evidence_path.display()),
            }),
        )
        .expect("run completed with failed outcome");
        let owner_cook = "cook-destination-owner";
        let message = format!(
            "destination_owner: branch fix/issue-6145-blocks-engine-2 is owned by Cook {owner_cook}"
        );
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["cook_operation_claims"] = json!([{
                "operation_key": format!("promote:{run_id}"),
                "state": "failed",
                "result": {
                    "code": "validation.invalid_argument",
                    "message": message,
                    "details": { "field": "destination_owner" },
                    "deepest_cause": {
                        "code": "validation.invalid_argument",
                        "field": "destination_owner",
                        "message": message
                    }
                }
            }]);
        })
        .expect("persist destination owner failure");

        let (value, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        assert_eq!(value["root_cause"]["class"], "validation.invalid_argument");
        assert_eq!(value["root_cause"]["source"], "terminal_operation_failure");
        let root_message = value["root_cause"]["message"].as_str().unwrap();
        assert!(root_message.contains("destination_owner"));
        assert!(root_message.contains(owner_cook));
        assert!(value["diagnostic_chain"]
            .as_array()
            .expect("diagnostic chain")
            .iter()
            .any(|item| item["source"] == "hydrated_process_stream"
                && item["class"] == "provider.process_stream"));
    });
}

#[test]
fn diagnose_prioritizes_provider_stream_cause_over_malformed_wrapper() {
    with_temp_home(|| {
        let evidence_dir = tempfile::tempdir().expect("evidence dir");
        let evidence_path = evidence_dir.path().join("executor-result.json");
        std::fs::write(
            &evidence_path,
            serde_json::to_string(&json!({
                "diagnostics": [{
                    "class": "agent_task.provider_malformed_json",
                    "message": "executor wrapper returned malformed JSON",
                    "data": {
                        "stdout": serde_json::to_string(&json!({
                            "diagnostics": [{
                                "class": "provider.runtime_unavailable",
                                "message": "runtime executable is unavailable"
                            }]
                        })).expect("stream json"),
                        "stderr": "token=raw-secret"
                    }
                }, {
                    "class": "agent_task.required_typed_artifacts_missing",
                    "message": "agent task did not produce required typed artifacts: concept_packet"
                }]
            }))
            .expect("evidence json"),
        )
        .expect("write evidence");

        let run_id = "run-cli-diagnose-provider-stream";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(ExecutorResultEvidenceFailureExecutor {
                evidence_uri: format!("file://{}", evidence_path.display()),
            }),
        )
        .expect("run completed with failed outcome");

        let (value, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        assert_eq!(value["root_cause"]["class"], "provider.runtime_unavailable");
        assert_eq!(value["root_cause"]["source"], "hydrated_process_stream");
        assert_eq!(value["root_cause"]["owner"], "provider_runtime");
        assert!(value["diagnostic_chain"]
            .as_array()
            .expect("diagnostic chain")
            .iter()
            .any(|diagnostic| diagnostic["owner"] == "executor_wrapper"));
        assert_eq!(
            value["hydrated_evidence"][0]["summary"]["diagnostics"][0]["class"],
            "agent_task.provider_malformed_json"
        );
        assert!(value["hydrated_evidence"][0]["summary"]["process_streams"]
            .as_array()
            .expect("process streams")
            .iter()
            .any(|stream| stream["excerpt"] == "token=[REDACTED]"));
    });
}

#[test]
fn diagnose_ranks_structured_provider_rejection_before_missing_required_outputs() {
    with_temp_home(|| {
        let evidence_dir = tempfile::tempdir().expect("evidence dir");
        let evidence_path = evidence_dir.path().join("executor-result.json");
        let provider_event = json!({
            "type": "error",
            "error": {
                "name": "APIError",
                "data": {
                    "message": "Account has insufficient credits for this request",
                    "statusCode": 403,
                    "isRetryable": false,
                }
            }
        })
        .to_string();
        std::fs::write(
            &evidence_path,
            serde_json::to_string(&json!({
                "structured_error": {
                    "schema": "homeboy/provider-structured-error/v1",
                    "message": "Account has insufficient credits for this request",
                    "status_code": 403,
                    "retryable": false,
                    "failure_classification": "provider_account_blocked",
                    "error_name": "APIError",
                },
                "diagnostics": [{
                    "class": "pi.required_outputs_missing",
                    "message": "Required outputs were not produced: review_form",
                    "data": { "stdout": provider_event, "stderr": "" }
                }]
            }))
            .expect("evidence json"),
        )
        .expect("write evidence");

        let run_id = "run-cli-diagnose-structured-rejection-and-missing-output";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(ExecutorResultEvidenceFailureExecutor {
                evidence_uri: format!("file://{}", evidence_path.display()),
            }),
        )
        .expect("failed outcome persisted");
        let (value, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnosis");

        assert_eq!(value["root_cause"]["class"], "provider.structured_error");
        assert_eq!(
            value["root_cause"]["details"]["failure_classification"],
            "provider_account_blocked"
        );
        assert!(value["diagnostic_chain"]
            .as_array()
            .expect("diagnostic chain")
            .iter()
            .any(|diagnostic| diagnostic["class"] == "pi.required_outputs_missing"));
        assert!(!value
            .to_string()
            .contains("provider.process_stream\",\"message\":null"));
    });
}

#[test]
fn diagnose_surfaces_a_raw_provider_cause_from_a_bounded_stream_uri() {
    with_temp_home(|| {
        let evidence_dir = tempfile::tempdir().expect("evidence dir");
        let stream_path = evidence_dir.path().join("executor.stderr");
        std::fs::write(
            &stream_path,
            "The 'gpt-5.6-terra' model requires a newer version of Codex. token=raw-secret",
        )
        .expect("write stream");
        let evidence_path = evidence_dir.path().join("executor-result.json");
        std::fs::write(
            &evidence_path,
            serde_json::to_string(&json!({
                "diagnostics": [{
                    "class": "agent_task.provider_malformed_json",
                    "message": "executor wrapper returned malformed JSON",
                    "data": { "stderr_uri": format!("file://{}", stream_path.display()) }
                }]
            }))
            .expect("evidence json"),
        )
        .expect("write evidence");

        let run_id = "run-cli-diagnose-provider-stream-uri";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(ExecutorResultEvidenceFailureExecutor {
                evidence_uri: format!("file://{}", evidence_path.display()),
            }),
        )
        .expect("run completed with failed outcome");

        let (value, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        assert_eq!(value["root_cause"]["class"], "provider.process_stream");
        assert_eq!(value["root_cause"]["owner"], "provider_runtime");
        assert!(value["root_cause"]["message"]
            .as_str()
            .expect("root cause message")
            .contains("requires a newer version of Codex"));
        assert!(!value["root_cause"]["message"]
            .as_str()
            .expect("root cause message")
            .contains("raw-secret"));
        assert_eq!(
            value["hydrated_evidence"][0]["summary"]["process_streams"][0]["source"],
            "uri"
        );
    });
}

#[test]
fn diagnose_reports_unavailable_process_streams_without_failing() {
    with_temp_home(|| {
        let evidence_dir = tempfile::tempdir().expect("evidence dir");
        let evidence_path = evidence_dir.path().join("executor-result.json");
        let missing_stream = evidence_dir.path().join("missing.stderr");
        std::fs::write(
            &evidence_path,
            serde_json::to_string(&json!({
                "diagnostics": [{
                    "class": "agent_task.provider_malformed_json",
                    "message": "executor wrapper returned malformed JSON",
                    "data": {
                        "stdout_path": missing_stream,
                        "stderr_path": evidence_dir.path()
                    }
                }]
            }))
            .expect("evidence json"),
        )
        .expect("write evidence");

        let run_id = "run-cli-diagnose-missing-stream";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(ExecutorResultEvidenceFailureExecutor {
                evidence_uri: format!("file://{}", evidence_path.display()),
            }),
        )
        .expect("run completed with failed outcome");

        let (value, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        assert_eq!(
            value["root_cause"]["class"],
            "agent_task.provider_malformed_json"
        );
        assert_eq!(
            value["hydrated_evidence"][0]["summary"]["process_streams"][0]["status"],
            "unavailable"
        );
        assert_eq!(
            value["hydrated_evidence"][0]["summary"]["process_streams"][1]["status"],
            "unavailable"
        );
        assert_eq!(
            value["causal_chain"][0]["evidence"][0]["uri"],
            format!("file://{}", evidence_path.display())
        );
    });
}

#[test]
fn diagnose_derives_next_actions_from_the_failure_classification() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-actionable-timeout";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(ClassifiedFailureExecutor {
                classification: AgentTaskFailureClassification::Timeout,
            }),
        )
        .expect("run completed with a classified failure");

        let (value, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        // Pre-existing fields are unchanged: the actionable envelope is additive.
        assert_eq!(value["schema"], "homeboy/agent-task-diagnose/v1");
        assert_eq!(value["run_id"], run_id);
        assert_eq!(
            value["causal_chain"][0]["failure_classification"],
            "timeout"
        );
        assert_eq!(
            value["next_commands"],
            json!([
                // Diagnose is the evidence-first recovery verb; --full is the
                // bounded command needed to inspect all retained evidence.
                format!("homeboy --placement local agent-task diagnose {run_id} --full"),
                format!("homeboy --placement local runs artifacts {run_id}"),
                format!("homeboy --placement local agent-task review {run_id}"),
            ])
        );

        assert_eq!(value["next_action_basis"], "diagnosis");
        let actionable = &value["_homeboy_actionable"];
        assert_eq!(actionable["run"]["id"], run_id);
        assert_eq!(actionable["run"]["kind"], "agent_task");
        assert_eq!(actionable["run"]["location"], "local");
        assert_eq!(
            actionable["run"]["status_command"],
            format!("homeboy agent-task status {run_id}")
        );
        assert_eq!(actionable["refs"]["agent_tasks"][0]["id"], run_id);
        assert!(actionable["evidence"]
            .as_array()
            .expect("evidence refs")
            .iter()
            .any(|evidence| {
                evidence["uri"] == "target/agent-task-review/transcript.log"
                    && evidence["id"] == "task-a:transcript"
            }));

        let commands: Vec<&str> = actionable["next_actions"]
            .as_array()
            .expect("next actions")
            .iter()
            .map(|action| action["command"].as_str().expect("command"))
            .collect();
        assert_eq!(
            commands,
            vec![
                format!("homeboy runs evidence {run_id} --task task-a --failure-only"),
                format!("homeboy agent-task review {run_id}"),
            ]
        );
    });
}

#[test]
fn diagnose_names_the_reason_code_and_preserves_an_oversized_causal_message() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-oversized-git-failure";
        // A real `git push`/`git commit` stderr routinely exceeds the compact
        // text limit; the causal message must survive at whatever length it
        // was recorded, not disappear (#14679).
        let git_stderr = "remote: rejected fixture push detail. ".repeat(20);
        let message =
            format!("committed-change harvest failed while running git push origin fixture-branch: {git_stderr}");
        assert!(
            message.len() > 512,
            "fixture message must exceed the compact text limit"
        );

        let outcome = AgentTaskOutcome {
            task_id: "task-a".to_string(),
            status: AgentTaskOutcomeStatus::Failed,
            summary: Some(message.clone()),
            failure_classification: Some(AgentTaskFailureClassification::ExecutionFailed),
            diagnostics: vec![AgentTaskDiagnostic {
                class: "agent_task.committed_harvest_git_failed".to_string(),
                message: message.clone(),
                data: json!({ "command": "git push origin fixture-branch" }),
            }],
            ..Default::default()
        };

        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(FixtureOutcomeExecutor { outcome }),
        )
        .expect("run completed with a failed outcome");

        let (value, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        assert_eq!(
            value["root_cause"]["class"],
            "agent_task.committed_harvest_git_failed"
        );
        let root_message = value["root_cause"]["message"]
            .as_str()
            .expect("root cause message must not be dropped to null");
        assert!(root_message.starts_with("committed-change harvest failed while running git push"));

        // `diagnose` must distinguish "found a root cause" from "completed
        // with nothing to report" (#14679).
        assert_eq!(value["diagnosis_outcome"], "root_cause_identified");

        // The top-level `summary` is what the generic command envelope prints;
        // it must name the reason code and the underlying error, not stay empty.
        let summary = value["summary"]
            .as_str()
            .expect("diagnose summary must not be empty");
        assert!(summary.contains("agent_task.committed_harvest_git_failed"));
        assert!(summary.contains("committed-change harvest failed while running git push"));
    });
}

#[test]
fn diagnose_summary_is_explicit_when_no_root_cause_is_found() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-no-root-cause";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("persist attempt");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(RunExecutionState::Succeeded);
            record.metadata["runner_id"] = json!("homeboy-lab");
            record.metadata["runner_job_id"] = json!("job-success");
        })
        .expect("persist successful runner record");

        let (value, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose successful runner record");

        assert_eq!(exit_code, 0);
        assert!(value["root_cause"].is_null());
        assert_eq!(value["diagnosis_outcome"], "no_root_cause_found");
        let summary = value["summary"]
            .as_str()
            .expect("diagnose summary must not be empty even without a finding");
        assert!(!summary.trim().is_empty());
    });
}

#[test]
#[cfg(unix)]
fn diagnose_interrupted_local_owner_names_budget_and_duplication_instead_of_generic_retry() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-interrupted-owner";
        let plan = test_plan();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
        agent_task_lifecycle::mark_running(run_id).expect("running");
        let mut owner = Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("start cook observer");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["provider_executions"] = json!([{
                "key": "task-a:1",
                "task_id": "task-a",
                "attempt": 1,
                "backend": "test",
                "state": "running",
                "owner_identity": format!("{run_id}:task-a:1"),
            }]);
            record.set_run_owner_for_test(agent_task_lifecycle::StoredRunOwner::for_test(
                agent_task_lifecycle::RunOwnerRole::Provider,
                owner.id(),
                homeboy_core::process::process_start_identity(owner.id()).unwrap(),
            ));
            // The interrupted observer is the run's local owner, as in a real Cook.
            record.set_runner_pid_for_test(owner.id());
        })
        .expect("observer fixture");
        owner.kill().expect("kill cook observer");
        owner.wait().expect("reap cook observer");

        let record = lifecycle_status(run_id).expect("reconcile interrupted owner");
        assert_eq!(record.state(), RunExecutionState::Failed);
        assert_eq!(
            record.metadata["stop_reason"],
            "local Cook observer was interrupted during provider execution"
        );

        let (value, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose interrupted owner");

        assert_eq!(exit_code, 0);
        assert_eq!(value["root_cause"]["class"], "interrupted_owner");
        assert_eq!(value["next_action_basis"], "diagnosis");
        assert_ne!(value["next_action_basis"], "generic_fallback");
        let commands: Vec<&str> = value["_homeboy_actionable"]["next_actions"]
            .as_array()
            .expect("next actions")
            .iter()
            .map(|action| action["label"].as_str().unwrap_or_default())
            .collect();
        assert!(
            commands.iter().any(|label| {
                label.contains("provider budget was consumed")
                    && label.contains("may be duplicated")
            }),
            "{commands:?}"
        );
    });
}

#[test]
fn diagnose_falls_back_to_the_generic_set_for_an_unclassified_failure() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-actionable-unknown";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(ClassifiedFailureExecutor {
                classification: AgentTaskFailureClassification::Unknown,
            }),
        )
        .expect("run completed with an unclassified failure");

        let (value, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        assert_eq!(value["next_action_basis"], "generic_fallback");
        let commands: Vec<&str> = value["_homeboy_actionable"]["next_actions"]
            .as_array()
            .expect("next actions")
            .iter()
            .map(|action| action["command"].as_str().expect("command"))
            .collect();
        assert_eq!(
            commands,
            vec![
                format!("homeboy agent-task status {run_id}"),
                format!("homeboy runs artifacts {run_id}"),
                format!("homeboy agent-task review {run_id}"),
            ]
        );
    });
}

#[test]
fn diagnose_next_actions_name_the_artifacts_that_were_not_produced() {
    with_temp_home(|| {
        let evidence_dir = tempfile::tempdir().expect("evidence dir");
        let evidence_path = evidence_dir.path().join("executor-result.json");
        std::fs::write(
            &evidence_path,
            serde_json::to_string(&json!({ "status": "provider_error" })).expect("evidence json"),
        )
        .expect("write evidence");

        let run_id = "run-cli-diagnose-actionable-missing-artifacts";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(ExecutorResultEvidenceFailureExecutor {
                evidence_uri: format!("file://{}", evidence_path.display()),
            }),
        )
        .expect("run completed with missing declared artifacts");

        let (value, exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose loaded");

        assert_eq!(exit_code, 0);
        assert_eq!(
            value["missing_artifacts"][0]["missing"],
            json!(["concept_packet", "design_packet"])
        );
        assert_eq!(value["next_action_basis"], "diagnosis");

        let actions = value["_homeboy_actionable"]["next_actions"]
            .as_array()
            .expect("next actions")
            .clone();
        assert!(actions.iter().any(|action| {
            action["command"]
                == json!(format!(
                    "homeboy runs evidence {run_id} --task task-a --failure-only"
                ))
                && action["label"]
                    .as_str()
                    .expect("label")
                    .contains("concept_packet, design_packet")
        }));
        assert!(actions.iter().any(|action| {
            action["command"] == json!(format!("homeboy runs artifacts {run_id} --full"))
                && action["kind"] == "artifacts"
        }));
    });
}

#[test]
fn generic_contract_fixtures_surface_runtime_import_before_missing_artifact() {
    with_temp_home(|| {
        let run_id = "run-contract-import-diagnostics";
        let outcome = fixture_outcome(
            "../../../../../../tests/fixtures/agent_task_contract/nested_runtime_import_failure.json",
        );

        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(FixtureOutcomeExecutor { outcome }),
        )
        .expect("run completed with fixture outcome");

        let (diagnose_value, diagnose_exit_code) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: false,
        })
        .expect("diagnose loaded");
        assert_eq!(diagnose_exit_code, 0);
        assert_eq!(
            diagnose_value["root_cause"]["class"],
            "runtime.import_failed"
        );
        assert_eq!(
            diagnose_value["root_cause"]["message"],
            "ImportError: cannot import runtime package module 'neutral_runtime.adapter'"
        );
        assert_eq!(
            diagnose_value["missing_artifacts"][0]["missing"],
            json!(["answer_packet"])
        );
    });
}

#[test]
fn failure_reasons_ignore_successful_no_ops_and_surface_provider_failures() {
    let aggregate = |status, failure_classification, outputs| -> AgentTaskAggregate {
        serde_json::from_value(json!({
            "schema": "homeboy/agent-task-aggregate/v1",
            "plan_id": "plan",
            "status": "succeeded",
            "totals": { "skipped": 0 },
            "outcomes": [AgentTaskOutcome {
                status,
                failure_classification,
                outputs,
                ..Default::default()
            }],
        }))
        .expect("aggregate fixture")
    };
    let no_op = aggregate(
        AgentTaskOutcomeStatus::NoOp,
        None,
        json!({ "diagnostics": [{
            "class": "provider_process",
            "message": "Pi CLI exited with status 0."
        }] }),
    );
    assert!(super::super::status::failure_reasons_from_aggregate(&no_op).is_empty());

    let provider_failure = aggregate(
        AgentTaskOutcomeStatus::ProviderError,
        Some(AgentTaskFailureClassification::Provider),
        json!({ "diagnostics": [{
            "class": "provider_process",
            "message": "Pi CLI exited with status 1."
        }] }),
    );
    assert_eq!(
        super::super::status::failure_reasons_from_aggregate(&provider_failure)[0]["message"],
        "Pi CLI exited with status 1."
    );

    // The agent's own incomplete verdict is the root cause, not the tail of
    // its provider stream.
    let incomplete = aggregate(
        AgentTaskOutcomeStatus::ProviderError,
        Some(AgentTaskFailureClassification::Provider),
        json!({
            "diagnostics": [{"class": "provider.process_stream", "message": "error: prompt tail"}],
            "review_form": {
                "pr_title": "fix: header parts", "summary": "Traced header references.",
                "what_changed": ["Nothing kept."], "completion": "incomplete",
                "incomplete_reason": "The fix retained all 3 trunk occurrences, so it was reverted."
            }
        }),
    );
    let reasons = super::super::status::failure_reasons_from_aggregate(&incomplete);
    assert_eq!(reasons[0]["class"], "agent.incomplete");
    assert_eq!(
        reasons[0]["message"],
        "The fix retained all 3 trunk occurrences, so it was reverted."
    );
}

#[test]
fn generic_contract_fixtures_hydrate_local_file_and_path_evidence() {
    with_isolated_home(|home| {
        let structured_path = home.path().join("structured-result.json");
        let log_path = home.path().join("runtime.log");
        std::fs::write(
            &structured_path,
            serde_json::to_string(&json!({
                "status": "provider_error",
                "diagnostics": [{
                    "class": "runtime.import_failed",
                    "message": "ImportError: cannot import runtime package module 'neutral_runtime.adapter'"
                }],
                "access_token": "secret-token"
            }))
            .expect("structured evidence json"),
        )
        .expect("write structured evidence");
        std::fs::write(&log_path, "runtime import failed").expect("write log evidence");

        let raw = include_str!(
            "../../../../../../tests/fixtures/agent_task_contract/local_file_evidence_refs.json"
        )
        .replace(
            "__LOCAL_FILE_URI__",
            &format!("file://{}", structured_path.display()),
        )
        .replace("__LOCAL_PATH__", &log_path.display().to_string());
        let outcome: AgentTaskOutcome = serde_json::from_str(&raw).expect("fixture outcome");
        let run_id = "run-contract-local-evidence";

        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(FixtureOutcomeExecutor { outcome }),
        )
        .expect("run completed with fixture outcome");

        let (value, exit_code) = evidence(EvidenceArgs {
            run_id: run_id.to_string(),
            kind: None,
            task: Some("task-a".to_string()),
            failure_only: true,
            full: false,
        })
        .expect("evidence loaded");
        assert_eq!(exit_code, 0);
        let entries = value["evidence"].as_array().expect("evidence entries");
        let structured = entries
            .iter()
            .find(|entry| entry["kind"] == "executor-result")
            .expect("structured evidence");
        assert_eq!(structured["source"], "file");
        assert_eq!(
            structured["content"]["value"]["diagnostics"][0]["class"],
            "runtime.import_failed"
        );
        assert_eq!(structured["content"]["value"]["access_token"], "[REDACTED]");

        let plain = entries
            .iter()
            .find(|entry| entry["kind"] == "runtime-log")
            .expect("plain path evidence");
        assert_eq!(plain["source"], "file");
        assert_eq!(plain["content"]["text"], "runtime import failed");
    });
}

fn fixture_outcome(relative_path: &str) -> AgentTaskOutcome {
    let raw = match relative_path {
        "../../../../../../tests/fixtures/agent_task_contract/nested_runtime_import_failure.json" => include_str!("../../../../../../tests/fixtures/agent_task_contract/nested_runtime_import_failure.json"),
        "../../../../../../tests/fixtures/agent_task_contract/missing_required_artifact.json" => include_str!("../../../../../../tests/fixtures/agent_task_contract/missing_required_artifact.json"),
        _ => panic!("unknown fixture {relative_path}"),
    };
    serde_json::from_str(raw).expect("fixture outcome")
}

struct FixtureOutcomeExecutor {
    outcome: AgentTaskOutcome,
}

impl AgentTaskExecutorAdapter for FixtureOutcomeExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        let mut outcome = self.outcome.clone();
        outcome.task_id = request.task_id;
        outcome
    }
}

#[test]
fn evidence_command_hydrates_plain_local_path_refs_and_summarizes_unsupported_refs() {
    with_isolated_home(|home| {
        let file_path = home.path().join("plain-evidence.txt");
        std::fs::write(&file_path, "plain local evidence").expect("write evidence file");
        let run_id = "run-cli-evidence-local-path";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(EvidencePathFixtureExecutor {
                local_path: file_path.display().to_string(),
                unsupported_uri: "provider-result://opaque/ref".to_string(),
            }),
        )
        .expect("run completed");

        let (value, exit_code) = evidence(EvidenceArgs {
            run_id: run_id.to_string(),
            kind: None,
            task: Some("task-a".to_string()),
            failure_only: true,
            full: false,
        })
        .expect("evidence loaded");

        assert_eq!(exit_code, 0);
        assert!(value["count"].as_u64().expect("evidence count") >= 2);
        let entries = value["evidence"].as_array().expect("evidence array");
        let path_entry = entries
            .iter()
            .find(|entry| entry["uri"] == file_path.display().to_string())
            .expect("local path evidence");
        assert_eq!(path_entry["source"], "file");
        assert_eq!(path_entry["content"]["text"], "plain local evidence");

        let unsupported = entries
            .iter()
            .find(|entry| entry["source"] == "unsupported")
            .expect("unsupported evidence");
        assert_eq!(unsupported["status"], "ok");
        assert_eq!(
            unsupported["content"]["unsupported_ref"],
            "provider-result://opaque/ref"
        );
        assert!(unsupported["content"]["next_action"].is_string());
    });
}

struct EvidencePathFixtureExecutor {
    local_path: String,
    unsupported_uri: String,
}

impl AgentTaskExecutorAdapter for EvidencePathFixtureExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::Failed,
            summary: Some("failed with path evidence".to_string()),
            failure_classification: Some(AgentTaskFailureClassification::Provider),
            evidence_refs: vec![
                AgentTaskEvidenceRef {
                    kind: "executor-result".to_string(),
                    uri: self.local_path.clone(),
                    label: Some("Plain path".to_string()),
                },
                AgentTaskEvidenceRef {
                    kind: "executor-result".to_string(),
                    uri: self.unsupported_uri.clone(),
                    label: Some("Unsupported ref".to_string()),
                },
            ],
            ..Default::default()
        }
    }
}

#[test]
fn evidence_command_truncates_large_file_evidence() {
    with_isolated_home(|home| {
        let file_path = home.path().join("large.log");
        std::fs::write(&file_path, "x".repeat(20 * 1024)).expect("write evidence file");
        let run_id = "run-cli-evidence-truncated";
        run_loaded_plan(
            test_plan(),
            Some(run_id),
            Arc::new(EvidenceFixtureExecutor {
                run_id: run_id.to_string(),
                file_uri: format!("file://{}", file_path.display()),
            }),
        )
        .expect("run completed");

        let (value, _) = evidence(EvidenceArgs {
            run_id: run_id.to_string(),
            kind: Some("executor-result".to_string()),
            task: Some("task-a".to_string()),
            failure_only: false,
            full: false,
        })
        .expect("evidence loaded");

        assert_eq!(value["count"], 1);
        assert_eq!(value["evidence"][0]["truncated"], true);
        assert_eq!(value["evidence"][0]["bytes_read"], 16 * 1024);
        assert_eq!(value["evidence"][0]["omitted_bytes"], 4 * 1024);
    });
}

struct EvidenceFixtureExecutor {
    run_id: String,
    file_uri: String,
}

impl AgentTaskExecutorAdapter for EvidenceFixtureExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        AgentTaskOutcome {
            task_id: request.task_id.clone(),
            status: AgentTaskOutcomeStatus::Failed,
            summary: Some("failed with evidence".to_string()),
            failure_classification: Some(AgentTaskFailureClassification::Provider),
            evidence_refs: vec![
                AgentTaskEvidenceRef {
                    kind: "executor-result".to_string(),
                    uri: self.file_uri.clone(),
                    label: Some("Executor result".to_string()),
                },
                AgentTaskEvidenceRef {
                    kind: "executor-normalized-output".to_string(),
                    uri: format!(
                        "homeboy://agent-task/run/{}/aggregate#outcome={}",
                        self.run_id, request.task_id
                    ),
                    label: Some("Normalized output".to_string()),
                },
            ],
            outputs: json!({ "api_key": "super-secret", "result": "failed" }),
            ..Default::default()
        }
    }
}

#[test]
fn run_plan_record_run_id_persists_running_status_before_executor_runs() {
    with_temp_home(|| {
        let run_id = "run-plan-durable";
        let observed_status = Arc::new(Mutex::new(None));
        let executor = Arc::new(InspectingExecutor {
            run_id: run_id.to_string(),
            observed_status: Arc::clone(&observed_status),
        });

        let (value, exit_code) =
            run_loaded_plan(test_plan(), Some(run_id), executor).expect("run-plan completed");

        let observed = observed_status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("executor observed durable status");
        assert_eq!(exit_code, 0);
        assert_eq!(value["view"], "summary");
        assert!(value.get("tasks").is_some());
        assert!(value.get("outcomes").is_none());
        assert_eq!(observed.state(), RunExecutionState::Running);
        assert_eq!(observed.tasks[0].state(), ControlPlaneState::Running);
        assert_eq!(
            observed
                .run_owner(homeboy::agents::agent_task_lifecycle::RunOwnerRole::Runner)
                .and_then(|owner| owner.pid()),
            Some(std::process::id())
        );
        assert!(observed.totals.is_none());

        let completed = lifecycle_status(run_id).expect("completed status loaded");
        assert_eq!(completed.state(), RunExecutionState::Succeeded);
        assert_eq!(completed.tasks[0].state(), ControlPlaneState::Succeeded);
        assert!(completed.totals.is_some());
    });
}

#[test]
fn run_plan_lab_context_returns_lossless_terminal_aggregate() {
    with_temp_home(|| {
        let env = homeboy::core::lab_contract::LAB_EXECUTION_RUNNER_ID_ENV;
        let previous = std::env::var_os(env);
        std::env::set_var(env, "homeboy-lab");

        let result = run_loaded_plan(
            test_plan(),
            Some("run-plan-lab-terminal"),
            Arc::new(CapturingExecutor::default()),
        );

        match previous {
            Some(value) => std::env::set_var(env, value),
            None => std::env::remove_var(env),
        }
        let (value, exit_code) = result.expect("Lab run-plan completed");
        assert_eq!(exit_code, 0);
        assert_eq!(value["schema"], "homeboy/agent-task-aggregate/v1");
        assert!(value.get("view").is_none());
        assert!(value
            .get("outcomes")
            .and_then(Value::as_array)
            .is_some_and(|outcomes| !outcomes.is_empty()));
        assert!(value.get("tasks").is_none());
    });
}

#[test]
fn run_plan_fails_fast_when_required_secret_env_is_missing() {
    with_temp_home(|| {
        let missing_secret = "HOMEBOY_AGENT_TASK_MISSING_PROVIDER_SECRET_TEST";
        std::env::remove_var(missing_secret);
        let mut plan = test_plan();
        plan.tasks[0].executor.secret_env = vec![missing_secret.to_string()];
        let executor = Arc::new(CapturingExecutor::default());
        let observed_request = Arc::clone(&executor.observed_request);

        let error = run_loaded_plan(plan, Some("run-plan-missing-secret"), executor)
            .expect_err("missing secret should fail before executor dispatch");

        assert!(observed_request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_none());
        assert_eq!(error.details["field"], "secret_env");
        assert!(error.to_string().contains(missing_secret));
        assert!(error.details["tried"]
            .as_array()
            .expect("remediation hints")
            .iter()
            .any(|hint| hint
                .as_str()
                .is_some_and(|hint| hint.contains("runner-required secret env contracts"))));
        assert!(!error.to_string().contains("secret-value"));
        let failed = lifecycle_status("run-plan-missing-secret")
            .expect("pre-execution failure remains inspectable");
        assert_eq!(failed.state(), RunExecutionState::Failed);
        assert_eq!(
            failed.metadata["pre_execution_failure"]["phase"],
            "prepare_plan_for_execution"
        );
        assert_eq!(
            failed.metadata["pre_execution_failure"]["failure_code"],
            "secret_env"
        );
        assert_eq!(
            failed.metadata["pre_execution_failure"]["provider_executions_consumed"],
            0
        );
    });
}

#[test]
fn run_next_claims_oldest_queued_run_and_leaves_later_runs_queued() {
    with_temp_home(|| {
        agent_task_lifecycle::submit_plan(&test_plan(), Some("run-next-a"))
            .expect("first submitted");
        agent_task_lifecycle::submit_plan(&test_plan(), Some("run-next-b"))
            .expect("second submitted");
        let observed_status = Arc::new(Mutex::new(None));

        let (_value, exit_code) = run_next_queued(Arc::new(InspectingExecutor {
            run_id: "run-next-a".to_string(),
            observed_status: Arc::clone(&observed_status),
        }))
        .expect("claimed run completed");

        let observed = observed_status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("executor observed claimed status");
        let first = lifecycle_status("run-next-a").expect("first status");
        let second = lifecycle_status("run-next-b").expect("second status");

        assert_eq!(exit_code, 0);
        assert_eq!(observed.state(), RunExecutionState::Running);
        assert_eq!(first.state(), RunExecutionState::Succeeded);
        assert_eq!(second.state(), RunExecutionState::Queued);
    });
}

#[test]
fn run_next_returns_unclaimed_when_no_queued_runs_exist() {
    with_temp_home(|| {
        let (value, exit_code) = run_next_queued(Arc::new(InspectingExecutor {
            run_id: "unused".to_string(),
            observed_status: Arc::new(Mutex::new(None)),
        }))
        .expect("run-next checked queue");

        assert_eq!(exit_code, 0);
        assert_eq!(value["claimed"], false);
    });
}

#[test]
fn cancel_command_marks_queued_run_cancelled() {
    with_temp_home(|| {
        agent_task_lifecycle::submit_plan(&test_plan(), Some("run-cli-cancel")).expect("submitted");

        let (value, exit_code) = cancel(CancelArgs {
            run_id: "run-cli-cancel".to_string(),
            full: false,
            reason: Some("not selected".to_string()),
            idempotency_key: Some("cli-cancel-1".to_string()),
        })
        .expect("cancelled");
        let acknowledgement: homeboy_control_plane_contract::ControlPlaneActionAcknowledgement =
            serde_json::from_value(value.clone()).expect("canonical acknowledgement");
        let result: homeboy_control_plane_contract::ControlPlaneCancelResult =
            serde_json::from_value(acknowledgement.result.data.clone()).expect("typed result");
        assert_eq!(
            acknowledgement.result.schema,
            homeboy_control_plane_contract::CONTROL_PLANE_CANCEL_RESULT_SCHEMA
        );
        assert_eq!(
            result.disposition,
            homeboy_control_plane_contract::ControlPlaneCancelDisposition::Cancelled
        );
        assert!(result.terminal);
        assert_eq!(acknowledgement.resource.run.as_str(), "run-cli-cancel");
        let replay = cancel(CancelArgs {
            run_id: "run-cli-cancel".to_string(),
            full: false,
            reason: Some("not selected".to_string()),
            idempotency_key: Some("cli-cancel-1".to_string()),
        })
        .expect("replayed cancellation")
        .0;
        assert_eq!(replay, value);

        assert_eq!(exit_code, 0);
        assert_eq!(
            acknowledgement.resource.state,
            homeboy_control_plane_contract::ControlPlaneState::Cancelled
        );
        let record = agent_task_lifecycle::status("run-cli-cancel").expect("record");
        assert_eq!(record.tasks[0].state(), ControlPlaneState::Cancelled);
        assert_eq!(record.metadata["cancel_reason"], json!("not selected"));
    });
}

#[test]
fn cancel_cook_reports_and_cancels_every_active_attempt() {
    with_temp_home(|| {
        let cook = "cook-cli-cascade";
        let store = test_lifecycle_store();
        let attempts = ["cook-cli-cascade-attempt-1", "cook-cli-cascade-attempt-2"];
        for (i, id) in attempts.into_iter().enumerate() {
            agent_task_lifecycle::submit_plan(&test_plan(), Some(id)).unwrap();
            store.record_cook_attempt(cook, i as u32 + 1, id).unwrap();
            agent_task_lifecycle::mark_running(id).unwrap();
        }
        let (value, code) = cancel(CancelArgs {
            run_id: cook.into(),
            full: false,
            reason: None,
            idempotency_key: None,
        })
        .unwrap();
        assert_eq!(code, 0, "{value}");
        let output = super::super::status::bounded_cancel_report(value);
        assert_eq!(output["cancellation"]["cook_id"], cook);
        let reported = output["cancellation"]["cascaded_attempts"]
            .as_array()
            .unwrap();
        assert_eq!(reported.len(), attempts.len());
        for (attempt, id) in reported.iter().zip(attempts) {
            assert_eq!(attempt["run_id"], id);
            assert_eq!(attempt["state"], "cancelled");
            assert_eq!(
                store.read_record(id).unwrap().state(),
                homeboy_lifecycle_contract::RunExecutionState::Cancelled
            );
        }
    });
}

#[test]
fn reconcile_apply_returns_the_replayable_control_plane_acknowledgement() {
    with_temp_home(|| {
        let run_id = "run-cli-reconcile-action";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("submitted");
        agent_task_lifecycle::cancel_run(run_id, Some("fixture terminal")).expect("terminal");

        let apply = || ReconcileArgs {
            all: false,
            run_id: Some(run_id.to_string()),
            dry_run: false,
            apply: true,
            idempotency_key: Some("cli-reconcile-1".to_string()),
        };
        let (first, exit_code) = reconcile_run(apply()).expect("reconcile action");
        let acknowledgement: homeboy_control_plane_contract::ControlPlaneActionAcknowledgement =
            serde_json::from_value(first.clone()).expect("canonical action acknowledgement");
        assert_eq!(exit_code, 0);
        assert_eq!(
            acknowledgement.schema,
            homeboy_control_plane_contract::CONTROL_PLANE_ACTION_ACKNOWLEDGEMENT_SCHEMA
        );
        assert_eq!(
            acknowledgement.action,
            homeboy_control_plane_contract::ControlPlaneAction::Reconcile
        );
        assert_eq!(acknowledgement.idempotency_key, "cli-reconcile-1");
        assert_eq!(
            acknowledgement.result.schema,
            "homeboy/agent-task-reconcile/v1"
        );

        let replay = reconcile_run(apply()).expect("replay").0;
        assert_eq!(replay, first);

        let preview = reconcile_run(ReconcileArgs {
            all: false,
            run_id: Some(run_id.to_string()),
            dry_run: true,
            apply: false,
            idempotency_key: None,
        })
        .expect("preview")
        .0;
        assert_eq!(preview["authorization"], "preview");
        assert_eq!(preview["schema"], "homeboy/agent-task-reconcile/v1");
    });
}

#[test]
fn reconcile_apply_accounts_for_each_record_in_a_cook_scope() {
    with_temp_home(|| {
        let cook_id = "run-cli-reconcile-scope";
        let attempt_id = agent_task_lifecycle::cook_attempt_run_id(cook_id, 1);
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
            &test_lifecycle_store(),
            cook_id,
        )
        .expect("Cook parent");
        agent_task_lifecycle::submit_plan(&test_plan(), Some(&attempt_id)).expect("Cook attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            &attempt_id,
        )
        .expect("Cook index");
        agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
            record.detached_handoff_for_test().admission =
                agent_task_lifecycle::DetachedAdmission::Materialized;
            record.detached_handoff_for_test().attempt_run_id = Some((&attempt_id).to_string());
        })
        .expect("bind accepted child");

        let (value, exit_code) = reconcile_run(ReconcileArgs {
            all: false,
            run_id: Some(cook_id.to_string()),
            dry_run: false,
            apply: true,
            idempotency_key: Some("cli-reconcile-scope-1".to_string()),
        })
        .expect("scoped reconcile action");

        assert_eq!(exit_code, 0);
        assert_eq!(value["requested_run_id"], cook_id);
        assert_eq!(value["acknowledgements"].as_array().map(Vec::len), Some(2));
        // Reconciliation is owned by one durable control-plane effect per
        // record (#15533), not by a lifecycle-projection claim, so each record
        // is accounted for by its own acknowledgement and idempotency key.
        let acknowledgements = value["acknowledgements"]
            .as_array()
            .expect("acknowledgements");
        let mut keys = std::collections::BTreeSet::new();
        for run_id in [cook_id, attempt_id.as_str()] {
            let prefix = format!("{run_id}:action:reconcile:");
            let matching = acknowledgements
                .iter()
                .filter(|ack| {
                    ack["acknowledgement"]
                        .as_str()
                        .is_some_and(|value| value.starts_with(&prefix))
                })
                .collect::<Vec<_>>();
            assert_eq!(
                matching.len(),
                1,
                "{run_id} receives its own acknowledgement"
            );
            assert!(keys.insert(matching[0]["idempotency_key"].to_string()));
        }
    });
}

/// A provider that reserved a terminal result keeps the run joinable, so
/// cancellation is deliberately not applied. That must be reported as the
/// deferral it is — never as a completed cancellation — and it must not spend
/// the bounded convergence wait on a record cancellation never touched (#12572).
#[test]
fn cancel_command_reports_a_deferred_cancellation_without_claiming_the_run_is_cancelled() {
    with_temp_home(|| {
        let run_id = "run-cli-cancel-deferred";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("submitted");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(RunExecutionState::Running);
            record.metadata["provider_executions"] = json!([{ "state": "succeeded" }]);
        })
        .expect("persist a terminal provider reservation");

        let started = std::time::Instant::now();
        let (value, exit_code) = cancel(CancelArgs {
            run_id: run_id.to_string(),
            full: false,
            reason: None,
            idempotency_key: Some("cli-cancel-deferred-1".to_string()),
        })
        .expect("cancellation request accepted");

        assert_eq!(exit_code, 1);
        assert_eq!(value["outcome"], "failed");
        assert_eq!(
            value["result"]["data"]["disposition"],
            "deferred_for_terminal_provider"
        );
        assert_eq!(value["result"]["data"]["terminal"], false);
        assert_ne!(value["resource"]["state"], "cancelled");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "a deliberate deferral must not consume the convergence wait"
        );
    });
}

#[test]
fn retry_command_returns_the_replayable_control_plane_acknowledgement() {
    with_temp_home(|| {
        let source_run_id = format!("run-retry-{}", "x".repeat(120));
        agent_task_lifecycle::submit_plan(&test_plan(), Some(&source_run_id)).expect("submitted");
        // Retry admission requires a terminal run, which is the only state an
        // operator actually retries from. Cancelling through the lifecycle is
        // the fixture's terminal precondition rather than a raw state write.
        agent_task_lifecycle::cancel_run(&source_run_id, Some("fixture terminalization"))
            .expect("terminalize the retried source run");

        let (value, exit_code) = retry(RetryArgs {
            run_id: source_run_id.clone(),
            new_run_id: Some("run-retry-cli".to_string()),
            run: false,
            force: false,
            idempotency_key: Some("retry-cli-1".to_string()),
        })
        .expect("retry queued");
        let acknowledgement: homeboy_control_plane_contract::ControlPlaneActionAcknowledgement =
            serde_json::from_value(value.clone()).expect("canonical action acknowledgement");

        assert_eq!(exit_code, 0);
        assert_eq!(
            acknowledgement.schema,
            homeboy_control_plane_contract::CONTROL_PLANE_ACTION_ACKNOWLEDGEMENT_SCHEMA
        );
        assert_eq!(
            acknowledgement.action,
            homeboy_control_plane_contract::ControlPlaneAction::Retry
        );
        assert_eq!(acknowledgement.idempotency_key, "retry-cli-1");
        assert_eq!(
            acknowledgement.result.data["record"]["run_id"],
            "run-retry-cli"
        );
        assert_eq!(acknowledgement.result.data["record"]["state"], "queued");
        assert_eq!(
            acknowledgement.result.data["record"]["metadata"]["retry_of"],
            json!(source_run_id)
        );
        assert_eq!(
            value,
            serde_json::to_value(&acknowledgement).expect("serialize canonical acknowledgement")
        );
        let replay = retry(RetryArgs {
            run_id: source_run_id,
            new_run_id: Some("run-retry-cli".to_string()),
            run: false,
            force: false,
            idempotency_key: Some("retry-cli-1".to_string()),
        })
        .expect("replayed retry")
        .0;
        assert_eq!(replay, value);
        assert_eq!(
            homeboy::agents::agent_task_lifecycle::list_records_in_store(
                &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap()
            )
            .expect("records")
            .len(),
            2,
            "replay must not reserve another successor"
        );
    });
}

#[test]
fn cook_retry_run_executes_the_replacement_through_its_cook_lifecycle() {
    with_temp_home(|| {
        RETRY_RUN_DISPATCHES.store(0, Ordering::SeqCst);
        let cook_id = "cook-retry-run";
        let source_run_id = "cook-retry-run-attempt-1";
        let plan = test_plan();
        let options = homeboy::agents::agent_task_service::CookRequest {
            identity: homeboy::agents::agent_task_service::CookIdentity {
                cook_id: cook_id.to_string(),
                initial_run_id: source_run_id.to_string(),
                initial_plan: plan.clone(),
            },
            workspace: homeboy::agents::agent_task_service::CookWorkspace {
                to_worktree: "fixture@retry-run".to_string(),
                source_worktree_path: None,
                task_base_sha: None,
                source_refs: Vec::new(),
            },
            provider_transport: homeboy::agents::agent_task_service::CookProviderTransport {
                provider_invocation: None,
                attempt_dispatcher: Some(Arc::new(RetryRunDispatcher)),
            },
            gates: Default::default(),
            retry_policy: homeboy::agents::agent_task_service::CookRetryPolicy { max_attempts: 2 },
            finalization: homeboy::agents::agent_task_service::CookFinalization {
                publish_mode: Default::default(),
                publish_incomplete_draft: false,
                no_finalize: true,
                draft_pr: false,
                base: "main".to_string(),
                head: None,
                title: "Cook retry run".to_string(),
                commit_message: "Cook retry run".to_string(),
                protected_branches: Vec::new(),
            },
            harvest_context: homeboy::agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()
                .expect("harvest context"),
        };
        homeboy::agents::agent_task_service::persist_initial_recipe(&options)
            .expect("persist immutable Cook recipe");
        agent_task_lifecycle::submit_plan(&plan, Some(source_run_id))
            .expect("persist source Cook attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            source_run_id,
        )
        .expect("bind source attempt to Cook");
        agent_task_lifecycle::record_pre_execution_failure(
            source_run_id,
            &plan,
            "provider_execution",
            &Error::internal_unexpected("provider interrupted").with_retryable(true),
        )
        .expect("terminalize retryable source attempt");

        let executor = Arc::new(CountingCookExecutor::default());
        let (value, _exit_code) = retry_with(
            RetryArgs {
                run_id: source_run_id.to_string(),
                new_run_id: None,
                run: false,
                force: false,
                idempotency_key: Some("cook-retry-run-1".to_string()),
            },
            executor.clone(),
        )
        .expect("retry --run resumes the Cook lifecycle");

        let _ = value;
        let recipe = homeboy::agents::agent_task_service::load_recipe(cook_id).unwrap();
        execute_retry_step_fixture(
            &recipe.attempts.last().unwrap().run_id,
            executor.clone(),
            |_| Ok(Some(Arc::new(RetryRunDispatcher))),
        )
        .unwrap();
        assert_eq!(RETRY_RUN_DISPATCHES.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn competing_retry_run_consumers_dispatch_a_queued_cook_replacement_exactly_once() {
    with_temp_home(|| {
        RETRY_RUN_DISPATCHES.store(0, Ordering::SeqCst);
        let cook_id = "cook-retry-run-competing";
        let source_run_id = "cook-retry-run-competing-attempt-1";
        let plan = test_plan();
        let options = homeboy::agents::agent_task_service::CookRequest {
            identity: homeboy::agents::agent_task_service::CookIdentity {
                cook_id: cook_id.to_string(),
                initial_run_id: source_run_id.to_string(),
                initial_plan: plan.clone(),
            },
            workspace: homeboy::agents::agent_task_service::CookWorkspace {
                to_worktree: "fixture@retry-run-competing".to_string(),
                source_worktree_path: None,
                task_base_sha: None,
                source_refs: Vec::new(),
            },
            provider_transport: homeboy::agents::agent_task_service::CookProviderTransport {
                provider_invocation: None,
                attempt_dispatcher: Some(Arc::new(RetryRunDispatcher)),
            },
            gates: Default::default(),
            retry_policy: homeboy::agents::agent_task_service::CookRetryPolicy { max_attempts: 2 },
            finalization: homeboy::agents::agent_task_service::CookFinalization {
                publish_mode: Default::default(),
                publish_incomplete_draft: false,
                no_finalize: true,
                draft_pr: false,
                base: "main".to_string(),
                head: None,
                title: "Competing Cook retry run".to_string(),
                commit_message: "Competing Cook retry run".to_string(),
                protected_branches: Vec::new(),
            },
            harvest_context: homeboy::agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()
                .expect("harvest context"),
        };
        homeboy::agents::agent_task_service::persist_initial_recipe(&options)
            .expect("persist immutable Cook recipe");
        agent_task_lifecycle::submit_plan(&plan, Some(source_run_id))
            .expect("persist source Cook attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &test_lifecycle_store(),
            cook_id,
            1,
            source_run_id,
        )
        .expect("bind source attempt to Cook");
        agent_task_lifecycle::record_pre_execution_failure(
            source_run_id,
            &plan,
            "provider_execution",
            &Error::internal_unexpected("provider interrupted").with_retryable(true),
        )
        .expect("terminalize retryable source attempt");

        let replacement = homeboy::agents::agent_task_service::retry(
            source_run_id,
            homeboy::agents::agent_task_service::AgentTaskRetryOptions::default(),
        )
        .expect("reserve one queued replacement");
        let barrier = Arc::new(Barrier::new(2));
        let consumers = (0..2)
            .map(|_| {
                let barrier = barrier.clone();
                let run_id = replacement.record.run_id.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    execute_retry_step_fixture(
                        &run_id,
                        Arc::new(CountingCookExecutor::default()),
                        |_| Ok(Some(Arc::new(RetryRunDispatcher))),
                    )
                })
            })
            .collect::<Vec<_>>();
        for consumer in consumers {
            consumer
                .join()
                .expect("retry consumer joins")
                .expect("retry consumer converges");
        }

        assert_eq!(RETRY_RUN_DISPATCHES.load(Ordering::SeqCst), 1);
        let record = agent_task_lifecycle::reconcile_status(&replacement.record.run_id)
            .expect("read replacement record");
        assert_eq!(record.metadata["retry_of"], source_run_id);
        assert_eq!(record.metadata["cook_id"], cook_id);
        assert_eq!(
            Some(record.execution_step_process().unwrap().intent_id.as_str()),
            replacement.record.metadata["execution_scheduling"]["current_intent_id"].as_str()
        );
    });
}

#[test]
fn recover_external_proof_requires_regate_and_authorization() {
    let parse = |extra: &[&str]| {
        let mut argv = vec!["homeboy", "agent-task", "recover", "cook-12788"];
        argv.extend_from_slice(extra);
        Cli::try_parse_from(argv)
    };
    assert!(parse(&["--regate", "--promotion", "{}"]).is_err());
    assert!(parse(&["--promotion", "{}", "--reason", "x"]).is_err());
    assert!(parse(&["--regate", "--promotion", "{}", "--reason", " "]).is_err());
    assert!(parse(&["--regate", "--promotion", "{}", "--reason", "x"]).is_ok());
}

#[test]
fn recover_replacement_file_gates_are_snapshotted_before_execution() {
    let temp = tempfile::tempdir().expect("tempdir");
    let public = temp.path().join("public-gate.sh");
    let private = temp.path().join("private-gate.sh");
    std::fs::write(&public, "test -f Cargo.toml\n").expect("write public gate");
    std::fs::write(&private, "test -n \"$TOKEN\"\n").expect("write private gate");
    let cli = Cli::try_parse_from([
        "homeboy",
        "agent-task",
        "recover",
        "cook-12788",
        "--verify-file",
        public.to_str().expect("public path"),
        "--private-verify-file",
        private.to_str().expect("private path"),
        "--regate",
    ])
    .expect("replacement verification command parses");
    let Commands::AgentTask(args) = cli.command else {
        panic!("agent-task command");
    };
    let AgentTaskCommand::Recover(mut args) = args.command else {
        panic!("recover command");
    };
    args.gates
        .snapshot_file_inputs()
        .expect("snapshot gate files");
    std::fs::write(&public, "exit 1\n").expect("mutate public gate");
    std::fs::write(&private, "exit 1\n").expect("mutate private gate");

    assert_eq!(args.gates.verify, ["test -f Cargo.toml\n"]);
    assert_eq!(args.gates.private_verify, ["test -n \"$TOKEN\"\n"]);
    assert!(args.gates.verify_file.is_empty());
    assert!(args.gates.private_verify_file.is_empty());
    assert_eq!(args.gates.input_sources[0].source_kind, "file");
    assert_eq!(args.gates.input_sources[1].path, None);
}

#[test]
fn resume_from_a_different_build_executes_in_process_and_returns_replayable_acknowledgement() {
    with_temp_home(|| {
        agent_task_lifecycle::submit_plan(&test_plan(), Some("run-resume-cli")).expect("submitted");
        agent_task_lifecycle::rewrite_record_for_test("run-resume-cli", |record| {
            record.metadata["controller_runtime"]["originating"] = json!({
                "build_identity": "homeboy previous-build",
                "pinned_executable": "/missing/previous-build/homeboy",
                "sha256": "unavailable"
            });
        })
        .expect("stamp previous build identity");
        let observed_status = Arc::new(Mutex::new(None));

        let (value, exit_code) = run_recover_with_executor(
            "run-resume-cli".to_string(),
            false,
            Some("resume-cli-1".to_string()),
            Arc::new(InspectingExecutor {
                run_id: "run-resume-cli".to_string(),
                observed_status: Arc::clone(&observed_status),
            }),
        )
        .expect("resumed");

        let observed = observed_status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("executor observed status");
        let completed = lifecycle_status("run-resume-cli").expect("completed status");

        assert_eq!(exit_code, 0);
        let acknowledgement: homeboy_control_plane_contract::ControlPlaneActionAcknowledgement =
            serde_json::from_value(value.clone()).expect("canonical action acknowledgement");
        assert_eq!(
            acknowledgement.schema,
            homeboy_control_plane_contract::CONTROL_PLANE_ACTION_ACKNOWLEDGEMENT_SCHEMA
        );
        assert_eq!(
            acknowledgement.action,
            homeboy_control_plane_contract::ControlPlaneAction::Recover
        );
        assert_eq!(acknowledgement.idempotency_key, "resume-cli-1");
        assert_eq!(
            acknowledgement.resource.state,
            homeboy_control_plane_contract::ControlPlaneState::Succeeded
        );
        assert!(observed.metadata["resume_requested_at"].is_string());
        assert_eq!(completed.state(), RunExecutionState::Succeeded);

        let replay_executor = Arc::new(CapturingExecutor::default());
        let replay = run_recover_with_executor(
            "run-resume-cli".to_string(),
            false,
            Some("resume-cli-1".to_string()),
            replay_executor.clone(),
        )
        .expect("replayed resume")
        .0;
        assert_eq!(replay, value);
        assert!(replay_executor
            .observed_request
            .lock()
            .expect("executor lock")
            .is_none());
    });
}

#[test]
fn bridge_resume_reprojects_historical_lab_artifacts_and_preserves_status_cursor_shape() {
    with_temp_home(|| {
        let run_id = "run-cli-bridge-reconcile";
        let task_id = "task-a";
        let artifact_id = "patch";
        let patch = "diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new\n";
        let mut hasher = Sha256::new();
        hasher.update(patch.as_bytes());
        let sha256 = format!("{:x}", hasher.finalize());
        let plan = test_plan();

        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted historical plan");
        let aggregate: AgentTaskAggregate = serde_json::from_value(json!({
            "schema": "homeboy/agent-task-aggregate/v1",
            "plan_id": plan.plan_id,
            "status": "succeeded",
            "totals": { "skipped": 0, "succeeded": 1, "failed": 0 },
            "events": [
                { "task_id": task_id, "state": "running", "attempt": 1 },
                { "task_id": task_id, "state": "succeeded", "attempt": 1 }
            ],
            "outcomes": [{
                "schema": AGENT_TASK_OUTCOME_SCHEMA,
                "task_id": task_id,
                "status": "succeeded",
                "artifacts": [{
                    "schema": AGENT_TASK_ARTIFACT_SCHEMA,
                    "id": artifact_id,
                    "kind": "patch",
                    "path": "/runner/executor-finalized/patch.diff",
                    "size_bytes": patch.len(),
                    "sha256": sha256,
                    "metadata": { "executor_artifact_finalized": true }
                }]
            }]
        }))
        .expect("historical aggregate");
        agent_task_lifecycle::record_run_aggregate(run_id, &plan, &aggregate)
            .expect("persist historical aggregate");
        agent_task_lifecycle::record_runner_job_identity(
            run_id,
            "lab-historical-missing",
            "job-historical",
        )
        .expect("persist Lab identity");

        let finalized = homeboy::core::paths::artifact_root()
            .expect("artifact root")
            .join("executor-finalized")
            .join(run_id)
            .join(artifact_id);
        std::fs::create_dir_all(finalized.parent().expect("finalized parent"))
            .expect("create finalized parent");
        std::fs::write(&finalized, patch).expect("write controller-finalized bytes");

        let store = homeboy::core::observation::ObservationStore::open_initialized()
            .expect("observation store");
        assert!(store
            .list_artifacts(run_id)
            .expect("artifacts before bridge")
            .is_empty());

        let (value, exit_code) = super::super::recover::recover(RecoverArgs {
            id: run_id.to_string(),
            full: true,
            idempotency_key: Some("terminal-recovery".to_string()),
            ..Default::default()
        })
        .expect("resume reconciles terminal projection");

        assert_eq!(exit_code, 0);
        assert_eq!(value["schema"], "homeboy/agent-task-aggregate/v1");
        assert_eq!(value["status"], "succeeded");
        let artifacts = store.list_artifacts(run_id).expect("projected artifacts");
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].artifact_type, "file");
        assert_eq!(
            homeboy::agents::agent_task_lifecycle::verified_controller_artifact_projection_path(
                run_id,
                task_id,
                &aggregate.outcomes[0].artifacts[0],
            )
            .expect("projection lookup"),
            Some(std::path::PathBuf::from(&artifacts[0].path))
        );

        super::super::recover::recover(RecoverArgs {
            id: run_id.to_string(),
            full: true,
            idempotency_key: Some("terminal-recovery".to_string()),
            ..Default::default()
        })
        .expect("automatic reconciliation is idempotent");
        assert_eq!(
            store
                .list_artifacts(run_id)
                .expect("artifacts after retry")
                .len(),
            1
        );
    });
}

#[test]
fn ordinary_resume_keeps_aggregate_output_shape() {
    with_temp_home(|| {
        let run_id = "run-cli-resume-ordinary";
        let plan = test_plan();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted plan");
        let aggregate: AgentTaskAggregate = serde_json::from_value(json!({
            "schema": "homeboy/agent-task-aggregate/v1",
            "plan_id": plan.plan_id,
            "status": "succeeded",
            "totals": { "skipped": 0, "succeeded": 1, "failed": 0 },
            "outcomes": [{
                "schema": AGENT_TASK_OUTCOME_SCHEMA,
                "task_id": "task-a",
                "status": "succeeded"
            }]
        }))
        .expect("terminal aggregate");
        agent_task_lifecycle::record_run_aggregate(run_id, &plan, &aggregate)
            .expect("persist terminal aggregate");
        // 256794febf "fix(actions): finalize control-plane recovery" scoped
        // terminal resume eligibility to runs with durable runner evidence:
        // only those can be idempotently reprojected without reopening
        // execution. A bare local terminal record has no runner evidence and
        // is correctly ineligible for resume.
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.metadata["runner_id"] = json!("homeboy-lab");
            record.metadata["runner_job_id"] = json!("homeboy-lab-job-1");
        })
        .expect("attach runner evidence to the terminal record");

        let (value, exit_code) = super::super::recover::recover(RecoverArgs {
            id: run_id.to_string(),
            full: true,
            idempotency_key: Some("ordinary-terminal".to_string()),
            ..Default::default()
        })
        .expect("ordinary resume returns terminal aggregate");

        assert_eq!(exit_code, 0);
        assert_eq!(value["schema"], "homeboy/agent-task-aggregate/v1");
        assert_eq!(value["status"], "succeeded");
        assert!(value.get("latest_event_cursor").is_none());
    });
}

#[test]
fn run_plan_maps_resolved_component_worktree_before_provider_dispatch() {
    with_temp_home(|| {
        let workspace = tempfile::tempdir().expect("workspace");
        init_runtime_component_checkout(workspace.path());
        let workspace_root = workspace.path().display().to_string();
        let observed_request = Arc::new(Mutex::new(None));
        let executor = Arc::new(CapturingExecutor {
            observed_request: Arc::clone(&observed_request),
        });
        let mut plan = test_plan();
        plan.tasks[0].workspace.kind = Some("component-worktree".to_string());
        plan.tasks[0].workspace.component_id = Some("sample-agent-runtime".to_string());
        plan.tasks[0].workspace.branch = Some("fix/runtime-guidance".to_string());
        plan.tasks[0].workspace.base_ref = Some("origin/main".to_string());
        plan.tasks[0].workspace.task_url =
            Some("https://github.com/example/sample-agent-runtime/issues/179".to_string());
        plan.tasks[0].workspace.cleanup = Some("preserve".to_string());
        plan.tasks[0].workspace.materialization = json!({
            "root": workspace_root
        });

        let (_value, exit_code) =
            run_loaded_plan(plan, None, executor).expect("run-plan completed");
        let observed = observed_request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("provider saw request");

        assert_eq!(exit_code, 0);
        assert_eq!(
            observed.workspace.mode,
            homeboy::agents::agent_task::AgentTaskWorkspaceMode::Existing
        );
        let executor_workspace = std::path::PathBuf::from(
            observed
                .workspace
                .root
                .as_deref()
                .expect("executor workspace"),
        );
        assert_ne!(executor_workspace, workspace.path());
        assert!(
            !executor_workspace.exists(),
            "the isolated attempt workspace is retired after the executor returns"
        );
        assert_eq!(
            observed.workspace.slug.as_deref(),
            Some("sample-agent-runtime")
        );
        assert!(observed.workspace.kind.is_none());
        assert!(observed.workspace.component_id.is_none());
        assert!(observed.workspace.branch.is_none());
        assert!(observed.workspace.base_ref.is_none());
        assert!(observed.workspace.task_url.is_none());
        assert!(observed.workspace.cleanup.is_none());
        assert!(observed.workspace.materialization.is_null());
    });
}

#[test]
fn durable_run_plan_preserves_materialized_worktree_branch_for_discovery() {
    with_temp_home(|| {
        let workspace = tempfile::tempdir().expect("workspace");
        init_runtime_component_checkout(workspace.path());
        let mut plan = test_plan();
        plan.tasks[0].workspace.kind = Some("component-worktree".to_string());
        plan.tasks[0].workspace.component_id = Some("sample-agent-runtime".to_string());
        plan.tasks[0].workspace.branch = Some("fix/durable-branch".to_string());
        plan.tasks[0].workspace.base_ref = Some("origin/main".to_string());
        plan.tasks[0].workspace.materialization = json!({
            "root": workspace.path().display().to_string()
        });

        run_loaded_plan(
            plan,
            Some("materialized-branch-run"),
            Arc::new(CapturingExecutor::default()),
        )
        .expect("durable run-plan completed");

        let report = homeboy::agents::agent_task_service::discover_runs_with_options(
            homeboy::agents::agent_task_service::AgentTaskDiscoveryFilter::All,
            homeboy::agents::agent_task_service::AgentTaskDiscoveryOptions {
                branch: Some("fix/durable-branch".to_string()),
                ..Default::default()
            },
        )
        .expect("discover materialized durable run");
        assert_eq!(report.runs.len(), 1);
        assert_eq!(report.runs[0].run_id, "materialized-branch-run");
        assert_eq!(report.runs[0].branch.as_deref(), Some("fix/durable-branch"));
    });
}

#[test]
fn run_plan_rejects_component_worktree_without_branch() {
    with_temp_home(|| {
        let mut plan = test_plan();
        plan.tasks[0].workspace.kind = Some("component-worktree".to_string());
        plan.tasks[0].workspace.component_id = Some("sample-agent-runtime".to_string());

        let error = run_loaded_plan(plan, None, Arc::new(CapturingExecutor::default()))
            .expect_err("component worktree without branch rejected");
        let message = error.to_string();

        assert!(message.contains("workspace.branch"));
        assert!(message.contains("requires branch"));
    });
}

/// Build cook args toggling whether a `--verify` gate and `--no-finalize` are
/// present, so the gate-requirement validation (#7608) can be exercised both
/// ways. The run id is fixed; callers rely only on the early gate check.
fn gate_requirement_cook_args(
    source: &std::path::Path,
    with_verify: bool,
    no_finalize: bool,
) -> AgentTaskCookArgs {
    let mut args = vec![
        "homeboy".to_string(),
        "agent-task".to_string(),
        "cook".to_string(),
        "--prompt".to_string(),
        "read-only exploration".to_string(),
        "--cwd".to_string(),
        source.display().to_string(),
        "--to-worktree".to_string(),
        source.display().to_string(),
        "--backend".to_string(),
        "fixture".to_string(),
        "--run-id".to_string(),
        "cook-gate-requirement".to_string(),
    ];
    if with_verify {
        args.push("--verify".to_string());
        args.push("true".to_string());
    }
    if no_finalize {
        args.push("--no-finalize".to_string());
    }
    let cli = Cli::parse_from(args);
    let Commands::AgentTask(agent_task) = cli.command else {
        panic!("agent-task command");
    };
    let AgentTaskCommand::Cook(cook) = agent_task.command else {
        panic!("cook command");
    };
    *cook
}

#[test]
fn cook_without_gate_but_with_no_finalize_passes_the_gate_requirement() {
    // #7608: a read-only / exploratory `--no-finalize` cook has nothing to
    // publish, so it must not be rejected for lacking a deterministic gate.
    // It should get past the gate-requirement check; whatever it fails on
    // afterwards, it must NOT be the "requires ... --verify" rejection.
    with_temp_home(|| {
        let source = tempfile::tempdir().expect("source checkout");
        init_runtime_component_checkout(source.path());
        let target_root = tempfile::tempdir().expect("linked worktree parent");
        let target = target_root.path().join("task");
        assert!(Command::new("git")
            .args([
                "worktree",
                "add",
                "-b",
                "fixture-gate-no-finalize",
                target.to_str().expect("target path"),
                "HEAD",
            ])
            .current_dir(source.path())
            .status()
            .expect("create linked worktree")
            .success());

        let result = run_cook(
            gate_requirement_cook_args(&target, false, true),
            CookEntryContext {
                executor: Arc::new(CapturingExecutor::default()),
                attempt_dispatcher: None,
                progress: None,
                provenance: None,
            },
        );

        if let Err(error) = result {
            assert!(
                !error.message.contains("deterministic") && !error.message.contains("--verify"),
                "a --no-finalize cook must not be rejected for a missing gate, got: {}",
                error.message
            );
        }
    });
}

#[test]
fn cook_without_gate_and_finalizing_reports_actionable_gate_error() {
    // #7608: a finalizing cook (no --no-finalize) still requires a gate, but
    // the rejection must be actionable — naming the flag and giving
    // copy-pasteable next steps rather than a bare validation stub.
    with_temp_home(|| {
        let source = tempfile::tempdir().expect("source checkout");
        init_runtime_component_checkout(source.path());
        let target_root = tempfile::tempdir().expect("linked worktree parent");
        let target = target_root.path().join("task");
        assert!(Command::new("git")
            .args([
                "worktree",
                "add",
                "-b",
                "fixture-gate-finalize",
                target.to_str().expect("target path"),
                "HEAD",
            ])
            .current_dir(source.path())
            .status()
            .expect("create linked worktree")
            .success());

        let error =
            validate_cook_admission(&mut gate_requirement_cook_args(&target, false, false), None)
                .expect_err("finalizing cook without a gate is rejected");

        assert_eq!(error.details["field"], "verify");
        assert!(
            error.message.contains("--verify") || error.message.contains("--private-verify"),
            "error should name the verify flag: {}",
            error.message
        );
        let hints = error.details["tried"]
            .as_array()
            .expect("actionable remediation hints");
        assert!(
            hints
                .iter()
                .any(|hint| hint.as_str().is_some_and(|hint| hint.contains("--verify"))),
            "a hint must give a copy-pasteable --verify example: {hints:?}"
        );
        assert!(
            hints.iter().any(|hint| hint
                .as_str()
                .is_some_and(|hint| hint.contains("--no-finalize"))),
            "a hint must point read-only cooks at --no-finalize: {hints:?}"
        );
    });
}

/// One durable Cook record, four read surfaces, one verdict (#15885).
///
/// The fixture is the production split from the issue: the observation row
/// says `pass` (or was marked `stale`), but the promoted candidate never
/// verified, so the lifecycle record and the canonical control-plane state are
/// `candidate_recoverable` (#19665: the state is written, not overridden on
/// read). Every surface must report that state, and none may read the
/// observation row as the verdict.
#[test]
fn every_cook_read_surface_reports_the_same_canonical_verdict() {
    use crate::commands::runs::{runs_dossier_in_store, show_run_in_store, RunsOutput};
    use homeboy::core::observation::{ObservationStore, RunStatus};

    for observation_status in [RunStatus::Pass, RunStatus::Stale] {
        with_temp_home(|| {
            let run_id = "run-cli-unified-cook-verdict";
            agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("persist attempt");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.set_state_for_test(RunExecutionState::CandidateRecoverable);
                homeboy_agents::agent_task_service::set_cook_delivery_artifact_for_test(
                    &mut record.metadata,
                    "/promotion",
                    json!({
                        "status": "verification_pending",
                        "task_id": "task-a",
                    }),
                );
            })
            .expect("persist unverified candidate");
            let store = ObservationStore::open_initialized().expect("observation store");
            store
                .finish_run(run_id, observation_status, None)
                .expect("pin the diverged observation status");
            let observation = observation_status.as_str().to_string();

            // agent-task status: the canonical control-plane projection.
            let (status_value, _) = status(StatusArgs {
                summary: false,
                json: false,
                run_id: run_id.to_string(),
                more_run_ids: Vec::new(),
                batch: None,
                all: false,
                full: false,
                exact: true,
                strict_subject_exit: false,
                watch: false,
                interval: "5s".to_string(),
                timeout: "30m".to_string(),
            })
            .expect("status");
            assert_eq!(status_value["state"], "candidate_recoverable");
            let reason = status_value["reason"]
                .as_str()
                .expect("status names why the Cook has not completed")
                .to_string();

            // runs show: the canonical state, the observation row kept aside.
            let (show, _) = show_run_in_store(&store, run_id).expect("runs show");
            let RunsOutput::Show(show) = show else {
                panic!("expected show output");
            };
            assert_eq!(show.run.summary.status, "candidate_recoverable");
            assert_eq!(
                show.run.observation_status.as_deref(),
                Some(observation.as_str())
            );
            let cook = show
                .run
                .cook
                .as_ref()
                .expect("runs show carries the verdict");
            assert_eq!(cook.state, "candidate_recoverable");
            assert_eq!(cook.reason.as_deref(), Some(reason.as_str()));
            assert_eq!(cook.candidate.as_deref(), Some("verification_pending"));

            // runs evidence --dossier: same state, never `stale_running_record` from the row.
            let (dossier, _) =
                runs_dossier_in_store(&store, run_id).expect("runs evidence --dossier");
            let RunsOutput::Dossier(dossier) = dossier else {
                panic!("expected dossier output");
            };
            assert_eq!(dossier.status.status, "candidate_recoverable");
            assert!(!dossier.status.stale);
            assert_eq!(
                dossier.status.category.as_deref(),
                Some("candidate_recoverable")
            );
            assert_eq!(dossier.status.reason.as_deref(), Some(reason.as_str()));
            assert_eq!(
                dossier.status.observation_status.as_deref(),
                Some(observation.as_str())
            );
            assert_eq!(dossier.cook.as_ref(), Some(cook));
            assert!(dossier
                .next_commands
                .iter()
                .any(|command| command.command == cook.next_action));

            // diagnose: same state, and it explains the stall instead of
            // reporting "no root cause".
            let (diagnosis, _) = diagnose(DiagnoseArgs {
                run_id: run_id.to_string(),
                full: false,
            })
            .expect("diagnose");
            assert_eq!(diagnosis["state"], "candidate_recoverable");
            assert_eq!(diagnosis["record_state"], "candidate_recoverable");
            assert_eq!(diagnosis["diagnosis_outcome"], "cook_state_explained");
            assert_eq!(diagnosis["cook_verdict"]["reason"], reason.as_str());
            assert_eq!(
                diagnosis["cook_verdict"]["next_action"],
                cook.next_action.as_str()
            );
        });
    }
}

#[test]
fn cook_status_follows_recovery_attempt_instead_of_historical_candidate() {
    with_temp_home(|| {
        let cook = "status-current-cook";
        let first = "status-current-attempt-1";
        let second = "status-current-attempt-2";
        persist_recipe_only_cook(cook, first);
        let recipes =
            homeboy::agents::agent_task_service::CookRecipeStore::from_current_data_root().unwrap();
        let plan = recipes.load_recipe(cook).unwrap().attempts[0].plan.clone();
        recipes
            .record_recipe_attempt(cook, 2, second, &plan)
            .unwrap();
        for (number, id) in [(1, first), (2, second)] {
            agent_task_lifecycle::submit_plan(&plan, Some(id)).unwrap();
            agent_task_lifecycle::record_cook_attempt_in_store(
                &test_lifecycle_store(),
                cook,
                number,
                id,
            )
            .unwrap();
        }
        for (run, sha) in [(first, "a".repeat(40)), (second, "b".repeat(40))] {
            agent_task_lifecycle::rewrite_record_for_test(run, |record| {
                record.candidate = Some(homeboy::agents::agent_task::AgentTaskCandidate {
                    base_sha: "c".repeat(40),
                    candidate_sha: sha.clone(),
                    tree_sha: "d".repeat(40),
                });
            })
            .unwrap();
        }
        agent_task_lifecycle::rewrite_record_for_test(first, |record| {
            record.set_state_for_test(RunExecutionState::CandidateRecoverable);
        })
        .unwrap();
        agent_task_lifecycle::rewrite_record_for_test(second, |record| {
            record.set_state_for_test(RunExecutionState::Running);
            record.set_runner_pid_for_test(std::process::id());
        })
        .unwrap();
        let read = || {
            status(StatusArgs {
                run_id: cook.into(),
                interval: "5s".into(),
                timeout: "30m".into(),
                ..Default::default()
            })
            .unwrap()
            .0
        };
        let running = read();
        assert_eq!(running["run"], second);
        assert_eq!(running["state"], "running");
        let summary = crate::commands::agent_task_summary::render_agent_task_summary(
            crate::commands::agent_task_summary::AgentTaskSummaryKind::Status,
            &running,
        )
        .unwrap();
        assert!(
            !summary.contains("Next: homeboy agent-task recover"),
            "{summary}"
        );
        assert!(summary.contains("--watch"), "{summary}");
        for state in [
            RunExecutionState::Succeeded,
            RunExecutionState::CandidateRecoverable,
        ] {
            agent_task_lifecycle::rewrite_record_for_test(second, |record| {
                record.set_state_for_test(state);
                record.set_cook_continuation_for_test(Some(
                    agent_task_lifecycle::CookContinuation::claimed_by_this_process_for_test(cook),
                ));
                let now = chrono::Utc::now().to_rfc3339();
                record.set_promotion_progress_for_test(Some(
                    serde_json::from_value(json!({
                        "phase": "gate", "active": true, "started_at": now, "updated_at": now,
                        "runner_job_id": "lab-gate-attempt-2"
                    }))
                    .unwrap(),
                ));
            })
            .unwrap();
            let status = read();
            assert_eq!(status["run"], second);
            assert_eq!(status["state"], "running");
            assert_eq!(status["phase"], "gating");
            assert_eq!(status["cook_summary"]["terminal"], false);
            assert_eq!(status["live_phase"]["runner_job_id"], "lab-gate-attempt-2");
            let (diagnosis, _) = diagnose(DiagnoseArgs {
                run_id: cook.into(),
                full: false,
            })
            .unwrap();
            assert_eq!(diagnosis["run_id"], second);
            assert_eq!(diagnosis["state"], "running");
            assert!(diagnosis["failure"].is_null());
            assert!(!diagnosis["next_commands"].to_string().contains(first));
            for observation in [&status, &diagnosis] {
                assert_eq!(observation["provisional"], true);
                assert_eq!(observation["cook_summary"]["head_sha"], "b".repeat(40));
            }
        }
        let receipt = homeboy::agents::agent_task_service::cancel_recovery_step(
            second,
            std::time::Duration::ZERO,
        )
        .unwrap();
        assert_eq!(receipt["status"], "cancel_pending");
        assert_eq!(receipt["job_id"], "lab-gate-attempt-2");
        agent_task_lifecycle::rewrite_record_for_test(second, |record| {
            record.set_cook_continuation_for_test(None);
            record.set_promotion_progress_for_test(None);
            record.set_state_for_test(RunExecutionState::Succeeded);
        })
        .unwrap();
        agent_task_lifecycle::record_cook_finalization_in_store(
            &test_lifecycle_store(),
            second,
            json!({"status":"review_ready","pr_url":"https://example.test/pull/16535"}),
        )
        .unwrap();
        let ready = read();
        let summary = crate::commands::agent_task_summary::render_agent_task_summary(
            crate::commands::agent_task_summary::AgentTaskSummaryKind::Status,
            &ready,
        )
        .unwrap();
        assert!(summary.contains("review_ready"), "{summary}");
        assert!(
            summary.contains("https://example.test/pull/16535"),
            "{summary}"
        );
    });
}

/// A no-progress recovery must change diagnose's public next-step advice.
#[test]
fn diagnose_names_cancel_after_recovery_makes_no_progress() {
    use homeboy::agents::agent_task_service::{self as service, CookRecoveryPerformer};
    struct NoProgress;
    impl CookRecoveryPerformer for NoProgress {
        fn preflight_continue_cook(&self, _: &str, _: bool) -> homeboy::core::Result<(Value, i32)> {
            unreachable!()
        }
        fn retry(&self, run: &str) -> homeboy::core::Result<(Value, i32)> {
            Ok((
                json!({"latest_run_id": run, "status": "retry_not_scheduled"}),
                0,
            ))
        }
        fn reconcile(&self, _: &str) -> homeboy::core::Result<(Value, i32)> {
            unreachable!()
        }
        fn adopt(&self, _: &str, _: &str) -> homeboy::core::Result<(Value, i32)> {
            unreachable!()
        }
    }
    with_temp_home(|| {
        let cook = "diagnose-no-progress";
        let run = "diagnose-no-progress-attempt-1";
        persist_recipe_only_cook(cook, run);
        let plan = AgentTaskPlan::new(
            "cook-cli-recipe-only-plan",
            vec![serde_json::from_value(json!({
                "task_id": "provider",
                "executor": { "backend": "fixture", "model": "fixture-model" },
                "instructions": "recover the durable Cook lifecycle only"
            }))
            .unwrap()],
        );
        agent_task_lifecycle::submit_plan(&plan, Some(run)).unwrap();
        agent_task_lifecycle::record_cook_attempt_in_store(&test_lifecycle_store(), cook, 1, run)
            .unwrap();
        agent_task_lifecycle::record_pre_execution_failure(
            run,
            &plan,
            "gate_environment.preserve",
            &Error::validation_invalid_argument(
                "CARGO_HOME",
                "required environment capability is unavailable",
                None,
                None,
            )
            .with_retryable(true),
        )
        .unwrap();
        let (first, _) = service::recover_cook(cook, Default::default(), &NoProgress).unwrap();
        assert_eq!(
            first.step,
            service::CookRecoveryStep::Retry {
                replaces_checkpoint: false
            },
            "{first:#?}"
        );
        let blocked = service::plan_cook_recovery(cook).unwrap();
        assert!(matches!(
            blocked.step,
            service::CookRecoveryStep::Blocked { .. }
        ));
        for id in [cook, run] {
            let (diagnosis, _) = diagnose(DiagnoseArgs {
                run_id: id.into(),
                full: false,
            })
            .unwrap();
            assert_eq!(diagnosis["recovery_step"], json!(blocked.step));
            let commands = diagnosis["next_commands"].to_string();
            assert!(!commands.contains("agent-task recover"), "{diagnosis:#}");
            assert!(commands.contains("agent-task cancel"), "{diagnosis:#}");
            let actions = diagnosis["_homeboy_actionable"]["next_actions"].to_string();
            assert!(!actions.contains("agent-task recover"), "{diagnosis:#}");
            assert!(actions.contains("agent-task cancel"), "{diagnosis:#}");
            assert!(actions.contains("retry_not_scheduled"), "{diagnosis:#}");
        }
    });
}

#[test]
fn real_failed_gate_is_visible_in_diagnose_and_failure_only_evidence() {
    with_temp_home(|| {
        let run_id = "run-real-gate-output";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).unwrap();
        let verdict = r#"{"pass":false,"reason":"broken fixture"}"#;
        let output = std::process::Command::new("sh")
            .args([
                "-c",
                r#"printf 'FAIL broken fixture\n%s\n' "$1"; printf 'Error: ENOENT fixture\n' >&2; i=0; while [ "$i" -lt 25 ]; do echo cleanup; i=$((i+1)); done >&2; exit 7"#,
                "verify",
                verdict,
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(7));
        agent_task_lifecycle::record_promotion(run_id, json!({
            "schema": "homeboy/agent-task-promotion-report/v1",
            "status": "gate_failed",
            "deterministic_gates": [{
                "id": "fixture", "status": "failed", "exit_code": 7,
                "command": "sleep 60 # recorded gate must not be executed",
                "stdout": String::from_utf8_lossy(&output.stdout),
                "stderr": String::from_utf8_lossy(&output.stderr),
                "lab_receipt": {"artifact_ref": "homeboy://run/lab-gate-fixture/artifact/output"}
            }]
        })).unwrap();
        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.into(),
            full: false,
        })
        .unwrap();
        // A known remote job must not cause a reachability probe, and the
        // recorded command above must never be re-executed by diagnosis.
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_state_for_test(RunExecutionState::Failed);
            record.metadata["runner_id"] = json!("unreachable-runner");
            record.metadata["runner_job_id"] = json!("recorded-job");
        })
        .unwrap();
        let start = std::time::Instant::now();
        let (remote_diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.into(),
            full: false,
        })
        .unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(3));
        assert_eq!(
            remote_diagnosis["runner_diagnostic_probe"]["performed"],
            false
        );
        let (proof, _) = evidence(EvidenceArgs {
            run_id: run_id.into(),
            kind: None,
            task: None,
            failure_only: true,
            full: false,
        })
        .unwrap();
        for value in [diagnosis, remote_diagnosis] {
            let gate = &value["gates"][0];
            assert_eq!(
                gate["command"],
                "sleep 60 # recorded gate must not be executed"
            );
            let tail = gate["output_tail"].as_str().unwrap();
            assert!(tail.contains("FAIL broken fixture"), "{value}");
            assert!(tail.contains("Error: ENOENT fixture"));
            assert!(tail.lines().count() <= 20);
            let summary = value["summary"].as_str().unwrap();
            assert!(
                summary.lines().any(|line| line.trim() == verdict),
                "{summary}"
            );
            assert!(
                summary.contains(
                    "Full output: homeboy runs artifact show run-real-gate-output gate-log-"
                ),
                "{summary}"
            );
            assert_eq!(
                gate["artifact"],
                "homeboy://run/lab-gate-fixture/artifact/output"
            );
        }
        let outputs = proof["gate_failure_outputs"].to_string();
        assert!(outputs.contains("FAIL broken fixture"), "{proof}");
        assert!(outputs.contains("Error: ENOENT fixture"));
        assert!(outputs.contains("output tail:"));
        assert!(outputs.contains("homeboy://run/lab-gate-fixture/artifact/output"));
    });
}

#[test]
fn diagnose_shows_gate_output_and_keeps_its_full_command_only_in_json() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            with_temp_home(assert_one_line_gate_diagnosis);
        })
        .unwrap()
        .join()
        .unwrap();
}

fn assert_one_line_gate_diagnosis() {
    let cook_id = "cook-one-line-gate";
    let run_id = "cook-one-line-gate-attempt-1";
    persist_candidateless_cook(cook_id, run_id, None);
    let script = "set -eu\nchanged=$(git diff --name-only origin/trunk...HEAD)\necho \"$changed\" | xargs -r npm test --";
    let output = std::process::Command::new("sh")
        .args([
            "-c",
            "printf 'running checks\\n'; printf \"fatal: ambiguous argument 'origin/trunk...HEAD': unknown revision\\nUse '--' to separate paths from revisions\\n\" >&2; exit 128",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(128));
    test_lifecycle_store()
        .record_promotion(run_id, json!({
            "status": "gate_failed",
            "source": {"kind": "run", "task_id": "provider", "run_id": run_id},
            "to_worktree": "fixture@legacy-null-model",
            "target": {"worktree": "fixture@legacy-null-model"},
            "candidate": {"base_sha": "a".repeat(40), "candidate_sha": "b".repeat(40), "tree_sha": "c".repeat(40)},
            "deterministic_gates": [{
                "id": "gate-1", "label": format!("1-verify-{}.txt", "ab".repeat(32)),
                "status": "failed", "command": ["sh", "-c", script], "exit_code": 128,
                "stdout": String::from_utf8_lossy(&output.stdout),
                "stderr": String::from_utf8_lossy(&output.stderr),
                "failure_evidence": {"classification": "environment", "command": script, "exit_code": 128}
            }]
        }))
        .unwrap();
    let (diagnosis, _) = diagnose(DiagnoseArgs {
        run_id: run_id.into(),
        full: false,
    })
    .unwrap();
    let human = crate::commands::infra::output_runtime::CommandRun::from_stdout_result(
        Ok(diagnosis.clone()),
        0,
    )
    .stdout_envelope()
    .summary_text()
    .unwrap();
    assert!(
        human.contains("Use '--' to separate paths from revisions"),
        "{human}"
    );
    assert!(
        human.contains(
            "exit 128  fatal: ambiguous argument 'origin/trunk...HEAD': unknown revision"
        ),
        "{human}"
    );
    assert!(!human.contains("git diff --name-only"), "{human}");
    assert!(human.contains("Next: "), "{human}");
    let json = diagnosis.to_string();
    let command = serde_json::to_string(script).unwrap();
    let command = command.trim_matches('"');
    assert_eq!(json.matches(command).count(), 1, "{diagnosis:#}");
    assert_eq!(diagnosis["gates"][0]["command"], script, "{diagnosis:#}");
}

/// A run whose gate failed on the baseline and the candidate alike, recorded
/// with the real output of the failing command, and the Lab dependency install
/// its hydration stage receipt recorded (#19838).
fn record_inherited_gate_failure_and_hydration(run_id: &str, cache_hit: bool) {
    agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).unwrap();
    let output = std::process::Command::new("sh")
        .args([
            "-c",
            "printf 'Installing test suite\\n'; printf 'Could not find /tmp/wordpress-tests-lib/includes/functions.php\\n' >&2; exit 1",
        ])
        .output()
        .unwrap();
    agent_task_lifecycle::record_promotion(
        run_id,
        json!({
            "schema": "homeboy/agent-task-promotion-report/v1",
            "status": "gate_failed",
            "deterministic_gates": [{
                "id": "gate-1", "status": "accepted_inherited_failure",
                "exit_code": output.status.code(),
                "command": "composer test",
                "stdout": String::from_utf8_lossy(&output.stdout),
                "stderr": String::from_utf8_lossy(&output.stderr),
                "lab_receipt": {"artifact_ref": "homeboy://run/lab-gate/artifact/output"}
            }]
        }),
    )
    .unwrap();
    let mut applied = json!({
        "schema": "homeboy/lab-workspace-dependency-hydration/v1",
        "status": "hydrated", "workspace": "/runner/ws", "duration_ms": 9,
        "steps": [{
            "provider_id": "pnpm", "command": ["pnpm", "install", "--frozen-lockfile"],
            "package_root": "/runner/ws", "exit_code": 0,
            "stdout": "", "stderr": "", "event_count": 0
        }]
    });
    if cache_hit {
        applied["steps"][0]["cache"] = json!("hit");
    }
    agent_task_lifecycle::persist_private_run_attachment(
        run_id,
        "durable-lab-hydration-stage",
        &json!({
            "schema": "homeboy/durable-lab-hydration-stage/v1",
            "run_id": run_id, "runner_id": "homeboy-lab",
            "recipe_digest": "r", "plan_digest": "p",
            "workspace_id": "/runner/ws", "runtime_id": "rt", "hydration_id": "h",
            "plan": {}, "hydration_record": {"Applied": applied},
            "hydration_metadata": applied, "execution_ids": [], "dispatch_inputs": {}
        }),
    )
    .unwrap();
}

#[test]
fn diagnose_names_an_accepted_inherited_gate_failure_and_its_output() {
    with_temp_home(|| {
        let run_id = "run-inherited-gate-diagnose";
        record_inherited_gate_failure_and_hydration(run_id, false);
        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.into(),
            full: false,
        })
        .unwrap();
        assert_eq!(diagnosis["diagnosis_outcome"], "root_cause_identified");
        assert_eq!(
            diagnosis["root_cause"]["class"],
            "gate.accepted_inherited_failure"
        );
        let message = diagnosis["root_cause"]["message"].as_str().unwrap();
        assert!(message.contains("gate gate-1#1"), "{message}");
        assert!(message.contains("baseline failed the same way"));
        assert!(message.contains("Could not find /tmp/wordpress-tests-lib"));
        assert_eq!(diagnosis["gates"][0]["exit_code"], 1);
        assert_eq!(
            diagnosis["dependency_hydration_steps"][0]["provider"],
            "pnpm"
        );
    });
}

/// A Cook stopped by its gate dependency install (yarn `Failed with errors`
/// after 11 minutes) explains the failing package and the error Playwright
/// printed in a box, from the gate receipt its failure references, and names
/// the command that reads the full install log.
#[test]
fn dependency_hydration_failed_cook_explains_the_install_error_from_its_receipt() {
    with_temp_home(|| {
        let run_id = "run-yarn-gate-setup-hydration-failed";
        let plan = test_plan();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).unwrap();
        let pkg = "➤ YN0000: │ @playwright/browser-firefox@npm:1.66.0 STDERR";
        let stdout = format!(
            "➤ YN0000: · Yarn 4.18.1\n{progress}\
             {pkg}             throw new Error(\"\\n\" + wrapInASCIIBox([\n\
             {pkg} \n\
             {pkg} Error: \n\
             {pkg} ╔═════════════════════════════════╗\n\
             {pkg} ║ An active lockfile is found at:  ║\n\
             {pkg} ║                                  ║\n\
             {pkg} ║   /cache/playwright-browsers/__dirlock ║\n\
             {pkg} ╚═════════════════════════════════╝\n\
             {pkg}     at Registry.install (/workspace/node_modules/playwright-core/registry.js:1:1)\n\
             {pkg} Node.js v24.18.0\n\
             ➤ YN0009: │ @playwright/browser-firefox@npm:1.66.0 couldn't be built successfully (exit code 1, logs can be found here: /tmp/xfs/build.log)\n\
             ➤ YN0000: └ Completed in 11m 40s\n\
             ➤ YN0000: · Failed with errors in 11m 46s\n",
            progress = "➤ YN0000: │ fetching packages\n".repeat(150),
        );
        let store = homeboy::core::observation::ObservationStore::open_initialized().unwrap();
        let lab = store
            .start_run(homeboy::core::observation::NewRunRecordBuilder::new("runner-exec").build())
            .unwrap();
        let receipt = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            receipt.path(),
            json!({"setup": [{
                "provider_id": "yarn", "command": ["sh", "-c", "yarn install --immutable"],
                "status": "failed", "exit_code": 1, "stdout": stdout
            }]})
            .to_string(),
        )
        .unwrap();
        let artifact = store
            .record_artifact(&lab.id, "admitted-lab-gate-receipt", receipt.path())
            .unwrap();
        let reference = homeboy::core::artifact_ref::artifact_uri(&lab.id, &artifact.id);
        let mut error = homeboy::runner::hydration_failure_error(
            "/runner/_lab_workspaces/base",
            &homeboy::runner::LabWorkspaceHydrationStep {
                provider_id: "yarn".to_string(),
                command: vec!["sh".into(), "-c".into(), "yarn install --immutable".into()],
                package_root: Some(".".to_string()),
                cache: None,
                exit_code: 1,
                stdout: "➤ YN0000: · Failed with errors in 11m 46s\n".to_string(),
                stderr: String::new(),
                job_id: None,
                event_count: 0,
            },
        );
        error.details["artifact_ref"] = json!(reference);
        agent_task_lifecycle::record_pre_execution_failure(
            run_id,
            &plan,
            "dependency_hydration",
            &error,
        )
        .unwrap();

        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.into(),
            full: false,
        })
        .unwrap();
        let (value, _) = status(StatusArgs {
            run_id: run_id.into(),
            ..Default::default()
        })
        .unwrap();
        let cause = "Error: An active lockfile is found at: /cache/playwright-browsers/__dirlock";
        for output in [&diagnosis, &value] {
            let setup = &output["dependency_setup"];
            assert_eq!(
                setup["packages"],
                json!(["@playwright/browser-firefox"]),
                "{output:#}"
            );
            assert_eq!(setup["error_line"], cause, "{output:#}");
            assert_eq!(setup["artifact"], reference.as_str(), "{output:#}");
        }
        let summary = diagnosis["summary"].as_str().unwrap();
        assert!(summary.contains(cause), "{summary}");
        assert!(
            summary.contains("package @playwright/browser-firefox"),
            "{summary}"
        );
        assert!(
            summary.contains(&format!(
                "Full output: homeboy runs artifact get-handle {reference}"
            )),
            "{summary}"
        );
    });
}

#[test]
fn npm_dependency_setup_artifact_explains_diagnose_and_status() {
    let cause = "Playwright does not support firefox on ubuntu26.04-x64";
    assert_dependency_setup_artifact(
        json!({
            "provider_id": "npm", "command": ["npm", "ci"], "exit_code": 1,
            "stdout": "progress\n".repeat(9000),
            "stderr": format!("npm error code 1\nnpm error path /workspace/node_modules/playwright\nnpm error command failed\nnpm error {cause}\n{}final npm log hint\n", "stack frame\n".repeat(10))
        }),
        "npm ci",
        "playwright",
        &["playwright"],
        &format!("npm error {cause}"),
        "final npm log hint",
    );
}

#[test]
fn yarn_dependency_setup_artifact_explains_diagnose_and_status() {
    // Reconstructed from the BET-125 diagnostic excerpts for run lab-gate-4e45240e.
    assert_dependency_setup_artifact(
        json!({
            "provider_id": "yarn", "command": ["yarn", "install", "--frozen-lockfile"], "exit_code": 1,
            "stdout": include_str!("../fixtures/yarn-berry-build-failure.txt"),
            "stderr": "! Corepack is about to download https://repo.yarnpkg.com/4.18.1/packages/yarnpkg-cli/bin/yarn.js\n",
        }),
        "yarn install --frozen-lockfile",
        "@playwright/browser-chromium",
        &[
            "@playwright/browser-chromium",
            "@playwright/browser-firefox",
        ],
        "Error: ERROR: Playwright does not support chromium on ubuntu26.04-x64",
        "@playwright/browser-chromium@npm:1.57.0 couldn't be built successfully",
    );
}

fn assert_dependency_setup_artifact(
    outcome: Value,
    command: &str,
    package: &str,
    packages: &[&str],
    error_line: &str,
    tail_hint: &str,
) {
    with_temp_home(|| {
        let run_id = "run-playwright-setup-failure";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).unwrap();
        let store = homeboy::core::observation::ObservationStore::open_initialized().unwrap();
        let lab = store
            .start_run(homeboy::core::observation::NewRunRecordBuilder::new("runner-exec").build())
            .unwrap();
        let fixture = tempfile::NamedTempFile::new().unwrap();
        let diagnostic = json!({"code": "dependency_step_failed", "details": {
            "stage": "dependency_setup", "cause": {"outcome": outcome}
        }});
        std::fs::write(fixture.path(), diagnostic.to_string()).unwrap();
        let artifact = store
            .record_artifact(&lab.id, "lab-gate-diagnostic", fixture.path())
            .unwrap();
        let reference = homeboy::core::artifact_ref::artifact_uri(&lab.id, &artifact.id);
        agent_task_lifecycle::record_promotion(run_id, json!({
            "schema": "homeboy/agent-task-promotion-report/v1", "status": "gate_failed",
            "deterministic_gates": [{"id": "gate-1", "status": "unavailable",
                "lab_receipt": {"error_code": "dependency_step_failed", "stage": "dependency_setup", "artifact_ref": reference}}]
        })).unwrap();
        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.into(),
            full: false,
        })
        .unwrap();
        let (value, _) = status(StatusArgs {
            run_id: run_id.into(),
            ..Default::default()
        })
        .unwrap();
        for output in [&diagnosis, &value] {
            let setup = &output["failure"]["dependency_setup"];
            assert_eq!(setup["adapter"], outcome["provider_id"], "{output}");
            assert_eq!(setup["command"], command);
            assert_eq!(setup["exit_code"], 1);
            assert_eq!(setup["package"], package);
            assert_eq!(setup["packages"], json!(packages));
            assert_eq!(setup["error_line"], error_line);
            let tail = setup["stderr_tail"].as_str().unwrap();
            assert_eq!(tail.lines().count(), 5);
            assert!(tail.contains(tail_hint), "{tail}");
            assert!(!tail.contains("Corepack"), "{tail}");
            assert!(!tail.contains("browser-firefox"), "{tail}");
        }
        let human = crate::commands::agent_task_summary::render_agent_task_summary(
            crate::commands::agent_task_summary::AgentTaskSummaryKind::Status,
            &value,
        )
        .unwrap();
        for rendered in [diagnosis["summary"].as_str().unwrap(), &human] {
            assert!(rendered.contains(tail_hint), "{rendered}");
            assert!(rendered.contains(error_line), "{rendered}");
            assert!(rendered.contains(&packages.join(", ")), "{rendered}");
        }
    });
}

#[test]
fn status_human_shows_phpunit_failure_before_cleanup_noise() {
    let stdout = format!(
        "PHPUnit 11.0\nThere was 1 failure:\n\n1) ParserTest::testRejectsEmptyInput\nFailed asserting that true is false.\n\n/work/tests/ParserTest.php:42\n\nFAILURES!\nTests: 12, Assertions: 18, Failures: 1.\n{}",
        "cleaning up fixture\n".repeat(30)
    );
    let human = render_failed_gate_status(&stdout);
    for expected in [
        "ParserTest::testRejectsEmptyInput",
        "Failed asserting that true is false.",
        "Full output: homeboy runs artifact show run-failed-gate-status-human gate-log-",
    ] {
        assert!(human.contains(expected), "{human}");
    }
    assert!(!human.contains("PHPUnit 11.0"), "{human}");
}

#[test]
fn status_human_falls_back_to_the_last_non_empty_gate_output_lines() {
    let stdout = (1..=30)
        .map(|n| format!("step {n:02}\n\n"))
        .collect::<String>();
    let human = render_failed_gate_status(&stdout);
    assert!(
        human.contains("step 29") && human.contains("step 30"),
        "{human}"
    );
    assert!(!human.contains("step 10"), "{human}");
}

fn render_failed_gate_status(stdout: &str) -> String {
    let mut human = String::new();
    with_temp_home(|| {
        let run_id = "run-failed-gate-status-human";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).unwrap();
        agent_task_lifecycle::record_promotion(
            run_id,
            json!({
                "schema": "homeboy/agent-task-promotion-report/v1",
                "status": "gate_failed",
                "deterministic_gates": [{
                    "id": "verify", "status": "failed", "exit_code": 1,
                    "command": "verify", "stdout": stdout,
                    "lab_receipt": {"artifact_ref": "homeboy://run/gate-job/artifact/output"}
                }]
            }),
        )
        .unwrap();
        let (value, _) = status(StatusArgs {
            run_id: run_id.into(),
            ..Default::default()
        })
        .unwrap();
        human = crate::commands::agent_task_summary::render_agent_task_summary(
            crate::commands::agent_task_summary::AgentTaskSummaryKind::Status,
            &value,
        )
        .unwrap();
    });
    human
}

#[test]
fn status_full_projects_gate_failure_output_and_hydration_steps() {
    with_temp_home(|| {
        let run_id = "run-inherited-gate-status-full";
        record_inherited_gate_failure_and_hydration(run_id, true);
        let (value, _) = status(StatusArgs {
            run_id: run_id.into(),
            full: true,
            interval: "5s".into(),
            timeout: "30m".into(),
            ..Default::default()
        })
        .unwrap();
        for full in [false, true] {
            let (review, _) = review::review(super::super::ReviewArgs {
                run_id: run_id.into(),
                full,
                to_worktree: None,
                provider_argv: Vec::new(),
            })
            .unwrap();
            let fields = if full { &review["evidence"] } else { &review };
            assert_eq!(fields["gate_failures"], value["gate_failures"]);
            assert_eq!(
                fields["dependency_hydration_steps"],
                value["dependency_hydration_steps"]
            );
            if !full {
                use crate::commands::agent_task_summary::{
                    render_agent_task_summary, AgentTaskSummaryKind,
                };
                let summary =
                    render_agent_task_summary(AgentTaskSummaryKind::Review, &review).unwrap();
                assert!(
                    summary.contains("baseline failed the same way"),
                    "{summary}"
                );
                assert!(summary.contains("Dependency hydration: pnpm"), "{summary}");
            }
        }
        let gate = &value["gate_failures"][0];
        assert_eq!(gate["reason"], "accepted_inherited_failure");
        assert_eq!(gate["exit_code"], 1);
        assert_eq!(gate["artifact"], "homeboy://run/lab-gate/artifact/output");
        assert!(gate["output_tail"]
            .as_str()
            .unwrap()
            .contains("Could not find /tmp/wordpress-tests-lib"));
        assert_eq!(
            value["dependency_hydration_steps"],
            json!([{
                "provider": "pnpm", "command": "pnpm install --frozen-lockfile",
                "package_root": "/runner/ws", "exit_code": 0, "cache": "hit"
            }])
        );
        let human = crate::commands::agent_task_summary::render_agent_task_summary(
            crate::commands::agent_task_summary::AgentTaskSummaryKind::Status,
            &value,
        )
        .unwrap();
        let expected = "Dependency hydration: pnpm `pnpm install --frozen-lockfile` in /runner/ws (exit 0, cache hit)";
        assert!(human.lines().any(|line| line.trim() == expected), "{human}");
    });
}

#[test]
fn status_human_renders_gate_failure_output_and_hydration_steps() {
    with_temp_home(|| {
        let run_id = "run-inherited-gate-status-human";
        record_inherited_gate_failure_and_hydration(run_id, false);
        let (value, _) = status(StatusArgs {
            run_id: run_id.into(),
            interval: "5s".into(),
            timeout: "30m".into(),
            ..Default::default()
        })
        .unwrap();
        let human = crate::commands::agent_task_summary::render_agent_task_summary(
            crate::commands::agent_task_summary::AgentTaskSummaryKind::Status,
            &value,
        )
        .unwrap();
        for line in [
            "Gate gate-1#1: accepted_inherited_failure (exit 1): the baseline failed the same way",
            "  Could not find /tmp/wordpress-tests-lib/includes/functions.php",
            "  Full output: homeboy runs artifact show run-inherited-gate-status-human gate-log-",
        ] {
            assert!(human.contains(line), "{human}");
        }
        let expected =
            "Dependency hydration: pnpm `pnpm install --frozen-lockfile` in /runner/ws (exit 0)";
        assert!(human.lines().any(|line| line.trim() == expected), "{human}");
        assert!(value["dependency_hydration_steps"][0]
            .get("cache")
            .is_none());
    });
}

/// An execution step whose recovery regate exits 1 publishes the regate's
/// declared failure as its own cause, so the step log, the recovery
/// projection and `diagnose` name it instead of the generic "exited 1
/// without reporting a failure cause".
#[test]
fn failed_execution_step_publishes_its_recovery_report_failure() {
    let regate_report = serde_json::json!({
        "status": "failed",
        "failure": {
            "code": "agent_task.regate_gates_not_passing",
            "message": "regate ran fresh gates on the candidate and they did not pass (status: failed)",
        },
    });
    let result = super::super::execution_step_result("intent-1", &regate_report, 1);
    assert_eq!(
        result["failure"]["code"], "agent_task.regate_gates_not_passing",
        "{result:#}"
    );

    let response = crate::commands::utils::response::cli_response_for_json_result_for_identity(
        &Ok(result),
        1,
        &crate::commands::utils::response::CommandIdentity::with_operation(
            "agent-task",
            "execution-step",
        ),
        None,
    );
    let response = serde_json::to_value(response).expect("serialize response");
    let summary = response["summary"].as_str().expect("summary");
    assert!(summary.contains("did not pass"), "{summary}");
    assert!(
        !summary.contains("without reporting a failure cause"),
        "{summary}"
    );

    // A successful step, or one without a report, carries no failure.
    let ok = super::super::execution_step_result("intent-1", &regate_report, 0);
    assert!(ok.get("failure").is_none(), "{ok:#}");
    let bare = super::super::execution_step_result("intent-1", &Value::Null, 1);
    assert!(bare.get("failure").is_none(), "{bare:#}");
}

/// #19411: an admission replay that printed a structured `durable_failure`
/// Cook report publishes the report's cause, never the bare "exited 1
/// without reporting a failure cause".
#[test]
fn failed_admission_step_publishes_the_cook_reports_declared_cause() {
    let summary_of = |result: Value| {
        let response = crate::commands::utils::response::cli_response_for_json_result_for_identity(
            &Ok(result),
            1,
            &crate::commands::utils::response::CommandIdentity::with_operation(
                "agent-task",
                "execution-step",
            ),
            None,
        );
        serde_json::to_value(response).expect("serialize response")["summary"]
            .as_str()
            .expect("summary")
            .to_string()
    };
    let context = serde_json::json!({
        "lifecycle_state": "recipe_persisted_without_lifecycle_record",
        "reason_code": "recipe_persisted_without_lifecycle_record",
        "phase": "provider",
        "provider_executions_consumed": 0,
        "recovery_legal": true,
        "recovery_reason": "Continue the exact attempt to materialize it from the recipe",
    });

    // The materialization error is the Cook's primary failure.
    let with_primary = serde_json::json!({
        "cook_id": "agent-task-19411",
        "status": "durable_failure",
        "failure_context": context,
        "primary_failure": {
            "operation": "internal.io_error",
            "phase": "controller",
            "stderr_excerpt": "IO error: write lifecycle record: No space left on device",
            "diagnostic": {"message": "IO error: write lifecycle record: No space left on device"},
        },
    });
    let result = super::super::execution_step_result("intent-1", &with_primary, 1);
    assert_eq!(result["failure"]["code"], "internal.io_error", "{result:#}");
    let summary = summary_of(result);
    assert!(summary.contains("No space left on device"), "{summary}");
    assert!(
        !summary.contains("without reporting a failure cause"),
        "{summary}"
    );

    // Without a primary failure the reason code still names the cause.
    let reason_only = serde_json::json!({
        "cook_id": "agent-task-19411",
        "status": "durable_failure",
        "failure_context": context,
        "primary_failure": null,
    });
    let result = super::super::execution_step_result("intent-1", &reason_only, 1);
    assert_eq!(
        result["failure"]["code"], "agent_task.recipe_persisted_without_lifecycle_record",
        "{result:#}"
    );
    let summary = summary_of(result);
    assert!(
        summary.contains("recipe_persisted_without_lifecycle_record"),
        "{summary}"
    );
    assert!(
        !summary.contains("without reporting a failure cause"),
        "{summary}"
    );
}

#[test]
fn baseline_red_stop_is_visible_in_status_diagnose_and_workflow_item() {
    use crate::commands::agent_task_summary::{render_agent_task_summary, AgentTaskSummaryKind};
    use homeboy::core::cook_status::CookStatus;

    with_temp_home(|| {
        let instance = "wf-baseline-stop";
        let cook = "wf-baseline-stop-cook-i1-n0-a1";
        let run = "baseline-stop-attempt-1";
        let base = "2b6ec61e00000000000000000000000000000000";
        persist_recipe_only_cook(cook, run);
        let recipes =
            homeboy::agents::agent_task_service::CookRecipeStore::from_current_data_root().unwrap();
        let recipe = recipes.load_recipe(cook).unwrap();
        agent_task_lifecycle::submit_plan(&recipe.attempts[0].plan, Some(run)).unwrap();
        let store = test_lifecycle_store();
        agent_task_lifecycle::record_cook_attempt_in_store(&store, cook, 1, run).unwrap();
        agent_task_lifecycle::rewrite_record_for_test(run, |record| {
            record.metadata["cook_gate_baseline"] = json!([{
                "gate": "gate-2", "base_sha": base, "status": "baseline_red",
                "facts": { "output_tail": "older output\nlast base error\n" },
                "log_artifact_ref": homeboy::core::artifact_ref::artifact_uri(run, "base-log"),
            }]);
        })
        .unwrap();
        // Settle the status without a stop reason to cover existing attempts
        // whose baseline evidence predates durable report reasons.
        agent_task_lifecycle::record_cook_terminal_result_in_store(
            &store,
            run,
            CookStatus::BaselineRed,
            1,
        )
        .unwrap();

        let (status_value, _) = status(StatusArgs {
            run_id: run.into(),
            exact: true,
            ..Default::default()
        })
        .unwrap();
        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run.into(),
            full: false,
        })
        .unwrap();
        let workflow = crate::commands::workflow::status::status_view(&json!({
            "instance": instance, "status": "failed",
            "steps": { "cook": { "items": [{"run_id": cook, "status": "failed"}] } },
        }));
        assert_eq!(status_value["cook_summary"]["status"], "baseline_red");
        assert_eq!(diagnosis["next_commands"], json!([]));
        let status_human =
            render_agent_task_summary(AgentTaskSummaryKind::Status, &status_value).unwrap();
        let diagnose_human =
            render_agent_task_summary(AgentTaskSummaryKind::Diagnose, &diagnosis).unwrap();
        let item = workflow["cooks"][0].as_object().unwrap();
        for rendered in [
            status_human,
            diagnose_human,
            format!(
                "{}\nNext: {}",
                item["reason"].as_str().unwrap(),
                item["next_action"].as_str().unwrap()
            ),
        ] {
            for expected in [
                "stopped before dispatch",
                "baseline_red",
                "gate-2",
                base,
                "last base error",
                "Full output: homeboy runs artifact show baseline-stop-attempt-1 base-log",
                "--repro",
            ] {
                assert!(
                    rendered.contains(expected),
                    "missing {expected}: {rendered}"
                );
            }
            for unwanted in [
                "no failure diagnostic was recorded",
                "older output",
                "agent-task retry",
                "agent-task recover",
            ] {
                assert!(
                    !rendered.contains(unwanted),
                    "unexpected {unwanted}: {rendered}"
                );
            }
        }
    });
}

/// #20062: a Cook that declared a gate and requested publication, whose
/// attempt settled `succeeded` with no gate result and no pull request, is
/// neither succeeded nor "candidate verified"; status and diagnose name the
/// missing gate evidence.
#[test]
fn succeeded_attempt_without_declared_gate_evidence_names_it_in_status_and_diagnose() {
    with_temp_home(|| {
        let cook = "gate-evidence-cook";
        let run = "gate-evidence-attempt-1";
        persist_recipe_only_cook(cook, run);
        let recipes =
            homeboy::agents::agent_task_service::CookRecipeStore::from_current_data_root().unwrap();
        let mut recipe = recipes.load_recipe(cook).unwrap();
        recipe.gate_policy["verify"] = json!(["cargo test"]);
        recipe.finalization["no_finalize"] = json!(false);
        recipes.persist_recipe(&recipe).unwrap();
        agent_task_lifecycle::submit_plan(&recipe.attempts[0].plan, Some(run)).unwrap();
        agent_task_lifecycle::record_cook_attempt_in_store(&test_lifecycle_store(), cook, 1, run)
            .unwrap();
        agent_task_lifecycle::rewrite_record_for_test(run, |record| {
            record.set_state_for_test(RunExecutionState::Succeeded);
            record.candidate = Some(homeboy::agents::agent_task::AgentTaskCandidate {
                base_sha: "c".repeat(40),
                candidate_sha: "a".repeat(40),
                tree_sha: "d".repeat(40),
            });
        })
        .unwrap();

        let (status_value, _) = status(StatusArgs {
            run_id: run.into(),
            exact: true,
            interval: "5s".into(),
            timeout: "30m".into(),
            ..Default::default()
        })
        .expect("status");
        assert_eq!(status_value["state"], "candidate_recoverable");
        assert_eq!(
            status_value["cook_summary"]["status"],
            "candidate_recoverable"
        );
        let why = status_value["cook_summary"]["why_no_pr"]
            .as_str()
            .expect("why_no_pr");
        assert!(why.contains("missing gate evidence"), "{why}");
        assert!(!why.contains("candidate verified"), "{why}");

        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run.into(),
            full: false,
        })
        .expect("diagnose");
        assert_eq!(diagnosis["diagnosis_outcome"], "root_cause_identified");
        assert_eq!(
            diagnosis["root_cause"]["class"],
            "agent_task.gate_evidence_missing"
        );
        assert!(diagnosis["summary"]
            .as_str()
            .unwrap()
            .contains("missing gate evidence"));
    });
}

/// A relaunched attempt whose owner died before its recipe recorded it is a
/// Cook attempt, not a plain run: `recover <attempt-id>` performs its
/// mission's next step instead of re-running the attempt's plan (#20081).
#[test]
#[cfg(unix)]
fn recover_stale_undeclared_attempt_performs_its_missions_next_step() {
    use homeboy::agents::agent_task_service as service;
    with_temp_home(|| {
        let cook_id = "cook-stale-relaunch";
        let declared = "cook-stale-relaunch-attempt-1-0c0ffee3";
        let stale = "cook-stale-relaunch-attempt-2-abcd1234";
        persist_recipe_only_cook(cook_id, declared);
        agent_task_lifecycle::submit_plan(&test_plan(), Some(stale)).expect("relaunched attempt");
        agent_task_lifecycle::mark_running(stale).expect("running");
        let mut owner = Command::new("true").spawn().expect("owner process");
        let dead_pid = owner.id();
        owner.wait().expect("reap owner");
        agent_task_lifecycle::rewrite_record_for_test(stale, |record| {
            record.metadata["cook_id"] = json!(cook_id);
            record.set_runner_pid_for_test(dead_pid);
        })
        .expect("stale attempt fixture");

        let submitted = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&submitted);
        let (report, exit_code) = service::with_scheduling_daemon_start(
            || Ok(()),
            || {
                service::with_recovery_step_submit_for_test(
                    move |intent| {
                        captured.lock().unwrap().push(intent.run_id.clone());
                        Ok("recovery-step-job".to_string())
                    },
                    || {
                        super::super::recover::recover(RecoverArgs {
                            id: stale.to_string(),
                            idempotency_key: Some("recover-stale-attempt".to_string()),
                            ..Default::default()
                        })
                    },
                )
            },
        )
        .expect("recover answers");

        assert_eq!(exit_code, 0, "{report:#}");
        assert_eq!(report["cook_id"], cook_id, "{report:#}");
        assert_eq!(report["run_id"], declared, "{report:#}");
        assert_eq!(report["step"]["kind"], "continue", "{report:#}");
        assert!(report["admission"].is_object(), "{report:#}");
        assert_eq!(*submitted.lock().unwrap(), vec![declared.to_string()]);
        assert_eq!(
            agent_task_lifecycle::exact_record(stale)
                .expect("stale attempt record")
                .provider_executions_consumed(),
            0,
            "the attempt's plan must not run as a plain durable run"
        );
    });
}

/// #20771: a runner job that succeeded without a projectable aggregate is
/// diagnosed as `runner_result_not_projected`, naming the recorded projection
/// failure and leading with the retained runner job log.
#[test]
fn diagnose_names_an_unprojected_runner_result_and_its_job_log() {
    with_temp_home(|| {
        let run_id = "run-cli-diagnose-unprojected-runner-result";
        let job_id = "00000000-0000-0000-0000-000000020771";
        agent_task_lifecycle::record_detached_lab_run(agent_task_lifecycle::DetachedLabRunRecord {
            run_id,
            runner_id: "homeboy-lab",
            runner_job_id: job_id,
            remote_workspace: "/runner/workspace",
            remote_command: &["homeboy".to_string(), "agent-task".to_string()],
        })
        .expect("accepted Lab handoff");
        let snapshot = homeboy::core::api_jobs::RunnerJobLogSnapshot {
            job: serde_json::from_value(json!({
                "id": job_id,
                "operation": "agent-task",
                "status": "succeeded",
                "created_at_ms": 1,
                "updated_at_ms": 2,
                "event_count": 1,
            }))
            .expect("runner job"),
            events: vec![serde_json::from_value(json!({
                "sequence": 1,
                "job_id": job_id,
                "kind": "result",
                "timestamp_ms": 2,
                "data": {
                    "exit_code": 0,
                    "stdout": "{\"success\":true,\"data\":{\"transcript\":\"cut=[REDACTED]",
                    "stderr": "",
                },
            }))
            .expect("result event")],
        };
        assert!(
            agent_task_lifecycle::project_terminal_runner_result(run_id, &snapshot)
                .expect("foreground projection")
        );

        let (diagnosis, _) = diagnose(DiagnoseArgs {
            run_id: run_id.to_string(),
            full: true,
        })
        .expect("diagnose");

        let logs = format!("homeboy runner job logs homeboy-lab {job_id}");
        assert_eq!(
            diagnosis["root_cause"]["class"],
            "agent_task.runner_result_not_projected"
        );
        let message = diagnosis["root_cause"]["message"].as_str().unwrap();
        assert!(message.contains("stdout_not_json"), "{message}");
        assert!(message.contains("retained"), "{message}");
        assert_eq!(
            diagnosis["causal_chain"][0]["failure_classification"],
            "runner_result_not_projected"
        );
        assert_eq!(diagnosis["next_commands"][0], logs);
        assert_eq!(
            diagnosis["_homeboy_actionable"]["next_actions"][0]["command"],
            logs
        );
        assert!(!diagnosis["next_commands"]
            .to_string()
            .contains("runner doctor"));
    });
}
