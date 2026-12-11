//! The one Cook verdict every read surface projects (#15885).
//!
//! `runs show`, `runs evidence <id> --dossier`, `agent-task status` and `agent-task diagnose`
//! used to classify the same Cook independently: `runs show` reported the
//! observation row's `pass`, `runs evidence <id> --dossier` derived `stale_running_record`
//! from that same row, `diagnose` printed the raw lifecycle record state
//! (`Succeeded`), and only `agent-task status` read the canonical
//! control-plane projection (`candidate_recoverable`). Four classifiers over
//! one durable record disagreed.
//!
//! The canonical classifier already exists: the control-plane run resource
//! (`homeboy::agents::orchestration`), which applies the Cook observation
//! projection, stale-owner detection and promotion-verification overrides to
//! the durable lifecycle record. This module does not classify anything. It
//! reads that resource and projects it into one operator-facing verdict —
//! state, gate result, why it has not advanced, and the next legal action —
//! so every surface reports the same answer from the same read.

use homeboy::agents::agent_task_service::CookDeliveryBlockerCode;
use homeboy::core::error::posix_quote_arg;
use homeboy::core::observation::RunRecord;
use homeboy_control_plane_contract::{ControlPlaneBlocker, ControlPlaneRun, ControlPlaneState};
use serde::Serialize;
use serde_json::Value;

pub(crate) const COOK_VERDICT_SCHEMA: &str = "homeboy/cook-verdict/v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CookVerdict {
    pub schema: &'static str,
    /// The durable agent-task run the verdict was read from.
    pub run_id: String,
    /// Canonical control-plane state, e.g. `candidate_recoverable`.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<CookVerdictGate>,
    pub inherited_failures: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication: Option<String>,
    /// Why the Cook has not completed, when it has not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The next legal action, as the same command `agent-task status` prints.
    pub next_action: String,
    pub status_command: String,
    pub diagnose_command: String,
    /// The `--verify-ci` receipt for the Cook, with its reason and legal next
    /// actions, when the Cook verifies its pull request's required CI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify_ci: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CookVerdictGate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub state: String,
}

impl CookVerdict {
    pub(crate) fn is_stale(&self) -> bool {
        self.state == state_label(ControlPlaneState::Stale)
    }

    pub(crate) fn has_failed_gate(&self) -> bool {
        self.gates.iter().any(|gate| gate_failed(&gate.state))
    }

    /// Dossier category for this verdict. Agent-task runs are categorized by
    /// their canonical state, never by the observation row's status.
    pub(crate) fn category(&self) -> Option<String> {
        if self.state == "succeeded" {
            return None;
        }
        if self.has_failed_gate() || self.candidate.as_deref().is_some_and(candidate_gate_failed) {
            return Some("gate_failure".to_string());
        }
        let category = match self.state.as_str() {
            "stale" => "stale_running_record",
            state if state == state_label(ControlPlaneState::CandidateRecoverable) => state,
            "failed" | "partial_failure" | "timed_out" => "execution_failure",
            "cancelled" => "cancelled",
            _ => return None,
        };
        Some(category.to_string())
    }
}

pub(crate) use homeboy::agents::orchestration::BASELINE_STOP_CODE;

/// Project the canonical control-plane run resource into the shared verdict.
pub(crate) fn cook_verdict(run: &ControlPlaneRun) -> CookVerdict {
    let run_id = run.run.as_str().to_string();
    let payload = serde_json::to_value(run).unwrap_or(Value::Null);
    let next_action =
        crate::commands::agent_task_summary::control_plane_next_action(&payload, &run_id);
    let gates = run
        .gates
        .iter()
        .map(|gate| CookVerdictGate {
            id: gate.id.clone(),
            state: gate.state.clone(),
        })
        .collect::<Vec<_>>();
    // The projected recovery already names the run's Cook; resolving it again
    // from the attempt would re-read the attempt record (#20473).
    let ci_subject = run
        .recovery
        .as_ref()
        .map_or(run_id.as_str(), |recovery| recovery.cook_id.as_str());
    let verify_ci = homeboy::agents::agent_task_service::cook_ci_status(ci_subject)
        .ok()
        .flatten()
        .map(crate::commands::agent_task::status::ci_receipt_status);
    let mut verdict = CookVerdict {
        schema: COOK_VERDICT_SCHEMA,
        state: state_label(run.state),
        phase: run.phase.clone(),
        candidate: run
            .candidate
            .as_ref()
            .map(|candidate| candidate.state.clone()),
        publication: run
            .publication
            .as_ref()
            .map(|publication| publication.state.clone()),
        reason: verdict_reason(run, &gates),
        inherited_failures: run.inherited_failures,
        gates,
        next_action,
        status_command: format!("homeboy agent-task status {}", posix_quote_arg(&run_id)),
        diagnose_command: format!("homeboy agent-task diagnose {}", posix_quote_arg(&run_id)),
        run_id,
        verify_ci: None,
    };
    // A Cook waiting on required CI is driven by its own poller: its state,
    // reason and only legal next action come from the CI receipt.
    if let Some(ci) = verify_ci {
        if ci["status"] == homeboy::agents::agent_task_service::AWAITING_CI_PHASE {
            verdict.state = "awaiting_ci".to_string();
            verdict.reason = ci["reason"].as_str().map(str::to_string);
            if let Some(action) = ci["next_actions"][0].as_str() {
                verdict.next_action = action.to_string();
            }
        }
        verdict.verify_ci = Some(ci);
    }
    verdict
}

