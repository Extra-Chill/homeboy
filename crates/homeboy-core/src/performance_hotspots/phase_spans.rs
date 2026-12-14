//! Bounded, read-only phase projection over the canonical local run ledger.
use std::collections::BTreeMap;

use serde::Serialize;

use crate::observation::{runs_service, ObservationStore, RunListFilter, RunRecord};
use crate::Result;
use homeboy_engine_primitives::phase_timing::PhaseStatus;

#[derive(Debug, Clone, Default)]
pub struct PhaseHotspotQuery {
    pub kind: Option<String>,
    pub component: Option<String>,
    pub homeboy_version: Option<String>,
    pub baseline_version: Option<String>,
    pub candidate_version: Option<String>,
    pub last: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhasePercentiles {
    pub samples: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhaseHotspot {
    pub phase: String,
    pub timing: PhasePercentiles,
    /// Exclusive time: each instant of a run counts once, for its innermost
    /// (shortest) covering span. Overlap delegated to an included child
    /// counts only on the child timeline.
    pub self_ms_total: f64,
    /// Fraction of the cohort's summed exclusive time.
    pub self_share: f64,
    pub failed: usize,
    pub skipped: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<PhasePercentiles>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<PhasePercentiles>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p50_delta_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p95_delta_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhaseHotspots {
    pub run_ids: Vec<String>,
    #[serde(skip)]
    pub run_ids_by_version: BTreeMap<String, Vec<String>>,
    pub runs_with_spans: usize,
    /// Runs lacking spans are not zero-duration samples.
    pub runs_without_spans: usize,
    pub phases: Vec<PhaseHotspot>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub runner_jobs_by_bytes_written: Vec<RunnerJobWrites>,
    pub reliability: super::Reliability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison: Option<super::RegressionComparison>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunnerJobWrites {
    pub run_id: String,
    pub job_id: String,
    pub homeboy_version: String,
    pub bytes_written: u64,
    pub estimated: bool,
}

#[derive(Default)]
struct Samples {
    all: Vec<f64>,
    baseline: Vec<f64>,
    candidate: Vec<f64>,
    self_ms: f64,
    failed: usize,
    skipped: usize,
}

#[derive(Debug)]
struct Interval {
    start: f64,
    end: f64,
    phase: String,
    child_run_id: Option<String>,
}

fn timestamp_ms(timestamp: &str) -> Option<f64> {
    Some(
        chrono::DateTime::parse_from_rfc3339(timestamp)
            .ok()?
            .timestamp_micros() as f64
            / 1000.0,
    )
}

/// Delimit delegated time by both the linked wait and the child evidence in
/// this cohort. Mask it on the entire parent timeline, including wrappers.
fn delegated_intervals(
    run: &RunRecord,
    intervals: &[Interval],
    coverage: &BTreeMap<&str, Vec<(f64, f64)>>,
    mission_attempts: &BTreeMap<String, Vec<(f64, f64)>>,
) -> Vec<(f64, f64)> {
    union(
        intervals
            .iter()
            .filter_map(|span| {
                let child_id = span.child_run_id.as_deref().filter(|id| *id != run.id)?;
                Some(
                    coverage
                        .get(child_id)
                        .into_iter()
                        .flatten()
                        .chain(mission_attempts.get(child_id).into_iter().flatten())
                        .filter_map(move |&(start, end)| {
                            let overlap = (start.max(span.start), end.min(span.end));
                            (overlap.0 < overlap.1).then_some(overlap)
                        }),
                )
            })
            .flatten()
            // The mission row is an inclusive timeline for its attempts.
            .chain(mission_attempts.get(&run.id).into_iter().flatten().copied())
            .collect(),
    )
}

fn union(mut intervals: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (start, end) in intervals {
        if let Some(last) = merged.last_mut().filter(|last| start <= last.1) {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

/// Attribute each nondelegated elementary interval to its shortest span.
fn exclusive_ms<'a>(intervals: &'a [Interval], delegated: &[(f64, f64)]) -> BTreeMap<&'a str, f64> {
    let mut points = intervals
        .iter()
        .flat_map(|span| [span.start, span.end])
        .chain(delegated.iter().flat_map(|&(start, end)| [start, end]))
        .collect::<Vec<_>>();
    points.sort_by(f64::total_cmp);
    points.dedup();
    let mut exclusive = BTreeMap::new();
    let mut delegated = delegated.iter().peekable();
    for window in points.windows(2) {
        while delegated.peek().is_some_and(|(_, end)| *end <= window[0]) {
            delegated.next();
        }
        if delegated
            .peek()
            .is_some_and(|(start, _)| *start <= window[0])
        {
            continue;
        }
        let innermost = intervals
            .iter()
            .filter(|span| span.start <= window[0] && span.end >= window[1])
            .min_by(|a, b| (a.end - a.start).total_cmp(&(b.end - b.start)));
        if let Some(span) = innermost {
            *exclusive.entry(span.phase.as_str()).or_default() += window[1] - window[0];
        }
    }
    exclusive
}

fn child_coverage<'a>(
    timelines: &[(&'a RunRecord, Vec<Interval>)],
) -> BTreeMap<&'a str, Vec<(f64, f64)>> {
    timelines
        .iter()
        .filter_map(|(run, spans)| {
            let start = timestamp_ms(&run.started_at)?;
            let end = match run.finished_at.as_deref() {
                Some(end) => timestamp_ms(end)?,
                None => chrono::Utc::now().timestamp_micros() as f64 / 1000.0,
            };
            let covered = spans
                .iter()
                .filter_map(|span| {
                    let clipped = (span.start.max(start), span.end.min(end));
                    (clipped.0 < clipped.1).then_some(clipped)
                })
                .collect();
            Some((run.id.as_str(), union(covered)))
        })
        .collect()
}

fn percentiles(mut values: Vec<f64>) -> Option<PhasePercentiles> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    // Nearest-rank percentiles, including both endpoints for singleton sets.
    let rank = |fraction: f64| ((values.len() as f64 * fraction).ceil() as usize).saturating_sub(1);
    Some(PhasePercentiles {
        samples: values.len(),
        p50_ms: values[rank(0.50)],
        p95_ms: values[rank(0.95)],
    })
}

/// Scan at most 1000 recent matching rows. This deliberately does not use
/// `require_run` (which can hydrate remote evidence). Kind/component filtering
/// is pushed into the store; all metrics use the selected run's version.
pub fn phase_hotspots(
    store: &ObservationStore,
    query: &PhaseHotspotQuery,
) -> Result<PhaseHotspots> {
    super::compare_phase_hotspots(store, query, &super::RegressionThresholds::default())
}

pub(super) fn recent_runs(
    store: &ObservationStore,
    query: &PhaseHotspotQuery,
) -> Result<Vec<RunRecord>> {
    let runs = store.list_runs_best_effort(RunListFilter {
        kind: query.kind.clone(),
        component_id: query.component.clone(),
        limit: Some(query.last.clamp(1, 1000) as i64),
        ..Default::default()
    })?;
    Ok(runs_service::dedupe_runner_execution_mirrors(runs).canonical)
}

pub fn run_version(run: &RunRecord) -> &str {
    run.homeboy_version
        .as_deref()
        .filter(|v| !v.is_empty())
        .unwrap_or("unknown")
}

pub(super) fn phase_hotspots_raw(
    store: &ObservationStore,
    query: &PhaseHotspotQuery,
    runs: &[RunRecord],
) -> Result<PhaseHotspots> {
    let runs = runs
        .iter()
        .filter(|run| {
            let version = run_version(run);
            query
                .homeboy_version
                .as_deref()
                .is_none_or(|v| v == version)
                && (query.candidate_version.is_none()
                    || query.baseline_version.as_deref() == Some(version)
                    || query.candidate_version.as_deref() == Some(version))
        })
        .collect::<Vec<_>>();
    let reliability = super::reliability::reliability(store, &runs, query);
    let mut groups: BTreeMap<String, Samples> = BTreeMap::new();
    let mut runs_with_spans = 0;
    let mut writers = BTreeMap::<String, RunnerJobWrites>::new();
    let run_ids = runs.iter().map(|run| run.id.clone()).collect::<Vec<_>>();
    let mut run_ids_by_version = BTreeMap::<_, Vec<_>>::new();
    let mut timelines = Vec::new();
    for &run in &runs {
        let version = run_version(run);
        run_ids_by_version
            .entry(version.to_owned())
            .or_default()
            .push(run.id.clone());
        let report = match store.phase_spans(&run.id) {
            Ok(report) => report,
            Err(error) => {
                crate::log_status!("runs", "skipping malformed phase row {}: {}", run.id, error);
                continue;
            }
        };
        let mut has_spans = false;
        let mut intervals = Vec::new();
        for span in report.spans {
            let Some(start) = timestamp_ms(&span.started_at) else {
                crate::log_status!(
                    "runs",
                    "skipping malformed phase timestamp for {}: {}",
                    run.id,
                    span.id
                );
                continue;
            };
            has_spans = true;
            let group = groups.entry(span.id.clone()).or_default();
            if span.status == PhaseStatus::Skipped {
                group.skipped += 1;
                continue;
            }
            let Some(ms) = span.duration_ms.filter(|ms| ms.is_finite() && *ms >= 0.0) else {
                if span.duration_ms.is_some() {
                    crate::log_status!(
                        "runs",
                        "skipping invalid phase duration for {}: {}",
                        run.id,
                        span.id
                    );
                }
                continue;
            };
            if (query.baseline_version.is_none() && query.candidate_version.is_none())
                || query.baseline_version.as_deref() == Some(version)
                || query.candidate_version.as_deref() == Some(version)
            {
                if let Some((usage, job_id, bytes_written)) =
                    span.usage.as_ref().and_then(|usage| {
                        Some((usage, usage.runner_job_id.as_ref()?, usage.io_write_bytes?))
                    })
                {
                    writers
                        .entry(job_id.clone())
                        .or_insert_with(|| RunnerJobWrites {
                            run_id: run.id.clone(),
                            job_id: job_id.clone(),
                            homeboy_version: version.to_owned(),
                            bytes_written,
                            estimated: usage.estimated,
                        });
                }
            }
            group.all.push(ms);
            intervals.push(Interval {
                start,
                end: start + ms,
                phase: span.id,
                child_run_id: span.child_run_id,
            });
            if span.status == PhaseStatus::Failed {
                group.failed += 1;
            }
            if query.baseline_version.as_deref() == Some(version) {
                group.baseline.push(ms);
            }
            if query.candidate_version.as_deref() == Some(version) {
                group.candidate.push(ms);
            }
        }
        if has_spans {
            runs_with_spans += 1;
            timelines.push((run, intervals));
        }
    }
    let coverage = child_coverage(&timelines);
    let mut mission_attempts: BTreeMap<String, Vec<(f64, f64)>> = BTreeMap::new();
    for (&run_id, covered) in &coverage {
        if !covered.is_empty() {
            if let Ok(Some(mission)) = store.get_run_mission(run_id) {
                if mission != run_id {
                    mission_attempts.entry(mission).or_default().extend(covered);
                }
            }
        }
    }
    for covered in mission_attempts.values_mut() {
        *covered = union(std::mem::take(covered));
    }
    for (run, intervals) in &timelines {
        let delegated = delegated_intervals(run, intervals, &coverage, &mission_attempts);
        for (phase, ms) in exclusive_ms(intervals, &delegated) {
            groups.entry(phase.to_string()).or_default().self_ms += ms;
        }
    }
    let self_ms_sum: f64 = groups.values().map(|samples| samples.self_ms).sum();
    let mut phases = groups
        .into_iter()
        .filter_map(|(phase, samples)| {
            let timing = percentiles(samples.all)?;
            let baseline = percentiles(samples.baseline);
            let candidate = percentiles(samples.candidate);
            let p50_delta_ms = baseline
                .as_ref()
                .zip(candidate.as_ref())
                .map(|(b, c)| c.p50_ms - b.p50_ms);
            let p95_delta_ms = baseline
                .as_ref()
                .zip(candidate.as_ref())
                .map(|(b, c)| c.p95_ms - b.p95_ms);
            Some(PhaseHotspot {
                phase,
                timing,
                self_ms_total: samples.self_ms,
                self_share: if self_ms_sum > 0.0 {
                    samples.self_ms / self_ms_sum
                } else {
                    0.0
                },
                failed: samples.failed,
                skipped: samples.skipped,
                baseline,
                candidate,
                p50_delta_ms,
                p95_delta_ms,
            })
        })
        .collect::<Vec<_>>();
    phases.sort_by(|a, b| {
        b.self_ms_total
            .total_cmp(&a.self_ms_total)
            .then(a.phase.cmp(&b.phase))
    });
    let mut runner_jobs_by_bytes_written: Vec<_> = writers.into_values().collect();
    runner_jobs_by_bytes_written
        .sort_by_key(|row| (std::cmp::Reverse(row.bytes_written), row.job_id.clone()));
    Ok(PhaseHotspots {
        runner_jobs_by_bytes_written,
        runs_without_spans: run_ids.len() - runs_with_spans,
        run_ids,
        run_ids_by_version,
        runs_with_spans,
        phases,
        reliability,
        comparison: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observation::RunStatus;
    use homeboy_engine_primitives::phase_timing::PhaseTimer;
    use std::time::Duration;

    #[test]
    fn performance_hotspots_scoped_run_fixture_records_failure_and_offset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observations.sqlite");
        let store = ObservationStore::open_initialized_at(&path).unwrap();
        let run = store
            .start_run(crate::observation::NewRunRecordBuilder::new("agent-task").build())
            .unwrap();
        std::thread::sleep(Duration::from_millis(2));
        let result: crate::Result<()> = store
            .phase_timer(&run.id)
            .time::<_, crate::Error>("stage.transfer", || {
                Err(crate::Error::internal_unexpected("transfer fixture failed"))
            });
        assert!(result.is_err());
        let spans = store.phase_spans(&run.id).unwrap();
        assert_eq!(spans.spans.len(), 1);
        assert_eq!(spans.spans[0].status, PhaseStatus::Failed);
        assert!(
            chrono::DateTime::parse_from_rfc3339(&spans.spans[0].started_at).unwrap()
                >= chrono::DateTime::parse_from_rfc3339(&run.started_at).unwrap()
        );
        store
            .phase_timer(&run.id)
            .time_with_outcome::<_, crate::Error>("gate", || Ok(false), |success| !success)
            .unwrap();
        let summary = phase_hotspots(
            &store,
            &PhaseHotspotQuery {
                last: 10,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(summary.phases.iter().all(|phase| phase.failed == 1));
    }

    #[test]
    fn performance_hotspots_real_run_ledger_emission_and_version_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observations.sqlite");
        let store = ObservationStore::open_initialized_at(&path).unwrap();
        for (version, duration) in [("before", 100), ("after", 20)] {
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("agent-task")
                        .component_id("engine")
                        .homeboy_version(version)
                        .build(),
                )
                .unwrap();
            let mut timer = PhaseTimer::with_version(version);
            timer.record_ok("admit", Duration::from_millis(duration));
            timer.record_ok("cook", Duration::from_millis(duration * 4));
            timer.record_ok("stage.transfer", Duration::from_millis(duration / 2));
            timer.record_failed("provider", Duration::from_millis(duration * 2));
            timer.record_skipped("publish");
            let report = timer.into_report();
            store
                .record_phase_spans(&run.id, "attempt-1", &report)
                .unwrap();
            store
                .record_phase_spans(&run.id, "attempt-1", &report)
                .unwrap();
            store.finish_run(&run.id, RunStatus::Pass, None).unwrap();
        }
        drop(store);
        let reader = ObservationStore::open_readonly_at(&path).unwrap();
        let summary = phase_hotspots(
            &reader,
            &PhaseHotspotQuery {
                kind: Some("agent-task".into()),
                component: Some("engine".into()),
                baseline_version: Some("before".into()),
                candidate_version: Some("after".into()),
                last: 10,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(summary.runs_with_spans, 2);
        let admit = summary
            .phases
            .iter()
            .find(|phase| phase.phase == "admit")
            .unwrap();
        assert_eq!(admit.timing.samples, 2);
        assert_eq!(admit.timing.p50_ms, 20.0);
        assert_eq!(admit.timing.p95_ms, 100.0);
        assert_eq!(admit.p95_delta_ms, Some(-80.0));
        let cook = summary
            .phases
            .iter()
            .find(|phase| phase.phase == "cook")
            .unwrap();
        assert_eq!(cook.timing.samples, 2);
        assert_eq!(cook.timing.p50_ms, 80.0);
        assert_eq!(cook.timing.p95_ms, 400.0);
        assert_eq!(cook.p95_delta_ms, Some(-320.0));
        assert!(!summary.phases.iter().any(|phase| phase.phase == "publish"));
    }
    #[test]
    fn performance_hotspots_rank_nested_phases_by_exclusive_self_time() {
        use homeboy_engine_primitives::phase_timing::{PhaseSpan, PhaseTimingReport};
        let dir = tempfile::tempdir().unwrap();
        let store = ObservationStore::open_initialized_at(dir.path().join("o.sqlite")).unwrap();
        let run = store
            .start_run(crate::observation::NewRunRecordBuilder::new("agent-task").build())
            .unwrap();
        // cook [0,100) contains job [10,90) contains gate [20,80);
        // sibling [30,50) overlaps gate inside job.
        let span = |id: &str, start_ms: i64, duration_ms: f64| PhaseSpan {
            id: id.to_string(),
            attempt_id: None,
            started_at: (chrono::DateTime::parse_from_rfc3339("2026-10-30T00:00:00Z").unwrap()
                + chrono::Duration::milliseconds(start_ms))
            .to_rfc3339(),
            duration_ms: Some(duration_ms),
            status: PhaseStatus::Ok,
            homeboy_version: "v".to_string(),
            usage: None,
            blocking_reason: None,
            child_run_id: None,
            attributes: Default::default(),
        };
        let report = PhaseTimingReport {
            spans: vec![
                span("cook", 0, 100.0),
                span("job", 10, 80.0),
                span("gate", 20, 60.0),
                span("sibling", 30, 20.0),
            ],
        };
        store
            .record_phase_spans(&run.id, "attempt-1", &report)
            .unwrap();
        let summary = phase_hotspots(
            &store,
            &PhaseHotspotQuery {
                last: 10,
                ..Default::default()
            },
        )
        .unwrap();
        let self_ms = |id: &str| {
            summary
                .phases
                .iter()
                .find(|phase| phase.phase == id)
                .unwrap()
                .self_ms_total
        };
        assert_eq!(self_ms("cook"), 20.0);
        assert_eq!(self_ms("job"), 20.0);
        assert_eq!(self_ms("gate"), 40.0);
        assert_eq!(self_ms("sibling"), 20.0);
        let total: f64 = summary.phases.iter().map(|phase| phase.self_ms_total).sum();
        assert_eq!(
            total, 100.0,
            "exclusive time sums to the parent's wall time"
        );
        assert_eq!(
            summary.phases[0].phase, "gate",
            "the leaf outranks wrappers"
        );
        assert_eq!(summary.phases[0].self_share, 0.4);
    }
}
