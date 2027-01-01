//! Routing a landing failure back to its Cook, and observing what the Cook
//! did with it.
//!
//! A repair is spent once per distinct failure on a PR head and gated Cook
//! candidate. A repair the Cook could not deliver to a provider becomes a
//! blocker naming that attempt.
use super::super::args::CookFeedbackArgs;
use super::{gh, Child, ShipArgs};
use homeboy::agents::agent_task_feedback::{feedback_delivery, FeedbackDelivery};
use homeboy::core::git::cook_ci::failed_steps_log_excerpt;
use homeboy::core::{Error, Result};
use serde_json::{json, Value};

/// Maximum lines in a failing log excerpt.
const LOG_EXCERPT_LINES: usize = 60;
/// Maximum characters in a failing log excerpt.
const LOG_EXCERPT_CHARS: usize = 6000;

/// One failure ship asks the Cook to repair. `key` names the failure itself
/// (a check, merge conflicts), never the head it was observed on.
pub(super) struct Repair {
    pub key: String,
    pub feedback: String,
}

impl Repair {
    /// The failure a recorded `repair` event asked the Cook to fix.
    fn again(event: &Value) -> Self {
        Self {
            key: event["detail"]["failure"]
                .as_str()
                .unwrap_or_default()
                .into(),
            feedback: event["detail"]["feedback"]
                .as_str()
                .unwrap_or_default()
                .into(),
        }
    }

    pub(super) fn conflicts(feedback: &str) -> Self {
        Self {
            key: "merge_conflicts".into(),
            feedback: feedback.into(),
        }
    }

    pub(super) fn check_key(check: &Value) -> String {
        format!("check:{}", super::check_name(check))
    }

    /// A failed check, with the evidence the Cook needs to start from: the
    /// check name, its run URL and a bounded excerpt of its failing log. Fails
    /// only when GitHub is unreachable, so an outage never costs the evidence.
    pub(super) fn check(
        repo: &str,
        check: &Value,
        run: Option<&Value>,
        lead: &str,
    ) -> Result<Self> {
        let name = super::check_name(check);
        let url = run
            .and_then(|run| run["details_url"].as_str().or(run["html_url"].as_str()))
            .or_else(|| check["detailsUrl"].as_str())
            .or_else(|| check["targetUrl"].as_str())
            .filter(|url| !url.is_empty());
        let mut feedback = format!("{lead}\n\nFailed check: {name}\n");
        feedback.push_str(&format!(
            "Run: {}\n",
            url.unwrap_or("(no run URL recorded)")
        ));
        let excerpt = match run {
            Some(run) => failing_log_excerpt(repo, run)?,
            None => check["description"]
                .as_str()
                .filter(|text| !text.trim().is_empty())
                .map(|text| Ok(text.to_string()))
                .unwrap_or_else(|| Err("the check has no run log".into())),
        };
        match excerpt {
            Ok(excerpt) => feedback.push_str(&format!(
                "\nFailing log excerpt ({LOG_EXCERPT_LINES} lines at most):\n```\n{excerpt}\n```\n"
            )),
            Err(reason) => {
                feedback.push_str(&format!("\nFailing log excerpt unavailable: {reason}\n"))
            }
        }
        feedback.push_str("\nRepair this same PR.");
        Ok(Self {
            key: Self::check_key(check),
            feedback,
        })
    }
}

/// The failing steps of an Actions job, else the check run's own output.
fn failing_log_excerpt(repo: &str, run: &Value) -> Result<std::result::Result<String, String>> {
    let actions_job = run["id"].as_u64().filter(|_| {
        run["details_url"]
            .as_str()
            .is_some_and(|url| url.contains("/actions/runs/"))
    });
    let unavailable = match actions_job {
        Some(job) => match gh(&[
            "run",
            "view",
            "--job",
            &job.to_string(),
            "--log-failed",
            "--repo",
            repo,
        ]) {
            Ok(log) => {
                return Ok(failed_steps_log_excerpt(&log).ok_or_else(|| {
                    format!("no failure text could be identified; read the full log with `gh run view --job {job} --log --repo {repo}`")
                }));
            }
            Err(error) if super::is_transient(&error) => return Err(error),
            Err(error) => error.message.trim().to_string(),
        },
        None => "the check is not a GitHub Actions job".into(),
    };
    let output = ["text", "summary", "title"]
        .into_iter()
        .find_map(|field| run["output"][field].as_str())
        .filter(|text| !text.trim().is_empty());
    Ok(output.map(bounded_tail).ok_or(unavailable))
}

