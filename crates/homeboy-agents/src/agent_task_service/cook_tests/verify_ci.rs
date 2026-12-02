//! `--verify-ci` end to end through the lifecycle API: red required CI goes
//! back to the agent as a follow-up attempt; infrastructure outcomes re-run.
use super::*;
use crate::agent_task_service::cook_ci::{
    cook_ci_status_in, dispatch_ci_retry_through_recovery, save, settle_awaiting_ci,
    CookCiPollCadence, CookCiWait,
};
use homeboy_core::git::cook_ci::{CookCiSource, CookPrState};

/// A fake GitHub check source: one scripted check state per poll (the last
/// repeats), a readable failure log, and a record of re-run requests.
struct FakeChecks {
    states: Mutex<Vec<&'static str>>,
    reruns: AtomicUsize,
}

impl CookCiSource for FakeChecks {
    fn pull(&self, _: &str) -> Result<CookPrState> {
        Ok(CookPrState {
            state: "open".into(),
            mergeable: Some(true),
            mergeable_state: "clean".into(),
            base_ref: "main".into(),
            head_sha: "head-1".into(),
            merged: false,
        })
    }
    fn checks(&self, _: &str) -> Result<(String, Vec<Value>)> {
        let mut states = self.states.lock().unwrap();
        let state = if states.len() > 1 {
            states.remove(0)
        } else {
            states[0]
        };
        Ok((
            "head-1".into(),
            vec![serde_json::json!({
                "name": "cargo test",
                "state": state,
                "link": "https://github.com/example/fixture/actions/runs/1/job/2",
                "id": 2,
                "app": "github-actions",
            })],
        ))
    }
    fn log_excerpt(&self, _: &str, check: &Value) -> Result<Option<String>> {
        assert_eq!(check["name"], "cargo test");
        Ok(Some(
            "thread 'seeded_red' panicked: assertion `left == right` failed".into(),
        ))
    }
    fn rerun(&self, _: &str, checks: &[Value]) -> Result<()> {
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0]["state"], "CANCELLED");
        self.reruns.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// A `--verify-ci` Cook whose first attempt published `pr` and whose CI
/// receipt reads `awaiting_ci`, with a `gh` that reports the PR open. Returns
/// the published attempt and the guard that keeps the fake `gh` on `PATH`.
fn published_awaiting_ci_cook(
    home: &tempfile::TempDir,
    cook_id: &str,
    pr: &str,
) -> (String, homeboy_core::test_support::EnvVarGuard) {
    // Recovery confirms the published PR is still open before it admits
    // a revision on its branch.
    let bin = home.path().join("fake-gh-bin");
    std::fs::create_dir_all(&bin).unwrap();
    homeboy_test_support::write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
case "$*" in
  *'--json state') echo '{"state":"OPEN"}' ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 1 ;;
esac
"#,
        0o755,
    )
    .unwrap();
    let path = homeboy_core::test_support::EnvVarGuard::set(
        "PATH",
        format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
    );
    let mut options = batch_cook_options(cook_id, Arc::new(AcceptedDetachedAttemptDispatcher));
    options.retry_policy.max_attempts = 2;
    options.gates.verify_ci = true;
    persist_initial_recipe(&options).unwrap();
    crate::agent_task_service::cook_pre_execution::materialize_initial_cook_attempt(&options)
        .unwrap();
    let first = options.identity.initial_run_id.clone();
    agent_task_lifecycle::rewrite_record_for_test(&first, |record| {
        record.set_state_for_test(RunExecutionState::Succeeded);
        record.lifecycle.execution.state = record.state().into();
    })
    .unwrap();
    let store = test_lifecycle_store();
    let worktree = home.path().join("published-worktree");
    store
        .record_promotion(
            &first,
            serde_json::to_value(promotion_with_existing_path(&first, &worktree)).unwrap(),
        )
        .unwrap();
    agent_task_lifecycle::record_cook_finalization_in_store(
        &store,
        &first,
        serde_json::json!({"status": "draft_published", "pr_url": pr}),
    )
    .unwrap();
    // The receipt publication writes for a `--verify-ci` Cook.
    save(
        &CookRecipeStore::for_lifecycle_store(&store),
        cook_id,
        &serde_json::json!({"cook_id": cook_id, "pr_url": pr, "status": "awaiting_ci"}),
    )
    .unwrap();
    (first, path)
}

