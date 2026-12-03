use super::*;

const RUNNER: &str = "homeboy-lab";

/// A Lab gate job on `RUNNER`, dispatched with `class` as its admission class
/// and the gate transport's default CPU weight when it is a full gate.
fn gate(store: &JobStore, class: Option<&str>) -> Uuid {
    let id = store
        .create_with_source_snapshot_metadata_path_materialization_and_local_runner(
            "runner.exec",
            None,
            Some(serde_json::json!({ "admission_class": class })),
            None,
            Some(LocalRunnerJob {
                runner_id: RUNNER.into(),
                command: vec!["homeboy".into(), "agent-task".into(), "gate-execute".into()],
                cwd: None,
                lifecycle: None,
                workspace_owner_lease: None,
            }),
        )
        .id;
    store
        .durable_transaction(|inner| {
            let stored = inner.jobs.get_mut(&id).unwrap();
            stored.job.runner_job_projection = Some(crate::api_jobs::RunnerJobProjection {
                runner_id: RUNNER.into(),
                command: "homeboy agent-task gate-execute".into(),
                cwd: None,
                source: "test".into(),
                kind: "runner.exec".into(),
                lifecycle: None,
            });
            let env = if class.is_none() {
                serde_json::json!({
                    crate::lab_capacity::LAB_GATE_CPU_WEIGHT_ENV: "32",
                })
            } else {
                serde_json::json!({})
            };
            stored.pending_execution_envelope = Some(
                serde_json::from_value(serde_json::json!({
                    "envelope_id": format!("gate-{id}"),
                    "dispatch": {
                        "runner_id": RUNNER,
                        "operation": "runner.exec",
                        "command": ["homeboy", "agent-task", "gate-execute"],
                        "env": env,
                    },
                }))
                .unwrap(),
            );
            Ok(())
        })
        .unwrap();
    id
}

/// One admission pass of a gate's worker against a one-job runner.
fn admit(store: &JobStore, id: Uuid) -> bool {
    store.reconcile_direct_admission(id).unwrap()
        && store
            .reserve_local_child_with_runner_capacity(id, RUNNER, 1)
            .unwrap()
}

fn reason(store: &JobStore, id: Uuid) -> Value {
    store.pending_admission_report(id).unwrap()["pending_admission_reason"].clone()
}

#[test]
fn readiness_jobs_are_admitted_while_full_gate_capacity_and_cpu_pressure_are_exhausted() {
    // #20123: preflight-only gate jobs never run the gate command, so they
    // must not wait behind long-running gate executions.
    crate::test_support::with_isolated_home(|home| {
        std::env::remove_var("HOMEBOY_LAB_GATE_RESERVE");
        std::env::set_var(
            crate::lab_capacity::GATE_HOST_SAMPLE_ENV,
            r#"{"cpus":32,"load_average_1m":4.0}"#,
        );
        std::env::set_var(crate::runner_pressure::SAMPLE_ENV, "{}");
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap();
        let readiness = Some(crate::runner_pressure::READINESS_ADMISSION_CLASS);
        let running = gate(&store, None);
        assert!(admit(&store, running), "the first full gate takes the slot");

        // The runner's one job slot and all 32 CPUs are held, and IO
        // pressure is above its threshold.
        std::env::set_var(
            crate::runner_pressure::SAMPLE_ENV,
            r#"{"cpu":9000,"io":9000,"memory":0,"observed_load_per_cpu":90000}"#,
        );
        let full = gate(&store, None);
        assert!(!admit(&store, full));
        assert_eq!(reason(&store, full), "pressure");
        std::env::set_var(crate::runner_pressure::SAMPLE_ENV, "{}");
        assert!(!admit(&store, full), "full gate capacity still defers it");

        std::env::set_var(
            crate::runner_pressure::SAMPLE_ENV,
            r#"{"cpu":9000,"io":9000,"memory":0,"observed_load_per_cpu":90000}"#,
        );
        let probes = (0..=crate::lab_capacity::READINESS_LANE_SLOTS)
            .map(|_| gate(&store, readiness))
            .collect::<Vec<_>>();
        let (lane, overflow) = probes.split_at(crate::lab_capacity::READINESS_LANE_SLOTS);
        for id in lane {
            assert!(admit(&store, *id), "readiness bypasses gate capacity");
        }
        // The lane is bounded, so readiness alone cannot overload the host.
        assert!(!admit(&store, overflow[0]));
        assert_eq!(
            reason(&store, overflow[0]),
            crate::lab_capacity::READINESS_SLOT_REASON
        );
        assert!(store.is_readiness_job(lane[0]).unwrap());
        assert!(!store.is_readiness_job(full).unwrap());
        assert_eq!(store.gate_capacity()["cpu_weight"]["reserved"], 32);

        // A finished probe frees its lane slot; memory pressure still holds.
        store.fail(lane[0], "probe finished").unwrap();
        std::env::set_var(crate::runner_pressure::SAMPLE_ENV, r#"{"memory":9000}"#);
        assert!(!admit(&store, overflow[0]));
        assert_eq!(reason(&store, overflow[0]), "pressure");
        std::env::set_var(crate::runner_pressure::SAMPLE_ENV, r#"{"io":9000}"#);
        assert!(admit(&store, overflow[0]));
        assert!(!admit(&store, full));
        std::env::remove_var(crate::runner_pressure::SAMPLE_ENV);
        std::env::remove_var(crate::lab_capacity::GATE_HOST_SAMPLE_ENV);
    });
}
