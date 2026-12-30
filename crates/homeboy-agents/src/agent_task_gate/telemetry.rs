//! Best-effort evidence only: never change a gate verdict on sampling failure.
use homeboy_core::observation::ObservationStore;
use homeboy_engine_primitives::phase_timing::{
    PhaseSpan, PhaseStatus, PhaseTimingReport, ResourceUsage,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GateResources {
    pub cpu_user_ms: u64,
    pub cpu_system_ms: u64,
    pub peak_rss_bytes: u64,
    /// Wall time of the gate process, the denominator of its CPU demand.
    /// Zero on receipts from runners that predate it.
    #[serde(default)]
    pub wall_ms: u64,
}

/// On Linux this includes waited-for descendants. Only sample on the dedicated
/// Lab gate process, not a controller running unrelated gates concurrently.
#[cfg(target_os = "linux")]
pub(super) fn write_bytes() -> Option<u64> {
    std::fs::read_to_string("/proc/self/io")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("write_bytes: "))?
        .parse()
        .ok()
}

#[cfg(not(target_os = "linux"))]
pub(super) fn write_bytes() -> Option<u64> {
    None
}

pub(super) fn writes_since(before: Option<u64>) -> Option<u64> {
    write_bytes()?.checked_sub(before?)
}

pub fn host_pressure() -> serde_json::Value {
    serde_json::json!({
        "load": homeboy_engine_primitives::host_telemetry::load_average(),
        "cpus": std::thread::available_parallelism().ok().map(std::num::NonZeroUsize::get),
        "psi": {
            "cpu": std::fs::read_to_string("/proc/pressure/cpu").ok(),
            "memory": std::fs::read_to_string("/proc/pressure/memory").ok(),
            "io": std::fs::read_to_string("/proc/pressure/io").ok(),
        }
    })
}

/// CPU PSI `some avg10` (percent of the last 10s with runnable tasks stalled)
/// above which the host counts as contended.
const CONTENDED_CPU_PSI_AVG10: f64 = 40.0;

fn cpu_psi_some_avg10(pressure: &serde_json::Value) -> Option<f64> {
    pressure["psi"]["cpu"]
        .as_str()?
        .lines()
        .find(|line| line.starts_with("some "))?
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse()
        .ok()
}

/// Whether a [`host_pressure`] sample shows a contended host: one-minute load
/// above the CPU count, or CPU PSI over [`CONTENDED_CPU_PSI_AVG10`]. A gate
/// that ran out of time on such a host says nothing about the gate itself.
pub fn host_contended(pressure: &serde_json::Value) -> bool {
    let overloaded = match (pressure["load"]["one"].as_f64(), pressure["cpus"].as_u64()) {
        (Some(load), Some(cpus)) if cpus > 0 => load > cpus as f64,
        _ => false,
    };
    overloaded || cpu_psi_some_avg10(pressure).is_some_and(|avg| avg > CONTENDED_CPU_PSI_AVG10)
}

/// One line describing a [`host_pressure`] sample for failure evidence.
pub fn host_pressure_summary(pressure: &serde_json::Value) -> String {
    let mut summary = match pressure["load"]["one"].as_f64() {
        Some(load) => format!("load {load:.2}"),
        None => "load unknown".to_string(),
    };
    match pressure["cpus"].as_u64() {
        Some(cpus) => summary.push_str(&format!(" on {cpus} CPUs")),
        None => summary.push_str(" on unknown CPUs"),
    }
    if let Some(avg) = cpu_psi_some_avg10(pressure) {
        summary.push_str(&format!(", cpu PSI some avg10={avg:.2}"));
    }
    if host_contended(pressure) {
        summary.push_str(" (contended)");
    }
    summary
}

/// gate-execute is a dedicated process. RUSAGE_CHILDREN includes waited-for
/// descendants (including short-lived rustc processes a polling sampler misses).
/// RSS is a high-water mark, NOT a delta or a sum of simultaneous resident sets.
pub fn children() -> Option<GateResources> {
    #[cfg(unix)]
    {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: getrusage initializes the supplied rusage on success.
        if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, usage.as_mut_ptr()) } != 0 {
            return None;
        }
        let usage = unsafe { usage.assume_init() };
        let millis = |time: libc::timeval| {
            (time.tv_sec as u64).saturating_mul(1000) + time.tv_usec as u64 / 1000
        };
        let rss = usage.ru_maxrss as u64;
        Some(GateResources {
            cpu_user_ms: millis(usage.ru_utime),
            cpu_system_ms: millis(usage.ru_stime),
            peak_rss_bytes: if cfg!(target_os = "macos") {
                rss
            } else {
                rss.saturating_mul(1024)
            },
            wall_ms: 0,
        })
    }
    #[cfg(not(unix))]
    None
}

pub fn delta(before: Option<GateResources>, after: Option<GateResources>) -> Option<GateResources> {
    let (before, mut after) = (before?, after?);
    after.cpu_user_ms = after.cpu_user_ms.saturating_sub(before.cpu_user_ms);
    after.cpu_system_ms = after.cpu_system_ms.saturating_sub(before.cpu_system_ms);
    Some(after)
}