#[test]
fn verify_ci_red_check_dispatches_a_feedback_attempt_and_cancelled_check_repolls() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let cook_id = "cook-verify-ci-red";
        let pr = "https://github.com/example/fixture/pull/1";
        let (first, _path) = published_awaiting_ci_cook(home, cook_id, pr);
        let store = test_lifecycle_store();
        let recipes = CookRecipeStore::for_lifecycle_store(&store);

        let checks = FakeChecks {
            states: Mutex::new(vec!["CANCELLED", "FAILURE"]),
            reruns: AtomicUsize::new(0),
        };
        let mut report = crate::agent_task_notify::terminal_attempt_report(
            cook_id,
            &first,
            CookStatus::AwaitingCi,
        );
        report.disposition = CookDisposition::InFlight;
        let mut exit_code = 0;
        let mut sleeps = 0;
        // In production the driver settles CI inside the terminal
        // continuation pass that claimed the published attempt, so this
        // process is a live continuation owner while it hands red CI back
        // (#19651).
        recipes
            .enqueue_terminal_continuation(cook_id, &first)
            .unwrap();
        let detached: Arc<dyn AgentTaskCookAttemptDispatcher> =
            Arc::new(AcceptedDetachedAttemptDispatcher);
        let mut successor = None;
        let job = crate::agent_task_service::run_terminal_cook_continuation(
            &recipes,
            cook_id,
            &first,
            &|_| Ok(Some(detached.clone())),
            |_, _| {
                let owner = store.read_record(&first)?;
                assert!(
                    crate::agent_task_service::live_cook_continuation(&owner).is_some(),
                    "the pass holds a live continuation claim while it settles CI"
                );
                successor = settle_awaiting_ci(
                    &recipes,
                    &mut report,
                    &mut exit_code,
                    CookCiWait {
                        source: &checks,
                        cadence: CookCiPollCadence::DEFAULT,
                        sleep: &mut |_| sleeps += 1,
                        dispatch_retry: &dispatch_ci_retry_through_recovery,
                    },
                )?;
                Ok((exit_code, report.disposition, None))
            },
            Value::Null,
            Value::Null,
        );
        let receipt = cook_ci_status_in(&recipes, cook_id).unwrap().unwrap();
        let successor = successor.unwrap_or_else(|| panic!("{receipt:#}"));
        // The hand-back completed the published attempt's continuation, so
        // the worker job completes instead of failing on the in-flight exit.
        match job {
            Ok(crate::agent_task_service::WorkJobStep::Complete(result)) => {
                assert_eq!(result["exit_code"], 75, "{result:#}");
            }
            Ok(_) => panic!("the worker job keeps supervising a handed-over continuation"),
            Err(error) => panic!("the worker job failed: {error:?}"),
        }
        assert_eq!(
            crate::agent_task_service::continuation_state_in_store(&recipes, cook_id, &first)
                .unwrap(),
            crate::agent_task_service::CookContinuationState::Completed
        );

        // The cancelled check was re-run and re-polled; it consumed no attempt.
        assert_eq!(checks.reruns.load(Ordering::SeqCst), 1);
        assert_eq!(sleeps, 1, "the re-run is followed by one more poll");
        let recipe = load_recipe(cook_id).unwrap();
        assert_eq!(
            recipe.attempts.len(),
            2,
            "only the red check consumed an attempt"
        );
        assert_eq!(recipe.attempts[1].run_id, successor);

        // The red check went back to the agent on the same PR.
        assert_eq!(report.status, CookStatus::Queued);
        assert_eq!(report.disposition, CookDisposition::InFlight);
        assert!(report
            .stop_reason
            .as_deref()
            .unwrap()
            .contains(successor.as_str()));
        let receipt = cook_ci_status_in(&recipes, cook_id).unwrap().unwrap();
        assert_eq!(receipt["status"], "ci_retrying");
        assert_eq!(receipt["successor_run_id"], successor.as_str());
        let successor_record = store.read_record(&successor).unwrap();
        assert_eq!(successor_record.metadata["cook_attempt"], 2);
        let plan = store.read_controller_plan(&successor).unwrap();
        assert_eq!(plan.tasks[0].inputs["cook_loop"]["operator_feedback"], true);
        assert_eq!(plan.tasks[0].workspace.task_url.as_deref(), Some(pr));

        // The feedback the follow-up attempt receives at dispatch names the
        // failing check, its URL and its log excerpt.
        let feedback = crate::agent_task_feedback::CookFeedbackStore::new(store.data_root())
            .list(cook_id)
            .unwrap();
        let [item] = feedback.as_slice() else {
            panic!("one CI feedback item: {feedback:?}");
        };
        assert_eq!(
            item.state,
            crate::agent_task_feedback::FeedbackState::Pending
        );
        assert_eq!(item.source, "ci");
        assert_eq!(item.candidate_sha, "head-1");
        assert!(item.text.contains("cargo test"), "{}", item.text);
        assert!(item
            .text
            .contains("https://github.com/example/fixture/actions/runs/1/job/2"));
        assert!(item.text.contains("thread 'seeded_red' panicked"));

        // Re-entering the driver does not dispatch a second attempt.
        let mut again = crate::agent_task_notify::terminal_attempt_report(
            cook_id,
            &first,
            CookStatus::AwaitingCi,
        );
        again.disposition = CookDisposition::InFlight;
        let redispatched = settle_awaiting_ci(
            &recipes,
            &mut again,
            &mut exit_code,
            CookCiWait {
                source: &checks,
                cadence: CookCiPollCadence::DEFAULT,
                sleep: &mut |_| panic!("a handed-back receipt is not polled again"),
                dispatch_retry: &|_| panic!("the follow-up attempt is already dispatched"),
            },
        )
        .unwrap();
        assert_eq!(redispatched, None);
        assert_eq!(again.status, CookStatus::Queued);
        assert_eq!(load_recipe(cook_id).unwrap().attempts.len(), 2);
    });
}

