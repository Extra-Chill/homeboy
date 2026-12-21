use std::time::{Duration, Instant};

use homeboy_core::api_jobs::JobStore;
use homeboy_core::daemon::schema_drain::SchemaDrain;
use homeboy_core::error::{Error, Result};

use super::admission::{with_controller_upgrade_admission, SchemaChangeWork};

pub(super) struct Admission {
    timeout: Option<Duration>,
    pub(super) pause: Option<SchemaDrain>,
}

impl Admission {
    pub(super) fn new(timeout: Option<Duration>) -> Self {
        Self {
            timeout,
            pause: None,
        }
    }

    pub(super) fn wait_requested(&self) -> bool {
        self.timeout.is_some()
    }

    pub(super) fn admit(
        &mut self,
        schema: Option<i64>,
        phase: &mut dyn FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        // Compare against the schema the store records, not this binary's:
        // a controller behind its store must still admit a matching candidate.
        let store = homeboy_core::observation::store::status()?;
        if store.exists && store.schema_version > 0 && schema == Some(store.schema_version) {
            return Ok(());
        }
        let store_path = std::path::PathBuf::from(&store.path);
        let pause = SchemaDrain::begin()?;
        let started = Instant::now();
        if self.timeout.is_some() {
            phase("draining_schema_work")?;
        }
        let mut last_report = None;
        loop {
            let live = live_work(&store_path, self.timeout.is_some())?;
            if live.is_empty() {
                pause.verify_resident_support()?;
                self.pause = Some(pause);
                return Ok(());
            }
            let remaining = self
                .timeout
                .map(|timeout| timeout.saturating_sub(started.elapsed()));
            match remaining {
                Some(remaining) if !remaining.is_zero() => {
                    if last_report
                        .is_none_or(|last: Instant| last.elapsed() >= Duration::from_secs(5))
                    {
                        eprintln!("[upgrade] draining observation schema work: {} blocker(s), {}s remaining", live.len(), remaining.as_secs());
                        last_report = Some(Instant::now());
                    }
                    std::thread::sleep(remaining.min(Duration::from_millis(250)));
                }
                _ => return Err(schema_change_error(schema, live, self.timeout)),
            }
        }
    }
}

fn live_work(store_path: &std::path::Path, draining: bool) -> Result<Vec<SchemaChangeWork>> {
    // Read runs first so a finishing run that handed off to a job is still
    // represented by the subsequent job snapshot.
    let mut live =
        with_controller_upgrade_admission(|provider| provider.non_terminal_work(draining))?;
    live.extend(
        JobStore::upgrade_work_at_path(store_path)?
            .into_iter()
            .filter(|work| !draining || work.in_flight)
            .map(|work| SchemaChangeWork {
                id: work.job.id.to_string(),
                operation: work.job.operation,
                linked_run_id: work.linked_run_id,
                inspect_command: format!("homeboy daemon jobs show {}", work.job.id),
            }),
    );
    Ok(live)
}

fn schema_change_error(
    schema: Option<i64>,
    live: Vec<SchemaChangeWork>,
    timeout: Option<Duration>,
) -> Error {
    let target = schema.map_or_else(
        || "an unknown version".to_string(),
        |schema| schema.to_string(),
    );
    let cause = if timeout.is_some() {
        format!("observation schema drain to {target} timed out with {} blocker(s); no binaries were replaced", live.len())
    } else {
        format!("observation schema change to {target} would hide live work ({} blocker(s)); no binaries were replaced; retry with --drain to wait for in-flight work", live.len())
    };
    eprintln!("[upgrade] {cause}");
    for work in &live {
        let linked = work
            .linked_run_id
            .as_ref()
            .map(|id| format!(", linked run: {id}"))
            .unwrap_or_default();
        eprintln!(
            "[upgrade] {} ({}{}): {}",
            work.id, work.operation, linked, work.inspect_command
        );
    }
    let mut error =
        Error::validation_invalid_argument("controller_upgrade", cause.clone(), None, None);
    error.details["kind"] = serde_json::json!("schema_change");
    error.details["cause"] = serde_json::json!(cause);
    error.details["live_work"] = serde_json::json!(live);
    if let Some(timeout) = timeout {
        error.details["budget_ms"] = serde_json::json!(timeout.as_millis());
    }
    error
}
