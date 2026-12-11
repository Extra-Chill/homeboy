//! A gate observer that loses its daemon transport keeps following the same
//! job to its terminal status.

use super::super::daemon::follow_daemon_job_to_terminal;
use super::*;
use crate::daemon_http_get::{daemon_transport_error, DaemonHttpErrorKind};
use homeboy_core::api_jobs::{Job, JobStatus};
use std::cell::RefCell;
use std::time::Duration;

#[test]
fn queued_admission_outlives_execution_budget_and_remains_cancellable() {
    let reads = std::cell::Cell::new(0);
    let result = follow_daemon_job_to_terminal(
        "http://runner".into(),
        "queued-gate",
        Duration::from_millis(10),
        &|| false,
        |_| {
            reads.set(reads.get() + 1);
            Ok(job(if reads.get() < 4 {
                JobStatus::Queued
            } else {
                JobStatus::Succeeded
            }))
        },
        || Ok(None),
    )
    .unwrap();
    assert_eq!(result.0.status, JobStatus::Succeeded);
    let reads = std::cell::Cell::new(0);
    let error = follow_daemon_job_to_terminal(
        "http://runner".into(),
        "queued-gate",
        Duration::from_millis(10),
        &|| reads.get() > 1,
        |_| {
            reads.set(reads.get() + 1);
            Ok(job(JobStatus::Queued))
        },
        || Ok(None),
    )
    .unwrap_err();
    assert!(error.message.contains("cancelled"));
}

fn job(status: JobStatus) -> Job {
    let mut job: Job = serde_json::from_value(serde_json::json!({
        "id": "7f0b7a7e-2f0e-4c4e-9a37-7a3e3c1f0001",
        "operation": "runner.exec",
        "status": "running",
        "created_at_ms": 1,
        "updated_at_ms": 1,
        "event_count": 0,
    }))
    .expect("job fixture");
    job.status = status;
    job
}

#[test]
fn daemon_follows_a_queued_gate_replacement_without_resubmission() {
    use super::super::daemon::read_followed_gate_job;
    use serde_json::json;

    let mut old = job(JobStatus::Queued);
    let mut successor = job(JobStatus::Queued);
    successor.id = uuid::Uuid::new_v4();
    successor.runner_job_projection = Some(
        serde_json::from_value(json!({
            "runner_id": "lab", "command": "gate-execute", "source": "daemon",
            "kind": "runner-exec", "lifecycle": {"durable_run_id": "lab-gate-original"}
        }))
        .unwrap(),
    );
    let old_id = old.id.to_string();
    let successor_id = successor.id.to_string();
    let mut current = old_id.clone();
    let mut reads = Vec::new();
    let (terminal, _) = follow_daemon_job_to_terminal(
        "http://fake-runner".into(),
        &old_id,
        Duration::from_secs(5),
        &|| false,
        |_| {
            let (observed, _) = read_followed_gate_job(
                "lab",
                &current,
                Some("lab-gate-original"),
                |id| {
                    reads.push(id.to_string());
                    if id == old_id {
                        let snapshot = old.clone();
                        old.status = JobStatus::Cancelled;
                        return Ok((snapshot, json!(null)));
                    }
                    assert_eq!(id, successor_id);
                    let snapshot = successor.clone();
                    successor.status = JobStatus::Succeeded;
                    Ok((snapshot, json!(null)))
                },
                || {
                    Ok(json!({"active_runner_jobs": [
                        {"job_id": "different-submission", "durable_run_id": "lab-gate-other"},
                        {"job_id": successor_id, "durable_run_id": "lab-gate-original"}
                    ]}))
                },
            )?;
            current = observed.id.to_string();
            Ok(observed)
        },
        || Ok(None),
    )
    .unwrap();
    assert_eq!(terminal.id, successor.id);
    assert_eq!(terminal.status, JobStatus::Succeeded);
    assert_eq!(
        reads,
        [old_id.clone(), old_id, successor_id.clone(), successor_id]
    );
}

fn send_failed() -> Error {
    daemon_transport_error(
        DaemonHttpErrorKind::Request,
        "/jobs/x",
        None,
        "query runner daemon",
        "error sending request",
    )
}

fn no_session() -> Error {
    crate::connection::no_current_daemon_session_error("homeboy-lab")
}

#[test]
fn lost_transport_reattaches_and_reads_the_same_jobs_terminal_status() {
    let reads = RefCell::new(Vec::new());
    let reloads = RefCell::new(0);
    let (terminal, endpoint) = follow_daemon_job_to_terminal(
        "http://old".to_string(),
        "x",
        Duration::from_secs(30),
        &|| false,
        |endpoint| {
            reads.borrow_mut().push(endpoint.to_string());
            match reads.borrow().len() {
                1 => Ok(job(JobStatus::Running)),
                2 | 3 => Err(send_failed()),
                _ => Ok(job(JobStatus::Succeeded)),
            }
        },
        || {
            *reloads.borrow_mut() += 1;
            // The first reattach races a concurrent session replace.
            if *reloads.borrow() == 1 {
                Err(no_session())
            } else {
                Ok(Some("http://new".to_string()))
            }
        },
    )
    .expect("the job stays observable across the transport loss");

    assert_eq!(terminal.status, JobStatus::Succeeded);
    assert_eq!(endpoint, "http://new");
    assert_eq!(
        *reads.borrow(),
        ["http://old", "http://old", "http://old", "http://new"]
    );
}

#[test]
fn a_queued_job_whose_daemon_is_gone_ends_the_wait_at_the_budget() {
    let reads = std::cell::Cell::new(0);
    let error = follow_daemon_job_to_terminal(
        "http://old".to_string(),
        "x",
        Duration::from_millis(600),
        &|| false,
        |_| {
            reads.set(reads.get() + 1);
            if reads.get() == 1 {
                Ok(job(JobStatus::Queued))
            } else {
                Err(send_failed())
            }
        },
        || Err(no_session()),
    )
    .expect_err("a gone daemon must not pause the budget forever");

    assert!(daemon_observation_was_lost(&error));
}

#[test]
fn transport_lost_past_the_budget_is_a_lost_observation_not_a_failure() {
    let error = follow_daemon_job_to_terminal(
        "http://old".to_string(),
        "x",
        Duration::from_millis(600),
        &|| false,
        |_| Err(send_failed()),
        || Ok(None),
    )
    .expect_err("the daemon never came back");

    assert_eq!(error.retryable, Some(true));
    assert!(daemon_observation_was_lost(&error));
}