/// Review feedback submitted while the driver waits on CI is recorded, not
/// refused as an in-flight continuation, and the wait yields to it: the next
/// poll dispatches the follow-up attempt through the same claim hand-over red
/// CI uses. Before the driver reaches its CI wait, feedback is still refused.
#[test]
fn review_feedback_during_the_ci_wait_dispatches_the_next_attempt() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let cook_id = "cook-verify-ci-review";
        let pr = "https://github.com/example/fixture/pull/2";
        let (first, _path) = published_awaiting_ci_cook(home, cook_id, pr);
        let store = test_lifecycle_store();
        let recipes = CookRecipeStore::for_lifecycle_store(&store);
        recipes
            .enqueue_terminal_continuation(cook_id, &first)
            .unwrap();
        let submission = |text: &str| crate::agent_task_service::CookFeedbackSubmission {
            cook_id: cook_id.into(),
            candidate: Some("head-1".into()),
            author: "reviewer".into(),
            source: "review".into(),
            text: text.into(),
            idempotency_key: None,
        };
        let checks = FakeChecks {
            states: Mutex::new(vec!["IN_PROGRESS"]),
            reruns: AtomicUsize::new(0),
        };
        let mut report = crate::agent_task_notify::terminal_attempt_report(
            cook_id,
            &first,
            CookStatus::AwaitingCi,
        );
        report.disposition = CookDisposition::InFlight;
        let mut exit_code = 0;
        let (mut sleeps, mut submitted) = (0, None);
        let mut successor = None;
        let detached: Arc<dyn AgentTaskCookAttemptDispatcher> =
            Arc::new(AcceptedDetachedAttemptDispatcher);
        let job = crate::agent_task_service::run_terminal_cook_continuation(
            &recipes,
            cook_id,
            &first,
            &|_| Ok(Some(detached.clone())),
            |_, _| {
                // The owner is not in its CI wait yet: still refused.
                let refused =
                    crate::agent_task_service::submit_cook_feedback(submission("Too early"))
                        .expect_err("an owner outside the CI wait refuses feedback");
                assert!(refused.message.contains("is in flight"), "{refused:?}");

                crate::agent_task_service::cook::report_cook_progress(
                    &store,
                    None,
                    cook_id,
                    &first,
                    crate::agent_task_service::cook_ci::AWAITING_CI_PHASE,
                    1,
                    Some("waiting for required PR checks"),
                )?;
                successor = settle_awaiting_ci(
                    &recipes,
                    &mut report,
                    &mut exit_code,
                    CookCiWait {
                        source: &checks,
                        cadence: CookCiPollCadence::DEFAULT,
                        sleep: &mut |_| {
                            sleeps += 1;
                            if submitted.is_none() {
                                submitted = Some(crate::agent_task_service::submit_cook_feedback(
                                    submission("Rename the helper"),
                                ));
                            }
                        },
                        dispatch_retry: &dispatch_ci_retry_through_recovery,
                    },
                )?;
                Ok((exit_code, report.disposition, None))
            },
            Value::Null,
            Value::Null,
        );
        let accepted = submitted
            .expect("feedback was submitted during the wait")
            .expect("a CI-waiting owner records feedback");
        assert!(accepted["run_id"].is_null(), "{accepted:#}");
        assert_eq!(accepted["created"], true);
        assert!(accepted["recovery"]["step"]["reason"]
            .as_str()
            .unwrap()
            .contains("waiting on required CI"));

        let receipt = cook_ci_status_in(&recipes, cook_id).unwrap().unwrap();
        let successor = successor.unwrap_or_else(|| panic!("{receipt:#}"));
        assert_eq!(sleeps, 1, "the poll after the feedback ends the wait");
        assert_eq!(checks.reruns.load(Ordering::SeqCst), 0);
        match job {
            Ok(crate::agent_task_service::WorkJobStep::Complete(result)) => {
                assert_eq!(result["exit_code"], 75, "{result:#}");
            }
            Ok(_) => panic!("the worker job keeps supervising a handed-over continuation"),
            Err(error) => panic!("the worker job failed: {error:?}"),
        }
        assert_eq!(receipt["status"], "ci_retrying");
        assert_eq!(receipt["retry_cause"], "review_feedback");
        assert_eq!(receipt["successor_run_id"], successor.as_str());
        assert_eq!(
            crate::agent_task_service::cook_ci_next_actions(&receipt),
            [format!("homeboy agent-task status {successor} --watch")]
        );
        assert!(
            crate::agent_task_service::cook_ci_reason(&receipt).contains("review feedback arrived")
        );
        assert_eq!(report.status, CookStatus::Queued);
        assert!(report
            .stop_reason
            .as_deref()
            .unwrap()
            .contains("Review feedback arrived"));
        let recipe = load_recipe(cook_id).unwrap();
        assert_eq!(recipe.attempts.len(), 2);
        assert_eq!(recipe.attempts[1].run_id, successor);
        let plan = store.read_controller_plan(&successor).unwrap();
        assert_eq!(plan.tasks[0].inputs["cook_loop"]["operator_feedback"], true);
        let feedback = crate::agent_task_feedback::CookFeedbackStore::new(store.data_root())
            .list(cook_id)
            .unwrap();
        let pending = feedback
            .iter()
            .filter(|item| item.state == crate::agent_task_feedback::FeedbackState::Pending)
            .collect::<Vec<_>>();
        let [item] = pending.as_slice() else {
            panic!("one pending review item: {feedback:?}");
        };
        assert_eq!(item.source, "review");
        assert_eq!(item.text, "Rename the helper");
    });
}