fn bounded_tail(text: &str) -> String {
    let lines = text.trim_end().lines().collect::<Vec<_>>();
    let tail = lines[lines.len().saturating_sub(LOG_EXCERPT_LINES)..].join("\n");
    let count = tail.chars().count();
    if count <= LOG_EXCERPT_CHARS {
        return tail;
    }
    let mut bounded = String::from("…");
    bounded.extend(tail.chars().skip(count - LOG_EXCERPT_CHARS + 1));
    bounded
}

/// What ship hands to the Cook's feedback admission.
pub(super) struct FeedbackRequest<'a> {
    pub cook: &'a str,
    pub candidate: &'a str,
    pub idempotency_key: &'a str,
    pub text: &'a str,
}

/// Queue feedback through `cook-feedback`, which admits the Cook's
/// continuation itself or refuses.
pub(super) fn queue_feedback(request: &FeedbackRequest<'_>) -> Result<()> {
    super::super::feedback::feedback(CookFeedbackArgs {
        cook_id: request.cook.into(),
        candidate: Some(request.candidate.into()),
        text: Some(request.text.into()),
        file: None,
        stdin: false,
        verify: Vec::new(),
        verify_file: Vec::new(),
        author: "homeboy-ship".into(),
        source: "ship".into(),
        idempotency_key: Some(request.idempotency_key.into()),
        status: false,
        resolve: None,
    })
    .map(|_| ())
}

pub(super) fn matches_request(queued: &Value, failure: &str, sha: &str) -> bool {
    queued["failure"] == failure
        && queued["sha"]
            .as_str()
            .is_none_or(|requested| requested == sha)
}

pub(super) fn repair(child: &mut Child, args: &ShipArgs, sha: &str, repair: Repair) -> Result<()> {
    // Feedback is bound to the gated Cook candidate, even when publication
    // recreated that commit or an approved operator updated the PR head.
    let record = homeboy::agents::agent_task_lifecycle::exact_record(&child.run)?;
    let candidate = homeboy::agents::agent_task_feedback::candidate_sha(&record)
        .ok_or_else(|| Error::internal_unexpected("Cook repair has no gated candidate"))?;
    if let Some(queued) = child
        .events
        .iter()
        .rev()
        .find(|event| {
            event["action"] == "repair"
                && event["detail"]["candidate"] == candidate.as_str()
                && matches_request(&event["detail"], &repair.key, sha)
        })
        .map(|event| event["detail"].clone())
    {
        return observe(child, &queued, sha);
    }
    if child.count("repair") >= args.max_repairs {
        return Err(Error::internal_unexpected("Cook repair budget exhausted"));
    }
    let queued_after_run =
        homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?
            .read_cook_index(&child.cook)?
            .latest_run_id;
    let digest = homeboy_engine_primitives::content_hash::sha256_hex(
        json!([candidate, repair.key, sha]).to_string().as_bytes(),
    );
    let idempotency_key = format!("landing-{}-{}", child.cook, &digest[..16]);
    child.record(
        "repair",
        json!({"sha": sha, "failure": repair.key, "candidate": candidate,
            "feedback_key": idempotency_key, "queued_after_run": queued_after_run,
            "feedback": repair.feedback}),
    )?;
    child.wait_phase = None;
    super::PhaseTimer::current()
        .time("send_cook_feedback", || {
            (child.queue_feedback)(&FeedbackRequest {
                cook: &child.cook,
                candidate: &candidate,
                idempotency_key: &idempotency_key,
                text: &repair.feedback,
            })
        })
        .map_err(|error| {
            Error::internal_unexpected(format!("Cook repair blocked: {}", error.message))
        })?;
    child.set_wait_phase("wait_for_cook_publication");
    Ok(())
}

pub(super) fn requested_head(child: &Child) -> Option<&str> {
    child
        .events
        .iter()
        .rfind(|event| event["action"] == "repair")?["detail"]["sha"]
        .as_str()
}

/// A rebound Cook with no publication is either still running or settled
/// with a reason. Its local candidate must never be treated as a PR head.
pub(super) enum RetryPublication {
    NotPending,
    Awaiting,
    Unpublished(String),
}

