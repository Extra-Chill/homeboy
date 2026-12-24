//! Opt-in Cook self-review (#19588) through the public Cook lifecycle with a
//! fixture reviewer extension: block → follow-up attempt, pass → publish,
//! reviewer failure → publish with the failure recorded. The review runs as a
//! gate command at the Cook's gate placement (#19613); `homeboy` is a stand-in
//! for the CLI that resolves the reviewer in the gate's HOME and hands off its
//! outcome the way `review ai` does.
use super::*;
use crate::agent_task_self_review::AgentTaskSelfReviewPolicy;
use homeboy_core::test_support::EnvVarGuard;
use homeboy_review::review::ai::{AiReviewExecution, AiReviewVerdict};

const FINDING: &str = "Validate the caller before trusting the payload";
const RUNNER: &str = "self-review-runner";

fn install_reviewer(home: &std::path::Path, mode: &str) {
    let extension = home.join(".config/homeboy/extensions/fixture-reviewer");
    std::fs::create_dir_all(&extension).unwrap();
    std::fs::write(
        extension.join("fixture-reviewer.json"),
        serde_json::to_vec(&serde_json::json!({
            "name": "Fixture reviewer", "version": "1.0.0",
            "settings": [{"id": "mode", "type": "string", "label": "Mode", "default": mode}],
        }))
        .unwrap(),
    )
    .unwrap();
}

/// A `homeboy` on PATH answering `review ai`: the reviewer resolves only when
/// its extension is in the gate's HOME, and a review prints the outcome
/// handoff for the checked-out candidate.
fn install_homeboy(home: &std::path::Path) -> EnvVarGuard {
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    homeboy_test_support::write_executable(
        bin.join("homeboy"),
        &format!(
            r#"#!/usr/bin/env python3
import json, os, subprocess, sys
args = sys.argv[1:]
assert args[:4] == ['--placement', 'local', 'review', 'ai'], args
option = lambda name: args[args.index(name) + 1] if name in args else None
ext = option('--extension')
manifest = os.path.join(os.environ['HOME'], '.config/homeboy/extensions', ext, ext + '.json')
if not os.path.isfile(manifest):
    print(json.dumps({{'success': False, 'error': {{'code': 'validation.invalid_argument',
        'message': 'expected one linked AI review producer, found 0'}}}}))
    sys.exit(2)
if '--preflight-only' in args:
    sys.exit(0)
mode = json.load(open(manifest))['settings'][0]['default']
assert 'complete the task' in option('--task'), args
if mode == 'fail':
    print('provider crashed', file=sys.stderr)
    sys.exit(2)
head = subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip()
block = mode.startswith('block')
outcome = {{'provider': ext + '/review', 'base_sha': option('--changed-since'), 'head_sha': head,
    'execution': 'completed', 'verdict': 'block' if block else 'pass',
    'findings': [{{'tool': 'fixture', 'severity': 'error', 'message': '{FINDING}',
                   'location': {{'file': 'src/lib.rs', 'line': 1}}}}] if block else []}}
if os.environ.get('HOMEBOY_GATE_ARTIFACT_HANDOFF') == '1':
    print('homeboy-gate-test-artifact ' + json.dumps({{'reference': '{reference}',
        'contents': json.dumps(outcome)}}))
"#,
            reference = homeboy_review::review::ai::GATE_ARTIFACT_REFERENCE,
        ),
        0o755,
    )
    .unwrap();
    EnvVarGuard::set(
        "PATH",
        format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
    )
}

/// A Lab runner that runs readiness probes and gates on this host, as the
/// runner would on its own, recording each gate it executes.
struct ReviewerLabRunner {
    previous: Arc<dyn crate::agent_task_gate::placement::LabGateTransport>,
    executed: Mutex<Vec<String>>,
}

impl ReviewerLabRunner {
    fn register() -> (Arc<Self>, RestoreLabTransport) {
        use crate::agent_task_gate::placement;
        let restore = RestoreLabTransport(placement::active_transport());
        let transport = Arc::new(Self {
            previous: placement::active_transport(),
            executed: Mutex::new(Vec::new()),
        });
        placement::register_lab_gate_transport(transport.clone());
        (transport, restore)
    }
}