/// A check source whose poll records review feedback while it runs, the way
/// a reviewer can submit while the driver's poll is in flight.
struct SubmitDuringPoll<'a> {
    inner: FakeChecks,
    submit: std::cell::RefCell<Option<Box<dyn FnOnce() + 'a>>>,
}

impl CookCiSource for SubmitDuringPoll<'_> {
    fn pull(&self, url: &str) -> Result<CookPrState> {
        self.inner.pull(url)
    }
    fn checks(&self, url: &str) -> Result<(String, Vec<Value>)> {
        if let Some(submit) = self.submit.borrow_mut().take() {
            submit();
        }
        self.inner.checks(url)
    }
    fn log_excerpt(&self, url: &str, check: &Value) -> Result<Option<String>> {
        self.inner.log_excerpt(url, check)
    }
    fn rerun(&self, url: &str, checks: &[Value]) -> Result<()> {
        self.inner.rerun(url, checks)
    }
}

/// Feedback admitted while a poll is in flight is consumed even when that
/// poll comes back green: the Cook does not settle `review_ready` with the
/// feedback pending, and the next attempt carries it.
#[test]
fn review_feedback_during_a_green_poll_dispatches_the_next_attempt() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let cook_id = "cook-verify-ci-green-race";
        let pr = "https://github.com/example/fixture/pull/3";
        let (first, _path) = published_awaiting_ci_cook(home, cook_id, pr);
        let store = test_lifecycle_store();
        let recipes = CookRecipeStore::for_lifecycle_store(&store);
        recipes
            .enqueue_terminal_continuation(cook_id, &first)
            .unwrap();
        let submitted = std::cell::RefCell::new(None);
        let checks = SubmitDuringPoll {
            inner: FakeChecks {
                states: Mutex::new(vec!["SUCCESS"]),
                reruns: AtomicUsize::new(0),
            },
            submit: std::cell::RefCell::new(Some(Box::new(|| {
                *submitted.borrow_mut() = Some(crate::agent_task_service::submit_cook_feedback(
                    crate::agent_task_service::CookFeedbackSubmission {
                        cook_id: cook_id.into(),
                        candidate: Some("head-1".into()),
                        author: "reviewer".into(),
                        source: "review".into(),
                        text: "Rename the helper".into(),
                        idempotency_key: None,
                    },
                ));
            }))),
        };
        let mut report = crate::agent_task_notify::terminal_attempt_report(
            cook_id,
            &first,
            CookStatus::AwaitingCi,
        );
        report.disposition = CookDisposition::InFlight;
        let mut exit_code = 0;
        let mut successor = None;
        let detached: Arc<dyn AgentTaskCookAttemptDispatcher> =
            Arc::new(AcceptedDetachedAttemptDispatcher);
        let job = crate::agent_task_service::run_terminal_cook_continuation(
            &recipes,
            cook_id,
            &first,
            &|_| Ok(Some(detached.clone())),
            |_, _| {
                crate::agent_task_service::cook::report_cook_progress(
                    &store,
                    None,
                    cook_id,
                    &first,
                    crate::agent_task_service::cook_ci::AWAITING_CI_PHASE,
                    1,
                    Some("waiting for required PR checks"),
                )?;
                successor = settle_awaiting_ci(
                    &recipes,
                    &mut report,
                    &mut exit_code,
                    CookCiWait {
                        source: &checks,
                        cadence: CookCiPollCadence::DEFAULT,
                        sleep: &mut |_| panic!("the green poll ends the wait"),
                        dispatch_retry: &dispatch_ci_retry_through_recovery,
                    },
                )?;
                Ok((exit_code, report.disposition, None))
            },
            Value::Null,
            Value::Null,
        );
        let accepted = submitted
            .take()
            .expect("feedback was submitted during the poll")
            .expect("a CI-waiting owner records feedback");
        assert!(accepted["run_id"].is_null(), "{accepted:#}");

        let receipt = cook_ci_status_in(&recipes, cook_id).unwrap().unwrap();
        let successor = successor.unwrap_or_else(|| panic!("{receipt:#}"));
        assert!(matches!(
            job,
            Ok(crate::agent_task_service::WorkJobStep::Complete(_))
        ));
        assert_eq!(receipt["status"], "ci_retrying");
        assert_eq!(receipt["retry_cause"], "review_feedback");
        assert_eq!(receipt["evidence"]["status"], "verified");
        assert_eq!(receipt["successor_run_id"], successor.as_str());
        assert_eq!(report.status, CookStatus::Queued);
        let recipe = load_recipe(cook_id).unwrap();
        assert_eq!(recipe.attempts.len(), 2);
        assert_eq!(recipe.attempts[1].run_id, successor);
        let plan = store.read_controller_plan(&successor).unwrap();
        assert_eq!(plan.tasks[0].inputs["cook_loop"]["operator_feedback"], true);
        let feedback = crate::agent_task_feedback::CookFeedbackStore::new(store.data_root())
            .list(cook_id)
            .unwrap();
        let [item] = feedback.as_slice() else {
            panic!("one review item: {feedback:?}");
        };
        assert_eq!(item.text, "Rename the helper");
    });
}

