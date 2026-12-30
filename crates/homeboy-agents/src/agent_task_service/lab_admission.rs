//! Shared ownership observation for queued attempts and the recovery planner.
use super::*;
use crate::agent_task_lifecycle;
use serde_json::{json, Value};

/// Single live-step reader for status, diagnosis, Cook blockers and resume.
pub fn execution_step_wait(record: &agent_task_lifecycle::AgentTaskRunRecord) -> Option<Value> {
    let key = record.current_execution_intent_id()?;
    let store = daemon_job_store()?;
    // A step queued in daemon admission is the current blocker, including a
    // recovery step whose source attempt is terminal (#20178).
    if let Some(wait) = store.step_admission_wait(key).ok().flatten() {
        return Some(wait);
    }
    if record.state().is_terminal() {
        return None;
    }
    let mut wait = store.step_runner_wait(key).ok()??;
    let runner = wait["runner_eligible"].as_str()?.to_string();
    let reason = wait["reason"].as_str()?.to_string();
    let (runner, reason) = (runner.as_str(), reason.as_str());
    let action = homeboy_core::substrate_wait::runner_wait_next_action(runner, reason);
    let mut context = wait["builds"].clone();
    if context.get("pressure_holders").is_some() {
        context["pressure_holders"] =
            project_pressure_holders(&context["pressure_holders"], local_run_exists);
    }
    let builds = if context["runner_build"].is_string() {
        format!(
            "; controller build {}, runner build {}",
            context["controller_build"], context["runner_build"]
        )
    } else {
        String::new()
    };
    let (headline, queue) = runner_wait_blocker(runner, reason, &wait, &context);
    let retry = wait["next_attempt_at"]
        .as_str()
        .map(|time| format!("next attempt {time}"))
        .unwrap_or_else(|| "waiting for runner eligibility; no fixed retry time".to_string());
    let message = format!("{headline}{queue}{builds}; {retry}; next action: {action}");
    wait["headline"] = json!(headline);
    for field in ["pressure", "pressure_thresholds", "pressure_holders"] {
        wait[field] = context[field].clone();
    }
    wait["builds"] = context;
    wait["next_action"] = json!(action);
    wait["message"] = json!(message);
    Some(wait)
}

fn daemon_job_store() -> Option<homeboy_core::api_jobs::JobStore> {
    let path = homeboy_core::paths::observation_db().ok()?;
    if !homeboy_core::api_jobs::JobStore::exists_at_path(&path) {
        return None;
    }
    homeboy_core::api_jobs::JobStore::open_without_reconciliation(path).ok()
}

/// The daemon admission wait holding the step job for `key`: reason, the host
/// whose pressure applies, and its observed load against the threshold.
pub fn step_admission_wait(key: &str) -> Option<Value> {
    daemon_job_store()?.step_admission_wait(key).ok().flatten()
}

/// The headline and queue clause of a runner wait: the admission gate actually
/// holding the step, then its queue standing. The ETA is an upper bound from
/// holders' declared slot budgets, so it is printed only while a slot gate
/// binds; any other hold reports the ETA as unknown (#20225).
fn runner_wait_blocker(
    runner: &str,
    reason: &str,
    wait: &Value,
    context: &Value,
) -> (String, String) {
    let (explanation, slot_bound) = binding_admission_gate(reason, wait, context);
    (
        runner_wait_headline(runner, &explanation, &wait["waiting_since"]),
        runner_wait_queue_summary(wait, slot_bound),
    )
}

