//! Durable CI verification receipt, separate from pre-publication gate evidence.
use super::cook_recipe::CookRecipeStore;
use homeboy_core::cook_status::{CookDisposition, CookStatus, GateVerdict};
use homeboy_core::git::cook_ci::{
    is_failure_state, is_infrastructure_state, poll_cook_ci, CookCiEvidence, CookCiSource,
    GithubCookCi,
};
use homeboy_core::{Error, Result};
use serde_json::{json, Value};
use std::time::Duration;

/// Progress phase a Cook reports while it waits for required PR checks.
pub const AWAITING_CI_PHASE: &str = "awaiting_ci";

/// Bounded cadence for the Cook driver's automatic CI re-poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CookCiPollCadence {
    pub interval: Duration,
    pub max_polls: u32,
}

impl CookCiPollCadence {
    /// One poll a minute for up to an hour, so a full PR suite resolves
    /// without an operator `recover` and an abandoned PR cannot pin a driver.
    pub(crate) const DEFAULT: Self = Self {
        interval: Duration::from_secs(60),
        max_polls: 60,
    };
}

pub fn cook_ci_status(id: &str) -> Result<Option<Value>> {
    cook_ci_status_in(&CookRecipeStore::from_current_data_root()?, id)
}

pub(crate) fn cook_ci_status_in(store: &CookRecipeStore, id: &str) -> Result<Option<Value>> {
    // An attempt id resolves to its Cook; a Cook id names its receipt directly.
    let cook_id = store
        .load_recipe(id)
        .ok()
        .or_else(|| store.load_recipe_for_attempt(id).ok().flatten())
        .map_or_else(|| id.to_owned(), |recipe| recipe.cook_id);
    let path = store.ci_path(&cook_id);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path).map_err(|e| Error::internal_unexpected(e.to_string()))?;
    Ok(Some(
        serde_json::from_slice(&bytes).map_err(|e| Error::internal_unexpected(e.to_string()))?,
    ))
}

pub fn repoll_cook_ci(id: &str) -> Result<Option<Value>> {
    repoll_cook_ci_in(
        &CookRecipeStore::from_current_data_root()?,
        id,
        &GithubCookCi,
    )
}

/// Receipt status for red required CI handed back to the agent: the failing
/// checks are recorded as Cook feedback and the next attempt revises the same
/// PR branch.
pub const CI_RETRYING_STATUS: &str = "ci_retrying";

/// Re-runs of cancelled or timed-out checks per PR head before CI needs
/// attention. These outcomes say nothing about the candidate, so they never
/// consume a Cook attempt.
pub(crate) const MAX_CI_INFRASTRUCTURE_RERUNS: u64 = 2;

/// Feedback `source` and `author` for red required CI.
pub(crate) const CI_FEEDBACK_SOURCE: &str = "ci";
pub(crate) const CI_FEEDBACK_AUTHOR: &str = "homeboy-ci";

/// The single CI poll: read the receipt, classify the PR, persist the result.
///
/// Infrastructure outcomes (cancelled, timed out) re-run the affected checks
/// and keep the receipt `awaiting_ci`, within a bounded re-run budget. A red
/// required check is handed back to the agent: its names, URLs and log
/// excerpts become Cook feedback and the receipt becomes `ci_retrying` while
/// the attempt budget allows another revision.
pub(crate) fn repoll_cook_ci_in(
    store: &CookRecipeStore,
    id: &str,
    source: &dyn CookCiSource,
) -> Result<Option<Value>> {
    let Some(receipt) = cook_ci_status_in(store, id)? else {
        return Ok(None);
    };
    let cook_id = receipt["cook_id"].as_str().unwrap_or(id).to_owned();
    let _driver = store.try_acquire_cook_driver(&cook_id)?.ok_or_else(|| {
        Error::internal_unexpected("Cook is owned by another controller; poll again later")
    })?;
    let url = receipt["pr_url"]
        .as_str()
        .ok_or_else(|| Error::internal_unexpected("CI receipt missing PR URL"))?
        .to_owned();
    let evidence = poll_cook_ci(source, &url)?;
    let status = if evidence.status == "verified" {
        "completed"
    } else {
        &evidence.status
    };
    let mut value = json!({"cook_id":cook_id, "pr_url":url, "status":status, "evidence":evidence});
    match evidence.status.as_str() {
        "ci_infrastructure" => {
            let same_head = receipt["evidence"]["head_sha"] == evidence.head_sha.as_str();
            let reruns = receipt["infrastructure_reruns"]
                .as_u64()
                .filter(|_| same_head)
                .unwrap_or(0);
            value["infrastructure_reruns"] = json!(reruns);
            if reruns < MAX_CI_INFRASTRUCTURE_RERUNS {
                let checks = evidence
                    .checks
                    .iter()
                    .filter(|check| check["state"].as_str().is_some_and(is_infrastructure_state))
                    .cloned()
                    .collect::<Vec<_>>();
                if let Err(error) = source.rerun(&url, &checks) {
                    homeboy_core::log_status!("agent-task", "Cook CI re-run failed: {}", error);
                }
                value["status"] = json!(AWAITING_CI_PHASE);
                value["infrastructure_reruns"] = json!(reruns + 1);
            }
        }
        "ci_gate_failed" => match hand_back_ci_failure(store, &cook_id, &url, &evidence)? {
            Ok(feedback) => {
                value["status"] = json!(CI_RETRYING_STATUS);
                value["ci_feedback"] = feedback;
            }
            Err(refusal) => value["retry_refusal"] = json!(refusal),
        },
        _ => {}
    }
    save(store, &cook_id, &value)?;
    Ok(Some(value))
}