pub(super) fn retry_publication(child: &Child) -> Result<RetryPublication> {
    if !child.events.iter().any(|event| {
        event["action"] == "rebound" && event["detail"]["new_run"] == child.run.as_str()
    }) {
        return Ok(RetryPublication::NotPending);
    }
    let summary = homeboy::agents::agent_task_service::cook_summary_for_run(&child.run)
        .ok_or_else(|| Error::internal_unexpected("repair retry record is unreadable"))?;
    Ok(match (summary.pr_url, summary.why_no_pr) {
        (Some(_), _) => RetryPublication::NotPending,
        (None, Some(why)) => RetryPublication::Unpublished(why),
        (None, None) => RetryPublication::Awaiting,
    })
}

/// A repair retry ended without publishing to the PR, so its SHA exists on no
/// remote branch. The retry spends one `--max-updates`; within budget ship asks
/// the Cook to repair the same failure again from the retry, past it the child
/// blocks with the retry's `why_no_pr`.
pub(super) fn retry_unpublished(
    child: &mut Child,
    args: &ShipArgs,
    sha: &str,
    max_updates: usize,
    why: &str,
) -> Result<()> {
    let run = child.run.clone();
    let failure = |reason: &str| {
        Error::internal_unexpected(format!(
            "retry_failed: repair retry {run} ended without publishing to the PR: {why}; {reason}"
        ))
    };
    let exhausted = format!("the update budget ({max_updates}) is exhausted");
    let last_repair = child
        .events
        .iter()
        .rposition(|event| event["action"] == "repair");
    if let Some(failed) = child.events.iter().rposition(|event| {
        event["action"] == "retry_failed" && event["detail"]["run"] == run.as_str()
    }) {
        // A repair re-requested after this retry failed is observed, never
        // queued again.
        return match last_repair.filter(|requested| *requested > failed) {
            Some(requested) => {
                let again = Repair::again(&child.events[requested]);
                repair(child, args, sha, again)
            }
            None => Err(failure(&exhausted)),
        };
    }
    let within_budget = child.updates_spent() < max_updates;
    child.record(
        "retry_failed",
        json!({"run": run, "sha": sha, "why_no_pr": why}),
    )?;
    if !within_budget {
        return Err(failure(&exhausted));
    }
    let Some(requested) = last_repair else {
        return Err(failure("no repair request to retry"));
    };
    let again = Repair::again(&child.events[requested]);
    repair(child, args, sha, again).map_err(|error| {
        failure(&format!(
            "re-requesting the repair failed: {}",
            error.message
        ))
    })
}

fn delivery(child: &Child, queued: &Value) -> Result<FeedbackDelivery> {
    feedback_delivery(
        &child.cook,
        queued["feedback_key"].as_str().unwrap_or_default(),
        queued["queued_after_run"].as_str().unwrap_or_default(),
    )
}

fn record_wait(child: &mut Child, queued: &Value, sha: &str) -> Result<()> {
    let key = queued["feedback_key"].as_str().unwrap_or_default();
    child.wait_for(
        "wait_for_cook_publication",
        json!({"reason": "Cook repair already queued", "sha": sha, "feedback_key": key}),
    )
}

/// Only an outstanding repair prevents ship from acting on the live head.
pub(super) fn wait_if_outstanding(child: &mut Child, queued: &Value, sha: &str) -> Result<bool> {
    match delivery(child, queued)? {
        FeedbackDelivery::Awaiting | FeedbackDelivery::Consumed => {
            record_wait(child, queued, sha)?;
            Ok(true)
        }
        FeedbackDelivery::Retired(_)
        | FeedbackDelivery::Refused(_)
        | FeedbackDelivery::Undelivered { .. } => Ok(false),
    }
}

