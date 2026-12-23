//! Cross-run hotspot aggregation over durable phase spans.

use std::collections::{BTreeMap, BTreeSet};

use clap::Args;
use serde::Serialize;
use serde_json::Value;

use homeboy::core::observation::ObservationStore;
use homeboy::core::Error;

use super::{CmdResult, RunsOutput};

mod coverage;
use coverage::CohortCoverage;

#[derive(Args, Clone, Debug)]
pub struct RunsHotspotsArgs {
    /// Report timeline coverage including mission-linked runs, and largest unattributed gaps.
    #[arg(long)]
    pub coverage: bool,
    /// Aggregate durable phase spans for this run kind.
    #[arg(long)]
    pub kind: Option<String>,
    /// Restrict the phase cohort to this component.
    #[arg(long)]
    pub component: Option<String>,
    /// Restrict the run cohort to this Homeboy version.
    #[arg(long, conflicts_with_all = ["baseline_version", "candidate_version"])]
    pub homeboy_version: Option<String>,
    /// Compare run cohorts recorded by these two versions.
    #[arg(long, requires = "candidate_version")]
    pub baseline_version: Option<String>,
    #[arg(long, requires = "baseline_version")]
    pub candidate_version: Option<String>,
    /// Relative phase regression fraction (0.25 means 25%).
    #[arg(long, default_value_t = 0.25)]
    pub phase_regression_relative: f64,
    /// Minimum phase regression in milliseconds.
    #[arg(long, default_value_t = 5000.0)]
    pub phase_regression_floor_ms: f64,
    #[arg(long, default_value_t = 10)]
    pub min_phase_samples: usize,
    /// Homeboy-failure and unclassified-failure rate increase, as a fraction (0.05 means 5 points).
    #[arg(long, default_value_t = 0.05)]
    pub failure_rate_increase: f64,
    #[arg(long, default_value_t = 20)]
    pub min_missions: usize,
    /// Notify regressions once per resolved version pair via the existing outbox.
    #[arg(long, requires = "baseline_version")]
    pub notify_regressions: bool,
    #[arg(long, requires = "notification_route")]
    pub notification_transport: Option<String>,
    #[arg(long, requires = "notification_transport")]
    pub notification_route: Option<String>,
    /// Maximum recent matching runs to inspect (bounded at 1000).
    #[arg(long, default_value_t = 100)]
    pub last: usize,
    /// One or more persisted Homeboy run ids to inspect.
    #[arg(value_name = "RUN_ID")]
    pub run_ids: Vec<String>,

    /// Maximum ranked hotspots to return.
    #[arg(long, default_value_t = 20)]
    pub limit: usize,
}