/// Name the gate holding a runner wait with its value and threshold, and
/// whether it is a slot gate (all slots held, or waiters ahead for them).
fn binding_admission_gate(reason: &str, wait: &Value, context: &Value) -> (String, bool) {
    match reason {
        "pressure" => (
            homeboy_core::runner_pressure::RunnerPressure::refusal_from_wait_context(context)
                .unwrap_or_else(|| "host resource pressure".into()),
            false,
        ),
        homeboy_core::substrate_wait::CONTROLLER_SESSION_LOST => (
            "this controller's daemon outlived its login session and cannot reach any runner"
                .into(),
            false,
        ),
        "capacity_reached" => {
            let budget = wait["effective_budget"].as_u64();
            let active = wait["active_slots"].as_u64().unwrap_or(0);
            if let Some(budget) = budget.filter(|budget| active >= *budget) {
                return (format!("slots {active} of {budget} held"), true);
            }
            if let (Some(load), Some(cpus)) = (wait["cpu_demand"].as_f64(), wait["cpus"].as_u64()) {
                if homeboy_core::lab_capacity::load_exceeds_cpus(load, cpus as usize) {
                    return (
                        format!(
                            "CPU demand {:.2} > {:.2} per CPU ({load:.1} on {cpus} CPUs){}",
                            load / cpus as f64,
                            homeboy_core::lab_capacity::LOAD_PER_CPU_LIMIT,
                            homeboy_core::host_load::cpu_jobs_suffix(
                                &serde_json::from_value::<Vec<_>>(wait["top_cpu_jobs"].clone())
                                    .unwrap_or_default(),
                            )
                        ),
                        false,
                    );
                }
            }
            match wait["waiters_ahead"].as_u64().filter(|ahead| *ahead > 0) {
                Some(ahead) => (format!("queue {ahead} waiters ahead"), true),
                None => ("runner_capacity no free admission slot".into(), false),
            }
        }
        other => (
            homeboy_core::substrate_wait::controller_behind_wait(other)
                .unwrap_or(other)
                .to_string(),
            false,
        ),
    }
}

fn runner_wait_headline(runner: &str, explanation: &str, since: &Value) -> String {
    let elapsed = since
        .as_str()
        .and_then(|since| chrono::DateTime::parse_from_rfc3339(since).ok())
        .map(|since| (chrono::Utc::now() - since.to_utc()).num_seconds().max(0));
    match elapsed {
        Some(seconds) if seconds >= 60 => format!(
            "waiting for {runner}: {explanation}, {}m{:02}s",
            seconds / 60,
            seconds % 60
        ),
        Some(seconds) => format!("waiting for {runner}: {explanation}, {seconds}s"),
        None => format!("waiting for {runner}: {explanation}"),
    }
}

/// The queue clause of a runner wait message: position (Lab-wide when the Lab
/// ranked it, else among this controller's waiters), lane, the Lab budget and
/// load, and an upper-bound ETA from holders' declared budgets while a slot
/// gate binds. A zero estimate for a waiter still held is no estimate.
fn runner_wait_queue_summary(wait: &Value, slot_bound: bool) -> String {
    let Some(position) = wait["queue_position"].as_u64() else {
        return String::new();
    };
    let scope = match wait["queue_scope"].as_str() {
        Some("lab") => "Lab-wide",
        _ => "this controller",
    };
    let mut summary = format!(
        "; queue position {position} ({} ahead, {} lane, {scope})",
        wait["waiters_ahead"]
            .as_u64()
            .unwrap_or(position.saturating_sub(1)),
        wait["priority"].as_str().unwrap_or("normal")
    );
    if let Some(budget) = wait["effective_budget"].as_u64() {
        summary.push_str(&format!(
            "; Lab budget {budget} slots, {} active",
            wait["active_slots"].as_u64().unwrap_or(0)
        ));
        if let Some(load) = wait["cpu_demand"].as_f64() {
            summary.push_str(&format!(", CPU demand {load:.1}"));
        }
    }
    match wait["eta_seconds"].as_u64() {
        Some(eta) if slot_bound && eta > 0 => summary.push_str(&format!(
            "; ETA <= {eta}s{} (estimate from declared budgets)",
            wait["estimated_start_at"]
                .as_str()
                .map(|at| format!(", by {at}"))
                .unwrap_or_default()
        )),
        Some(_) => summary.push_str("; ETA unknown"),
        None if scope == "Lab-wide" => summary.push_str("; ETA unknown"),
        None => {}
    }
    summary
}

