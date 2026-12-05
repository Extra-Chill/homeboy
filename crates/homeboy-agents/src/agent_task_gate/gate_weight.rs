//! Per-gate CPU demand records and the weight admission reserves (#20171).
//!
//! Every gate run records its CPU time over wall time under a key built from
//! the gate's invocation identity and its component (the identity the base
//! record key uses, minus the base). Local admission and Lab submission ask
//! [`resolve`] for the gate's [`GateWeight`]; the derivation itself lives in
//! [`homeboy_core::lab_capacity::gate_weight`].
use homeboy_core::lab_capacity::gate_weight::{push_sample, GateDemandSample, GateWeight};
use homeboy_core::observation::coordination::{ExpectedRevision, RecordOutcome, RecordWrite};
use homeboy_core::observation::ObservationStore;
use homeboy_core::Result;
use homeboy_engine_primitives::test_execution::TestExecutionPlan;
use sha2::{Digest, Sha256};

use super::{telemetry::GateResources, AgentTaskGateEnvironmentPolicy, AgentTaskGateInvocation};

/// Coordination namespace holding each gate's recent demand samples.
const GATE_DEMAND_RECORDS: &str = "agent-task-gate-demand-v1";

/// The key a gate's demand is recorded and read under: its invocation
/// identity and component. `None` when the argv is not a replayable gate.
pub fn demand_key(
    argv: &[String],
    plan: Option<&TestExecutionPlan>,
    policy: &AgentTaskGateEnvironmentPolicy,
) -> Option<String> {
    let invocation = match plan {
        Some(plan) => AgentTaskGateInvocation::DeclaredTest { plan: plan.clone() },
        None => super::recorded_legacy_gate_invocation(argv)?,
    };
    let identity = serde_json::json!({
        "invocation": invocation.identity_digest().ok()?,
        "component": policy.component_id(),
        "component_cwd": policy.component_cwd,
    });
    Some(format!(
        "{:x}",
        Sha256::digest(identity.to_string().as_bytes())
    ))
}

/// The recorded demand samples under `key`, oldest first.
pub fn recorded_demand(store: &ObservationStore, key: &str) -> Result<Vec<GateDemandSample>> {
    Ok(store
        .coordination_record(GATE_DEMAND_RECORDS, key)?
        .and_then(|record| serde_json::from_value(record.payload["samples"].clone()).ok())
        .unwrap_or_default())
}

/// Append one run's demand under `key`. Runs without a wall time (receipts
/// from older runners) are not measurements.
pub(super) fn record_demand(
    store: &ObservationStore,
    key: &str,
    resources: &GateResources,
) -> Result<()> {
    if resources.wall_ms == 0 {
        return Ok(());
    }
    let sample = GateDemandSample {
        cpu_ms: resources
            .cpu_user_ms
            .saturating_add(resources.cpu_system_ms),
        wall_ms: resources.wall_ms,
    };
    // Concurrent gates of the same identity may race; retry the CAS briefly.
    for _ in 0..4 {
        let current = store.coordination_record(GATE_DEMAND_RECORDS, key)?;
        let mut samples: Vec<GateDemandSample> = current
            .as_ref()
            .and_then(|record| serde_json::from_value(record.payload["samples"].clone()).ok())
            .unwrap_or_default();
        push_sample(&mut samples, sample);
        let payload = serde_json::json!({ "samples": samples });
        let expected = current.as_ref().map_or(ExpectedRevision::Absent, |record| {
            ExpectedRevision::Revision(record.revision)
        });
        let outcome = store.put_coordination_record(
            GATE_DEMAND_RECORDS,
            key,
            expected,
            RecordWrite {
                state: "measured",
                payload: &payload,
                expires_at_ms: None,
            },
        )?;
        if matches!(outcome, RecordOutcome::Applied(_)) {
            return Ok(());
        }
    }
    Ok(())
}