/// Called on the controller AFTER dispatch, so Lab receipt metrics are retained
/// in the same observation store as local gates, without private command output.
/// `demand_key` names the gate's demand record ([`super::gate_weight`]), which
/// admission reads to weight the gate's next run.
pub fn record(report: &super::AgentTaskGateReport, demand_key: Option<&str>) {
    if report
        .verdict
        .as_ref()
        .is_some_and(|verdict| verdict.reused)
    {
        return;
    }
    let environment = &report.environment;
    let Some((path, run_id)) = homeboy_core::observation::phase_context::current() else {
        return;
    };
    let phases = reported_phase_spans(report);
    if phases.is_empty() && environment.resources.is_none() {
        return;
    }
    let result = (|| -> homeboy_core::Result<()> {
        let store = ObservationStore::open_initialized_at(path)?;
        if let Err(error) =
            store.record_phase_spans(&run_id, &uuid::Uuid::new_v4().to_string(), &phases)
        {
            homeboy_core::log_status!("observe", "gate phase persistence failed: {}", error);
        }
        let Some(resources) = &environment.resources else {
            return Ok(());
        };
        if let Some(key) = demand_key {
            super::gate_weight::record_demand(&store, key, resources)?;
        }
        if let Some(target) = &environment.cargo_target {
            record_seed_span(&store, &run_id, target)?;
        }
        let file = tempfile::NamedTempFile::new()
            .map_err(|error| homeboy_core::Error::internal_unexpected(error.to_string()))?;
        let metrics = serde_json::json!({
            "phase": environment.phase_name,
            "resources": environment.resources,
            "write_bytes": environment.write_bytes,
            "cargo_target": environment.cargo_target.as_ref().map(|target| serde_json::json!({
                "state": target.state, "acquire_ms": target.acquire_ms,
                "seed_ms": target.seed_ms, "seed_bytes": target.seed_bytes,
                "growth_bytes": target.growth_bytes,
            })),
            "host_pressure_start": environment.host_pressure_start,
            "host_pressure_end": environment.host_pressure_end,
        });
        serde_json::to_writer(file.as_file(), &metrics)
            .map_err(|error| homeboy_core::Error::internal_unexpected(error.to_string()))?;
        store.record_artifact_with_metadata(
            &run_id,
            "agent_task_gate_resources",
            file.path(),
            metrics,
        )?;
        Ok(())
    })();
    if let Err(error) = result {
        homeboy_core::log_status!("observe", "gate resource persistence failed: {}", error);
    }
}

fn reported_phase_spans(report: &super::AgentTaskGateReport) -> PhaseTimingReport {
    let Some(gate) = report.environment.phase_name.as_deref() else {
        return PhaseTimingReport::default();
    };
    if report.visibility == super::AgentTaskGateVisibility::Private {
        return PhaseTimingReport::default();
    }
    let spans = report
        .phases
        .iter()
        .filter_map(|phase| {
            let elapsed = chrono::TimeDelta::try_milliseconds(phase.elapsed_ms.try_into().ok()?)?;
            let started_at = phase.read_at?.checked_sub_signed(elapsed)?;
            Some(PhaseSpan {
                id: format!("{gate}.{}", phase.name),
                attempt_id: None,
                status: PhaseStatus::Ok,
                duration_ms: Some(phase.elapsed_ms as f64),
                started_at: started_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                homeboy_version: homeboy_core::build_identity::current().version,
                usage: None,
                blocking_reason: None,
                child_run_id: None,
                attributes: Default::default(),
            })
        })
        .collect();
    PhaseTimingReport { spans }
}