/// The durable agent-task run an observation row records, if it records one.
pub(crate) fn agent_task_run_id(run: &RunRecord) -> Option<&str> {
    let record = run.metadata_json.get("agent_task_run")?;
    Some(
        record
            .get("run_id")
            .and_then(Value::as_str)
            .filter(|run_id| !run_id.trim().is_empty())
            .unwrap_or(run.id.as_str()),
    )
}

/// The verdict for an observation row backed by a durable agent-task record.
///
/// Reads through the same resolver `agent-task status` uses, so a logical
/// Cook id follows its selected attempt exactly as status does. Rows that are
/// not agent-task runs, or whose record cannot be read, have no verdict and
/// keep their observation status.
pub(crate) fn cook_verdict_for_observation_run(run: &RunRecord) -> Option<CookVerdict> {
    let run_id = agent_task_run_id(run)?;
    homeboy::agents::orchestration::run_from_current_environment(run_id)
        .ok()
        .map(|resource| cook_verdict(&resource))
}

fn state_label(state: ControlPlaneState) -> String {
    serde_json::to_value(state)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string())
}

/// A deterministic gate rejected the candidate: the gate status the promotion
/// recorded is the gate contract's own `Failed`, not a re-derived string list.
fn gate_failed(state: &str) -> bool {
    use homeboy::agents::agent_task_gate::AgentTaskGateStatus;
    serde_json::from_value::<AgentTaskGateStatus>(Value::String(state.to_string()))
        .is_ok_and(|status| status == AgentTaskGateStatus::Failed)
}

/// The promotion recorded that its deterministic gates rejected the candidate.
fn candidate_gate_failed(state: &str) -> bool {
    state == "gate_failed"
}