impl crate::agent_task_gate::placement::LabGateTransport for ReviewerLabRunner {
    fn declared_runner(&self, command: &str) -> Result<Option<String>> {
        self.previous.declared_runner(command)
    }
    fn execute(
        &self,
        cwd: &std::path::Path,
        request: &crate::agent_task_gate::placement::LabGateRequest,
        supervision: Option<&crate::agent_task_gate::GateSupervision>,
    ) -> Result<crate::agent_task_gate::placement::LabGateReceipt> {
        if request.runner_id != RUNNER {
            return self.previous.execute(cwd, request, supervision);
        }
        let mut environment = request.environment.clone();
        environment.lab_runner = None;
        let (report, readiness) = if request.preflight_only {
            let probed = crate::agent_task_gate::preflight_gate_toolchains(
                cwd,
                &environment,
                &request.toolchains,
                &[],
                None,
                std::time::Duration::from_secs(request.timeout_seconds),
            );
            let mut report = crate::agent_task_gate::AgentTaskGateReport::skipped(
                "gate-0",
                vec![],
                request.visibility,
                request.reveal_policy,
                "readiness-only",
            );
            let status = match probed {
                Ok(()) => "ready",
                Err(error) => {
                    report.lab_receipt = Some(serde_json::json!({"diagnostic": {
                        "code": error.code.as_str(), "message": error.message,
                    }}));
                    "unavailable"
                }
            };
            (report, Some(serde_json::json!({"status": status})))
        } else {
            self.executed.lock().unwrap().push(request.label.clone());
            let mut report = crate::agent_task_gate::run_gate_command_with_supervision(
                cwd,
                request.index,
                &request.label,
                request.visibility,
                request.reveal_policy,
                None,
                supervision,
                &environment,
                &[],
            )?;
            report.environment.lab_runner = Some(request.runner_id.clone());
            (report, None)
        };
        Ok(crate::agent_task_gate::placement::LabGateReceipt {
            schema: crate::agent_task_gate::placement::LAB_GATE_RECEIPT_SCHEMA.to_string(),
            request_sha256: request.identity()?,
            candidate: request.candidate.clone(),
            execution_context: homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(
                Some("controller-run"), &request.runner_id, "job", "homeboy", "reservation",
            )?.evidence_record()?,
            report, setup: vec![], readiness, materialization: None, artifact_ref: None,
        })
    }
}

/// A real repository with a committed candidate on top of a base commit.
fn candidate_repo(home: &std::path::Path) -> (std::path::PathBuf, String, String) {
    let repo = home.join("self-review-target");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.name", "Test"],
        vec!["config", "user.email", "test@example.test"],
    ] {
        homeboy_test_support::git::output(&repo, &args);
    }
    std::fs::write(repo.join("AGENTS.md"), "Validate inputs at boundaries.\n").unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn base() {}\n").unwrap();
    homeboy_test_support::git::output(&repo, &["add", "."]);
    homeboy_test_support::git::output(&repo, &["commit", "-qm", "base"]);
    let base = homeboy_test_support::git::output(&repo, &["rev-parse", "HEAD"]);
    std::fs::write(repo.join("src/lib.rs"), "pub fn candidate() {}\n").unwrap();
    homeboy_test_support::git::output(&repo, &["commit", "-qam", "candidate"]);
    let head = homeboy_test_support::git::output(&repo, &["rev-parse", "HEAD"]);
    (repo, base.trim().to_string(), head.trim().to_string())
}

struct Outcome {
    report: AgentTaskRunResult<AgentTaskCookReport>,
    finalizations: usize,
    dispatches: usize,
}

fn cook_with_reviewer(cook_id: &str, mode: &str, max_attempts: u32) -> Outcome {
    cook_with_reviewer_at(cook_id, mode, max_attempts, None)
}

