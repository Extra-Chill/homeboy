//! Where CPU goes: per-step and per-phase usage recorded on durable phase
//! spans (#18461), for one run (`runs show`) or across runs (`runs profile`).
use std::collections::BTreeMap;

use super::{usage_buckets, CookUsage};

use serde::Serialize;

use crate::observation::{runs_service, ObservationStore, RunListFilter};
use crate::Result;
use homeboy_engine_primitives::phase_timing::{PhaseSpan, PhaseStatus};

/// Most rows one report returns.
const MAX_ROWS: usize = 200;
/// Most runs one profile reads.
const MAX_RUNS: i64 = 1000;

/// One step or phase name's usage within a run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhaseUsageRow {
    pub phase: String,
    pub instances: usize,
    pub cpu_seconds: Option<f64>,
    pub cpu_user_seconds: Option<f64>,
    pub cpu_system_seconds: Option<f64>,
    /// Homeboy's own share (daemon, controller) of `cpu_seconds`.
    #[serde(skip_serializing_if = "is_zero")]
    pub homeboy_cpu_seconds: f64,
    pub wall_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_peak_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub io_read_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub io_write_bytes: Option<u64>,
    /// Some usage came from process totals, not the job's cgroup.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub estimated: bool,
}

/// CPU split between Homeboy's own work and the workload it ran.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CpuOverhead {
    /// The daemon and controller threads' own CPU.
    pub homeboy_cpu_seconds: f64,
    /// Workload CPU of staging phases (`stage*`, `*staging*`).
    pub staging_cpu_seconds: f64,
    pub workload_cpu_seconds: f64,
}

/// `runs show`: usage per step or phase, sorted by CPU.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunResources {
    pub cpu_seconds: Option<f64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub estimated: bool,
    pub cooks: Vec<CookUsage>,
    pub overhead: CpuOverhead,
    pub phases: Vec<PhaseUsageRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub runner_jobs: Vec<homeboy_engine_primitives::resource_usage::ResourceUsage>,
    #[serde(skip_serializing_if = "is_zero_count")]
    pub omitted_phases: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsagePercentiles {
    pub p50: f64,
    pub p95: f64,
}

/// `runs profile`: one step or phase name across runs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhaseProfileRow {
    pub phase: String,
    pub instances: usize,
    pub cpu_seconds_total: f64,
    pub cpu_seconds: UsagePercentiles,
    pub wall_ms: UsagePercentiles,
    #[serde(skip_serializing_if = "is_zero_count")]
    pub estimated_instances: usize,
}

