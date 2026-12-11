//! Attach the runner-job projection to a lifecycle record and stage ledger replay.

use homeboy_core::api_jobs::JobEvent;
pub(crate) use homeboy_core::api_jobs::RunnerJobTerminal;

use super::AgentTaskRunRecord;

/// Key naming a [`RunnerJobTerminal`] nested in cancellation and retry
/// evidence. The run record itself holds its projection in a typed field.
pub(crate) const RUNNER_JOB_TERMINAL_KEY: &str = "runner_job_terminal";

impl AgentTaskRunRecord {
    pub(crate) fn runner_job_terminal(&self) -> Option<&RunnerJobTerminal> {
        self.runner_job_terminal.as_ref()
    }

    /// Store the projection and hand the newly observed events to ledger replay.
    pub(crate) fn record_runner_job_terminal(
        &mut self,
        terminal: &RunnerJobTerminal,
        observed: &[JobEvent],
    ) {
        if let Some(data) = observed
            .iter()
            .rev()
            .find(|event| event.kind == homeboy_core::api_jobs::JobEventKind::Result)
            .and_then(|event| event.data.as_ref())
        {
            homeboy_core::api_jobs::record_runner_guard_diagnostic(
                self.ensure_metadata_object(),
                data,
            );
        }
        self.runner_job_terminal = Some(terminal.clone());
        self.observed_runner_job_events =
            super::records::ObservedRunnerJobEvents(observed.to_vec());
    }

    /// Store the projection of a freshly observed runner job event log.
    pub(crate) fn observe_runner_job_events(&mut self, events: &[JobEvent]) {
        self.record_runner_job_terminal(&RunnerJobTerminal::from_events(events), events);
    }

    /// Compact the result without replaying events already observed.
    pub(crate) fn compact_runner_job_result(&mut self) {
        if let Some(terminal) = &mut self.runner_job_terminal {
            terminal.compact_result();
        }
    }

    /// The runner job events the write carrying this record observed. Never
    /// stored; the write replays them into the control-plane event ledger.
    pub(crate) fn observed_runner_job_events(&self) -> &[JobEvent] {
        &self.observed_runner_job_events.0
    }
}