impl Default for RunsHotspotsArgs {
    fn default() -> Self {
        Self {
            coverage: false,
            kind: None,
            component: None,
            homeboy_version: None,
            baseline_version: None,
            candidate_version: None,
            phase_regression_relative: 0.25,
            phase_regression_floor_ms: 5000.0,
            min_phase_samples: 10,
            failure_rate_increase: 0.05,
            min_missions: 20,
            notify_regressions: false,
            notification_transport: None,
            notification_route: None,
            last: 100,
            run_ids: vec![],
            limit: 20,
        }
    }
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct RunsHotspotsOutput {
    pub store_write_health: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub coverage: Vec<homeboy::core::observation::PhaseCoverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cohort_coverage: Option<CohortCoverage>,
    pub command: &'static str,
    pub run_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase_hotspots: Option<homeboy::core::performance_hotspots::PhaseHotspots>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cook_wall_time: Option<super::cook_timing::CookWallTimeSummary>,
    pub gate_resources: Vec<super::gate_resources::GateCost>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub section_cohorts: BTreeMap<&'static str, SectionCohort>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct SectionCohort {
    pub run_count: usize,
    pub versions: BTreeMap<String, usize>,
}

pub(crate) fn runs_hotspots(
    store: &ObservationStore,
    args: RunsHotspotsArgs,
) -> CmdResult<RunsOutput> {
    let limit = args.limit.clamp(1, 500);
    let version_scoped = args.homeboy_version.is_some()
        || args.baseline_version.is_some()
        || args.candidate_version.is_some();
    if args.coverage && args.run_ids.is_empty() && args.kind.is_none() && !version_scoped {
        return Err(Error::validation_invalid_argument(
            "coverage",
            "coverage requires positional run ids, --kind, or a version selection",
            None,
            None,
        ));
    }
    if args.coverage && !args.run_ids.is_empty() {
        if args.kind.is_some() || args.component.is_some() || version_scoped {
            return Err(Error::validation_invalid_argument(
                "coverage",
                "positional coverage run ids cannot be combined with cohort selectors",
                None,
                None,
            ));
        }
        let run_ids = args.run_ids;
        let mut versions = BTreeMap::new();
        let coverage = run_ids
            .iter()
            .map(|id| {
                let run = store
                    .get_run(id)?
                    .ok_or_else(|| Error::internal_unexpected("run not found"))?;
                *versions
                    .entry(homeboy::core::performance_hotspots::run_version(&run).to_owned())
                    .or_insert(0) += 1;
                store.phase_coverage_for_run(&run, limit, false)
            })
            .collect::<homeboy::core::Result<Vec<_>>>()?;
        let section_cohorts = BTreeMap::from([(
            "cohort_coverage",
            SectionCohort {
                run_count: run_ids.len(),
                versions,
            },
        )]);
        return Ok((
            RunsOutput::Hotspots(RunsHotspotsOutput {
                store_write_health: store.write_health()?,
                cohort_coverage: Some(CohortCoverage::summarize(&coverage, limit, None, None)),
                section_cohorts,
                coverage,
                command: "runs.hotspots",
                run_ids,
                phase_hotspots: None,
                cook_wall_time: None,
                gate_resources: vec![],
            }),
            0,
        ));
    }
    if args.kind.is_some() || args.component.is_some() || version_scoped {
        if !args.run_ids.is_empty() {
            return Err(Error::validation_invalid_argument(
                "run_id",
                "phase cohorts use --last rather than artifact run ids",
                None,
                None,
            ));
        }
        if args.baseline_version.is_some() != args.candidate_version.is_some() {
            return Err(Error::validation_invalid_argument(
                "baseline-version",
                "both comparison versions are required",
                None,
                None,
            ));
        }
        let thresholds = homeboy::core::performance_hotspots::RegressionThresholds {
            phase_relative: args.phase_regression_relative,
            phase_floor_ms: args.phase_regression_floor_ms,
            phase_samples: args.min_phase_samples,
            failure_rate: args.failure_rate_increase,
            missions: args.min_missions,
        };
        if !thresholds.phase_relative.is_finite()
            || thresholds.phase_relative < 0.0
            || !thresholds.phase_floor_ms.is_finite()
            || thresholds.phase_floor_ms < 0.0
            || !thresholds.failure_rate.is_finite()
            || !(0.0..=1.0).contains(&thresholds.failure_rate)
            || thresholds.phase_samples == 0
            || thresholds.missions == 0
        {
            return Err(Error::validation_invalid_argument(
                "thresholds",
                "thresholds must be finite, nonnegative; sample minima must be positive",
                None,
                None,
            ));
        }
        let route = args
            .notification_transport
            .as_deref()
            .zip(args.notification_route.as_deref())
            .map(|(transport, route)| {
                homeboy::core::notification_route::NotificationRoute::new(transport, route)
            })
            .transpose()?;
        let agent_task = args.kind.as_deref().is_none_or(|kind| kind == "agent-task");
        let mut phases = homeboy::core::performance_hotspots::compare_phase_hotspots(
            store,
            &homeboy::core::performance_hotspots::PhaseHotspotQuery {
                kind: args.kind,
                component: args.component,
                homeboy_version: args.homeboy_version,
                baseline_version: args.baseline_version,
                candidate_version: args.candidate_version,
                last: args.last,
            },
            &thresholds,
        )?;
        let (baseline_ids, candidate_ids) =
            phases.comparison.as_ref().map_or((None, None), |pair| {
                let ids = |version: Option<&String>| {
                    version.map(|v| {
                        phases
                            .run_ids_by_version
                            .get(v)
                            .map_or(&[][..], Vec::as_slice)
                    })
                };
                (
                    ids(pair.baseline_version.as_ref()),
                    ids(pair.candidate_version.as_ref()),
                )
            });
        let cook_wall_time = if agent_task {
            let mut samples = Vec::new();
            let mut seen = BTreeSet::new();
            for id in &phases.run_ids {
                if let Some(run) = store.get_run(id)? {
                    let cook_id = run
                        .metadata_json
                        .pointer("/agent_task_run/cook_membership/cook_id")
                        .and_then(Value::as_str)
                        .unwrap_or(&run.id);
                    if seen.insert(cook_id.to_string()) {
                        if let Some(ms) = super::cook_timing::submission_to_pr_ms(store, &run)? {
                            samples.push(ms);
                        }
                    }
                }
            }
            Some(super::cook_timing::CookWallTimeSummary::from_samples(
                samples,
            ))
        } else {
            None
        };
        let gate_resources = if agent_task {
            super::gate_resources::load(store, &phases.run_ids, baseline_ids, candidate_ids)?
        } else {
            vec![]
        };
        let (coverage, cohort_coverage) = if args.coverage {
            let coverage = phases
                .run_ids
                .iter()
                .map(|id| {
                    let run = store
                        .get_run(id)?
                        .ok_or_else(|| Error::internal_unexpected("run not found"))?;
                    store.phase_coverage_for_run(&run, limit, version_scoped)
                })
                .collect::<homeboy::core::Result<Vec<_>>>()?;
            let summary = CohortCoverage::summarize(&coverage, limit, baseline_ids, candidate_ids);
            (coverage, Some(summary))
        } else {
            (vec![], None)
        };
        let cohort = SectionCohort {
            run_count: phases.run_ids.len(),
            versions: phases
                .run_ids_by_version
                .iter()
                .map(|(v, ids)| (v.clone(), ids.len()))
                .collect(),
        };
        let mut section_cohorts = BTreeMap::from([
            ("phase_hotspots", cohort.clone()),
            ("reliability", cohort.clone()),
        ]);
        if agent_task {
            section_cohorts.insert("cook_wall_time", cohort.clone());
            section_cohorts.insert("gate_resources", cohort.clone());
        }
        if args.coverage {
            section_cohorts.insert("cohort_coverage", cohort);
        }
        let regressed = phases.comparison.as_ref().is_some_and(|c| {
            c.verdict == homeboy_engine_primitives::metric_comparison::CohortStatus::Regressed
        });
        if args.notify_regressions && regressed {
            if let Some(comparison) = &phases.comparison {
                homeboy::core::performance_hotspots::notify_regression(comparison, route.as_ref());
            }
        }
        let exit_code = if regressed { 1 } else { 0 };
        phases.phases.truncate(limit);
        phases.runner_jobs_by_bytes_written.truncate(limit);
        return Ok((
            RunsOutput::Hotspots(RunsHotspotsOutput {
                store_write_health: store.write_health()?,
                command: "runs.hotspots",
                cohort_coverage,
                section_cohorts,
                run_ids: phases.run_ids.clone(),
                phase_hotspots: Some(phases),
                cook_wall_time,
                gate_resources,
                coverage,
            }),
            exit_code,
        ));
    }
    Err(Error::validation_invalid_argument(
        "kind",
        "select a phase cohort with --kind, --component, or a version; use --coverage for individual runs",
        None,
        None,
    ))
}

#[cfg(test)]
mod tests {