fn verdict_reason(run: &ControlPlaneRun, gates: &[CookVerdictGate]) -> Option<String> {
    use ControlPlaneState as State;
    if matches!(run.state, State::Succeeded | State::Skipped) {
        return None;
    }
    if let Some(blocker) = run.blocker.as_ref() {
        if blocker.code.as_deref() == Some(BASELINE_STOP_CODE) {
            let mut lines = vec![blocker.message.clone()];
            lines.extend(
                crate::commands::agent_task_summary::baseline_stop_output_lines(
                    &serde_json::to_value(blocker).unwrap_or(Value::Null),
                ),
            );
            return Some(lines.join("\n"));
        }
        if let Some(headline) = blocker
            .details
            .as_ref()
            .and_then(|details| details["headline"].as_str())
        {
            return Some(headline.to_string());
        }
        if let Some(reason) = delivery_blocker_reason(blocker) {
            return Some(reason);
        }
        if blocker
            .code
            .as_deref()
            .is_some_and(|code| code.starts_with("outcome.") || code == "review_form.incomplete")
        {
            return Some(blocker.message.clone());
        }
        let message = blocker
            .reason
            .as_deref()
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or(blocker.message.as_str());
        if !message.trim().is_empty() {
            return Some(match blocker.code.as_deref() {
                Some(code) => format!("{code}: {message}"),
                None => message.to_string(),
            });
        }
    }
    if let Some(gate) = gates.iter().find(|gate| gate_failed(&gate.state)) {
        return Some(format!(
            "deterministic gate `{}` reported `{}`; the candidate was not published",
            gate.id.as_deref().unwrap_or("unnamed"),
            gate.state
        ));
    }
    let candidate = run
        .candidate
        .as_ref()
        .map(|candidate| candidate.state.as_str());
    let publication = run
        .publication
        .as_ref()
        .map(|publication| publication.state.as_str());
    match run.state {
        State::Running
            if run.phase.as_deref()
                == Some(homeboy::agents::orchestration::LIVE_GATE_VERIFYING_PHASE) =>
        {
            Some(match run.progress.as_deref() {
                Some(progress) => format!(
                    "verifying: gates are still running ({progress}); watch them instead of recovering"
                ),
                None => "verifying: a live owner is running the candidate's gates; watch it instead of recovering"
                    .to_string(),
            })
        }
        State::Queued | State::Running | State::Blocked => None,
        State::Stale => Some(
            "the run owner stopped reporting progress; the durable record is stale".to_string(),
        ),
        State::CandidateRecoverable => Some(match candidate {
            Some("verification_pending") => {
                "the candidate was promoted but its gates have not verified it; it was not published"
                    .to_string()
            }
            Some(candidate) if candidate_gate_failed(candidate) => format!(
                "candidate promotion reported `{candidate}`; the candidate was not published"
            ),
            Some(candidate) => format!(
                "candidate is `{candidate}`; publication has not completed (publication: {})",
                publication.unwrap_or("not attempted")
            ),
            None => format!(
                "the Cook stopped before publishing (publication: {})",
                publication.unwrap_or("not attempted")
            ),
        }),
        // The agent ran and deliberately left the worktree unchanged: its
        // review summary is the outcome, not a missing diagnostic.
        _ if candidate == Some("no_changes") => Some(format!(
            "the agent finished without changing the worktree (candidate `no_changes`); its summary is the outcome: homeboy agent-task review {}",
            run.mission.as_ref().map_or(run.run.as_str(), |cook| cook.as_str())
        )),
        _ => Some(match run.phase.as_deref() {
            Some(phase) => format!("no failure diagnostic was recorded for `{}` during `{phase}`; inspect execution evidence", state_label(run.state)),
            None => format!("no failure diagnostic was recorded for `{}`; inspect execution evidence", state_label(run.state)),
        }),
    }
}

