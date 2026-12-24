//! Agent-task implementation of the api-jobs terminal-recovery hook.
//!
//! Resolves a durable agent-task run's aggregate result into a recovered
//! terminal job for core's job store, provided through the
//! `AgentTaskTerminalRecoveryProvider` hook so the job store does not depend on
//! the agent-task subsystem directly.

use std::collections::HashMap;

use homeboy_core::api_jobs::agent_task_terminal_recovery::{
    register_agent_task_terminal_recovery_provider, AgentTaskTerminalRecoveryProvider,
    LinkedDurableRun,
};
use homeboy_core::api_jobs::{
    DaemonLinkedDurableRunState, JobArtifactMetadata, JobStatus, RecoveredTerminalJob,
};

use crate::agent_task_lifecycle::{
    resolve_run_id_in_observations, run_state_from_observations, AgentTaskLifecycleStore,
};
use crate::agent_task_service;

struct AgentTaskTerminalRecoveryProviderImpl;

impl AgentTaskTerminalRecoveryProvider for AgentTaskTerminalRecoveryProviderImpl {
    fn durable_run_is_cancelled(&self, run_id: &str) -> bool {
        let Ok(store) = crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
        else {
            return false;
        };
        store.read_record_bounded(run_id).is_ok_and(|record| {
            record.run_id == run_id
                && record.state() == homeboy_lifecycle_contract::RunExecutionState::Cancelled
        })
    }

    fn recovered_terminal_agent_task_job(&self, run_id: &str) -> Option<RecoveredTerminalJob> {
        let resolved_run_id = crate::agent_task_lifecycle::resolve_run_id(run_id).ok()?;
        let result = agent_task_service::persisted_terminal_run_result(&resolved_run_id).ok()??;
        let status = match result.value.status() {
            homeboy_lifecycle_contract::RunExecutionState::Succeeded => JobStatus::Succeeded,
            homeboy_lifecycle_contract::RunExecutionState::Cancelled => JobStatus::Cancelled,
            _ => JobStatus::Failed,
        };
        let run_id = resolved_run_id;
        let artifacts = result
            .value
            .artifact_bindings
            .iter()
            .map(|binding| JobArtifactMetadata {
                id: binding.artifact_id.clone(),
                name: binding.name.clone(),
                path: binding.path.clone(),
                url: binding.url.clone(),
                mime: None,
                size_bytes: None,
                sha256: binding.sha256.clone(),
                metadata: Some(serde_json::json!({
                    "kind": binding.kind,
                    "task_id": binding.task_id,
                    "durable_run_id": run_id,
                })),
            })
            .collect();
        let terminal_result = serde_json::json!({
            "kind": "agent_task_aggregate",
            "run_id": &run_id,
            "exit_code": result.exit_code,
            "aggregate": result.value,
        });
        Some(RecoveredTerminalJob::new(
            status,
            terminal_result,
            run_id,
            artifacts,
        ))
    }

    fn linked_durable_runs(&self, run_ids: &[&str]) -> HashMap<String, LinkedDurableRun> {
        let Ok(observations) = AgentTaskLifecycleStore::from_environment()
            .and_then(|store| store.open_observation_readonly())
        else {
            return HashMap::new();
        };
        run_ids
            .iter()
            .filter_map(|run_id| {
                let resolved = resolve_run_id_in_observations(&observations, run_id).ok()?;
                let (state, has_aggregate) =
                    run_state_from_observations(&observations, &resolved).ok()?;
                Some((
                    run_id.to_string(),
                    LinkedDurableRun {
                        state: if state.is_terminal() {
                            DaemonLinkedDurableRunState::Terminal
                        } else {
                            DaemonLinkedDurableRunState::Active
                        },
                        has_terminal_result: has_aggregate
                            && agent_task_service::has_terminal_result(state),
                    },
                ))
            })
            .collect()
    }
}

