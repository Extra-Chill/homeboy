//! Opt-in Cook self-review (#19588) through the public Cook lifecycle with a
//! fixture reviewer extension: block → follow-up attempt, pass → publish,
//! reviewer timeout → publish with the failure recorded.
use super::*;
use crate::agent_task_self_review::AgentTaskSelfReviewPolicy;
use homeboy_review::review::ai::{AiReviewExecution, AiReviewVerdict};

const FINDING: &str = "Validate the caller before trusting the payload";

fn install_reviewer(home: &std::path::Path, mode: &str) {
    let extension = home.join(".config/homeboy/extensions/fixture-reviewer");
    std::fs::create_dir_all(&extension).unwrap();
    std::fs::write(
        extension.join("fixture-reviewer.json"),
        serde_json::to_vec(&serde_json::json!({
            "name": "Fixture reviewer", "version": "1.0.0",
            "settings": [{"id": "mode", "type": "string", "label": "Mode", "default": mode}],
            "contract_producers": [{"id": "review", "phase": "result", "invocation": {
                "script": "review.py", "env": ["PATH"],
                "input_schema": homeboy_review::review::ai::REQUEST_SCHEMA,
                "output_schema": homeboy_review::review::ai::RESPONSE_SCHEMA
            }, "produces": [{"kind": "evidence", "schema": homeboy_review::review::ai::RESPONSE_SCHEMA}]}]
        }))
        .unwrap(),
    )
    .unwrap();
    homeboy_test_support::write_executable(
        extension.join("review.py"),
        &format!(
            r#"#!/usr/bin/env python3
import json, sys, time
r = json.load(sys.stdin)
mode = r['settings']['mode']
if mode == 'timeout': time.sleep(5)
# The rubric is the repository's AGENTS.md and the task text.
assert 'Validate inputs' in r['rubric']['repository_rules'], r
assert 'complete the task' in r['rubric']['task'], r
block = mode.startswith('block')
print(json.dumps({{'schema': 'homeboy/ai-review-response/v1', 'execution': 'completed',
    'verdict': 'block' if block else 'pass', 'base_sha': r['base_sha'], 'head_sha': r['head_sha'],
    'findings': [{{'tool': 'fixture', 'severity': 'error', 'message': '{FINDING}',
                   'location': {{'file': 'src/lib.rs', 'line': 1}}}}] if block else [],
    'provenance': {{'model': 'fixture'}}}}))
"#
        ),
        0o755,
    )
    .unwrap();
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
        git_output(&repo, &args).unwrap();
    }
    std::fs::write(repo.join("AGENTS.md"), "Validate inputs at boundaries.\n").unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn base() {}\n").unwrap();
    git_output(&repo, &["add", "."]).unwrap();
    git_output(&repo, &["commit", "-qm", "base"]).unwrap();
    let base = git_output(&repo, &["rev-parse", "HEAD"]).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn candidate() {}\n").unwrap();
    git_output(&repo, &["commit", "-qam", "candidate"]).unwrap();
    let head = git_output(&repo, &["rev-parse", "HEAD"]).unwrap();
    (repo, base.trim().to_string(), head.trim().to_string())
}

struct Outcome {
    report: AgentTaskRunResult<AgentTaskCookReport>,
    finalizations: usize,
    dispatches: usize,
}

fn cook_with_reviewer(cook_id: &str, mode: &str, max_attempts: u32) -> Outcome {
    let mut outcome = None;
    homeboy_core::test_support::with_isolated_home(|home| {
        install_reviewer(home.path(), mode);
        let (repo, base, head) = candidate_repo(home.path());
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
            .self_review
            .expect("self-review evidence on the attempt");
        assert_eq!(review.reviewer, "fixture-reviewer/review");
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
fn reviewer_timeout_publishes_and_records_the_failure() {
    let outcome = cook_with_reviewer("cook-self-review-timeout", "timeout", 2);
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
