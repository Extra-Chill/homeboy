use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::notification_payload::NotifyEventKind;
use crate::notification_route::{self, NotificationRoute};
use crate::notification_route_resolver::resolve_from_cli_or_env_with_evidence as resolve;
use crate::notify::{self, NotifyEvent};
use crate::notify_outbox;
use crate::observation::{NewRunRecordBuilder, ObservationStore, RunStatus};
use crate::test_support::{with_isolated_home, EnvVarGuard};

use super::super::{completion_notify_pass, completion_tracker::CompletionTracker};

const THREAD: &str = "HOMEBOY_SESSION_THREAD_ID";
const COMMAND: &str = "HOMEBOY_SESSION_SEND_COMMAND";
const URL: &str = "HOMEBOY_SESSION_SEND_URL";
const TOKEN: &str = "HOMEBOY_SESSION_SEND_TOKEN";
const TOKEN_FILE: &str = "HOMEBOY_SESSION_SEND_TOKEN_FILE";
const THREADS: [&str; 2] = [
    "wordpress:example:52ae036f-809a-4df1-9dc9-82c0cc7fd012",
    "234567890123456789",
];

fn start_run(store: &ObservationStore, thread: &str) -> (String, NotificationRoute) {
    let _session = EnvVarGuard::set(THREAD, thread);
    let route = resolve(None, None).unwrap().route.expect("session route");
    let run = notification_route::with_current(Some(route.clone()), || {
        store
            .start_run(NewRunRecordBuilder::new("command").build())
            .unwrap()
    });
    assert_eq!(
        NotificationRoute::from_metadata(&run.metadata_json),
        Some(route.clone())
    );
    (run.id, route)
}