/// Register the agent-task terminal-recovery provider so core's job store can
/// recover terminal jobs from durable agent-task runs without depending on the
/// agent-task subsystem.
pub fn register() {
    register_agent_task_terminal_recovery_provider(Box::new(AgentTaskTerminalRecoveryProviderImpl));
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use homeboy_core::api_jobs::RunnerJobLogSnapshot;
    use homeboy_core::run_lifecycle_record::RunLifecycleRecord;
    use serde_json::json;

    use super::*;
    use crate::agent_task_lifecycle::{
        observation_opens_for_test, AgentTaskLabHandoff, AgentTaskLabHandoffState,
        AgentTaskRunRecord, RunnerContinuationProvider, RunnerContinuationTestGuard,
    };
    use crate::agent_task_scheduler::{AgentTaskAggregate, AgentTaskAggregateTotals};
    use homeboy_lifecycle_contract::RunExecutionState;

    struct CountingRunnerProvider(Arc<AtomicUsize>);

    impl RunnerContinuationProvider for CountingRunnerProvider {
        fn runner_job_log_snapshot(
            &self,
            _runner_id: &str,
            _job_id: &str,
        ) -> homeboy_core::Result<RunnerJobLogSnapshot> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(homeboy_core::Error::internal_unexpected(
                "runner status must not be queried during terminal recovery",
            ))
        }

        fn is_runner_connected(&self, _runner_id: &str) -> bool {
            self.0.fetch_add(1, Ordering::SeqCst);
            true
        }

        fn run_continuation_exec(
            &self,
            _runner_id: &str,
            _cwd: &str,
            _command: &[String],
            _run_id: &str,
        ) -> homeboy_core::Result<i32> {
            Err(homeboy_core::Error::internal_unexpected("not used"))
        }
    }

    #[test]
    fn terminal_recovery_uses_persisted_records_without_reentering_runner_status() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let run_id = "runner-linked-terminal-recovery";
            let record = {
                let mut record = AgentTaskRunRecord::new_queued(
                    run_id.to_string(),
                    "plan".to_string(),
                    store.controller_plan_path(run_id).display().to_string(),
                    "2026-09-12T00:00:00Z".to_string(),
                );
                record.lifecycle =
                    RunLifecycleRecord::with_execution_state(RunExecutionState::Running);
                record.set_lab_handoff(
                    &crate::agent_task_lifecycle::SealedWrite::for_test(),
                    Some(AgentTaskLabHandoff {
                        state: AgentTaskLabHandoffState::Accepted,
                        runner_id: "homeboy-lab".to_string(),
                        submission_key: None,
                        payload_fingerprint: None,
                        runner_job_id: Some("runner-job".to_string()),
                        submitted_at: None,
                        acceptance_deadline_at: None,
                        accepted_at: Some("2026-09-12T00:00:01Z".to_string()),
                        expired_at: None,
                    }),
                );
                *record.metadata_for_test() = json!({});
                record.set_state_for_test(RunExecutionState::Running);
                record
            };
            store.write_record(&record).expect("write linked record");
            store
                .record_cook_attempt("cook-alias-for-terminal-recovery", 1, run_id)
                .expect("write cook alias");

            let calls = Arc::new(AtomicUsize::new(0));
            let _guard = RunnerContinuationTestGuard::install(Box::new(CountingRunnerProvider(
                Arc::clone(&calls),
            )));
            let alias = "cook-alias-for-terminal-recovery";
            let linked = |run_ids: &[&str]| {
                let opens = observation_opens_for_test();
                let runs = AgentTaskTerminalRecoveryProviderImpl.linked_durable_runs(run_ids);
                assert_eq!(observation_opens_for_test() - opens, 1, "one store handle");
                runs
            };
            let active = LinkedDurableRun {
                state: DaemonLinkedDurableRunState::Active,
                has_terminal_result: false,
            };
            assert_eq!(
                linked(&[run_id, alias, "missing-run"]),
                HashMap::from([(run_id.to_string(), active), (alias.to_string(), active)])
            );
            assert_eq!(calls.load(Ordering::SeqCst), 0);

            assert!(!AgentTaskTerminalRecoveryProviderImpl.durable_run_is_cancelled(run_id));
            assert!(!AgentTaskTerminalRecoveryProviderImpl.durable_run_is_cancelled("missing-run"));
            let mut cancelled = record.clone();
            cancelled.run_id = "cancelled-without-aggregate".to_string();
            cancelled.set_state_for_test(RunExecutionState::Cancelled);
            cancelled.lifecycle =
                RunLifecycleRecord::with_execution_state(RunExecutionState::Cancelled);
            store
                .write_record(&cancelled)
                .expect("write canonical cancellation");
            assert!(
                AgentTaskTerminalRecoveryProviderImpl.durable_run_is_cancelled(&cancelled.run_id)
            );
            assert!(!AgentTaskTerminalRecoveryProviderImpl
                .durable_run_is_cancelled("cook-alias-for-terminal-recovery"));

            // Terminal without an aggregate: there is no result to load.
            let terminal = |has_terminal_result| LinkedDurableRun {
                state: DaemonLinkedDurableRunState::Terminal,
                has_terminal_result,
            };
            assert_eq!(
                linked(&[&cancelled.run_id])[&cancelled.run_id],
                terminal(false)
            );

            let mut terminal_record = record;
            terminal_record.set_state_for_test(RunExecutionState::Succeeded);
            terminal_record.lifecycle =
                RunLifecycleRecord::with_execution_state(RunExecutionState::Succeeded);
            // The record says Succeeded, so the aggregate carries a succeeded outcome.
            let outcomes = vec![crate::agent_task::AgentTaskOutcome {
                task_id: "task".to_string(),
                status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
                ..Default::default()
            }];
            store
                .write_aggregate(
                    run_id,
                    &AgentTaskAggregate {
                        schema: crate::agent_task::AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
                        plan_id: "plan".to_string(),
                        totals: AgentTaskAggregateTotals::from_outcomes(1, &outcomes),
                        outcomes,
                        events: Vec::new(),
                        artifact_lineage: Vec::new(),
                        child_runs: Vec::new(),
                        artifact_bindings: Vec::new(),
                        queue: Default::default(),
                    },
                )
                .expect("write terminal aggregate");
            store
                .write_record(&terminal_record)
                .expect("write terminal record");
            assert_eq!(
                linked(&[run_id, alias]),
                HashMap::from([
                    (run_id.to_string(), terminal(true)),
                    (alias.to_string(), terminal(true)),
                ])
            );
            assert!(AgentTaskTerminalRecoveryProviderImpl
                .recovered_terminal_agent_task_job(run_id)
                .is_some());
            assert!(AgentTaskTerminalRecoveryProviderImpl
                .recovered_terminal_agent_task_job("cook-alias-for-terminal-recovery")
                .is_some());
            assert!(!AgentTaskTerminalRecoveryProviderImpl.durable_run_is_cancelled(run_id));
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        });
    }
}
