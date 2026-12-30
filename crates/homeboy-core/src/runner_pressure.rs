//! Host pressure has one sampling owner and one admission predicate. PSI
//! percentages use the avg60 window for timely admission recovery.
//!
//! Every Lab lane (gate jobs, Cook steps, runner readiness) refuses on the same
//! signals: memory `full` PSI and IO `full` PSI. CPU capacity is the configured
//! slot budget (#18767). System CPU `some` PSI does not scale with core count
//! and load mostly counts the Lab's own admitted jobs, so both are reported as
//! telemetry only (#18058, #19176, #19204). A host without PSI falls back to
//! load per logical CPU, its only available signal.
use serde::{ser::SerializeStruct, Deserialize, Serialize, Serializer};

/// How long a pressure-refused admission waits before it is re-checked.
pub const CAPACITY_RETRY_AFTER_SECONDS: i64 = 30;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PressureThresholds {
    pub cpu: u32,
    pub io: u32,
    pub memory: u32,
    #[serde(default = "default_load_threshold")]
    pub load_per_cpu: u32,
}

impl Serialize for PressureThresholds {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.serialize_fields(serializer, true)
    }
}

impl PressureThresholds {
    // Runner settings are persisted as plain numbers; units belong to evidence.
    pub(crate) fn serialize_settings<S: Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        self.serialize_fields(serializer, false)
    }

    fn serialize_fields<S: Serializer>(
        &self,
        serializer: S,
        include_units: bool,
    ) -> Result<S::Ok, S::Error> {
        let mut fields =
            serializer.serialize_struct("PressureThresholds", 4 + usize::from(include_units))?;
        fields.serialize_field("cpu", &self.cpu)?;
        fields.serialize_field("io", &self.io)?;
        fields.serialize_field("memory", &self.memory)?;
        fields.serialize_field("load_per_cpu", &self.load_per_cpu)?;
        if include_units {
            fields.serialize_field(
                "units",
                &serde_json::json!({
                    "cpu": "whole_percent", "io": "whole_percent", "memory": "whole_percent",
                    "load_per_cpu": "percent of 1.0 load per logical CPU (100 = 1.0)"
                }),
            )?;
        }
        fields.end()
    }
}

fn default_load_threshold() -> u32 {
    100
}