fn cook_with_reviewer_at(
    cook_id: &str,
    mode: &str,
    max_attempts: u32,
    lab_runner: Option<&ReviewerLabRunner>,
) -> Outcome {
    let mut outcome = None;
    homeboy_core::test_support::with_isolated_home(|home| {
        install_reviewer(home.path(), mode);
        let _path = install_homeboy(home.path());
        let (repo, base, head) = candidate_repo(home.path());
        let candidate_sha = head.clone();
        let run_id = format!("{cook_id}-attempt-1");
        let dispatches = Arc::new(AtomicUsize::new(0));
        let dispatcher = Arc::new(RecordingDetachedAttemptDispatcher {
            dispatches: Arc::clone(&dispatches),
        });
        let (options, mut applied) = seed_moving_base_attempt_with(cook_id, &run_id, |options| {
            options.provider_transport.attempt_dispatcher = Some(dispatcher);
            options.retry_policy.max_attempts = max_attempts;
            options.gates.self_review = Some(AgentTaskSelfReviewPolicy {
                timeout_seconds: 1,
                ..AgentTaskSelfReviewPolicy::new("fixture-reviewer")
            });
            // Admission preflights the reviewer, and the gates' executables,
            // from the Cook's workspace.
            options.workspace.source_worktree_path = Some(repo.clone());
            options.gates.verify = vec!["true".to_string()];
            options.gates.private_verify.clear();
            if lab_runner.is_some() {
                options.gates.gate_environment.lab_runner = Some(RUNNER.to_string());
            }
        });
        let path = repo.display().to_string();
        applied.target.path = Some(path.clone());
        applied.provenance["worktree_path"] = serde_json::json!(path);
        let candidate = applied.candidate.as_mut().unwrap();
        candidate.base_sha = base.clone();
        candidate.candidate_sha = head;
        applied.verified_base.as_mut().unwrap().sha = base;
        agent_task_lifecycle::record_promotion(&run_id, serde_json::to_value(&applied).unwrap())
            .unwrap();

        let promoted = applied.clone();
        let finalizations = Arc::new(AtomicUsize::new(0));
        let finalize_count = Arc::clone(&finalizations);
        let report = run_cook(CookContext {
            side_effects: Some(CookSideEffects::for_test(
                move |_, _, _| Ok(applied.clone()),
                move |store, _, id, _| {
                    finalize_count.fetch_add(1, Ordering::SeqCst);
                    let receipt = serde_json::json!({"status": "review_ready", "run_id": id, "pr_url": "https://github.com/example/repo/pull/1"});
                    agent_task_lifecycle::record_cook_finalization_in_store(store, id, receipt.clone())?;
                    Ok(receipt)
                },
            )),
            ..CookContext::new(options, Arc::new(UnusedExecutor))
        })
        .expect("Cook with self-review");
        let record = test_lifecycle_store().read_record(&run_id).unwrap();
        let review = record
            .self_review()
            .unwrap_or_else(|| panic!("self-review evidence on the attempt: {:#?}", report.value));
        if mode != "fail" {
            assert_eq!(review.reviewer, "fixture-reviewer/review");
        }
        assert_eq!(review.candidate_sha, candidate_sha);
        if let Some(runner) = lab_runner {
            let executed = runner.executed.lock().unwrap();
            assert!(
                executed.iter().any(|label| label.contains("review ai")),
                "the review ran on the Lab runner: {executed:?}"
            );
        }
        let recipe = load_recipe(cook_id).unwrap();
        let draft = super::super::super::cook_promotion::draft_publication_gap(
            &test_lifecycle_store(),
            &run_id,
            &promoted,
            true,
            crate::agent_task_review_dossier::PrTitlePolicy::ConventionalCommit,
        )
        .unwrap();
        assert_eq!(
            draft.as_deref(),
            mode.starts_with("block").then_some(
                "Self-review by fixture-reviewer/review left 1 blocking finding(s) open after the attempt budget"
            ),
            "only an open blocking review drafts the publication"
        );
        match mode {
            "block" => {
                assert_eq!(review.execution, AiReviewExecution::Completed);
                assert_eq!(review.verdict, AiReviewVerdict::Block);
                assert_eq!(recipe.attempts.len(), 2, "{:?}", report.value.stop_reason);
                let follow_up = serde_json::to_string(&recipe.attempts[1].plan).unwrap();
                assert!(follow_up.contains(FINDING), "{follow_up}");
            }
            "block-final" => {
                assert_eq!(review.verdict, AiReviewVerdict::Block);
                assert_eq!(recipe.attempts.len(), 1, "no budget for a fix attempt");
            }
            "pass" => {
                assert_eq!(review.execution, AiReviewExecution::Completed);
                assert_eq!(review.verdict, AiReviewVerdict::Pass);
                assert_eq!(recipe.attempts.len(), 1);
            }
            _ => {
                assert_eq!(review.execution, AiReviewExecution::Failed);
                assert!(review.reason.is_some());
                assert_eq!(
                    recipe.attempts.len(),
                    1,
                    "reviewer failure consumes no attempt"
                );
            }
        }
        outcome = Some(Outcome {
            report,
            finalizations: finalizations.load(Ordering::SeqCst),
            dispatches: dispatches.load(Ordering::SeqCst),
        });
    });
    outcome.unwrap()
}