/// Record red required CI as Cook feedback for the next attempt, or say why
/// no further attempt is admitted.
fn hand_back_ci_failure(
    store: &CookRecipeStore,
    cook_id: &str,
    pr_url: &str,
    evidence: &CookCiEvidence,
) -> Result<std::result::Result<Value, String>> {
    let recipe = match store.load_recipe(cook_id) {
        Ok(recipe) => recipe,
        Err(error) => {
            return Ok(Err(format!(
                "the Cook recipe is unreadable: {}",
                error.message
            )))
        }
    };
    // Automatic CI hand-back is capped by the Cook's own attempt budget. Unlike
    // human review rework, it must not renew per publication: every CI retry
    // republishes, so a renewing budget would retry red CI forever.
    let maximum = recipe.retry_budget["max_attempts"].as_u64().unwrap_or(0);
    let spent = recipe
        .attempts
        .iter()
        .map(|attempt| u64::from(attempt.attempt))
        .max()
        .unwrap_or(0);
    if spent >= maximum {
        return Ok(Err(format!(
            "the Cook attempt budget ({maximum}) is exhausted"
        )));
    }
    let text = ci_failure_feedback(pr_url, evidence);
    let key = format!("ci-{}", evidence.head_sha);
    let (feedback, _) = crate::agent_task_feedback::CookFeedbackStore::new(store.data_root())
        .submit(
            cook_id,
            &evidence.head_sha,
            CI_FEEDBACK_AUTHOR,
            CI_FEEDBACK_SOURCE,
            &text,
            &key,
        )?;
    Ok(Ok(
        json!({"idempotency_key": feedback.idempotency_key, "candidate_sha": feedback.candidate_sha}),
    ))
}

/// The feedback the next attempt receives for red required CI: every failing
/// check's name, URL and log excerpt.
pub(crate) fn ci_failure_feedback(pr_url: &str, evidence: &CookCiEvidence) -> String {
    let mut text = format!(
        "Required CI failed on {pr_url} at {}. Fix the failures below on the same branch; your next candidate updates this pull request.\n",
        evidence.head_sha
    );
    let failing = evidence
        .checks
        .iter()
        .filter(|check| check["state"].as_str().is_some_and(is_failure_state))
        .collect::<Vec<_>>();
    if failing.is_empty() {
        for line in &evidence.feedback {
            text.push_str(&format!("\n- {line}"));
        }
        return text;
    }
    for check in failing {
        text.push_str(&format!(
            "\n### {} ({})\n{}\n",
            check["name"].as_str().unwrap_or("unknown"),
            check["state"].as_str().unwrap_or("failure"),
            check["link"].as_str().unwrap_or("no check URL reported"),
        ));
        match check["log_excerpt"].as_str() {
            Some(excerpt) => text.push_str(&format!("```\n{excerpt}\n```\n")),
            None => text.push_str("(no log excerpt was readable)\n"),
        }
    }
    text
}

