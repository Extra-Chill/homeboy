//! Operator amendments belong to the exact attempt, never to its queue entry.
use homeboy_core::provider_input::{self, Delivery, Input, Message, Relay};
use homeboy_core::{Error, Result};
use serde_json::{json, Value};

use super::{submit_cook_feedback, CookFeedbackSubmission, CookRecipeStore};
use crate::agent_task_lifecycle::AgentTaskLifecycleStore;

pub(crate) fn execution_mailbox(
    context: &crate::agent_task_schedule::AgentTaskExecutionContext,
) -> Option<(std::path::PathBuf, String)> {
    let (run_id, store) = context
        .run_id
        .as_deref()
        .zip(context.lifecycle_store.as_ref())?;
    let id = std::env::var(provider_input::MAILBOX_ENV).unwrap_or_else(|_| run_id.to_owned());
    Some((store.data_root(), id))
}

pub(crate) fn amend_non_live_prompt(
    context: &crate::agent_task_schedule::AgentTaskExecutionContext,
    request: &mut crate::agent_task::AgentTaskRequest,
) -> Result<()> {
    if let Some((root, id)) = execution_mailbox(context) {
        provider_input::transaction(&root, &id, |mailbox| {
            let task_len = request.instructions.len();
            mailbox.start(false, &mut request.instructions, task_len);
            Ok(())
        })?;
    }
    Ok(())
}

/// Bind the runner's private mailbox before releasing the provider job. The
/// same lock serializes this snapshot with submissions made during staging.
pub fn bind_runner_input(
    run_id: &str,
    runner: &str,
    relay: impl FnOnce(Relay) -> Result<Value>,
) -> Result<String> {
    let store = AgentTaskLifecycleStore::from_environment()?;
    provider_input::transaction(store.roots().data(), run_id, |mailbox| {
        let token = mailbox
            .remote
            .as_ref()
            .map(|(_, token)| *token)
            .unwrap_or_else(uuid::Uuid::new_v4);
        relay(Relay {
            mailbox: token,
            input: Input::Seed(mailbox.amendments.clone()),
        })?;
        mailbox.remote = Some((runner.to_owned(), token));
        Ok(token.to_string())
    })
}

