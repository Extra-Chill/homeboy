//! `agent-task history --task-url` reads attempt history from the durable run
//! store (#18451).

use super::support::*;
use crate::cli_surface::{Cli, Commands};
use clap::Parser;
use homeboy::agents::agent_task::AgentTaskCandidate;
use homeboy::agents::agent_task_service::COOK_DELIVERY_SCHEMA;

const ISSUE_URL: &str = "https://github.com/Extra-Chill/blocks-engine/issues/6000";
const PR_URL: &str = "https://github.com/Extra-Chill/blocks-engine/pull/6023";

fn persist_cook_run(
    run_id: &str,
    cook_id: &str,
    task_url: &str,
    admitted_at: &str,
    state: RunExecutionState,
    // Durable delivery/failure facts; the store derives the terminal outcome.
    facts: Value,
    candidate_sha: Option<&str>,
) {
    let mut plan = test_plan();
    plan.tasks[0].workspace.task_url = Some(task_url.to_string());
    agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("persist Cook run");
    agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
        record.submitted_at = admitted_at.to_string();
        record.updated_at = Some(admitted_at.to_string());
        record.set_state_for_test(state);
        record.lifecycle.execution.state = state.into();
        record.lifecycle.execution.finished_at = Some(admitted_at.replace("T00", "T01"));
        record.metadata["cook_id"] = json!(cook_id);
        for (key, value) in facts.as_object().into_iter().flatten() {
            if key == "pre_execution_failure" {
                record.runner_phase_for_test().pre_execution_failure = Some(value.clone());
            } else {
                record.metadata[key] = value.clone();
            }
        }
        record.candidate = candidate_sha.map(|sha| AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: "base".to_string(),
            candidate_sha: sha.to_string(),
            tree_sha: "tree".to_string(),
        });
    })
    .expect("settle Cook run");
}

fn history(args: &[&str]) -> Value {
    let cli = Cli::try_parse_from(
        ["homeboy", "agent-task", "history"]
            .into_iter()
            .chain(args.iter().copied()),
    )
    .expect("history parses");
    let Commands::AgentTask(args) = cli.command else {
        panic!("expected agent-task");
    };
    let (value, exit_code) = crate::commands::agent_task::run(args).expect("history succeeds");
    assert_eq!(exit_code, 0);
    value
}

#[test]
fn history_and_status_find_a_detached_publication_beyond_the_first_storage_page() {
    with_isolated_home(|_| {
        let cook = "cook-detached-a39a38c2-0c3e-4b70-8784-91f9d57894e2";
        let issue = "https://github.com/Extra-Chill/homeboy/issues/19203";
        let pr = "https://github.com/Extra-Chill/homeboy/pull/19247";
        let attempt = format!("{cook}-attempt-1");
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&store, cook).unwrap();
        agent_task_lifecycle::rewrite_record_for_test(cook, |record| {
            record.submitted_at = "2026-11-18T01:00:00Z".to_string();
        })
        .unwrap();
        persist_cook_run(
            &attempt,
            cook,
            issue,
            "2026-11-18T00:00:00Z",
            RunExecutionState::Succeeded,
            json!({}),
            Some("aaa111"),
        );
        store.record_cook_attempt(cook, 1, &attempt).unwrap();
        agent_task_lifecycle::record_cook_finalization_in_store(
            &store,
            &attempt,
            json!({"status": "review_ready", "pr_url": pr}),
        )
        .unwrap();
        // Put an entire page of unrelated runs ahead of the attempt. The root
        // has no task in its placeholder plan and must inherit the task URL.
        for index in 0..101 {
            persist_cook_run(
                &format!("unrelated-{index:03}"),
                &format!("unrelated-{index:03}"),
                "https://github.com/Extra-Chill/blocks-engine/issues/1",
                "2099-11-18T00:00:00Z",
                RunExecutionState::Succeeded,
                json!({}),
                None,
            );
        }
        let page = history(&["--task-url", issue]);
        assert_eq!(page["count"], 2, "{page}");
        assert_eq!(page["entries"][0]["run_id"], cook);
        assert_eq!(page["entries"][1]["run_id"], attempt);
        assert!(page.get("next_cursor").is_none());
        let first = history(&["--task-url", pr, "--limit", "1"]);
        assert_eq!(first["entries"][0]["run_id"], cook);
        let cursor = first["next_cursor"].as_str().unwrap();
        let second = history(&["--task-url", pr, "--limit", "1", "--cursor", cursor]);
        assert_eq!(second["entries"][0]["run_id"], attempt);
        assert!(second.get("next_cursor").is_none());
        let cli = Cli::try_parse_from(["homeboy", "agent-task", "status", pr]).unwrap();
        let Commands::AgentTask(args) = cli.command else {
            panic!("expected agent-task");
        };
        let (value, code) = crate::commands::agent_task::run(args).unwrap();
        assert_eq!(code, 0);
        assert_eq!(value["cook_id"], cook);
    });
}