/// Re-poll an `awaiting_ci` receipt on a bounded cadence until it leaves
/// `awaiting_ci` or the budget is spent. A failed poll (transport error, head
/// moved mid-poll) is retried on the next tick rather than ending the wait.
/// Returns the last persisted receipt.
pub(crate) fn await_cook_ci(
    store: &CookRecipeStore,
    cook_id: &str,
    source: &dyn CookCiSource,
    cadence: CookCiPollCadence,
    sleep: &mut dyn FnMut(Duration),
) -> Result<Option<Value>> {
    let mut last = cook_ci_status_in(store, cook_id)?;
    for poll in 0..cadence.max_polls {
        if last
            .as_ref()
            .is_some_and(|receipt| receipt["status"] != AWAITING_CI_PHASE)
        {
            break;
        }
        if poll > 0 {
            sleep(cadence.interval);
        }
        match repoll_cook_ci_in(store, cook_id, source) {
            Ok(Some(receipt)) => last = Some(receipt),
            Ok(None) => return Ok(None),
            Err(error) => {
                homeboy_core::log_status!("agent-task", "Cook CI poll failed: {}", error);
            }
        }
    }
    Ok(last)
}

fn feedback_lines(receipt: &Value) -> Option<String> {
    let lines = receipt["evidence"]["feedback"]
        .as_array()
        .map(|lines| {
            lines
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("; ")
        })
        .unwrap_or_default();
    Some(lines).filter(|lines| !lines.is_empty())
}

/// The Cook outcome a settled CI receipt stands for, or `None` while CI is
/// still pending or handed back to the agent. Returns the status, the exit
/// code and a stop reason.
pub(crate) fn ci_outcome(
    receipt: &Value,
) -> Option<(CookStatus, CookDisposition, i32, Option<String>)> {
    let terminal = CookDisposition::Terminal;
    Some(match receipt["status"].as_str()? {
        AWAITING_CI_PHASE | CI_RETRYING_STATUS => return None,
        "completed" => (CookStatus::ReviewReady, terminal, 0, None),
        "ci_gate_failed" => (
            CookStatus::Gate(GateVerdict::GateFailed),
            terminal,
            1,
            Some(format!(
                "Required CI failed: {}{}",
                feedback_lines(receipt).unwrap_or_else(|| "no failing check reported".into()),
                receipt["retry_refusal"]
                    .as_str()
                    .map(|refusal| format!("; no further attempt: {refusal}"))
                    .unwrap_or_default()
            )),
        ),
        "ci_infrastructure" => (
            CookStatus::Failed,
            terminal,
            1,
            Some(format!(
                "Required CI was cancelled or timed out after {} re-run(s)",
                receipt["infrastructure_reruns"].as_u64().unwrap_or(0)
            )),
        ),
        "pr_closed" => (
            CookStatus::Blocked,
            terminal,
            1,
            Some(feedback_lines(receipt).unwrap_or_else(|| "PR was closed without merging".into())),
        ),
        other => (
            CookStatus::Failed,
            terminal,
            1,
            Some(format!("Unrecognized CI outcome `{other}`")),
        ),
    })
}

/// The commands that are legal next for a CI receipt, as `status` advertises
/// them. The driver polls `awaiting_ci` on its own, so watching is the only
/// action; a red receipt handed back to the agent is followed through its
/// successor attempt.
pub fn cook_ci_next_actions(receipt: &Value) -> Vec<String> {
    let quote = homeboy_core::error::posix_quote_arg;
    let cook_id = quote(receipt["cook_id"].as_str().unwrap_or_default());
    match receipt["status"].as_str().unwrap_or_default() {
        AWAITING_CI_PHASE => vec![format!("homeboy agent-task status {cook_id} --watch")],
        CI_RETRYING_STATUS => vec![format!(
            "homeboy agent-task status {} --watch",
            receipt["successor_run_id"]
                .as_str()
                .map(quote)
                .unwrap_or(cook_id)
        )],
        "ci_gate_failed" | "ci_infrastructure" => {
            vec![format!("homeboy agent-task recover {cook_id}")]
        }
        _ => Vec::new(),
    }
}

