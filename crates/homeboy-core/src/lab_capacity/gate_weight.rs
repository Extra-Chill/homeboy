//! Demand-weighted gate admission (#20171).
//!
//! The one owner of how many CPUs a deterministic gate reserves, for Lab
//! runners and the host-wide local gate queue alike. A gate's weight is, in
//! order: an explicit declaration, the p90 of its recorded CPU demand (CPU
//! time over wall time), or the configured default for a gate never seen
//! before. Gates that measure at one CPU or less and finish quickly ride a
//! small light lane that never waits behind load holds or heavy gates.
use serde::{Deserialize, Serialize};

use super::{declared_gate_cpu_weight, LAB_GATE_CPU_WEIGHT_ENV};

/// Where a gate's weight came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateWeightSource {
    /// p90 of the gate's recorded CPU demand.
    Measured,
    /// An explicit per-gate weight.
    Declared,
    /// Never seen and not declared: the configured default.
    #[default]
    Default,
}

impl GateWeightSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::Declared => "declared",
            Self::Default => "default",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "measured" => Some(Self::Measured),
            "declared" => Some(Self::Declared),
            "default" => Some(Self::Default),
            _ => None,
        }
    }
}

/// One recorded gate execution: CPU time (user + system) and wall time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateDemandSample {
    pub cpu_ms: u64,
    pub wall_ms: u64,
}

/// Recent samples kept per gate; older ones age out.
pub const MAX_GATE_DEMAND_SAMPLES: usize = 20;

/// Recorded p90 wall time below which a weight-1 gate rides the light lane.
pub const LIGHT_GATE_MAX_WALL_MS: u64 = 60_000;

/// Positive count of light-lane gates admitted at once on one host or runner.
pub const GATE_LIGHT_SLOTS_ENV: &str = "HOMEBOY_GATE_LIGHT_SLOTS";
const DEFAULT_GATE_LIGHT_SLOTS: usize = 2;

/// Lab gate job environment naming where its declared CPU weight came from.
pub const LAB_GATE_WEIGHT_SOURCE_ENV: &str = "HOMEBOY_LAB_GATE_WEIGHT_SOURCE";
/// Lab gate job environment (`1`) placing the gate in the light lane.
pub const LAB_GATE_LIGHT_ENV: &str = "HOMEBOY_LAB_GATE_LIGHT";

/// Append `sample`, keeping the newest [`MAX_GATE_DEMAND_SAMPLES`].
pub fn push_sample(samples: &mut Vec<GateDemandSample>, sample: GateDemandSample) {
    samples.push(sample);
    let excess = samples.len().saturating_sub(MAX_GATE_DEMAND_SAMPLES);
    samples.drain(..excess);
}

/// Light-lane gates admitted at once: [`GATE_LIGHT_SLOTS_ENV`], else two.
pub fn light_lane_slots() -> usize {
    std::env::var(GATE_LIGHT_SLOTS_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|slots| *slots > 0)
        .unwrap_or(DEFAULT_GATE_LIGHT_SLOTS)
}

/// Nearest-rank 90th percentile.
fn p90(mut values: Vec<u64>) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let rank = (values.len() * 9).div_ceil(10);
    values.get(rank.saturating_sub(1)).copied()
}

/// The CPUs one gate reserves and where that number came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateWeight {
    /// Logical CPUs reserved, at least one.
    pub cpus: usize,
    pub source: GateWeightSource,
    /// p90 recorded wall time, when the gate has samples.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_p90_ms: Option<u64>,
    /// Samples the measurement used.
    #[serde(default)]
    pub samples: usize,
}

impl GateWeight {
    /// Weight from `samples`, an explicit `declared` weight, and the
    /// configured default, clamped to `[1, cpus]`. A declaration wins; then
    /// `ceil(p90(cpu_ms / wall_ms))`; then the default for an unseen gate.
    pub fn derive(samples: &[GateDemandSample], declared: Option<usize>, cpus: usize) -> Self {
        let usable = samples
            .iter()
            .filter(|sample| sample.wall_ms > 0)
            .collect::<Vec<_>>();
        let wall_p90_ms = p90(usable.iter().map(|sample| sample.wall_ms).collect());
        // Demand in milli-CPUs, so the ceiling is exact integer arithmetic.
        let demand_p90 = p90(usable
            .iter()
            .map(|sample| sample.cpu_ms.saturating_mul(1000) / sample.wall_ms)
            .collect());
        let (weight, source) = match (declared.filter(|weight| *weight > 0), demand_p90) {
            (Some(weight), _) => (weight, GateWeightSource::Declared),
            (None, Some(milli)) => (milli.div_ceil(1000) as usize, GateWeightSource::Measured),
            (None, None) => (declared_gate_cpu_weight(), GateWeightSource::Default),
        };
        Self {
            cpus: weight.clamp(1, cpus.max(1)),
            source,
            wall_p90_ms,
            samples: usable.len(),
        }
    }

