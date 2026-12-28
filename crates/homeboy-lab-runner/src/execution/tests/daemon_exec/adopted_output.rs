use std::fs;
use std::net::TcpListener;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

use homeboy_core::daemon::{serve_listener, DaemonState};
use serde_json::Value;

use super::{create_lab_local_runner, direct_submission, register_driver};
use crate::progress::{RUNNER_PROGRESS_LINE_PREFIX, RUNNER_PROGRESS_SCHEMA};

const SERVE_PROBE: &str = "HOMEBOY_TEST_SERVE_ADOPTED_OUTPUT";

#[test]
fn adopted_output_daemon_probe() {
    if std::env::var_os(SERVE_PROBE).is_some() {
        register_driver();
        serve_listener(TcpListener::bind("127.0.0.1:0").unwrap()).unwrap();
    }
}

struct Daemon(Child);

impl Daemon {
    fn start(client: &reqwest::blocking::Client, process_limit: &str) -> (Self, String) {
        let daemon = Self(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &homeboy_core::test_support::harness_test_name(
                        module_path!(),
                        "adopted_output_daemon_probe",
                    ),
                    "--nocapture",
                ])
                .env(SERVE_PROBE, "1")
                .env(
                    homeboy_runner_contract::PROCESS_COUNT_LIMIT_ENV,
                    process_limit,
                )
                .env_remove(homeboy_runner_contract::PROCESS_COUNT_CEILING_ENV)
                .env(homeboy_runner_contract::RSS_LIMIT_ENV, u64::MAX.to_string())
                .spawn()
                .unwrap(),
        );
        let state_file = homeboy_core::paths::daemon_state_file().unwrap();
        let url = wait_for("daemon readiness", Duration::from_secs(20), || {
            let state: DaemonState = serde_json::from_slice(&fs::read(&state_file).ok()?).ok()?;
            if state.pid != daemon.0.id() {
                return None;
            }
            let url = format!("http://{}", state.address);
            client
                .get(format!("{url}/capabilities"))
                .send()
                .ok()?
                .error_for_status()
                .ok()?;
            Some(url)
        });
        (daemon, url)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for<T>(what: &str, budget: Duration, mut read: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + budget;
    loop {
        if let Some(value) = read() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn submit(client: &reqwest::blocking::Client, url: &str, submission: Value) -> String {
    let response: Value = client
        .post(format!("{url}/exec"))
        .json(&submission)
        .send()
        .unwrap()
        .json()
        .unwrap();
    response["data"]["body"]["job"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("submit: {response}"))
        .to_owned()
}

fn get_job(client: &reqwest::blocking::Client, url: &str, job: &str, suffix: &str) -> Value {
    client
        .get(format!("{url}/jobs/{job}{suffix}"))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn a_re_adopted_child_over_its_limits_is_stopped_with_the_violation() {
    check_saved_process_limit("8", "8");
}

#[cfg(target_os = "linux")]
#[test]
fn a_re_adopted_child_uses_the_limits_it_started_with() {
    check_saved_process_limit("8", "128");
}

#[cfg(target_os = "linux")]
fn check_saved_process_limit(original_limit: &str, replacement_limit: &str) {
    let _home = create_lab_local_runner();
    let gates = tempfile::tempdir().unwrap();
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let (old, url) = Daemon::start(&client, original_limit);
    let script = r#"cd "$1" || exit 1
printf '%s\n' 'ready to burst'
while [ -d "$1" ] && [ ! -f burst ]; do sleep 0.05; done
[ -f burst ] || exit 0
for n in 1 2 3 4 5 6 7 8 9 10; do sleep 25 & done
wait
"#;
    let job = submit(
        &client,
        &url,
        direct_submission(
            vec![
                "/bin/sh",
                "-c",
                script,
                "probe",
                gates.path().to_str().unwrap(),
            ],
            "adopted-resource-guard",
        ),
    );
    let budget = Duration::from_secs(20);
    wait_for("old daemon following the child", budget, || {
        let events = get_job(&client, &url, &job, "/events");
        events["data"]["body"]["events"]
            .as_array()?
            .iter()
            .any(|event| {
                event["data"]["phase"] == "command_output"
                    && event["data"]["text"] == "ready to burst\n"
            })
            .then_some(())
    });
    drop(old);
    let (_new, url) = Daemon::start(&client, replacement_limit);
    fs::write(gates.path().join("burst"), "").unwrap();
    let finished = wait_for("resource guard failure", budget, || {
        let response = get_job(&client, &url, &job, "");
        let job = &response["data"]["body"]["job"];
        (job["status"] != "running").then(|| job.clone())
    });
    assert_eq!(finished["status"], "failed");
    assert_ne!(
        finished["error"],
        "runner exec child exited while no daemon supervised it and left no exit record"
    );
    let events = get_job(&client, &url, &job, "/events");
    let result = events["data"]["body"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["kind"] == "result")
        .expect("guard result");
    let violation = homeboy_runner_contract::find_resource_guard_stop(&result["data"])
        .expect("standard resource guard violation")
        .violation;
    assert_eq!(violation.reason, "process_count_limit_exceeded");
    assert_eq!(
        violation.process_count_limit,
        original_limit.parse::<u64>().unwrap()
    );
    assert!(violation.process_count > violation.process_count_limit);
    let error = events["data"]["body"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["kind"] == "error")
        .expect("guard error");
    assert_eq!(error["message"], violation.operator_message());
}

#[test]
fn a_re_adopted_child_keeps_reporting_progress_and_heartbeats() {
    let _home = create_lab_local_runner();
    let gates = tempfile::tempdir().unwrap();
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let (old, url) = Daemon::start(&client, "128");
    let script = format!(
        r#"cd "$1" || exit 1
printf '%s\n' '{RUNNER_PROGRESS_LINE_PREFIX}{{"schema":"{RUNNER_PROGRESS_SCHEMA}","phase":"before"}}'
while [ -d "$1" ] && [ ! -f advance ]; do sleep 0.05; done
printf '%s\n' '{RUNNER_PROGRESS_LINE_PREFIX}{{"schema":"{RUNNER_PROGRESS_SCHEMA}","phase":"after"}}'
printf '%s\n' 'new stderr' >&2
while [ -d "$1" ] && [ ! -f finish ]; do sleep 0.05; done
"#
    );
    let submission = direct_submission(
        vec![
            "/bin/sh",
            "-c",
            &script,
            "probe",
            gates.path().to_str().unwrap(),
        ],
        "adopted-output",
    );
    let job = submit(&client, &url, submission);
    let get = |url: &str, suffix: &str| get_job(&client, url, &job, suffix);
    let wait_for_events = |url: &str, what, budget, predicate: &dyn Fn(&[Value]) -> bool| {
        wait_for(what, budget, || {
            let response = get(url, "/events");
            predicate(response["data"]["body"]["events"].as_array().unwrap()).then_some(())
        });
    };
    let phase =
        |event: &Value, name: &str| event["kind"] == "progress" && event["data"]["phase"] == name;
    let ready = Duration::from_secs(20);
    wait_for_events(&url, "original progress", ready, &|events| {
        events.iter().any(|event| phase(event, "before"))
    });
    drop(old);

    let (_new, url) = Daemon::start(&client, "128");
    fs::write(gates.path().join("advance"), "").unwrap();
    wait_for_events(
        &url,
        "new progress, output, and heartbeat",
        Duration::from_secs(50),
        &|events| {
            let Some(after) = events.iter().position(|event| phase(event, "after")) else {
                return false;
            };
            events[after + 1..]
                .iter()
                .any(|event| phase(event, "heartbeat"))
                && events.iter().any(|event| {
                    phase(event, "command_output")
                        && event["data"]["stderr"] == true
                        && event["data"]["text"] == "new stderr\n"
                })
        },
    );
    assert_eq!(get(&url, "")["data"]["body"]["job"]["status"], "running");
    fs::write(gates.path().join("finish"), "").unwrap();
    wait_for_events(&url, "re-adopted result", ready, &|events| {
        events.iter().any(|event| {
            event["kind"] == "result" && event["data"]["recovery"] == "runner_exec_child_readopted"
        })
    });
}
