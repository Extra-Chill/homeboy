//! End-to-end coverage for the controller following Lab jobs with the Runner
//! API v1 watch cursor: cursor-follow event-log equality and
//! resume after a dropped connection.

use super::super::daemon::{
    fetch_daemon_events, fetch_daemon_watch_resilient_with_endpoint_reload, DaemonWatchFollow,
};
use super::handoff::{
    wait_for_path, wait_for_terminal_daemon_job, ReleaseBlockedWorkload, BLOCKED_WORKLOAD_LOOP,
};
use super::*;
use reqwest::blocking::Client;
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn loopback_broker_daemon() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("daemon listener");
    let daemon_url = format!("http://{}", listener.local_addr().expect("daemon address"));
    std::thread::spawn(move || {
        let _ = homeboy_core::daemon::serve_listener(listener);
    });
    daemon_url
}

fn allow_unauthenticated_loopback_broker() {
    // The in-process daemon's /exec endpoint drives runner processes through
    // the RunnerExecDriver hook; register the runner-side driver so the
    // end-to-end tests here can run the child (production wires this at CLI
    // startup).
    crate::register_runner_daemon_exec_driver();
    homeboy_core::broker_auth::BrokerAuthStore {
        allow_unauthenticated_loopback: true,
        ..Default::default()
    }
    .save()
    .expect("save loopback broker auth opt-in");
}

fn daemon_client() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("daemon client")
}
/// Start a direct-daemon handoff that returns as soon as the daemon accepts
/// the job, leaving the workload running.
fn start_direct_daemon_job(
    daemon_url: &str,
    cwd: &std::path::Path,
    command: Vec<String>,
) -> String {
    let (output, _) = exec_via_daemon(
        &ssh_runner(),
        daemon_url,
        None,
        cwd.display().to_string(),
        None,
        command,
        Default::default(),
        Default::default(),
        false,
        None,
        None,
        Vec::new(),
        Vec::new(),
        None,
        None,
        false,
        false,
        true,
        false,
        None,
        None,
        false,
        None,
    )
    .expect("zero-wait direct daemon handoff");
    output.job_id.expect("accepted job id")
}

/// A workload line the daemon records as one live progress event.
fn progress_frame(item: &str) -> String {
    format!(
        "printf 'HOMEBOY_RUNNER_PROGRESS {{\"schema\":\"homeboy/runner-progress/v1\",\"current_item\":\"{item}\"}}\\n'"
    )
}