/// `cook --task-url <owned PR>` gives one answer per owner state: a new Cook
/// once the owner can be succeeded, otherwise the one next step that works
/// (#19475).
#[test]
fn cook_on_an_owned_pr_admits_or_names_the_one_next_step() {
    // (owning Cook root state, review rework budget spent, expected refusal)
    let cases: [(Option<RunExecutionState>, bool, Option<&[&str]>); 5] = [
        (
            Some(RunExecutionState::Running),
            false,
            Some(&["homeboy agent-task cook-feedback owning-cook --file feedback.md"]),
        ),
        (
            None,
            false,
            Some(&["homeboy agent-task cook-feedback owning-cook --file feedback.md"]),
        ),
        (
            Some(RunExecutionState::Running),
            true,
            Some(&[
                "homeboy agent-task status owning-cook --watch",
                "homeboy agent-task cook --task-url https://github.com/Extra-Chill/blocks-engine/pull/6023",
            ]),
        ),
        (Some(RunExecutionState::Succeeded), false, None),
        (Some(RunExecutionState::Succeeded), true, None),
    ];
    for (root, spent, refusal) in cases {
        let case = format!("root={root:?} spent={spent}");
        with_isolated_home(|home| {
            let _gh = seed_owned_pr(home, root, spent);
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            let before = store.read_records().unwrap().len();
            let task = format!("{PR_URL}#discussion");
            for preview in [false, true] {
                let mut argv = vec![
                    "homeboy",
                    "agent-task",
                    "cook",
                    "--task-url",
                    &task,
                    "--prompt",
                    "Address the review",
                ];
                if preview {
                    argv.push("--preview");
                }
                let Commands::AgentTask(args) = Cli::try_parse_from(argv).unwrap().command else {
                    panic!("expected agent-task");
                };
                let result = crate::commands::agent_task::run(args);
                match refusal {
                    Some(expected) => {
                        let error = result.expect_err(&case);
                        for needle in expected {
                            assert!(error.message.contains(needle), "{case}: {error:?}");
                        }
                        assert_eq!(store.read_records().unwrap().len(), before, "{case}");
                    }
                    // Admitted: a preview may still stop later, but never on
                    // the PR's ownership.
                    None if preview => {
                        if let Err(error) = result {
                            assert!(
                                !error.message.contains("belongs to Cook"),
                                "{case}: {error:?}"
                            );
                            assert!(
                                !error.message.contains("attempt budget"),
                                "{case}: {error:?}"
                            );
                        }
                    }
                    None => {}
                }
                if refusal.is_none() {
                    break;
                }
            }
        });
    }
}