#[test]
fn blocking_self_review_requests_a_fix_attempt_instead_of_publishing() {
    let outcome = cook_with_reviewer("cook-self-review-block", "block", 2);
    assert_eq!(
        outcome.finalizations, 0,
        "a blocked candidate does not publish"
    );
    assert_eq!(outcome.dispatches, 1, "{:#?}", outcome.report.value);
}

#[test]
fn clean_self_review_publishes() {
    let outcome = cook_with_reviewer("cook-self-review-pass", "pass", 2);
    assert_eq!(outcome.finalizations, 1, "{:#?}", outcome.report.value);
    assert_eq!(outcome.dispatches, 0);
    assert_eq!(outcome.report.exit_code, 0);
}

#[test]
fn reviewer_failure_publishes_and_records_the_failure() {
    let outcome = cook_with_reviewer("cook-self-review-fail", "fail", 2);
    assert_eq!(outcome.finalizations, 1, "{:#?}", outcome.report.value);
    assert_eq!(outcome.dispatches, 0);
    assert_eq!(outcome.report.exit_code, 0);
}

#[test]
fn blocking_self_review_with_budget_spent_publishes_as_draft() {
    let outcome = cook_with_reviewer("cook-self-review-exhausted", "block-final", 1);
    assert_eq!(outcome.finalizations, 1, "{:#?}", outcome.report.value);
    assert_eq!(outcome.dispatches, 0);
}

/// #19613: a Lab-placed Cook's self-review runs on the runner through the
/// gate runner path and records a completed verdict for the candidate SHA.
#[test]
fn lab_placed_self_review_runs_on_the_runner_and_records_the_verdict() {
    let (runner, _restore) = ReviewerLabRunner::register();
    let outcome = cook_with_reviewer_at("cook-self-review-lab", "pass", 2, Some(&runner));
    assert_eq!(outcome.finalizations, 1, "{:#?}", outcome.report.value);
}

/// #19613: a reviewer that cannot run at the Cook's Lab placement is refused
/// at admission, before any provider starts, instead of recorded afterwards.
#[test]
fn self_review_unavailable_at_the_placement_is_refused_at_admission() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let _path = install_homeboy(home.path());
        let (runner, _restore) = ReviewerLabRunner::register();
        let (_remote, _source, root, destination) = behind_explicit_cwd_destination();
        let _capacity =
            homeboy_core::observation::disk_budget::test_seam::ample_disk_capacity_for_test(
                root.path(),
            );
        let mut options = batch_cook_options(
            "cook-self-review-refused",
            Arc::new(RecordingDetachedAttemptDispatcher {
                dispatches: Arc::new(AtomicUsize::new(0)),
            }),
        );
        options.workspace.to_worktree = destination.display().to_string();
        options.workspace.source_worktree_path = Some(destination.clone());
        options.identity.initial_plan.tasks[0].workspace.root =
            Some(destination.display().to_string());
        options.identity.initial_plan.tasks[0].metadata =
            serde_json::json!({ "worktree_provision": { "kind": "explicit_cwd" } });
        options.provider_transport.attempt_dispatcher = None;
        options.gates.gate_environment.lab_runner = Some(RUNNER.to_string());
        options.gates.self_review = Some(AgentTaskSelfReviewPolicy::new("fixture-reviewer"));
        let provider_starts = Arc::new(AtomicUsize::new(0));
        let report = run_cook(CookContext::new(
            options,
            Arc::new(RecordingImmediateSuccessExecutor {
                starts: Arc::clone(&provider_starts),
            }),
        ))
        .expect("Cook reports");
        assert_eq!(report.value.status.to_string(), "pre_execution_failure");
        assert_eq!(provider_starts.load(Ordering::SeqCst), 0);
        assert!(runner.executed.lock().unwrap().is_empty());
        let value = serde_json::to_string(&report.value).unwrap();
        assert!(
            value.contains("self-review extension `fixture-reviewer` cannot run"),
            "{value}"
        );
    });
}