fn record_seed_span(
    store: &ObservationStore,
    run_id: &str,
    target: &super::AgentTaskGateCargoTargetEvidence,
) -> homeboy_core::Result<()> {
    let (Some(start), Some(ms), Some(bytes)) =
        (target.seed_started_at, target.seed_ms, target.seed_bytes)
    else {
        return Ok(()); // Older runners did not provide a start time.
    };
    let started_at = start.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let span = PhaseSpan {
        id: "cargo_target.seed".into(),
        attempt_id: None,
        status: PhaseStatus::Ok,
        duration_ms: Some(ms as f64),
        started_at,
        homeboy_version: homeboy_core::build_identity::current().version,
        usage: Some(ResourceUsage {
            wall_ms: ms.try_into().unwrap_or(u64::MAX),
            io_write_bytes: Some(bytes),
            source: "cargo_target_artifact_transfer".into(),
            estimated: true,
            ..Default::default()
        }),
        blocking_reason: None,
        child_run_id: None,
        attributes: Default::default(),
    };
    store.record_phase_spans(
        run_id,
        &uuid::Uuid::new_v4().to_string(),
        &PhaseTimingReport { spans: vec![span] },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn agent_task_gate_receipt_metrics_reach_controller_observations() {
        let root = tempfile::tempdir().unwrap();
        let store = homeboy_core::observation::ObservationStore::open_initialized_at(
            root.path().join("observations.db"),
        )
        .unwrap();
        let run = store
            .start_run(homeboy_core::observation::NewRunRecordBuilder::new("agent-task").build())
            .unwrap();
        let _scope = homeboy_core::observation::phase_context::for_run(&store, &run.id);
        // Simulate the deserialized environment of a Lab receipt on a controller
        // that cannot access any of the runner's paths.
        let environment: super::super::AgentTaskGateEnvironment = serde_json::from_value(serde_json::json!({
            "lab_runner":"lab", "phase_name":"gate.cargo-test",
            "resources":{"cpu_user_ms":42,"cpu_system_ms":7,"peak_rss_bytes":4096},
            "host_pressure_start":{"load":{"one":1.0,"five":2.0,"fifteen":3.0}},
            "host_pressure_end":{"load":{"one":4.0,"five":5.0,"fifteen":6.0}},
            "cargo_target":{"path":"/unreachable/lab/target", "resolution":"pooled", "owner":"agent-task-gate", "state":"reused", "acquire_ms":3, "seed_started_at":"2026-11-25T12:00:00Z", "seed_ms":2, "seed_bytes":0, "growth_bytes":20}
        })).unwrap();
        let report = super::super::AgentTaskGateReport::new(
            "gate-1",
            vec![],
            0,
            String::new(),
            String::new(),
            None,
            super::super::AgentTaskGateVisibility::Visible,
            super::super::AgentTaskGateRevealPolicy::FullEvidence,
            environment,
        );
        record(&report, None);
        let spans = store.phase_spans(&run.id).unwrap();
        let span = spans.span("cargo_target.seed").unwrap();
        assert_eq!(span.duration_ms, Some(2.0));
        assert_eq!(span.usage.as_ref().unwrap().io_write_bytes, Some(0));
        let artifacts = store.list_artifacts(&run.id).unwrap();
        assert_eq!(artifacts.len(), 1);
        let metrics = &artifacts[0].metadata_json;
        assert_eq!(metrics["resources"]["cpu_user_ms"], 42);
        assert_eq!(metrics["cargo_target"]["growth_bytes"], 20);
        assert_eq!(metrics["host_pressure_end"]["load"]["one"], 4.0);
        assert!(metrics["cargo_target"].get("path").is_none());
    }

    #[test]
    fn reported_gate_phases_become_spans() {
        let _home = homeboy_core::test_support::HomeGuard::new();
        use super::super::{
            execution::run_gate_command_with_policy, AgentTaskGateRevealPolicy,
            AgentTaskGateVisibility,
        };

        let root = tempfile::tempdir().unwrap();
        let report = run_gate_command_with_policy(
            root.path(),
            1,
            "# lint fixture\necho 'homeboy-gate-phase name=lint.candidate seconds=1.25' >&2",
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
        )
        .unwrap();
        assert_eq!(report.phases.len(), 1);
        let read_at = report.phases[0].read_at.unwrap();
        let started_at = (read_at - chrono::TimeDelta::milliseconds(1250))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut wire = serde_json::to_value(report).unwrap();
        wire["environment"]
            .as_object_mut()
            .unwrap()
            .remove("resources");
        let report: super::super::AgentTaskGateReport =
            serde_json::from_value(wire.clone()).unwrap();
        let mut private = report.clone();
        private.visibility = AgentTaskGateVisibility::Private;
        wire["phases"][0].as_object_mut().unwrap().remove("read_at");
        let older = serde_json::from_value(wire).unwrap();

        let store =
            ObservationStore::open_initialized_at(root.path().join("observations.db")).unwrap();
        let run = store
            .start_run(homeboy_core::observation::NewRunRecordBuilder::new("agent-task").build())
            .unwrap();
        let _scope = homeboy_core::observation::phase_context::for_run(&store, &run.id);
        record(&private, None);
        record(&older, None);
        assert!(store.recorded_phase_spans(&run.id).unwrap().is_empty());

        record(&report, None);
        let phases = store.recorded_phase_spans(&run.id).unwrap();
        let span = phases.span("gate.lint-fixture.lint.candidate").unwrap();
        assert_eq!(span.duration_ms, Some(1250.0));
        assert_eq!(span.started_at, started_at);
        assert!(store.list_artifacts(&run.id).unwrap().is_empty());
    }

    #[test]
    fn agent_task_gate_resource_delta_keeps_peak_not_difference() {
        for (start, end, expected) in [(10, 30, 20), (30, 10, 0)] {
            let sample = |cpu| {
                Some(GateResources {
                    cpu_user_ms: cpu,
                    cpu_system_ms: cpu,
                    peak_rss_bytes: 4096,
                    wall_ms: 0,
                })
            };
            let result = delta(sample(start), sample(end)).unwrap();
            assert_eq!(result.cpu_user_ms, expected);
            assert_eq!(result.cpu_system_ms, expected);
            assert_eq!(result.peak_rss_bytes, 4096);
        }
        assert!(delta(None, children()).is_none());
    }
}