/// Once ship needs this same repair again, explain why it cannot proceed.
fn observe(child: &mut Child, queued: &Value, sha: &str) -> Result<()> {
    let key = queued["feedback_key"].as_str().unwrap_or_default();
    match delivery(child, queued)? {
        FeedbackDelivery::Awaiting | FeedbackDelivery::Consumed => record_wait(child, queued, sha),
        FeedbackDelivery::Retired(reason) => Err(Error::internal_unexpected(format!(
            "Cook repair feedback {key} was retired before a continuation received it: {reason}"
        ))),
        FeedbackDelivery::Refused(refusal) => Err(Error::internal_unexpected(format!(
            "Cook repair continuation refused feedback {key}: {}; run `homeboy agent-task diagnose {}`",
            refusal.reason,
            homeboy::core::error::posix_quote_arg(&child.cook),
        ))),
        FeedbackDelivery::Undelivered { run_id, diagnostic } => {
            Err(Error::internal_unexpected(format!(
                "Cook repair continuation {run_id} stopped without receiving feedback {key}: {diagnostic}; run `homeboy agent-task diagnose {run_id}`"
            )))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{advance, tests::gated_cook, Child, ShipArgs};
    use homeboy::agents::agent_task_feedback::CookFeedbackStore;
    use homeboy::agents::agent_task_lifecycle as lifecycle;
    use homeboy::core::test_support::EnvVarGuard;
    use serde_json::json;

    /// A PR whose only red check fails on the PR and has no base baseline.
    /// `head`, `behind`, and `green` files drive the forge; `update-branch`
    /// merges the base into the publication the way GitHub does.
    const FORGE: &str = r#"#!/bin/sh
set -eu
cd "${SHIP_FORGE_DIR:?}"
case "$1 $2" in
  'pr view')
    if [ "$5" = state ] && [ -f refuse-continuation ]; then
      printf '{"state":"FIXTURE_REFUSAL"}'; exit 0
    fi
    if [ -f merged-pr ]; then
      printf '{"state":"MERGED"}'; exit 0
    fi
    mergeable=UNSTABLE conclusion=FAILURE
    if [ -f green ]; then mergeable=CLEAN conclusion=SUCCESS; fi
    printf '{"state":"OPEN","isDraft":false,"headRefName":"cook","headRefOid":"%s","baseRefName":"main","mergeStateStatus":"%s","statusCheckRollup":[{"name":"php","detailsUrl":"https://github.com/o/r/actions/runs/55/job/77","status":"COMPLETED","conclusion":"%s"}]}' "$(cat head)" "$mergeable" "$conclusion" ;;
  'pr merge') [ "$5" = --match-head-commit ] && [ "$6" = "$(cat head)" ] && touch merged-pr ;;
  'api -X') [ "$3" = DELETE ] && [ "$4" = repos/o/r/git/refs/heads/cook ] ;;
  'pr update-branch') echo merged > head; echo 0 > behind; echo update >> actions ;;
  'pr diff') echo src/lib.php ;;
  'run view')
    [ "$4" = 77 ]
    if [ -f job-log ]; then
      [ "$5" = --log-failed ] && cat job-log
    else
      printf 'php\ttest\t2026-01-01T00:00:00.000Z ok 1 parses\nphp\ttest\t2026-01-01T00:00:01.000Z the worst step grew the heap by 14.24 x the source bytes, above the 12.5 x bound\n'
    fi ;;
  'api repos/o/r/compare/main...'*) printf '{"base_commit":{"sha":"base"},"behind_by":%s}' "$(cat behind)" ;;
  'api repos/o/r/actions/runs?head_sha='*) printf '{"total_count":0,"workflow_runs":[]}' ;;
  'api repos/o/r/commits/main/check-runs?per_page=100') printf '{"total_count":0,"check_runs":[]}' ;;
  'api repos/o/r/commits/'*'/check-runs?per_page=100') printf '{"total_count":1,"check_runs":[{"id":77,"name":"php","details_url":"https://github.com/o/r/actions/runs/55/job/77"}]}' ;;
  'api repos/o/r/commits/pub') printf '{"commit":{"tree":{"sha":"pub-tree"}},"parents":[{"sha":"p0"}]}' ;;
  'api repos/o/r/commits/merged') printf '{"commit":{"tree":{"sha":"merged-tree"}},"parents":[{"sha":"pub"},{"sha":"base-parent"}]}' ;;
  'api repos/o/r/compare/base-parent...base') printf '{"status":"identical"}' ;;
  *) echo "unexpected forge command: $*" >&2; exit 1 ;;