/// A Cook delivery blocker reads as the step that stopped delivery, then the
/// next legal action the blocker recorded.
fn delivery_blocker_reason(blocker: &ControlPlaneBlocker) -> Option<String> {
    let code =
        serde_json::from_value::<CookDeliveryBlockerCode>(Value::String(blocker.code.clone()?))
            .ok()?;
    let mut reason = format!("{}: {}", code.as_str(), blocker.message);
    if let Some(next) = blocker
        .reason
        .as_deref()
        .filter(|next| !next.trim().is_empty())
    {
        reason.push_str(&format!("; next: {next}"));
    }
    Some(reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_control_plane_contract::{ControlPlaneStateSummary, RunId};

    fn resource(state: ControlPlaneState) -> ControlPlaneRun {
        let mut run = ControlPlaneRun::new(RunId::new("agent-task-verdict").expect("run id"));
        run.state = state;
        run
    }

    #[test]
    fn incomplete_review_names_reason_and_full_override_for_read_surfaces() {
        let mut run = resource(ControlPlaneState::CandidateRecoverable);
        let command = "homeboy agent-task recover cook-incomplete --review-form @FILE";
        run.blocker = Some(ControlPlaneBlocker {
            code: Some("review_form.incomplete".into()),
            message: "The agent's review form declares the task incomplete: regression not covered"
                .into(),
            reason: Some(command.into()),
            details: None,
            state: None,
            retry: None,
            daemon: None,
            output: None,
        });
        let verdict = cook_verdict(&run);
        assert!(verdict.reason.unwrap().contains("regression not covered"));
        assert_eq!(verdict.next_action, command);
        // The planner's own step outranks the review-form remedy.
        run.recovery = Some(homeboy_control_plane_contract::ControlPlaneRecovery {
            run: RunId::new("agent-task-verdict").expect("run id"),
            cook_id: "cook-incomplete".into(),
            step: "regate".into(),
            candidate_ref: None,
            command: "homeboy agent-task recover cook-incomplete".into(),
        });
        assert_eq!(
            cook_verdict(&run).next_action,
            "homeboy agent-task recover cook-incomplete"
        );
    }

    #[test]
    fn verification_pending_candidate_explains_why_it_was_not_published() {
        let mut run = resource(ControlPlaneState::CandidateRecoverable);
        run.candidate = Some(ControlPlaneStateSummary {
            id: None,
            state: "verification_pending".to_string(),
        });
        let verdict = cook_verdict(&run);
        assert_eq!(verdict.state, "candidate_recoverable");
        assert_eq!(verdict.category().as_deref(), Some("candidate_recoverable"));
        assert!(verdict
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("not published")));
    }

    fn live_gate_driver_run(state: ControlPlaneState, phase: Option<&str>) -> ControlPlaneRun {
        let mut run = resource(state);
        run.mission = Some(homeboy_control_plane_contract::MissionId::new("cook-16058").unwrap());
        run.phase = phase.map(str::to_string);
        run.candidate = Some(ControlPlaneStateSummary {
            id: None,
            state: "verification_pending".to_string(),
        });
        run
    }

    /// #16058: a Cook whose gates a live driver is running reads as verifying
    /// and points at watching it, never at recover.
    #[test]
    fn live_gate_driver_verdict_reports_verifying_and_watch() {
        let verdict = cook_verdict(&live_gate_driver_run(
            ControlPlaneState::Running,
            Some(homeboy::agents::orchestration::LIVE_GATE_VERIFYING_PHASE),
        ));
        assert_eq!(verdict.state, "running");
        assert_eq!(verdict.category(), None);
        assert!(verdict
            .reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("verifying")));
        assert_eq!(
            verdict.next_action,
            "homeboy agent-task status cook-16058 --watch"
        );
        assert!(!verdict.next_action.contains("recover"));
    }

    /// #15017: a blocked finalization names its step, not a generic
    /// "publication: not attempted".
    #[test]
    fn blocked_finalization_names_the_step() {
        let mut run = resource(ControlPlaneState::CandidateRecoverable);
        run.blocker = Some(homeboy_control_plane_contract::ControlPlaneBlocker {
            details: None,
            code: Some("finalization".to_string()),
            message: "HEAD is behind or diverged from resolved base `main`".to_string(),
            state: None,
            reason: None,
            retry: None,
            daemon: None,
            output: None,
        });
        let verdict = cook_verdict(&run);
        assert_eq!(
            verdict.reason.as_deref(),
            Some("finalization: HEAD is behind or diverged from resolved base `main`")
        );
    }

    #[test]
    fn failed_gate_is_the_reason_and_the_category() {
        let mut run = resource(ControlPlaneState::CandidateRecoverable);
        run.candidate = Some(ControlPlaneStateSummary {
            id: None,
            state: "gate_failed".to_string(),
        });
        run.gates = vec![ControlPlaneStateSummary {
            id: Some("cargo-test".to_string()),
            state: "failed".to_string(),
        }];
        let verdict = cook_verdict(&run);
        assert_eq!(verdict.category().as_deref(), Some("gate_failure"));
        assert!(verdict
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("cargo-test")));
    }

    /// A published success stays uncategorized even when an earlier gate in
    /// its history failed.
    #[test]
    fn succeeded_cook_has_no_reason_or_category_despite_historical_gate_failure() {
        let mut run = resource(ControlPlaneState::Succeeded);
        run.gates.push(ControlPlaneStateSummary {
            id: Some("old-check".to_string()),
            state: "failed".to_string(),
        });
        let verdict = cook_verdict(&run);
        assert_eq!(verdict.state, "succeeded");
        assert!(verdict.category().is_none());
        assert!(verdict.reason.is_none());
        assert!(!verdict.is_stale());
    }

    #[test]
    fn agent_task_missing_diagnostics_is_explicit_and_applied_is_not_denied() {
        let verdict = cook_verdict(&resource(ControlPlaneState::Failed));
        assert!(verdict
            .reason
            .unwrap()
            .contains("no failure diagnostic was recorded"));
        // A no-change terminal names the agent's summary as its outcome.
        let mut run = resource(ControlPlaneState::PartialFailure);
        run.candidate = Some(ControlPlaneStateSummary {
            id: None,
            state: "no_changes".to_string(),
        });
        let reason = cook_verdict(&run).reason.unwrap();
        assert!(reason.contains("without changing the worktree"), "{reason}");
        assert!(reason.contains("homeboy agent-task review agent-task-verdict"));
        let mut run = resource(ControlPlaneState::CandidateRecoverable);
        run.candidate = Some(ControlPlaneStateSummary {
            id: None,
            state: "applied".to_string(),
        });
        let reason = cook_verdict(&run).reason.unwrap();
        assert!(reason.contains("candidate is `applied`; publication has not completed"));
        assert!(!reason.contains("was not applied"));
    }

    #[test]
    fn stale_verdict_keeps_the_stale_running_record_category() {
        let verdict = cook_verdict(&resource(ControlPlaneState::Stale));
        assert!(verdict.is_stale());
        assert_eq!(verdict.category().as_deref(), Some("stale_running_record"));
    }
}