/// Why a CI receipt is where it is, for status and recovery surfaces.
pub fn cook_ci_reason(receipt: &Value) -> String {
    let pr = receipt["pr_url"].as_str().unwrap_or("the pull request");
    match receipt["status"].as_str().unwrap_or_default() {
        AWAITING_CI_PHASE => format!(
            "waiting for required checks on {pr}; the Cook driver polls them without an operator"
        ),
        CI_RETRYING_STATUS => format!(
            "required CI failed on {pr}; the failing checks were handed back to the agent as feedback for the next attempt{}",
            receipt["successor_run_id"]
                .as_str()
                .map(|run| format!(" ({run})"))
                .unwrap_or_default()
        ),
        "completed" => format!("required CI passed on {pr}; the pull request is ready for review"),
        _ => ci_outcome(receipt)
            .and_then(|outcome| outcome.3)
            .unwrap_or_else(|| format!("CI verification of {pr} stopped")),
    }
}

/// Dispatch of the next Cook attempt for red required CI. Returns the
/// successor run id. Production routes it through the recovery planner, which
/// turns the pending CI feedback into a retry on the published PR branch.
pub(crate) type CookCiRetryDispatch<'a> = dyn Fn(&str) -> Result<String> + 'a;

/// The production dispatch: the same recovery step `agent-task feedback`
/// queues for operator findings.
pub(crate) fn dispatch_ci_retry_through_recovery(cook_id: &str) -> Result<String> {
    let parameters = serde_json::from_value(json!({}))
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    let (report, code) = crate::recovery_action::execute(cook_id, parameters)?;
    let successor = report["run_id"].as_str().filter(|_| {
        code == 0 && matches!(report["step"]["kind"].as_str(), Some("retry" | "continue"))
    });
    successor.map(str::to_owned).ok_or_else(|| {
        Error::internal_unexpected(
            report["failure"]["message"]
                .as_str()
                .or_else(|| report["step"]["reason"].as_str())
                .unwrap_or("recovery did not dispatch a CI feedback attempt")
                .to_string(),
        )
    })
}

/// How the Cook driver waits on CI and hands red CI back to the agent.
pub(crate) struct CookCiWait<'a> {
    pub source: &'a dyn CookCiSource,
    pub cadence: CookCiPollCadence,
    pub sleep: &'a mut dyn FnMut(Duration),
    pub dispatch_retry: &'a CookCiRetryDispatch<'a>,
}

/// Drive an `awaiting_ci` Cook report to its CI outcome on a bounded cadence.
/// On a settled outcome the report becomes terminal, so the driver's normal
/// terminal path settles and announces it. Red CI within the attempt budget
/// dispatches the next attempt and leaves the report in flight; the newly
/// dispatched successor run id is returned so the driver can announce the
/// retry. Still pending: left unchanged.
pub(crate) fn settle_awaiting_ci(
    store: &CookRecipeStore,
    report: &mut super::AgentTaskCookReport,
    exit_code: &mut i32,
    wait: CookCiWait<'_>,
) -> Result<Option<String>> {
    if report.status != CookStatus::AwaitingCi {
        return Ok(None);
    }
    let CookCiWait {
        source,
        cadence,
        sleep,
        dispatch_retry,
    } = wait;
    let Some(mut receipt) = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
        .time("cook.wait_for_ci", || {
            await_cook_ci(store, &report.cook_id, source, cadence, sleep)
        })?
    else {
        return Ok(None);
    };
    let mut dispatched = None;
    if receipt["status"] == CI_RETRYING_STATUS {
        let successor = match receipt["successor_run_id"].as_str() {
            Some(successor) => Ok(successor.to_owned()),
            // The attempt's continuation is done once its PR is published;
            // the follow-up attempt owns what comes next.
            None => super::cook_recipe::hand_over_continuation_claim(&report.cook_id)
                .and_then(|()| dispatch_retry(&report.cook_id))
                .inspect(|successor| {
                    dispatched = Some(successor.clone());
                }),
        };
        match successor {
            Ok(successor) => {
                receipt["successor_run_id"] = json!(successor);
                save(store, &report.cook_id, &receipt)?;
                report.status = CookStatus::Queued;
                report.disposition = CookDisposition::InFlight;
                report.stop_reason = Some(format!(
                    "Required CI failed: {}; attempt {successor} was dispatched on the same PR branch with the failing checks as feedback",
                    feedback_lines(&receipt).unwrap_or_else(|| "no failing check reported".into())
                ));
                *exit_code = 75;
                return Ok(dispatched);
            }
            Err(error) => {
                receipt["status"] = json!("ci_gate_failed");
                receipt["retry_refusal"] = json!(error.message);
                save(store, &report.cook_id, &receipt)?;
            }
        }
    }
    if let Some((status, disposition, code, stop_reason)) = ci_outcome(&receipt) {
        report.status = status;
        report.disposition = disposition;
        report.stop_reason = stop_reason.or(report.stop_reason.take());
        *exit_code = code;
    }
    Ok(None)
}