/// Wait until the daemon's durable log holds the progress event for `item`,
/// returning its sequence.
fn wait_for_progress_event(client: &Client, daemon_url: &str, job_id: &str, item: &str) -> u64 {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let events = fetch_daemon_events(client, daemon_url, job_id).expect("daemon events");
        if let Some(event) = events.iter().find(|event| {
            event
                .data
                .as_ref()
                .and_then(|data| data.get("current_item"))
                .and_then(Value::as_str)
                == Some(item)
        }) {
            return event.sequence;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "progress event {item} never reached the daemon log"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn event_sequences(events: &[homeboy_core::api_jobs::JobEvent]) -> Vec<u64> {
    events.iter().map(|event| event.sequence).collect()
}

#[test]
fn watch_follow_reproduces_the_daemon_event_log_and_reports_promotion_once() {
    crate::test_support::with_isolated_home(|_| {
        allow_unauthenticated_loopback_broker();
        let run_id = "cook-13881-watch-follow";
        homeboy_agents::agent_task_lifecycle::record_lab_offload_phase(
            run_id,
            "lab",
            "dispatching",
            None,
            None,
            None,
            None,
        )
        .expect("persist controller proxy before daemon acceptance");
        let workspace = tempfile::tempdir().expect("workspace");
        let started = workspace.path().join("started");
        let release = workspace.path().join("release");
        let _release_on_drop = ReleaseBlockedWorkload(release.clone());
        let daemon_url = loopback_broker_daemon();

        let frame = |message: &str| {
            format!(
                "printf 'HOMEBOY_RUNNER_PROGRESS {{\"schema\":\"homeboy/runner-progress/v1\",\"phase\":\"promotion\",\"metadata\":{{\"promotion\":{{\"schema\":\"homeboy/promotion-progress-frame/v1\",\"message\":\"{message}\"}}}}}}}}\\n'"
            )
        };
        let command = vec![
            "sh".to_string(),
            "-c".to_string(),
            format!(
                "{}; echo stdout-one; {}; echo stdout-two; {}",
                frame("promotion progress: applying patch"),
                frame("promotion progress: gate running"),
                BLOCKED_WORKLOAD_LOOP,
            ),
            "sh".to_string(),
            started.display().to_string(),
            release.display().to_string(),
        ];

        // The foreground follow blocks until the job is terminal, so release
        // the workload from another thread once it has started.
        let releaser = {
            let started = started.clone();
            let release = release.clone();
            std::thread::spawn(move || {
                wait_for_path(&started, "watched workload start");
                std::fs::write(&release, "release").expect("release workload");
            })
        };
        let (output, exit_code) = exec_via_daemon(
            &ssh_runner(),
            &daemon_url,
            None,
            workspace.path().display().to_string(),
            None,
            command,
            Default::default(),
            Default::default(),
            false,
            None,
            None,
            Vec::new(),
            Vec::new(),
            None,
            Some(run_id.to_string()),
            false,
            // run_id_owns_generic_exec, detach_after_handoff, mirror_evidence,
            // print_handoff_output: follow the job to its terminal state.
            false,
            false,
            false,
            None,
            None,
            false,
            None,
        )
        .expect("watched direct-daemon handoff");
        releaser.join().expect("releaser thread");

        assert_eq!(exit_code, 0, "stderr: {}", output.stderr);
        assert_eq!(
            output.job.as_ref().map(|job| job.status),
            Some(JobStatus::Succeeded)
        );

        // The follow loop's terminal event log must equal the daemon's full
        // log exactly: same sequences, same order, no duplicates.
        let client = daemon_client();
        let job_id = output.job_id.as_deref().expect("accepted job id");
        let full_log = fetch_daemon_events(&client, &daemon_url, job_id).expect("full log");
        let followed = output.job_events.as_deref().expect("followed event log");
        assert_eq!(event_sequences(&followed), event_sequences(&full_log));

        // Every promotion frame is reported exactly once each, in log order.
        let record = homeboy_agents::agent_task_lifecycle::reconcile_status(run_id)
            .expect("controller record");
        let reported = record
            .metadata
            .get("promotion_progress_frames")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let reported_sequences: Vec<u64> = reported
            .iter()
            .filter_map(|frame| frame["sequence"].as_u64())
            .collect();
        let daemon_promotion_sequences: Vec<u64> = full_log
            .iter()
            .filter(|event| {
                event
                    .data
                    .as_ref()
                    .and_then(|data| data.pointer("/metadata/promotion/schema"))
                    .and_then(Value::as_str)
                    == Some("homeboy/promotion-progress-frame/v1")
            })
            .map(|event| event.sequence)
            .collect();
        assert_eq!(reported_sequences, daemon_promotion_sequences);
    });
}

#[test]
fn attached_hydration_keeps_heartbeating_while_watch_is_stalled() {
    use serde_json::json;
    use std::time::Instant;

    crate::test_support::with_isolated_home(|_| {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path().display().to_string();
        let runner = ssh_runner();
        let run_id = "cook-attempt-1-lab-hydration-0";
        let command = vec!["deps-runner.sh".to_string(), "install".to_string()];
        homeboy_agents::agent_task_lifecycle::ensure_generic_runner_exec_run(
            run_id, &runner.id, &cwd, &command,
        )
        .unwrap();

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", server.server_addr());
        let runner_id = runner.id.clone();
        let daemon = std::thread::spawn(move || {
            fn respond(request: tiny_http::Request, body: Value) {
                let _ = request.respond(tiny_http::Response::from_string(
                    json!({"success": true, "data": {"body": body}}).to_string(),
                ));
            }
            let mut submit = server
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap();
            assert_eq!(submit.url(), "/exec");
            let payload: Value = serde_json::from_reader(submit.as_reader()).unwrap();
            let metadata = &payload["submission"]["envelope"]["metadata"];
            assert_eq!(metadata["attached_exec"], true);
            assert_eq!(metadata["queued_owner_heartbeat"], true);
            let id = uuid::Uuid::new_v4().to_string();
            let queued = json!({
                "id": id, "operation": "runner.exec", "status": "queued", "target_runner_id": runner_id,
                "created_at_ms": 1, "updated_at_ms": 1, "event_count": 0, "artifacts": []
            });
            let accepted = Instant::now();
            // The owner renews about once a second; a gap of several beats
            // means renewal waited on the stalled watch.
            let max_gap = Duration::from_secs(3);
            let stall = Duration::from_secs(5);
            let mut last_heartbeat = accepted;
            let mut missed_deadline = false;
            let mut held_watch = Vec::new();
            let mut watch_started = None;
            respond(
                submit,
                json!({"job": queued, "admission": {"pending_admission_reason": "pressure"}}),
            );

            // Stall the watch for several heartbeat intervals while leaving
            // the observe route available. Renewal must not wait on the
            // stalled control read.
            while watch_started.unwrap_or(accepted).elapsed() < stall {
                let request = server.recv_timeout(Duration::from_millis(100)).unwrap();
                missed_deadline |= last_heartbeat.elapsed() >= max_gap;
                if let Some(request) = request {
                    if request.url().ends_with("/observe") {
                        last_heartbeat = Instant::now();
                        respond(request, json!({"job": queued}));
                    } else if request.url().contains("/watch?") {
                        watch_started.get_or_insert_with(Instant::now);
                        held_watch.push(request);
                    } else {
                        panic!("unexpected request: {}", request.url());
                    }
                }
            }
            assert!(!held_watch.is_empty(), "the foreground watch never began");
            let mut terminal = queued;
            terminal["status"] = json!(if missed_deadline {
                "cancelled"
            } else {
                "succeeded"
            });
            let watch = json!({"response": {
                "schema": "homeboy/runner-api-watch-response/v1",
                "api_version": homeboy_runner_contract::RUNNER_API_V1,
                "job_id": id, "events": [], "next_sequence": 0,
                "terminal": true, "terminal_outcome": terminal["status"],
            }});
            for request in held_watch {
                respond(request, watch.clone());
            }
            loop {
                let Some(request) = server.recv_timeout(Duration::from_secs(3)).unwrap() else {
                    break;
                };
                if request.url().contains("/watch?") {
                    respond(request, watch.clone());
                } else {
                    respond(request, json!({"job": terminal}));
                }
            }
            assert!(!missed_deadline, "owner renewal stalled with the watch");
        });

        let result = exec_via_daemon(
            &runner,
            &endpoint,
            None,
            cwd,
            None,
            command,
            Default::default(),
            Default::default(),
            false,
            None,
            None,
            Vec::new(),
            Vec::new(),
            None,
            Some(run_id.to_string()),
            true,
            false,
            false,
            false,
            None,
            None,
            false,
            None,
        );
        daemon.join().unwrap();
        assert_eq!(result.unwrap().0.job.unwrap().status, JobStatus::Succeeded);
    });
}

#[test]
fn attached_exec_cancelled_by_the_daemon_exits_non_zero_with_the_reason() {
    use serde_json::json;

    crate::test_support::with_isolated_home(|_| {
        let workspace = tempfile::tempdir().unwrap();
        let runner = ssh_runner();
        let reason = "attached_exec_owner_abandoned: client heartbeat expired";
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", server.server_addr());
        let runner_id = runner.id.clone();
        let daemon = std::thread::spawn(move || {
            fn respond(request: tiny_http::Request, body: Value) {
                let _ = request.respond(tiny_http::Response::from_string(
                    json!({"success": true, "data": {"body": body}}).to_string(),
                ));
            }
            let submit = server
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap();
            assert_eq!(submit.url(), "/exec");
            let id = uuid::Uuid::new_v4().to_string();
            let running = json!({
                "id": id, "operation": "runner.exec", "status": "running", "target_runner_id": runner_id,
                "created_at_ms": 1, "updated_at_ms": 1, "started_at_ms": 1, "event_count": 0, "artifacts": []
            });
            respond(submit, json!({"job": running}));
            // The daemon cancels the attached job while the controller waits.
            let mut cancelled = running;
            cancelled["status"] = json!("cancelled");
            cancelled["finished_at_ms"] = json!(2);
            cancelled["updated_at_ms"] = json!(2);
            cancelled["stale_reason"] = json!(reason);
            let watch = json!({"response": {
                "schema": "homeboy/runner-api-watch-response/v1",
                "api_version": homeboy_runner_contract::RUNNER_API_V1,
                "job_id": id, "events": [], "next_sequence": 0,
                "terminal": true, "terminal_outcome": "cancelled",
            }});
            while let Some(request) = server.recv_timeout(Duration::from_secs(3)).unwrap() {
                if request.url().contains("/watch?") {
                    respond(request, watch.clone());
                } else {
                    respond(request, json!({"job": cancelled}));
                }
            }
        });

        let (output, exit_code) = exec_via_daemon(
            &runner,
            &endpoint,
            None,
            workspace.path().display().to_string(),
            None,
            vec!["sleep".to_string(), "3600".to_string()],
            Default::default(),
            Default::default(),
            false,
            None,
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
            false,
            false,
            false,
            false,
            None,
            None,
            false,
            None,
        )
        .expect("attached exec reports the daemon cancellation");
        daemon.join().unwrap();

        assert_ne!(exit_code, 0);
        assert_eq!(output.exit_code, exit_code);
        assert_eq!(
            output.job.as_ref().map(|job| job.status),
            Some(JobStatus::Cancelled)
        );
        assert!(
            output.stderr.contains(reason),
            "stderr must name the cancellation reason: {}",
            output.stderr
        );
    });
}

#[test]
fn watch_follow_resumes_a_dropped_connection_without_losing_events() {
    crate::test_support::with_isolated_home(|_| {
        allow_unauthenticated_loopback_broker();
        let _timeout = EnvVarGuard::set(RUNNER_EXEC_WAIT_TIMEOUT_ENV, "0");
        let _cancel = EnvVarGuard::unset(RUNNER_CANCEL_ON_WAIT_TIMEOUT_ENV);
        let workspace = tempfile::tempdir().expect("workspace");
        let resume = workspace.path().join("resume");
        let release = workspace.path().join("release");
        let _resume_on_drop = ReleaseBlockedWorkload(resume.clone());
        let _release_on_drop = ReleaseBlockedWorkload(release.clone());
        let daemon_url = loopback_broker_daemon();
        let client = daemon_client();
        let job_id = start_direct_daemon_job(
            &daemon_url,
            workspace.path(),
            vec![
                "sh".to_string(),
                "-c".to_string(),
                format!(
                    "{}; while [ ! -e \"$1\" ] && [ -d \"${{1%/*}}\" ]; do sleep 0.01; done; {}; {}; while [ ! -e \"$2\" ] && [ -d \"${{2%/*}}\" ]; do sleep 0.01; done",
                    progress_frame("one"),
                    progress_frame("three"),
                    progress_frame("four"),
                ),
                "sh".to_string(),
                resume.display().to_string(),
                release.display().to_string(),
            ],
        );
        wait_for_progress_event(&client, &daemon_url, &job_id, "one");
        let job_uuid = uuid::Uuid::parse_str(&job_id).expect("valid job id");

        // Read the first page, then lose the endpoint.
        let mut follow = DaemonWatchFollow::default();
        let mut followed = Vec::new();
        let (first, _) = fetch_daemon_watch_resilient_with_endpoint_reload(
            &client,
            &daemon_url,
            &job_id,
            follow.cursor,
            || Ok(None),
        )
        .expect("first watch page");
        followed.extend(follow.absorb(job_uuid, &first).expect("absorb first page"));
        assert!(followed.len() >= 2, "first page: {first:?}");

        // Events land while the connection is down. The retry goes through a
        // dead endpoint and recover over the reloaded one, repeating the read
        // from the same cursor.
        std::fs::write(&resume, "resume").expect("resume workload");
        let fourth = wait_for_progress_event(&client, &daemon_url, &job_id, "four");
        let unavailable = std::net::TcpListener::bind("127.0.0.1:0").expect("dead listener");
        let dead_endpoint = format!("http://{}", unavailable.local_addr().expect("dead address"));
        drop(unavailable);
        let reloads = AtomicUsize::new(0);
        let (resumed, endpoint) = fetch_daemon_watch_resilient_with_endpoint_reload(
            &client,
            &dead_endpoint,
            &job_id,
            follow.cursor,
            || {
                reloads.fetch_add(1, Ordering::SeqCst);
                Ok(Some(daemon_url.clone()))
            },
        )
        .expect("resumed watch page");
        assert_eq!(endpoint, daemon_url);
        assert!(reloads.load(Ordering::SeqCst) >= 1);
        followed.extend(
            follow
                .absorb(job_uuid, &resumed)
                .expect("absorb resumed page"),
        );
        let followed = event_sequences(&followed);
        assert!(followed.contains(&fourth));

        // Releasing the child does not mean the daemon has terminalized it.
        // Like the production caller, wait for terminality before reading the
        // terminal log.
        std::fs::write(&release, "release").expect("release workload");
        wait_for_terminal_daemon_job(&client, &daemon_url, &job_id);
        let (events, _) =
            DaemonWatchFollow::terminal_log(&client, &daemon_url, &job_id, || Ok(None))
                .expect("terminal event log");
        let full_log = fetch_daemon_events(&client, &daemon_url, &job_id).expect("full log");
        let expected = event_sequences(&full_log);
        assert_eq!(event_sequences(&events), expected);
        // The pages followed live are the log's prefix, in order.
        assert_eq!(followed[..], expected[..followed.len()]);
        let followed = event_sequences(&events);
        assert!(followed.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(followed.contains(&fourth));
        // No page was counted twice.
        assert_eq!(
            followed.len(),
            followed
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        );
    });
}

/// A long wait holds one watch page, not the job's event log: the follow's
/// retained heap stays flat however many pages and events it absorbs
/// (#20421). Before, it kept every event and the wait loop cloned and
/// redacted the whole log each tick, growing ~11 KB per 8 KB page.
#[test]
fn watch_follow_retained_memory_does_not_grow_with_polls_or_events() {
    use homeboy_runner_contract::{RunnerApiWatchResponse, RunnerApiWatchedEvent};
    let job_id = uuid::Uuid::new_v4();
    let page = |tick: u64| RunnerApiWatchResponse {
        schema: homeboy_runner_contract::RUNNER_API_WATCH_RESPONSE_SCHEMA.to_string(),
        api_version: homeboy_runner_contract::RUNNER_API_V1,
        job_id: job_id.to_string(),
        events: (1..=4)
            .map(|offset| RunnerApiWatchedEvent {
                sequence: tick * 4 + offset,
                kind: "progress".to_string(),
                timestamp_ms: tick,
                message: None,
                data: Some(serde_json::json!({
                    "phase": "command_output",
                    "stderr": false,
                    "text": "x".repeat(2048),
                })),
            })
            .collect(),
        next_sequence: tick * 4 + 4,
        terminal: false,
        terminal_outcome: None,
        failure: None,
    };
    let mut follow = DaemonWatchFollow::default();
    let mut retained_after = |ticks: std::ops::Range<u64>| {
        for tick in ticks {
            let response = page(tick);
            let events = follow.absorb(job_id, &response).expect("absorb page");
            assert_eq!(
                event_sequences(&events),
                (tick * 4 + 1..=tick * 4 + 4).collect::<Vec<_>>()
            );
        }
        crate::test_support::thread_heap_bytes()
    };
    let early = retained_after(0..10);
    let late = retained_after(10..1_000);
    assert_eq!(follow.cursor, 4_000);
    // 990 more pages carry ~8 MB of events; the follow keeps none of them.
    assert!(
        late - early < 64 * 1024,
        "follow retained {} bytes across 990 pages",
        late - early
    );
}