/// The weight a gate reserves on a `cpus`-CPU host: its declared weight
/// (`policy.cpu_weights[label]`), else its recorded demand in the current
/// observation store, else the default. Never fails admission: an
/// unreadable store reads as an unseen gate.
pub fn resolve(
    argv: &[String],
    plan: Option<&TestExecutionPlan>,
    label: &str,
    policy: &AgentTaskGateEnvironmentPolicy,
    cpus: usize,
) -> GateWeight {
    let declared = policy.cpu_weights.get(label).copied();
    let samples = demand_key(argv, plan, policy)
        .and_then(|key| {
            let (path, _) = homeboy_core::observation::phase_context::current()?;
            let store = ObservationStore::open_initialized_at(path).ok()?;
            recorded_demand(&store, &key).ok()
        })
        .unwrap_or_default();
    GateWeight::derive(&samples, declared, cpus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_core::lab_capacity::gate_weight::GateWeightSource;

    fn report_with(
        argv: Vec<String>,
        cpu_ms: u64,
        wall_ms: u64,
    ) -> super::super::AgentTaskGateReport {
        let environment: super::super::AgentTaskGateEnvironment =
            serde_json::from_value(serde_json::json!({
                "resources": {
                    "cpu_user_ms": cpu_ms, "cpu_system_ms": 0,
                    "peak_rss_bytes": 0, "wall_ms": wall_ms,
                },
            }))
            .unwrap();
        super::super::AgentTaskGateReport::new(
            "gate-1",
            argv,
            0,
            String::new(),
            String::new(),
            None,
            super::super::AgentTaskGateVisibility::Visible,
            super::super::AgentTaskGateRevealPolicy::FullEvidence,
            environment,
        )
    }

    /// Recorded runs drive the next run's weight, per gate and component;
    /// an unseen gate takes the default and a declaration overrides both.
    #[test]
    fn gate_weight_resolves_from_recorded_runs_declared_override_and_default() {
        let root = tempfile::tempdir().unwrap();
        let store =
            ObservationStore::open_initialized_at(root.path().join("observations.db")).unwrap();
        let run = store
            .start_run(homeboy_core::observation::NewRunRecordBuilder::new("agent-task").build())
            .unwrap();
        let _scope = homeboy_core::observation::phase_context::for_run(&store, &run.id);
        let light = super::super::legacy_gate_argv("python3 -m json.tool data.json");
        let suite = super::super::legacy_gate_argv("cargo test --workspace");
        let policy = AgentTaskGateEnvironmentPolicy {
            admitted_component_id: Some("homeboy".into()),
            ..Default::default()
        };
        let unseen = resolve(&light, None, "python3 -m json.tool data.json", &policy, 32);
        assert_eq!(unseen.source, GateWeightSource::Default);
        assert_eq!(
            unseen.cpus,
            homeboy_core::lab_capacity::declared_gate_cpu_weight()
        );

        let light_key = demand_key(&light, None, &policy).unwrap();
        let suite_key = demand_key(&suite, None, &policy).unwrap();
        for _ in 0..3 {
            // ~0.1 CPU for 0.4 s, and ~7.5 CPUs for 40 s.
            super::super::telemetry::record(&report_with(light.clone(), 40, 400), Some(&light_key));
            super::super::telemetry::record(
                &report_with(suite.clone(), 300_000, 40_000),
                Some(&suite_key),
            );
        }
        // A receipt without wall time is not a measurement.
        super::super::telemetry::record(&report_with(light.clone(), 9_000, 0), Some(&light_key));
        assert_eq!(recorded_demand(&store, &light_key).unwrap().len(), 3);

        let measured = resolve(&light, None, "python3 -m json.tool data.json", &policy, 32);
        assert_eq!(measured.source, GateWeightSource::Measured);
        assert_eq!((measured.cpus, measured.light()), (1, true));
        let heavy = resolve(&suite, None, "cargo test --workspace", &policy, 32);
        assert_eq!((heavy.cpus, heavy.light()), (8, false));
        assert_eq!(
            resolve(&suite, None, "cargo test --workspace", &policy, 4).cpus,
            4
        );

        // The same command in another component is a different gate.
        let other = AgentTaskGateEnvironmentPolicy {
            admitted_component_id: Some("other".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve(&light, None, "python3 -m json.tool data.json", &other, 32).source,
            GateWeightSource::Default
        );

        // A declared weight overrides the measurement.
        let declared = AgentTaskGateEnvironmentPolicy {
            cpu_weights: [("cargo test --workspace".to_string(), 2)].into(),
            ..policy.clone()
        };
        let weight = resolve(&suite, None, "cargo test --workspace", &declared, 32);
        assert_eq!(
            (weight.cpus, weight.source),
            (2, GateWeightSource::Declared)
        );
    }
}