pub fn steer_cook(
    cook_id: &str,
    author: String,
    text: String,
    relay: impl FnOnce(&str, Relay) -> Result<Value>,
) -> Result<Value> {
    if text.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "message",
            "steer message is empty",
            None,
            None,
        ));
    }
    let recipes = CookRecipeStore::from_current_data_root()?;
    let store = recipes.lifecycle_store();
    let queued = store.with_store_lock(|| {
        if store.cook_index_exists(cook_id) {
            return Ok(None);
        }
        let root = store.read_record(cook_id)?;
        if root.state().is_terminal() {
            return Err(terminal_refusal(cook_id, &root));
        }
        if root.unmaterialized_admission().is_none() && root.detached_handoff().is_none() {
            return Err(Error::validation_invalid_argument("cook_id", "no Cook admission found", Some(cook_id.into()), None));
        }
        let message = Message { id: uuid::Uuid::new_v4(), text: text.clone() };
        let wait = super::cook_admission_wait(&root);
        let record = json!({
            "id": message.id, "cook_id": cook_id, "run_id": root.run_id,
            "author": author, "timestamp": chrono::Utc::now().to_rfc3339(),
            "state": if root.state() == homeboy_lifecycle_contract::RunExecutionState::Queued || wait["queue_position"].is_number() { "queued" } else { "pre_provider" },
            "delivery_mode": Delivery::AmendedPrompt, "queue_position": wait["queue_position"],
            "content_sha256": super::cook_feedback::digest(&message.text),
        });
        provider_input::transaction(store.roots().data(), &root.run_id, |mailbox| {
            mailbox.seed(vec![message]);
            Ok(())
        })?;
        append_receipt(&store, &root.run_id, &record)?;
        Ok(Some(record))
    })?;
    if let Some(queued) = queued {
        return Ok(queued);
    }
    let recipe = recipes.load_recipe(cook_id)?;
    let index = store.read_cook_index(cook_id)?;
    let run_id = &index.latest_run_id;
    let attempt = store.read_record(run_id)?;
    let root = if store.record_exists(&recipe.cook_id)? {
        store.read_record(&recipe.cook_id)?
    } else {
        attempt.clone()
    };
    use crate::agent_task_lifecycle::CookTerminalOutcome::Published;
    if index.cancellation_fence.is_some()
        || matches!(root.terminal_outcome(), Some(Published { .. }))
        || matches!(attempt.terminal_outcome(), Some(Published { .. }))
        || (attempt.state().is_terminal()
            && !super::cook_driver_is_live(cook_id)?
            && !matches!(
                crate::agent_task_lifecycle::CookRunState::of(&attempt).phase,
                crate::agent_task_lifecycle::CookRunPhase::Continuing
                    | crate::agent_task_lifecycle::CookRunPhase::CandidateRecoverable
            ))
    {
        return Err(terminal_refusal(
            cook_id,
            if matches!(root.terminal_outcome(), Some(Published { .. })) {
                &root
            } else {
                &attempt
            },
        ));
    }
    let message = Message {
        id: uuid::Uuid::new_v4(),
        text,
    };
    let timestamp = chrono::Utc::now().to_rfc3339();
    let mut state = if attempt.state().is_terminal() {
        "attempt_finished"
    } else {
        "pre_provider"
    };
    let mut position = None;
    let delivery = if attempt.state().is_terminal() {
        Delivery::Continuation
    } else if attempt.metadata["provider_executions"]
        .as_array()
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry["state"] == "running"
                    && entry["backend"]
                        .as_str()
                        .is_some_and(|backend| backend != "pi")
            })
        })
    {
        Delivery::Continuation
    } else {
        provider_input::transaction(store.roots().data(), run_id, |mailbox| {
            if let Some((runner, token)) = &mailbox.remote {
                let value = relay(
                    runner,
                    Relay {
                        mailbox: *token,
                        input: Input::Steer(message.clone()),
                    },
                )?;
                serde_json::from_value(value)
                    .map_err(|err| Error::internal_json(err.to_string(), None))
            } else {
                Ok(mailbox.submit(message.clone()))
            }
        })?
    };
    if delivery == Delivery::AmendedPrompt {
        let wait = super::cook_admission_wait(&attempt);
        position = wait["queue_position"].as_u64();
        if attempt.state() == homeboy_lifecycle_contract::RunExecutionState::Queued
            || position.is_some()
        {
            state = "queued";
        }
    } else if !attempt.state().is_terminal() {
        state = "running";
    }
    let mut record = json!({
        "id": message.id, "cook_id": cook_id, "run_id": run_id,
        "author": author, "timestamp": timestamp, "state": state,
        "delivery_mode": delivery, "content_sha256": super::cook_feedback::digest(&message.text),
    });
    if let Some(position) = position {
        record["queue_position"] = json!(position);
    }
    if delivery == Delivery::Continuation {
        let feedback = submit_cook_feedback(CookFeedbackSubmission {
            cook_id: cook_id.to_owned(),
            author,
            source: "steer".into(),
            text: message.text,
            idempotency_key: Some(message.id.to_string()),
            ..Default::default()
        })?;
        record["feedback_id"] = feedback["feedback_id"].clone();
    }
    append_receipt(&store, run_id, &record)?;
    Ok(record)
}

fn terminal_refusal(
    cook_id: &str,
    record: &crate::agent_task_lifecycle::AgentTaskRunRecord,
) -> Error {
    let next = if matches!(
        record.terminal_outcome(),
        Some(crate::agent_task_lifecycle::CookTerminalOutcome::Published { .. })
    ) {
        format!(
            "homeboy agent-task cook-feedback {} --text <message>",
            homeboy_core::error::posix_quote_arg(cook_id)
        )
    } else {
        "homeboy agent-task cook --help".to_string()
    };
    Error::validation_invalid_argument(
        "steer",
        format!("Cook {cook_id} is terminal; use `{next}`"),
        None,
        None,
    )
}

fn append_receipt(store: &AgentTaskLifecycleStore, run_id: &str, record: &Value) -> Result<()> {
    store.mutate_record(run_id, |attempt| {
        attempt.steers.push(record.clone());
        true
    })?;
    Ok(())
}

/// Called under the lifecycle lock before the first detached attempt is published.
pub(crate) fn carry_admission_input(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
) -> Result<()> {
    if cook_id != run_id {
        let root = store.roots().data();
        let amendments =
            provider_input::transaction(root, cook_id, |mailbox| Ok(mailbox.amendments.clone()))?;
        if !amendments.is_empty() {
            provider_input::transaction(root, run_id, |mailbox| {
                mailbox.seed(amendments);
                Ok(())
            })?;
        }
    }
    Ok(())
}

pub fn cook_steers(store: &AgentTaskLifecycleStore, cook_id: &str) -> Vec<Value> {
    let mut ids = vec![cook_id.to_owned()];
    if let Ok(index) = store.read_cook_index(cook_id) {
        ids.extend(
            index
                .attempts
                .into_iter()
                .map(|attempt| attempt.run_id)
                .filter(|id| id != cook_id),
        );
    }
    ids.iter()
        .filter_map(|id| store.read_record_bounded(id).ok())
        .flat_map(|record| record.steers)
        .collect()
}