/// What a non-terminal run is queued behind, for `diagnose` (#20094): the
/// queue it waits in, its standing, the pressure or capacity numbers against
/// the threshold or budget, the holders consuming that capacity, an ETA when
/// one can be estimated, and a one-line `message`. A run waiting on nothing
/// answers `None`.
pub fn admission_queue_blocker(record: &agent_task_lifecycle::AgentTaskRunRecord) -> Option<Value> {
    admission_queue_blocker_with(
        record,
        homeboy_core::daemon::step_job::step_runner_wait_context,
    )
}

pub(super) fn admission_queue_blocker_with(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    runner_context: impl FnOnce(&str) -> Value,
) -> Option<Value> {
    if let Some(mut wait) = execution_step_wait(record) {
        wait["queue"] = json!(match wait["reason"]
            .as_str()
            .and_then(homeboy_core::admission_verdict::AdmissionVerdict::blocking_label)
        {
            Some("pressure") => "runner_pressure",
            Some("capacity") => "lab_capacity",
            _ => "runner_eligibility",
        });
        if let Some(holders) = holders_summary(&wait["pressure_holders"]) {
            let message = format!(
                "{}; holders: {holders}",
                wait["message"].as_str().unwrap_or("")
            );
            wait["message"] = json!(message);
        }
        return Some(wait);
    }
    if record.state().is_terminal() {
        return None;
    }
    if let Some(wait) = record
        .cook_progress()
        .and_then(|progress| progress.local_dispatch_wait())
    {
        return Some(wait.clone());
    }
    if let Some(lab) = record.admission_wait().filter(|wait| wait.owner.is_some()) {
        let runner = record.runner_id();
        let context = runner.map(runner_context).unwrap_or(Value::Null);
        let blocker = lab.blocker.as_deref().unwrap_or("no admission slot");
        let since = &json!(lab.started_at);
        let headline = runner_wait_headline(runner.unwrap_or("the Lab runner"), blocker, since);
        // The driver retries admission in-process: it holds no Lab queue
        // position, so no ETA can be estimated.
        let mut message = format!(
            "Lab admission: {headline}; not in the Lab queue (the driver retries admission itself); ETA unknown"
        );
        if let Some(active) = context["active_jobs"].as_u64() {
            message.push_str(&format!("; runner capacity {active}"));
            match context["concurrency_limit"].as_u64() {
                Some(limit) => message.push_str(&format!(
                    "/{limit} active jobs{}",
                    if active >= limit {
                        " (at or over budget)"
                    } else {
                        ""
                    }
                )),
                None => message.push_str(" active jobs"),
            }
        }
        if let Some(holders) = holders_summary(&context["pressure_holders"]) {
            message.push_str(&format!("; holders: {holders}"));
        }
        let waiting_owner = agent_task_lifecycle::admission_waiting_owner(record);
        if let Some(waiting) = &waiting_owner {
            message.push_str(&format!(
                "; {}; `homeboy agent-task recover {}` takes it over",
                waiting.describe(),
                &record.run_id
            ));
        }
        return Some(json!({
            "queue": "lab_admission",
            "runner_id": runner,
            "reason": blocker,
            "waiting_since": since,
            "queue_position": Value::Null,
            "eta_seconds": Value::Null,
            "active_jobs": context["active_jobs"],
            "concurrency_limit": context["concurrency_limit"],
            "pressure": context["pressure"],
            "pressure_thresholds": context["pressure_thresholds"],
            "pressure_holders": context["pressure_holders"],
            "waiting_owner": waiting_owner,
            "message": message,
        }));
    }
    let admission = record.unmaterialized_admission().filter(|admission| {
        admission.state == agent_task_lifecycle::UnmaterializedAdmissionState::Queued
    })?;
    let mut wait = cook_admission_wait(record);
    let position = wait["queue_position"]
        .as_u64()
        .map(|position| format!("; queue position {position} among this controller's admissions"))
        .unwrap_or_default();
    wait["queue"] = json!("controller_admission");
    wait["reason"] = json!(admission.reason);
    wait["message"] = json!(format!(
        "controller admission: {}{position}",
        admission.reason
    ));
    Some(wait)
}

