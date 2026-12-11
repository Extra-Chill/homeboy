//! Durable status for a controller-side credential re-probe.

use std::time::Duration;

use homeboy_core::{controller_credentials, Error, Result};
use serde::{Deserialize, Serialize};

use crate::agent_task_lifecycle::run_owner::{OwnerLiveness, ProcessOwner};
use crate::agent_task_lifecycle::{AgentTaskLifecycleStore, AgentTaskRunRecord};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ControllerCredentialBlock {
    pub since: String,
    pub detail: String,
    owner: ProcessOwner,
}

pub struct ControllerCredentialWait<'a> {
    lifecycle: &'a AgentTaskLifecycleStore,
    run_id: &'a str,
    since: Option<String>,
}

impl<'a> ControllerCredentialWait<'a> {
    pub fn new(lifecycle: &'a AgentTaskLifecycleStore, run_id: &'a str) -> Self {
        Self {
            lifecycle,
            run_id,
            since: None,
        }
    }

    pub fn observe_error(&mut self, error: Error) -> Error {
        let error = controller_credentials::describe_failure(error);
        if controller_credentials::is_blocked(&error) {
            self.blocked(&error);
        } else {
            self.clear();
        }
        error
    }

    fn blocked(&mut self, error: &Error) {
        let since = self
            .since
            .get_or_insert_with(|| chrono::Utc::now().to_rfc3339());
        let wait = ControllerCredentialBlock {
            since: since.clone(),
            detail: error.message.clone(),
            owner: ProcessOwner::current(),
        };
        let _ = self.lifecycle.mutate_record(self.run_id, |record| {
            if record.controller_credential_wait.as_ref() == Some(&wait) {
                return false;
            }
            record.controller_credential_wait = Some(wait);
            true
        });
    }

    pub fn clear(&mut self) {
        if let Some(since) = self.since.take() {
            let _ = self.lifecycle.mutate_record(self.run_id, |record| {
                if record
                    .controller_credential_wait
                    .as_ref()
                    .is_some_and(|wait| wait.since == since)
                {
                    record.controller_credential_wait = None;
                    return true;
                }
                false
            });
        }
    }
}

impl Drop for ControllerCredentialWait<'_> {
    fn drop(&mut self) {
        self.clear();
    }
}

pub fn wait_through_controller_credentials<T>(
    lifecycle: &AgentTaskLifecycleStore,
    run_id: &str,
    deadline: Duration,
    cancelled: impl Fn() -> bool,
    mut on_wait: impl FnMut(&Error, Duration),
    attempt: impl FnMut() -> Result<T>,
    other_wait: impl Fn(&Error) -> bool,
) -> Result<T> {
    let mut wait = ControllerCredentialWait::new(lifecycle, run_id);
    controller_credentials::wait_through(
        "Cook controller operation",
        deadline,
        cancelled,
        |error, elapsed| {
            if controller_credentials::is_blocked(error) {
                wait.blocked(error);
            } else {
                wait.clear();
                on_wait(error, elapsed);
            }
        },
        attempt,
        other_wait,
    )
}

// Provider execution may already be terminal when publication is waiting.
pub(crate) fn controller_credential_wait(
    record: &AgentTaskRunRecord,
) -> Option<&ControllerCredentialBlock> {
    record
        .controller_credential_wait
        .as_ref()
        .filter(|wait| wait.owner.liveness() == OwnerLiveness::Live)
}
