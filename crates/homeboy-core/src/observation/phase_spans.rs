//! The shared write/read path for durable phase telemetry. No metadata copies
//! or artifact scans are needed; reads never reconcile or contact a runner.
use homeboy_control_plane_contract::{
    ControlPlaneEventAppendRequest, ControlPlaneEventSource, RunId,
    CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA,
};
use homeboy_engine_primitives::phase_timing::{
    PhaseStatus, PhaseTimingReport, MAX_PHASE_SPANS_PER_EVENT, PHASE_SPANS_EVENT_KIND,
};

use super::ObservationStore;
use crate::{Error, Result};

impl ObservationStore {
    /// Import runner timing evidence onto the controller owner timeline. Event
    /// identities make replay idempotent; callers validate the accepted job
    /// binding before importing.
    pub fn record_runner_phase_spans(
        &self,
        owner_run_id: &str,
        job_id: &str,
        events: &[crate::api_jobs::JobEvent],
    ) -> Result<()> {
        for event in events {
            let Some(data) = event.data.as_ref() else {
                continue;
            };
            let Some(value) = data.get("phase_spans") else {
                continue;
            };
            let report: PhaseTimingReport = serde_json::from_value(value.clone())
                .map_err(|error| Error::internal_unexpected(error.to_string()))?;
            let identity = format!("runner:{job_id}:{}", event.sequence);
            self.record_phase_spans(owner_run_id, &identity, &report)?;
        }
        Ok(())
    }

    /// Bind the shared timer to a run, propagating its context to nested work.
    pub fn phase_timer(&self, run_id: &str) -> homeboy_engine_primitives::phase_timing::PhaseTimer {
        let scope = super::phase_context::for_run(self, run_id);
        homeboy_engine_primitives::phase_timing::PhaseTimer::current().with_scope(scope)
    }

    /// Finish a phase whose start must survive process restarts. The owner keeps
    /// only the start timestamp in recovery state and calls this at completion.
    pub fn finish_run_phase(
        &self,
        run_id: &str,
        phase: &str,
        started_at: &str,
        failed: bool,
    ) -> Result<()> {
        let parse = |value: &str| {
            chrono::DateTime::parse_from_rfc3339(value)
                .map_err(|error| Error::internal_unexpected(error.to_string()))
        };
        let started = parse(started_at)?;
        let timestamp = started.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        if self
            .phase_spans(run_id)?
            .spans
            .iter()
            .any(|span| span.id == phase && span.started_at == timestamp)
        {
            return Ok(());
        }
        let mut timer = homeboy_engine_primitives::phase_timing::PhaseTimer::with_version(
            crate::build_identity::current().version,
        );
        let duration = chrono::Utc::now()
            .signed_duration_since(started)
            .to_std()
            .unwrap_or_default();
        if failed {
            timer.record_failed(phase, duration);
        } else {
            timer.record_ok(phase, duration);
        }
        let mut report = timer.into_report();
        report.spans[0].started_at = timestamp;
        self.record_phase_spans(run_id, &format!("{phase}:{started_at}"), &report)
    }

    /// Record a whole-run phase for workflows whose lifecycle spans processes.
    /// Unlike a scoped monotonic timer this uses the durable run origin. It is
    /// explicitly an inclusive owner span, not an additional sequential phase.
    pub fn record_run_phase(&self, run_id: &str, phase: &str, failed: bool) -> Result<()> {
        let spans = self.phase_spans(run_id)?;
        if spans.spans.iter().any(|span| {
            span.id == phase
                && (span.status == homeboy_engine_primitives::phase_timing::PhaseStatus::Failed)
                    == failed
        }) {
            return Ok(());
        }
        let Some(run) = self.get_run(run_id)? else {
            return Ok(());
        };
        let started_at = spans
            .spans
            .iter()
            .find(|span| span.id == phase)
            .map_or(run.started_at.as_str(), |span| span.started_at.as_str());
        let origin = chrono::DateTime::parse_from_rfc3339(started_at)
            .map_err(|error| Error::internal_unexpected(error.to_string()))?;
        let duration = chrono::Utc::now()
            .signed_duration_since(origin)
            .to_std()
            .unwrap_or_default();
        let mut timer = homeboy_engine_primitives::phase_timing::PhaseTimer::with_version(
            crate::build_identity::current().version,
        );
        if failed {
            timer.record_failed(phase, duration);
        } else {
            timer.record_ok(phase, duration);
        }
        let mut report = timer.into_report();
        report.spans[0].started_at = origin.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        self.record_phase_spans(
            run_id,
            &format!("whole-run:{phase}:{}", chrono::Utc::now().to_rfc3339()),
            &report,
        )
    }