/// Seed Cook `owning-cook` (`--attempts 1`) whose attempt 1 published
/// `PR_URL` and whose PR is open. `spent` adds a failed review rework that
/// uses the post-publication budget; `root` is the Cook's own record state.
fn seed_owned_pr(
    home: &tempfile::TempDir,
    root: Option<RunExecutionState>,
    spent: bool,
) -> homeboy::core::test_support::EnvVarGuard {
    let bin = home.path().join("open-pr-gh-bin");
    std::fs::create_dir_all(&bin).unwrap();
    homeboy_test_support::write_executable(
        &bin.join("gh"),
        "#!/bin/sh\ncase \"$*\" in 'pr view '*' --json state') echo '{\"state\":\"OPEN\"}' ;; *) exit 1 ;; esac\n",
        0o755,
    )
    .unwrap();
    let gh = homeboy::core::test_support::EnvVarGuard::set(
        "PATH",
        format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
    );
    let mut attempts = vec![("owning-attempt", 1)];
    if spent {
        attempts.push(("owning-rework", 2));
    }
    homeboy::agents::agent_task_service::CookRecipeStore::from_current_data_root()
        .unwrap()
        .persist_recipe(&homeboy::agents::agent_task_service::AgentTaskCookRecipe {
            schema: homeboy::agents::agent_task_service::COOK_RECIPE_SCHEMA.to_string(),
            cook_id: "owning-cook".to_string(),
            attempts: attempts
                .iter()
                .map(|(run_id, attempt)| {
                    homeboy::agents::agent_task_service::AgentTaskCookRecipeAttempt {
                        attempt: *attempt,
                        run_id: run_id.to_string(),
                        plan: test_plan(),
                        lineage: None,
                    }
                })
                .collect(),
            promotion_transport: json!({}),
            gate_policy: json!({}),
            retry_budget: json!({"max_attempts": 1}),
            finalization: json!({}),
            source_refs: Vec::new(),
            runtime_generation: "test".to_string(),
            sensitive_mappings: Vec::new(),
            harvest_context:
                homeboy::agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()
                    .unwrap(),
            defaulted_gate_runner: false,
            preacceptance_fallback: None,
        })
        .unwrap();
    persist_cook_run(
        "owning-attempt",
        "owning-cook",
        ISSUE_URL,
        "2026-11-18T00:00:00Z",
        RunExecutionState::Succeeded,
        json!({}),
        Some("aaa111"),
    );
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
    store
        .record_cook_attempt("owning-cook", 1, "owning-attempt")
        .unwrap();
    agent_task_lifecycle::record_cook_finalization_in_store(
        &store,
        "owning-attempt",
        json!({"status": "review_ready", "pr_url": PR_URL}),
    )
    .unwrap();
    if spent {
        persist_cook_run(
            "owning-rework",
            "owning-cook",
            PR_URL,
            "2026-11-18T02:00:00Z",
            RunExecutionState::Failed,
            json!({}),
            None,
        );
        store
            .record_cook_attempt("owning-cook", 2, "owning-rework")
            .unwrap();
    }
    if let Some(state) = root {
        persist_cook_run(
            "owning-cook",
            "owning-cook",
            ISSUE_URL,
            "2026-11-18T00:00:00Z",
            state,
            json!({}),
            None,
        );
    }
    gh
}

