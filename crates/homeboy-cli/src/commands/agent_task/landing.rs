//! `agent-task ship`: land one or more published Cook PRs. Unknown failures are never assumed flaky.
use super::CmdResult;
#[path = "landing_behind.rs"]
mod behind;
#[path = "landing_observations.rs"]
mod observations;
#[path = "landing_repair.rs"]
mod repair;
#[path = "landing_work.rs"]
pub(crate) mod work;
use behind::BehindLanding;
use clap::Args;
use homeboy::agents::agent_task_lifecycle::{CookRunPhase, CookRunState};
use homeboy::agents::agent_task_service::CookDeliveryRecord;
use homeboy::core::observation::{ActiveObservation, NewRunRecordBuilder, RunStatus};
use homeboy::core::{Error, Result};
use homeboy_core::git::{is_base_modified_race, GhClient};
use homeboy_engine_primitives::phase_timing::{PhaseGuard, PhaseTimer};
use observations::{base_check_passed, observation_failures};
use repair::{repair, Repair};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

const MAX_RERUNS: usize = 1;
const MAX_REPAIRS: usize = 2;
const TIMEOUT_SECONDS: u64 = 3600;
const POLL_SECONDS: u64 = 30;

#[derive(Args, Debug)]
pub struct ShipArgs {
    /// Published children as a PR URL, or COOK_ID=PR_URL to pin the Cook (repeatable).
    /// A bare URL binds to the newest Cook that published to that PR.
    #[arg(
        long = "child",
        required_unless_present = "batch",
        conflicts_with = "batch"
    )]
    pub children: Vec<String>,
    /// Use the published children of a fanout cook-batch instance.
    #[arg(long, value_name = "WORKFLOW_INSTANCE")]
    pub batch: Option<String>,
    /// Merge only the first unmerged child, in input order.
    #[arg(long)]
    pub ordered: bool,
    /// Continue an ordered queue past blocked children (still exits nonzero).
    #[arg(long, requires = "ordered")]
    pub skip_blocked: bool,
    /// Merge strategy: squash, merge, or rebase.
    #[arg(long, default_value = "squash", value_parser = ["squash", "merge", "rebase"])]
    pub method: String,
    /// Permit bypassing repository protection with an administrator merge.
    #[arg(long)]
    pub admin: bool,
    /// Additional check names that must exist and succeed (repeatable).
    #[arg(long = "required-check")]
    pub required_checks: Vec<String>,
    /// Full operator commit SHA explicitly trusted in addition to base merges (repeatable).
    #[arg(long = "allow-operator-commit")]
    pub allowed_operator_commits: Vec<String>,
    /// Failed-workflow reruns per child when failures are proven flakes.
    #[arg(long, default_value_t = MAX_RERUNS)]
    pub max_reruns: usize,
    /// Base-branch updates per child (default: 1, or the child count with --ordered).
    #[arg(long)]
    pub max_updates: Option<usize>,
    /// Repair requests per child routed back to its Cook before blocking.
    #[arg(long, default_value_t = MAX_REPAIRS)]
    pub max_repairs: usize,
    /// Overall observation bound. Unfinished children get explicit reasons.
    #[arg(long, default_value_t = TIMEOUT_SECONDS)]
    pub timeout_seconds: u64,
    /// Seconds between observations of unfinished children.
    #[arg(long, default_value_t = POLL_SECONDS)]
    pub poll_seconds: u64,
}

impl ShipArgs {
    fn single_publication() -> Self {
        Self {
            children: Vec::new(),
            batch: None,
            ordered: false,
            skip_blocked: false,
            method: "squash".into(),
            admin: false,
            required_checks: Vec::new(),
            allowed_operator_commits: Vec::new(),
            max_reruns: MAX_RERUNS,
            max_updates: None,
            max_repairs: MAX_REPAIRS,
            timeout_seconds: TIMEOUT_SECONDS,
            poll_seconds: POLL_SECONDS,
        }
    }
}

fn invalid_child(message: &str) -> Error {
    Error::validation_invalid_argument("--child", message, None, None)
}

fn gh(args: &[&str]) -> Result<String> {
    let args = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
    homeboy_core::git::GhClient::for_host("github.com").run(&args)
}
/// Whether a failure should wait for another observation instead of blocking.
fn is_transient(error: &Error) -> bool {
    error.retryable == Some(true)
}
fn gh_json(args: &[&str]) -> Result<Value> {
    serde_json::from_str(&gh(args)?).map_err(|e| Error::internal_unexpected(e.to_string()))
}

