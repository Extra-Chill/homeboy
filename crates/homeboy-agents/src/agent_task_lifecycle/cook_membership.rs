use serde::{Deserialize, Serialize};

/// The Cook a run belongs to and which of its attempts the run is. Sealed on
/// the run record, set by its submission and changed only by a transition that
/// registers the run with its Cook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookMembership {
    pub cook_id: String,
    /// `None` until the Cook registers the run as an attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
}

#[cfg(test)]
mod tests {
    use crate::agent_task_lifecycle::{
        status_in_store, AgentTaskLifecycleStore, AgentTaskRunRecord,
    };
    use homeboy_lifecycle_contract::RunExecutionState;
    use rusqlite::{params, Connection};
    use serde_json::{json, Value};

    #[test]
    fn cooks_recorded_under_metadata_keys_keep_their_identity() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = AgentTaskLifecycleStore::new(context.path_roots());
        let runs = [
            ("published-run", RunExecutionState::Succeeded),
            ("running-run", RunExecutionState::Running),
            ("plain-run", RunExecutionState::Succeeded),
        ];
        for (id, state) in runs {
            let at = "2020-01-01T00:00:00Z".to_string();
            let mut record = AgentTaskRunRecord::new_queued(
                id.to_string(),
                "plan".to_string(),
                "plan".to_string(),
                at.clone(),
            );
            *record.metadata_for_test() = json!({});
            record.set_state_for_test(state);
            record.updated_at = Some(at);
            store.write_record(&record).unwrap();
        }
        let cooks = [
            ("published-cook", "published-run", 2),
            ("running-cook", "running-run", 1),
        ];
        let db = Connection::open(store.observation_db_path()).unwrap();
        for (cook, run, attempt) in cooks {
            store.record_cook_attempt(cook, attempt, run).unwrap();
            db.execute(
                "UPDATE runs SET metadata_json = json_set(
                     json_remove(metadata_json, '$.agent_task_run.cook_membership'),
                     '$.agent_task_run.metadata.cook_id', ?1,
                     '$.agent_task_run.metadata.cook_attempt', ?2) WHERE id = ?3",
                params![cook, attempt, run],
            )
            .unwrap();
        }
        // Enough small values to move the published run's metadata out of its row.
        let observations = store.open_observation_initialized().unwrap();
        let mut published = observations.get_run("published-run").unwrap().unwrap();
        for index in 0..20 {
            published.metadata_json["agent_task_run"]["metadata"][format!("note_{index}")] =
                json!("x".repeat(15_000));
        }
        observations.upsert_imported_run(&published).unwrap();
        let raw = |id: &str| -> Value {
            let sql = "SELECT metadata_json FROM runs WHERE id = ?1";
            let text: String = db.query_row(sql, [id], |row| row.get(0)).unwrap();
            serde_json::from_str(&text).unwrap()
        };
        let metadata = |id: &str| raw(id)["agent_task_run"]["metadata"].clone();
        assert!(metadata("published-run")["metadata_payload"].is_object());
        let before = ["running-run", "plain-run"].map(raw);
        db.pragma_update(None, "user_version", 5).unwrap();

        let assert_cooks_resolve = || {
            for (cook, run, attempt) in cooks {
                let record = status_in_store(&store, cook).unwrap();
                assert_eq!(record.run_id, run);
                assert_eq!(record.cook_id(), Some(cook));
                assert_eq!(record.cook_attempt(), Some(attempt));
                let index = store.read_cook_index(cook).unwrap();
                assert_eq!(index.latest_run_id, run);
            }
        };
        assert_cooks_resolve();
        let published = store.read_record("published-run").unwrap();
        assert!(published.metadata().get("cook_id").is_none());
        assert!(published.metadata().get("cook_attempt").is_none());
        // A process still running the old binary finds its Cook by these keys.
        assert_eq!(metadata("running-run")["cook_id"], "running-cook");
        assert_eq!(raw("plain-run"), before[1]);

        let writes = || -> i64 {
            db.pragma_query_value(None, "data_version", |row| row.get(0))
                .unwrap()
        };
        let repaired = writes();
        store.open_observation_initialized().unwrap();
        assert_eq!(writes(), repaired, "a second open must not write");

        // The old binary commits a snapshot it read before the repair, and one
        // it read after, from which it drops the field it does not know.
        db.execute(
            "UPDATE runs SET metadata_json = ?1 WHERE id = 'running-run'",
            [before[0].to_string()],
        )
        .unwrap();
        db.execute(
            "UPDATE runs SET metadata_json =
                 json_remove(metadata_json, '$.agent_task_run.cook_membership')
             WHERE id = 'published-run'",
            [],
        )
        .unwrap();
        assert_cooks_resolve();
    }
}
