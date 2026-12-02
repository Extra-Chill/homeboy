use super::*;

const RUNNER: &str = "homeboy-lab";

fn heavy_gates(store: &JobStore, count: usize) -> Vec<Uuid> {
    let ids = (0..count)
        .map(|_| {
            store
                .create_test_local_runner_job(Some(LocalRunnerJob {
                    runner_id: RUNNER.into(),
                    command: vec!["homeboy".into(), "test".into()],
                    cwd: None,
                    lifecycle: None,
                    workspace_owner_lease: None,
                }))
                .id
        })
        .collect::<Vec<_>>();
    store
        .durable_transaction(|inner| {
            for (index, id) in ids.iter().enumerate() {
                let stored = inner.jobs.get_mut(id).unwrap();
                // Distinct arrival times make the FIFO order deterministic.
                stored.job.created_at_ms = 1_000 + index as u64;
                stored.job.runner_job_projection = Some(crate::api_jobs::RunnerJobProjection {
                    runner_id: RUNNER.into(),
                    command: "homeboy test".into(),
                    cwd: None,
                    source: "test".into(),
                    kind: "runner.exec".into(),
                    lifecycle: None,
                });
                // As the Lab gate transport declares it when nothing overrides it.
                stored.pending_execution_envelope = Some(
                    serde_json::from_value(serde_json::json!({
                        "envelope_id": format!("gate-{index}"),
                        "dispatch": {
                            "runner_id": RUNNER,
                            "operation": "runner.exec",
                            "command": ["homeboy", "test"],
                            "env": {
                                crate::lab_capacity::LAB_GATE_CPU_WEIGHT_ENV:
                                    crate::lab_capacity::DEFAULT_GATE_CPU_WEIGHT.to_string(),
                            },
                        },
                    }))
                    .unwrap(),
                );
            }
            Ok(())
        })
        .unwrap();
    ids
}

/// One admission pass of a gate's worker: the visible wait reason, then the
/// child reservation against the runner's 32 job slots.
fn admit(store: &JobStore, id: Uuid) -> bool {
    store.reconcile_direct_admission(id).unwrap()
        && store
            .reserve_local_child_with_runner_capacity(id, RUNNER, 32)
            .unwrap()
}

fn reason(store: &JobStore, id: Uuid) -> Value {
    store.pending_admission_report(id).unwrap()["pending_admission_reason"].clone()
}

#[test]
fn heavy_gates_reserve_cpu_weight_and_the_rest_wait_in_order() {
    crate::test_support::with_isolated_home(|home| {
        std::env::remove_var("HOMEBOY_LAB_GATE_RESERVE");
        std::env::set_var(
            crate::lab_capacity::GATE_HOST_SAMPLE_ENV,
            r#"{"cpus":32,"load_average_1m":4.0}"#,
        );
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap();
        let gates = heavy_gates(&store, 8);
        let _workers = gates
            .iter()
            .map(|id| LocalChildWorkerLiveness::register(&store, *id))
            .collect::<Vec<_>>();

        // Every gate's worker polls, latest arrival first, several times over.
        for _ in 0..gates.len() {
            for id in gates.iter().rev() {
                admit(&store, *id);
            }
        }
        let admitted = |store: &JobStore| {
            let inner = store.inner.lock().unwrap();
            gates
                .iter()
                .filter(|id| {
                    inner.jobs.get(*id).is_some_and(|stored| {
                        !stored.job.status.is_terminal() && stored.local_child.is_some()
                    })
                })
                .copied()
                .collect::<Vec<_>>()
        };
        // 32 CPUs hold four 8-CPU gates, in arrival order; the rest wait.
        assert_eq!(admitted(&store), gates[..4].to_vec());
        assert_eq!(store.gate_capacity()["cpu_weight"]["reserved"], 32);
        assert_eq!(reason(&store, gates[4]), "gate_cpu_weight");
        for id in &gates[5..] {
            assert_eq!(reason(&store, *id), "gate_queue");
            assert_eq!(store.get(*id).unwrap().status, JobStatus::Queued);
        }

        // A finished gate frees its weight for the head of the queue only.
        store.fail(gates[0], "gate finished").unwrap();
        for _ in 0..2 {
            for id in gates.iter().rev() {
                admit(&store, *id);
            }
        }
        assert_eq!(admitted(&store), gates[1..5].to_vec());
        assert_eq!(reason(&store, gates[5]), "gate_cpu_weight");

        // Measured load above the CPU count holds a gate that would fit.
        store.fail(gates[1], "gate finished").unwrap();
        std::env::set_var(
            crate::lab_capacity::GATE_HOST_SAMPLE_ENV,
            r#"{"cpus":32,"load_average_1m":166.0}"#,
        );
        assert!(!admit(&store, gates[5]));
        assert_eq!(reason(&store, gates[5]), "gate_load");
        std::env::set_var(
            crate::lab_capacity::GATE_HOST_SAMPLE_ENV,
            r#"{"cpus":32,"load_average_1m":20.0}"#,
        );
        assert!(admit(&store, gates[5]));
        std::env::remove_var(crate::lab_capacity::GATE_HOST_SAMPLE_ENV);
    });
}
