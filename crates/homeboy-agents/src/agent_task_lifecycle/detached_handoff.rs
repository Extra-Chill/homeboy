use chrono::{DateTime, Utc};
use homeboy_core::process::ProcessStartIdentity;
use serde::{Deserialize, Serialize};

/// Local admission owned by the Cook root. The root's run ID is the Cook ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachedHandoff {
    pub admission: DetachedAdmission,
    pub launcher_id: Option<String>,
    pub launcher: Option<super::run_owner::ProcessOwner>,
    pub child: Option<super::run_owner::ProcessOwner>,
    pub supervisor_job_id: Option<String>,
    pub deadline: Option<DateTime<Utc>>,
    pub attempt_run_id: Option<String>,
    pub materializing_attempt_run_id: Option<String>,
}

impl DetachedHandoff {
    pub fn new(admission: DetachedAdmission) -> Self {
        Self {
            admission,
            launcher_id: None,
            launcher: None,
            child: None,
            supervisor_job_id: None,
            deadline: None,
            attempt_run_id: None,
            materializing_attempt_run_id: None,
        }
    }

    pub fn launcher_id(&self) -> Option<&str> {
        self.launcher_id.as_deref()
    }

    pub fn launcher_pid(&self) -> Option<u32> {
        self.launcher.as_ref().map(|owner| owner.pid)
    }

    pub fn child_pid(&self) -> Option<u32> {
        self.child.as_ref().map(|owner| owner.pid)
    }

    pub fn child_identity(&self) -> Option<&ProcessStartIdentity> {
        self.child.as_ref()?.start_identity.as_ref()
    }

    /// The child attempt that holds this handoff's custody: the materialized
    /// attempt, or the one reserved while it materializes.
    pub fn child_attempt_run_id(&self) -> Option<&str> {
        self.attempt_run_id
            .as_deref()
            .or(self.materializing_attempt_run_id.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DetachedAdmission {
    PreSupervisor,
    /// The daemon accepted the step, but the child has not bound supervision.
    StepAdmitted,
    Supervising,
    ChildAttached,
    Materialized,
    Unmaterialized,
    Failed {
        reason: String,
        boundary: DetachedFailureBoundary,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetachedFailureBoundary {
    Launch,
    AdmissionLease,
    MissingCookIndex,
}

impl DetachedAdmission {
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Failed { reason, .. } => Some(reason),
            _ => None,
        }
    }

    pub fn handoff_label(&self) -> &'static str {
        match self {
            Self::Materialized => "redirected",
            Self::Failed { .. } => "exited_before_handoff",
            _ => "pending",
        }
    }

    /// Diagnostic label; the admitted step was historically pre-supervisor.
    pub fn label(&self) -> &'static str {
        match self {
            Self::PreSupervisor | Self::StepAdmitted => "pre_supervisor",
            Self::Supervising => "supervising",
            Self::ChildAttached => "child_attached",
            Self::Materialized => "materialized",
            Self::Unmaterialized => "unmaterialized",
            Self::Failed { .. } => "failed",
        }
    }
}
