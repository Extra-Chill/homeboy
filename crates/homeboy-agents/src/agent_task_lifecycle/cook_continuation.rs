//! Cook continuation owned by a terminal attempt record (#19626).
//!
//! The continuation is one typed field on [`super::AgentTaskRunRecord`]. It
//! changes only through
//! [`super::AgentTaskLifecycleStore::advance_cook_continuation`]; annotations,
//! terminal projections and imports carry the stored value forward.
//!
//! Each fact is stored once. The attempt's run ID, its outcome, its executor
//! evidence and its artifact projection are read from their owners, so the
//! continuation holds only what it alone decides: the owed work's stage,
//! budget and generation, and why scheduling could not start. The consumer
//! job is a stored run owner.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Continuation a terminal Cook attempt owes, and how its consumer was
/// scheduled. Either half may be absent; an empty continuation is not stored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookContinuation {
    /// The owed work. Absent until a terminal attempt enqueues it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<CookContinuationWork>,
    /// Scheduling outcome. The job identity lives in the run owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduler: Option<CookContinuationScheduler>,
}

impl CookContinuation {
    pub(crate) fn is_empty(&self) -> bool {
        self.work.is_none() && self.scheduler.is_none()
    }
}

/// The owed work and its retry budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookContinuationWork {
    /// The Cook whose recipe declared this attempt. The attempt record's
    /// `cook_id` metadata is not guaranteed, so the declaring recipe's ID is
    /// kept here.
    pub cook_id: String,
    #[serde(flatten)]
    pub stage: CookContinuationStage,
    /// Retryable failures spent since the last operator rearm.
    #[serde(default)]
    pub retries: u32,
    /// Advances on every retry and rearm; each generation derives its own
    /// work intent.
    #[serde(default)]
    pub generation: u64,
    /// Automatic rearms of failed work whose candidate already passed its
    /// gates (#20960). Bounded so a deterministic publication failure stops
    /// for the operator instead of looping.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub verified_rearms: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// Where the owed work stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CookContinuationStage {
    /// Claimable. An automatic consumer waits for `next_attempt_at`.
    Pending {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_attempt_at: Option<DateTime<Utc>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diagnostic: Option<String>,
    },
    /// Owned by one consumer; every settlement is fenced on `claim_identity`.
    Claimed {
        claim_identity: String,
        owner_pid: u32,
        /// The host boot the claim was taken under. A claim from an earlier
        /// boot is abandoned whatever process now holds its PID (#20091).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner_boot_id: Option<String>,
        /// The claiming process's start identity, so cancellation can signal
        /// exactly that process and never a reused PID (#19829).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner_start_identity: Option<homeboy_core::process::ProcessStartIdentity>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cancel_requested: bool,
    },
    Completed,
    Cancelled {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stopped_worker: Option<CookContinuationStoppedWorker>,
    },
    Failed {
        diagnostic: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookContinuationStoppedWorker {
    pub pid: u32,
    pub signal: String,
}

impl CookContinuationStage {
    pub fn cancellation_message(&self) -> Option<String> {
        let Self::Cancelled { stopped_worker } = self else {
            return None;
        };
        Some(match stopped_worker {
            Some(worker) => format!(
                "Cook continuation cancelled; worker pid {} stopped by {}",
                worker.pid, worker.signal
            ),
            None => "Cook continuation cancelled".into(),
        })
    }
}

impl super::AgentTaskLifecycleStore {
    /// Explicit recovery has started or adopted delivery work outside the
    /// continuation. Retire the cancellation without making the old work
    /// claimable again, even if the recovery itself goes on to fail.
    pub(crate) fn supersede_continuation_cancellation(
        &self,
        run_id: &str,
    ) -> homeboy_core::Result<()> {
        self.advance_cook_continuation(run_id, |_, continuation, _| {
            let Some(work) = continuation.work.as_mut() else {
                return false;
            };
            if !matches!(work.stage, CookContinuationStage::Cancelled { .. }) {
                return false;
            }
            work.stage = CookContinuationStage::Completed;
            true
        })?;
        Ok(())
    }
}

impl CookContinuationWork {
    /// The claiming process, while the work is claimed.
    pub fn owner_pid(&self) -> Option<u32> {
        match self.stage {
            CookContinuationStage::Claimed { owner_pid, .. } => Some(owner_pid),
            _ => None,
        }
    }

    pub(crate) fn cancel_requested(&self) -> bool {
        matches!(
            self.stage,
            CookContinuationStage::Claimed {
                cancel_requested: true,
                ..
            }
        )
    }

    /// A claim is abandoned only when its owner process is gone. Age alone is
    /// not evidence: gates and recovery legitimately hold a claim for longer
    /// than any fixed window, and taking over a live claim would admit two
    /// drivers.
    pub fn claim_abandoned(&self) -> bool {
        let CookContinuationStage::Claimed {
            owner_pid,
            owner_boot_id,
            ..
        } = &self.stage
        else {
            return false;
        };
        homeboy_core::process::recorded_on_previous_boot(owner_boot_id.as_deref())
            || !homeboy_engine_primitives::command::process_is_running(*owner_pid)
    }

    /// The claim held by a live owner.
    pub fn live_claim(&self) -> bool {
        self.owner_pid().is_some() && !self.claim_abandoned()
    }
}

/// Outcome of a scheduling pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CookContinuationScheduler {
    /// The attempt's artifact projection is not ready; its status lives in
    /// the projection itself.
    AwaitingArtifactProjection { reason: String },
    /// The recipe or attempt could not be validated for continuation.
    Failed { error_code: String, message: String },
}