pub(crate) fn save(store: &CookRecipeStore, cook_id: &str, value: &Value) -> Result<()> {
    let path = store.ci_path(cook_id);
    homeboy_engine_primitives::local_files::write_json_file(&path, value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_core::git::cook_ci::CookPrState;
    use std::cell::RefCell;

    /// Serves one scripted PR observation per poll; the last one repeats.
    struct Scripted(RefCell<Vec<(CookPrState, Vec<Value>)>>, RefCell<u32>);
    impl Scripted {
        fn new(steps: Vec<(CookPrState, Vec<Value>)>) -> Self {
            Self(RefCell::new(steps), RefCell::new(0))
        }
        fn current(&self) -> (CookPrState, Vec<Value>) {
            self.0.borrow()[0].clone()
        }
    }
    impl CookCiSource for Scripted {
        fn pull(&self, _: &str) -> Result<CookPrState> {
            Ok(self.current().0)
        }
        fn checks(&self, _: &str) -> Result<(String, Vec<Value>)> {
            let (pr, checks) = self.current();
            let mut steps = self.0.borrow_mut();
            if steps.len() > 1 {
                steps.remove(0);
            }
            Ok((pr.head_sha, checks))
        }
        fn rerun(&self, _: &str, checks: &[Value]) -> Result<()> {
            assert!(!checks.is_empty(), "only infrastructure checks are re-run");
            *self.1.borrow_mut() += 1;
            Ok(())
        }
    }
    fn open_pr() -> CookPrState {
        CookPrState {
            state: "open".into(),
            mergeable: Some(true),
            mergeable_state: "clean".into(),
            base_ref: "main".into(),
            head_sha: "head".into(),
            ..CookPrState::default()
        }
    }
    fn check(state: &str) -> Vec<Value> {
        vec![json!({"name":"ci", "state":state, "link":"https://ci/log"})]
    }
    fn awaiting_store() -> (tempfile::TempDir, CookRecipeStore) {
        let temp = tempfile::tempdir().unwrap();
        let store = CookRecipeStore::from_data_root(temp.path().to_path_buf());
        let path = store.ci_path("cook");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        save(
            &store,
            "cook",
            &json!({"cook_id":"cook", "pr_url":"https://github.com/o/r/pull/1", "status":"awaiting_ci"}),
        )
        .unwrap();
        (temp, store)
    }
    fn cadence(max_polls: u32) -> CookCiPollCadence {
        CookCiPollCadence {
            interval: Duration::from_secs(60),
            max_polls,
        }
    }

    #[test]
    fn awaiting_ci_repolls_until_checks_settle() {
        let (_temp, store) = awaiting_store();
        let source = Scripted::new(vec![
            (open_pr(), vec![]),
            (open_pr(), check("IN_PROGRESS")),
            (open_pr(), check("SUCCESS")),
        ]);
        let mut sleeps = 0;
        let receipt = await_cook_ci(&store, "cook", &source, cadence(10), &mut |_| sleeps += 1)
            .unwrap()
            .unwrap();
        assert_eq!(receipt["status"], "completed");
        assert_eq!(sleeps, 2, "first poll is immediate, then one per interval");
        assert_eq!(
            ci_outcome(&receipt).map(|o| (o.0, o.2)),
            Some((CookStatus::ReviewReady, 0))
        );
    }

    #[test]
    fn awaiting_ci_polling_is_bounded() {
        let (_temp, store) = awaiting_store();
        let source = Scripted::new(vec![(open_pr(), vec![])]);
        let mut sleeps = 0;
        let receipt = await_cook_ci(&store, "cook", &source, cadence(3), &mut |_| sleeps += 1)
            .unwrap()
            .unwrap();
        assert_eq!(receipt["status"], "awaiting_ci");
        assert_eq!(sleeps, 2);
        assert!(ci_outcome(&receipt).is_none());
    }

    #[test]
    fn awaiting_ci_conflict_merge_and_close_settle_the_receipt() {
        let conflicting = CookPrState {
            mergeable: Some(false),
            mergeable_state: "dirty".into(),
            ..open_pr()
        };
        let merged = CookPrState {
            state: "closed".into(),
            merged: true,
            ..open_pr()
        };
        let closed = CookPrState {
            state: "closed".into(),
            ..open_pr()
        };
        for (pr, receipt_status, cook_status) in [
            (
                conflicting,
                "ci_gate_failed",
                CookStatus::Gate(GateVerdict::GateFailed),
            ),
            (merged, "completed", CookStatus::ReviewReady),
            (closed, "pr_closed", CookStatus::Blocked),
        ] {
            let (_temp, store) = awaiting_store();
            let receipt = await_cook_ci(
                &store,
                "cook",
                &Scripted::new(vec![(pr, vec![])]),
                cadence(5),
                &mut |_| panic!("a settled PR needs no second poll"),
            )
            .unwrap()
            .unwrap();
            assert_eq!(receipt["status"], receipt_status);
            assert_eq!(ci_outcome(&receipt).unwrap().0, cook_status);
            let persisted = cook_ci_status_in(&store, "cook").unwrap().unwrap();
            assert_eq!(persisted["status"], receipt_status);
        }
    }

    #[test]
    fn cancelled_checks_rerun_without_settling_until_the_rerun_budget_is_spent() {
        let (_temp, store) = awaiting_store();
        let source = Scripted::new(vec![(open_pr(), check("CANCELLED"))]);
        let mut sleeps = 0;
        let receipt = await_cook_ci(&store, "cook", &source, cadence(10), &mut |_| sleeps += 1)
            .unwrap()
            .unwrap();
        assert_eq!(*source.1.borrow(), MAX_CI_INFRASTRUCTURE_RERUNS as u32);
        assert_eq!(receipt["status"], "ci_infrastructure");
        assert_eq!(
            receipt["infrastructure_reruns"],
            MAX_CI_INFRASTRUCTURE_RERUNS
        );
        assert_eq!(sleeps, MAX_CI_INFRASTRUCTURE_RERUNS as u32);
        assert_eq!(ci_outcome(&receipt).unwrap().0, CookStatus::Failed);
    }

    #[test]
    fn red_ci_without_a_recipe_stays_red_and_names_the_refusal() {
        let (_temp, store) = awaiting_store();
        let receipt = repoll_cook_ci_in(
            &store,
            "cook",
            &Scripted::new(vec![(open_pr(), check("FAILURE"))]),
        )
        .unwrap()
        .unwrap();
        assert_eq!(receipt["status"], "ci_gate_failed");
        assert!(receipt["retry_refusal"]
            .as_str()
            .unwrap()
            .contains("recipe is unreadable"));
        assert_eq!(
            cook_ci_next_actions(&receipt),
            ["homeboy agent-task recover cook"]
        );
    }

    #[test]
    fn ci_feedback_names_each_failing_check_with_its_url_and_log_excerpt() {
        let evidence = CookCiEvidence {
            status: "ci_gate_failed".into(),
            head_sha: "abc123".into(),
            checks: vec![
                json!({"name":"cargo test", "state":"FAILURE", "link":"https://ci/1", "log_excerpt":"test foo ... FAILED"}),
                json!({"name":"lint", "state":"SUCCESS", "link":"https://ci/2"}),
            ],
            feedback: vec!["cargo test: https://ci/1".into()],
        };
        let text = ci_failure_feedback("https://github.com/o/r/pull/1", &evidence);
        assert!(text.contains("abc123"));
        assert!(text.contains("### cargo test (FAILURE)\nhttps://ci/1"));
        assert!(text.contains("test foo ... FAILED"));
        assert!(!text.contains("lint"));
        let awaiting = json!({"cook_id":"cook", "status":"awaiting_ci"});
        assert_eq!(
            cook_ci_next_actions(&awaiting),
            ["homeboy agent-task status cook --watch"]
        );
        let retrying =
            json!({"cook_id":"cook", "status":"ci_retrying", "successor_run_id":"run-2"});
        assert_eq!(
            cook_ci_next_actions(&retrying),
            ["homeboy agent-task status run-2 --watch"]
        );
        assert!(cook_ci_next_actions(&json!({"cook_id":"cook", "status":"completed"})).is_empty());
    }
}
