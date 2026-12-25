//! Shared metric comparison policy for workload, bench and hotspot inputs.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    LowerIsBetter,
    HigherIsBetter,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RegressionTest {
    PointDelta,
    MannWhitneyU,
    KolmogorovSmirnov,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricChange {
    Regressed,
    Improved,
    Unchanged,
    Added,
    Missing,
}

/// One comparison payload, including missing/report-only metrics. All
/// comparison surfaces render this superset.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricDelta {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<Direction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regression_threshold: Option<f64>,
    pub change: MetricChange,
    pub gated: bool,
}

impl MetricDelta {
    pub fn regressed(&self) -> bool {
        self.change == MetricChange::Regressed
    }
    pub fn improved(&self) -> bool {
        self.change == MetricChange::Improved
    }
    pub fn reason(&self, scenario_id: &str) -> String {
        let pct = self
            .percent
            .map(|p| format!(" ({:+.1}%)", p))
            .unwrap_or_default();
        format!(
            "{}: {} {:.2} → {:.2}{}",
            scenario_id,
            self.name,
            self.baseline.unwrap_or_default(),
            self.candidate.unwrap_or_default(),
            pct
        )
    }
}

/// Threshold boundary rules differ by instrument, but are evaluated here only.
#[derive(Debug, Clone, Copy, Default)]
pub enum Boundary {
    #[default]
    Strict,
    Inclusive,
    /// Rate comparisons tolerate one rounding epsilon at the boundary.
    Rate,
}

#[derive(Debug, Clone, Default)]
pub struct MetricPolicy {
    pub direction: Option<Direction>,
    pub percent: Option<f64>,
    pub absolute: f64,
    pub boundary: Boundary,
    pub zero_baseline_is_neutral: bool,
    pub threshold_improvements: bool,
    /// Divide by the signed baseline (not its magnitude), as bench reports do.
    pub signed_percent: bool,
}

impl MetricPolicy {
    fn exceeds(&self, value: f64, threshold: f64) -> bool {
        match self.boundary {
            Boundary::Strict => value > threshold,
            Boundary::Inclusive => value >= threshold,
            Boundary::Rate => value + f64::EPSILON >= threshold,
        }
    }

    pub fn compare(
        &self,
        name: &str,
        baseline: Option<f64>,
        candidate: Option<f64>,
    ) -> MetricDelta {
        let delta = baseline.zip(candidate).map(|(b, c)| c - b);
        let percent = baseline
            .zip(delta)
            .filter(|(b, _)| *b != 0.0)
            .map(|(b, d)| d / if self.signed_percent { b } else { b.abs() } * 100.0);
        let change = match (baseline, candidate, self.direction) {
            (None, Some(_), _) => MetricChange::Added,
            (Some(_), None, _) => MetricChange::Missing,
            (Some(b), Some(c), Some(direction)) => {
                let bad = match direction {
                    Direction::LowerIsBetter => c - b,
                    Direction::HigherIsBetter => b - c,
                };
                let beyond = self.exceeds(bad.abs(), self.absolute)
                    && self
                        .percent
                        .map(|t| b == 0.0 || self.exceeds(bad.abs() / b.abs() * 100.0, t))
                        .unwrap_or(true);
                if bad > 0.0 && beyond && !(b == 0.0 && self.zero_baseline_is_neutral) {
                    MetricChange::Regressed
                } else if bad < 0.0 && (!self.threshold_improvements || beyond) {
                    MetricChange::Improved
                } else {
                    MetricChange::Unchanged
                }
            }
            _ => MetricChange::Unchanged,
        };
        MetricDelta {
            name: name.into(),
            baseline,
            candidate,
            delta,
            percent,
            direction: self.direction,
            regression_threshold: self.percent,
            change,
            gated: self.direction.is_some(),
        }
    }
}

/// The shared aggregate gate result. Presence and sample sufficiency are
/// preconditions supplied by the instrument, not inferred from a numeric delta.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Verdict {
    pub regressions: Vec<String>,
    pub advisories: Vec<String>,
    pub improvements: Vec<String>,
}
impl Verdict {
    pub fn regressed(&self) -> bool {
        !self.regressions.is_empty()
    }
    pub fn improved(&self) -> bool {
        !self.improvements.is_empty()
    }
    pub fn status(&self) -> &'static str {
        if self.regressed() {
            "worse"
        } else if self.improved() {
            "better"
        } else {
            "same"
        }
    }
}

/// Rendering of cohort evidence; distinct from the aggregate comparison verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CohortStatus {
    Regressed,
    Clean,
    InsufficientSamples,
}
impl Verdict {
    pub fn cohort_status(&self, enough_samples: bool) -> CohortStatus {
        if self.regressed() {
            CohortStatus::Regressed
        } else if enough_samples {
            CohortStatus::Clean
        } else {
            CohortStatus::InsufficientSamples
        }
    }
}