impl Default for PressureThresholds {
    fn default() -> Self {
        Self {
            cpu: 10,
            // Workspace sync and dependency hydration reach 10% IO `full` for a
            // minute on an otherwise idle Lab; now that gates obey IO too, 10%
            // would hold every lane on routine bursts (#19204).
            io: 20,
            memory: 5,
            load_per_cpu: default_load_threshold(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PressureConsumers {
    pub sampled_at: String,
    pub window_ms: u64,
    pub partial: bool,
    pub jobs: Vec<PressureConsumer>,
    pub outside_jobs: Vec<PressureConsumer>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PressureConsumer {
    pub name: String,
    pub job_id: Option<uuid::Uuid>,
    pub pid: Option<u32>,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RunnerPressure {
    /// Hundredths of one percent. None means unavailable, not zero pressure.
    pub cpu: Option<u32>,
    pub io: Option<u32>,
    pub io_source: Option<String>,
    pub memory: Option<u32>,
    pub load_fallback: bool,
    /// CPU demand per logical CPU (five-minute load without cgroup accounting), in ten-thousandths.
    pub observed_load_per_cpu: Option<u32>,
    pub logical_cpus: Option<usize>,
    pub admission_reason: Option<String>,
    pub reservation: Option<serde_json::Value>,
    pub top_consumers: Option<PressureConsumers>,
    pub top_cpu_jobs: Vec<crate::host_load::CpuJob>,
    /// Applied limits, when paired with this sample in an admission summary.
    pub pressure_thresholds: Option<PressureThresholds>,
}

impl Serialize for RunnerPressure {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::json!({
            "cpu": self.cpu, "io": self.io, "memory": self.memory,
            "load_fallback": self.load_fallback,
            "observed_load_per_cpu": self.observed_load_per_cpu,
            "logical_cpus": self.logical_cpus,
            "admission_reason": self.admission_reason,
            "units": {
                "cpu": "hundredths_of_percent", "io": "hundredths_of_percent",
                "memory": "hundredths_of_percent",
                "observed_load_per_cpu": "ten_thousandths (1.0 = 10000), CPU demand per logical CPU (five-minute load without cgroup accounting)"
            }
        });
        if let Some(source) = &self.io_source {
            value["io_source"] = serde_json::json!(source);
        }
        if let Some(reservation) = &self.reservation {
            value["reservation"] = reservation.clone();
        }
        if let Some(thresholds) = &self.pressure_thresholds {
            value["pressure_thresholds"] = serde_json::json!(thresholds);
        }
        if let Some(consumers) = &self.top_consumers {
            value["top_consumers"] = serde_json::json!(consumers);
        }
        if !self.top_cpu_jobs.is_empty() {
            value["top_cpu_jobs"] = serde_json::json!(self.top_cpu_jobs);
        }
        value.serialize(serializer)
    }
}

impl RunnerPressure {
    /// A pre-acceptance wait, using the execution scheduler's capacity deferral
    /// contract rather than consuming its infrastructure recovery budget.
    pub fn admission_refusal(&self) -> crate::Error {
        self.capacity_refusal(None)
    }

    pub fn capacity_refusal(&self, runner_id: Option<&str>) -> crate::Error {
        let retry_at = (chrono::Utc::now()
            + chrono::Duration::seconds(CAPACITY_RETRY_AFTER_SECONDS))
        .to_rfc3339();
        let host = runner_id.unwrap_or("host");
        let load = match (self.observed_load_per_cpu, self.logical_cpus) {
            (Some(load), Some(cpus)) => format!(
                " (load {:.0}/{cpus} CPUs)",
                load as f64 * cpus as f64 / 10_000.0
            ),
            _ => String::new(),
        };
        let mut error = crate::Error::new(
            crate::ErrorCode::RunnerCapacityBusy,
            format!(
                "Lab {host} busy{load}{}; retry at {retry_at}",
                crate::host_load::cpu_jobs_suffix(&self.top_cpu_jobs)
            ),
            serde_json::json!({
                "runner_id": runner_id,
                "retry_at": retry_at,
                "retry_after_seconds": CAPACITY_RETRY_AFTER_SECONDS,
            }),
        )
        .with_retryable(true);
        error.details["reason"] = serde_json::json!("runner_pressure");
        error.details["admission_reason"] = serde_json::json!("pressure");
        error.details["pressure"] = serde_json::json!(self);
        error.details["execution_step_disposition"] = serde_json::json!("runner_ineligible");
        error
    }

    /// Admission for a runner convergence job such as a Homeboy refresh. It is
    /// a download plus a hash check and is what clears controller/runner build
    /// skew, so bulk CPU/IO load never queues it behind the work that skew is
    /// blocking (#18376). The memory guard still holds.
    pub fn convergence_admission_reason(&self, thresholds: &PressureThresholds) -> Option<String> {
        self.memory
            .is_some_and(|value| value > thresholds.memory.saturating_mul(100))
            .then(|| "pressure".to_string())
    }

    pub fn apply_thresholds(&mut self, thresholds: &PressureThresholds) {
        self.admission_reason = if self.reservation.is_some() {
            Some("reservation".to_string())
        } else {
            self.above(thresholds).then(|| "pressure".to_string())
        };
    }
    /// Diagnostics carry raw samples across the wire; show consumers only
    /// after applying the selected runner's limits.
    pub fn pressured_consumers(&self) -> Option<&PressureConsumers> {
        self.pressure_thresholds
            .as_ref()
            .filter(|limits| self.above(limits))?;
        self.top_consumers.as_ref()
    }

    /// The one Lab admission predicate. `thresholds.cpu` is retained for config
    /// compatibility; CPU `some` PSI is telemetry. Without PSI, `cpu` carries
    /// load per logical CPU and is judged against `load_per_cpu`.
    pub fn above(&self, thresholds: &PressureThresholds) -> bool {
        self.exceeded(thresholds).next().is_some()
    }

    fn exceeded(
        &self,
        thresholds: &PressureThresholds,
    ) -> impl Iterator<Item = (&'static str, u32, u32)> + use<> {
        [
            ("io", self.io, thresholds.io),
            ("memory", self.memory, thresholds.memory),
            (
                "load",
                self.cpu.filter(|_| self.load_fallback),
                thresholds.load_per_cpu,
            ),
        ]
        .into_iter()
        .filter_map(|(dimension, value, limit)| {
            value
                .filter(|value| *value > limit.saturating_mul(100))
                .map(|value| (dimension, value, limit))
        })
    }

    /// The first dimension over budget as `observed X ≥ budget Y`, judged by
    /// the same comparison as admission.
    pub fn held_observation(&self, thresholds: &PressureThresholds) -> Option<String> {
        let (dimension, value, limit) = self.exceeded(thresholds).next()?;
        Some(if dimension == "load" {
            format!(
                "observed load {:.2}/CPU ≥ budget {:.2}/CPU",
                f64::from(value) / 10_000.0,
                f64::from(limit) / 100.0
            )
        } else {
            format!(
                "observed {dimension} pressure {:.2}% > {limit}%{}",
                f64::from(value) / 100.0,
                if dimension == "io" {
                    self.io_source
                        .as_ref()
                        .map(|source| format!("; source: {source}"))
                        .unwrap_or_default()
                } else {
                    String::new()
                }
            )
        })
    }

    /// Explain an observed pressure refusal using the same comparisons as
    /// admission. Do not infer a limit when the paired configuration is missing.
    pub fn refusal_summary(&self, thresholds: &PressureThresholds) -> Option<String> {
        let mut exceeded = self
            .exceeded(thresholds)
            .map(|(dimension, value, limit)| {
                if dimension == "load" {
                    format!(
                        "load {:.4}/CPU > {:.2}/CPU",
                        f64::from(value) / 10_000.0,
                        f64::from(limit) / 100.0
                    )
                } else {
                    format!(
                        "{dimension} pressure {:.2}% > {limit}%",
                        f64::from(value) / 100.0
                    )
                }
            })
            .peekable();
        exceeded.peek()?;
        let mut summary = exceeded.collect::<Vec<_>>().join(", ");
        let mut context = Vec::new();
        if let Some(cpu) = self.cpu.filter(|_| !self.load_fallback) {
            context.push(format!("cpu {:.2}%", f64::from(cpu) / 100.0));
        }
        if let Some(load) = self.observed_load_per_cpu.filter(|_| !self.load_fallback) {
            context.push(format!("load {:.2}/CPU", f64::from(load) / 10_000.0));
        }
        if !context.is_empty() {
            summary.push_str(&format!(" ({})", context.join(", ")));
        }
        summary.push_str(&crate::host_load::cpu_jobs_suffix(&self.top_cpu_jobs));
        Some(summary)
    }

    /// Read the durable wait evidence, including older snapshots that paired
    /// the threshold configuration alongside (rather than inside) the sample.
    pub fn refusal_from_wait_context(context: &serde_json::Value) -> Option<String> {
        let pressure: Self = serde_json::from_value(context["pressure"].clone()).ok()?;
        let thresholds = pressure
            .pressure_thresholds
            .as_ref()
            .cloned()
            .or_else(|| serde_json::from_value(context["pressure_thresholds"].clone()).ok())?;
        pressure.refusal_summary(&thresholds)
    }
}

fn psi(resource: &str, kind: &str) -> Option<u32> {
    let text = std::fs::read_to_string(format!("/proc/pressure/{resource}")).ok()?;
    parse_psi(&text, kind)
}

fn parse_psi(text: &str, kind: &str) -> Option<u32> {
    let line = text.lines().find(|line| line.starts_with(kind))?;
    let value = line
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg60="))?;
    Some((value.parse::<f64>().ok()? * 100.0) as u32)
}

/// Optional fixed JSON sample for controlled daemon environments. Unset or
/// malformed values retain live host sampling; thresholds are always reapplied.
pub const SAMPLE_ENV: &str = "HOMEBOY_RUNNER_PRESSURE_SAMPLE";

/// Runner exec env naming the admission class of a dispatched job. The daemon
/// records it with the job; [`CONVERGENCE_ADMISSION_CLASS`] is admitted
/// outside bulk pressure admission.
pub const ADMISSION_CLASS_ENV: &str = "HOMEBOY_RUNNER_ADMISSION_CLASS";

/// Admission class of a job that converges the runner itself (a Homeboy
/// refresh), rather than running workload on it.
pub const CONVERGENCE_ADMISSION_CLASS: &str = "convergence";

/// Admission class of a Lab gate readiness (`preflight_only`) job. It probes
/// toolchains and never runs the gate command, so it is admitted through the
/// bounded readiness lane ([`crate::lab_capacity::readiness_admission_reason`])
/// instead of waiting behind full gate executions (#20123).
pub const READINESS_ADMISSION_CLASS: &str = "readiness";

fn configured_sample(value: Option<&str>) -> Option<RunnerPressure> {
    serde_json::from_str(value?).ok()
}

pub fn sample(thresholds: &PressureThresholds) -> RunnerPressure {
    if let Some(mut pressure) = configured_sample(std::env::var(SAMPLE_ENV).ok().as_deref()) {
        pressure.apply_thresholds(thresholds);
        return pressure;
    }
    // Unit tests own their host observation: a loaded CI runner must not
    // queue admissions that a test expects to run.
    if cfg!(test) {
        return RunnerPressure::default();
    }
    sample_host(thresholds)
}

fn sample_host(thresholds: &PressureThresholds) -> RunnerPressure {
    // PSI measures stall time, not bytes. Use the workload subtree directly;
    // subtracting daemon I/O counters from host PSI cannot isolate its stalls.
    #[cfg(target_os = "linux")]
    let workload_io = crate::job_cgroup::jobs_dir()
        .and_then(|directory| std::fs::read_to_string(directory.join("io.pressure")).ok())
        .and_then(|text| parse_psi(&text, "full "));
    #[cfg(not(target_os = "linux"))]
    let workload_io: Option<u32> = None;
    let (io, io_source) = io_pressure_sample(workload_io, || psi("io", "full "));
    let mut pressure = RunnerPressure {
        cpu: psi("cpu", "some "),
        io,
        io_source,
        memory: psi("memory", "full "),
        ..Default::default()
    };
    pressure.logical_cpus = std::thread::available_parallelism().ok().map(usize::from);
    let (demand, top) = crate::host_load::cpu_observation(|| {
        homeboy_engine_primitives::host_telemetry::load_average().map(|load| load.five)
    });
    pressure.observed_load_per_cpu = demand
        .zip(pressure.logical_cpus)
        .map(|(load, cpus)| (load / cpus as f64 * 10_000.0) as u32);
    pressure.top_cpu_jobs = top;
    if pressure.cpu.is_none() {
        pressure.load_fallback = true;
        pressure.cpu = pressure.observed_load_per_cpu;
    }
    pressure.apply_thresholds(thresholds);
    pressure
}

fn io_pressure_sample(
    workload: Option<u32>,
    host: impl FnOnce() -> Option<u32>,
) -> (Option<u32>, Option<String>) {
    match workload {
        Some(value) => (
            Some(value),
            Some("Lab job cgroup io.pressure full avg60".into()),
        ),
        None => (host(), Some("/proc/pressure/io full avg60".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workload_psi_excludes_daemon_scope_and_falls_back_only_when_unavailable() {
        let (io, io_source) = io_pressure_sample(Some(0), || panic!("host PSI includes daemon"));
        let mut pressure = RunnerPressure {
            io,
            io_source,
            ..Default::default()
        };
        let limits = PressureThresholds::default();
        assert!(!pressure.above(&limits));
        pressure.io = Some(2600);
        assert!(pressure.above(&limits));
        assert!(pressure
            .held_observation(&limits)
            .unwrap()
            .contains("Lab job cgroup"));
        assert_eq!(io_pressure_sample(None, || Some(2600)).0, Some(2600));
    }

    #[test]
    fn cpu_refusal_lists_at_most_three_jobs() {
        for count in [0, 1, 4] {
            let pressure = RunnerPressure {
                cpu: Some(20_000),
                load_fallback: true,
                logical_cpus: Some(8),
                observed_load_per_cpu: Some(20_000),
                top_cpu_jobs: (0..count)
                    .map(|i| crate::host_load::CpuJob {
                        id: format!("job-{i}"),
                        kind: if i == 0 { "runner.exec" } else { "gate" }.into(),
                        hundredths_of_core: 400 - i * 100,
                    })
                    .collect(),
                ..Default::default()
            };
            for text in [
                pressure.admission_refusal().message,
                pressure
                    .refusal_summary(&PressureThresholds::default())
                    .unwrap(),
            ] {
                assert_eq!(text.contains("top CPU jobs"), count > 0);
                assert_eq!(text.contains("job-0 (runner.exec, 4.00 cores)"), count > 0);
                assert_eq!(
                    text.contains("job-1 (gate, 3.00 cores), job-2 (gate, 2.00 cores)"),
                    count == 4
                );
                assert!(!text.contains("job-3"));
            }
        }
    }

    #[test]
    fn pressure_wire_units_are_explicit_and_round_trip() {
        let pressure = RunnerPressure {
            observed_load_per_cpu: Some(32001),
            ..Default::default()
        };
        let wire = serde_json::to_value(&pressure).unwrap();
        assert!(wire["units"]["observed_load_per_cpu"]
            .as_str()
            .unwrap()
            .contains("10000"));
        assert_eq!(
            serde_json::from_value::<RunnerPressure>(wire).unwrap(),
            pressure
        );
    }

    #[test]
    fn threshold_units_round_trip_without_changing_stored_settings() {
        let legacy = serde_json::json!({"cpu": 20, "io": 10, "memory": 5});
        let thresholds: PressureThresholds = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(thresholds.load_per_cpu, 100);
        let evidence = serde_json::to_value(&thresholds).unwrap();
        assert_eq!(evidence["units"]["io"], "whole_percent");
        assert!(evidence["units"]["load_per_cpu"]
            .as_str()
            .unwrap()
            .contains("100 = 1.0"));
        assert_eq!(
            serde_json::from_value::<PressureThresholds>(evidence).unwrap(),
            thresholds
        );

        let settings: crate::server::RunnerSettings =
            serde_json::from_value(serde_json::json!({"pressure_thresholds": legacy})).unwrap();
        let stored = serde_json::to_value(&settings).unwrap();
        assert_eq!(
            stored["pressure_thresholds"],
            serde_json::json!({
                "cpu": 20, "io": 10, "memory": 5, "load_per_cpu": 100
            })
        );
        assert_eq!(
            serde_json::from_value::<crate::server::RunnerSettings>(stored).unwrap(),
            settings
        );
    }

    #[test]
    fn status_reapplies_exec_thresholds_and_reservation_fence() {
        let mut pressure = RunnerPressure {
            io: Some(2500),
            ..Default::default()
        };
        pressure.apply_thresholds(&PressureThresholds::default());
        assert_eq!(pressure.admission_reason.as_deref(), Some("pressure"));
        let thresholds = PressureThresholds {
            io: 30,
            ..Default::default()
        };
        pressure.apply_thresholds(&thresholds);
        assert!(pressure.admission_reason.is_none());
        pressure.reservation = Some(serde_json::json!({"id": "measurement"}));
        pressure.apply_thresholds(&thresholds);
        assert_eq!(pressure.admission_reason.as_deref(), Some("reservation"));
    }

    #[test]
    fn psi_parses_the_one_minute_window_and_unavailable_is_not_zero() {
        let recovering = "some avg10=0.00 avg60=0.65 avg300=24.14 total=123456\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
        let full = "some avg10=30.00 avg60=20.00 avg300=10.00 total=123\nfull avg10=9.00 avg60=6.25 avg300=2.00 total=100\n";
        for (text, kind, expected) in [
            (recovering, "some ", Some(65)),
            (full, "full ", Some(625)),
            ("some avg300=20.00", "some ", None),
            ("some avg60=invalid", "some ", None),
            (full, "missing ", None),
        ] {
            assert_eq!(parse_psi(text, kind), expected, "{kind}{text}");
        }
    }

    #[test]
    fn admission_refuses_only_pressure_above_the_applied_thresholds() {
        let defaults = PressureThresholds::default();
        let relaxed_io = PressureThresholds {
            io: 30,
            ..Default::default()
        };
        let pressure = |cpu, io, memory, load_fallback| RunnerPressure {
            cpu,
            io,
            memory,
            load_fallback,
            ..Default::default()
        };
        let loaded = |load| RunnerPressure {
            observed_load_per_cpu: Some(load),
            ..Default::default()
        };
        for (mut sample, thresholds, refused) in [
            (pressure(Some(65), None, None, false), &defaults, false),
            // CPU `some` PSI is telemetry: it does not scale with core count.
            (pressure(Some(6298), None, None, false), &defaults, false),
            (pressure(None, Some(1001), None, false), &defaults, false),
            (pressure(None, Some(2001), None, false), &defaults, true),
            (pressure(None, Some(2001), None, false), &relaxed_io, false),
            (pressure(None, None, Some(501), false), &defaults, true),
            (
                pressure(Some(900), Some(1900), Some(400), false),
                &defaults,
                false,
            ),
            // Load mostly counts the Lab's own admitted jobs; slots bound it.
            (loaded(25_000), &defaults, false),
            // Without PSI, load per CPU is the only signal.
            (pressure(Some(10_000), None, None, true), &defaults, false),
            (pressure(Some(10_001), None, None, true), &defaults, true),
        ] {
            sample.apply_thresholds(&defaults);
            sample.apply_thresholds(thresholds);
            assert_eq!(
                sample.admission_reason.as_deref(),
                refused.then_some("pressure"),
                "{sample:?}"
            );
        }
    }

    #[test]
    fn pressure_sample_source_overrides_host_for_admission_and_telemetry() {
        let _lock = crate::test_support::env_lock();
        let _source =
            crate::test_support::EnvVarGuard::set(SAMPLE_ENV, r#"{"cpu":2185,"io":2185}"#);
        let pressure = sample(&PressureThresholds::default());
        assert_eq!(pressure.cpu, Some(2185));
        assert_eq!(pressure.admission_reason.as_deref(), Some("pressure"));
        let _quiet = crate::test_support::EnvVarGuard::set(SAMPLE_ENV, "{}");
        assert_eq!(
            sample(&PressureThresholds::default()),
            RunnerPressure::default()
        );
        assert!(configured_sample(None).is_none());
        assert!(configured_sample(Some("invalid")).is_none());
    }

    #[test]
    fn runtime_snapshot_displays_the_limits_used_for_admission() {
        // Older daemon evidence without limits still deserializes.
        let mut snapshot: crate::daemon::DaemonRuntimeSnapshot = serde_json::from_value(
            serde_json::json!({"pressure": {"io": 2500}, "loaded_at": "now", "paths": []}),
        )
        .unwrap();
        assert_eq!(snapshot.pressure_thresholds, PressureThresholds::default());
        snapshot.apply_pressure_thresholds(PressureThresholds::default());
        assert!(snapshot
            .pressure
            .as_ref()
            .unwrap()
            .admission_reason
            .is_some());
        snapshot.apply_pressure_thresholds(PressureThresholds {
            io: 30,
            ..Default::default()
        });
        let output = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(output["pressure_thresholds"]["io"], 30);
        assert_eq!(output["pressure"]["io"], 2500);
        assert!(output["pressure"]["admission_reason"].is_null());
    }
}