#[cfg(unix)]
#[test]
fn session_command_delivers_each_originating_thread_once() {
    with_isolated_home(|home| {
        let _url = EnvVarGuard::unset(URL);
        let _delivering = EnvVarGuard::set(THREAD, "different-session");
        let script = home.path().join("sender");
        let log = home.path().join("sender-log");
        std::fs::write(&script, "[ \"$#\" = 5 ] && [ \"$1\" = send ] && [ \"$2\" = --thread ] && [ \"$4\" = --prompt ] || exit 2\nprintf '%s\\n' \"$3\" >> \"$HOME/sender-log\"\nprintf '%s' \"$5\" > \"$HOME/prompt\"\n").unwrap();
        let _sender = EnvVarGuard::unset(COMMAND);
        let mut config = crate::defaults::load_config();
        config.notifications.default_transport = Some("unused.default".to_string());
        config
            .notifications
            .transport_env
            .insert(COMMAND.to_string(), format!("sh {} send", script.display()));
        crate::defaults::save_config(&config).unwrap();
        let store = ObservationStore::open_initialized().unwrap();
        let mut tracker = CompletionTracker::default();
        for thread in THREADS {
            let (id, route) = start_run(&store, thread);
            for kind in [
                NotifyEventKind::Queued,
                NotifyEventKind::Started,
                NotifyEventKind::Progress,
            ] {
                let event =
                    NotifyEvent::lifecycle(kind, &id, kind.as_str()).with_route(Some(&route));
                assert!(notify::dispatch(&event).skipped());
            }
            completion_notify_pass(&mut tracker, || false);
            store
                .finish_run(&id, RunStatus::Pass, Some(json!({})))
                .unwrap();
            completion_notify_pass(&mut tracker, || false);
            completion_notify_pass(&mut tracker, || false);
            let prompt = std::fs::read_to_string(home.path().join("prompt")).unwrap();
            assert!(
                prompt.contains("Status: pass") && prompt.contains(&id),
                "{prompt}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(log)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            THREADS
        );
        assert!(notify_outbox::pending_entries().is_empty());
    });
}

#[cfg(unix)]
#[test]
fn detached_lab_review_delivers_one_session_outcome_between_polls() {
    with_isolated_home(|home| {
        let _url = EnvVarGuard::unset(URL);
        let _delivering = EnvVarGuard::set(THREAD, "different-session");
        let script = home.path().join("sender");
        let log = home.path().join("sender-log");
        std::fs::write(
            &script,
            "printf '%s\\n' \"$2\" >> \"$HOME/sender-log\"\nprintf '%s' \"$4\" > \"$HOME/prompt\"\n",
        )
        .unwrap();
        let _sender = EnvVarGuard::set(COMMAND, format!("sh {}", script.display()));
        let route = resolve(Some("session"), Some(THREADS[0]))
            .unwrap()
            .route
            .unwrap();
        let store = ObservationStore::open_initialized().unwrap();
        let mut tracker = CompletionTracker::default();
        completion_notify_pass(&mut tracker, || false);

        // The detached controller's lifecycle row is an agent-task wrapper,
        // even though the actual job is a plain review lint, not a Cook.
        let run = store
            .start_run(NewRunRecordBuilder::new("agent-task").build())
            .unwrap();
        let mut metadata = json!({super::super::GENERIC_LAB_COMMAND_METADATA_KEY: "review lint"});
        route.insert_into_metadata(&mut metadata);
        store
            .finish_run(&run.id, RunStatus::Pass, Some(metadata))
            .unwrap();

        completion_notify_pass(&mut tracker, || false);
        completion_notify_pass(&mut tracker, || false);
        assert_eq!(
            std::fs::read_to_string(log).unwrap(),
            format!("{}\n", THREADS[0])
        );
        let prompt = std::fs::read_to_string(home.path().join("prompt")).unwrap();
        assert!(
            prompt.contains("Status: pass") && prompt.contains(&run.id),
            "{prompt}"
        );
        assert!(store.is_notification_delivered(&run.id).unwrap());
    });
}

#[test]
fn session_http_delivers_outcomes_and_retries_the_stored_thread() {
    with_isolated_home(|home| {
        let _command = EnvVarGuard::unset(COMMAND);
        let _token = EnvVarGuard::unset(TOKEN);
        let _delivering = EnvVarGuard::set(THREAD, "different-session");
        let token_file = home.path().join("sender-token");
        std::fs::write(&token_file, "session-secret\n").unwrap();
        let _token_file = EnvVarGuard::set(TOKEN_FILE, &token_file);
        let store = ObservationStore::open_initialized().unwrap();
        let mut tracker = CompletionTracker::default();
        for (thread, status, body) in [
            (THREADS[0], 201, "{}\n{\"exit\":0}\n"),
            (THREADS[1], 204, ""),
        ] {
            let (endpoint, request) = serve_session(status, body);
            let _url = EnvVarGuard::set(URL, endpoint);
            let (id, _) = start_run(&store, thread);
            completion_notify_pass(&mut tracker, || false);
            store.finish_run(&id, RunStatus::Pass, None).unwrap();
            completion_notify_pass(&mut tracker, || false);
            completion_notify_pass(&mut tracker, || false);
            assert_session_request(request.join().unwrap(), thread, &id);
            assert!(notify_outbox::pending_entries().is_empty());
        }

        let (endpoint, request) = serve_session(200, "{\"exit\":7}\n");
        let _url = EnvVarGuard::set(URL, &endpoint);
        let (id, route) = start_run(&store, THREADS[0]);
        completion_notify_pass(&mut tracker, || false);
        store.finish_run(&id, RunStatus::Pass, None).unwrap();
        completion_notify_pass(&mut tracker, || false);
        assert_session_request(request.join().unwrap(), THREADS[0], &id);
        let pending = notify_outbox::pending_entries();
        assert_eq!(pending.len(), 1);
        assert!(pending[0]
            .last_error
            .as_deref()
            .unwrap()
            .contains("exit status 7"));

        for status in [401, 403] {
            let (endpoint, request) = serve_session(status, "session-secret");
            let _url = EnvVarGuard::set(URL, &endpoint);
            let outcome = notify::dispatch(&NotifyEvent::run_completed_with_route(
                &id,
                "pass",
                Some(&route),
            ));
            assert!(!outcome.delivered);
            assert_eq!(
                outcome.result.as_ref().unwrap()["error"]["kind"],
                "auth_error"
            );
            let output = serde_json::to_string(&outcome).unwrap();
            for secret in ["session-secret", token_file.to_str().unwrap(), &endpoint] {
                assert!(!output.contains(secret));
            }
            assert_session_request(request.join().unwrap(), THREADS[0], &id);
        }

        let (endpoint, request) = serve_session(200, "{\"exit\":0}\n");
        let _url = EnvVarGuard::set(URL, endpoint);
        let now = chrono::Utc::now() + chrono::Duration::minutes(2);
        assert_eq!(notify_outbox::drain(now).delivered, 1);
        assert_session_request(request.join().unwrap(), THREADS[0], &id);
        assert_eq!(notify_outbox::drain(now).delivered, 0);
    });
}

#[test]
fn session_rejects_invalid_attribution_without_echoing_it() {
    with_isolated_home(|_| {
        let _sender = EnvVarGuard::set(COMMAND, "sender");
        for thread in [
            "private-destination\n".to_string(),
            "private-destination".repeat(300),
        ] {
            let _session = EnvVarGuard::set(THREAD, &thread);
            let error = resolve(None, None).unwrap_err();
            assert!(!format!("{error:?}").contains("private-destination"));
        }
    });
}

fn assert_session_request(request: Value, thread: &str, run_id: &str) {
    assert_eq!(request["options"]["thread"], thread);
    assert!(request["options"]["prompt"]
        .as_str()
        .unwrap()
        .contains(run_id));
}

fn serve_session(status: u16, body: &'static str) -> (String, std::thread::JoinHandle<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/send", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(connection) => break connection,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("no session request: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut headers = String::new();
        while reader.read_line(&mut headers).unwrap() != 0 && !headers.ends_with("\r\n\r\n") {}
        let headers = headers.to_ascii_lowercase();
        assert!(headers.starts_with("post /send http/"));
        assert!(headers.contains("\r\nauthorization: bearer session-secret\r\n"));
        let length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut request = vec![0; length];
        reader.read_exact(&mut request).unwrap();
        write!(
            stream,
            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        serde_json::from_slice(&request).unwrap()
    });
    (endpoint, handle)
}
