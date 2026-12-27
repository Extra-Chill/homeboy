use chrono::{DateTime, Utc};
use homeboy_core::process::ProcessStartIdentity;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Local admission owned by the Cook root. The root's run ID is the Cook ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachedHandoff {
    pub admission: DetachedAdmission,
    /// The daemon-owned admission this root was created from. It outlives the
    /// [`DetachedAdmission::Unmaterialized`] phase: a failed or cancelled root
    /// is relaunched from its binding, and status keeps its last sub-state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmaterialized: Option<UnmaterializedAdmission>,
    pub launcher_id: Option<String>,
    pub launcher: Option<super::run_owner::ProcessOwner>,
    pub child: Option<super::run_owner::ProcessOwner>,
    pub supervisor_job_id: Option<String>,
    pub deadline: Option<DateTime<Utc>>,
    pub attempt_run_id: Option<String>,
    pub materializing_attempt_run_id: Option<String>,
    /// The task admission this root was launched for, copied from its
    /// reservation so duplicate launches still find it once the reservation is
    /// released and before a recipe exists (#20945).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) task_slice: Option<Box<TaskCookSlice>>,
    /// The operator's explicit move of this queued admission onto the
    /// controller; replaying the same update is a no-op while it is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) local_placement_authorization: Option<Box<LocalPlacementAuthorization>>,
}

/// Who authorized local placement for a queued admission, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LocalPlacementAuthorization {
    pub actor: String,
    pub confirmed_at: String,
}

/// The task URL and material inputs a relaunch is compared on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TaskCookSlice {
    pub task_url: String,
    pub head: Option<String>,
    pub prompt_ref: Option<String>,
    pub base: Option<String>,
    pub gate_refs: Vec<String>,
}

impl DetachedHandoff {
    pub fn new(admission: DetachedAdmission) -> Self {
        Self {
            admission,
            unmaterialized: None,
            launcher_id: None,
            launcher: None,
            child: None,
            supervisor_job_id: None,
            deadline: None,
            attempt_run_id: None,
            materializing_attempt_run_id: None,
            task_slice: None,
            local_placement_authorization: None,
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

    /// Whether this job bound supervision, even after publishing an attempt.
    pub fn was_supervised_by(&self, job_id: &str) -> bool {
        matches!(
            self.admission,
            DetachedAdmission::Supervising | DetachedAdmission::Materialized
        ) && self.supervisor_job_id.as_deref() == Some(job_id)
    }

    /// What holds the submitted Cook before its controller step binds.
    pub fn step_wait(&self) -> Option<(&'static str, &'static str)> {
        (self.admission == DetachedAdmission::StepAdmitted).then_some((
            "admission_step",
            "Waiting for the controller daemon to start Cook admission.",
        ))
    }

    /// Why this handoff stopped or is waiting: its failure, otherwise the
    /// reason its unmaterialized admission last recorded.
    pub fn reason(&self) -> Option<&str> {
        self.admission.reason().or_else(|| {
            self.unmaterialized
                .as_ref()
                .map(|admission| admission.reason.as_str())
        })
    }
}

/// A Cook admitted to the daemon queue before any attempt exists. The binding
/// is the immutable request; `state` and `reason` change only through the
/// lifecycle transitions that own the admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnmaterializedAdmission {
    pub state: UnmaterializedAdmissionState,
    /// The queue state the admission enters once its inputs are published.
    pub requested_state: UnmaterializedAdmissionState,
    pub reason: String,
    pub binding: Value,
}

impl UnmaterializedAdmission {
    /// The Lab runner the binding pinned, when one was selected.
    pub fn runner_ref(&self) -> Option<&str> {
        self.binding["placement"]["runner_ref"].as_str()
    }

    /// The recorded admission inputs, when the binding carries them.
    pub fn inputs(&self) -> Option<&Value> {
        self.binding
            .get("admission_inputs")
            .filter(|inputs| inputs.is_object())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnmaterializedAdmissionState {
    /// Input bytes are staged but not yet published; invisible to runners.
    PreparingInputs,
    Queued,
    BlockedRunnerUnavailable,
    BlockedRunnerStale,
    /// An attempt is reserved and materializing.
    Materializing,
}

impl UnmaterializedAdmissionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreparingInputs => "preparing_inputs",
            Self::Queued => "queued",
            Self::BlockedRunnerUnavailable => "blocked_runner_unavailable",
            Self::BlockedRunnerStale => "blocked_runner_stale",
            Self::Materializing => "materializing",
        }
    }

    /// A state a caller may request at admission: queued or runner-blocked.
    pub fn parse_requested(state: &str) -> Option<Self> {
        match state {
            "queued" => Some(Self::Queued),
            "blocked_runner_unavailable" => Some(Self::BlockedRunnerUnavailable),
            "blocked_runner_stale" => Some(Self::BlockedRunnerStale),
            _ => None,
        }
    }

    /// Waiting in the daemon queue, before any attempt has been reserved.
    pub fn is_waiting(self) -> bool {
        !matches!(self, Self::Materializing)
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
