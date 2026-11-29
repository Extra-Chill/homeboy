use super::lifecycle_store::snapshot_from_run;
use super::*;
use homeboy_core::observation::RunRecord;

pub(crate) const HEALTH_SAMPLE_LIMIT: usize = 20;

/// Fixture executor records cannot represent production runner ownership. The
/// conjunction keeps an unknown real runner fail-closed: it requires an accepted
/// runner handoff, a complete runner-job identity, and a plan made entirely of
/// the in-tree test executor.
pub(crate) fn fixture_runner_provenance(
    record: &AgentTaskRunRecord,
    plan: &AgentTaskPlan,
) -> Option<Value> {
    let runner_id = record.runner_id()?;
    let runner_job_id = record.runner_job_id()?;
    (CookRunState::accepted_lab_handoff(record)
        && !plan.tasks.is_empty()
        && plan
            .tasks
            .iter()
            .all(|task| task.executor.backend == "fixture"))
    .then(|| {
        json!({
            "schema": "homeboy/agent-task-fixture-runner-provenance/v1",
            "runner_id": runner_id,
            "runner_job_id": runner_job_id,
            "executor_backends": ["fixture"],
        })
    })
}

pub(crate) fn diagnose_run(
    run: &RunRecord,
) -> std::result::Result<AgentTaskRunRecord, AgentTaskRecordHealthItem> {
    if let Ok(record) = snapshot_from_run(run) {
        if record.lifecycle.schema == RUN_LIFECYCLE_RECORD_SCHEMA {
            return Ok(record);
        }
    }
    // Older or malformed records stay excluded; there is no in-place repair (#15742).
    Err(AgentTaskRecordHealthItem {
        run_id: run.id.clone(),
        reason: if run.metadata_json.get("agent_task_run").is_none() {
            AgentTaskRecordHealthReason::MissingMetadata
        } else {
            AgentTaskRecordHealthReason::MalformedMetadata
        },
        remediation: "the record is not a current typed agent-task run and stays excluded from agent-task reads; inspect it with `homeboy runs show <run-id>`".to_string(),
    })
}

pub(crate) fn record_health_item(
    health: &mut AgentTaskRecordHealthSummary,
    item: AgentTaskRecordHealthItem,
) {
    health.malformed += 1;
    if health.samples.len() < HEALTH_SAMPLE_LIMIT {
        health.samples.push(item);
    }
}