/// `2 local cook (run-a, run-b), 1 foreign gate` from projected holders.
fn holders_summary(holders: &Value) -> Option<String> {
    let groups = holders
        .as_array()?
        .iter()
        .map(|group| {
            let mut line = format!(
                "{} {} {}",
                group["count"].as_u64().unwrap_or(1),
                group["origin"].as_str().unwrap_or("unknown"),
                group["kind"].as_str().unwrap_or("unknown")
            );
            if let Some(ids) = group["holder_run_ids"].as_array() {
                let ids = ids.iter().filter_map(Value::as_str).collect::<Vec<_>>();
                line.push_str(&format!(" ({})", ids.join(", ")));
            }
            line
        })
        .collect::<Vec<_>>();
    (!groups.is_empty()).then(|| groups.join(", "))
}

/// Prefer the actual step wait over the readiness recorded at submission.
pub fn cook_controller_behind_wait<'a>(
    record: &'a agent_task_lifecycle::AgentTaskRunRecord,
    step_wait: &'a Value,
) -> Option<&'a str> {
    if record.state().is_terminal() {
        return None;
    }
    step_wait["reason"]
        .as_str()
        .or_else(|| {
            record
                .unmaterialized_admission()
                .map(|admission| admission.reason.as_str())
        })
        .and_then(homeboy_core::substrate_wait::controller_behind_wait)
}

/// Admission evidence shared by detached submission and status. Missing
/// observations remain null rather than implying an idle runner or a deadline.
pub fn cook_admission_wait(record: &agent_task_lifecycle::AgentTaskRunRecord) -> Value {
    if let Some(wait) = execution_step_wait(record) {
        return wait;
    }
    let admission = record.unmaterialized_admission();
    fn admission_runner(record: &agent_task_lifecycle::AgentTaskRunRecord) -> Option<&str> {
        record.runner_id().or_else(|| {
            record
                .unmaterialized_admission()
                .and_then(agent_task_lifecycle::UnmaterializedAdmission::runner_ref)
        })
    }
    let runner = admission_runner(record);
    let context = runner
        .map(homeboy_core::daemon::step_job::step_runner_wait_context)
        .unwrap_or(Value::Null);
    let reason = admission.map(|admission| admission.reason.as_str());
    let position = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
        .ok()
        .and_then(|store| agent_task_lifecycle::list_records_in_store(&store).ok())
        .and_then(|records| {
            let mut queued: Vec<_> = records
                .iter()
                .filter(|other| {
                    !other.state().is_terminal()
                        && admission_runner(other) == runner
                        && other.unmaterialized_admission().is_some_and(|other| {
                            other.state
                                == agent_task_lifecycle::UnmaterializedAdmissionState::Queued
                                && Some(other.reason.as_str()) == reason
                        })
                })
                .collect();
            queued.sort_by(|a, b| (&a.submitted_at, &a.run_id).cmp(&(&b.submitted_at, &b.run_id)));
            queued
                .iter()
                .position(|other| other.run_id == record.run_id)
                .map(|index| index + 1)
        });
    json!({
        "queue_position": position,
        "queue_scope": "controller admissions for the same runner and reason",
        "retry_note": "waiting for runner eligibility; no fixed retry time unless next_attempt_at is recorded",
        "next_attempt_at": record
            .execution_scheduling()
            .and_then(|scheduling| scheduling.next_attempt_at.as_deref()),
        "pressure": context["pressure"],
        "pressure_thresholds": context["pressure_thresholds"],
        "pressure_holders": project_pressure_holders(&context["pressure_holders"], local_run_exists),
    })
}

/// Whether `run_id` (or the Cook/run root of an attempt id) is a durable
/// agent-task record on this controller.
pub fn local_run_exists(run_id: &str) -> bool {
    let Ok(store) = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment() else {
        return false;
    };
    let exists = |id: &str| store.record_exists_readonly(id).unwrap_or(false);
    exists(run_id)
        || run_id
            .find("-attempt-")
            .is_some_and(|index| exists(&run_id[..index]))
}