    /// Append one completed timing report. The caller supplies a stable identity
    /// for this operation/attempt, so delivery retries cannot double-count it.
    /// Reports are capped per run as well as per event; progress heartbeats do
    /// not evict phase evidence or grow its durable footprint without bound.
    pub fn record_phase_spans(
        &self,
        run_id: &str,
        operation_id: &str,
        report: &PhaseTimingReport,
    ) -> Result<()> {
        if report.is_empty() {
            return Ok(());
        }
        if report.spans.len() > MAX_PHASE_SPANS_PER_EVENT
            || report.spans.iter().any(|span| {
                span.id.is_empty()
                    || span.id.len() > 128
                    || span.homeboy_version.len() > 128
                    || chrono::DateTime::parse_from_rfc3339(&span.started_at).is_err()
                    || span
                        .duration_ms
                        .is_some_and(|ms| !ms.is_finite() || ms < 0.0)
            })
        {
            return Err(Error::validation_invalid_argument(
                "phase_spans",
                "invalid or oversized phase timing report",
                None,
                None,
            ));
        }
        let run =
            RunId::new(run_id).map_err(|error| Error::internal_unexpected(error.to_string()))?;
        let identity = homeboy_engine_primitives::content_hash::sha256_hex(
            format!("phase-spans\0{run_id}\0{operation_id}").as_bytes(),
        );
        let request = ControlPlaneEventAppendRequest {
            schema: CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA.to_string(),
            idempotency_key: format!("phase-spans:{identity}"),
            actor: "homeboy:phase-timer".to_string(),
            kind: PHASE_SPANS_EVENT_KIND.to_string(),
            source: ControlPlaneEventSource {
                component: "phase-timer".to_string(),
                instance: operation_id
                    .starts_with("whole-run:")
                    .then(|| "whole-run".to_string()),
            },
            occurred_at: None,
            task: None,
            attempt: None,
            execution: None,
            data: serde_json::to_value(report)
                .map_err(|error| Error::internal_unexpected(error.to_string()))?,
            artifacts: vec![],
            evidence: vec![],
        };
        let digest = homeboy_engine_primitives::content_hash::sha256_hex(
            &serde_json::to_vec(&request)
                .map_err(|error| Error::internal_unexpected(error.to_string()))?,
        );
        self.append_control_plane_event(&run, &request, &identity, &digest)?;
        Ok(())
    }

    /// Read locally persisted timing reports, including reports older than the
    /// progress retention cursor. This is a projection of the run's ledger.
    pub fn phase_spans(&self, run_id: &str) -> Result<PhaseTimingReport> {
        let mut report = self.recorded_phase_spans(run_id)?;
        if let Some(run) = self.get_run(run_id)? {
            project_provider(&mut report, &run.metadata_json);
        }
        Ok(report)
    }

    /// Read the recorded timeline without loading a run or enriching provider timings.
    pub fn recorded_phase_spans(&self, run_id: &str) -> Result<PhaseTimingReport> {
        let run =
            RunId::new(run_id).map_err(|error| Error::internal_unexpected(error.to_string()))?;
        let mut report = PhaseTimingReport::default();
        for event in self.durable_control_plane_events(&run, PHASE_SPANS_EVENT_KIND)? {
            let recorded: PhaseTimingReport = serde_json::from_value(event.data)
                .map_err(|error| Error::internal_unexpected(error.to_string()))?;
            for mut span in recorded.spans {
                if span.attempt_id.is_none() {
                    span.attempt_id = event.attempt.as_ref().map(ToString::to_string);
                }
                if let Some(previous) = report.spans.iter_mut().find(|previous| {
                    (event.source.instance.as_deref() == Some("whole-run")
                        || previous.status == PhaseStatus::Running)
                        && previous.id == span.id
                        && previous.started_at == span.started_at
                        && previous.child_run_id == span.child_run_id
                        && previous.attempt_id == span.attempt_id
                }) {
                    *previous = span;
                } else {
                    report.spans.push(span);
                }
            }
        }
        Ok(report)
    }
}