/// Install a default notification transport that appends each event's kind
/// and payload to `log`, one line per event.
fn capture_notifications(log: &std::path::Path) {
    let mut manifest: homeboy_extension_contract::ExtensionManifest =
        serde_json::from_value(serde_json::json!({
            "name": "Capturing transport",
            "version": "1.0.0",
            "notification_transports": [{
                "schema": homeboy_extension_contract::notification_transport_config::NOTIFICATION_TRANSPORT_SCHEMA,
                "id": "test.capture",
                "command": [
                    "sh",
                    "-c",
                    format!(
                        "printf '%s %s\\n' \"$HOMEBOY_NOTIFY_KIND\" \"$HOMEBOY_NOTIFY_PAYLOAD\" >> '{}'; printf '{{\"status\":\"delivered\"}}'",
                        log.display()
                    ),
                ],
            }]
        }))
        .unwrap();
    manifest.id = "cook-verify-ci-capture".to_string();
    homeboy_core::extension::catalog::save_manifest(&manifest).unwrap();
    let mut config = homeboy_core::defaults::load_config();
    config.notifications.default_transport = Some("test.capture".to_string());
    homeboy_core::defaults::save_config(&config).unwrap();
}

/// #19370: a `--verify-ci` Cook published through its continuation owner
/// stays continuing while that owner waits on CI, and no terminal
/// announcement escapes in that window. Once CI passes and the owner
/// finishes, the run settles as succeeded and the Cook announces Completed
/// with its PR link.
#[test]
fn published_continuation_owner_settles_succeeded_and_announces_completed() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let cook_id = "cook-verify-ci-green";
        let pr = "https://github.com/example/fixture/pull/4";
        let (first, _path) = published_awaiting_ci_cook(home, cook_id, pr);
        let notifications = home.path().join("notifications.log");
        capture_notifications(&notifications);
        let store = test_lifecycle_store();
        let recipes = CookRecipeStore::for_lifecycle_store(&store);
        recipes
            .enqueue_terminal_continuation(cook_id, &first)
            .unwrap();
        let checks = FakeChecks {
            states: Mutex::new(vec!["SUCCESS"]),
            reruns: AtomicUsize::new(0),
        };
        let mut report = crate::agent_task_notify::terminal_attempt_report(
            cook_id,
            &first,
            CookStatus::AwaitingCi,
        );
        report.disposition = CookDisposition::InFlight;
        report.finalization = Some(serde_json::json!({"status": "draft_published", "pr_url": pr}));
        let mut exit_code = 0;
        let detached: Arc<dyn AgentTaskCookAttemptDispatcher> =
            Arc::new(AcceptedDetachedAttemptDispatcher);
        let job = crate::agent_task_service::run_terminal_cook_continuation(
            &recipes,
            cook_id,
            &first,
            &|_| Ok(Some(detached.clone())),
            |_, _| {
                crate::agent_task_service::cook::report_cook_progress(
                    &store,
                    None,
                    cook_id,
                    &first,
                    crate::agent_task_service::cook_ci::AWAITING_CI_PHASE,
                    1,
                    Some("waiting for required PR checks"),
                )?;
                // The owner waits on CI: the published run is still in flight.
                let waiting = agent_task_lifecycle::CookRunState::of(&store.read_record(&first)?);
                assert_eq!(
                    waiting.phase,
                    agent_task_lifecycle::CookRunPhase::Continuing
                );
                assert!(waiting.phase.is_in_flight());
                // A terminal announcement for the attempt is deferred to the
                // live owner instead of reporting where it stands.
                let early = crate::agent_task_notify::terminal_attempt_report(
                    cook_id,
                    &first,
                    CookStatus::from_status("durable_failure").unwrap(),
                );
                crate::agent_task_notify::cook_terminal_in_store(&store, &early, None, 1);
                assert!(
                    agent_task_lifecycle::cook_terminal_notification_outcome(cook_id)?.is_none(),
                    "no terminal announcement while the owner is live"
                );
                assert!(!notifications.exists());

                settle_awaiting_ci(
                    &recipes,
                    &mut report,
                    &mut exit_code,
                    CookCiWait {
                        source: &checks,
                        cadence: CookCiPollCadence::DEFAULT,
                        sleep: &mut |_| panic!("the green poll ends the wait"),
                        dispatch_retry: &|_| panic!("green CI dispatches no attempt"),
                    },
                )?;
                assert!(report.disposition.is_terminal(), "{report:?}");
                crate::agent_task_service::cook_driver::finish_cook_terminal_with_report(
                    &store,
                    cook_id,
                    (&report, None, exit_code),
                )?;
                Ok((exit_code, report.disposition, None))
            },
            Value::Null,
            Value::Null,
        );
        match job {
            Ok(crate::agent_task_service::WorkJobStep::Complete(result)) => {
                assert_eq!(result["exit_code"], 0, "{result:#}");
            }
            Ok(_) => panic!("the finished owner leaves nothing to supervise"),
            Err(error) => panic!("the worker job failed: {error:?}"),
        }
        assert_eq!(
            crate::agent_task_service::continuation_state_in_store(&recipes, cook_id, &first)
                .unwrap(),
            crate::agent_task_service::CookContinuationState::Completed
        );
        let settled = agent_task_lifecycle::CookRunState::of(&store.read_record(&first).unwrap());
        assert_eq!(settled.phase.as_str(), "succeeded");

        let log = std::fs::read_to_string(&notifications).unwrap();
        let lines = log.lines().collect::<Vec<_>>();
        let [announcement] = lines.as_slice() else {
            panic!("one terminal announcement: {log}");
        };
        assert!(announcement.starts_with("completed "), "{announcement}");
        assert!(announcement.contains(pr), "{announcement}");
        assert!(!announcement.contains("Cook stopped at"), "{announcement}");
    });
}
