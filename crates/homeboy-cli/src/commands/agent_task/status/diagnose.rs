//! Diagnosis handler, actionable recovery guidance, and stable run/evidence refs.

use super::*;
use homeboy::agents::agent_task_gate::phases as gate_phase_spans;
use homeboy::core::error::posix_quote_arg;

// Optional observations must never hold recorded failure evidence hostage. A
// timed-out worker owns only read-only inputs and cannot mutate the run.
fn bounded_diagnostic_probe<T: Send + 'static>(
    timeout: std::time::Duration,
    probe: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = sender.send(probe());
    });
    receiver.recv_timeout(timeout).ok()
}

const DIAGNOSTIC_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn disconnected_gate_is_blocked_and_keeps_transport_guidance() {
        let mut value = json!({"state": "running", "summary": "old"});
        project_gate_failure(
            &mut value,
            Some(json!({
                "gate": "gate-1#1", "reason": "gate_environment_unavailable",
                "termination": "unavailable", "exit_code": 0,
                "error_code": "runner.lab_transport_failure",
                "message": "not_connected", "next_action": "homeboy runner connect homeboy-lab"
            })),
        );
        assert_eq!(value["state"], "blocked");
        assert_eq!(
            value["failure"]["next_action"],
            "homeboy runner connect homeboy-lab"
        );
        let summary = value["summary"].as_str().unwrap();
        assert!(summary.contains("runner.lab_transport_failure: not_connected"));
        assert!(!summary.contains("exit 0"));
    }

    #[test]
    fn probe_keeps_a_completed_result_and_abandons_a_stalled_one_within_budget() {
        assert_eq!(
            bounded_diagnostic_probe(DIAGNOSTIC_PROBE_TIMEOUT, || 42),
            Some(42)
        );
        let (release, stalled) = std::sync::mpsc::channel();
        let start = std::time::Instant::now();
        let result = bounded_diagnostic_probe(std::time::Duration::from_millis(20), move || {
            stalled.recv().unwrap();
        });
        assert!(result.is_none());
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        release.send(()).unwrap();
    }
}

