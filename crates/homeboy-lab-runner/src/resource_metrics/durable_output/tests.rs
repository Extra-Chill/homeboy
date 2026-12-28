use std::fs::OpenOptions;
use std::io::Write;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::*;
use crate::progress::RUNNER_PROGRESS_SCHEMA;
use crate::resource_metrics::HEARTBEAT_INTERVAL;

fn frame(item: &str) -> String {
    format!(
        "{PROGRESS_LINE_PREFIX}{}\n",
        json!({"schema": RUNNER_PROGRESS_SCHEMA, "phase": "working", "current_item": item})
    )
}

struct OutputFixture {
    dir: tempfile::TempDir,
    events: Arc<Mutex<Vec<Value>>>,
}

impl OutputFixture {
    fn new(secrets: Option<&[String]>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        File::create(runner_exec_job::stdout_path(dir.path())).unwrap();
        File::create(runner_exec_job::stderr_path(dir.path())).unwrap();
        if let Some(secrets) = secrets {
            runner_exec_job::write_redaction_values(dir.path(), secrets).unwrap();
        }
        Self {
            dir,
            events: Arc::default(),
        }
    }

    fn sink(&self) -> RunnerCommandProgressSink {
        let events = Arc::clone(&self.events);
        Arc::new(move |event| {
            events.lock().unwrap().push(event);
            Ok(())
        })
    }

    fn append(&self, text: &str) {
        OpenOptions::new()
            .append(true)
            .open(runner_exec_job::stdout_path(self.dir.path()))
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    fn resume(&self) -> DurableOutput {
        DurableOutput::resume(
            self.dir.path(),
            std::process::id(),
            Duration::ZERO,
            self.sink(),
        )
    }

    fn items(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| event["current_item"].as_str().map(str::to_owned))
            .collect()
    }
}

#[test]
fn re_adoption_records_missed_progress_once() {
    let output = OutputFixture::new(Some(&[]));
    let mut original = DurableOutput::start(
        output.dir.path(),
        std::process::id(),
        Instant::now(),
        output.sink(),
    );
    DurableOutput::initialize_position(output.dir.path());
    let partial = frame("during");
    output.append(&frame("before"));
    output.append(partial.trim_end_matches('\n'));
    original.poll(false, None);
    assert_eq!(output.items(), ["before"]);
    drop(original);

    output.append("\n");
    let mut adopted = output.resume();
    adopted.poll(false, None);
    assert_eq!(output.items(), ["before", "during"]);
    output.append(&format!("{}first\r\npartial", frame("after")));
    adopted.poll(false, None);
    assert_eq!(output.items(), ["before", "during", "after"]);
    assert_eq!(output.events.lock().unwrap()[3]["text"], "first\r\n");
    adopted.poll(true, None);
    adopted.poll(true, None);
    let events = output.events.lock().unwrap();
    assert_eq!(events.len(), 5);
    assert_eq!(events[4]["text"], "partial");
    assert_eq!(events[4]["stderr"], false);
}

#[test]
fn a_child_without_a_saved_position_resumes_from_its_latest_progress() {
    let output = OutputFixture::new(Some(&[]));
    output.append(&format!(
        "old text\n{}{}{}",
        frame("old"),
        frame("latest"),
        frame("fragment").trim_end_matches('\n')
    ));
    let mut adopted = output.resume();
    adopted.poll(false, None);
    assert_eq!(output.items(), ["latest"]);
    assert_eq!(output.events.lock().unwrap().len(), 1);
    output.append(&format!("\n{}", frame("new")));
    adopted.poll(false, None);
    assert_eq!(output.items(), ["latest", "new"]);
    assert_eq!(output.events.lock().unwrap().len(), 2);
}

#[test]
fn re_adopted_progress_is_redacted() {
    let secret = "sample-\"secret";
    for secrets in [Some([secret.to_string()]), None] {
        let output = OutputFixture::new(secrets.as_ref().map(|values| values.as_slice()));
        DurableOutput::initialize_position(output.dir.path());
        output.append(&format!("{}plain {secret}\n", frame(secret)));
        let mut adopted = output.resume();
        // Make a heartbeat due without sleeping through another real interval.
        adopted.heartbeat.last -= HEARTBEAT_INTERVAL;
        adopted.poll(false, None);
        let events = output.events.lock().unwrap();
        assert_eq!(events[0]["phase"], "heartbeat");
        if secrets.is_some() {
            assert_eq!(events.len(), 3);
            assert_eq!(events[1]["current_item"], "[REDACTED]");
            assert_eq!(events[2]["text"], "plain [REDACTED]\n");
        } else {
            assert_eq!(events.len(), 1);
        }
    }
}