    use homeboy::core::observation::{ObservationStore, RunStatus};
    use serde_json::json;

    use super::*;

    #[test]
    fn agent_task_hotspots_include_publication_distribution_and_stdout() {
        use homeboy_engine_primitives::phase_timing::PhaseTimer;
        let dir = tempfile::tempdir().unwrap();
        let store = ObservationStore::open_initialized_at(dir.path().join("runs.sqlite")).unwrap();
        let mut run = store.start_run(homeboy::core::observation::NewRunRecordBuilder::new("agent-task")
            .metadata(json!({"agent_task_run": {"metadata": {"cook_delivery": {"delivery": {"publication": {"published": true}}}}}}))
            .build()).unwrap();
        run.started_at = "2026-01-01T00:00:00Z".into();
        store.upsert_imported_run(&run).unwrap();
        let mut timer = PhaseTimer::new();
        timer.record_ok("publish", std::time::Duration::from_millis(500));
        let mut report = timer.into_report();
        report.spans[0].started_at = "2026-01-01T00:00:01Z".into();
        store
            .record_phase_spans(&run.id, "publish", &report)
            .unwrap();
        let (output, _) = runs_hotspots(
            &store,
            RunsHotspotsArgs {
                kind: Some("agent-task".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let payload = serde_json::to_value(output).unwrap();
        assert_eq!(
            payload["payload"]["cook_wall_time"],
            json!({
                "count": 1, "p50_ms": 1500.0, "p95_ms": 1500.0, "mean_ms": 1500.0
            })
        );
        let stdout = crate::commands::runs_summary::render_runs_hotspots_summary(&payload).unwrap();
        assert!(stdout.contains("count=1 p50=1500 p95=1500 mean=1500"));

        let evidence = tempfile::NamedTempFile::new().unwrap();
        store.record_artifact_with_metadata(&run.id, "agent_task_gate_resources", evidence.path(), json!({
            "phase":"gate.cargo-test", "resources":{"cpu_user_ms":40,"cpu_system_ms":8,"peak_rss_bytes":4096},
            "cargo_target":{"growth_bytes":50}
        })).unwrap();
        let (output, _) = runs_hotspots(
            &store,
            RunsHotspotsArgs {
                kind: Some("agent-task".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let payload = serde_json::to_value(output).unwrap();
        assert_eq!(payload["payload"]["gate_resources"][0]["total_cpu_ms"], 48);
        assert_eq!(
            payload["payload"]["gate_resources"][0]["total_growth_bytes"],
            50
        );
        let stdout = crate::commands::runs_summary::render_runs_hotspots_summary(&payload).unwrap();
        assert!(stdout.contains("gate.cargo-test: samples=1 CPU total=48ms p50=48.0ms peak RSS=4096B growth=50B (samples=1)"));
    }

    #[test]
    fn coverage_reads_run_spans() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            ObservationStore::open_initialized_at(dir.path().join("coverage.sqlite")).unwrap();
        let mission = store
            .start_run(homeboy::core::observation::NewRunRecordBuilder::new("agent-task").build())
            .unwrap();
        let run = store
            .start_run_in_mission(
                homeboy::core::observation::NewRunRecordBuilder::new("agent-task").build(),
                &mission.id,
            )
            .unwrap();
        store
            .phase_timer(&run.id)
            .time::<_, homeboy::core::Error>("terminal.record", || {
                std::thread::sleep(std::time::Duration::from_millis(5));
                Ok(())
            })
            .unwrap();
        store.finish_run(&run.id, RunStatus::Pass, None).unwrap();
        store
            .finish_run(&mission.id, RunStatus::Pass, None)
            .unwrap();
        let expected_attempt = store.phase_coverage(&run.id, 10).unwrap();
        let (output, exit) = runs_hotspots(
            &store,
            RunsHotspotsArgs {
                coverage: true,
                run_ids: vec![mission.id.clone(), run.id.clone()],
                limit: 10,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(exit, 0);
        let RunsOutput::Hotspots(output) = output else {
            panic!("hotspots output expected")
        };
        assert_eq!(output.coverage.len(), 2);
        assert_eq!(output.coverage[0].run_id, mission.id);
        assert!(output.coverage[0].covered_ms >= 4.0);
        // Run timestamps have millisecond resolution and coverage is clipped to
        // each run's own window, so the attempt can lose a sub-millisecond tail.
        assert!((output.coverage[0].covered_ms - expected_attempt.covered_ms).abs() < 1.0);
        assert_eq!(output.coverage[1], expected_attempt);
        assert!(store.phase_spans(&mission.id).unwrap().spans.is_empty());
    }

    #[test]
    fn coverage_selects_a_bounded_kind_cohort() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            ObservationStore::open_initialized_at(dir.path().join("cohort.sqlite")).unwrap();
        store
            .start_run(homeboy::core::observation::NewRunRecordBuilder::new("unrelated").build())
            .unwrap();
        let run = store
            .start_run(homeboy::core::observation::NewRunRecordBuilder::new("agent-task").build())
            .unwrap();
        store.finish_run(&run.id, RunStatus::Pass, None).unwrap();
        let (output, exit) = runs_hotspots(
            &store,
            RunsHotspotsArgs {
                coverage: true,
                kind: Some("agent-task".into()),
                last: 10,
                ..Default::default()
            },
        )
        .unwrap();
        let RunsOutput::Hotspots(output) = output else {
            panic!("hotspots output expected")
        };
        assert_eq!(exit, 0);
        assert_eq!(output.run_ids, vec![run.id.clone()]);
        assert_eq!(
            output.coverage,
            vec![store.phase_coverage(&run.id, 20).unwrap()]
        );
    }

    #[test]
    fn coverage_cohort_weights_wall_time_and_ranks_gaps_across_runs() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            ObservationStore::open_initialized_at(dir.path().join("coverage.sqlite")).unwrap();
        let mut ids = Vec::new();
        for (wall, covered) in [(100, 80), (300, 100)] {
            let mut run = store
                .start_run(
                    homeboy::core::observation::NewRunRecordBuilder::new("agent-task").build(),
                )
                .unwrap();
            run.started_at = "2026-01-01T00:00:00.000Z".into();
            run.finished_at = Some(format!("2026-01-01T00:00:00.{wall:03}Z"));
            store.upsert_imported_run(&run).unwrap();
            let mut timer = homeboy_engine_primitives::phase_timing::PhaseTimer::new();
            timer.record_ok("work", std::time::Duration::from_millis(covered));
            let mut report = timer.into_report();
            report.spans[0].started_at = run.started_at.clone();
            store.record_phase_spans(&run.id, "work", &report).unwrap();
            ids.push(run.id);
        }
        let (RunsOutput::Hotspots(output), _) = runs_hotspots(
            &store,
            RunsHotspotsArgs {
                coverage: true,
                kind: Some("agent-task".into()),
                limit: 1,
                ..Default::default()
            },
        )
        .unwrap() else {
            panic!("hotspots expected")
        };
        let summary = output.cohort_coverage.unwrap();
        assert_eq!(summary.totals.wall_ms, 400.0);
        assert_eq!(summary.totals.unattributed_ms, 220.0);
        assert!((summary.totals.unattributed_percentage - 55.0).abs() < 1e-9);
        assert_eq!(summary.largest_gaps.len(), 1);
        assert_eq!(summary.largest_gaps[0].run_id, ids[1]);
        assert_eq!(summary.largest_gaps[0].gap.duration_ms, 200.0);
        assert_eq!(output.coverage.len(), 2);
    }

    #[test]
    fn phase_regression_exit_tracks_verdict_before_display_limit() {
        use homeboy_engine_primitives::phase_timing::PhaseTimer;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let store = ObservationStore::open_initialized_at(dir.path().join("runs.sqlite")).unwrap();
        for (version, duration) in [("before", 20_000), ("after", 30_000)] {
            for _ in 0..10 {
                let run = store
                    .start_run(
                        homeboy::core::observation::NewRunRecordBuilder::new("agent-task")
                            .homeboy_version(version)
                            .build(),
                    )
                    .unwrap();
                let mut timer = PhaseTimer::with_version(version);
                timer.record_ok("slow_unchanged", Duration::from_millis(100_000));
                timer.record_ok("regressed", Duration::from_millis(duration));
                store
                    .record_phase_spans(&run.id, "attempt", &timer.into_report())
                    .unwrap();
            }
        }
        let args = RunsHotspotsArgs {
            kind: Some("agent-task".into()),
            baseline_version: Some("before".into()),
            candidate_version: Some("after".into()),
            limit: 1,
            ..Default::default()
        };
        let (output, exit) = runs_hotspots(&store, args.clone()).unwrap();
        assert_eq!(exit, 1);
        let payload = serde_json::to_value(&output).unwrap();
        let response =
            super::super::super::utils::response::cli_response_for_json_result_for_command(
                &Ok(payload.clone()),
                exit,
                "runs",
                None,
            );
        assert_eq!(response.data, Some(payload));
        let cause = response
            .diagnostics
            .unwrap()
            .failure_digest
            .unwrap()
            .summary;
        assert!(cause.contains("regressed"), "{cause}");
        assert!(cause.contains("before"), "{cause}");
        assert!(cause.contains("after"), "{cause}");
        assert!(cause.contains("phase.regressed.p50_ms"), "{cause}");
        assert!(cause.contains("20000"), "{cause}");
        assert!(cause.contains("30000"), "{cause}");
        assert_eq!(response.summary.as_deref(), Some(cause.as_str()));
        let RunsOutput::Hotspots(output) = output else {
            panic!("expected hotspots");
        };
        let phases = output.phase_hotspots.unwrap();
        assert_eq!(phases.phases.len(), 1);
        assert_eq!(phases.comparison.unwrap().regressions.len(), 2);
        let (output, exit) = runs_hotspots(
            &store,
            RunsHotspotsArgs {
                phase_regression_relative: 1.0,
                ..args.clone()
            },
        )
        .unwrap();
        assert_eq!(exit, 0);
        let response =
            super::super::super::utils::response::cli_response_for_json_result_for_command(
                &Ok(serde_json::to_value(output).unwrap()),
                exit,
                "runs",
                None,
            );
        assert!(response.diagnostics.is_none());
        let (_, exit) = runs_hotspots(
            &store,
            RunsHotspotsArgs {
                min_phase_samples: 11,
                ..args
            },
        )
        .unwrap();
        assert_eq!(exit, 0);
    }
}
