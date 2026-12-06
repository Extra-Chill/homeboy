use std::process::Command;
use std::time::Duration;

use homeboy::core::observation::{ObservationStore, RunStatus};
use homeboy::core::paths::OBSERVATION_DB_FILENAME;
use homeboy_engine_primitives::phase_timing::PhaseTimer;
use serde_json::{json, Value};

#[test]
fn runs_hotspots_uses_one_cohort_for_every_section() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("data");
    let store = ObservationStore::open_initialized_at(data.join(OBSERVATION_DB_FILENAME)).unwrap();
    let receipt = tempfile::NamedTempFile::new_in(home.path()).unwrap();
    for (version, work_ms) in [
        ("1.0.0", 100),
        ("1.0.0", 100),
        ("2.0.0", 200),
        ("3.0.0", 300),
    ] {
        let mut run = store
            .start_run(homeboy::core::observation::NewRunRecordBuilder::new("agent-task").homeboy_version(version)
                .metadata(json!({"agent_task_run": {"metadata": {"cook_delivery": {"delivery": {"publication": {"published": true}}}}}}))
                .build()).unwrap();
        run.started_at = "2026-01-01T00:00:00Z".into();
        run.finished_at = Some("2026-01-01T00:00:01Z".into());
        run.status = RunStatus::Pass.as_str().into();
        store.upsert_imported_run(&run).unwrap();
        // A runner may record spans with a different build than the run owner.
        let mut timer = PhaseTimer::with_version("runner-build");
        timer.record_ok("publish", Duration::from_millis(work_ms));
        let mut report = timer.into_report();
        report.spans[0].started_at = run.started_at.clone();
        store
            .record_phase_spans(&run.id, "publish", &report)
            .unwrap();
        store.record_artifact_with_metadata(&run.id, "agent_task_gate_resources", receipt.path(), json!({
            "phase": "gate.cargo-check",
            "resources": {"cpu_user_ms": work_ms, "cpu_system_ms": 0, "peak_rss_bytes": work_ms * 10},
            "cargo_target": {"growth_bytes": work_ms * 3},
        })).unwrap();
    }
    drop(store);

    let query = |selection: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_homeboy"))
            .args(["runs", "hotspots", "--kind", "agent-task", "--coverage"])
            .args(selection)
            .env("HOME", home.path())
            .env("HOMEBOY_DATA_DIR", &data)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["data"]["payload"].clone()
    };
    let check_cohort = |payload: &Value, count: usize, versions: Value| {
        for section in [
            "cook_wall_time",
            "phase_hotspots",
            "gate_resources",
            "cohort_coverage",
            "reliability",
        ] {
            assert_eq!(
                payload["section_cohorts"][section],
                json!({"run_count": count, "versions": versions}),
                "{section}"
            );
        }
        assert_eq!(payload["cook_wall_time"]["count"], count);
        assert_eq!(payload["phase_hotspots"]["runs_with_spans"], count);
        assert_eq!(
            payload["phase_hotspots"]["phases"][0]["timing"]["samples"],
            count
        );
        assert_eq!(payload["gate_resources"][0]["count"], count);
        assert_eq!(payload["coverage"].as_array().unwrap().len(), count);
        assert_eq!(
            payload["phase_hotspots"]["reliability"]["versions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["runs"].as_u64().unwrap())
                .sum::<u64>(),
            count as u64
        );
    };
    check_cohort(&query(&[]), 4, json!({"1.0.0": 2, "2.0.0": 1, "3.0.0": 1}));
    check_cohort(
        &query(&["--homeboy-version", "1.0.0"]),
        2,
        json!({"1.0.0": 2}),
    );
    let pair = query(&[
        "--baseline-version",
        "1.0.0",
        "--candidate-version",
        "2.0.0",
    ]);
    check_cohort(&pair, 3, json!({"1.0.0": 2, "2.0.0": 1}));
    let phase = &pair["phase_hotspots"]["phases"][0];
    assert_eq!(phase["p50_delta_ms"], 100.0);
    let gate = &pair["gate_resources"][0];
    assert_eq!(gate["baseline"]["count"], 2);
    assert_eq!(gate["candidate"]["count"], 1);
    assert_eq!(gate["delta"]["p50_cpu_ms"], 100.0);
    assert_eq!(gate["delta"]["peak_rss_bytes"], 1000);
    assert_eq!(gate["delta"]["total_growth_bytes"], 0);
    let coverage = &pair["cohort_coverage"];
    assert_eq!(coverage["baseline"]["wall_ms"], 2000.0);
    assert_eq!(coverage["candidate"]["wall_ms"], 1000.0);
    assert_eq!(coverage["delta"]["unattributed_ms"], -1000.0);
    assert_eq!(coverage["delta"]["unattributed_percentage"], -10.0);
}