pub(in crate::commands::agent_task) fn diagnose(args: DiagnoseArgs) -> CmdResult<Value> {
    if crate::commands::agent_task::cook_batch::is_workflow_instance(&args.run_id) {
        return crate::commands::agent_task::cook_batch::batch_rollup_from_store(
            &args.run_id,
            "diagnose",
        );
    }
    if let Some(admission) = super::unrecorded_admission_status(&args.run_id)? {
        return Ok((admission, 0));
    }
    let target = resolve_cook_reader_target(&args.run_id, false)?;
    let run_id = &target.run_id;
    // Classify from recorded evidence. The bounded placement probe below only
    // informs recovery guidance; it cannot rewrite the recorded failure.
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let durable_read = agent_task_lifecycle::exact_durable_local_read_in_store(&store, run_id)?;
    let record = durable_read.record;
    let cook_id = record.cook_id().unwrap_or(&args.run_id);
    let feedback =
        homeboy::agents::agent_task_feedback::CookFeedbackStore::from_current_data_root()?
            .status_value(cook_id)?;
    let cook_state = agent_task_lifecycle::CookRunState::of_in_store(&record, &store);
    let recovery_attempt = agent_task_service::recovery_step_projection(&store, &record);
    let local = homeboy::core::local_gate_admission::snapshot().unwrap_or_default();
    let admission_wait = homeboy::core::local_gate_admission::waiting_cook(
        &local,
        &[&args.run_id, &record.run_id, record.cook_id().unwrap_or("")],
    )
    .or_else(|| {
        recovery_attempt
            .as_ref()
            .filter(|step| step["state"] == "queued")
            .and_then(|step| step.get("blocker"))
            .cloned()
    })
    .or_else(|| agent_task_service::admission_queue_blocker(&record));
    let waiting_line = admission_wait
        .as_ref()
        .and_then(crate::commands::agent_task_summary::admission_wait_line);
    if cook_state.phase == agent_task_lifecycle::CookRunPhase::Continuing
        || cook_state.live_gate.is_some()
    {
        let (mut value, code) = diagnose_live_cook(&record)?;
        value["cook_feedback"] = feedback;
        if let Some(line) = waiting_line {
            value["summary"] = json!(line);
            value["admission_wait"] = json!(admission_wait);
        }
        super::attach_attempt_timings(&mut value, cook_id);
        attach_gate_hold_cause(&mut value, &record);
        return Ok((value, code));
    }
    let aggregate = durable_read.aggregate;
    let runner_diagnostic_probe = agent_task_lifecycle::runner_diagnostic_probe_recorded(&record);
    let admission = agent_task_service::queued_admission(&record);
    let queued_runner_ownership = admission
        .as_ref()
        .filter(|wait| !wait.live_driver && wait.liveness.is_reconcilable())
        .and_then(|wait| {
            queued_runner_ownership_diagnostic(&record, wait.liveness, &runner_diagnostic_probe)
        });
    let mut hydrated_evidence = Vec::new();
    let mut total_hydrated_evidence = 0;
    // The current promotion lifecycle denial is the active blocker. Older
    // controller failures remain in the diagnostic chain as causal history.
    let current_lifecycle_diagnostic = current_lifecycle_diagnostic(&record);
    let mut nested_reasons = current_lifecycle_diagnostic
        .clone()
        .into_iter()
        .chain(lab_staging_root_cause(&record))
        .chain(queued_runner_ownership.clone())
        .chain(persisted_cook_failure_diagnostic(&record))
        .collect::<Vec<_>>();
    let runner_cancellation = runner_cancellation_diagnostic(&record);
    let causal_phase = queued_runner_ownership
        .as_ref()
        .or(runner_cancellation.as_ref())
        .and_then(|diagnostic| diagnostic.data["causal_phase"].as_str())
        .map(str::to_string);
    nested_reasons.extend(runner_cancellation.clone());
    nested_reasons.extend(
        aggregate
            .as_ref()
            .map(aggregate_failure_diagnostics)
            .unwrap_or_default(),
    );
    let mut diagnostic_truncations = Vec::new();
    let mut diagnostic_budget = DiagnosticCollectionBudget::default();

    if let Some(aggregate) = aggregate.as_ref() {
        for outcome in &aggregate.outcomes {
            for evidence in &outcome.evidence_refs {
                total_hydrated_evidence += 1;
                let collected = nested_reasons.len();
                if let Some(truncation) = collect_hydrated_evidence_diagnostics(
                    &outcome.task_id,
                    evidence,
                    &mut nested_reasons,
                    &mut diagnostic_budget,
                ) {
                    diagnostic_truncations.push(truncation);
                }
                // A provider that succeeded describes its own completion under
                // `provider`. Neither that nor its raw stream is ever why the
                // Cook failed (#21283).
                if outcome.status == AgentTaskOutcomeStatus::Succeeded
                    && nested_reasons[collected..]
                        .iter()
                        .any(|diagnostic| diagnostic.class == "provider")
                {
                    let evidence = nested_reasons.split_off(collected);
                    nested_reasons.extend(evidence.into_iter().filter(|diagnostic| {
                        !matches!(
                            diagnostic.class.as_str(),
                            "provider" | "provider.process_stream"
                        )
                    }));
                }
                if args.full || hydrated_evidence.len() < OutputBudget::COLLECTION.max_items {
                    if let Some(summary) =
                        agent_task_service::hydrate_evidence_summary(&outcome.task_id, evidence)
                    {
                        hydrated_evidence.push(summary);
                    }
                }
            }
        }
    }

    // A controller/runner build skew can only survive as text behind a generic
    // continuation exit. Name it as the root cause (#18206).
    let build_skew =
        provenance_build_skew_root_cause(&record, &nested_reasons, &runner_diagnostic_probe);
    if let Some(diagnostic) = build_skew.clone() {
        nested_reasons.insert(0, diagnostic);
    }
    let cancellation = record.cook_continuation_cancellation();
    let gate_failure = recorded_gate_failure(&record);
    nested_reasons.extend(gate_failure.as_ref().map(gate_failure_diagnostic));
    let mut ranked_reasons = ranked_diagnostics(nested_reasons);
    let agent_verdict = agent_verdict_diagnostic(&record);
    let agent_next_action = agent_verdict
        .as_ref()
        .and(aggregate.as_ref())
        .and_then(agent_task_service::intentional_no_change_from_aggregate)
        .map(|declaration| declaration.next_action)
        .filter(|next_action| !next_action.trim().is_empty());
    ranked_reasons.splice(0..0, agent_verdict);
    // A `succeeded` execution whose declared gates never ran (or whose
    // requested publication never happened) is not a Cook success; that gap
    // is the root cause (#20062).
    // A controller job whose daemon generation is gone is why the run stopped
    // moving; nothing it recorded earlier outranks that.
    if let Some(orphaned) = cook_state.orphaned_owner.as_ref() {
        ranked_reasons.insert(
            0,
            CollectedDiagnostic {
                task_id: record.run_id.clone(),
                class: format!(
                    "agent_task.{}",
                    agent_task_service::ORPHANED_CONTROLLER_JOB_CODE
                ),
                message: orphaned.reason(),
                source: "cook_run_state".into(),
                data: serde_json::to_value(orphaned).unwrap_or(Value::Null),
            },
        );
    }
    if let Some(unsettled) = cook_state.unsettled_success {
        ranked_reasons.insert(
            0,
            CollectedDiagnostic {
                task_id: record.run_id.clone(),
                class: unsettled.class().into(),
                message: unsettled.describe(),
                source: "cook_run_state".into(),
                data: serde_json::to_value(unsettled).unwrap_or(Value::Null),
            },
        );
    }
    // Why a succeeded runner job left no aggregate explains the unsettled
    // result above, so it leads it (#20771).
    let runner_result_not_projected =
        runner_result_not_projected_diagnostic(&record, aggregate.is_some());
    if let Some(diagnostic) = runner_result_not_projected.clone() {
        ranked_reasons.insert(0, diagnostic);
    }
    // A failed regate may never have reached a gate. Its step job's failure
    // is newer evidence than the candidate's original gate output (#18657).
    if let Some(message) = recovery_attempt
        .as_ref()
        .filter(|step| step["state"] == "failed")
        .and_then(|step| step["failure"]["message"].as_str())
    {
        ranked_reasons.insert(
            0,
            CollectedDiagnostic {
                task_id: record.run_id.clone(),
                class: "agent_task.recovery_step_failed".into(),
                message: message.to_string(),
                source: "recovery_step".into(),
                data: recovery_attempt.clone().unwrap(),
            },
        );
    }
    // A live continuation owner that stopped making progress is the root
    // cause of a Cook that reads `running` (#19676).
    let continuation_stall = agent_task_lifecycle::cook_continuation_stall(&record);
    if let Some(stall) = &continuation_stall {
        ranked_reasons.insert(
            0,
            CollectedDiagnostic {
                task_id: record.run_id.clone(),
                class: "agent_task.cook_continuation_stalled".into(),
                message: stall.message.clone(),
                source: "cook_continuation".into(),
                data: serde_json::to_value(stall).unwrap_or(Value::Null),
            },
        );
    }
    // A queued run's current blocker is the admission queue it waits in;
    // it leads older failure history (#20094).
    if let Some(wait) = &admission_wait {
        ranked_reasons.insert(
            0,
            CollectedDiagnostic {
                task_id: record.run_id.clone(),
                class: "agent_task.admission_wait".into(),
                message: waiting_line
                    .clone()
                    .or_else(|| wait["message"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| "waiting for admission".into()),
                source: "admission".into(),
                data: wait.clone(),
            },
        );
    }
    if let Some(message) = cancellation {
        ranked_reasons.insert(
            0,
            CollectedDiagnostic {
                task_id: record.run_id.clone(),
                class: "agent_task.cook_continuation_cancelled".into(),
                message,
                source: "cook_continuation".into(),
                data: Value::Null,
            },
        );
    }
    // An attempt replaced by a successor run (a transport retry) is not where
    // the Cook stopped; name the run that carries it on (#20238).
    if let Some(successor) = agent_task_service::superseding_attempt_of_run(&record.run_id) {
        ranked_reasons.insert(
            0,
            CollectedDiagnostic {
                task_id: record.run_id.clone(),
                class: "agent_task.attempt_superseded".into(),
                message: format!("superseded by {successor}"),
                source: "cook_recipe".into(),
                data: json!({ "superseded_by": successor }),
            },
        );
    }
    // The canonical Cook verdict, read exactly as `agent-task status --exact`
    // reads it (#15885). The raw lifecycle record can still say `succeeded`
    // for a Cook whose candidate was never verified or published; diagnose
    // must report the state every other surface reports.
    // That projection plans the Cook's recovery; the recovery attachment
    // below reuses its plan (#20473).
    let (verdict, projected_recovery_plan, placement) =
        match homeboy::agents::orchestration::run_exact_with_recovery_plan_from_current_environment(
            run_id,
        ) {
            Ok((run, plan)) => (
                Some(crate::commands::cook_verdict::cook_verdict(&run)),
                plan,
                run.placement,
            ),
            Err(_) => (None, None, None),
        };
    let record_state = serde_json::to_value(record.state()).unwrap_or(Value::Null);
    let state = verdict
        .as_ref()
        .map(|verdict| json!(verdict.state))
        .unwrap_or_else(|| record_state.clone());
    let state_label = state.as_str().unwrap_or("unknown").to_string();
    // `diagnose` is the printed recovery verb for a failed run (#14679): a
    // human-readable summary must exist whenever it runs, and it must say
    // whether a root cause was actually found rather than leaving `succeeded`
    // with an empty summary ambiguous between "nothing wrong" and "nothing
    // reported". A Cook stopped short of publication without a recorded
    // failure is explained by its verdict, not reported as "no root cause".
    let verdict_reason = verdict.as_ref().and_then(|verdict| verdict.reason.clone());
    let primary_diagnostic = ranked_reasons.first();
    let (diagnosis_outcome, summary) = match (primary_diagnostic, verdict_reason) {
        // An `internal.unexpected` root cause is a classification diagnose
        // could not make; report it as such rather than as identified (#19593).
        (Some(diagnostic), _) if diagnostic.class == UNCLASSIFIED_ROOT_CAUSE => (
            "root_cause_unclassified",
            format!("{}: {}", diagnostic.class, diagnostic.message),
        ),
        (Some(diagnostic), _)
            if diagnostic.class == "runner.lab_unavailable"
                && ![&diagnostic.data, &diagnostic.data["details"]]
                    .into_iter()
                    .any(|details| {
                        (serde_json::from_value::<homeboy::core::lab_offload::LabRefusingCheck>(
                            details["refused_by"].clone(),
                        )
                        .is_ok()
                            && details["refusal_reason"]
                                .as_str()
                                .is_some_and(|reason| !reason.trim().is_empty()))
                            || details["readiness_reasons"]
                                .as_array()
                                .is_some_and(|reasons| {
                                    reasons.iter().any(|reason| {
                                        reason
                                            .as_str()
                                            .is_some_and(|reason| !reason.trim().is_empty())
                                    })
                                })
                    }) =>
        {
            (
                "root_cause_unknown",
                format!(
                    "{}: {}; the refusing check and its reason were not recorded",
                    diagnostic.class, diagnostic.message
                ),
            )
        }
        (Some(diagnostic), _) => (
            "root_cause_identified",
            format!("{}: {}", diagnostic.class, diagnostic.message),
        ),
        (None, reason) if state_label == "running" => (
            "cook_in_flight",
            format!(
                "Run {} is in progress (state: {state_label}){}",
                record.run_id,
                reason
                    .map(|reason| format!(": {reason}"))
                    .unwrap_or_default()
            ),
        ),
        (None, Some(reason)) => ("cook_state_explained", format!("{state_label}: {reason}")),
        (None, None) => (
            "no_root_cause_found",
            format!(
                "no root cause diagnostic was found for run {} (state: {state_label})",
                record.run_id
            ),
        ),
    };
    let declared_legal = primary_diagnostic.and_then(declared_legal_set);
    let root_cause = primary_diagnostic
        .filter(|_| diagnosis_outcome != "root_cause_unknown")
        .cloned()
        .map(|item| collected_diagnostic_value_with_details(item, args.full));
    let diagnostic_chain = ranked_reasons
        .into_iter()
        .take(FAILURE_REASON_LIMIT)
        .map(|item| collected_diagnostic_value_with_details(item, args.full))
        .collect::<Vec<_>>();

    let missing_artifacts = aggregate
        .as_ref()
        .map(missing_artifact_summaries)
        .unwrap_or_default();
    let mut causal_chain = aggregate
        .as_ref()
        .map(causal_chain_from_aggregate)
        .unwrap_or_default();
    if causal_chain.is_empty() {
        if let Some(diagnostic) = runner_result_not_projected.as_ref() {
            causal_chain.push(json!({
                "task_id": diagnostic.task_id,
                "surface": "runner",
                "phase": "runner_result_projection",
                "status": record.state(),
                "failure_classification": "runner_result_not_projected",
                "projection_failure": diagnostic.data["runner_result_projection"]["reason"],
            }));
        } else if let Some(diagnostic) = queued_runner_ownership
            .as_ref()
            .or(runner_cancellation.as_ref())
        {
            causal_chain.push(json!({
                "task_id": diagnostic.task_id,
                "surface": "runner",
                "phase": diagnostic.data["causal_phase"],
                "status": record.state(),
                "failure_classification": "runner_cancellation",
            }));
        }
    }
    let replay_record = record.clone();
    let retry_probe = bounded_diagnostic_probe(DIAGNOSTIC_PROBE_TIMEOUT, move || {
        retry_replay_action(&replay_record)
    });
    let replay_probe_timed_out = retry_probe.is_none();
    let mut retry = retry_probe.unwrap_or_else(|| {
        RetryReplayAction::unavailable(
            json!({ "runner_id": record.runner_id() }),
            "probe_timed_out: replay workspace admission",
        )
    });
    let decision = agent_task_service::cook_recovery_placement_decision(&record);
    let runner_id = decision
        .as_ref()
        .and_then(|decision| decision.runner.as_ref())
        .map(|runner| runner.runner_id.as_str())
        .or_else(|| record.runner_id());
    let lab_cook = record.cook_id().is_some()
        && decision.as_ref().is_some_and(|decision| {
            decision.selected == homeboy_lab_contract::EffectiveExecutionPlacement::Lab
        });
    let runner_readiness = runner_id
        .filter(|_| lab_cook)
        .map(diagnose_runner_readiness);
    if retry.action.is_some()
        && retry.owner["runner_id"].as_str() == runner_id
        && runner_readiness
            .as_ref()
            .is_some_and(|readiness| readiness["connected"] != true)
    {
        retry = RetryReplayAction::unavailable(
            retry.owner,
            "runner connection is not confirmed; check runner status before retrying",
        );
    }
    let lab_snapshot_failure = lab_snapshot_recovery_projection(&record, &retry);
    let next_commands = if gate_failure.is_some() {
        Vec::new() // The shared classification table below owns gate actions.
    } else {
        diagnose_next_commands(
            &record,
            retry.action.as_ref(),
            retry.continuation.as_ref(),
            current_lifecycle_diagnostic.is_some(),
            queued_runner_ownership.is_some(),
        )
    };
    let next_commands = if let Some(skew) = build_skew.as_ref() {
        provenance_build_skew_next_commands(&record, skew)
    } else if lab_staging_root_cause(&record).is_some() {
        vec![format!(
            "homeboy agent-task retry {}",
            posix_quote_arg(record.cook_id().unwrap_or(run_id))
        )]
    } else {
        next_commands
    };

    let mut value = json!({
        "schema": "homeboy/agent-task-diagnose/v1",
        "failure": null,
        "run_id": record.run_id.clone(),
        "state": state,
        "record_state": record_state,
        "cook_feedback": feedback,
        "summary": summary,
        "diagnosis_outcome": diagnosis_outcome,
        "cook_verdict": verdict,
        "root_cause": root_cause,
        "diagnostic_chain": diagnostic_chain,
        "causal_chain": causal_chain,
        "missing_artifacts": missing_artifacts.clone(),
        "hydrated_evidence": hydrated_evidence,
        "hydrated_evidence_total": total_hydrated_evidence,
        "diagnostic_collection": diagnostic_collection_projection(&diagnostic_truncations),
        "causal_phase": causal_phase,
        "runner_diagnostic_probe": runner_diagnostic_probe,
        "probe_timed_out": (replay_probe_timed_out.then_some("replay_workspace_admission").into_iter().collect::<Vec<_>>()),
        "continuation_admission": Value::Null,
        "retry_replay": retry.projection(),
        "recovery_placement": {
            "original_decision": decision,
            "resolved_runner": runner_id,
            "runner_readiness": runner_readiness,
            "controller_resource_state": lab_cook.then(diagnose_controller_resources),
            "implicit_local_fallback": if lab_cook { Some(false) } else { None },
        },
        "lab_snapshot_failure": lab_snapshot_failure,
        "next_commands": next_commands,
    });
    if cook_state.is_provisional() {
        attach_live_cook_observation(&mut value, &record);
        if value["phase"].is_null() {
            value["phase"] = record
                .runner_phase()
                .phase
                .as_ref()
                .map(|phase| json!(phase))
                .unwrap_or_else(|| value["live_phase"]["phase"].clone());
        }
        value["elapsed_seconds"] = json!(agent_task_service::cook_elapsed_seconds(
            &record,
            chrono::Utc::now(),
        ));
    }
    if let Some(stall) = continuation_stall {
        value["continuation_stall"] = json!(stall);
    }
    crate::commands::agent_task::cook_summary::attach(
        &mut value,
        Some(homeboy::agents::agent_task_service::cook_summary(&record)),
    );
    // A Cook whose task was resolved outside it names the evidence (#20209).
    if let Some(outcome @ agent_task_lifecycle::CookTerminalOutcome::ResolvedExternally { .. }) =
        record.terminal_outcome()
    {
        value["terminal_outcome"] = json!(outcome);
    }
    attach_gate_cleanup_warnings(&mut value, &record);
    attach_dependency_hydration_steps(&mut value, &record);
    super::super::candidate_location::attach_candidate_location(&mut value, &record);
    let mut gate_phases = Vec::new();
    if let Ok(Some(promotion)) =
        agent_task_service::recorded_promotion_report(record.cook_delivery())
    {
        gate_phases = gate_phase_spans::recorded_gate_phases(&promotion);
        if !gate_phases.is_empty() {
            value["gate_phases"] = json!(gate_phases);
        }
    }
    // Opt-in self-review evidence for this run's candidate (#19588).
    if let Some(review) = record.self_review() {
        value["self_review"] = json!(review);
    }
    if let Some(projection) = lab_transport_failure_projection(&record, run_id) {
        value["lab_transport_failure"] = projection;
    }
    attach_durable_read_availability(&mut value, &durable_read.unavailable_sources);
    if cook_state.is_provisional() {
        attach_live_cook_observation(&mut value, &record);
    } else {
        attach_cook_completion(&mut value, &record);
    }
    attach_lab_admission_wait(&mut value, &record, admission.as_ref());
    attach_local_dispatch_wait(&mut value, &record);
    attach_pre_provider_wait(&mut value, &record);
    if let Some(selection) = target.selection {
        value["candidate_selection"] = json!(selection);
    }
    if !args.full {
        attach_collection_budget(
            &mut value,
            "hydrated_evidence",
            &format!(
                "homeboy agent-task diagnose {} --full",
                posix_quote_arg(run_id)
            ),
            &format!(
                "homeboy agent-task diagnose {} --full --output <path>",
                posix_quote_arg(run_id)
            ),
        );
    }
    // Retained gate evidence explains the failure; the planner owns what to do.
    let plannable = agent_task_service::load_recipe_for_attempt(run_id, Some(&record))
        .ok()
        .flatten()
        .is_some()
        || (agent_task_lifecycle::is_unmaterialized_cook_admission(&record)
            && !persisted_cook_failure_diagnostic(&record)
                .is_some_and(|cause| cause.class == "runner.capacity_busy"));
    let recovery_plan = plannable
        .then(|| match projected_recovery_plan {
            Some(plan) => plan.ok(),
            // A live admission is not projected as a Cook; plan it here.
            None => agent_task_service::plan_cook_recovery_recorded(run_id, &[&record]).ok(),
        })
        .flatten();
    let recovery_prefix = agent_task_service::cook_recovery_command_prefix_for_record(&record);
    attach_failed_gates(&mut value, &record, gate_failure.as_ref());
    if let Some(failure) = gate_failure {
        project_gate_failure(&mut value, Some(failure));
        summarize_failed_gates(&mut value, &record);
        if let Some(plan) = recovery_plan {
            attach_gate_recovery_action(&mut value, &record, &plan, &recovery_prefix);
            value["recovery_step"] = json!(plan.step);
        }
    } else if let Some(plan) = recovery_plan {
        let actions = cook_diagnose_recovery_actions(
            &plan,
            &recovery_prefix,
            runner_id.filter(|_| lab_cook),
            &retry,
        );
        value["next_commands"] = json!(actions
            .iter()
            .map(|action| &action.command)
            .collect::<Vec<_>>());
        value["recovery_step"] = json!(plan.step);
        value["next_action_basis"] = json!(DIAGNOSE_ACTION_BASIS_DIAGNOSIS);
        attach_actionable_metadata(
            &mut value,
            CommandActionableMetadata {
                run: Some(diagnose_run_ref(&record, runner_id)),
                next_actions: actions,
                ..Default::default()
            },
        );
    } else {
        attach_diagnose_actionable(
            &mut value,
            &record,
            aggregate.as_ref(),
            &missing_artifacts,
            runner_id,
            retry.action.as_ref(),
            retry.continuation.as_ref(),
            runner_cancellation.is_some(),
            queued_runner_ownership.is_some(),
            current_lifecycle_diagnostic.is_some(),
        );
    }
    if let Some(next_action) =
        agent_next_action.filter(|_| value["gate_environment_repair"].is_null())
    {
        value["next_action"] = json!({ "description": next_action });
        value["next_action_basis"] = json!(DIAGNOSE_ACTION_BASIS_DIAGNOSIS);
    }
    if let Some(command) = runner_result_not_projected
        .as_ref()
        .and_then(|diagnostic| diagnostic.data["next_action"].as_str())
    {
        lead_with_runner_job_logs(&mut value, command);
    }
    if let Some(legal) = declared_legal
        .as_ref()
        .filter(|_| value["gate_environment_repair"].is_null())
    {
        enforce_declared_legal_set(&mut value, legal, &recovery_prefix, run_id);
    }
    if let Some(step) = recovery_attempt {
        if step["state"] == "failed" && value["gate_environment_repair"].is_null() {
            value["summary"] = json!(format!(
                "Recovery step {} failed: {}",
                step["step"].as_str().unwrap_or("recovery"),
                step["failure"]["message"]
                    .as_str()
                    .unwrap_or("unknown failure")
            ));
            value["blocker"] = step["failure"].clone();
            value["failure"] = step["failure"].clone();
            let attempt = json!({ "recovery_step": step });
            if let Some(command) =
                crate::commands::agent_task_summary::failed_recovery_step_next_command(&attempt)
            {
                value["next_action"] = json!({
                    "command": command,
                    "description": "the failed recovery step's own next command",
                });
                value["next_commands"] = json!([command]);
                attach_actionable_metadata(
                    &mut value,
                    CommandActionableMetadata {
                        run: Some(diagnose_run_ref(&record, runner_id)),
                        next_actions: vec![CommandNextAction::new(
                            "the failed recovery step's own next command",
                            command,
                        )],
                        ..Default::default()
                    },
                );
            }
        } else if let Some(message) = step["blocker"]["message"].as_str() {
            // Queued in daemon admission: the step has not started (#20178).
            value["summary"] = json!(format!(
                "Recovery step {} {message}",
                step["step"].as_str().unwrap_or("recovery"),
            ));
            value["blocker"] = step["blocker"].clone();
        } else if step["state"] == "in_flight" {
            // The live step is newer than the source attempt's verdict.
            value["summary"] = json!(format!(
                "Recovery step {} in flight{}",
                step["step"].as_str().unwrap_or("recovery"),
                step["progress"]["latest"]
                    .as_str()
                    .map(|line| format!(": {line}"))
                    .unwrap_or_default()
            ));
        }
        // Keep the planner's `recovery_step` vocabulary separate from the
        // actual admitted execution and its recorded outcome.
        value["recovery_attempt"] = step;
    }
    preserve_controller_owner_placement_with_prefix(&mut value, run_id, &recovery_prefix);
    value["placement"] = json!(placement);
    attach_verify_ci(&mut value, run_id);
    if let Some(line) = waiting_line {
        value["summary"] = json!(line);
        value["admission_wait"] = json!(admission_wait);
    }
    // Whatever owns the summary, name where the gates spent their time.
    if let (Some(summary), Some(slowest)) = (
        value["summary"].as_str(),
        gate_phase_spans::slowest_recorded_gate_phase_text(&gate_phases),
    ) {
        let (headline, rest) = summary.split_once('\n').unwrap_or((summary, ""));
        let rest = if rest.is_empty() {
            String::new()
        } else {
            format!("\n{rest}")
        };
        value["summary"] = json!(format!("{headline} (slowest gate phase: {slowest}){rest}"));
    }
    if value["failure"].is_null() {
        summarize_pre_execution_dependency_setup(&mut value, &record);
    }
    attach_steers(&mut value, &record);
    super::attach_attempt_timings(&mut value, cook_id);
    attach_gate_hold_cause(&mut value, &record);
    drop_self_diagnosis(&mut value, &[&args.run_id, &record.run_id, cook_id]);
    Ok((value, 0))
}

/// Plans shared with other surfaces send an operator to `diagnose` when a Cook
/// has no recovery step. That is this command: name the status record instead.
fn drop_self_diagnosis(value: &mut Value, ids: &[&str]) {
    fn point_at_status(value: &mut Value, ids: &[&str]) {
        match value {
            Value::String(text) => {
                for id in ids.iter().map(|id| posix_quote_arg(id)) {
                    *text = text.replace(
                        &format!("agent-task diagnose {id}"),
                        &format!("agent-task status {id}"),
                    );
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| point_at_status(item, ids)),
            Value::Object(fields) => fields
                .values_mut()
                .for_each(|field| point_at_status(field, ids)),
            _ => {}
        }
    }
    let actions = format!("/{ACTIONABLE_METADATA_KEY}/next_actions");
    for pointer in [
        "/next_action",
        "/next_commands",
        "/recovery_step",
        "/cook_verdict/next_action",
        &actions,
    ] {
        if let Some(field) = value.pointer_mut(pointer) {
            point_at_status(field, ids);
        }
    }
}

fn diagnose_live_cook(record: &AgentTaskRunRecord) -> CmdResult<Value> {
    let run = homeboy::agents::orchestration::run_exact_from_current_environment(&record.run_id)?;
    let id = posix_quote_arg(&record.run_id);
    let watch = format!("homeboy agent-task status {id} --watch");
    let mut commands = vec![watch.clone()];
    if run
        .owner
        .as_ref()
        .is_some_and(|owner| owner.kind == "cook_continuation" && owner.id != "null")
    {
        commands.push(format!("homeboy agent-task recover {id} --cancel-step"));
    }
    let mut value = json!({
        "schema": "homeboy/agent-task-diagnose/v1",
        "run_id": record.run_id,
        "state": run.state,
        "phase": run.phase,
        "owner": run.owner,
        "placement": run.placement,
        "summary": run.progress.as_deref().unwrap_or("Cook is still in flight"),
        "diagnosis_outcome": "cook_in_flight",
        "next_action": {"command": watch, "description": "Watch the current Cook attempt"},
        "next_commands": commands,
    });
    attach_live_cook_observation(&mut value, record);
    attach_lab_admission_wait(&mut value, record, None);
    super::super::candidate_location::attach_candidate_location(&mut value, record);
    super::super::cook_summary::attach(
        &mut value,
        Some(homeboy::agents::agent_task_service::cook_summary(record)),
    );
    attach_steers(&mut value, record);
    Ok((value, 0))
}

fn attach_gate_hold_cause(value: &mut Value, record: &AgentTaskRunRecord) {
    let Some(wait) =
        agent_task_lifecycle::cook_live_phase(record).and_then(|phase| phase.admission_wait)
    else {
        return;
    };
    if let Some(message) = wait.over_budget(chrono::Utc::now()) {
        value["summary"] = json!(message);
        value["diagnosis_outcome"] = json!("root_cause_identified");
        value["root_cause"] = json!({
            "class": "gate_admission_over_budget",
            "message": message,
            "data": wait,
        });
    }
}

fn attach_steers(value: &mut Value, record: &AgentTaskRunRecord) {
    super::super::feedback::attach_steers(value, record.cook_id().unwrap_or(&record.run_id));
}

const UNCLASSIFIED_ROOT_CAUSE: &str = "internal.unexpected";

/// The legal recovery set a Cook policy failure declared for its own state.
pub(super) struct DeclaredLegalSet {
    state: Option<String>,
    reason: Option<String>,
    actions: Vec<(String, String)>,
}

/// Read the legal-action set the root cause's Cook pass declared, if any. The
/// Cook owns which recovery actions are legal for its state; diagnose never
/// offers an action outside that set.
pub(super) fn declared_legal_set(root: &CollectedDiagnostic) -> Option<DeclaredLegalSet> {
    let details = root.data.pointer("/failure/details")?;
    let actions = details
        .get("legal_actions")?
        .as_array()?
        .iter()
        .filter_map(|action| {
            Some((
                action["action"].as_str()?.to_string(),
                action["command"].as_str()?.to_string(),
            ))
        })
        .collect::<Vec<_>>();
    (!actions.is_empty()).then(|| DeclaredLegalSet {
        state: details["reason_code"].as_str().map(str::to_string),
        reason: details["recovery_reason"].as_str().map(str::to_string),
        actions,
    })
}

/// Restrict diagnose's next actions to the Cook's declared legal set. When
/// that set has no forward action, name the dead end and point to the escape
/// hatches (adopt the candidate, or retire the Cook) instead of `recover`.
pub(super) fn enforce_declared_legal_set(
    value: &mut Value,
    legal: &DeclaredLegalSet,
    prefix: &str,
    run_id: &str,
) {
    let pointer = format!("/{ACTIONABLE_METADATA_KEY}/next_actions");
    let current: Vec<CommandNextAction> = value
        .pointer(&pointer)
        .cloned()
        .and_then(|actions| serde_json::from_value(actions).ok())
        .unwrap_or_default();
    let is_forward = |name: &str| !matches!(name, "status" | "diagnose");
    let forward = legal
        .actions
        .iter()
        .filter(|(name, _)| is_forward(name))
        .collect::<Vec<_>>();
    let mut actions = current
        .into_iter()
        .filter(|action| {
            legal
                .actions
                .iter()
                .any(|(_, command)| *command == action.command)
        })
        .collect::<Vec<_>>();
    if forward.is_empty() {
        let state = legal.state.as_deref().unwrap_or("this Cook state");
        let reason = format!(
            "no legal forward recovery action for `{state}` (legal: {}); `recover` cannot advance it",
            legal
                .actions
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        value["recovery_dead_end"] = json!({
            "state": legal.state,
            "reason": reason,
            "declared_reason": legal.reason,
            "legal_actions": legal.actions.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            "escape_hatches": ["adopt", "retire"],
        });
        value["recovery_step"] = json!(CookRecoveryStep::None {
            reason: reason.clone()
        });
        actions = vec![
            CommandNextAction::new(
                format!("{reason}; adopt the candidate into a clean worktree and publish it outside this Cook"),
                format!(
                    "{} --into <clean-worktree>",
                    agent_task_service::cook_recovery_command_with_prefix(
                        prefix,
                        &["candidate", "checkout", run_id]
                    )
                ),
            ),
            CommandNextAction::new(
                "retire this Cook",
                agent_task_service::cook_recovery_command_with_prefix(prefix, &["cancel", run_id]),
            ),
        ];
    } else if !actions.iter().any(|action| {
        forward
            .iter()
            .any(|(_, command)| *command == action.command)
    }) {
        actions.extend(forward.iter().map(|(name, command)| {
            CommandNextAction::new(
                format!("{name}: legal recovery action for this Cook state"),
                command.clone(),
            )
        }));
    }
    value["next_commands"] = json!(actions
        .iter()
        .map(|action| action.command.as_str())
        .collect::<Vec<_>>());
    value[ACTIONABLE_METADATA_KEY]["next_actions"] = json!(actions);
}

/// The retained runner job log holds the unprojected result; reading it comes
/// before any runner repair, which cannot recover the result.
fn lead_with_runner_job_logs(value: &mut Value, command: &str) {
    let pointer = format!("/{ACTIONABLE_METADATA_KEY}/next_actions");
    let mut actions: Vec<CommandNextAction> = value
        .pointer(&pointer)
        .cloned()
        .and_then(|actions| serde_json::from_value(actions).ok())
        .unwrap_or_default();
    actions.retain(|action| action.command != command && !action.command.contains("runner doctor"));
    // For a replayable Cook, recover is the action; the log command remains
    // available to inspect the evidence without modifying the run.
    let replay = value["recovery_step"]["kind"] == "replay_runner_result";
    actions.insert(
        if replay && !actions.is_empty() { 1 } else { 0 },
        CommandNextAction::new("inspect the retained runner result", command)
            .with_kind(CommandNextActionKind::Show),
    );
    value["next_commands"] = json!(actions
        .iter()
        .map(|action| action.command.as_str())
        .collect::<Vec<_>>());
    value[ACTIONABLE_METADATA_KEY]["next_actions"] = json!(actions);
}

/// A `--verify-ci` Cook's CI receipt is part of its diagnosis. While CI is
/// pending the receipt's own next actions are the legal ones: watching while
/// the driver polls, `recover` once the driver stopped waiting.
fn attach_verify_ci(value: &mut Value, run_id: &str) {
    let Ok(Some(ci)) = agent_task_service::cook_ci_status(run_id) else {
        return;
    };
    let ci = super::ci_receipt_status(ci);
    if ci["status"] == agent_task_service::AWAITING_CI_PHASE {
        value["summary"] = json!(format!(
            "awaiting_ci: {}",
            ci["reason"].as_str().unwrap_or("")
        ));
        value["diagnosis_outcome"] = json!("cook_state_explained");
        value["next_commands"] = ci["next_actions"].clone();
        value["next_action_basis"] = json!(DIAGNOSE_ACTION_BASIS_DIAGNOSIS);
        value
            .as_object_mut()
            .map(|object| object.remove("recovery_step"));
        if let Some(actions) = value
            .pointer_mut(&format!("/{ACTIONABLE_METADATA_KEY}/next_actions"))
            .and_then(Value::as_array_mut)
        {
            actions.clear();
        }
    }
    value["verify_ci"] = ci;
}

fn diagnose_runner_readiness(runner_id: &str) -> Value {
    use homeboy::runner::runners::{runner_admission_snapshot, RunnerAdmissionReadiness};
    let runner_id = runner_id.to_owned();
    let deadline = std::time::Instant::now() + DIAGNOSTIC_PROBE_TIMEOUT;
    bounded_diagnostic_probe(
        DIAGNOSTIC_PROBE_TIMEOUT,
        move || match runner_admission_snapshot(
            &runner_id,
            Some(deadline),
            RunnerAdmissionReadiness::Configured,
        ) {
            Ok(snapshot) => json!({
                "state": snapshot.summary.readiness_state.as_deref().unwrap_or("unobserved"),
                "connected": snapshot.summary.connected,
                "accepting_jobs": snapshot.summary.accepting_jobs,
                "reasons": snapshot.summary.reasons,
            }),
            Err(_) => json!({ "state": "unobserved" }),
        },
    )
    .unwrap_or_else(|| json!({ "state": "probe_timed_out" }))
}

fn diagnose_controller_resources() -> Value {
    bounded_diagnostic_probe(DIAGNOSTIC_PROBE_TIMEOUT, || {
        match crate::commands::resources::run_preflight() {
            Ok((resources, _)) => json!({
                "state": resources.recommendation,
                "load": resources.load,
            }),
            Err(_) => json!({ "state": "unobserved" }),
        }
    })
    .unwrap_or_else(|| json!({ "state": "probe_timed_out" }))
}

/// Status and diagnose use the same retained report and recovery plan.
/// `recovery_plan` is the Cook's plan the status projection already built.
pub(super) fn attach_gate_failure(
    value: &mut Value,
    record: &AgentTaskRunRecord,
    recovery_plan: Option<&agent_task_service::CookRecoveryPlan>,
) {
    let failure = recorded_gate_failure(record);
    let has_failure = failure.is_some();
    project_gate_failure(value, failure);
    if let Some(plan) = recovery_plan.filter(|_| has_failure) {
        let prefix = agent_task_service::cook_recovery_command_prefix_for_record(record);
        attach_gate_recovery_action(value, record, plan, &prefix);
    }
}

/// What the run recorded about its red gates and its dependency installs
/// (#19838): each failed or inherited-failure gate's exit code, bounded output
/// tail and artifact handle, and the Lab dependency hydration steps from the
/// run's hydration stage receipt and visible Lab gate setup evidence.
pub(in crate::commands::agent_task) fn attach_recorded_gate_and_hydration_evidence(
    value: &mut Value,
    record: &AgentTaskRunRecord,
) {
    let failures = recorded_gate_failure_summaries(record);
    if !failures.is_empty() {
        value["gate_failures"] = json!(failures);
    }
    attach_dependency_hydration_steps(value, record);
    if let Some(setup) = super::dependency_failure::project_pre_execution(record) {
        value["dependency_setup"] = setup;
    }
}

/// List admission verdicts without duplicating gate output or log evidence.
fn summarize_pre_execution_dependency_setup(value: &mut Value, record: &AgentTaskRunRecord) {
    let Some(setup) = super::dependency_failure::project_pre_execution(record) else {
        return;
    };
    let mut lines = value["summary"]
        .as_str()
        .map(|summary| vec![summary.to_string()])
        .unwrap_or_default();
    lines.push(setup["message"].as_str().unwrap_or_default().to_string());
    lines.extend(crate::commands::agent_task_summary::gate_output_lines(
        &json!({
            "output_tail": setup["stderr_tail"],
            "artifact": setup["artifact"],
        }),
    ));
    value["summary"] = json!(lines.join("\n"));
    value["dependency_setup"] = setup;
}

/// Diagnose's `gates`: each failed gate once, rejecting gate first, and the
/// only place its full command appears (#20480). `failure` and the prose
/// fields name the gate by its label.
fn attach_failed_gates(value: &mut Value, record: &AgentTaskRunRecord, failure: Option<&Value>) {
    let mut gates = failure.into_iter().cloned().collect::<Vec<_>>();
    gates.extend(
        recorded_gate_failure_summaries(record)
            .into_iter()
            .filter(|gate| failure.is_none_or(|failure| failure["gate"] != gate["gate"])),
    );
    if !gates.is_empty() {
        value["gates"] = json!(gates);
    }
}

/// The human diagnosis of a gate failure: one headline per failed gate,
/// followed by the bounded output and its full log retrieval command.
/// Full gate commands stay in `gates` (#20480).
fn summarize_failed_gates(value: &mut Value, record: &AgentTaskRunRecord) {
    if let Some(failure) = value["failure"].as_object_mut() {
        failure.remove("command");
    }
    let reason = value["failure"]["reason"]
        .as_str()
        .unwrap_or("gate_failed")
        .replace('_', " ");
    let mut lines = vec![format!(
        "Cook {}: {} ({reason})",
        record.cook_id().unwrap_or(&record.run_id),
        value["state"].as_str().unwrap_or("unknown"),
    )];
    for (index, gate) in value["gates"].as_array().into_iter().flatten().enumerate() {
        let dependency = (index == 0)
            .then(|| value["failure"]["dependency_setup"]["message"].as_str())
            .flatten();
        let transport = gate["error_code"]
            .as_str()
            .map(|code| format!("{code}: {}", gate["message"].as_str().unwrap_or("")));
        let cause = dependency
            .map(str::to_owned)
            .or(transport)
            .or_else(|| gate["error_line"].as_str().map(str::to_owned))
            .or_else(|| gate["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| gate["reason"].as_str().unwrap_or("failed").to_string());
        let exit = gate["exit_code"]
            .as_i64()
            .map(|code| format!("  exit {code}"))
            .unwrap_or_default();
        lines.push(format!(
            "  {}{exit}  {cause}",
            gate["gate"].as_str().unwrap_or("gate")
        ));
        lines.extend(crate::commands::agent_task_summary::gate_output_lines(gate));
    }
    value["summary"] = json!(lines.join("\n"));
}

/// The Lab dependency installs recorded for the run and its visible gates.
fn attach_dependency_hydration_steps(value: &mut Value, record: &AgentTaskRunRecord) {
    let mut steps = homeboy::runner::recorded_lab_hydration_steps(&record.run_id)
        .unwrap_or_default()
        .into_iter()
        .map(|step| {
            let mut value = json!({
                "provider": step.provider_id,
                "command": step.command.join(" "),
                "package_root": step.package_root,
                "exit_code": step.exit_code,
            });
            if let Some(cache) = step.cache {
                value["cache"] = json!(cache);
            }
            value
        })
        .collect::<Vec<_>>();
    if let Ok(Some(report)) =
        agent_task_service::recorded_promotion_report_typed(record.cook_delivery())
    {
        for gate in report.deterministic_gates {
            if gate.lab_receipt.is_none()
                || gate.visibility
                    != homeboy::agents::agent_task_gate::AgentTaskGateVisibility::Visible
            {
                continue;
            }
            steps.extend(gate.setup.into_iter().map(|step| {
                let mut value = json!({
                    "gate": gate.id,
                    "provider": step.provider_id,
                    "command": step.command.join(" "),
                    "package_root": step.package_root,
                    "exit_code": step.exit_code,
                });
                if let Some(cache) = step.output_cache {
                    value["cache"] = json!(cache);
                }
                value
            }));
        }
    }
    if !steps.is_empty() {
        value["dependency_hydration_steps"] = homeboy::core::redaction::redact_json(&json!(steps));
    }
}

fn recorded_gate_failure_summaries(record: &AgentTaskRunRecord) -> Vec<Value> {
    agent_task_service::recorded_promotion_report(record.cook_delivery())
        .ok()
        .flatten()
        .map(|report| agent_task_service::gate_failure_summaries(&report))
        .unwrap_or_default()
}

/// The retained gate failure, read under the Cook's mission cancellation fence.
fn recorded_gate_failure(record: &AgentTaskRunRecord) -> Option<Value> {
    // Keep the gate evidence, but do not project it as the current stop reason.
    if record.cook_continuation_cancellation().is_some() {
        return None;
    }
    let report = agent_task_service::recorded_promotion_report(record.cook_delivery())
        .ok()
        .flatten()?;
    let fence = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
        .ok()
        .and_then(|store| agent_task_lifecycle::cook_cancellation_fence(&store, record));
    let mut failure = agent_task_service::gate_failure_projection(&report, fence.as_ref())?;
    if failure["termination"] != "cancelled" {
        let (_, gate) = agent_task_service::first_rejecting_gate(&report)?;
        if let Some(setup) = super::dependency_failure::project(gate) {
            failure["error_code"] = json!("dependency_step_failed");
            failure["message"] = setup["message"].clone();
            failure["exit_code"] = setup["exit_code"].clone();
            failure["output_tail"] = setup["stderr_tail"].clone();
            failure["dependency_setup"] = setup;
        }
    }
    Some(failure)
}

pub(super) fn project_gate_failure(value: &mut Value, failure: Option<Value>) {
    value["failure"] = failure.clone().unwrap_or(Value::Null);
    let Some(failure) = failure else { return };
    if failure["error_code"] == "runner.lab_transport_failure" {
        value["state"] = json!("blocked");
        value["blocker"] = json!({
            "code": failure["error_code"],
            "message": failure["message"],
        });
    }
    if value.get("summary").is_some() {
        let failed_tests = failure["failed_tests"]
            .as_array()
            .map(|ids| ids.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .filter(|ids| !ids.is_empty())
            .map(|ids| format!("; failed tests: {}", ids.join(", ")))
            .unwrap_or_default();
        let stderr = failure
            .pointer("/dependency_setup/stderr_tail")
            .and_then(Value::as_str)
            .filter(|tail| !tail.is_empty())
            .map(|tail| format!("\nStderr tail:\n{tail}"))
            .unwrap_or_default();
        value["summary"] = json!(format!(
            "gate {}: {}{failed_tests}; artifact: {}{stderr}",
            failure["gate"].as_str().unwrap_or("unknown"),
            failure["error_code"]
                .as_str()
                .map(|code| format!(
                    "{code}: {}",
                    failure["message"].as_str().unwrap_or("runner unavailable")
                ))
                .unwrap_or_else(|| {
                    let termination = failure["termination"].as_str().unwrap_or("unavailable");
                    let mut reason = failure["message"].as_str().map_or_else(
                        || termination.to_string(),
                        |message| {
                            format!(
                                "{}: {message}",
                                if termination == "completed" {
                                    "failed"
                                } else {
                                    termination
                                }
                            )
                        },
                    );
                    if let Some(code) = failure["exit_code"].as_i64() {
                        reason.push_str(&format!(" (exit {code})"));
                    }
                    reason
                }),
            failure["artifact"].as_str().unwrap_or("unavailable")
        ));
    }
}

fn attach_gate_recovery_action(
    value: &mut Value,
    record: &AgentTaskRunRecord,
    plan: &agent_task_service::CookRecoveryPlan,
    prefix: &str,
) {
    if let CookRecoveryStep::RepairGateEnvironment { reason, .. } = &plan.step {
        let action = plan.step.next_action(prefix, &plan.cook_id);
        value["gate_environment_repair"] = json!({
            "description": action.label,
            "after_repair": action.command,
        });
        value["next_action"] = json!({"description": action.label});
        value["next_commands"] = json!([]);
        value["blocker_summary"] = json!(reason);
        value["next_action_basis"] = json!(DIAGNOSE_ACTION_BASIS_DIAGNOSIS);
        return;
    }
    let candidate_regate = matches!(
        plan.step,
        CookRecoveryStep::Repair | CookRecoveryStep::Regate
    );
    let id = if candidate_regate {
        &plan.cook_id
    } else {
        &plan.run_id
    };
    let mut action = cook_diagnose_next_action(&plan.step, prefix, id);
    if let Some(command) = (record.run_id == plan.run_id)
        .then(|| agent_task_service::timed_out_regate_command(&plan.step, record, id))
        .flatten()
    {
        action.command = command;
    }
    let mut commands = Vec::new();
    if plan.step == CookRecoveryStep::Regate {
        if let Some(connect) = value["failure"]["next_action"].as_str() {
            commands.push(connect.to_string());
        }
    }
    commands.push(action.command);
    action.command = commands.join(" && ");
    value["next_action"] = json!({"command": action.command, "description": action.label});
    if value["blocker"].is_object() {
        value["blocker"]["reason"] = json!(action.command);
    }
    if candidate_regate {
        let (regate, external) = CookRecoveryStep::candidate_regate_actions(&plan.cook_id);
        if regate.is_some() {
            commands.push(external);
        }
    }
    value["next_commands"] = json!(commands);
    value["next_action_basis"] = json!(DIAGNOSE_ACTION_BASIS_DIAGNOSIS);
    attach_actionable_metadata(
        value,
        CommandActionableMetadata {
            next_actions: vec![action],
            ..Default::default()
        },
    );
}

pub(super) fn cook_diagnose_recovery_actions(
    plan: &agent_task_service::CookRecoveryPlan,
    prefix: &str,
    lab_runner: Option<&str>,
    retry: &RetryReplayAction,
) -> Vec<CommandNextAction> {
    let mut actions = Vec::new();
    if let Some(runner) = lab_runner.filter(|_| {
        plan.step
            == CookRecoveryStep::Retry {
                replaces_checkpoint: false,
            }
    }) {
        if retry.owner["runner_id"].as_str() == Some(runner) {
            actions.extend(retry.action.clone());
        }
        if actions.is_empty() {
            actions.extend(lost_runner_actions(Some(runner)));
        }
    }
    let id = match plan.step {
        CookRecoveryStep::Reverify | CookRecoveryStep::RepairTarget => &plan.run_id,
        _ => &plan.cook_id,
    };
    actions.extend(
        plan.step
            .next_actions(prefix, id)
            .into_iter()
            .map(command_next_action),
    );
    actions
}

/// Use the shared recovery renderer for the Cook's default next step.
pub(super) fn cook_diagnose_next_action(
    step: &CookRecoveryStep,
    prefix: &str,
    id: &str,
) -> CommandNextAction {
    command_next_action(step.next_action(prefix, id))
}

fn command_next_action(
    next: homeboy::agents::agent_task_service::CookRecoveryNextAction,
) -> CommandNextAction {
    let action = CommandNextAction::new(next.label, next.command);
    if next.show {
        return action.with_kind(CommandNextActionKind::Show);
    }
    action
}

/// These fields are deliberately separate from secondary compact tables. They
/// survive the byte-budget trim and give both JSON and human renderers the same
/// terminal causal answer and exactly one immediately executable action.
pub(super) fn attach_cook_completion(value: &mut Value, record: &AgentTaskRunRecord) {
    let Ok(Some(recipe)) =
        agent_task_service::load_recipe_for_attempt(&record.run_id, Some(record))
    else {
        return;
    };
    let selected_candidate = record
        .cook_id()
        .and_then(|cook_id| agent_task_service::select_cook_candidate(cook_id).ok())
        .and_then(|selection| serde_json::to_value(selection).ok());
    let finalization_requested = recipe.finalization["no_finalize"] != true;
    if let Some(completion) = agent_task_service::cook_completion(
        selected_candidate.as_ref(),
        finalization_requested,
        // `cook_completion` resolves this receipt from the selected candidate
        // whenever selection exists. This fallback only serves pre-index reports.
        agent_task_service::recorded_finalization_receipt(record.cook_delivery()),
        Some(&record.run_id),
    ) {
        let mut completion = serde_json::to_value(completion).expect("completion serializes");
        // This legacy top-level field remains for existing consumers, but its
        // candidate fact belongs to the Cook rather than this queried attempt.
        completion["scope"] = json!("cook");
        completion["context"] = json!("selected_cook_candidate");
        value["cook_completion"] = completion;
    }
    // The completion projection answers whether a PR exists; it does not carry
    // the PR's identity. Project that beside it so `status` can answer "is there
    // a PR, and where" without a second command (#12571).
    if let Some(pr_url) = record
        .cook_delivery()
        .delivery()
        .as_ref()
        .and_then(CookDelivery::pr_url)
    {
        value["pr_url"] = Value::String(pr_url.to_string());
    }
}

/// Versioned semantic boundary between one queried lifecycle attempt and the
/// Cook-wide candidate that can survive later empty or cancelled retries.
/// Legacy top-level fields intentionally retain their historical projection.
/// Basis marker for `next_actions`: the diagnosis mapped a typed failure
/// classification (or a concrete missing-artifact set) to specific commands.
pub(super) const DIAGNOSE_ACTION_BASIS_DIAGNOSIS: &str = "diagnosis";
/// Basis marker for `next_actions`: nothing in the diagnosis was specific
/// enough to act on, so the generic recovery set is emitted as an explicit
/// fallback rather than as the only behavior.
pub(super) const DIAGNOSE_ACTION_BASIS_FALLBACK: &str = "generic_fallback";
/// Basis marker for a recoverable canonical candidate that takes precedence
/// over a later failed provider attempt.
pub(super) const DIAGNOSE_ACTION_BASIS_CANDIDATE: &str = "canonical_candidate";

/// One failed task and how its executor classified the failure. This is the
/// typed input to the classification→action table: it is read from durable
/// outcome state, never from provider prose, so an emitted action can always be
/// substantiated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DiagnosedFailure {
    pub(super) task_id: String,
    pub(super) classification: AgentTaskFailureClassification,
    pub(super) phase: Option<String>,
    pub(super) provider_budget_consumed: bool,
}

/// Collect the distinct failure classifications a run actually recorded, first
/// implicated task wins. Successful and no-op outcomes are never a failure
/// signal even if a stale classification survived on them.
pub(super) fn diagnosed_failures(aggregate: &AgentTaskAggregate) -> Vec<DiagnosedFailure> {
    let mut failures: Vec<DiagnosedFailure> = Vec::new();
    for outcome in &aggregate.outcomes {
        if matches!(
            outcome.status,
            AgentTaskOutcomeStatus::Succeeded | AgentTaskOutcomeStatus::NoOp
        ) {
            continue;
        }
        let Some(classification) = outcome.failure_classification else {
            continue;
        };
        if failures
            .iter()
            .any(|failure| failure.classification == classification)
        {
            continue;
        }
        failures.push(DiagnosedFailure {
            task_id: outcome.task_id.clone(),
            classification,
            phase: outcome
                .outputs
                .get("phase")
                .and_then(Value::as_str)
                .map(str::to_string),
            provider_budget_consumed: outcome.metadata["provider_budget_consumed"] == true,
        });
    }
    failures
}

pub(super) fn attach_diagnose_actionable(
    value: &mut Value,
    record: &AgentTaskRunRecord,
    aggregate: Option<&AgentTaskAggregate>,
    missing_artifacts: &[Value],
    runner_id: Option<&str>,
    retry_action: Option<&CommandNextAction>,
    continuation_action: Option<&CommandNextAction>,
    runner_cancellation: bool,
    queued_runner_ownership: bool,
    current_lifecycle_denial: bool,
) {
    let run_id = record.run_id.as_str();
    if let Some(cause) = persisted_cook_failure_diagnostic(record)
        .filter(|cause| cause.class == "runner.capacity_busy")
    {
        let runner = cause.data["runner_id"].as_str();
        let command = runner
            .map(|runner| format!("homeboy runner status {} --full", posix_quote_arg(runner)))
            .unwrap_or_else(|| "homeboy runner list".to_string());
        value["next_action_basis"] = json!(DIAGNOSE_ACTION_BASIS_DIAGNOSIS);
        attach_actionable_metadata(
            value,
            CommandActionableMetadata {
                run: Some(diagnose_run_ref(record, runner)),
                next_actions: vec![CommandNextAction::new(
                    format!(
                        "wait until {} then inspect Lab capacity",
                        cause.data["retry_at"]
                            .as_str()
                            .unwrap_or("the next admission check")
                    ),
                    command,
                )
                .with_kind(CommandNextActionKind::Show)],
                ..Default::default()
            },
        );
        return;
    }
    if let Some(action) = lab_transport_repair_action(record) {
        if let Value::Object(map) = value {
            map.insert(
                "next_action_basis".to_string(),
                Value::String(DIAGNOSE_ACTION_BASIS_DIAGNOSIS.to_string()),
            );
        }
        attach_actionable_metadata(
            value,
            CommandActionableMetadata {
                run: Some(diagnose_run_ref(record, runner_id)),
                refs: CommandResultRefs {
                    agent_tasks: vec![agent_task_ref(run_id)],
                    ..Default::default()
                },
                next_actions: vec![action],
                ..Default::default()
            },
        );
        return;
    }
    let recoverable = homeboy::agents::agent_task_lifecycle::CookRunState::of(record).recoverable;
    let failures = aggregate
        .map(|aggregate| diagnosed_failures(aggregate))
        .unwrap_or_default();
    let (next_actions, basis) = if current_lifecycle_denial {
        (
            current_lifecycle_next_actions(record),
            DIAGNOSE_ACTION_BASIS_DIAGNOSIS,
        )
    } else if let Some(continuation) = continuation_action {
        (vec![continuation.clone()], DIAGNOSE_ACTION_BASIS_CANDIDATE)
    } else if recoverable {
        (
            vec![CommandNextAction::new(
                "review the canonical candidate",
                format!("homeboy agent-task review {}", posix_quote_arg(run_id)),
            )
            .with_kind(CommandNextActionKind::Show)],
            DIAGNOSE_ACTION_BASIS_CANDIDATE,
        )
    } else {
        diagnose_next_actions(
            run_id,
            &failures,
            missing_artifacts,
            runner_id,
            retry_action,
            runner_cancellation,
            queued_runner_ownership,
        )
    };
    if let Value::Object(map) = value {
        map.insert(
            "next_action_basis".to_string(),
            Value::String(basis.to_string()),
        );
    }
    let metadata = CommandActionableMetadata {
        run: Some(diagnose_run_ref(record, runner_id)),
        refs: CommandResultRefs {
            agent_tasks: vec![agent_task_ref(run_id)],
            ..Default::default()
        },
        next_actions,
        artifacts: aggregate.map(diagnose_artifact_refs).unwrap_or_default(),
        evidence: aggregate.map(diagnose_evidence_refs).unwrap_or_default(),
    };
    attach_actionable_metadata(value, metadata);
}

/// Derive the recovery commands for this exact failure. Returns the generic set
/// ONLY when neither a classification nor a missing-artifact set produced a
/// specific step, and labels which of the two happened.
pub(super) fn diagnose_next_actions(
    run_id: &str,
    failures: &[DiagnosedFailure],
    missing_artifacts: &[Value],
    runner_id: Option<&str>,
    retry_action: Option<&CommandNextAction>,
    runner_cancellation: bool,
    queued_runner_ownership: bool,
) -> (Vec<CommandNextAction>, &'static str) {
    let mut actions: Vec<CommandNextAction> = Vec::new();
    for failure in failures {
        for action in classification_next_actions(run_id, failure, runner_id, retry_action) {
            push_unique_next_action(&mut actions, action);
        }
    }
    for action in missing_artifact_next_actions(run_id, missing_artifacts) {
        push_unique_next_action(&mut actions, action);
    }
    if runner_cancellation {
        for action in runner_cancellation_next_actions(run_id, runner_id, retry_action) {
            push_unique_next_action(&mut actions, action);
        }
    }
    if queued_runner_ownership {
        push_unique_next_action(
            &mut actions,
            CommandNextAction::new(
                "inspect the queued runner-owned execution",
                format!(
                    "homeboy --runner {} agent-task status {}",
                    posix_quote_arg(runner_id.unwrap_or("<runner>")),
                    posix_quote_arg(run_id)
                ),
            )
            .with_kind(CommandNextActionKind::Show),
        );
    }
    if actions.is_empty() {
        return (
            generic_diagnose_next_actions(run_id, retry_action),
            DIAGNOSE_ACTION_BASIS_FALLBACK,
        );
    }
    (actions, DIAGNOSE_ACTION_BASIS_DIAGNOSIS)
}

/// A pre-provider runner cancellation is not an unclassified provider failure.
/// Inspect the owning runner first; retry is included only when the persisted
/// replay admission already proved it safe.
pub(super) fn runner_cancellation_next_actions(
    run_id: &str,
    runner_id: Option<&str>,
    retry_action: Option<&CommandNextAction>,
) -> Vec<CommandNextAction> {
    let run = posix_quote_arg(run_id);
    let mut actions = vec![CommandNextAction::new(
        "show the durable runner cancellation evidence",
        format!("homeboy agent-task status {run}"),
    )
    .with_kind(CommandNextActionKind::Show)];
    actions.extend(lost_runner_actions(runner_id));
    actions.extend(retry_action.cloned());
    actions
}

pub(super) fn push_unique_next_action(
    actions: &mut Vec<CommandNextAction>,
    action: CommandNextAction,
) {
    if actions
        .iter()
        .any(|existing| existing.command == action.command)
    {
        return;
    }
    actions.push(action);
}

/// The classification→action table. Each arm answers "what do I run next for
/// THIS kind of failure?" with commands that exist in the CLI surface and are
/// scoped to the run and task the diagnosis implicates.
pub(super) fn classification_next_actions(
    run_id: &str,
    failure: &DiagnosedFailure,
    runner_id: Option<&str>,
    retry_action: Option<&CommandNextAction>,
) -> Vec<CommandNextAction> {
    let run = posix_quote_arg(run_id);
    let task = posix_quote_arg(&failure.task_id);
    let failure_evidence = CommandNextAction::new(
        format!("show failure evidence for {}", failure.task_id),
        format!("homeboy runs evidence {run} --task {task} --failure-only"),
    )
    .with_kind(CommandNextActionKind::Show);
    let retry = retry_action.cloned();
    let review = CommandNextAction::new(
        "review the candidate this attempt left behind",
        format!("homeboy agent-task review {run}"),
    )
    .with_kind(CommandNextActionKind::Show);
    let list_providers = CommandNextAction::new(
        "list registered providers",
        "homeboy agent-task providers".to_string(),
    )
    .with_kind(CommandNextActionKind::Show);

    if failure.phase.as_deref() == Some("controller_admission") {
        let mut actions = vec![failure_evidence];
        actions.push(
            CommandNextAction::new(
                "show the controller admission record and runtime pin",
                format!("homeboy agent-task status {run}"),
            )
            .with_kind(CommandNextActionKind::Show),
        );
        return actions;
    }

    if failure.phase.as_deref() == Some("interrupted_owner") {
        let budget_label = if failure.provider_budget_consumed {
            "provider budget was consumed and in-flight work may be duplicated"
        } else {
            "provider budget was not consumed"
        };
        let mut actions = vec![
            failure_evidence,
            CommandNextAction::new(
                format!(
                    "show the interrupted-owner stop reason and candidate harvest evidence; {budget_label}"
                ),
                format!("homeboy agent-task status {run}"),
            )
            .with_kind(CommandNextActionKind::Show),
        ];
        if let Some(retry) = retry {
            actions.push(
                CommandNextAction::new(
                    format!("retry this Cook; {budget_label}"),
                    retry.command.clone(),
                )
                .with_kind(CommandNextActionKind::Repair),
            );
        }
        return actions;
    }

    match failure.classification {
        // The provider itself errored or was not resolvable: prove which
        // provider was asked for, and whether it is registered and ready.
        AgentTaskFailureClassification::Provider => {
            let mut actions = vec![failure_evidence, list_providers];
            actions.extend(provider_readiness_actions(runner_id));
            actions.extend(retry);
            actions
        }
        // Documented as safe to retry with bounded backoff: lead with the retry.
        AgentTaskFailureClassification::Transient => {
            retry.into_iter().chain([failure_evidence]).collect()
        }
        // A wall-clock timeout can still have left a complete candidate patch,
        // so review comes before spending another attempt.
        AgentTaskFailureClassification::Timeout
        | AgentTaskFailureClassification::ProviderTimeoutNoProgress
        | AgentTaskFailureClassification::ProviderTimeoutToolCallInFlight => {
            let mut actions = vec![failure_evidence, review];
            actions.extend(retry);
            actions
        }
        // A silent hang: the durable record is likely still `running` and the
        // owning runner is the thing to interrogate.
        AgentTaskFailureClassification::Stalled => {
            let mut actions = vec![CommandNextAction::new(
                "reconcile the stalled run against authoritative state",
                format!("homeboy agent-task reconcile {run} --dry-run"),
            )
            .with_kind(CommandNextActionKind::Repair)];
            actions.extend(lost_runner_actions(runner_id));
            actions.push(failure_evidence);
            actions.extend(retry);
            actions
        }
        // Throttled: the evidence carries the retry-after hint, and another
        // registered provider may be able to take the work now.
        AgentTaskFailureClassification::RateLimited => {
            let mut actions = vec![
                failure_evidence,
                CommandNextAction::new(
                    "list registered providers to rotate to",
                    "homeboy agent-task providers".to_string(),
                )
                .with_kind(CommandNextActionKind::Show),
            ];
            actions.extend(retry);
            actions
        }
        // This account cannot satisfy another request until its quota, billing,
        // or credentials are repaired. Show alternative providers rather than
        // offering a same-provider retry.
        AgentTaskFailureClassification::ProviderAccountBlocked
        | AgentTaskFailureClassification::ProviderQuotaExhausted
        | AgentTaskFailureClassification::ProviderBillingBlocked
        | AgentTaskFailureClassification::ProviderCredentialsExhausted
        | AgentTaskFailureClassification::ProviderRequestRejected => vec![
            failure_evidence,
            CommandNextAction::new(
                "list registered providers to rotate to",
                "homeboy agent-task providers".to_string(),
            )
            .with_kind(CommandNextActionKind::Show),
        ],
        // Policy refused this request. Retrying an identical request is denied
        // identically, so no retry action is emitted.
        AgentTaskFailureClassification::PolicyDenied => vec![
            failure_evidence,
            CommandNextAction::new(
                "show the full run record including the policy that denied it",
                format!("homeboy agent-task status {run}"),
            )
            .with_kind(CommandNextActionKind::Show),
        ],
        // A required capability/tool was not resolvable: the readiness chain is
        // the repair, not another attempt.
        AgentTaskFailureClassification::CapabilityMissing => {
            let mut actions = vec![
                failure_evidence,
                CommandNextAction::new(
                    "show provider declarations",
                    "homeboy agent-task providers --full".to_string(),
                )
                .with_kind(CommandNextActionKind::Show),
            ];
            actions.extend(provider_readiness_actions(runner_id));
            actions
        }
        // Capacity admission records its scoped cleanup plan in the failure
        // evidence. Do not offer a retry until an operator has inspected it.
        AgentTaskFailureClassification::Capacity => vec![failure_evidence],
        // The request the provider received was malformed. The failure
        // evidence shows the rejected input; a retry would resend it.
        AgentTaskFailureClassification::InvalidInput => vec![failure_evidence],
        // The work ran and failed (gate/verify failure, harvest failure,
        // required typed artifacts missing): show what the failing step
        // recorded and what it produced before deciding to retry.
        AgentTaskFailureClassification::ExecutionFailed => {
            let mut actions = vec![
                failure_evidence,
                review,
                CommandNextAction::new(
                    "list the artifacts the run produced",
                    format!("homeboy runs artifacts {run} --full"),
                )
                .with_kind(CommandNextActionKind::Artifacts),
            ];
            actions.extend(retry);
            actions
        }
        // Deliberately unmapped: an unclassified failure has no substantiable
        // specific step, so the caller gets the explicit generic fallback.
        AgentTaskFailureClassification::Unknown => Vec::new(),
    }
}

/// Provider/runner readiness chain for the runner that owns the run. Emitted
/// only when a runner id is known, because `agent-task doctor` requires one.
pub(super) fn provider_readiness_actions(runner_id: Option<&str>) -> Vec<CommandNextAction> {
    let Some(runner_id) = runner_id else {
        return Vec::new();
    };
    let runner = posix_quote_arg(runner_id);
    vec![
        CommandNextAction::new(
            format!("check provider and runner readiness on {runner_id}"),
            format!("homeboy agent-task doctor --runner {runner}"),
        )
        .with_kind(CommandNextActionKind::Show),
        CommandNextAction::new(
            format!("repair provider and runner readiness on {runner_id}"),
            format!("homeboy agent-task doctor --runner {runner} --repair"),
        )
        .with_kind(CommandNextActionKind::Repair),
    ]
}

/// Runner session inspection and repair for a run whose runner went quiet.
pub(super) fn lost_runner_actions(runner_id: Option<&str>) -> Vec<CommandNextAction> {
    let Some(runner_id) = runner_id else {
        return Vec::new();
    };
    let runner = posix_quote_arg(runner_id);
    vec![
        CommandNextAction::new(
            format!("show runner session state for {runner_id}"),
            format!("homeboy runner status {runner}"),
        )
        .with_kind(CommandNextActionKind::Show),
        CommandNextAction::new(
            format!("diagnose and repair runner {runner_id}"),
            format!("homeboy runner doctor {runner} --scope lab-offload --repair"),
        )
        .with_kind(CommandNextActionKind::Repair),
    ]
}

/// Actions for the specific artifacts a task declared and did not produce.
pub(super) fn missing_artifact_next_actions(
    run_id: &str,
    missing_artifacts: &[Value],
) -> Vec<CommandNextAction> {
    if missing_artifacts.is_empty() {
        return Vec::new();
    }
    let run = posix_quote_arg(run_id);
    let mut actions = vec![CommandNextAction::new(
        "list the artifacts the run actually produced",
        format!("homeboy runs artifacts {run} --full"),
    )
    .with_kind(CommandNextActionKind::Artifacts)];
    for entry in missing_artifacts.iter().take(COMPACT_REF_LIMIT) {
        let Some(task_id) = entry.get("task_id").and_then(Value::as_str) else {
            continue;
        };
        let names = entry
            .get("missing")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        if names.is_empty() {
            continue;
        }
        let task = posix_quote_arg(task_id);
        actions.push(
            CommandNextAction::new(
                format!("show failure evidence for {task_id} (missing {names})"),
                format!("homeboy runs evidence {run} --task {task} --failure-only"),
            )
            .with_kind(CommandNextActionKind::Show),
        );
    }
    actions
}

/// The pre-existing static set, retained as the explicit fallback for a failure
/// the diagnosis could not classify.
pub(super) fn generic_diagnose_next_actions(
    run_id: &str,
    retry_action: Option<&CommandNextAction>,
) -> Vec<CommandNextAction> {
    let run = posix_quote_arg(run_id);
    let mut actions = vec![
        CommandNextAction::new(
            "show the full run record",
            format!("homeboy agent-task status {run}"),
        )
        .with_kind(CommandNextActionKind::Show),
        CommandNextAction::new(
            "list the artifacts the run produced",
            format!("homeboy runs artifacts {run}"),
        )
        .with_kind(CommandNextActionKind::Artifacts),
        CommandNextAction::new("review run", format!("homeboy agent-task review {run}"))
            .with_kind(CommandNextActionKind::Show),
    ];
    actions.extend(retry_action.cloned());
    actions
}

/// Read-only handoff commands remain legal for every persisted promotion, gate,
/// or finalization denial. A retry of an earlier provider attempt is not current
/// recovery guidance after a later lifecycle denial.
pub(super) fn current_lifecycle_next_actions(
    record: &AgentTaskRunRecord,
) -> Vec<CommandNextAction> {
    let run_id = &record.run_id;
    let run = posix_quote_arg(run_id);
    let mut actions = vec![
        CommandNextAction::new(
            "show the current promotion, gate, or finalization denial",
            format!("homeboy agent-task status {run}"),
        )
        .with_kind(CommandNextActionKind::Show),
        CommandNextAction::new(
            "review the promoted candidate and its gate proof",
            format!("homeboy agent-task review {run}"),
        )
        .with_kind(CommandNextActionKind::Show),
    ];
    let Some(cook_id) = record.cook_id() else {
        return actions;
    };
    let Some(status) = current_lifecycle_status(record) else {
        return actions;
    };
    let Some(recovery) =
        agent_task_service::cook_failure_context(cook_id, Some(run_id), status.as_str())
    else {
        return actions;
    };
    for action in recovery.next_actions {
        if action.action == "status" || action.action == "diagnose" {
            continue;
        }
        push_unique_next_action(
            &mut actions,
            CommandNextAction::new(
                format!("{} through the Cook recovery handoff", action.action),
                action.command,
            )
            .with_kind(CommandNextActionKind::Repair),
        );
    }
    actions
}

pub(super) fn diagnose_run_ref(
    record: &AgentTaskRunRecord,
    runner_id: Option<&str>,
) -> CommandRunRef {
    let run = posix_quote_arg(&record.run_id);
    CommandRunRef {
        id: record.run_id.clone(),
        kind: "agent_task".to_string(),
        source: "homeboy-agent-task-lifecycle".to_string(),
        location: Some(
            runner_id
                .map(|runner_id| format!("runner:{runner_id}"))
                .unwrap_or_else(|| "local".to_string()),
        ),
        started_at: Some(record.submitted_at.clone()),
        updated_at: record.updated_at.clone(),
        finished_at: None,
        status_command: format!("homeboy agent-task status {run}"),
        watch_command: format!("homeboy agent-task status {run} --watch"),
    }
}

pub(super) fn diagnose_artifact_refs(aggregate: &AgentTaskAggregate) -> Vec<CommandArtifactRef> {
    aggregate
        .outcomes
        .iter()
        .flat_map(|outcome| outcome.artifacts.iter())
        .take(COMPACT_REF_LIMIT)
        .map(|artifact| CommandArtifactRef {
            id: artifact.id.clone(),
            kind: artifact.kind.clone(),
            uri: artifact
                .url
                .clone()
                .or_else(|| artifact.path.clone())
                .unwrap_or_default(),
            semantic_key: artifact.semantic_key.clone(),
        })
        .collect()
}

pub(super) fn diagnose_evidence_refs(aggregate: &AgentTaskAggregate) -> Vec<CommandArtifactRef> {
    aggregate
        .outcomes
        .iter()
        .flat_map(|outcome| {
            outcome
                .evidence_refs
                .iter()
                .map(move |evidence| (outcome.task_id.as_str(), evidence))
        })
        .take(COMPACT_REF_LIMIT)
        .map(|(task_id, evidence)| CommandArtifactRef {
            id: format!("{task_id}:{}", evidence.kind),
            kind: evidence.kind.clone(),
            uri: evidence.uri.clone(),
            semantic_key: None,
        })
        .collect()
}

pub(super) struct RetryReplayAction {
    pub(super) owner: Value,
    pub(super) readiness: &'static str,
    pub(super) reason: Option<String>,
    pub(super) admission: Value,
    pub(super) action: Option<CommandNextAction>,
    pub(super) continuation: Option<CommandNextAction>,
}

impl RetryReplayAction {
    pub(super) fn unavailable(owner: Value, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            owner,
            readiness: "unavailable",
            admission: json!({ "admitted": false, "reason": reason }),
            reason: Some(reason),
            action: None,
            continuation: None,
        }
    }

    pub(super) fn projection(&self) -> Value {
        json!({
            "owner": self.owner,
            "readiness": self.readiness,
            "reason": self.reason,
            "admission": self.admission,
            "action": self.action.as_ref().and_then(|action| action.action.clone()),
        })
    }
}

/// Render retry only from the durable owner and replay contract. The command and
/// typed action share this one admission decision, so a human hint cannot claim
/// a retry exists when route materialization will reject it.
pub(super) fn retry_replay_action(record: &AgentTaskRunRecord) -> RetryReplayAction {
    // Candidate readers may be observing an older substantive attempt. Retry
    // eligibility and the advertised action must describe the mutation target.
    if let Ok(latest) = agent_task_service::resolve_retry_run_id(&record.run_id) {
        if latest != record.run_id {
            if let Ok(store) = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment() {
                if let Ok(latest_record) = store.read_record_bounded(&latest) {
                    return retry_replay_action(&latest_record);
                }
            }
        }
    }
    let decision = agent_task_service::cook_recovery_placement_decision(record);
    let decision_lab_runner = decision
        .as_ref()
        .filter(|decision| {
            decision.selected == homeboy_lab_contract::EffectiveExecutionPlacement::Lab
        })
        .and_then(|decision| decision.runner.as_ref())
        .map(|runner| runner.runner_id.as_str());
    let runner_id = decision_lab_runner
        .or_else(|| record.runner_id())
        .filter(|id| !id.trim().is_empty());
    let cook_owned = record.cook_id().is_some();
    let local_owner = match runner_id {
        Some(runner_id) => json!({ "placement": "runner", "runner_id": runner_id }),
        // Even when policy allows an override, replay is not that override.
        None if decision.as_ref().is_some_and(|decision| {
            decision.selected == homeboy_lab_contract::EffectiveExecutionPlacement::Lab
                || lab_required(decision)
        }) =>
        {
            json!({ "placement": "lab" })
        }
        None => json!({ "placement": "local" }),
    };
    let plan = match agent_task_lifecycle::load_plan(&record.run_id) {
        Ok(plan) => plan,
        Err(error) => {
            return RetryReplayAction::unavailable(
                local_owner,
                format!("persisted replay plan is unavailable: {}", error.message),
            );
        }
    };
    let has_generic_lab_replay = plan.metadata.get("generic_lab_command_replay").is_some();
    // Cook-owned retries stay on the controller lifecycle. Lab routing makes
    // the same Cook-first decision before it considers generic replay.
    if record.cook_id().is_some() && has_generic_lab_replay {
        return RetryReplayAction::unavailable(
            local_owner,
            "Cook-owned generic Lab replay must continue through the controller Cook lifecycle",
        );
    }
    let generic_lab_replay = has_generic_lab_replay;
    if !generic_lab_replay && local_owner["placement"] == "local" {
        if let Some(policy) = homeboy::core::placement_policy::local_denial() {
            return RetryReplayAction::unavailable(
                local_owner,
                format!("local execution is denied by {}", policy.label()),
            );
        }
    }
    let admission = if generic_lab_replay {
        // Status advertises the exact persisted generic replay, rather than a
        // Cook-derived retry plan that may no longer carry its workspace proof.
        crate::commands::infra::route::validate_generic_lab_command_replay_workspace(&plan)
            .and_then(|()| {
                agent_task_service::retry_admission_with_preflight(&record.run_id, |_| Ok(()))
            })
    } else {
        agent_task_service::retry_admission(&record.run_id)
    };
    if let Err(error) = admission {
        return RetryReplayAction::unavailable(
            local_owner,
            format!("retry admission is unavailable: {}", error.message),
        );
    }
    if !plan_has_retry_materialization_identity(&plan) {
        return RetryReplayAction::unavailable(
            local_owner,
            "persisted replay plan has no materialization identity",
        );
    }
    let (owner, action) = if generic_lab_replay {
        let owner = json!({ "placement": "lab" });
        let action = lab_replay_retry_action(&record.run_id, owner.clone());
        (owner, action)
    } else {
        let owner = local_owner;
        let mut action = owner_bound_retry_action(&record.run_id, runner_id, owner.clone());
        if let Some(executable) = &mut action.action {
            if let Some(evidence) = &mut executable.evidence {
                evidence["placement_delta"] = if cook_owned && owner["placement"] != "local" {
                    json!({ "requested": "unchanged", "resolved": "unchanged", "runner_pin": runner_id })
                } else {
                    json!({
                        "requested": owner["placement"],
                        "resolved": if runner_id.is_some() { "lab" } else { owner["placement"].as_str().unwrap_or("unknown") },
                        "runner_pin": runner_id,
                    })
                };
            }
        }
        (owner, action)
    };
    RetryReplayAction {
        owner,
        readiness: "ready",
        reason: None,
        admission: json!({ "admitted": true }),
        action: Some(action),
        continuation: None,
    }
}

pub(super) fn lab_replay_retry_action(run_id: &str, owner: Value) -> CommandNextAction {
    let args = vec![
        "--placement".to_string(),
        "lab".to_string(),
        "agent-task".to_string(),
        "retry".to_string(),
        run_id.to_string(),
        "--run".to_string(),
    ];
    CommandNextAction::from_action(
        ExecutableAction::new(
            "agent-task.retry.lab-replay.v1",
            "retry the Lab replay from its persisted workspace",
            "homeboy",
            args,
            ActionSafety::Mutating,
        )
        .with_evidence(json!({
            "schema": "homeboy/agent-task-retry-replay/v1",
            "owner": owner,
            "replay_ready": true,
            "materialization_identity": true,
            "placement_delta": { "requested": "lab", "resolved": "lab" },
        })),
    )
}

/// Whether a persisted decision forbids executing on the controller.
pub(super) fn lab_required(decision: &homeboy_lab_contract::ExecutionPlacementDecision) -> bool {
    (decision.selected == homeboy_lab_contract::EffectiveExecutionPlacement::Lab
        && !decision.permits_local_fallback())
        || decision.required == homeboy_lab_contract::ExecutionPlacementRequirement::Lab
}

pub(super) fn owner_bound_retry_action(
    run_id: &str,
    runner_id: Option<&str>,
    owner: Value,
) -> CommandNextAction {
    let mut args = Vec::new();
    if let Some(runner_id) = runner_id {
        args.extend(["--runner".to_string(), runner_id.to_string()]);
    } else if owner["placement"] == "lab" {
        args.extend(["--placement".to_string(), "lab".to_string()]);
    } else {
        args.extend(["--placement".to_string(), "local".to_string()]);
    }
    args.extend([
        "agent-task".to_string(),
        "retry".to_string(),
        run_id.to_string(),
        "--run".to_string(),
    ]);
    let action = ExecutableAction::new(
        "agent-task.retry.owner-bound.v1",
        "retry the run from its persisted plan",
        "homeboy",
        args,
        ActionSafety::Mutating,
    )
    .with_evidence(json!({
        "schema": "homeboy/agent-task-retry-replay/v1",
        "owner": owner,
        "replay_ready": true,
        "materialization_identity": true,
    }));
    CommandNextAction::from_action(action)
}

pub(super) fn plan_has_retry_materialization_identity(plan: &AgentTaskPlan) -> bool {
    plan.tasks.iter().any(|task| {
        task.workspace
            .root
            .as_deref()
            .or_else(|| {
                task.executor
                    .config
                    .get("workspace_root")
                    .and_then(Value::as_str)
            })
            .or_else(|| {
                task.metadata
                    .get("workspace")
                    .and_then(|workspace| workspace.get("root"))
                    .and_then(Value::as_str)
            })
            .is_some_and(|root| !root.trim().is_empty())
    }) || plan
        .metadata
        .get("generic_lab_command_replay")
        .is_some_and(|replay| {
            replay.get("schema").and_then(Value::as_str)
                == Some("homeboy/generic-lab-command-replay/v1")
                && replay
                    .get("normalized_args")
                    .and_then(Value::as_array)
                    .is_some_and(|args| !args.is_empty())
                && replay
                    .pointer("/materialization/canonical_root")
                    .and_then(Value::as_str)
                    .is_some_and(|root| !root.trim().is_empty())
                && replay
                    .pointer("/materialization/content_identity")
                    .and_then(Value::as_str)
                    .is_some_and(|identity| !identity.trim().is_empty())
        })
}

pub(super) fn diagnose_next_commands(
    record: &AgentTaskRunRecord,
    retry_action: Option<&CommandNextAction>,
    continuation_action: Option<&CommandNextAction>,
    current_lifecycle_denial: bool,
    queued_runner_ownership: bool,
) -> Vec<String> {
    let owner = record
        .runner_id()
        .map(|runner| format!("homeboy --runner {runner}"))
        .unwrap_or_else(|| {
            if homeboy::core::placement_policy::local_denial().is_some() {
                "homeboy".to_string()
            } else {
                "homeboy --placement local".to_string()
            }
        });
    let run_id = &record.run_id;
    if current_lifecycle_denial {
        return current_lifecycle_next_actions(record)
            .into_iter()
            .map(|action| action.command)
            .collect();
    }
    if queued_runner_ownership {
        return vec![format!("{owner} agent-task status {run_id}")];
    }
    let mut commands = vec![
        format!("{owner} runs artifacts {run_id}"),
        format!("{owner} agent-task review {run_id}"),
    ];
    commands.extend(
        continuation_action
            .or(retry_action)
            .map(|action| action.command.clone()),
    );
    commands
}
