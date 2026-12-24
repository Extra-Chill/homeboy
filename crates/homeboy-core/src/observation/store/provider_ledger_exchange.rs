//! The ledger of provider executions in an agent-task run another machine
//! served. A controller and its runner are upgraded at different times, so a
//! build older than the typed ledger may write it, or read it, in run metadata.

use serde_json::{json, Value};

use super::run_payload_migration::{provider_ledger_sql, LEDGER, LEDGER_KEYS};
use super::ObservationStore;
use crate::Result;

/// Serve the ledger of `run` where a controller older than the typed ledger
/// reads it; it would otherwise count no provider executions at all.
pub fn serve_provider_ledger_to_older_controllers(run: &mut Value) {
    let Some(mut entries) = run.pointer(&format!("/{LEDGER}/entries")).cloned() else {
        return;
    };
    for entry in entries.as_array_mut().into_iter().flatten() {
        let task = entry["task_id"].as_str().unwrap_or_default();
        entry["key"] = json!(format!("{task}:{}", entry["attempt"]));
    }
    if let Some(metadata) = run.get_mut("metadata").and_then(Value::as_object_mut) {
        metadata.insert(LEDGER_KEYS[0].0.to_string(), entries);
    }
}

impl ObservationStore {
    /// Read the ledger of a received `run` from either place into the typed
    /// one. Returns whether it could: a ledger that cannot be read stays where
    /// it was.
    pub fn accept_served_provider_ledger(&self, run: &mut Value) -> Result<bool> {
        let key = LEDGER_KEYS[0].0;
        let served = |run: &Value| run["metadata"].get(key).is_some();
        if !served(run) {
            return Ok(true);
        }
        if run.get(LEDGER).is_none_or(Value::is_null) {
            let mut document = json!({ "agent_task_run": run.take() });
            let moved = self.move_whole(&mut document, LEDGER, &LEDGER_KEYS, provider_ledger_sql);
            *run = document["agent_task_run"].take();
            moved?;
        }
        if run.get(LEDGER).is_none_or(Value::is_null) {
            return Ok(false);
        }
        if let Some(metadata) = run["metadata"].as_object_mut() {
            metadata.remove(key);
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::with_isolated_home;

    /// A controller older than the typed ledger still finds it, and one that
    /// knows it keeps a single copy.
    #[test]
    fn a_served_run_has_its_provider_ledger_where_older_controllers_read_it() {
        with_isolated_home(|_| {
            let entry = json!({ "task_id": "task", "attempt": 2, "state": "succeeded" });
            let record = json!({ "metadata": {}, LEDGER: { "entries": [entry] } });
            let store = ObservationStore::open_initialized().unwrap();
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("agent-task")
                        .metadata(json!({ "agent_task_run": record }))
                        .build(),
                )
                .unwrap();
            let served = crate::http_api::handle(crate::http_api::HttpApiRequest {
                method: crate::http_api::HttpMethod::Get,
                path: format!("/runs/{}", run.id),
                body: None,
            })
            .unwrap();
            let served = serde_json::to_value(served).unwrap();
            let mut served = served["body"]["run"]["metadata"]["agent_task_run"].clone();
            let mut older = entry.clone();
            older["key"] = json!("task:2");
            assert_eq!(served["metadata"], json!({ LEDGER_KEYS[0].0: [older] }));

            assert!(store.accept_served_provider_ledger(&mut served).unwrap());
            assert_eq!(served, record);
        });
    }

    /// A runner older than the typed ledger serves it in metadata only. It is
    /// read from there, and one that cannot be read is reported, not dropped.
    #[test]
    fn a_ledger_served_by_an_older_runner_is_read_or_refused() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().unwrap();
            let entry = json!({
                "task_id": "task", "attempt": 1, "backend": "pi", "state": "failed",
                "started_at": "2020-01-01T00:00:00Z", "owner_identity": "run:task:1",
                "execution_identity": "run:task:1:execution",
            });
            let mut older = entry.clone();
            older["key"] = json!("task:1");
            older["owner_pid"] = json!(1);
            let mut served = json!({ "metadata": { LEDGER_KEYS[0].0: [older] } });
            assert!(store.accept_served_provider_ledger(&mut served).unwrap());
            assert_eq!(
                served,
                json!({ "metadata": {}, LEDGER: { "entries": [entry] } })
            );

            older["state"] = json!("paused");
            let unreadable = json!({ "metadata": { LEDGER_KEYS[0].0: [older] } });
            let mut served = unreadable.clone();
            assert!(!store.accept_served_provider_ledger(&mut served).unwrap());
            assert_eq!(served, unreadable);

            let mut without = json!({ "metadata": {} });
            assert!(store.accept_served_provider_ledger(&mut without).unwrap());
            assert_eq!(without, json!({ "metadata": {} }));
        });
    }
}