#[cfg(any(test, feature = "test-support"))]
impl CookContinuation {
    /// Work claimed by this live process, for fixtures that need a live owner.
    pub fn claimed_by_this_process_for_test(cook_id: &str) -> Self {
        Self::claimed_by_for_test(cook_id, std::process::id(), None)
    }

    pub fn claimed_by_for_test(
        cook_id: &str,
        owner_pid: u32,
        owner_start_identity: Option<homeboy_core::process::ProcessStartIdentity>,
    ) -> Self {
        Self {
            work: Some(CookContinuationWork {
                cook_id: cook_id.to_string(),
                stage: CookContinuationStage::Claimed {
                    claim_identity: "test-claim".to_string(),
                    owner_pid,
                    owner_start_identity,
                    owner_boot_id: homeboy_core::process::boot_id(),
                    cancel_requested: false,
                },
                retries: 0,
                generation: 0,
                verified_rearms: 0,
            }),
            scheduler: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One row per stored shape: the typed continuation round-trips, and the
    /// retired metadata keys are not an authority for it.
    #[test]
    fn continuation_shapes_round_trip_and_legacy_metadata_is_ignored() {
        let deadline = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let work = |stage| CookContinuationWork {
            cook_id: "cook".into(),
            stage,
            retries: 1,
            generation: 2,
            verified_rearms: 0,
        };
        let cases: Vec<(&str, CookContinuation, serde_json::Value)> = vec![
            (
                "pending with a spaced retry",
                CookContinuation {
                    work: Some(work(CookContinuationStage::Pending {
                        next_attempt_at: Some(deadline),
                        diagnostic: None,
                    })),
                    scheduler: None,
                },
                serde_json::json!({"work": {
                    "cook_id": "cook", "state": "pending",
                    "next_attempt_at": "2026-01-01T00:00:00Z",
                    "retries": 1, "generation": 2,
                }}),
            ),
            (
                "claimed",
                CookContinuation {
                    work: Some(work(CookContinuationStage::Claimed {
                        claim_identity: "1-x".into(),
                        owner_pid: 1,
                        owner_boot_id: None,
                        owner_start_identity: None,
                        cancel_requested: false,
                    })),
                    scheduler: None,
                },
                serde_json::json!({
                    "work": {"cook_id": "cook", "state": "claimed", "claim_identity": "1-x",
                             (super::super::run_owner::OWNER_PID_DETAIL): 1, "retries": 1, "generation": 2},
                }),
            ),
            (
                "failed",
                CookContinuation {
                    work: Some(work(CookContinuationStage::Failed {
                        diagnostic: "budget".into(),
                    })),
                    scheduler: None,
                },
                serde_json::json!({"work": {"cook_id": "cook", "state": "failed",
                    "diagnostic": "budget", "retries": 1, "generation": 2}}),
            ),
            (
                "scheduler only",
                CookContinuation {
                    work: None,
                    scheduler: Some(CookContinuationScheduler::AwaitingArtifactProjection {
                        reason: "pending".into(),
                    }),
                },
                serde_json::json!({"scheduler": {"status": "awaiting_artifact_projection",
                    "reason": "pending"}}),
            ),
        ];
        for (label, continuation, json) in cases {
            assert_eq!(
                serde_json::to_value(&continuation).unwrap(),
                json,
                "{label}"
            );
            let mut record = super::super::AgentTaskRunRecord::new_queued(
                "run",
                "plan",
                "plan.json",
                "2026-01-01T00:00:00Z",
            );
            record.set_cook_continuation_for_test(Some(continuation.clone()));
            let value = serde_json::to_value(&record).unwrap();
            let decoded: super::super::AgentTaskRunRecord = serde_json::from_value(value).unwrap();
            assert_eq!(decoded.cook_continuation(), Some(&continuation), "{label}");
        }

        let mut legacy = super::super::AgentTaskRunRecord::new_queued(
            "run",
            "plan",
            "plan.json",
            "2026-01-01T00:00:00Z",
        );
        *legacy.metadata_for_test() = serde_json::json!({
            "cook_continuation": {"state": "pending", "cook_id": "cook", "run_id": "run"},
            "cook_continuation_scheduler": {"status": "scheduled", "job_id": "7"},
        });
        let decoded: super::super::AgentTaskRunRecord =
            serde_json::from_value(serde_json::to_value(&legacy).unwrap()).unwrap();
        assert_eq!(decoded.cook_continuation(), None);
    }
}