esac
"#;

    /// Record the finding the way `cook-feedback` does, without admitting a
    /// continuation through the daemon.
    fn record_feedback(request: &super::FeedbackRequest<'_>) -> homeboy::core::Result<()> {
        CookFeedbackStore::from_current_data_root()?
            .submit(
                request.cook,
                request.candidate,
                "homeboy-ship",
                "ship",
                request.text,
                request.idempotency_key,
            )
            .map(|_| ())
    }

    fn attempt(store: &lifecycle::AgentTaskLifecycleStore, number: u32, run: &str) {
        let plan = super::super::super::tests::support::test_plan();
        lifecycle::submit_plan(&plan, Some(run)).unwrap();
        lifecycle::record_cook_attempt_in_store(store, "cook", number, run).unwrap();
    }

    /// Attempt 1 produced the published candidate, as a real Cook's would.
    fn published_candidate(store: &lifecycle::AgentTaskLifecycleStore, run: &str) {
        use homeboy::agents::agent_task::{
            AgentTaskCandidate, AgentTaskOutcome, AgentTaskOutcomeStatus,
        };
        use homeboy::agents::agent_task_schedule::{
            AgentTaskAggregate, AgentTaskAggregateTotals, AGENT_TASK_AGGREGATE_SCHEMA,
        };
        let plan = super::super::super::tests::support::test_plan();
        let aggregate = AgentTaskAggregate {
            schema: AGENT_TASK_AGGREGATE_SCHEMA.into(),
            plan_id: plan.plan_id.clone(),
            totals: AgentTaskAggregateTotals {
                queued: 1,
                succeeded: 1,
                ..Default::default()
            },
            outcomes: vec![AgentTaskOutcome {
                task_id: "task-a".into(),
                status: AgentTaskOutcomeStatus::Succeeded,
                candidate: Some(AgentTaskCandidate {
                    excluded_dependency_paths: 0,
                    base_sha: "b".into(),
                    candidate_sha: "cand".into(),
                    tree_sha: "t".into(),
                }),
                ..Default::default()
            }],
            events: Vec::new(),
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: Default::default(),
        };
        lifecycle::record_run_aggregate_in_store(store, run, &plan, &aggregate).unwrap();
    }

    #[test]
    fn landing_feedback_refusal_reaches_job_status_diagnose_and_ship() {
        use super::super::super::{
            args::{DiagnoseArgs, StatusArgs},
            status::{diagnose, status},
            tests,
        };
        use crate::commands::agent_task_summary::{
            render_agent_task_summary, AgentTaskSummaryKind,
        };
        use clap::{Args, FromArgMatches};
        use homeboy::agents::agent_task_service as service;
        use homeboy::core::{
            api_jobs::{JobStatus, JobStore},
            daemon::DaemonControllerJobService,
        };

        crate::test_support::with_isolated_home(|home| {
            let root = home.path();
            homeboy_test_support::write_executable(root.join("gh"), FORGE, 0o755).unwrap();
            std::fs::write(root.join("head"), "pub\n").unwrap();
            std::fs::write(root.join("behind"), "0\n").unwrap();
            std::fs::write(root.join("refuse-continuation"), "").unwrap();
            let _forge = EnvVarGuard::set("SHIP_FORGE_DIR", root.display().to_string());
            let _path = EnvVarGuard::set("PATH", format!("{}:/usr/bin:/bin", root.display()));
            let store = lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            tests::persist_fixture_recipe("cook", "run-1", tests::support::test_plan(), None);
            attempt(&store, 1, "run-1");
            published_candidate(&store, "run-1");
            let url = "https://github.com/o/r/pull/1";
            lifecycle::rewrite_record_for_test("run-1", |record| {
                let mut delivery = gated_cook(json!({"publication_sha": "pub"}));
                delivery["delivery"]["publication"] = json!({
                    "status": "published", "published": true, "draft": false, "pr_url": url,
                });
                record.set_cook_delivery_for_test(delivery);
                record.set_cook_id_for_test("cook");
            })
            .unwrap();
            let key = "landing-fixture-feedback";
            let receipt = service::submit_cook_feedback(service::CookFeedbackSubmission {
                cook_id: "cook".into(),
                candidate: Some("cand".into()),
                author: "ship".into(),
                source: "ship".into(),
                text: "repair the failing check".into(),
                idempotency_key: Some(key.into()),
            })
            .unwrap();
            let intent = store
                .open_observation_initialized()
                .unwrap()
                .work_intent_by_id(receipt["recovery"]["intent_id"].as_str().unwrap())
                .unwrap()
                .unwrap();
            service::register_work_job_driver();
            service::register_cook_feedback_work();
            let jobs = JobStore::open_without_reconciliation(root.join("jobs.json")).unwrap();
            let daemon = DaemonControllerJobService::new(jobs.clone());
            let job = daemon
                .submit_with_disposition(json!({
                    "type": service::WORK_JOB_TYPE, "version": service::WORK_JOB_VERSION,
                    "idempotency_key": intent.id,
                    "request": {"schema": "homeboy/work-job-request/v1", "work_type": intent.kind,
                        "work_version": intent.version, "request": intent.payload},
                }))
                .unwrap()
                .job;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let state = loop {
                let state = daemon.status(&job.id.to_string()).unwrap().status;
                if state.is_terminal() {
                    break state;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "feedback job did not settle"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            assert_eq!(state, JobStatus::Failed);
            let reason = "Published PR has unrecognized state";
            let events = serde_json::to_value(jobs.events(job.id).unwrap()).unwrap();
            let error = events
                .as_array()
                .unwrap()
                .iter()
                .find(|event| event["kind"] == "error")
                .unwrap();
            assert!(
                error["message"].as_str().unwrap().contains(reason),
                "{error}"
            );
            assert_eq!(error["data"]["details"]["field"], "cook_feedback");

            let (status, _) = status(StatusArgs {
                run_id: "cook".into(),
                ..Default::default()
            })
            .unwrap();
            let (diagnosis, _) = diagnose(DiagnoseArgs {
                run_id: "cook".into(),
                full: false,
            })
            .unwrap();
            for (value, kind) in [
                (status, AgentTaskSummaryKind::Status),
                (diagnosis, AgentTaskSummaryKind::Diagnose),
            ] {
                let finding = &value["cook_feedback"]["feedback"][0];
                assert_eq!(finding["idempotency_key"], key);
                assert_eq!(finding["state"], "stale");
                assert_eq!(finding["stale_reason"], error["message"]);
                assert!(finding["continuation_refusal"]["refused_at"].is_string());
                let rendered = render_agent_task_summary(kind, &value).unwrap();
                assert!(
                    rendered.contains(&format!("Stale feedback {key}"))
                        && rendered.contains(reason),
                    "{rendered}"
                );
            }

            lifecycle::record_cook_landing_event_in_store(&store, "run-1", json!({
                "pr": url, "action": "repair",
                "detail": {"failure": "check:php", "candidate": "cand", "feedback_key": key, "queued_after_run": "run-1"},
            })).unwrap();
            let args = ShipArgs::from_arg_matches(
                &ShipArgs::augment_args(clap::Command::new("ship"))
                    .try_get_matches_from([
                        "ship",
                        "--child",
                        &format!("cook={url}"),
                        "--timeout-seconds",
                        "5",
                    ])
                    .unwrap(),
            )
            .unwrap();
            let (result, code) = super::super::land(args).unwrap();
            let child = &result["children"][0];
            assert_eq!(code, 1);
            assert_eq!(child["state"], "blocked", "{child}");
            assert_eq!(child["timed_out"], false);
            let blocker = child["operator_reason"].as_str().unwrap();
            assert!(
                blocker.contains(key) && blocker.contains(reason),
                "{blocker}"
            );
        });
    }

    #[test]
    fn ship_waits_for_rebound_cook_to_publish() {
        use clap::{Args, FromArgMatches};
        use homeboy_lifecycle_contract::RunExecutionState;

        crate::test_support::with_isolated_home(|home| {
            let root = home.path();
            homeboy_test_support::write_executable(root.join("gh"), FORGE, 0o755).unwrap();
            std::fs::write(root.join("head"), "pub\n").unwrap();
            std::fs::write(root.join("behind"), "0\n").unwrap();
            let _forge = EnvVarGuard::set("SHIP_FORGE_DIR", root.display().to_string());
            let _path = EnvVarGuard::set("PATH", format!("{}:/usr/bin:/bin", root.display()));
            let store = lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            let url = "https://github.com/o/r/pull/1";
            let args = ShipArgs::from_arg_matches(
                &ShipArgs::augment_args(clap::Command::new("ship"))
                    .try_get_matches_from(["ship", "--child", url])
                    .unwrap(),
            )
            .unwrap();
            attempt(&store, 1, "run-1");
            published_candidate(&store, "run-1");
            lifecycle::rewrite_record_for_test("run-1", |record| {
                record.set_cook_delivery_for_test(gated_cook(json!({"publication_sha": "pub"})));
            })
            .unwrap();
            let mut child = Child {
                cook: "cook".into(),
                ship_intent: None,
                url: url.into(),
                repo: "o/r".into(),
                run: "run-1".into(),
                events: Vec::new(),
                bound_at: 0,
                reason: None,
                merged: false,
                observed: ("waiting", String::new()),
                timed_out: false,
                wait_phase: None,
                queue_feedback: record_feedback,
            };
            advance(&mut child, &args, true, 1).unwrap();
            assert_eq!(child.count("repair"), 1);

            attempt(&store, 2, "run-2");
            lifecycle::rewrite_record_for_test("run-1", |record| {
                record
                    .cook_workspace_binding_for_test()
                    .superseded_by_run_id = Some("run-2".into());
            })
            .unwrap();
            lifecycle::rewrite_record_for_test("run-2", |record| {
                record.set_state_for_test(RunExecutionState::Running);
            })
            .unwrap();
            // Even a green check rollup for the old head cannot land it now.
            std::fs::write(root.join("green"), "").unwrap();
            for _ in 0..2 {
                advance(&mut child, &args, true, 1).unwrap();
                assert_eq!(child.run, "run-2");
                assert_eq!(child.state().0, "repair_requested");
                assert!(!root.join("merged-pr").exists());
            }
            assert_eq!(child.count("rebound"), 1);

            lifecycle::rewrite_record_for_test("run-2", |record| {
                let mut delivery = gated_cook(json!({"publication_sha": "repaired"}));
                delivery["delivery"]["publication"] = json!({
                    "status": "published", "published": true, "draft": false, "pr_url": url,
                });
                record.set_cook_delivery_for_test(delivery);
            })
            .unwrap();
            // GitHub can still show the old SHA while the Cook is in flight.
            advance(&mut child, &args, true, 1).unwrap();
            assert_eq!(child.state().0, "repair_requested");
            assert!(!root.join("merged-pr").exists());

            std::fs::write(root.join("head"), "repaired\n").unwrap();
            advance(&mut child, &args, true, 1).unwrap();
            advance(&mut child, &args, true, 1).unwrap();
            assert_eq!(child.state(), ("merged", None));
            assert_eq!(child.count("repair"), 1);
        });
    }

    #[test]
    fn landing_repair_selects_failure_evidence() {
        crate::test_support::with_isolated_home(|home| {
            let root = home.path();
            homeboy_test_support::write_executable(root.join("gh"), FORGE, 0o755).unwrap();
            let _forge = EnvVarGuard::set("SHIP_FORGE_DIR", root.display().to_string());
            let _path = EnvVarGuard::set("PATH", format!("{}:/usr/bin:/bin", root.display()));
            let run =
                json!({"id": 77, "details_url": "https://github.com/o/r/actions/runs/55/job/77"});
            let unknown = "verify\tUNKNOWN STEP\t2026-01-01T00:00:00.000Z ";
            let known = "verify\tValidate manifest\t2026-01-01T00:00:00.000Z ";
            let passing = format!("{unknown}PASS handles valid input\n").repeat(100);
            let cleanup = format!("{unknown}git config --local --unset example.key\n").repeat(100);
            let cases = [
                (
                    "unmapped job",
                    format!(
                        "{unknown}\x1b[31m  FAIL\x1b[0m rejects_empty_manifest\n\
                         {unknown}thread 'rejects_empty_manifest' panicked at verify.rs:19:\n\
                         {unknown}expected at least one item\n{passing}\
                         {unknown}##[error]Process completed with exit code 1.\n{cleanup}"
                    ),
                    &[
                        "FAIL rejects_empty_manifest",
                        "panicked at verify.rs:19",
                        "expected at least one item",
                    ][..],
                ),
                (
                    "mapped step",
                    format!("{known}the manifest is missing its version\n"),
                    &["Validate manifest", "the manifest is missing its version"],
                ),
                (
                    "no failure text",
                    format!("{passing}{cleanup}"),
                    &[
                        "no failure text could be identified",
                        "gh run view --job 77 --log --repo o/r",
                    ],
                ),
            ];
            for (case, log, expected) in cases {
                std::fs::write(root.join("job-log"), log).unwrap();
                let repair = super::Repair::check(
                    "o/r",
                    &json!({"name": "verify"}),
                    Some(&run),
                    "Repair CI.",
                )
                .unwrap();
                for needle in expected {
                    assert!(
                        repair.feedback.contains(needle),
                        "{case}: missing {needle:?}: {}",
                        repair.feedback
                    );
                }
                for noise in [
                    "handles valid input",
                    "git config",
                    "UNKNOWN STEP",
                    "2026-01-01",
                    "\x1b",
                ] {
                    assert!(
                        !repair.feedback.contains(noise),
                        "{case}: found {noise:?}: {}",
                        repair.feedback
                    );
                }
                if let Some((_, excerpt)) = repair.feedback.split_once("\n```\n") {
                    let (excerpt, _) = excerpt.split_once("\n```\n").unwrap();
                    assert!(excerpt.lines().count() <= super::LOG_EXCERPT_LINES);
                    assert!(excerpt.chars().count() <= super::LOG_EXCERPT_CHARS);
                } else {
                    assert_eq!(case, "no failure text");
                }
            }
        });
    }

    #[test]
    fn landing_repair_carries_evidence_prevents_base_updates_and_blocks_on_a_dead_continuation() {
        use clap::{Args, FromArgMatches};
        crate::test_support::with_isolated_home(|home| {
            let root = home.path();
            homeboy_test_support::write_executable(root.join("gh"), FORGE, 0o755).unwrap();
            std::fs::write(root.join("head"), "pub\n").unwrap();
            std::fs::write(root.join("behind"), "0\n").unwrap();
            std::fs::write(root.join("actions"), "").unwrap();
            let _forge = EnvVarGuard::set("SHIP_FORGE_DIR", root.display().to_string());
            let _path = EnvVarGuard::set("PATH", format!("{}:/usr/bin:/bin", root.display()));
            let store = lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            attempt(&store, 1, "run-1");
            lifecycle::rewrite_record_for_test("run-1", |record| {
                record.set_cook_delivery_for_test(gated_cook(json!({"publication_sha": "pub"})));
            })
            .unwrap();
            published_candidate(&store, "run-1");
            let args = ShipArgs::from_arg_matches(
                &ShipArgs::augment_args(clap::Command::new("ship"))
                    .try_get_matches_from([
                        "ship",
                        "--child",
                        "https://github.com/o/r/pull/1",
                        "--max-repairs",
                        "1",
                    ])
                    .unwrap(),
            )
            .unwrap();
            let mut child = Child {
                cook: "cook".into(),
                ship_intent: None,
                url: "https://github.com/o/r/pull/1".into(),
                repo: "o/r".into(),
                run: "run-1".into(),
                events: Vec::new(),
                bound_at: 0,
                reason: None,
                merged: false,
                observed: ("waiting", String::new()),
                timed_out: false,
                wait_phase: None,
                queue_feedback: record_feedback,
            };

            // (a) The queued feedback names the check, its run and its log.
            advance(&mut child, &args, true, 1).unwrap();
            assert_eq!(child.count("repair"), 1);
            let feedback = CookFeedbackStore::from_current_data_root()
                .unwrap()
                .list("cook")
                .unwrap();
            assert_eq!(feedback.len(), 1);
            let text = &feedback[0].text;
            assert!(text.contains("no successful baseline on main"), "{text}");
            assert!(text.contains("Failed check: php"), "{text}");
            assert!(
                text.contains("Run: https://github.com/o/r/actions/runs/55/job/77"),
                "{text}"
            );
            assert!(text.contains("heap by 14.24 x the source bytes"), "{text}");

            // While the repair is queued, a moved base cannot cause a branch update.
            std::fs::write(root.join("behind"), "1\n").unwrap();
            advance(&mut child, &args, true, 1).unwrap();
            assert_eq!(std::fs::read_to_string(root.join("actions")).unwrap(), "");
            assert_eq!(child.count("repair"), 1);
            assert_eq!(
                child.state(),
                ("repair_requested", Some("Cook repair already queued"))
            );

            // (b) The continuation fails before dispatch and leaves the
            // feedback pending: ship blocks and names that attempt.
            attempt(&store, 2, "run-2");
            lifecycle::rewrite_record_for_test("run-2", |record| {
                record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Failed);
                record.runner_phase_for_test().pre_execution_failure = Some(json!({
                    "phase": "transport_dispatcher_prepare",
                    "message": "Lab runner refused the Cook",
                }));
            })
            .unwrap();
            let blocker = advance(&mut child, &args, true, 1).unwrap_err().message;
            assert!(blocker.contains("continuation run-2"), "{blocker}");
            assert!(
                blocker.contains("transport_dispatcher_prepare: Lab runner refused the Cook"),
                "{blocker}"
            );
            assert!(
                blocker.contains("homeboy agent-task diagnose run-2"),
                "{blocker}"
            );
            assert_eq!(child.count("repair"), 1);

            // (c) The same head is now green and up to date. The permanent
            // repair record must not stop a later ship invocation from merging.
            std::fs::write(root.join("behind"), "0\n").unwrap();
            std::fs::write(root.join("green"), "").unwrap();
            advance(&mut child, &args, true, 1).unwrap();
            advance(&mut child, &args, true, 1).unwrap();
            assert_eq!(child.state(), ("merged", None));
            assert_eq!(child.count("repair"), 1);
        });
    }
}