#[test]
fn history_returns_issue_cook_and_pr_task_rework_newest_first_with_outcomes() {
    with_isolated_home(|_| {
        // Cook 1 worked the issue and published the PR.
        persist_cook_run(
            "cook-issue",
            "cook-issue",
            ISSUE_URL,
            "2026-11-18T00:00:00Z",
            RunExecutionState::Succeeded,
            json!({"cook_delivery": {"schema": COOK_DELIVERY_SCHEMA, "delivery": {
                "state": "published",
                "publication": {"status": "review_ready", "published": true, "draft": false, "pr_url": PR_URL},
            }}}),
            Some("aaa111"),
        );
        // Cook 2 is a PR task: a rework of that PR whose gate refused.
        persist_cook_run(
            "cook-rework",
            "cook-rework",
            PR_URL,
            "2026-11-18T02:00:00Z",
            RunExecutionState::Failed,
            json!({"cook_delivery": {"schema": COOK_DELIVERY_SCHEMA, "delivery": {
                "state": "blocked",
                "gates": [{"id": "gate-1", "state": "failed"}],
                "blocker": {"code": "gate_failed", "message": "cargo test failed", "evidence": "/cook_delivery/blocker"},
            }}}),
            Some("bbb222"),
        );
        persist_cook_run(
            "cook-rework-attempt-1",
            "cook-rework",
            PR_URL,
            "2026-11-18T03:00:00Z",
            RunExecutionState::Failed,
            json!({"pre_execution_failure": {"error_code": "runner.lost", "message": "runner lost its workspace"}}),
            None,
        );
        persist_cook_run(
            "cook-unrelated",
            "cook-unrelated",
            "https://github.com/Extra-Chill/blocks-engine/issues/1",
            "2026-11-18T04:00:00Z",
            RunExecutionState::Succeeded,
            json!({}),
            None,
        );

        let page = history(&["--task-url", PR_URL]);
        assert_eq!(page["schema"], "homeboy/agent-task-history/v1");
        assert_eq!(page["search_status"], "complete");
        let entries = page["entries"].as_array().expect("entries");
        let row = |field: &str| {
            entries
                .iter()
                .map(|entry| entry[field].as_str().unwrap_or_default().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            row("run_id"),
            ["cook-rework-attempt-1", "cook-rework", "cook-issue"]
        );
        assert_eq!(row("cook_id"), ["cook-rework", "cook-rework", "cook-issue"]);
        assert_eq!(row("kind"), ["attempt", "cook", "cook"]);
        assert_eq!(
            row("outcome"),
            ["infrastructure", "gate_refused", "published"]
        );
        assert_eq!(row("failure_class"), ["runner.lost", "gate_refused", ""]);
        assert_eq!(
            row("summary"),
            [
                "runner lost its workspace",
                "gate-1 refused: cargo test failed",
                &format!("published: {PR_URL}"),
            ]
        );
        assert_eq!(row("candidate_head_sha"), ["", "bbb222", "aaa111"]);
        assert_eq!(row("task_url"), [PR_URL, PR_URL, ISSUE_URL]);
        assert_eq!(entries[2]["pr_url"], PR_URL);
        assert_eq!(entries[2]["admitted_at"], "2026-11-18T00:00:00Z");
        assert_eq!(entries[2]["finished_at"], "2026-11-18T01:00:00Z");
        assert_eq!(
            homeboy::agents::agent_task_service::resolve_published_cook_id(PR_URL)
                .unwrap()
                .as_deref(),
            Some("cook-issue"),
            "unpublished PR reworks must not shadow the publisher"
        );

        // Bounded with a cursor: one entry per page walks the same order.
        let first = history(&["--task-url", PR_URL, "--limit", "1"]);
        assert_eq!(first["entries"][0]["run_id"], "cook-rework-attempt-1");
        let cursor = first["next_cursor"].as_str().expect("continuation");
        let second = history(&["--task-url", PR_URL, "--limit", "1", "--cursor", cursor]);
        assert_eq!(second["entries"][0]["run_id"], "cook-rework");

        // The same page is served over REST.
        crate::commands::agent_task::history::register_task_history_resource();
        let response = homeboy::core::http_api::handle(homeboy::core::http_api::HttpApiRequest {
            method: homeboy::core::http_api::HttpMethod::Get,
            path: format!("/v1/control-plane/task-history?task_url={PR_URL}"),
            body: None,
        })
        .expect("task-history HTTP route");
        assert_eq!(response.status, 200);
        assert_eq!(response.endpoint, "control_plane.task_history");
        let body = serde_json::to_value(&response.body).unwrap();
        assert_eq!(body["resource"]["entries"], page["entries"]);
    });
}

fn cook_args(extra: &[&str]) -> crate::commands::agent_task::AgentTaskCookArgs {
    let argv = ["homeboy", "agent-task", "cook", "--task-url", ISSUE_URL]
        .into_iter()
        .chain(extra.iter().copied());
    let Commands::AgentTask(args) = Cli::try_parse_from(argv).unwrap().command else {
        panic!("expected agent-task");
    };
    match args.command {
        crate::commands::agent_task::AgentTaskCommand::Cook(cook) => *cook,
        _ => panic!("expected cook"),
    }
}

/// A second Cook for a task URL with a Cook in flight is refused and names
/// that Cook; the override flag, a workflow step and the Cook itself pass
/// (#19372).
#[test]
fn cook_refuses_a_second_cook_while_one_is_in_flight_for_the_task_url() {
    with_isolated_home(|_| {
        persist_cook_run(
            "inflight-cook",
            "inflight-cook",
            ISSUE_URL,
            "2026-11-18T00:00:00Z",
            RunExecutionState::Queued,
            json!({}),
            None,
        );
        let refuse = |extra: &[&str]| {
            crate::commands::agent_task::run_execution::admit_task_cook_slice(&mut cook_args(extra))
        };
        let error = refuse(&[]).unwrap_err();
        let detail = &error.details["concurrent_task_cook"];
        assert_eq!(detail["cook_id"], "inflight-cook", "{error:?}");
        assert_eq!(detail["phase"], "queued", "{error:?}");
        assert_eq!(
            detail["status_command"],
            "homeboy agent-task status inflight-cook"
        );
        assert_eq!(
            detail["cancel_command"],
            "homeboy agent-task cancel inflight-cook"
        );
        assert!(error.message.contains("--allow-concurrent-task"));
        // A trailing slash or fragment names the same task.
        let alias = format!("{ISSUE_URL}/#top");
        let admit = |task_url: &str| {
            homeboy::agents::agent_task_service::admit_task_cook(
                homeboy::agents::agent_task_service::TaskCookAdmission {
                    task_url,
                    ..Default::default()
                },
            )
        };
        assert!(admit(&alias).is_err());

        refuse(&["--allow-concurrent-task"]).expect("override admits");
        refuse(&["--workflow-instance", "workflow-1"]).expect("workflow step admits");
        refuse(&["--run-id", "inflight-cook"]).expect("own Cook re-enters");
        admit("https://github.com/Extra-Chill/blocks-engine/issues/6001")
            .expect("another task admits");
    });
}

/// Submits on one task URL while the first is still pending resource
/// admission: a different prompt is admitted on its own derived head, the
/// identical launch follows the pending Cook without failing, and a launch
/// that differs from it in a material input is refused naming that input
/// (#19799, #20476).
#[test]
fn second_submit_beside_a_pending_admission_follows_or_slices_or_is_refused() {
    with_isolated_home(|_| {
        let submit = |extra: &[&str]| {
            let mut args = cook_args(extra);
            let mut argv = Vec::new();
            crate::commands::agent_task::run_execution::precheck_cook_submission(
                &mut args, &mut argv,
            )
            .map(|existing| (existing, args.head))
        };
        let lint = ["--prompt", "slice the lint gate"];
        let (first, _) = submit(&lint).expect("first Cook admits");
        assert_eq!(first, None, "an uncontested Cook is admitted");
        agent_task_lifecycle::prepare_unmaterialized_cook_admission(
            "pending-cook",
            json!({
                "source": { "task_refs": [ISSUE_URL] },
                "base": "main",
                "head": "fix/issue-6000-blocks-engine",
                "task": {
                    "prompt_ref": crate::commands::agent_task::run_execution::cook_prompt_ref(
                        &cook_args(&lint),
                    ),
                },
            }),
            "queued",
            "waiting for runner",
        )
        .expect("first Cook pending admission");

        let (existing, _) = submit(&lint).expect("the identical launch is not a failure");
        let existing = existing.expect("follows the pending Cook");
        assert_eq!(existing["cook_id"], "pending-cook");
        assert_eq!(existing["deduplicated"], true);
        assert_eq!(
            existing["status_command"],
            "homeboy agent-task status pending-cook"
        );
        assert_eq!(
            existing["watch_command"],
            "homeboy agent-task status pending-cook --watch"
        );
        assert_eq!(
            existing["summary"],
            "Cook pending-cook is already running for this task; following it: homeboy agent-task status pending-cook"
        );

        let (followed, head) =
            submit(&["--prompt", "slice the test gate"]).expect("a different prompt admits");
        assert_eq!(followed, None);
        let head = head.expect("derived slice head");
        assert!(head.starts_with("fix/issue-6000-blocks-engine-"), "{head}");

        for (extra, input) in [
            (
                &[
                    "--prompt",
                    "slice the test gate",
                    "--head",
                    "fix/issue-6000-blocks-engine",
                ][..],
                "prompt",
            ),
            (
                &["--prompt", "slice the lint gate", "--base", "trunk"][..],
                "base",
            ),
        ] {
            let error = submit(extra).expect_err("a differing launch is refused");
            let detail = &error.details["concurrent_task_cook"];
            assert_eq!(detail["cook_id"], "pending-cook", "{error:?}");
            assert_eq!(detail["differing_input"], input, "{error:?}");
            assert!(
                error.message.contains(&format!("with a different {input}")),
                "{}",
                error.message
            );
        }
    });
}

#[test]
fn admit_task_cook_with_concurrent_flag_slices_identical_prompts() {
    with_isolated_home(|_| {
        use crate::commands::agent_task::run_execution::{
            cook_prompt_ref, precheck_cook_submission,
        };

        let launch = [
            "--allow-concurrent-task",
            "--prompt",
            "slice the lint gate",
            "--repo",
            "blocks-engine",
            "--base",
            "main",
        ];
        let resolve = |args| {
            crate::commands::agent_task::run_destination::resolve_cook_destination(args, None)
                .expect("resolve Cook destination")
        };
        let mut first = cook_args(&launch);
        assert!(precheck_cook_submission(&mut first, &mut Vec::new())
            .expect("first Cook admits")
            .is_none());
        let prompt_ref = cook_prompt_ref(&first);
        let first = resolve(first);
        agent_task_lifecycle::prepare_unmaterialized_cook_admission(
            "pending-cook",
            json!({
                "source": { "task_refs": [ISSUE_URL] },
                "head": first.head,
                "task": { "prompt_ref": prompt_ref },
            }),
            "queued",
            "waiting for runner",
        )
        .expect("first Cook pending admission");

        let mut second = cook_args(&launch);
        let mut replay = Vec::new();
        assert!(
            precheck_cook_submission(&mut second, &mut replay)
                .expect("second Cook admits")
                .is_none(),
            "the override admits rather than follows"
        );
        let second = resolve(second);
        assert_ne!(
            first.head, second.head,
            "concurrent Cooks need distinct heads"
        );
        assert_ne!(first.to_worktree, second.to_worktree);
        assert_eq!(
            replay,
            ["--head", second.head.as_deref().expect("resolved head")]
        );
    });
}

#[test]
fn cook_admits_a_fresh_cook_when_the_prior_task_cook_is_terminal() {
    with_isolated_home(|_| {
        for (run, state) in [
            ("succeeded-cook", RunExecutionState::Succeeded),
            ("failed-cook", RunExecutionState::Failed),
            ("cancelled-cook", RunExecutionState::Cancelled),
            ("recoverable-cook", RunExecutionState::CandidateRecoverable),
        ] {
            persist_cook_run(
                run,
                run,
                ISSUE_URL,
                "2026-11-18T00:00:00Z",
                state,
                json!({}),
                None,
            );
        }
        crate::commands::agent_task::run_execution::admit_task_cook_slice(&mut cook_args(&[]))
            .expect("terminal Cooks do not block");
    });
}