// Only unambiguous command/outcome pairs can share an aggregate clock. Promotion
// gates already carry their own timestamps and must not be moved inside it.
fn project_provider(report: &mut PhaseTimingReport, metadata: &serde_json::Value) {
    let mut commands: Vec<_> = report
        .spans
        .iter()
        .filter(|s| s.id == "provider.command")
        .cloned()
        .collect();
    if commands.is_empty() {
        for phase in ["stage.lab.observe.runner.execute", "stage.lab.observe"] {
            commands = report
                .spans
                .iter()
                .filter(|s| s.id == phase)
                .cloned()
                .collect();
            if !commands.is_empty() {
                break;
            }
        }
    }
    let Some(outcomes) = metadata
        .pointer("/agent_task_aggregate/outcomes")
        .and_then(|v| v.as_array())
    else {
        return;
    };
    if commands.len() != 1 || outcomes.len() != 1 {
        return;
    }
    let Some(measured) = outcomes[0].get("metadata") else {
        return;
    };
    let mut parts = Vec::new();
    if let Some(ms) = measured["model_ms"].as_f64() {
        parts.push(("provider.model".to_string(), ms));
    }
    if let Some(tools) = measured["tool_ms_by_name"].as_object() {
        for (name, ms) in tools {
            if let Some(ms) = ms.as_f64() {
                if name == "bash" {
                    if let Some(classes) = measured["bash_ms_by_command_class"].as_object() {
                        let classified: Option<Vec<_>> = classes
                            .iter()
                            .map(|(class, value)| {
                                value
                                    .as_f64()
                                    .filter(|v| v.is_finite() && *v >= 0.0)
                                    .map(|ms| (format!("provider.tool.bash.{class}"), ms))
                            })
                            .collect();
                        if let Some(classified) = classified.filter(|parts| {
                            !parts.is_empty()
                                && (parts.iter().map(|(_, v)| v).sum::<f64>() - ms).abs() < 0.001
                        }) {
                            parts.extend(classified);
                            continue;
                        }
                    }
                }
                parts.push((format!("provider.tool.{name}"), ms));
            }
        }
    } else if let Some(ms) = measured["tool_ms"].as_f64() {
        parts.push(("provider.tool.unknown".into(), ms));
    }
    let total: f64 = parts.iter().map(|(_, ms)| ms).sum();
    if parts.iter().any(|(_, ms)| !ms.is_finite() || *ms < 0.0)
        || total > commands[0].duration_ms.unwrap_or_default()
    {
        return;
    }
    let Ok(start) = chrono::DateTime::parse_from_rfc3339(&commands[0].started_at) else {
        return;
    };
    let mut offset = 0.0;
    for (id, ms) in parts {
        if !report.spans.iter().any(|s| s.id == id) {
            let mut span = commands[0].clone();
            span.id = id;
            // Metadata apportions elapsed time, not the command's measured CPU.
            span.usage = None;
            span.duration_ms = Some(ms);
            span.started_at = (start + chrono::Duration::microseconds((offset * 1000.0) as i64))
                .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
            report.spans.push(span);
        }
        offset += ms;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lab_anchor_projection_preserves_guards() {
        use homeboy_engine_primitives::phase_timing::PhaseTimer;
        let execute = "stage.lab.observe.runner.execute";
        let observe = "stage.lab.observe";
        for (anchors, model_ms, outcome_count, expected) in [
            (vec![execute, observe], 20.0, 1, true),
            (vec![observe], 20.0, 1, true),
            (vec![execute, execute, observe], 20.0, 1, false),
            (vec![observe, observe], 20.0, 1, false),
            (vec![], 20.0, 1, false),
            (vec![execute], 20.0, 2, false),
            (vec![execute], -1.0, 1, false),
            (vec![execute], 100.0, 1, false),
        ] {
            let mut timer = PhaseTimer::new();
            for anchor in anchors {
                timer.record_ok(anchor, std::time::Duration::from_millis(100));
            }
            let mut report = timer.into_report();
            for span in &mut report.spans {
                span.usage = Some(
                    homeboy_engine_primitives::resource_usage::ResourceUsage::from_process_tree(
                        10, 5, 100,
                    ),
                );
            }
            let outcome = serde_json::json!({"metadata": {"model_ms": model_ms, "tool_ms_by_name": {"bash": 30}}});
            let metadata = serde_json::json!({"agent_task_aggregate": {"outcomes": vec![outcome; outcome_count]}});
            project_provider(&mut report, &metadata);
            assert_eq!(report.span("provider.model").is_some(), expected);
            assert_eq!(report.span("provider.tool.bash").is_some(), expected);
            assert!(report
                .spans
                .iter()
                .filter(|span| span.id.starts_with("provider."))
                .all(|span| span.usage.is_none()));
        }
    }

    #[test]
    fn bash_command_classes_surface_in_hotspots_without_double_counting() {
        use crate::performance_hotspots::{phase_hotspots, PhaseHotspotQuery};
        use homeboy_engine_primitives::phase_timing::PhaseTimer;
        let dir = tempfile::tempdir().unwrap();
        let store = ObservationStore::open_initialized_at(dir.path().join("classes.db")).unwrap();
        let run = store.start_run(super::super::NewRunRecordBuilder::new("agent-task")
            .metadata(serde_json::json!({"agent_task_aggregate":{"outcomes":[{"metadata":{
                "tool_ms_by_name":{"bash":60},
                "bash_ms_by_command_class":{"declared_gate":30,"build_test":20,"other":10}
            }}]}})).build()).unwrap();
        let mut timer = PhaseTimer::new();
        timer.record_ok("provider.command", std::time::Duration::from_millis(100));
        store
            .record_phase_spans(&run.id, "provider", &timer.into_report())
            .unwrap();
        let report = store.phase_spans(&run.id).unwrap();
        assert!(report.span("provider.tool.bash").is_none());
        let hotspots = phase_hotspots(
            &store,
            &PhaseHotspotQuery {
                kind: Some("agent-task".into()),
                last: 10,
                ..Default::default()
            },
        )
        .unwrap();
        for (class, expected) in [
            ("declared_gate", 30.0),
            ("build_test", 20.0),
            ("other", 10.0),
        ] {
            assert!(hotspots
                .phases
                .iter()
                .any(|row| row.phase == format!("provider.tool.bash.{class}")
                    && row.self_ms_total == expected));
        }
    }

    #[test]
    fn recorded_cook_aggregate_splits_provider_through_public_hotspots() {
        use crate::performance_hotspots::{phase_hotspots, PhaseHotspotQuery};
        use homeboy_engine_primitives::phase_timing::PhaseTimer;
        let aggregate: serde_json::Value = serde_json::from_str(include_str!("../../../homeboy-agents/src/agent_task_service/cook_tests/fixtures/incomplete_no_patch.json")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = ObservationStore::open_initialized_at(dir.path().join("timing.db")).unwrap();
        let run = store
            .start_run(
                super::super::NewRunRecordBuilder::new("agent-task")
                    .metadata(serde_json::json!({"agent_task_aggregate":aggregate}))
                    .build(),
            )
            .unwrap();
        let mut timer = PhaseTimer::new();
        timer.record_ok("provider.command", std::time::Duration::from_secs(900));
        store
            .record_phase_spans(&run.id, "provider", &timer.into_report())
            .unwrap();
        let first = store.phase_spans(&run.id).unwrap();
        assert_eq!(first, store.phase_spans(&run.id).unwrap());
        let hotspots = phase_hotspots(
            &store,
            &PhaseHotspotQuery {
                kind: Some("agent-task".into()),
                last: 10,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(hotspots
            .phases
            .iter()
            .any(|row| row.phase == "provider.model" && row.timing.p50_ms == 392072.0));
        assert!(hotspots
            .phases
            .iter()
            .any(|row| row.phase.starts_with("provider.tool.") && row.self_ms_total > 0.0));
        let total: f64 = hotspots.phases.iter().map(|row| row.self_ms_total).sum();
        assert!((total - 900000.0).abs() < 1.0);
    }

    #[test]
    fn whole_run_phase_tracks_latest_outcome_without_changing_matching_spans() {
        let dir = tempfile::tempdir().unwrap();
        let store = ObservationStore::open_initialized_at(dir.path().join("timing.db")).unwrap();
        let run = store
            .start_run(super::super::NewRunRecordBuilder::new("test").build())
            .unwrap();
        for failed in [true, false, true] {
            store.record_run_phase(&run.id, "cook", failed).unwrap();
            let report = store.phase_spans(&run.id).unwrap();
            assert_eq!(report.spans.len(), 1);
            assert_eq!(
                report.spans[0].status
                    == homeboy_engine_primitives::phase_timing::PhaseStatus::Failed,
                failed
            );
            assert_eq!(
                report.spans[0].started_at,
                chrono::DateTime::parse_from_rfc3339(&run.started_at)
                    .unwrap()
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            );
            store.record_run_phase(&run.id, "cook", failed).unwrap();
            assert_eq!(
                serde_json::to_value(store.phase_spans(&run.id).unwrap()).unwrap(),
                serde_json::to_value(report).unwrap()
            );
        }
    }
}
