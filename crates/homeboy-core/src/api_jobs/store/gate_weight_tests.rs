use super::*;

const RUNNER: &str = "homeboy-lab";

fn heavy_gates(store: &JobStore, count: usize) -> Vec<Uuid> {
    // As the Lab gate transport declares an unseen gate's default weight.
    let weight = crate::lab_capacity::DEFAULT_GATE_CPU_WEIGHT.to_string();
    weighted_gates(
        store,
        count,
        &[(
            crate::lab_capacity::LAB_GATE_CPU_WEIGHT_ENV,
            weight.as_str(),
        )],
    )
}

fn weighted_gates(store: &JobStore, count: usize, env: &[(&str, &str)]) -> Vec<Uuid> {
    let env = env
        .iter()
        .map(|(name, value)| (name.to_string(), Value::String(value.to_string())))
        .collect::<serde_json::Map<_, _>>();
    // Finished gates leave the store, so arrivals follow the latest one held.
    let first = store
        .inner
        .lock()
        .unwrap()
        .jobs
        .values()
        .map(|stored| stored.job.created_at_ms + 1)
        .max()
        .unwrap_or(1_000);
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
                stored.job.created_at_ms = first + index as u64;
                stored.job.runner_job_projection = Some(crate::api_jobs::RunnerJobProjection {
                    runner_id: RUNNER.into(),
                    command: "homeboy test".into(),
                    cwd: None,
                    source: "test".into(),
                    kind: "runner.exec".into(),
                    lifecycle: None,
                });
                stored.pending_execution_envelope = Some(
                    serde_json::from_value(serde_json::json!({
                        "envelope_id": format!("gate-{id}"),
                        "dispatch": {
                            "runner_id": RUNNER,
                            "operation": "runner.exec",
                            "command": ["homeboy", "test"],
                            "env": env,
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
fn unseen_gates_reserve_the_default_weight_and_wait_by_priority_then_arrival() {
    crate::test_support::with_isolated_home(|home| {
        std::env::set_var(
            crate::lab_capacity::GATE_HOST_SAMPLE_ENV,
            r#"{"cpus":32,"cpu_demand":4.0}"#,
        );
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap();
        let gates = heavy_gates(&store, 13);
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
        // 32 CPUs hold ten unseen 3-CPU gates, in arrival order; the rest wait.
        assert_eq!(admitted(&store), gates[..10].to_vec());
        assert_eq!(store.gate_capacity()["cpu_weight"]["reserved"], 30);
        // A child recorded by a build with the reserved gate lane still loads
        // and keeps its weight (#21105).
        let path = home.path().join(crate::paths::OBSERVATION_DB_FILENAME);
        let updated = rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE daemon_jobs SET body = json_set(body, '$.local_child.gate_slot', 0)
                 WHERE job_id = ?1 AND json_type(body, '$.local_child') = 'object'",
                [gates[0].to_string()],
            )
            .unwrap();
        assert_eq!(updated, 1);
        let reopened = JobStore::open_without_reconciliation(path).unwrap();
        assert_eq!(reopened.gate_capacity()["cpu_weight"]["reserved"], 30);
        assert_eq!(reason(&store, gates[10]), "gate_cpu_weight");
        for id in &gates[11..] {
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
        assert_eq!(admitted(&store), gates[1..11].to_vec());
        assert_eq!(reason(&store, gates[11]), "gate_cpu_weight");

        // CPU demand above the CPU count holds a gate that would fit.
        store.fail(gates[1], "gate finished").unwrap();
        std::env::set_var(
            crate::lab_capacity::GATE_HOST_SAMPLE_ENV,
            r#"{"cpus":32,"cpu_demand":166.0}"#,
        );
        assert!(!admit(&store, gates[11]));
        assert_eq!(reason(&store, gates[11]), "gate_load");
        std::env::set_var(
            crate::lab_capacity::GATE_HOST_SAMPLE_ENV,
            r#"{"cpus":32,"cpu_demand":20.0}"#,
        );
        assert!(admit(&store, gates[11]));

        // A later `high` gate goes ahead of the earlier `normal` waiter, which
        // starts once no `high` gate waits.
        let normal = gates[12];
        let high = weighted_gates(
            &store,
            1,
            &[
                (crate::lab_capacity::LAB_GATE_CPU_WEIGHT_ENV, "3"),
                (crate::lab_capacity::LAB_PRIORITY_ENV, "high"),
            ],
        )[0];
        let _high_worker = LocalChildWorkerLiveness::register(&store, high);
        assert!(!admit(&store, high), "running gates are never preempted");
        assert!(!admit(&store, normal));
        assert_eq!(reason(&store, high), "gate_cpu_weight");
        assert_eq!(reason(&store, normal), "gate_queue");
        let report = store.pending_admission_report(high).unwrap();
        assert_eq!(report["queue_position"], 1);
        store.fail(gates[2], "gate finished").unwrap();
        assert!(!admit(&store, normal));
        assert!(admit(&store, high));
        store.fail(gates[3], "gate finished").unwrap();
        assert!(admit(&store, normal));
        std::env::remove_var(crate::lab_capacity::GATE_HOST_SAMPLE_ENV);
    });
}

/// #20171: a gate measured at ~0.1 CPU is admitted beside four running 8-CPU
/// gates, past queued heavy gates and a hot load, up to the light lane's cap;
/// a gate measured at 8 CPUs still waits on `gate_cpu_weight`.
#[test]
fn lab_capacity_gate_weight_light_gate_admits_beside_heavy_gates_up_to_its_cap() {
    crate::test_support::with_isolated_home(|home| {
        std::env::remove_var(crate::lab_capacity::gate_weight::GATE_LIGHT_SLOTS_ENV);
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap();
        let heavy = weighted_gates(
            &store,
            5,
            &[
                (crate::lab_capacity::LAB_GATE_CPU_WEIGHT_ENV, "8"),
                (
                    crate::lab_capacity::gate_weight::LAB_GATE_WEIGHT_SOURCE_ENV,
                    "measured",
                ),
            ],
        );
        let light = weighted_gates(
            &store,
            3,
            &[
                (crate::lab_capacity::LAB_GATE_CPU_WEIGHT_ENV, "1"),
                (
                    crate::lab_capacity::gate_weight::LAB_GATE_WEIGHT_SOURCE_ENV,
                    "measured",
                ),
                (crate::lab_capacity::gate_weight::LAB_GATE_LIGHT_ENV, "1"),
            ],
        );
        let _workers = heavy
            .iter()
            .chain(&light)
            .map(|id| LocalChildWorkerLiveness::register(&store, *id))
            .collect::<Vec<_>>();
        // Four heavy gates fill the runner's 32 CPUs, then the host runs hot.
        std::env::set_var(
            crate::lab_capacity::GATE_HOST_SAMPLE_ENV,
            r#"{"cpus":32,"cpu_demand":4.0}"#,
        );
        for id in &heavy[..4] {
            assert!(admit(&store, *id));
        }
        std::env::set_var(
            crate::lab_capacity::GATE_HOST_SAMPLE_ENV,
            r#"{"cpus":32,"cpu_demand":166.0}"#,
        );
        assert!(!admit(&store, heavy[4]));
        assert_eq!(reason(&store, heavy[4]), "gate_cpu_weight");
        let report = store.pending_admission_report(heavy[4]).unwrap();
        assert_eq!(report["gate_weight"]["cpu_weight"], 8);
        assert_eq!(report["gate_weight"]["weight_source"], "measured");
        assert!(report["message"]
            .as_str()
            .is_some_and(|message| message.contains("gate CPU reserve")));

        // Light gates admit beside them, despite the hot host and the queue.
        assert!(admit(&store, light[0]));
        assert!(admit(&store, light[1]));
        assert!(!admit(&store, light[2]), "the light lane is bounded");
        assert_eq!(reason(&store, light[2]), "gate_light_lane");
        assert_eq!(
            store.pending_admission_report(light[2]).unwrap()["gate_weight"]["light"],
            true
        );
        let capacity = store.gate_capacity()["cpu_weight"].clone();
        assert_eq!(capacity["cpu_demand"], 166.0, "the value that held above");
        assert_eq!(capacity["reserved"], 32, "light gates hold no heavy weight");
        assert_eq!(capacity["light_lane"]["active"], 2);
        assert_eq!(capacity["light_lane"]["slots"], 2);

        // A finished light gate frees its lane slot; heavy gates still wait.
        store.fail(light[0], "gate finished").unwrap();
        assert!(admit(&store, light[2]));
        assert!(!admit(&store, heavy[4]));
        std::env::remove_var(crate::lab_capacity::GATE_HOST_SAMPLE_ENV);
    });
}