#[derive(Debug, Clone, Default)]
pub struct ResourceProfileQuery {
    /// RFC-3339 lower bound on run start.
    pub since: Option<String>,
    /// Workflow definition id: its instances are `wf-<id>-<hash>`.
    pub workflow: Option<String>,
    pub component: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResourceProfile {
    pub cooks: Vec<CookUsage>,
    pub runs_inspected: usize,
    pub runs_with_usage: usize,
    /// Runs whose CPU total includes at least one estimate.
    pub runs_with_estimated_usage: usize,
    pub cpu_seconds: Option<f64>,
    pub overhead: CpuOverhead,
    pub phases: Vec<PhaseProfileRow>,
    #[serde(skip_serializing_if = "is_zero_count")]
    pub omitted_phases: usize,
}

fn is_zero(value: &f64) -> bool {
    *value == 0.0
}

fn is_zero_count(value: &usize) -> bool {
    *value == 0
}

fn seconds(usec: u64) -> f64 {
    usec as f64 / 1_000_000.0
}

/// The name a span aggregates under: a `foreach` item is its step.
fn phase_name(id: &str) -> &str {
    match id.rsplit_once(".item.") {
        Some((step, index)) if index.bytes().all(|byte| byte.is_ascii_digit()) => step,
        _ => id,
    }
}

fn is_staging(phase: &str) -> bool {
    phase.starts_with("stage") || phase.contains("staging")
}

pub(super) fn measured(
    span: &PhaseSpan,
) -> Option<&homeboy_engine_primitives::resource_usage::ResourceUsage> {
    span.usage
        .as_ref()
        .filter(|usage| span.status != PhaseStatus::Skipped && usage.measures_cpu())
}

fn add_overhead(overhead: &mut CpuOverhead, phase: &str, cpu: f64, homeboy: f64) {
    overhead.homeboy_cpu_seconds += homeboy;
    if is_staging(phase) {
        overhead.staging_cpu_seconds += cpu - homeboy;
    } else {
        overhead.workload_cpu_seconds += cpu - homeboy;
    }
}

impl CpuOverhead {
    fn total(&self) -> f64 {
        self.homeboy_cpu_seconds + self.staging_cpu_seconds + self.workload_cpu_seconds
    }
}

fn by_cpu_then_name(a: (f64, &str), b: (f64, &str)) -> std::cmp::Ordering {
    b.0.total_cmp(&a.0).then(a.1.cmp(b.1))
}

fn cook_usage(
    store: &ObservationStore,
    run_id: &str,
    spans: &[PhaseSpan],
) -> Result<Vec<CookUsage>> {
    if workflow_of(run_id).is_some() {
        let mut cooks = Vec::new();
        for id in store.run_ids_with_prefix(&format!("{run_id}-"), MAX_RUNS)? {
            let attempts = usage_buckets(&store.phase_spans(&id)?.spans);
            if !attempts.is_empty() {
                cooks.push(CookUsage {
                    run_id: id,
                    attempts,
                });
            }
        }
        Ok(cooks)
    } else {
        let attempts = usage_buckets(spans);
        Ok(if attempts.is_empty() {
            vec![]
        } else {
            vec![CookUsage {
                run_id: run_id.to_string(),
                attempts,
            }]
        })
    }
}

/// Profile source-copy wall time by the most specific measured span. CPU
/// samples already report self usage; only the elapsed samples overlap.
fn source_copy_wall_ms(spans: &[PhaseSpan]) -> BTreeMap<usize, f64> {
    let mut wall = BTreeMap::new();
    let exclusive = super::usage_buckets::exclusive_wall_intervals(
        spans.iter().enumerate().filter_map(|(index, span)| {
            let depth = if span.id == "stage.lab.workspace" {
                0
            } else {
                let suffix = span.id.strip_prefix("stage.lab.source_materialization")?;
                if !suffix.is_empty() && !suffix.starts_with('.') {
                    return None;
                }
                1 + suffix.matches('.').count()
            };
            measured(span)?;
            wall.insert(index, 0.0);
            Some(((std::cmp::Reverse(depth), index), span))
        }),
    );
    wall.extend(exclusive.into_iter().map(|((_, index), ms)| (index, ms)));
    wall
}

/// Usage recorded on one run's spans, with Cook timing as a separate drill-down.
pub fn run_resources(store: &ObservationStore, run_id: &str) -> Result<Option<RunResources>> {
    let mut rows: BTreeMap<String, PhaseUsageRow> = BTreeMap::new();
    let mut overhead = CpuOverhead::default();
    let spans = store.phase_spans(run_id)?.spans;
    let cooks = cook_usage(store, run_id, &spans)?;
    let mut runner_jobs = BTreeMap::new();
    let mut estimated = false;
    let mut has_cpu = false;
    for span in &spans {
        let Some(usage) = span.usage.as_ref().filter(|usage| {
            span.status != PhaseStatus::Skipped
                && (usage.measures_cpu()
                    || usage.io_read_bytes.is_some()
                    || usage.io_write_bytes.is_some())
        }) else {
            continue;
        };
        if let Some(id) = &usage.runner_job_id {
            runner_jobs.entry(id).or_insert_with(|| usage.clone());
        }
        let phase = phase_name(&span.id).to_string();
        let row = rows.entry(phase.clone()).or_insert_with(|| PhaseUsageRow {
            phase,
            instances: 0,
            cpu_seconds: None,
            cpu_user_seconds: None,
            cpu_system_seconds: None,
            homeboy_cpu_seconds: 0.0,
            wall_ms: 0,
            memory_peak_bytes: None,
            io_read_bytes: None,
            io_write_bytes: None,
            estimated: false,
        });
        row.instances += 1;
        if usage.measures_cpu() {
            has_cpu = true;
            estimated |= usage.estimated;
            *row.cpu_seconds.get_or_insert(0.0) += seconds(usage.cpu_usage_usec);
            *row.cpu_user_seconds.get_or_insert(0.0) += seconds(usage.cpu_user_usec);
            *row.cpu_system_seconds.get_or_insert(0.0) += seconds(usage.cpu_system_usec);
            row.homeboy_cpu_seconds += seconds(usage.homeboy_cpu_usec);
            add_overhead(
                &mut overhead,
                &row.phase,
                seconds(usage.cpu_usage_usec),
                seconds(usage.homeboy_cpu_usec),
            );
        }
        row.wall_ms = row.wall_ms.saturating_add(usage.wall_ms);
        row.memory_peak_bytes = row.memory_peak_bytes.max(usage.memory_peak_bytes);
        for (total, value) in [
            (&mut row.io_read_bytes, usage.io_read_bytes),
            (&mut row.io_write_bytes, usage.io_write_bytes),
        ] {
            if let Some(value) = value {
                *total = Some(total.unwrap_or(0).saturating_add(value));
            }
        }
        row.estimated |= usage.estimated;
    }
    if rows.is_empty() && cooks.is_empty() {
        return Ok(None);
    }
    let cpu_seconds = has_cpu.then(|| overhead.total());
    let mut phases = rows.into_values().collect::<Vec<_>>();
    phases.sort_by(|a, b| {
        by_cpu_then_name(
            (a.cpu_seconds.unwrap_or(-1.0), &a.phase),
            (b.cpu_seconds.unwrap_or(-1.0), &b.phase),
        )
    });
    let omitted_phases = phases.len().saturating_sub(MAX_ROWS);
    phases.truncate(MAX_ROWS);
    let mut runner_jobs: Vec<_> = runner_jobs.into_values().collect();
    runner_jobs.sort_by(|a, b| {
        b.io_write_bytes
            .cmp(&a.io_write_bytes)
            .then(a.runner_job_id.cmp(&b.runner_job_id))
    });
    runner_jobs.truncate(MAX_ROWS);
    Ok(Some(RunResources {
        runner_jobs,
        cooks,
        cpu_seconds,
        estimated,
        overhead,
        phases,
        omitted_phases,
    }))
}

/// `wf-<workflow>-<12 hex>` names its workflow definition.
fn workflow_of(run_id: &str) -> Option<&str> {
    let (workflow, hash) = run_id.strip_prefix("wf-")?.rsplit_once('-')?;
    (hash.len() == 12 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(workflow)
}

fn percentiles(mut values: Vec<f64>) -> UsagePercentiles {
    values.sort_by(f64::total_cmp);
    // Nearest-rank, as `runs hotspots` reports.
    let rank = |fraction: f64| {
        values[((values.len() as f64 * fraction).ceil() as usize)
            .saturating_sub(1)
            .min(values.len() - 1)]
    };
    UsagePercentiles {
        p50: rank(0.50),
        p95: rank(0.95),
    }
}

#[derive(Default)]
struct Samples {
    cpu: Vec<f64>,
    wall: Vec<f64>,
    estimated: usize,
}

/// Aggregate recorded usage over at most 1000 recent matching runs.
pub fn resource_profile(
    store: &ObservationStore,
    query: &ResourceProfileQuery,
) -> Result<ResourceProfile> {
    let since = query
        .since
        .as_deref()
        .and_then(|since| chrono::DateTime::parse_from_rfc3339(since).ok());
    let runs = store.list_runs_best_effort(RunListFilter {
        kind: query.workflow.as_ref().map(|_| "workflow".to_string()),
        component_id: query.component.clone(),
        limit: Some(MAX_RUNS),
        ..Default::default()
    })?;
    let runs = runs_service::dedupe_runner_execution_mirrors(runs).canonical;
    let mut groups: BTreeMap<String, Samples> = BTreeMap::new();
    let mut cooks = BTreeMap::new();
    let mut overhead = CpuOverhead::default();
    let (mut runs_inspected, mut runs_with_usage, mut runs_with_estimated_usage) = (0, 0, 0);
    for run in runs {
        if since.is_some_and(|since| {
            chrono::DateTime::parse_from_rfc3339(&run.started_at)
                .map_or(true, |started| started < since)
        }) {
            continue;
        }
        if query
            .workflow
            .as_deref()
            .is_some_and(|workflow| workflow_of(&run.id) != Some(workflow))
        {
            continue;
        }
        runs_inspected += 1;
        let spans = match store.phase_spans(&run.id) {
            Ok(report) => report.spans,
            Err(error) => {
                crate::log_status!("runs", "skipping malformed phase row {}: {}", run.id, error);
                continue;
            }
        };
        // Unfiltered, every child Cook is itself a listed run; only a workflow
        // filter (which lists workflow runs alone) needs its children expanded.
        let run_cooks = if query.workflow.is_some() || workflow_of(&run.id).is_none() {
            cook_usage(store, &run.id, &spans)?
        } else {
            Vec::new()
        };
        for cook in run_cooks {
            cooks.insert(cook.run_id.clone(), cook);
        }
        let mut has_usage = false;
        let mut estimated = false;
        let source_wall = source_copy_wall_ms(&spans);
        for (index, span) in spans.iter().enumerate() {
            let Some(usage) = measured(span) else {
                continue;
            };
            has_usage = true;
            estimated |= usage.estimated;
            let phase = phase_name(&span.id);
            let cpu = seconds(usage.cpu_usage_usec);
            add_overhead(&mut overhead, phase, cpu, seconds(usage.homeboy_cpu_usec));
            let group = groups.entry(phase.to_string()).or_default();
            group.cpu.push(cpu);
            group.wall.push(
                source_wall
                    .get(&index)
                    .copied()
                    .unwrap_or(usage.wall_ms as f64),
            );
            group.estimated += usize::from(usage.estimated);
        }
        runs_with_usage += usize::from(has_usage);
        runs_with_estimated_usage += usize::from(estimated);
    }
    let mut phases = groups
        .into_iter()
        .map(|(phase, samples)| PhaseProfileRow {
            phase,
            instances: samples.cpu.len(),
            cpu_seconds_total: samples.cpu.iter().sum(),
            cpu_seconds: percentiles(samples.cpu),
            wall_ms: percentiles(samples.wall),
            estimated_instances: samples.estimated,
        })
        .collect::<Vec<_>>();
    phases.sort_by(|a, b| {
        by_cpu_then_name(
            (a.cpu_seconds_total, &a.phase),
            (b.cpu_seconds_total, &b.phase),
        )
    });
    let limit = query.limit.clamp(1, MAX_ROWS);
    let omitted_phases = phases.len().saturating_sub(limit);
    phases.truncate(limit);
    // The heaviest Cooks first, bounded like the phase rows.
    let mut cooks: Vec<CookUsage> = cooks.into_values().collect();
    let cook_cpu = |cook: &CookUsage| -> f64 {
        cook.attempts
            .iter()
            .flat_map(|attempt| &attempt.buckets)
            .filter_map(|bucket| bucket.cpu_seconds)
            .sum()
    };
    cooks.sort_by(|a, b| by_cpu_then_name((cook_cpu(a), &a.run_id), (cook_cpu(b), &b.run_id)));
    cooks.truncate(limit);
    Ok(ResourceProfile {
        cooks,
        runs_inspected,
        runs_with_usage,
        runs_with_estimated_usage,
        cpu_seconds: (runs_with_usage > 0).then(|| overhead.total()),
        overhead,
        phases,
        omitted_phases,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_engine_primitives::phase_timing::{PhaseTimingReport, MAX_PHASE_SPANS_PER_EVENT};

    #[test]
    fn workflow_resources_attribute_recorded_cook_spans() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            ObservationStore::open_initialized_at(&dir.path().join("usage.sqlite")).unwrap();
        let instance = "wf-cook-usage-0123456789ab";
        let fixtures = [
            (
                "promotion",
                include_str!("../../tests/fixtures/cook-usage/recorded-attempt.json"),
            ),
            (
                "lab",
                include_str!("../../tests/fixtures/cook-usage/recorded-lab-attempt.json"),
            ),
        ];
        for (suffix, fixture) in fixtures {
            let cook = store
                .start_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("agent-task").build(),
                    format!("{instance}-{suffix}"),
                )
                .unwrap();
            let report: PhaseTimingReport = serde_json::from_str(fixture).unwrap();
            for (index, spans) in report.spans.chunks(MAX_PHASE_SPANS_PER_EVENT).enumerate() {
                store
                    .record_phase_spans(
                        &cook.id,
                        &format!("fixture-{index}"),
                        &PhaseTimingReport {
                            spans: spans.to_vec(),
                        },
                    )
                    .unwrap();
            }
        }

        let resources = run_resources(&store, instance).unwrap().unwrap();
        assert_eq!(resources.cooks.len(), 2);
        let lab = &resources.cooks[0].attempts[0];
        assert_eq!(lab.attempt_id, None); // The recorded spans have no attempt tag.
        assert_eq!(resources.cpu_seconds, None);
        assert_eq!(lab.buckets[1].child_cpu_seconds, None);
        assert_eq!(lab.buckets[4].cpu_seconds, None);
        assert_eq!(lab.buckets[4].wall_ms, 0.0);
        assert!(lab.other_spans.is_empty());

        let promotion = &resources.cooks[1].attempts[0];
        assert!(promotion
            .buckets
            .iter()
            .all(|bucket| bucket.child_cpu_seconds.is_none()));
        assert!(promotion
            .other_spans
            .iter()
            .all(|span| span.cpu_seconds.is_none()));
    }

    #[test]
    fn resource_profile_does_not_double_count_nested_lab_source_copy_wall_time() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            ObservationStore::open_initialized_at(&dir.path().join("usage.sqlite")).unwrap();
        let run = store
            .start_run(crate::observation::NewRunRecordBuilder::new("agent-task").build())
            .unwrap();
        let mut spans = Vec::new();
        for (id, start, duration) in [
            ("stage.lab.workspace", 0, 100),
            ("stage.lab.source_materialization", 10, 80),
            ("stage.lab.source_materialization.storage_admission", 20, 30),
        ] {
            spans.push(serde_json::from_value(serde_json::json!({
                "id": id, "status": "ok", "started_at": format!("2026-01-01T00:00:00.{start:03}Z"),
                "duration_ms": duration, "usage": {"cpu_usage_usec": 1000, "cpu_user_usec": 1000,
                    "cpu_system_usec": 0, "homeboy_cpu_usec": 1000, "wall_ms": duration, "source": homeboy_engine_primitives::resource_usage::USAGE_SOURCE_THREAD, "estimated": true}
            })).unwrap());
        }
        store
            .record_phase_spans(&run.id, "copy", &PhaseTimingReport { spans })
            .unwrap();
        let profile = resource_profile(
            &store,
            &ResourceProfileQuery {
                limit: 10,
                ..Default::default()
            },
        )
        .unwrap();
        let wall = |id| {
            profile
                .phases
                .iter()
                .find(|row| row.phase == id)
                .unwrap()
                .wall_ms
                .p50
        };
        assert_eq!(wall("stage.lab.workspace"), 20.0);
        assert_eq!(wall("stage.lab.source_materialization"), 50.0);
        assert_eq!(
            wall("stage.lab.source_materialization.storage_admission"),
            30.0
        );
    }

    #[test]
    fn resource_profile_names_workflows_and_folds_foreach_items() {
        assert_eq!(
            workflow_of("wf-import-loop-0123456789ab"),
            Some("import-loop")
        );
        assert_eq!(workflow_of("wf-import-loop"), None);
        assert_eq!(
            phase_name("workflow.step.cooks.item.3"),
            "workflow.step.cooks"
        );
        assert_eq!(phase_name("gate.item.x"), "gate.item.x");
        let p = percentiles(vec![4.0, 1.0, 3.0, 2.0]);
        assert_eq!((p.p50, p.p95), (2.0, 4.0));
    }
}
