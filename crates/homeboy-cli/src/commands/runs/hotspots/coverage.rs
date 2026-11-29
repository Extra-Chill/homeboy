//! Timeline coverage for the selected hotspot cohort.
use homeboy::core::observation::{PhaseCoverage, PhaseCoverageGap};
use serde::Serialize;

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct CohortCoverage {
    #[serde(flatten)]
    pub totals: CoverageTotals,
    pub largest_gaps: Vec<CohortCoverageGap>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<CoverageTotals>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<CoverageTotals>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<CoverageTotals>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct CoverageTotals {
    pub wall_ms: f64,
    pub unattributed_ms: f64,
    pub unattributed_percentage: f64,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct CohortCoverageGap {
    pub run_id: String,
    #[serde(flatten)]
    pub gap: PhaseCoverageGap,
}

impl CohortCoverage {
    pub(super) fn summarize(
        coverage: &[PhaseCoverage],
        limit: usize,
        baseline_ids: Option<&[String]>,
        candidate_ids: Option<&[String]>,
    ) -> Self {
        let totals = CoverageTotals::sum(coverage.iter());
        let side = |ids: &[String]| {
            (!ids.is_empty()).then(|| {
                CoverageTotals::sum(coverage.iter().filter(|run| ids.contains(&run.run_id)))
            })
        };
        let baseline = baseline_ids.and_then(side);
        let candidate = candidate_ids.and_then(side);
        let delta = baseline
            .as_ref()
            .zip(candidate.as_ref())
            .map(|(b, c)| CoverageTotals {
                wall_ms: c.wall_ms - b.wall_ms,
                unattributed_ms: c.unattributed_ms - b.unattributed_ms,
                unattributed_percentage: c.unattributed_percentage - b.unattributed_percentage,
            });
        let mut largest_gaps = coverage
            .iter()
            .flat_map(|run| {
                run.gaps.iter().cloned().map(|gap| CohortCoverageGap {
                    run_id: run.run_id.clone(),
                    gap,
                })
            })
            .collect::<Vec<_>>();
        largest_gaps.sort_by(|a, b| {
            b.gap
                .duration_ms
                .total_cmp(&a.gap.duration_ms)
                .then(a.run_id.cmp(&b.run_id))
                .then(a.gap.started_at.cmp(&b.gap.started_at))
        });
        largest_gaps.truncate(limit);
        Self {
            totals,
            largest_gaps,
            baseline,
            candidate,
            delta,
        }
    }
}

impl CoverageTotals {
    fn sum<'a>(runs: impl Iterator<Item = &'a PhaseCoverage>) -> Self {
        let (wall_ms, unattributed_ms) = runs.fold((0.0, 0.0), |(wall, gap), run| {
            (wall + run.wall_ms, gap + (run.wall_ms - run.covered_ms))
        });
        Self {
            wall_ms,
            unattributed_ms,
            unattributed_percentage: if wall_ms > 0.0 {
                unattributed_ms / wall_ms * 100.0
            } else {
                0.0
            },
        }
    }
}