    /// Whether the gate rides the light lane: one CPU or less and a recorded
    /// p90 wall time under [`LIGHT_GATE_MAX_WALL_MS`].
    pub fn light(&self) -> bool {
        self.cpus <= 1
            && self
                .wall_p90_ms
                .is_some_and(|wall| wall < LIGHT_GATE_MAX_WALL_MS)
    }

    /// Environment a Lab gate job carries so its runner reserves this weight.
    pub fn lab_env(&self) -> Vec<(String, String)> {
        let mut env = vec![
            (LAB_GATE_CPU_WEIGHT_ENV.to_string(), self.cpus.to_string()),
            (
                LAB_GATE_WEIGHT_SOURCE_ENV.to_string(),
                self.source.as_str().to_string(),
            ),
        ];
        if self.light() {
            env.push((LAB_GATE_LIGHT_ENV.to_string(), "1".to_string()));
        }
        env
    }

    /// Evidence a held or admitted gate reports about its weight.
    pub fn evidence(&self) -> serde_json::Value {
        serde_json::json!({
            "cpu_weight": self.cpus,
            "weight_source": self.source,
            "light": self.light(),
            "wall_p90_ms": self.wall_p90_ms,
            "samples": self.samples,
        })
    }
}

/// Why a light-lane gate waits with `running` light gates admitted, or `None`.
pub fn light_lane_admission_reason(running: usize, slots: usize) -> Option<&'static str> {
    (running >= slots.max(1)).then_some(GATE_LIGHT_LANE_REASON)
}

/// A light gate waits for a light-lane slot.
pub const GATE_LIGHT_LANE_REASON: &str = "gate_light_lane";

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(cpu_ms: u64, wall_ms: u64) -> GateDemandSample {
        GateDemandSample { cpu_ms, wall_ms }
    }

    #[test]
    fn gate_weight_is_the_clamped_p90_of_measured_demand() {
        // Nine light runs and one 8-CPU outlier: p90 of ten is the ninth.
        let mut samples = vec![sample(100, 1_000); 9];
        samples.push(sample(80_000, 10_000));
        let weight = GateWeight::derive(&samples, None, 32);
        assert_eq!(weight.cpus, 1, "{weight:?}");
        assert_eq!(weight.source, GateWeightSource::Measured);
        assert_eq!(weight.samples, 10);
        assert!(weight.light());

        // A busy suite measured at ~7.2 CPUs reserves eight.
        let suite = vec![sample(72_000, 10_000); 5];
        let weight = GateWeight::derive(&suite, None, 32);
        assert_eq!((weight.cpus, weight.light()), (8, false));
        // Clamped to the host: never more than every CPU, never less than one.
        assert_eq!(GateWeight::derive(&suite, None, 4).cpus, 4);
        assert_eq!(GateWeight::derive(&[sample(0, 5)], None, 4).cpus, 1);
        // Zero-wall samples (older receipts) are not measurements.
        let weight = GateWeight::derive(&[sample(10, 0)], None, 32);
        assert_eq!(weight.source, GateWeightSource::Default);
    }

    #[test]
    fn gate_weight_unseen_takes_the_default_and_a_declaration_wins() {
        let unseen = GateWeight::derive(&[], None, 32);
        assert_eq!(unseen.source, GateWeightSource::Default);
        assert_eq!(unseen.cpus, declared_gate_cpu_weight());
        assert!(!unseen.light());
        assert!(!unseen
            .lab_env()
            .iter()
            .any(|(name, _)| name == LAB_GATE_LIGHT_ENV));

        let measured_heavy = vec![sample(80_000, 10_000)];
        let declared = GateWeight::derive(&measured_heavy, Some(1), 32);
        assert_eq!(declared.source, GateWeightSource::Declared);
        assert_eq!(declared.cpus, 1);
        assert!(declared.light(), "declared 1 CPU with a short record");
        assert_eq!(
            GateWeight::derive(&[], Some(0), 32).source,
            GateWeightSource::Default
        );
        // A declared weight-1 gate with no record is not light: nothing says it is short.
        assert!(!GateWeight::derive(&[], Some(1), 32).light());
    }

    #[test]
    fn gate_weight_long_single_core_gates_stay_out_of_the_light_lane() {
        let long = vec![sample(100_000, 120_000)];
        let weight = GateWeight::derive(&long, None, 32);
        assert_eq!(weight.cpus, 1);
        assert!(!weight.light());
    }

    #[test]
    fn gate_weight_samples_are_bounded_and_the_light_lane_is_capped() {
        let mut samples = Vec::new();
        for index in 0..30 {
            push_sample(&mut samples, sample(index, 1_000));
        }
        assert_eq!(samples.len(), MAX_GATE_DEMAND_SAMPLES);
        assert_eq!(samples[0].cpu_ms, 10, "the oldest samples age out");
        assert_eq!(light_lane_admission_reason(1, 2), None);
        assert_eq!(
            light_lane_admission_reason(2, 2),
            Some(GATE_LIGHT_LANE_REASON)
        );
    }
}
