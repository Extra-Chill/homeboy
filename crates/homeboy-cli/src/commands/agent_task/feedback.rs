use std::io::Read;

use serde_json::Value;

use super::args::CookFeedbackArgs;
use super::CmdResult;

pub(crate) fn feedback(args: CookFeedbackArgs) -> CmdResult<Value> {
    if args.status {
        let store =
            homeboy::agents::agent_task_feedback::CookFeedbackStore::from_current_data_root()?;
        return Ok((store.status_value(&args.cook_id)?, 0));
    }
    let text = match (args.text, args.file, args.stdin) {
        (Some(text), None, false) => text,
        (None, Some(path), false) => std::fs::read_to_string(&path)
            .map_err(|error| homeboy::core::Error::internal_io(error.to_string(), Some(path)))?,
        (None, None, true) => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|error| homeboy::core::Error::internal_io(error.to_string(), None))?;
            text
        }
        _ => {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "cook_feedback.text",
                "provide exactly one of --text, --file, or --stdin",
                None,
                None,
            ))
        }
    };
    let mut result = homeboy::agents::agent_task_service::submit_cook_feedback(
        homeboy::agents::agent_task_service::CookFeedbackSubmission {
            cook_id: args.cook_id,
            candidate: args.candidate,
            author: args.author,
            source: args.source,
            text,
            idempotency_key: args.idempotency_key,
        },
    )?;
    if result["state"] == "queued" {
        // The intent is already durable. Daemon startup or replacement may
        // wait for unrelated work, so neither inherits this caller's pipes.
        if let Err(error) = wake_feedback_scheduler() {
            result["scheduler_warning"] = Value::String(format!(
                "Feedback is saved; run `homeboy daemon ensure-running` to schedule it: {error}"
            ));
        }
    }
    Ok((result, 0))
}

fn wake_feedback_scheduler() -> homeboy::core::Result<()> {
    use std::process::{Command, Stdio};

    let program = homeboy::core::daemon::step_job::durable_step_program()?;
    homeboy::core::process::spawn_detached(
        Command::new(program)
            .args(["daemon", "ensure-running"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .map(|_| ())
    .map_err(|error| homeboy::core::Error::internal_io(error.to_string(), None))
}