/// Reduce runner pressure holders to non-identifying fields (#19371).
///
/// Holders are other jobs occupying the runner, often submitted by other
/// controllers sharing it. Their command lines, working directories, and
/// durable run ids are never projected: a foreign run id does not resolve on
/// this controller and would be mistaken for the Cook's own id, and the paths
/// expose another operator's workspace. Holders are grouped by origin
/// (`local`/`foreign`) and kind with a count and the oldest elapsed time. Only
/// a same-controller holder keeps its run reference, under the explicitly
/// labelled `holder_run_ids`.
///
/// Idempotent: already-projected entries (carrying `origin`) pass through.
pub fn project_pressure_holders(holders: &Value, is_local_run: impl Fn(&str) -> bool) -> Value {
    let Some(entries) = holders.as_array() else {
        return if holders.is_null() {
            Value::Null
        } else {
            json!([])
        };
    };
    if entries.iter().all(|entry| entry.get("origin").is_some()) {
        return holders.clone();
    }
    let mut groups =
        std::collections::BTreeMap::<(&'static str, String), (u64, u64, Vec<String>)>::new();
    for entry in entries {
        let run_id = entry["durable_run_id"]
            .as_str()
            .or_else(|| entry["holder_run_id"].as_str())
            .filter(|id| !id.is_empty());
        let local = entry["origin"] == "local" || run_id.is_some_and(&is_local_run);
        let origin = if local { "local" } else { "foreign" };
        let kind = entry["kind"]
            .as_str()
            .or_else(|| entry["operation"].as_str())
            .unwrap_or("unknown")
            .to_string();
        let group = groups.entry((origin, kind)).or_default();
        group.0 += entry["count"].as_u64().unwrap_or(1);
        group.1 = group.1.max(entry["elapsed_ms"].as_u64().unwrap_or(0));
        if local {
            if let Some(id) = run_id {
                group.2.push(id.to_string());
            }
        }
    }
    Value::Array(
        groups
            .into_iter()
            .map(|((origin, kind), (count, elapsed_ms, run_ids))| {
                let mut group = json!({
                    "origin": origin,
                    "kind": kind,
                    "count": count,
                    "elapsed_ms": elapsed_ms,
                });
                if !run_ids.is_empty() {
                    group["holder_run_ids"] = json!(run_ids);
                }
                group
            })
            .collect(),
    )
}

#[derive(Debug, Clone)]
pub struct QueuedAdmission {
    pub live_driver: bool,
    pub liveness: AgentTaskLiveness,
    pub wait: Option<Value>,
}

/// Observe the driver lock once. A recent heartbeat alone never proves driver
/// ownership, but it gives an abandoned admission its normal liveness grace.
pub fn queued_admission(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<QueuedAdmission> {
    queued_admission_in_store(
        record,
        &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().ok()?,
    )
}

pub(crate) fn queued_admission_in_store(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
) -> Option<QueuedAdmission> {
    if record.state() != homeboy_lifecycle_contract::RunExecutionState::Queued
        || record.runner_job_id().is_some()
    {
        return None;
    }
    let cook_id = record.cook_id();
    let live_driver = cook_id.is_some_and(|id| {
        CookRecipeStore::for_lifecycle_store(store)
            .foreign_cook_driver(id)
            .is_ok_and(|driver| driver.is_some())
    });
    let step_wait = execution_step_wait(record);
    let liveness = if live_driver || step_wait.is_some() {
        AgentTaskLiveness::Active
    } else {
        liveness_for_record(record, chrono::Utc::now())
    };
    let admission_wait = record.admission_wait();
    let start = admission_wait.map_or(&record.submitted_at, |wait| &wait.started_at);
    let deadline = chrono::DateTime::parse_from_rfc3339(start)
        .ok()
        .map(|start| {
            (start
                + chrono::Duration::from_std(homeboy_core::substrate_wait::SUBSTRATE_WAIT_DEADLINE)
                    .expect("substrate deadline fits chrono"))
            .to_rfc3339()
        });
    Some(QueuedAdmission {
        live_driver,
        liveness,
        wait: step_wait.or_else(|| {
            record.runner_id().map(|runner_id| {
                json!({
                    "runner_id": runner_id, "started_at": start, "deadline": deadline,
                    "blocker": admission_wait
                        .and_then(|wait| wait.blocker.as_deref())
                        .map(Value::from)
                        .as_ref()
                        .or_else(|| record.runner_phase().pre_execution_failure.as_ref()),
                })
            })
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::{project_pressure_holders, runner_wait_blocker};
    use serde_json::json;

    const FOREIGN: &str = "agent-task-cc895181-5b96-4384-852f-44e385788f3f-attempt-1-f06a1e78";
    const LOCAL: &str = "agent-task-e5cb3b4b-9087-4b02-9ec9-fce6733506e0-attempt-1-12868462";

    fn raw_holders() -> serde_json::Value {
        json!([
            {
                "runner_id": "homeboy-lab", "job_id": "11", "kind": "exec",
                "operation": "runner.exec", "status": "running", "elapsed_ms": 9000,
                "command": format!("/home/other/bin/homeboy agent-task run-plan --plan @/home/other/.local/share/homeboy/reverse-runner-private/plan.json --record-run-id {FOREIGN}"),
                "cwd": "/home/other/Developer/_lab_workspaces/data-machine-fix-issue-3495",
                "durable_run_id": FOREIGN,
            },
            {
                "runner_id": "homeboy-lab", "job_id": "12", "kind": "exec",
                "operation": "runner.exec", "status": "running", "elapsed_ms": 4000,
                "command": format!("homeboy agent-task run-plan --record-run-id {LOCAL}"),
                "cwd": "/home/me/Developer/_lab_workspaces/data-machine-fix-issue-4098",
                "durable_run_id": LOCAL,
            }
        ])
    }

    #[test]
    fn pressure_holders_drop_foreign_identity_and_label_local_runs() {
        let projected = project_pressure_holders(&raw_holders(), |id| id == LOCAL);
        assert_eq!(
            projected,
            json!([
                {"origin": "foreign", "kind": "exec", "count": 1, "elapsed_ms": 9000},
                {"origin": "local", "kind": "exec", "count": 1, "elapsed_ms": 4000,
                    "holder_run_ids": [LOCAL]},
            ])
        );
        assert_eq!(project_pressure_holders(&projected, |_| false), projected);
        assert!(project_pressure_holders(&json!(null), |_| true).is_null());
    }

    #[test]
    fn runner_wait_blocker_names_the_binding_gate_and_never_a_zero_eta() {
        let held_by = |wait: serde_json::Value| {
            let (headline, queue) =
                runner_wait_blocker("lab", "capacity_reached", &wait, &json!({}));
            format!("{headline}{queue}")
        };
        for (case, wait, expected) in [
            (
                "slot-bound",
                json!({
                    "queue_position": 3, "waiters_ahead": 2, "queue_scope": "lab",
                    "effective_budget": 4, "active_slots": 4, "cpus": 32, "cpu_demand": 30.3,
                    "eta_seconds": 600, "estimated_start_at": "2026-11-20T12:00:00+00:00",
                }),
                "waiting for lab: slots 4 of 4 held; queue position 3 (2 ahead, normal lane, Lab-wide); Lab budget 4 slots, 4 active, CPU demand 30.3; ETA <= 600s, by 2026-11-20T12:00:00+00:00 (estimate from declared budgets)",
            ),
            (
                "demand-bound",
                json!({
                    "queue_position": 1, "waiters_ahead": 0, "queue_scope": "lab",
                    "effective_budget": 32, "active_slots": 0, "cpus": 32, "cpu_demand": 40.0,
                    "eta_seconds": 0,
                }),
                "waiting for lab: CPU demand 1.25 > 1.00 per CPU (40.0 on 32 CPUs); queue position 1 (0 ahead, normal lane, Lab-wide); Lab budget 32 slots, 0 active, CPU demand 40.0; ETA unknown",
            ),
            (
                "unknown ETA",
                json!({"queue_position": 1, "queue_scope": "lab", "effective_budget": 1}),
                "waiting for lab: runner_capacity no free admission slot; queue position 1 (0 ahead, normal lane, Lab-wide); Lab budget 1 slots, 0 active; ETA unknown",
            ),
        ] {
            let rendered = held_by(wait);
            assert_eq!(rendered, expected, "{case}");
            assert!(!rendered.contains("ETA <= 0s"), "{case}: {rendered}");
        }
    }
}
