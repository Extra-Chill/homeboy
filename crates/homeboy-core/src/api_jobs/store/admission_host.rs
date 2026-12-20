//! Whose host pressure holds a queued job, and which admission profile
//! applies to it (#20206).
//!
//! A direct runner job (a Lab exec or gate) waits on its runner's host. A
//! controller job (a Cook's execution step) waits on the controller daemon's
//! own host. The wait event, the pending admission report and the Cook status
//! projection all name the host from [`AdmissionHost::of`]. A controller step
//! placed on the Lab is admitted by [`AdmissionProfile::of`] without local
//! CPU/load pressure.
use serde_json::{json, Value};

use super::StoredJob;
use crate::pending_admission::PendingAdmission;
use crate::runner_pressure::{PressureThresholds, RunnerPressure};

/// Host id a controller job's pressure wait names.
pub(crate) const CONTROLLER_HOST: &str = "controller";

/// The host whose pressure applies to a queued job.
pub(crate) enum AdmissionHost {
    Controller,
    Runner(String),
}

impl AdmissionHost {
    pub(crate) fn of(stored: &StoredJob) -> Self {
        match (&stored.controller_job, &stored.local_runner) {
            (None, Some(runner)) => Self::Runner(runner.runner_id.clone()),
            _ => Self::Controller,
        }
    }

    pub(crate) fn id(&self) -> &str {
        match self {
            Self::Controller => CONTROLLER_HOST,
            Self::Runner(runner) => runner,
        }
    }

    pub(crate) fn role(&self) -> &'static str {
        match self {
            Self::Controller => "controller",
            Self::Runner(_) => "runner",
        }
    }

    /// `queued: held by <host> pressure (observed X ≥ budget Y)`, or the
    /// non-pressure reason holding the job.
    fn message(&self, reason: Option<&str>, observation: Option<&str>) -> String {
        let host = self.id();
        match (reason, observation) {
            (Some("pressure"), Some(observation)) => {
                format!("queued: held by {host} pressure ({observation})")
            }
            (Some("pressure"), None) => format!("queued: held by {host} pressure"),
            (Some(crate::lab_capacity::GATE_CPU_WEIGHT_REASON), _) => {
                format!("queued: held by {host} gate CPU reserve")
            }
            (Some(reason), _) => format!("queued: held by {host} admission ({reason})"),
            (None, _) => format!("queued: held by {host} admission"),
        }
    }

    /// The durable `pending_resource_admission` event data: the reason, the
    /// host it applies to, and that host's observed load against its budget.
    pub(crate) fn wait_data(
        &self,
        reason: Option<&str>,
        pressure: &RunnerPressure,
        thresholds: &PressureThresholds,
    ) -> Value {
        let summary = pressure.refusal_summary(thresholds);
        let wait = PendingAdmission {
            host: Some(self.id().to_string()),
            ..PendingAdmission::held(reason)
        };
        wait.record(json!({
            "message": self.message(reason, pressure.held_observation(thresholds).as_deref()),
            "host_role": self.role(),
            "observed_load_per_cpu": pressure
                .observed_load_per_cpu
                .map(|load| f64::from(load) / 10_000.0),
            "load_per_cpu_threshold": f64::from(thresholds.load_per_cpu) / 100.0,
            "pressure_summary": summary,
            "load": pressure,
            "budget": thresholds,
        }))
    }

    /// The message a report shows before any wait event was recorded.
    pub(crate) fn default_message(&self, reason: Option<&str>) -> String {
        self.message(reason, None)
    }
}

/// Which resource's pressure admits a queued job: the one owner of that
/// decision (#20206).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmissionProfile {
    /// The job's heavy work runs on this host, so this host's CPU/load
    /// pressure holds it.
    LocalPressure,
    /// A controller step that only orchestrates work placed on a Lab runner.
    /// Lab admission governs the work it dispatches; controller CPU/load never
    /// holds it, and only the local memory guard applies.
    LabOrchestration,
}

impl AdmissionProfile {
    /// Derived from the step's recorded `execution_placement`.
    pub(crate) fn of(stored: &StoredJob) -> Self {
        let lab = stored.controller_job.as_ref().is_some_and(|controller| {
            controller.job_type == crate::daemon::step_job::STEP_JOB_TYPE
                && serde_json::from_value::<crate::daemon::step_job::StepPlacement>(
                    controller.request["execution_placement"].clone(),
                )
                .is_ok_and(|placement| placement == crate::daemon::step_job::StepPlacement::Lab)
        });
        if lab {
            Self::LabOrchestration
        } else {
            Self::LocalPressure
        }
    }
}
