use super::*;

/// The authoritative transition from a controller aggregate to its durable run
/// record. Callers retain ownership of source-specific validation and metadata;
/// this layer owns the shared record, aggregate, workspace, and artifact
/// projections.
pub(crate) struct AgentTaskAggregateTransition<'a> {
    pub record: &'a mut AgentTaskRunRecord,
    pub plan: &'a AgentTaskPlan,
    pub aggregate: &'a AgentTaskAggregate,
}

pub(crate) fn apply_aggregate_transition_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    transition: AgentTaskAggregateTransition<'_>,
) -> Result<AgentTaskRunRecord> {
    let AgentTaskAggregateTransition {
        record,
        plan,
        aggregate,
    } = transition;
    if aggregate
        .outcomes
        .iter()
        .any(|outcome| outcome.candidate.is_some())
        && record
            .runner_id()
            .is_some_and(|runner| execution_runner_id().as_deref() != Some(runner))
    {
        let controller_plan = lifecycle_store.read_controller_plan(&record.run_id)?;
        crate::agent_task_promotion::candidate_bundle::fetch_run_candidates(
            lifecycle_store,
            record,
            &controller_plan,
            aggregate,
        )?;
    }
    let repaired = retain_target_conflict_verdict(lifecycle_store, record, plan, aggregate)?;
    let aggregate = repaired.as_ref().unwrap_or(aggregate);
    let decided_from = record.state();
    lifecycle_store.prepare_transition(record, |record, write| {
        apply_aggregate_to_record(record, write, plan, aggregate)
    });
    // Compare-and-swap at the revision this record was read at: a stale
    // projection can no longer replace a terminal decision it never saw (#15718).
    lifecycle_store.project_terminal_aggregate(record, decided_from, aggregate)?;
    *record = lifecycle_store.read_record(&record.run_id)?;
    record_terminal_artifact_projection_in_store(lifecycle_store, record, aggregate)?;
    Ok(record.clone())
}

/// A target conflict repair changes the base, not the scope the agent delivered.
fn retain_target_conflict_verdict(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    plan: &AgentTaskPlan,
    aggregate: &AgentTaskAggregate,
) -> Result<Option<AgentTaskAggregate>> {
    if record.delivery_repair_base().is_none() {
        return Ok(None);
    }
    let Some(source) = plan
        .tasks
        .first()
        .and_then(|task| task.inputs["cook_loop"]["source_run_id"].as_str())
    else {
        return Ok(None);
    };
    let Some(outcome) = aggregate
        .selected_outcome()
        .or_else(|| {
            (aggregate.outcomes.len() == 1)
                .then(|| aggregate.outcomes.first())
                .flatten()
        })
        .filter(|outcome| outcome.candidate.is_some())
    else {
        return Ok(None);
    };
    // A runner can project its own result without the predecessor; the
    // controller applies the retained verdict when it projects that result.
    if !store.record_exists_readonly(source)? {
        return Ok(None);
    }
    let (source_record, source_aggregate) = store.read_record_with_aggregate_bounded(source)?;
    if !crate::agent_task_service::recorded_delivery_blocker(&source_record)
        .and_then(|blocker| blocker.target_move)
        .is_some_and(|verdict| verdict.cause == "target_move.conflict")
    {
        return Ok(None);
    }
    let Some(form) = source_aggregate
        .as_ref()
        .and_then(crate::agent_task_service::persisted_review_form)
        .filter(|form| matches!(form["completion"].as_str(), Some("complete" | "incomplete")))
    else {
        return Ok(None);
    };
    let mut repaired = aggregate.clone();
    let outputs = &mut repaired
        .outcomes
        .iter_mut()
        .find(|item| item.task_id == outcome.task_id)
        .expect("selected outcome")
        .outputs;
    if !outputs.is_object() {
        *outputs = serde_json::json!({});
    }
    if let Some(repair_form) = outputs["review_form"].as_object_mut() {
        for field in ["completion", "incomplete_reason", "delivery"] {
            repair_form.remove(field);
            if let Some(value) = form.get(field) {
                repair_form.insert(field.into(), value.clone());
            }
        }
    } else {
        outputs["review_form"] = form;
    }
    Ok(Some(repaired))
}
