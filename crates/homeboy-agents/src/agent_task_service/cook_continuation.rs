//! Engine-owned Cook continuation work-job orchestration and failure reporting.

use super::CookRecipeStore;
use homeboy_core::{Error, Result};
use std::time::Duration;

pub fn run_terminal_cook_continuation(
    store: &CookRecipeStore,
    cook_id: &str,
    run_id: &str,
    dispatcher: &super::CookDispatcherResolver<'_>,
    execute: impl FnOnce(&str, &str) -> Result<(i32, super::CookDisposition, Option<serde_json::Value>)>,
    checkpoint: serde_json::Value,
    progress: serde_json::Value,
) -> Result<super::WorkJobStep> {
    use super::{CookContinuationState, ScheduledContinuationClaim, WorkJobStep};

    // One live continuation worker per Cook (#20153). The worker takes the
    // Cook's driver lease before it claims anything, so a second worker for
    // any attempt of this Cook exits at once instead of claiming beside the
    // first and losing the driver race mid-pass.
    let Some(_driver) = store.try_acquire_cook_driver(cook_id)? else {
        let driver_pid = store.foreign_cook_driver(cook_id)?;
        return Ok(WorkJobStep::Continue {
            checkpoint,
            progress: serde_json::json!({
                "phase": "terminal_continuation", "cook_id": cook_id, "run_id": run_id,
                "waiting_for": "cook_driver_or_claim", "driver_pid": driver_pid,
            }),
            wait: Duration::from_secs(1),
        });
    };
    let claim = match store.claim_scheduled_continuation_for(cook_id, run_id)? {
        ScheduledContinuationClaim::Claimed(claim) => *claim,
        // A retryable failure spaced its next automatic attempt. Keep this job
        // supervising the durable continuation until the deadline passes
        // instead of failing it, which would leave the candidate stranded
        // (#15831).
        ScheduledContinuationClaim::RetryAfter(wait) => {
            return Ok(WorkJobStep::Continue {
                checkpoint,
                progress,
                wait: wait.min(TERMINAL_COOK_RETRY_POLL_MAX),
            });
        }
        ScheduledContinuationClaim::Unavailable => {
            // A second consumer can own the continuation while this WorkJob is
            // recovered. Only a completed claim is a completed job; an active
            // claim must remain supervised until that consumer settles its
            // durable state.
            let state = super::continuation_state_in_store(store, cook_id, run_id)?;
            return match state {
                CookContinuationState::Pending | CookContinuationState::Claimed => {
                    Ok(WorkJobStep::Continue {
                        checkpoint,
                        progress,
                        wait: Duration::from_millis(250),
                    })
                }
                CookContinuationState::Completed => Ok(WorkJobStep::Complete(
                    serde_json::json!({ "claimed": false, "completed": true }),
                )),
                CookContinuationState::Failed | CookContinuationState::Absent => {
                    // A rearmed continuation is claimed by this job's next poll.
                    settle_unclaimed_terminal_continuation(store, cook_id, run_id, state)?;
                    Ok(WorkJobStep::Continue {
                        checkpoint,
                        progress,
                        wait: Duration::from_millis(250),
                    })
                }
            };
        }
    };
    let mut pass_failure = None;
    let outcome = store.consume_claimed_with_dispatcher(claim, dispatcher, |cook_id, run_id| {
        execute(cook_id, run_id).map(|(code, disposition, failure)| {
            pass_failure = failure;
            (code, disposition)
        })
    });
    let failure = match outcome {
        // A completed continuation completes the job, including one the pass
        // handed over to a follow-up attempt it left in flight (#19651).
        Ok(exit_code)
            if super::continuation_state_in_store(store, cook_id, run_id)?
                == CookContinuationState::Completed =>
        {
            return Ok(WorkJobStep::Complete(serde_json::json!({
                "claimed": true,
                "cook_id": cook_id,
                "run_id": run_id,
                "exit_code": exit_code,
            })));
        }
        Ok(0) => {
            return Ok(WorkJobStep::Continue {
                checkpoint,
                progress,
                wait: Duration::from_secs(1),
            });
        }
        Ok(exit_code) => terminal_continuation_exit_error(exit_code, pass_failure),
        Err(error) => error,
    };
    let state = super::continuation_state_in_store(store, cook_id, run_id)?;
    terminal_continuation_failure_step(state, failure, || {
        announce_failed_terminal_continuation(store, cook_id, run_id);
    })
}

