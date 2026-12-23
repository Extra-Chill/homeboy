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
fn convergence_job_is_admitted_through_bulk_pressure_but_not_memory_pressure() {
    // #18376: a Homeboy refresh clears controller/runner skew, so a loaded Lab
    // must not queue it behind the work that skew is blocking.
    crate::test_support::with_isolated_home(|home| {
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
