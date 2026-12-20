use super::*;

#[cfg(unix)]
#[test]
fn lab_gate_waits_for_temp_space_even_with_workspace_headroom() {
    use crate::observation::disk_budget::{test_seam::*, FilesystemCapacity};
    crate::test_support::with_isolated_home(|home| {
        let workspace = home.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let root = crate::engine::invocation::invocation_runtime_root().unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let _workspace = ample_disk_capacity_for_test(&workspace);
        std::env::set_var(
            crate::runner_pressure::SAMPLE_ENV,
            r#"{"cpu":0,"io":0,"memory":0,"observed_load_per_cpu":0}"#,
        );
        let store = JobStore::open_without_reconciliation(
            &home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap();
        let job = store.create_test_local_runner_job(Some(LocalRunnerJob {
            runner_id: "lab".into(),
            command: ["homeboy", "agent-task", "gate-execute"]
                .map(String::from)
                .to_vec(),
            cwd: Some(workspace.display().to_string()),
            lifecycle: None,
            workspace_owner_lease: None,
        }));
        let pressure = override_disk_capacity_for_test(
            &root,
            FilesystemCapacity {
                available_bytes: Some(0),
                ..FilesystemCapacity::AMPLE_FOR_TEST
            },
        );
        assert!(!store.reconcile_direct_admission(job.id).unwrap());
        assert_eq!(
            store.pending_admission_report(job.id).unwrap()["pending_admission_reason"],
            "workspace_disk_pressure"
        );
        drop(pressure);
        let _temp = ample_disk_capacity_for_test(&root);
        assert!(store.reconcile_direct_admission(job.id).unwrap());
        std::env::remove_var(crate::runner_pressure::SAMPLE_ENV);
    });
}

#[test]
fn reserved_gate_shares_the_step_pressure_predicate_and_waits_for_slots() {
    crate::test_support::with_isolated_home(|home| {
        if crate::lab_capacity::allowed_cpus().len() < 5 {
            return;
        }
        std::env::set_var("HOMEBOY_LAB_GATE_RESERVE", "4");
        std::env::set_var("HOMEBOY_LAB_GATE_SLOTS", "2");
        std::env::set_var(
            crate::runner_pressure::SAMPLE_ENV,
            r#"{"cpu":9000,"io":9000,"memory":0,"observed_load_per_cpu":90000}"#,
        );
        let store = JobStore::open_without_reconciliation(
            &home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap();
        let gate = store.create("runner.exec");
        let second = store.create("runner.exec");
        let third = store.create("runner.exec");
        let step = store.create("workflow.step");
        store
            .durable_transaction(|inner| {
                for id in [gate.id, second.id, third.id] {
                    inner.jobs.get_mut(&id).unwrap().job.runner_job_projection =
                        Some(crate::api_jobs::RunnerJobProjection {
                            runner_id: "lab".into(),
                            command: "true".into(),
                            cwd: None,
                            source: "test".into(),
                            kind: "runner.exec".into(),
                            lifecycle: None,
                        });
                }
                Ok(())
            })
            .unwrap();
        // #19204: under IO pressure a gate and a step get the same
        // decision, so gate admissions cannot hold the host above the
        // threshold a waiting step needs to clear.
        assert!(!store.reconcile_direct_admission(step.id).unwrap());
        assert!(!store.reconcile_direct_admission(gate.id).unwrap());
        assert_eq!(
            store.pending_admission_report(gate.id).unwrap()["pending_admission_reason"],
            "pressure"
        );
        // CPU `some` PSI alone is telemetry for every lane.
        std::env::set_var(
            crate::runner_pressure::SAMPLE_ENV,
            r#"{"cpu":9000,"io":0,"memory":0,"observed_load_per_cpu":5000}"#,
        );
        assert!(store.reconcile_direct_admission(step.id).unwrap());
        assert!(store.reconcile_direct_admission(gate.id).unwrap());
        assert!(store
            .reserve_local_child_with_runner_capacity(gate.id, "lab", 1)
            .unwrap());
        assert!(store.reconcile_direct_admission(second.id).unwrap());
        assert!(store
            .reserve_local_child_with_runner_capacity(second.id, "lab", 1)
            .unwrap());
        assert_eq!(store.local_child_gate_slot(gate.id).unwrap(), Some(0));
        assert_eq!(store.local_child_gate_slot(second.id).unwrap(), Some(1));
        let capacity = store.gate_capacity();
        assert_eq!(capacity["slots"], 2);
        let first_cpus = capacity["active"][0]["cpus"].as_array().unwrap();
        let second_cpus = capacity["active"][1]["cpus"].as_array().unwrap();
        assert_eq!(first_cpus.len(), 2);
        assert_eq!(second_cpus.len(), 2);
        assert!(first_cpus.iter().all(|cpu| !second_cpus.contains(cpu)));
        // Reopening the durable store preserves both occupied indices.
        let reopened = JobStore::open_without_reconciliation(
            &home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap();
        assert_eq!(reopened.gate_capacity(), capacity);
        assert!(!store.reconcile_direct_admission(third.id).unwrap());
        assert_eq!(
            store.pending_admission_report(third.id).unwrap()["pending_admission_reason"],
            "gate_slot"
        );
        assert!(!store
            .reserve_local_child_with_runner_capacity(third.id, "lab", 1)
            .unwrap());
        assert_eq!(store.gate_capacity()["active"].as_array().unwrap().len(), 2);
        assert_eq!(store.gate_capacity()["queued_slots"], 1);
        store.fail(gate.id, "test finished").unwrap();
        assert!(store.reconcile_direct_admission(third.id).unwrap());
        assert!(store
            .reserve_local_child_with_runner_capacity(third.id, "lab", 1)
            .unwrap());
        assert_eq!(store.local_child_gate_slot(third.id).unwrap(), Some(0));
        std::env::set_var(
            crate::runner_pressure::SAMPLE_ENV,
            r#"{"cpu":9000,"memory":9000}"#,
        );
        assert!(!store.reconcile_direct_admission(second.id).unwrap());
        std::env::set_var("HOMEBOY_LAB_GATE_RESERVE", "0");
        std::env::set_var(crate::runner_pressure::SAMPLE_ENV, r#"{"io":9000}"#);
        assert!(!store.reconcile_direct_admission(second.id).unwrap());
        std::env::remove_var("HOMEBOY_LAB_GATE_RESERVE");
        std::env::remove_var("HOMEBOY_LAB_GATE_SLOTS");
        std::env::remove_var(crate::runner_pressure::SAMPLE_ENV);
    });
}

#[test]
fn convergence_job_is_admitted_through_bulk_pressure_but_not_memory_pressure() {
    // #18376: a Homeboy refresh clears controller/runner skew, so a loaded Lab
    // must not queue it behind the work that skew is blocking.
    crate::test_support::with_isolated_home(|home| {
        std::env::remove_var("HOMEBOY_LAB_GATE_RESERVE");
        std::env::set_var(
            crate::runner_pressure::SAMPLE_ENV,
            r#"{"cpu":9000,"io":9000,"memory":0,"observed_load_per_cpu":138000}"#,
        );
        let store = JobStore::open_without_reconciliation(
            &home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap();
        let workload = store.create_with_source_snapshot_and_metadata(
            "runner.exec",
            None,
            Some(serde_json::json!({ "admission_class": null })),
        );
        let refresh = store.create_with_source_snapshot_and_metadata(
            "runner.exec",
            None,
            Some(serde_json::json!({
                "admission_class": crate::runner_pressure::CONVERGENCE_ADMISSION_CLASS,
            })),
        );
        assert!(!store.reconcile_direct_admission(workload.id).unwrap());
        assert!(store.reconcile_direct_admission(refresh.id).unwrap());

        std::env::set_var(
            crate::runner_pressure::SAMPLE_ENV,
            r#"{"cpu":9000,"memory":9000}"#,
        );
        let starved = store.create_with_source_snapshot_and_metadata(
            "runner.exec",
            None,
            Some(serde_json::json!({
                "admission_class": crate::runner_pressure::CONVERGENCE_ADMISSION_CLASS,
            })),
        );
        assert!(!store.reconcile_direct_admission(starved.id).unwrap());
        std::env::remove_var(crate::runner_pressure::SAMPLE_ENV);
    });
}