/// Ask the publication repository about the exact harvested commit, not the
/// destination path or branch tip (both can change after operator delivery).
/// Unavailable evidence leaves the normal continuation and its fences intact.
pub(super) fn external_candidate_publication(
    recipe: &super::AgentTaskCookRecipe,
    attempt: &super::AgentTaskCookRecipeAttempt,
    record: &crate::agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<serde_json::Value> {
    use homeboy_core::git;

    let candidate = record.candidate.as_ref()?;
    if recipe.finalization["no_finalize"] != false
        || record
            .cook_delivery()
            .delivery()
            .is_some_and(|delivery| delivery.published())
    {
        return None;
    }
    // The admitted remote survives removal of the task checkout.
    let remote = attempt
        .plan
        .metadata
        .pointer("/cook_repository_identity/remote_identity")?
        .as_str()?
        .strip_prefix("git://")?;
    let repo = git::release_download::parse_github_url(&format!("https://{remote}"))?;
    let sha = &candidate.candidate_sha;
    if !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let endpoint = format!("repos/{}/{}/commits/{sha}/pulls", repo.owner, repo.repo);
    let pulls = git::GhClient::for_repo(&repo)
        .api_json_until::<Vec<serde_json::Value>>(
            &endpoint,
            std::time::Instant::now() + Duration::from_secs(15),
        )
        .ok()?;
    pulls.iter().find_map(|pr| {
        let merged = pr["merged_at"].is_string();
        if pr["base"]["ref"] != recipe.finalization["base"] || (!merged && pr["state"] != "open") {
            return None;
        }
        let draft = !merged && pr["draft"] == true;
        let status = if draft {
            super::CookStatus::DraftPublished
        } else {
            super::CookStatus::ReviewReady
        };
        Some(serde_json::json!({
            "status": status,
            "pr_number": pr["number"].as_u64()?,
            "pr_url": pr["html_url"].as_str()?,
            "pr_draft": draft,
            "publication_proof": { "binding": { "candidate_sha": sha } },
        }))
    })
}

/// The failure of a Cook pass that exited nonzero, naming the cause its report
/// declared. Without one the message still carries the exit status.
fn terminal_continuation_exit_error(exit_code: i32, failure: Option<serde_json::Value>) -> Error {
    let cause = failure
        .as_ref()
        .and_then(|failure| failure["message"].as_str())
        .map(str::trim)
        .filter(|message| !message.is_empty());
    let mut error = Error::internal_unexpected(match cause {
        Some(cause) => {
            format!("terminal Cook continuation exited with status {exit_code}: {cause}")
        }
        None => format!("terminal Cook continuation exited with status {exit_code}"),
    });
    error.details["exit_code"] = serde_json::json!(exit_code);
    if let Some(failure) = failure {
        error.details["failure"] = failure;
    }
    error
}

/// The Cook pass's own declared failure behind a terminal continuation exit,
/// as a `deepest_cause` diagnostic. The exit error itself is only transport,
/// so recorders name this cause instead of `internal.unexpected` (#19593).
///
/// A pass that stopped on a controller failure re-raises that failure's
/// recorded diagnostic, whose `deepest_cause` already names the typed cause.
pub fn terminal_continuation_declared_cause(error: &Error) -> Option<serde_json::Value> {
    if let Some(failure) = error
        .details
        .get("failure")
        .filter(|cause| is_declared_cause(cause))
    {
        return Some(serde_json::json!({
            "code": failure["code"],
            "message": failure["message"],
        }));
    }
    error
        .details
        .get("deepest_cause")
        .filter(|cause| is_declared_cause(cause))
        .cloned()
}

fn is_declared_cause(cause: &serde_json::Value) -> bool {
    let present = |field: &str| cause[field].as_str().is_some_and(|value| !value.is_empty());
    present("code") && present("message")
}

/// Upper bound on one supervised wait while a continuation retry is backed
/// off, so cancellation stays responsive during a long deadline.
pub const TERMINAL_COOK_RETRY_POLL_MAX: Duration = Duration::from_secs(5);

/// Settle this work job after its claimed continuation did not finish.
///
/// The consumer has already transitioned the durable continuation. A retryable
/// failure leaves it `pending` under a new generation with a spaced retry
/// deadline, and that generation derives its own work intent, so this job
/// completes and hands the retry over. Failing it instead surfaced as an opaque
/// `ValidationInvalidArgument` work job while the Cook silently stayed
/// `candidate_recoverable` (#15831). A terminally failed continuation is
/// announced before the job fails, so the stop is never silent.
fn terminal_continuation_failure_step(
    state: super::CookContinuationState,
    failure: Error,
    announce_failed: impl FnOnce(),
) -> Result<super::WorkJobStep> {
    use super::{CookContinuationState, WorkJobStep};

    match state {
        CookContinuationState::Pending => Ok(WorkJobStep::Complete(serde_json::json!({
            "claimed": true,
            "retry_scheduled": true,
            "error_code": failure.code.as_str(),
            "message": failure.message,
        }))),
        CookContinuationState::Failed => {
            announce_failed();
            Err(failure)
        }
        _ => Err(failure),
    }
}

/// Settle a terminal continuation this job found neither claimable nor live.
///
/// A failed continuation whose candidate already passed its gates is rearmed,
/// so the next pass publishes from the recorded verification without a regate
/// (#20960). Anything else stops with a typed, recoverable failure naming the
/// exact `recover` command, never `internal.unexpected`.
fn settle_unclaimed_terminal_continuation(
    store: &CookRecipeStore,
    cook_id: &str,
    run_id: &str,
    state: super::CookContinuationState,
) -> Result<()> {
    use super::CookContinuationState;

    if state == CookContinuationState::Failed {
        if store.rearm_verified_terminal_continuation(cook_id, run_id)? {
            return Ok(());
        }
        announce_failed_terminal_continuation(store, cook_id, run_id);
    }
    let command = super::cook_recovery_command_in_store(
        &store.lifecycle_store(),
        run_id,
        &["recover", cook_id],
    );
    let mut error = Error::validation_invalid_argument(
        "cook_continuation.state",
        format!(
            "Cook `{cook_id}` attempt `{run_id}` terminal continuation is {state:?} without a claim and cannot be rearmed automatically; recover it with `{command}`"
        ),
        Some(run_id.to_string()),
        Some(vec![command.clone()]),
    );
    error.details["class"] = serde_json::json!("agent_task.unclaimed_continuation");
    error.details["continuation_state"] = serde_json::json!(format!("{state:?}"));
    error.details["repair_command"] = serde_json::json!(command);
    Err(error)
}

/// Announce a failed terminal continuation. The alert describes the Cook, so
/// an attempt a successor run already replaced stays silent (#20238).
pub fn announce_failed_terminal_continuation(
    store: &super::CookRecipeStore,
    cook_id: &str,
    run_id: &str,
) {
    if store.superseding_attempt(cook_id, run_id).is_some() {
        return;
    }
    let diagnostic = super::failed_continuation_diagnostic_in_store(store, run_id)
        .ok()
        .flatten()
        .unwrap_or_else(|| "cook continuation failed".to_string());
    crate::agent_task_notify::cook_continuation_failed(cook_id, run_id, &diagnostic);
}

/// Add what a live worker is doing to its job's progress. The job saves an
/// event whenever this value changes, so it names the phase, reason and driver
/// and leaves out clocks; status derives those from the run record on read.
pub fn terminal_cook_worker_progress(
    mut progress: serde_json::Value,
    live: &crate::agent_task_lifecycle::CookLivePhase,
) -> serde_json::Value {
    progress["live_phase"] = serde_json::json!({
        "phase": live.phase, "gate": live.gate, "owner_pid": live.owner_pid,
    });
    if let Some(wait) = &live.admission_wait {
        progress["waiting_for"] = serde_json::json!(wait.waiting_for);
    }
    progress
}

/// Observe a worker's durable handoff without spawning a competing consumer.
pub fn terminal_cook_supervision_step(
    store: &CookRecipeStore,
    cook_id: &str,
    run_id: &str,
) -> Result<Option<super::WorkJobStep>> {
    use super::{CookContinuationState, ScheduledContinuationGate, WorkJobStep};
    let (reason, wait) = match store.scheduled_continuation_gate(cook_id, run_id) {
        ScheduledContinuationGate::RetryAfter(wait) => {
            ("retry_backoff", wait.min(TERMINAL_COOK_RETRY_POLL_MAX))
        }
        // A worker spawned before its checkpoint was persisted (or another
        // consumer) owns the claim. Observe; never start a second consumer.
        ScheduledContinuationGate::HeldByLiveOwner => {
            ("cook_driver_or_claim", Duration::from_secs(1))
        }
        ScheduledContinuationGate::Settled(CookContinuationState::Completed) => {
            return Ok(Some(WorkJobStep::Complete(
                serde_json::json!({ "claimed": false, "completed": true }),
            )));
        }
        ScheduledContinuationGate::Settled(state) => {
            // A rearmed continuation is ready for a worker to claim.
            settle_unclaimed_terminal_continuation(store, cook_id, run_id, state)?;
            return Ok(None);
        }
        ScheduledContinuationGate::Ready => return Ok(None),
    };
    Ok(Some(WorkJobStep::Continue {
        checkpoint: serde_json::Value::Null,
        progress: serde_json::json!({
            "phase": "terminal_continuation", "cook_id": cook_id, "run_id": run_id,
            "waiting_for": reason,
        }),
        wait,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_continuation_keeps_a_reraised_controller_failures_typed_cause() {
        let cause = Error::validation_invalid_argument(
            "component_id",
            "checkout declares component id 'other' instead of 'wanted'",
            None,
            None,
        );
        let diagnostic = super::super::cook_gate_setup::bounded_error_diagnostic(&cause);
        let reraised = Error::new(
            homeboy_core::ErrorCode::InternalUnexpected,
            diagnostic["message"].as_str().unwrap(),
            diagnostic.clone(),
        );
        let declared = terminal_continuation_declared_cause(&reraised).expect("typed cause");
        assert_eq!(declared["code"], "validation.invalid_argument");
        assert_eq!(declared["field"], "component_id");
        assert!(
            terminal_continuation_declared_cause(&Error::internal_unexpected("bare")).is_none()
        );
    }
    #[test]
    fn terminal_continuation_exit_names_the_cause_its_cook_pass_declared() {
        let report = serde_json::json!({
            "status": "failed",
            "failure": {
                "code": "agent_task.gates_failed",
                "message": "deterministic gate `cargo test` failed",
            },
        });
        let failure = Some(report["failure"].clone());
        let error = terminal_continuation_exit_error(1, failure);
        assert_eq!(
        error.message,
        "terminal Cook continuation exited with status 1: deterministic gate `cargo test` failed"
    );
        assert_eq!(error.details["failure"]["code"], "agent_task.gates_failed");
        assert_eq!(error.details["exit_code"], 1);

        let bare = terminal_continuation_exit_error(1, None);
        assert_eq!(
            bare.message,
            "terminal Cook continuation exited with status 1"
        );
    }

    /// A claimed terminal continuation that failed retryably is handed to its
    /// next generation instead of failing the work job, and a terminally failed
    /// continuation is announced before the job fails (#15831).
    #[test]
    fn terminal_continuation_failure_step_hands_off_retries_and_announces_failure() {
        use super::super::{CookContinuationState, WorkJobStep};

        let failure = || {
            Error::validation_invalid_argument(
                "cook_continuation.artifact_projection",
                "artifact projection is not ready",
                None,
                None,
            )
            .with_retryable(true)
        };

        let mut announced = false;
        let step =
            terminal_continuation_failure_step(CookContinuationState::Pending, failure(), || {
                announced = true
            })
            .expect("a pending retry completes this job");
        assert!(matches!(
            step,
            WorkJobStep::Complete(ref result)
                if result["retry_scheduled"] == true
                    && result["error_code"] == "validation.invalid_argument"
        ));
        assert!(!announced, "a scheduled retry is not a terminal stop");

        let mut announced = false;
        let Err(error) =
            terminal_continuation_failure_step(CookContinuationState::Failed, failure(), || {
                announced = true
            })
        else {
            panic!("a failed continuation fails the job");
        };
        assert!(error.message.contains("artifact projection is not ready"));
        assert!(
            announced,
            "a terminal continuation failure must be announced"
        );

        let mut announced = false;
        assert!(
            terminal_continuation_failure_step(CookContinuationState::Claimed, failure(), || {
                announced = true
            })
            .is_err(),
            "an unexpected state still fails the job"
        );
        assert!(!announced);
    }
}
