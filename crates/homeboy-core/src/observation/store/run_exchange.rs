//! Typed fields in an agent-task run another machine served. A controller and
//! its runner are upgraded at different times, so a build older than such a
//! field may write its value, or read it, in run metadata.

use serde_json::{json, Value};

use super::run_payload_migration::{
    controller_record_sql, provider_ledger_sql, Restore, CONTROLLER, CONTROLLER_KEYS, LEDGER,
    LEDGER_KEYS,
};
use super::ObservationStore;
use crate::Result;

const FAILURE: &str = CONTROLLER_KEYS[0].0;
const CLIENT: &str = CONTROLLER_KEYS[6].0;
/// The fields that cross between machines. The runner's own process records
/// the failure and the client of a run; the other controller keys are written
/// and read by the controller alone.
const SERVED: [(&str, &[(&str, &str)], Restore); 2] = [
    (LEDGER, &LEDGER_KEYS, provider_ledger_sql),
    (CONTROLLER, &CONTROLLER_KEYS, controller_record_sql),
];

/// Serve the typed values of `run` where a controller older than them reads
/// them: it would otherwise count no provider executions, let a failed Cook
/// succeed and lose the run's caller.
pub fn serve_run_to_older_controllers(run: &mut Value) {
    let ledger = run
        .pointer(&format!("/{LEDGER}/entries"))
        .cloned()
        .map(|mut entries| {
            for entry in entries.as_array_mut().into_iter().flatten() {
                let task = entry["task_id"].as_str().unwrap_or_default();
                entry["key"] = json!(format!("{task}:{}", entry["attempt"]));
            }
            entries
        });
    let controller = |path: &str| run.pointer(&format!("/{CONTROLLER}/{path}")).cloned();
    let served = [
        (LEDGER_KEYS[0].0, ledger),
        (FAILURE, controller("failure/diagnostic")),
        (CLIENT, controller("client")),
    ];
    if let Some(metadata) = run.get_mut("metadata").and_then(Value::as_object_mut) {
        for (key, value) in served {
            if let Some(value) = value {
                metadata.insert(key.to_string(), value);
            }
        }
    }
}

impl ObservationStore {
    /// Read the typed fields of a received `run` from either place into the
    /// typed one. Returns whether it could: a value that cannot be read stays
    /// where it was.
    pub fn accept_served_run(&self, run: &mut Value) -> Result<bool> {
        let mut readable = true;
        for (field, keys, restore) in SERVED {
            if !keys
                .iter()
                .any(|(key, _)| run["metadata"].get(*key).is_some())
            {
                continue;
            }
            if run.get(field).is_none_or(Value::is_null) {
                let mut document = json!({ "agent_task_run": run.take() });
                let moved = self.move_whole(&mut document, field, keys, restore);
                *run = document["agent_task_run"].take();
                moved?;
            }
            if run.get(field).is_none_or(Value::is_null) {
                readable = false;
                continue;
            }
            if let Some(metadata) = run["metadata"].as_object_mut() {
                for (key, _) in keys {
                    metadata.remove(*key);
                }
            }
        }
        Ok(readable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::with_isolated_home;

    /// A controller older than the typed fields still finds them, and one that
    /// knows them keeps a single copy.
    #[test]
    fn a_served_run_has_its_typed_fields_where_older_controllers_read_them() {
        with_isolated_home(|_| {
            let entry = json!({ "task_id": "task", "attempt": 2, "state": "succeeded" });
            let failure = json!({ "message": "worker stopped", "code": "x" });
            let client = json!({ "caller_context": "sample:session:a" });
            let record = json!({
                "metadata": {}, LEDGER: { "entries": [entry] },
                CONTROLLER: {
                    "failure": { "message": "worker stopped", "diagnostic": failure },
                    "client": client,
                },
            });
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
            assert_eq!(
                served["metadata"],
                json!({ LEDGER_KEYS[0].0: [older], FAILURE: failure, CLIENT: client })
            );

            assert!(store.accept_served_run(&mut served).unwrap());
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
            assert!(store.accept_served_run(&mut served).unwrap());
            assert_eq!(
                served,
                json!({ "metadata": {}, LEDGER: { "entries": [entry] } })
            );

            older["state"] = json!("paused");
            let unreadable = json!({ "metadata": { LEDGER_KEYS[0].0: [older] } });
            let mut served = unreadable.clone();
            assert!(!store.accept_served_run(&mut served).unwrap());
            assert_eq!(served, unreadable);

            let mut without = json!({ "metadata": {} });
            assert!(store.accept_served_run(&mut without).unwrap());
            assert_eq!(without, json!({ "metadata": {} }));
        });
    }
    /// So are the failure and the client a runner older than the typed
    /// controller record serves.
    #[test]
    fn a_controller_failure_served_by_an_older_runner_is_read_or_refused() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().unwrap();
            let failure = json!({
                "message": "refused", "details": { "promotion_pre_apply_refusal": true },
            });
            let client = json!({ "requester": "sample:user:1" });
            let mut served = json!({ "metadata": { FAILURE: failure, CLIENT: client } });
            assert!(store.accept_served_run(&mut served).unwrap());
            assert_eq!(
                served,
                json!({ "metadata": {}, CONTROLLER: {
                    "failure": {
                        "message": "refused", "promotion_pre_apply_refusal": true,
                        "diagnostic": failure,
                    },
                    "client": client,
                }})
            );

            let unreadable = json!({ "metadata": { FAILURE: { "code": "x" }, CLIENT: client } });
            let mut served = unreadable.clone();
            assert!(!store.accept_served_run(&mut served).unwrap());
            assert_eq!(served, unreadable);
        });
    }
}
