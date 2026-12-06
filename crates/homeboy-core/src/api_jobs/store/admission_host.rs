//! Whose host pressure holds a queued job, and the bounded orchestration lane
//! that local load cannot starve (#20178).
//!
//! A direct runner job (a Lab exec or gate) waits on its runner's host. A
//! controller job (a Cook's execution step) waits on the controller daemon's
//! own host. The wait event, the pending admission report and the Cook status
//! projection all name the host from [`AdmissionHost::of`], so "waiting on Lab
//! capacity" only ever describes Lab-side admission.
use serde_json::{json, Value};

use super::{JobStatus, JobStore, JobStoreInner, StoredJob};
use crate::runner_pressure::{PressureThresholds, RunnerPressure};

/// Host id a controller job's pressure wait names.
pub(crate) const CONTROLLER_HOST: &str = "controller";

/// Controller orchestration steps for Lab-placed work that may run at once
/// while the controller host is over its load budget. Their heavy work runs on
/// a Lab runner, so a small reserved count bounds local cost while a local
/// load spike cannot hold them indefinitely.
pub(crate) const ORCHESTRATION_ADMISSION_SLOTS: usize = 2;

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

    fn message(&self, summary: Option<&str>) -> String {
        match (self, summary) {
            (Self::Runner(_), _) => "waiting on Lab capacity".to_string(),
            (Self::Controller, Some(summary)) => {
                format!("waiting on controller host capacity: {summary}")
            }
            (Self::Controller, None) => "waiting on controller host capacity".to_string(),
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
        json!({
            "status": "pending_resource_admission",
            "pending_admission_reason": reason,
            "message": self.message(summary.as_deref()),
            "host": self.id(),
            "host_role": self.role(),
            "observed_load_per_cpu": pressure
                .observed_load_per_cpu
                .map(|load| f64::from(load) / 10_000.0),
            "load_per_cpu_threshold": f64::from(thresholds.load_per_cpu) / 100.0,
            "pressure_summary": summary,
            "load": pressure,
            "budget": thresholds,
        })
    }

    /// The message a report shows before any wait event was recorded.
    pub(crate) fn default_message(&self) -> String {
        self.message(None)
    }
}

/// Whether `stored` is a controller step declared as orchestration for
/// Lab-placed work (`StepJobRequest::orchestration`).
pub(crate) fn is_orchestration(stored: &StoredJob) -> bool {
    stored.controller_job.as_ref().is_some_and(|controller| {
        controller.job_type == crate::daemon::step_job::STEP_JOB_TYPE
            && controller.request["orchestration"] == true
    })
}

impl JobStore {
    /// Whether orchestration job `job_id` may take a reserved slot now: fewer
    /// than [`ORCHESTRATION_ADMISSION_SLOTS`] orchestration steps are running.
    pub(super) fn orchestration_slot_free(
        &self,
        inner: &JobStoreInner,
        job_id: uuid::Uuid,
    ) -> bool {
        inner
            .jobs
            .values()
            .filter(|stored| {
                stored.job.id != job_id
                    && self.owns(stored)
                    && stored.job.status == JobStatus::Running
                    && is_orchestration(stored)
            })
            .count()
            < ORCHESTRATION_ADMISSION_SLOTS
    }
}