struct Child {
    cook: String,
    ship_intent: Option<String>,
    url: String,
    repo: String,
    run: String,
    events: Vec<Value>,
    /// Events before this index count toward budgets but cannot authorize a rebind.
    bound_at: usize,
    /// Set only for real blocks; a blocked child is never observed again.
    reason: Option<String>,
    merged: bool,
    /// The last observed unfinished state and its reason.
    observed: (&'static str, String),
    timed_out: bool,
    wait_phase: Option<(&'static str, PhaseGuard<'static>)>,
    /// Hands repair feedback to the Cook's continuation admission.
    queue_feedback: fn(&repair::FeedbackRequest<'_>) -> Result<()>,
}
impl Child {
    fn set_wait_phase(&mut self, phase: &'static str) {
        if self
            .wait_phase
            .as_ref()
            .is_none_or(|(current, _)| *current != phase)
        {
            self.wait_phase = Some((phase, PhaseTimer::current().into_wall_guard(phase)));
        }
    }

    fn wait_for(&mut self, phase: &'static str, detail: Value) -> Result<()> {
        self.set_wait_phase(phase);
        self.record("waiting", detail)
    }

    fn count(&self, action: &str) -> usize {
        self.taken(action).len()
    }
    /// The recorded `action` events, without those later marked `unconfirmed`.
    fn taken(&self, action: &str) -> Vec<&Value> {
        let mut taken = Vec::new();
        for event in &self.events {
            if event["action"] == action {
                taken.push(event);
            } else if event["action"] == "unconfirmed" && event["detail"]["action"] == action {
                taken.pop();
            }
        }
        taken
    }
    /// Record an action, then write it to GitHub. A retryable failure marks
    /// the action `unconfirmed`: it spends no budget, and the next poll
    /// decides again from the PR's state.
    fn perform(
        &mut self,
        action: &str,
        detail: Value,
        write: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<()> {
        self.wait_phase = None;
        self.record(action, detail)?;
        let result = PhaseTimer::current().time(action, || write(self));
        if result.is_ok() {
            match action {
                "merge" => self.set_wait_phase("verify_merge"),
                "rerun" => self.set_wait_phase("wait_for_rerun"),
                "update" => self.set_wait_phase("wait_for_updated_head"),
                _ => {}
            }
        }
        if let Some(error) = result.as_ref().err().filter(|e| is_transient(e)) {
            self.record(
                "unconfirmed",
                json!({"action": action, "reason": error.message}),
            )?;
        }
        result
    }
    /// Attempts to give the PR a new head: ship's base updates and repair
    /// retries that ended without publishing. Both spend `--max-updates`.
    fn updates_spent(&self) -> usize {
        self.count("update") + self.count("retry_failed")
    }
    /// Whether the last base update already tried to fix the failing check
    /// `name`, and `sha` is a head published since. An `unconfirmed` update
    /// counts here: the new head shows that it landed.
    fn failed_before_update(&self, name: &str, sha: &str) -> bool {
        self.events
            .iter()
            .rfind(|e| e["action"] == "update")
            .is_some_and(|e| {
                e["detail"]["sha"] != sha
                    && e["detail"]["checks"]
                        .as_array()
                        .is_some_and(|checks| checks.iter().any(|check| check == name))
            })
    }
    /// The last published run before the current chain of unpublished retries.
    fn prior_publication(&self) -> Result<String> {
        let mut run = self.run.as_str();
        for event in self.events.iter().rev() {
            if event["action"] != "rebound" || event["detail"]["new_run"] != run {
                continue;
            }
            let Some(previous) = event["detail"]["old_run"].as_str() else {
                break;
            };
            let record = homeboy::agents::agent_task_lifecycle::exact_record(previous)?;
            let summary = homeboy::agents::agent_task_service::cook_summary_for_run(previous);
            if summary.is_some_and(|summary| summary.pr_url.is_some())
                || !self.events.iter().any(|entry| {
                    entry["action"] == "rebound" && entry["detail"]["new_run"] == previous
                })
            {
                return publication_sha(record.cook_delivery());
            }
            run = previous;
        }
        Err(Error::internal_unexpected(
            "repair retry has no prior Cook publication",
        ))
    }
    /// Append a durable event. A wait identical to the last event is the same
    /// wait seen by another poll, so it is not recorded again.
    fn record(&mut self, action: &str, detail: Value) -> Result<()> {
        let mut event = json!({"action": action, "pr": self.url, "detail": detail});
        if let Some(intent) = &self.ship_intent {
            event["ship_intent"] = json!(intent);
        }
        if action == "waiting" && self.events.last() == Some(&event) {
            return Ok(());
        }
        let store =
            homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
        homeboy::agents::agent_task_lifecycle::record_cook_landing_event_in_store(
            &store,
            &self.run,
            event.clone(),
        )?;
        self.observed = observed_state(&event);
        self.events.push(event);
        Ok(())
    }
    fn rebind(&mut self, run: String) -> Result<()> {
        if run == self.run {
            return Ok(());
        }
        if !self.events[self.bound_at..]
            .iter()
            .any(|event| event["action"] == "repair")
        {
            return Err(Error::internal_unexpected(
                "Cook candidate run changed; restart landing to bind the new publication",
            ));
        }
        let old_run = std::mem::replace(&mut self.run, run);
        if let Err(error) = self.record("rebound", json!({"old_run": old_run, "new_run": self.run}))
        {
            self.run = old_run;
            return Err(error);
        }
        self.bound_at = self.events.len();
        Ok(())
    }

    fn state(&self) -> (&str, Option<&str>) {
        if self.merged {
            ("merged", None)
        } else if let Some(reason) = &self.reason {
            ("blocked", Some(reason))
        } else {
            (self.observed.0, Some(&self.observed.1))
        }
    }
}

const AWAITING_COOK_PUBLICATION: &str = "awaiting Cook publication for the PR head";

/// The unfinished state an action leaves a child in: a requested repair is
/// `repair_requested` until its Cook updates the PR; anything else waits on
/// GitHub (checks, a rerun, a base update or a merge).
fn observed_state(event: &Value) -> (&'static str, String) {
    let detail = &event["detail"];
    let action = event["action"].as_str().unwrap_or_default();
    match action {
        "repair" => (
            "repair_requested",
            detail["feedback"]
                .as_str()
                .unwrap_or("Cook repair requested")
                .into(),
        ),
        _ => match detail["reason"].as_str() {
            Some(reason @ ("Cook repair already queued" | AWAITING_COOK_PUBLICATION)) => {
                ("repair_requested", reason.into())
            }
            Some(reason) => ("waiting", reason.into()),
            None => ("waiting", format!("awaiting the result of `{action}`")),
        },
    }
}

/// The child whose turn it is in an ordered queue.
fn queue_front(children: &[Child]) -> Option<usize> {
    children
        .iter()
        .position(|c| !c.merged && c.reason.is_none())
}

pub(crate) fn land(args: ShipArgs) -> CmdResult<Value> {
    land_with(args, std::thread::sleep)
}

/// Land with `wait` holding ship between two observations of GitHub.
fn land_with(args: ShipArgs, wait: impl FnMut(Duration)) -> CmdResult<Value> {
    let observation = ActiveObservation::start_best_effort(
        NewRunRecordBuilder::new("ship")
            .command("homeboy agent-task ship")
            .current_homeboy_version()
            .build(),
    );
    let result = land_children(args, wait);
    if let Some(observation) = observation {
        observation.finish(
            match &result {
                Ok((_, 0)) => RunStatus::Pass,
                Ok(_) => RunStatus::Fail,
                Err(_) => RunStatus::Error,
            },
            None,
        );
    }
    result
}

fn land_children(args: ShipArgs, mut wait: impl FnMut(Duration)) -> CmdResult<Value> {
    let inputs = match &args.batch {
        Some(instance) => {
            let client = homeboy::core::daemon::LocalControllerJobClient::connect()?;
            super::cook_batch::ship_children(&client.workflow(instance)?)?
        }
        None => args.children.clone(),
    };
    let mut children = Vec::new();
    // Validate all identities before performing any remote mutations.
    for (cook, url, repo) in parse_children(&inputs)? {
        let cook = match cook {
            Some(cook) => cook.to_string(),
            None => homeboy::agents::agent_task_service::resolve_published_cook_id(url)?
                .ok_or_else(|| invalid_child("no recorded Cook publication for this PR"))?,
        };
        let selection = homeboy::agents::agent_task_service::select_cook_candidate(&cook)?;
        if selection.incomplete
            || selection.run_id.is_empty()
            || selection.selected_candidate_sha.is_none()
        {
            return Err(invalid_child("child has no unique Cook candidate"));
        }
        let events = landing_history(&selection.run_id, url)?;
        let observed = events
            .last()
            .map(observed_state)
            .unwrap_or_else(|| ("waiting", "not observed during this invocation".to_string()));
        let bound_at = events
            .iter()
            .rposition(|event| {
                event["action"] == "rebound" && event["detail"]["new_run"] == selection.run_id
            })
            .map_or(0, |index| index + 1);
        children.push(Child {
            observed,
            timed_out: false,
            cook,
            ship_intent: None,
            url: url.into(),
            repo,
            run: selection.run_id,
            bound_at,
            events,
            reason: None,
            merged: false,
            wait_phase: None,
            queue_feedback: repair::queue_feedback,
        });
    }
    let max_updates = args
        .max_updates
        .unwrap_or(if args.ordered { children.len() } else { 1 });
    let deadline = Instant::now() + Duration::from_secs(args.timeout_seconds);
    let mut announced = vec![None; children.len()];
    'poll: loop {
        // Fix the rank for this whole sweep. Once that PR merges, give every
        // remaining child a chance to observe the new base before promoting
        // another child on the next sweep.
        let first = queue_front(&children);
        for (index, child) in children.iter_mut().enumerate() {
            if Instant::now() >= deadline {
                break;
            }
            if child.merged || child.reason.is_some() {
                continue;
            }
            let may_merge = !args.ordered || first == Some(index);
            if let Err(error) = advance(child, &args, may_merge, max_updates) {
                child.wait_phase = None;
                child.record("blocked", json!({"reason": error.message}))?;
                child.reason = Some(error.message);
                if args.ordered && !args.skip_blocked {
                    break 'poll;
                }
            }
            let (state, reason) = child.state();
            let waiting = match state {
                "waiting" => Some(("waiting", reason.unwrap_or_default().to_string())),
                // Announce a repair once, not again when its Cook starts running.
                "repair_requested" => Some(("repair_requested", child.count("repair").to_string())),
                _ => None,
            };
            if waiting != announced[index] {
                if waiting.is_some() {
                    let reason = reason
                        .and_then(|reason| reason.lines().next())
                        .unwrap_or_default();
                    eprintln!("ship: {} waiting: {reason}", child.url);
                }
                announced[index] = waiting;
            }
        }
        if children.iter().all(|c| c.merged || c.reason.is_some()) {
            break;
        }
        if Instant::now() >= deadline {
            // A deadline is not a block: each child keeps its observed state.
            for child in children
                .iter_mut()
                .filter(|c| !c.merged && c.reason.is_none())
            {
                child.timed_out = true;
            }
            break;
        }
        // The first child was read back as merged, or was skipped as blocked, so
        // the next child's turn starts now, with its own fresh reads. A merge
        // that was only requested leaves the queue as it was and waits below.
        if args.ordered && queue_front(&children) != first {
            continue;
        }
        wait(
            Duration::from_secs(args.poll_seconds.max(1))
                .min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    let mut ledger: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for child in &children {
        for event in child.events.iter().filter(|e| e["action"] == "flake") {
            if let Some(test) = event["detail"]["test"].as_str() {
                ledger
                    .entry(test.into())
                    .or_default()
                    .insert(child.url.clone());
                *counts.entry(test.into()).or_default() += 1;
            }
        }
    }
    let flakes = ledger
        .into_iter()
        .map(|(test, prs)| json!({"count": counts[&test], "test": test, "prs": prs}))
        .collect::<Vec<_>>();
    let merged = children.iter().all(|c| c.merged);
    Ok((batch_result(&children, flakes), if merged { 0 } else { 1 }))
}

/// Rebinding writes the new events to the retry's record. Follow that chain
/// when resuming so the original request (and its head) is still in scope.
fn landing_history(run: &str, url: &str) -> Result<Vec<Value>> {
    let mut runs = BTreeSet::new();
    let mut history = Vec::new();
    let mut run = run.to_string();
    while runs.insert(run.clone()) {
        let record = homeboy::agents::agent_task_lifecycle::exact_record(&run)?;
        let events = record
            .landing_events()
            .iter()
            .map(|entry| &entry.event)
            .filter(|event| event["pr"] == url);
        let previous = events
            .clone()
            .rfind(|event| {
                event["action"] == "rebound" && event["detail"]["new_run"] == run.as_str()
            })
            .and_then(|event| event["detail"]["old_run"].as_str());
        history.extend(events.rev().cloned());
        match previous {
            Some(previous) => run = previous.into(),
            None => break,
        }
    }
    history.reverse();
    Ok(history)
}

fn parse_children(inputs: &[String]) -> Result<Vec<(Option<&str>, &str, String)>> {
    let mut seen = BTreeSet::new();
    let mut children = Vec::new();
    for input in inputs {
        let (cook, url) = match input.split_once('=') {
            Some((cook, url)) => (Some(cook), url),
            None => (None, input.as_str()),
        };
        let path = url
            .strip_prefix("https://github.com/")
            .unwrap_or_default()
            .split('/')
            .collect::<Vec<_>>();
        if cook.is_some_and(|cook| cook.trim().is_empty())
            || path.len() != 4
            || path[0].is_empty()
            || path[1].is_empty()
            || path[2] != "pull"
            || path[3].parse::<u64>().ok().filter(|n| *n > 0).is_none()
        {
            return Err(invalid_child("expected a unique GitHub PR URL"));
        }
        let number = path[3].parse::<u64>().expect("validated PR number");
        if !seen.insert(format!(
            "{}/{}/{number}",
            path[0].to_ascii_lowercase(),
            path[1].to_ascii_lowercase()
        )) {
            return Err(invalid_child("expected a unique GitHub PR URL"));
        }
        children.push((cook, url, format!("{}/{}", path[0], path[1])));
    }
    Ok(children)
}

fn batch_result(children: &[Child], flakes: Vec<Value>) -> Value {
    let merged = children.iter().all(|c| c.merged);
    // A nonzero exit names its cause through the generic `failure.summary`.
    let failure = (!merged).then(|| {
        let blocked = children
            .iter()
            .filter(|c| !c.merged)
            .map(|c| {
                let (state, reason) = c.state();
                format!("{}: {state}: {}", c.url, reason.unwrap_or_default())
            })
            .collect::<Vec<_>>();
        json!({"summary": format!("{} of {} children not merged; {}", blocked.len(), children.len(), blocked.join("; "))})
    });
    json!({"schema": "homeboy/ship/v1", "complete": merged, "all_merged": merged,
        "children": children.iter().map(|c| {
            let (state, reason) = c.state();
            json!({"cook_id": c.cook, "pr": c.url, "merged": c.merged, "state": state,
                "operator_reason": reason, "timed_out": c.timed_out, "events": c.events})
        }).collect::<Vec<_>>(),
        "flake_ledger": flakes, "failure": failure})
}

/// Observe the PR once and take its next step. An error is a real block; a
/// transient failure is a wait that the next poll retries.
fn advance(child: &mut Child, args: &ShipArgs, may_merge: bool, max_updates: usize) -> Result<()> {
    match step(child, args, may_merge, max_updates) {
        Err(error) if is_transient(&error) => {
            child.wait_for("wait_for_forge", json!({"reason": error.message}))
        }
        result => result,
    }
}

fn step(child: &mut Child, args: &ShipArgs, may_merge: bool, max_updates: usize) -> Result<()> {
    let pr = gh_json(&[
        "pr",
        "view",
        &child.url,
        "--json",
        "state,isDraft,headRefName,headRefOid,baseRefName,baseRefOid,mergeStateStatus,statusCheckRollup",
    ])?;
    if pr["state"] == "MERGED" {
        child.record("merged", json!({}))?;
        child.wait_phase = None;
        child.merged = true;
        return Ok(());
    }
    if pr["state"] != "OPEN" {
        return Err(Error::internal_unexpected("PR is closed without merging"));
    }
    let sha = pr["headRefOid"]
        .as_str()
        .ok_or_else(|| Error::internal_unexpected("PR has no head SHA"))?;
    if child.ship_intent.is_none() {
        let selected = homeboy::agents::agent_task_service::select_cook_candidate(&child.cook)?;
        if selected.incomplete || selected.run_id.is_empty() {
            return child.wait_for(
                "wait_for_cook_candidate",
                json!({"reason": "Cook has no unique completed candidate"}),
            );
        }
        child.rebind(selected.run_id)?;
    }
    let record = homeboy::agents::agent_task_lifecycle::exact_record(&child.run)?;
    let queued = record
        .landing_events()
        .iter()
        .rev()
        .map(|entry| &entry.event)
        .find(|event| event["pr"] == child.url && event["action"] == "repair")
        .map(|event| &event["detail"]);
    if let Some(queued) = queued {
        if repair::wait_if_outstanding(child, queued, sha)? {
            return Ok(());
        }
    }
    let unpublished = match repair::retry_publication(child)? {
        repair::RetryPublication::Awaiting => {
            return child.wait_for(
                "wait_for_cook_publication",
                json!({"reason": AWAITING_COOK_PUBLICATION, "sha": sha}),
            );
        }
        repair::RetryPublication::Unpublished(why) => Some(why),
        repair::RetryPublication::NotPending => None,
    };
    let retry_same_head = unpublished
        .as_deref()
        .filter(|_| repair::requested_head(child).is_none_or(|requested| requested == sha));
    // A repair retry's own SHA exists only in its workspace until it publishes.
    let pushed = pushed_publication_sha(record.cook_delivery());
    if unpublished.is_none() && pushed != Some(sha) {
        let state = CookRunState::of(&record);
        // Provider execution can finish before its live controller publishes.
        if state.is_provisional() || (state.phase == CookRunPhase::Succeeded && state.live_owner) {
            return child.wait_for(
                "wait_for_cook_publication",
                json!({"reason": AWAITING_COOK_PUBLICATION, "sha": sha}),
            );
        }
    }
    let publication = if unpublished.is_some() {
        child.prior_publication()?
    } else {
        publication_sha(record.cook_delivery())?
    };
    if pr["mergeStateStatus"] == "UNKNOWN" {
        return child.wait_for(
            "wait_for_mergeability",
            json!({"reason": "awaiting mergeability", "sha": sha}),
        );
    }
    let (base, behind) = compare_base(&child.repo, &pr, sha)?;
    let base = base.as_str();
    validate_head(
        &child.repo,
        &publication,
        sha,
        base,
        &args.allowed_operator_commits,
    )?;
    if pr["mergeStateStatus"] == "DIRTY" {
        if let Some(why) = retry_same_head {
            return repair::retry_unpublished(child, args, sha, max_updates, why);
        }
        return repair(child, args, sha, Repair::conflicts("Landing found merge conflicts. Rebase onto the PR base, repair conflicts, rerun gates and update this same PR."));
    }
    let mut checks = pr["statusCheckRollup"]
        .as_array()
        .map(|rollup| homeboy_core::git::latest_checks(rollup))
        .ok_or_else(|| Error::internal_unexpected("missing check rollup"))?;
    let listed_pending = checks.iter().any(pending);
    // Once the rollup settles, consult the base policy: a required job might
    // not have been listed yet, even if there are no unfinished workflow runs.
    let policy = if listed_pending || checks.is_empty() {
        None
    } else {
        pr["baseRefName"].as_str().and_then(|branch| {
            GhClient::for_url(&child.url)
                .and_then(|client| client.branch_check_policy(branch))
                .ok()
        })
    };
    let mut required_checks = args.required_checks.clone();
    if let Some(policy) = &policy {
        required_checks.extend(
            policy
                .required_checks
                .iter()
                .filter(|name| !args.required_checks.contains(name))
                .cloned(),
        );
    }
    // GitHub lists a job with `needs:` only once the jobs before it finish, so
    // finished checks can belong to a workflow that has more jobs to come. Ask
    // for its runs only when the listed checks alone would let ship act.
    let listed_checks_decide = if listed_pending {
        false
    } else if checks.iter().all(green) {
        may_merge && checks_green(&checks, &required_checks)
    } else {
        behind || missing_checks(&checks, &required_checks).is_empty()
    };
    if listed_checks_decide {
        checks.extend(unfinished_runs(&child.repo, sha)?);
    }
    if let Some(why) = retry_same_head {
        if !checks_green(&checks, &required_checks) {
            return repair::retry_unpublished(child, args, sha, max_updates, why);
        }
    }
    // The base may hold the fix for a failed check, so a behind head gets one
    // update per failing check. A check that fails again after it is repaired
    // like one on an up-to-date head: the repair attempt starts from the live
    // PR head, so it keeps the base merge however far the base moved since.
    // If the same failure still needs a repair that was not delivered, report
    // that blocker rather than requesting an update for it.
    let to_repair = checks
        .iter()
        .filter(|c| {
            !green(c)
                && (!behind
                    || child.failed_before_update(check_name(c), sha)
                    || queued.is_some_and(|queued| {
                        repair::matches_request(queued, &Repair::check_key(c), sha)
                    }))
        })
        .collect::<Vec<_>>();
    // Replacing a head restarts its CI, so a behind head is left alone (`None`)
    // until its checks finish, and while a green one waits for its turn; the
    // waits below name the reason. A green head whose turn it is may merge
    // behind its base only when protection allows it, the merge is clean and
    // the base touched none of its files.
    let decision = if !behind || checks.iter().any(pending) {
        None
    } else if !checks.iter().all(green) {
        to_repair
            .is_empty()
            .then(|| BehindLanding::Update("a check failed and the head is behind its base".into()))
    } else if may_merge && checks_green(&checks, &required_checks) {
        // GitHub reports BEHIND only when policy requires an up-to-date head.
        let strict = pr["mergeStateStatus"] == "BEHIND"
            || policy.is_none_or(|policy| policy.requires_up_to_date);
        Some(behind::decide(strict, || {
            behind::merge_evidence(&child.repo, base, sha)
        }))
    } else {
        None
    };
    if decision == Some(BehindLanding::Repair) {
        return repair(child, args, sha, Repair::conflicts("Landing found merge conflicts with the moved base. Rebase onto the PR base, repair conflicts, rerun gates and update this same PR."));
    }
    if let Some(BehindLanding::Update(reason)) = decision {
        if child
            .taken("update")
            .iter()
            .any(|event| event["detail"]["sha"] == sha && event["detail"]["base"] == base)
        {
            return child.wait_for(
                "wait_for_updated_head",
                json!({"reason": "base update requested; awaiting new head", "sha": sha}),
            );
        }
        if child.updates_spent() >= max_updates {
            return Err(Error::internal_unexpected(format!(
                "stale_base: head {sha} is behind base {base} and the base update budget is exhausted"
            )));
        }
        return child.perform(
            "update",
            json!({"sha": sha, "base": base, "reason": reason,
                "checks": sorted_names(checks.iter().filter(|c| !green(c)))}),
            |child| gh(&["pr", "update-branch", &child.url]).map(drop),
        );
    }
    if checks.is_empty() || checks.iter().any(pending) {
        let names = sorted_names(checks.iter().filter(|c| pending(c)));
        let reason = if checks.is_empty() {
            "required check rollup empty".to_string()
        } else {
            format!("checks pending: {}", names.join(", "))
        };
        let phase = match child.wait_phase.as_ref() {
            Some(("wait_for_rerun", _)) => "wait_for_rerun",
            _ => "wait_for_checks",
        };
        return child.wait_for(
            phase,
            json!({"reason": reason, "checks": names, "sha": sha}),
        );
    }
    let missing = missing_checks(&checks, &required_checks).join(", ");
    if !missing.is_empty() {
        return child.wait_for(
            "wait_for_checks",
            json!({"reason": format!("required check missing: {missing}"), "check": missing, "sha": sha}),
        );
    }
    if checks.iter().all(green) {
        if !may_merge {
            return child.wait_for("wait_for_ordered_queue", json!({"reason": "checks green; awaiting earlier children in the ordered queue", "sha": sha}));
        }
        if pr["isDraft"] == true {
            child.perform("ready", json!({"sha": sha}), |child| {
                gh(&["pr", "ready", &child.url]).map(drop)
            })?;
        }
        child.perform(
            "merge",
            json!({"sha": sha, "method": args.method, "admin": args.admin, "behind_base": behind.then_some(base)}),
            |child| {
                let method = format!("--{}", args.method);
                let mut flags = vec![
                    "pr",
                    "merge",
                    &child.url,
                    &method,
                    "--match-head-commit",
                    sha,
                ];
                if args.admin {
                    flags.push("--admin");
                }
                gh(&flags).map(drop).map_err(|error| {
                    // Reobserve the live base before choosing whether to merge or update.
                    if is_base_modified_race(&error.message) {
                        error.with_retryable(true)
                    } else {
                        error
                    }
                })
            },
        )?;
        // `gh --delete-branch` also deletes the local branch and fails when a
        // worktree holds it, after the merge already happened. Delete only the
        // remote head; the next poll reads the merged state from GitHub.
        if let Some(branch) = pr["headRefName"].as_str() {
            let _ = gh(&[
                "api",
                "-X",
                "DELETE",
                &format!("repos/{}/git/refs/heads/{branch}", child.repo),
            ]);
        }
        return Ok(());
    }
    // `pr view files` is capped; use the complete diff path list for ownership.
    let changed_paths = gh(&["pr", "diff", &child.url, "--name-only"])?;
    let changed = changed_paths.lines().collect::<BTreeSet<_>>();
    let endpoint = format!("repos/{}/commits/{sha}/check-runs?per_page=100", child.repo);
    let runs = gh_json(&["api", &endpoint])?;
    let base_branch = pr["baseRefName"]
        .as_str()
        .ok_or_else(|| Error::internal_unexpected("PR has no base branch"))?;
    let base = gh_json(&["api", &base_check_runs_endpoint(&child.repo, base_branch)])?;
    let mut failures = Vec::new();
    for check in to_repair {
        let run = runs["check_runs"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| is_run_of(r, check));
        let check_repair = |lead: &str| Repair::check(&child.repo, check, run, lead);
        let Some(run) = run else {
            let repair_request = check_repair("Landing check failed. Diagnose and repair it.")?;
            return repair(child, args, sha, repair_request);
        };
        if !base_check_passed(&base, check_name(check)) {
            let repair_request = check_repair(&format!(
                "Landing check failed and has no successful baseline on {base_branch}."
            ))?;
            return repair(child, args, sha, repair_request);
        }
        let run_id = run["details_url"]
            .as_str()
            .and_then(|u| u.split("/actions/runs/").nth(1))
            .and_then(|s| s.split('/').next())
            .filter(|s| s.parse::<u64>().is_ok());
        let Some(run_id) = run_id else {
            let repair_request =
                check_repair("Failed check cannot be rerun automatically; diagnose and repair.")?;
            return repair(child, args, sha, repair_request);
        };
        let evidence = observation_failures(&child.repo, run_id, sha, check_name(check), &changed);
        match evidence {
            Ok(tests) if !tests.is_empty() => {
                failures.extend(tests.into_iter().map(|test| (test, run_id.to_string())));
            }
            Err(error) if is_transient(&error) => return Err(error),
            other => {
                let repair_request = check_repair(&format!(
                    "Landing failed check lacks untouched-test evidence: {other:?}."
                ))?;
                return repair(child, args, sha, repair_request);
            }
        }
    }
    // A failed run is acted on once per observed check set, not once per poll.
    let fingerprint = serde_json::to_string(&checks).unwrap_or_default();
    if child
        .taken("rerun")
        .into_iter()
        .chain(child.taken("flake"))
        .any(|e| e["detail"]["fingerprint"] == fingerprint)
    {
        let names = sorted_names(checks.iter().filter(|c| !green(c)));
        let reason = format!(
            "check set already acted on; awaiting new results: {}",
            names.join(", ")
        );
        return child.wait_for(
            "wait_for_rerun",
            json!({"reason": reason, "checks": names, "sha": sha}),
        );
    }
    let failures = failures.into_iter().collect::<BTreeSet<_>>();
    let may_rerun = child.count("rerun") < args.max_reruns;
    if may_rerun {
        let runs = failures.iter().map(|(_, run)| run).collect::<BTreeSet<_>>();
        child.perform(
            "rerun",
            json!({"sha": sha, "fingerprint": fingerprint}),
            |child| {
                runs.into_iter().try_for_each(|run| {
                    gh(&["run", "rerun", run, "--failed", "--repo", &child.repo]).map(drop)
                })
            },
        )?;
    }
    // Recorded after the rerun, so a rerun GitHub never confirmed leaves this
    // check set open for the next poll.
    for (test, _) in &failures {
        child.record(
            "flake",
            json!({"test": test, "sha": sha, "fingerprint": fingerprint}),
        )?;
    }
    if !may_rerun {
        let tests = failures
            .into_iter()
            .map(|(test, _)| test)
            .collect::<Vec<_>>()
            .join(", ");
        let repair_request = Repair {
            key: format!("flake_budget:{tests}"),
            feedback: format!("Landing flake retry budget exhausted. Diagnose recurring failures and update this PR.\n\nRecurring failures: {tests}"),
        };
        return repair(child, args, sha, repair_request);
    }
    Ok(())
}

fn compare_base(repo: &str, pr: &Value, head: &str) -> Result<(String, bool)> {
    let branch = pr["baseRefName"]
        .as_str()
        .ok_or_else(|| Error::internal_unexpected("PR has no base branch"))?;
    // GitHub can report CLEAN or UNSTABLE for a stale PR when branch protection
    // does not require an up-to-date base. baseRefOid may also lag the ref tip.
    let mut url = reqwest::Url::parse("https://api.github.com/").expect("constant GitHub URL");
    url.path_segments_mut()
        .expect("GitHub URL has path segments")
        .push(&format!("{branch}...{head}"));
    let comparison = gh_json(&[
        "api",
        &format!("repos/{repo}/compare{}?per_page=1", url.path()),
    ])?;
    let base = comparison["base_commit"]["sha"].as_str();
    let behind = comparison["behind_by"].as_u64();
    match (base, behind) {
        (Some(base), Some(behind)) => Ok((base.into(), behind > 0)),
        _ => Err(Error::internal_unexpected(
            "PR base comparison has no base SHA or behind count",
        )),
    }
}

/// The explicit post-push identity (older receipts retain the remote read-back).
fn pushed_publication_sha(delivery: &CookDeliveryRecord) -> Option<&str> {
    let proof = &delivery.artifacts().finalization.as_ref()?["publication_proof"];
    [
        "/publication_sha",
        "/git_tracking/verified_remote_sha",
        "/binding/remote_sha",
    ]
    .into_iter()
    .find_map(|path| {
        proof
            .pointer(path)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    })
}

/// An operator-published Cook has no push proof; once settled, its gated
/// candidate is the publication identity.
fn gated_candidate_sha(delivery: &CookDeliveryRecord) -> Option<String> {
    delivery
        .delivery()?
        .gated_candidate_sha()
        .map(str::to_string)
}

fn publication_sha(delivery: &CookDeliveryRecord) -> Result<String> {
    pushed_publication_sha(delivery)
        .map(str::to_string)
        .or_else(|| gated_candidate_sha(delivery))
        .ok_or_else(|| {
            Error::internal_unexpected(
                "Cook has no verified pushed publication SHA or gated candidate",
            )
        })
}

fn parents(commit: &Value) -> Vec<&str> {
    commit["parents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["sha"].as_str())
        .collect()
}

fn same_commit_content(left: &Value, right: &Value) -> bool {
    left["commit"]["tree"]["sha"].as_str().is_some()
        && left["commit"]["tree"]["sha"] == right["commit"]["tree"]["sha"]
        && parents(left) == parents(right)
}

fn validate_head(
    repo: &str,
    publication: &str,
    head: &str,
    base: &str,
    allowed: &[String],
) -> Result<()> {
    validate_head_with(publication, head, base, allowed, |path| {
        gh_json(&["api", &format!("repos/{repo}/{path}")])
    })
}

fn validate_head_with(
    publication: &str,
    head: &str,
    base: &str,
    allowed: &[String],
    mut fetch: impl FnMut(&str) -> Result<Value>,
) -> Result<()> {
    let mismatch = |reason: &str| {
        Error::internal_unexpected(format!(
            "head mismatch: PR head {head}, Cook publication {publication}: {reason}"
        ))
    };
    if publication == head {
        return Ok(());
    }
    let original = fetch(&format!("commits/{publication}"))?;
    let mut cursor = head.to_string();
    // Walk the first-parent publication lineage, never trusting author names or commit messages.
    for _ in 0..1000 {
        if cursor == publication {
            return Ok(());
        }
        let commit = fetch(&format!("commits/{cursor}"))?;
        if same_commit_content(&original, &commit) {
            return Ok(());
        }
        let ps = parents(&commit);
        if ps.is_empty() {
            return Err(mismatch("head does not descend from publication"));
        }
        if !allowed.iter().any(|sha| sha == &cursor) {
            if ps.len() < 2 {
                return Err(mismatch(&format!("unapproved operator commit {cursor}")));
            }
            for side in &ps[1..] {
                let comparison = fetch(&format!("compare/{side}...{base}"))?;
                if comparison["status"] != "ahead" && comparison["status"] != "identical" {
                    return Err(mismatch(&format!(
                        "merge {cursor} includes non-base parent {side}"
                    )));
                }
            }
        }
        cursor = ps[0].to_string();
    }
    Err(mismatch("publication ancestry exceeds 1000 commits"))
}

/// Every check is green and every required check is present.
fn checks_green(checks: &[Value], required: &[String]) -> bool {
    !checks.is_empty() && checks.iter().all(green) && missing_checks(checks, required).is_empty()
}
/// Required checks the head does not list.
fn missing_checks<'a>(checks: &[Value], required: &'a [String]) -> Vec<&'a str> {
    required
        .iter()
        .map(String::as_str)
        .filter(|name| !checks.iter().any(|c| check_name(c) == *name))
        .collect()
}
/// The head's unfinished workflow runs, each as a pending check. An idle check
/// suite is not a workflow run, so an app that never reports holds nothing.
fn unfinished_runs(repo: &str, sha: &str) -> Result<Vec<Value>> {
    let runs = gh_json(&[
        "api",
        &format!("repos/{repo}/actions/runs?head_sha={sha}&per_page=100"),
    ])?;
    Ok(runs["workflow_runs"]
        .as_array()
        .ok_or_else(|| Error::internal_unexpected("missing workflow runs"))?
        .iter()
        .filter(|run| run["status"] != "completed")
        .map(|run| {
            let workflow = run["name"].as_str().unwrap_or("run");
            json!({"name": format!("workflow {workflow}"), "status": "IN_PROGRESS"})
        })
        .collect())
}
fn check_name(c: &Value) -> &str {
    c["name"]
        .as_str()
        .or_else(|| c["context"].as_str())
        .unwrap_or_default()
}
/// Names in a stable order, so a reordered rollup is not a new wait.
fn sorted_names<'a>(checks: impl Iterator<Item = &'a Value>) -> Vec<&'a str> {
    let mut names = checks.map(check_name).collect::<Vec<_>>();
    names.sort_unstable();
    names
}
/// Whether a REST check run is the very run a rollup entry reports. The name
/// alone also matches older runs and other workflows' jobs; the URL does not.
fn is_run_of(run: &Value, check: &Value) -> bool {
    run["name"] == check_name(check)
        && run["details_url"].as_str().unwrap_or_default()
            == check["detailsUrl"].as_str().unwrap_or_default()
}
fn green(c: &Value) -> bool {
    c["conclusion"] == "SUCCESS"
        || c["conclusion"] == "NEUTRAL"
        || c["conclusion"] == "SKIPPED"
        || c["state"] == "SUCCESS"
}
fn pending(c: &Value) -> bool {
    if c.get("status").is_some() {
        c["status"] != "COMPLETED"
    } else {
        c["state"] == "PENDING" || c["state"] == "EXPECTED"
    }
}
/// Baseline check runs come from the PR's own base branch, never a fixed name.
fn base_check_runs_endpoint(repo: &str, base_branch: &str) -> String {
    format!("repos/{repo}/commits/{base_branch}/check-runs?per_page=100")
}
#[cfg(test)]
#[path = "landing_integration_tests.rs"]
mod integration_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn baseline_reads_the_pr_base_branch() {
        for (base, expected) in [
            ("main", "repos/o/r/commits/main/check-runs?per_page=100"),
            ("trunk", "repos/o/r/commits/trunk/check-runs?per_page=100"),
        ] {
            assert_eq!(base_check_runs_endpoint("o/r", base), expected);
        }
    }
    #[test]
    fn input_errors_are_validation_errors() {
        for inputs in [
            vec!["bad".into()],
            vec!["=https://github.com/o/r/pull/1".into()],
            vec![
                "https://github.com/o/r/pull/1".into(),
                "a=https://github.com/O/R/pull/1".into(),
            ],
            vec![
                "a=https://github.com/o/r/pull/1".into(),
                "b=https://github.com/O/R/pull/01".into(),
            ],
        ] {
            assert_eq!(
                parse_children(&inputs).unwrap_err().code,
                homeboy::core::ErrorCode::ValidationInvalidArgument
            );
        }
        let bare = vec!["https://github.com/o/r/pull/7".to_string()];
        assert_eq!(
            parse_children(&bare).unwrap(),
            vec![(None, "https://github.com/o/r/pull/7", "o/r".to_string())]
        );
        assert_eq!(
            invalid_child("child has no unique Cook candidate").code,
            homeboy::core::ErrorCode::ValidationInvalidArgument
        );
    }
    #[cfg(unix)]
    #[test]
    fn candidate_change_requires_a_repair_since_binding() {
        use clap::FromArgMatches;
        use homeboy::agents::agent_task_lifecycle as lifecycle;
        use homeboy::core::test_support::EnvVarGuard;

        crate::test_support::with_isolated_home(|home| {
            let forge = r#"#!/bin/sh
case "$1 $2" in
  'pr view') echo '{"state":"OPEN","headRefOid":"repaired","baseRefName":"main","mergeStateStatus":"CLEAN","statusCheckRollup":[{"name":"test","state":"SUCCESS"}]}' ;;
  'api repos/o/r/compare/main...repaired?per_page=1') echo '{"base_commit":{"sha":"base"},"behind_by":0}' ;;
  *) echo "unexpected forge command: $*" >&2; exit 1 ;;
esac
"#;
            homeboy_test_support::write_executable(&home.path().join("gh"), forge, 0o755).unwrap();
            let _path =
                EnvVarGuard::set("PATH", format!("{}:/usr/bin:/bin", home.path().display()));
            let plan = super::super::tests::support::test_plan();
            let store = lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            for (attempt, run, sha) in [(1, "old-run", "original"), (2, "new-run", "repaired")] {
                lifecycle::submit_plan(&plan, Some(run)).unwrap();
                lifecycle::record_cook_attempt_in_store(&store, "cook", attempt, run).unwrap();
                lifecycle::rewrite_record_for_test(run, |record| {
                    let mut delivery = gated_cook(json!({"publication_sha": sha}));
                    delivery["delivery"]["publication"] = json!({
                        "status": "published", "published": true, "draft": false,
                        "pr_url": "https://github.com/o/r/pull/1",
                    });
                    record.set_cook_delivery_for_test(delivery);
                })
                .unwrap();
            }
            let args = ShipArgs::from_arg_matches(
                &ShipArgs::augment_args(clap::Command::new("ship"))
                    .try_get_matches_from(["ship", "--child", "https://github.com/o/r/pull/1"])
                    .unwrap(),
            )
            .unwrap();
            let restart = "Cook candidate run changed; restart landing to bind the new publication";
            for (repairs, bound_at, allowed) in [(1, 0, true), (0, 0, false), (1, 1, false)] {
                let mut child = Child {
                    cook: "cook".into(),
                    ship_intent: None,
                    url: "https://github.com/o/r/pull/1".into(),
                    repo: "o/r".into(),
                    run: "old-run".into(),
                    events: vec![json!({"action": "repair"}); repairs],
                    bound_at,
                    reason: None,
                    merged: false,
                    observed: ("repair_requested", "fix it".into()),
                    timed_out: false,
                    wait_phase: None,
                    queue_feedback: repair::queue_feedback,
                };
                let result = advance(&mut child, &args, false, 1);
                if allowed {
                    result.unwrap();
                    assert_eq!(child.run, "new-run");
                    let record = lifecycle::exact_record("new-run").unwrap();
                    let event = &record.landing_events()[0].event;
                    assert_eq!(event["action"], "rebound");
                    assert_eq!(
                        event["detail"],
                        json!({"old_run": "old-run", "new_run": "new-run"})
                    );
                    assert_eq!(child.count("repair"), 1);
                    assert_eq!(
                        child.observed.1,
                        "checks green; awaiting earlier children in the ordered queue"
                    );
                    assert_eq!(
                        child.rebind("another-run".into()).unwrap_err().message,
                        restart
                    );
                } else {
                    assert_eq!(result.unwrap_err().message, restart);
                    assert_eq!(child.run, "old-run");
                    assert_eq!(child.events.len(), repairs);
                }
            }
        });
    }

    #[test]
    fn deadline_keeps_each_child_in_its_observed_state() {
        let child = |events: Vec<Value>, reason: Option<&str>| Child {
            cook: "cook".into(),
            ship_intent: None,
            url: "pr".into(),
            repo: "repo".into(),
            run: "run".into(),
            bound_at: events.len(),
            observed: events
                .last()
                .map(observed_state)
                .unwrap_or(("waiting", "not observed before the deadline".into())),
            events,
            reason: reason.map(str::to_string),
            merged: false,
            timed_out: reason.is_none(),
            wait_phase: None,
            queue_feedback: repair::queue_feedback,
        };
        let event = |action: &str, detail: Value| json!({"action": action, "detail": detail});
        for (events, reason, state, expected) in [
            (
                vec![event("waiting", json!({"reason": "checks pending"}))],
                None,
                "waiting",
                "checks pending",
            ),
            (
                vec![event("repair", json!({"feedback": "fix it"}))],
                None,
                "repair_requested",
                "fix it",
            ),
            (
                vec![event(
                    "waiting",
                    json!({"reason": "Cook repair already queued"}),
                )],
                None,
                "repair_requested",
                "Cook repair already queued",
            ),
            (
                vec![event("rerun", json!({}))],
                None,
                "waiting",
                "awaiting the result of `rerun`",
            ),
            (vec![], None, "waiting", "not observed before the deadline"),
            (
                vec![event("waiting", json!({"reason": "checks pending"}))],
                Some("Cook repair budget exhausted"),
                "blocked",
                "Cook repair budget exhausted",
            ),
        ] {
            let timed_out = reason.is_none();
            let result = batch_result(&[child(events, reason)], vec![]);
            assert_eq!(result["complete"], false);
            let reported = &result["children"][0];
            assert_eq!(reported["state"], state);
            assert_eq!(reported["operator_reason"], expected);
            assert_eq!(reported["timed_out"], timed_out);
        }
        let mut merged = child(vec![], None);
        merged.merged = true;
        merged.timed_out = false;
        let result = batch_result(&[merged], vec![]);
        assert_eq!(result["complete"], true);
        assert_eq!(result["children"][0]["state"], "merged");
    }
    fn commit(tree: &str, ps: &[&str]) -> Value {
        json!({"commit": {"tree": {"sha": tree}}, "parents": ps.iter().map(|sha| json!({"sha": sha})).collect::<Vec<_>>()})
    }

    /// A Cook's delivery record whose gates passed on candidate `cand`.
    pub(super) fn gated_cook(proof: Value) -> Value {
        json!({
            "delivery": {
                "state": "verified",
                "candidate": {
                    "promotion": "applied",
                    "candidate": {"base_sha": "b", "candidate_sha": "cand", "tree_sha": "t"},
                    "target_applied": true
                },
                "gates": [{"state": "succeeded"}]
            },
            "artifacts": {"finalization": {"publication_proof": proof}}
        })
    }

    #[test]
    fn pr_head_must_be_the_cook_publication_or_its_gated_candidate() {
        let recorded =
            |proof| -> CookDeliveryRecord { serde_json::from_value(gated_cook(proof)).unwrap() };
        let pushed =
            recorded(json!({"binding": {"candidate_sha": "cand", "remote_sha": "pushed"}}));
        let operator_published = recorded(Value::Null);
        assert_eq!(pushed_publication_sha(&pushed), Some("pushed"));
        assert_eq!(pushed_publication_sha(&operator_published), None);
        assert_eq!(
            gated_candidate_sha(&operator_published).as_deref(),
            Some("cand")
        );
        for publication in ["pushed", "cand"] {
            let merge = format!("{publication}-merged");
            for (head, lands) in [
                (publication, true),
                (merge.as_str(), true),
                ("unrelated", false),
            ] {
                let result = validate_head_with(publication, head, "base", &[], |path| {
                    Ok(match path.strip_prefix("commits/") {
                        Some(sha) if sha == publication => commit("published", &["parent"]),
                        Some(sha) if sha == merge => {
                            commit("merged", &[publication, "base-parent"])
                        }
                        Some("unrelated") => commit("unrelated", &[]),
                        _ if path == "compare/base-parent...base" => json!({"status": "ahead"}),
                        _ => panic!("unexpected request {path}"),
                    })
                });
                assert_eq!(result.is_ok(), lands, "{publication} <- {head}: {result:?}");
                if let Err(error) = result {
                    assert!(error.message.starts_with(&format!(
                        "head mismatch: PR head {head}, Cook publication {publication}"
                    )));
                }
            }
        }
    }

    #[test]
    fn equivalent_recreated_commit_requires_tree_and_all_parents() {
        assert!(same_commit_content(
            &commit("tree", &["parent"]),
            &commit("tree", &["parent"])
        ));
        assert!(!same_commit_content(
            &commit("tree", &["parent"]),
            &commit("tree", &["other"])
        ));
        assert!(!same_commit_content(
            &commit("tree", &["parent"]),
            &commit("changed", &["parent"])
        ));
        assert!(!same_commit_content(&json!({}), &json!({})));
    }

    #[test]
    fn lineage_accepts_only_base_merges_or_explicit_operator_commits() {
        let original = commit("published", &["parent"]);
        let merged = commit("merged", &["pub", "base-parent"]);
        let operator = commit("formatted", &["pub"]);
        for (head, allowed, base_status, expected) in [
            ("pub", vec![], "ahead", true),
            ("equivalent", vec![], "ahead", true),
            ("merge", vec![], "ahead", true),
            ("merge", vec![], "diverged", false),
            ("operator", vec![], "ahead", false),
            ("operator", vec!["operator".to_string()], "ahead", true),
            ("unrelated", vec!["unrelated".to_string()], "ahead", false),
        ] {
            let result = validate_head_with("pub", head, "base", &allowed, |path| {
                Ok(match path {
                    "commits/pub" | "commits/equivalent" => original.clone(),
                    "commits/merge" => merged.clone(),
                    "commits/operator" => operator.clone(),
                    "commits/unrelated" => commit("unrelated", &[]),
                    "compare/base-parent...base" => json!({"status": base_status}),
                    _ => panic!("unexpected request {path}"),
                })
            });
            assert_eq!(result.is_ok(), expected, "{head}: {result:?}");
            if let Err(error) = result {
                assert!(error.message.contains("PR head"));
                assert!(error.message.contains("Cook publication pub"));
            }
        }
    }

    #[test]
    fn pending_and_failed_checks_never_merge() {
        assert!(pending(&json!({"status": "IN_PROGRESS"})));
        assert!(pending(&json!({"state": "PENDING"})));
        assert!(!green(&json!({"conclusion": "FAILURE"})));
        assert!(green(&json!({"conclusion": "SUCCESS"})));
    }
}
