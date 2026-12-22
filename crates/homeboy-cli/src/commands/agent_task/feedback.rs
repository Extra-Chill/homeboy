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
    use homeboy::agents::agent_task_service as service;
    if let (Some(feedback_id), Some(candidate)) = (&args.resolve, &args.candidate) {
        let receipt =
            service::resolve_cook_feedback(&args.cook_id, feedback_id, candidate, &args.author)?;
        return Ok((receipt, 0));
    }
    let mut gates = super::args::VerifyGateArgs {
        verify: args.verify,
        verify_file: args.verify_file,
        ..Default::default()
    };
    let replacement = gates.has_deterministic_gate();
    gates.snapshot_file_inputs()?;
    let text =
        match (args.text, args.file, args.stdin) {
            (Some(text), None, false) => Some(text),
            (None, Some(path), false) => Some(std::fs::read_to_string(&path).map_err(|error| {
                homeboy::core::Error::internal_io(error.to_string(), Some(path))
            })?),
            (None, None, true) => {
                let mut text = String::new();
                std::io::stdin()
                    .read_to_string(&mut text)
                    .map_err(|error| homeboy::core::Error::internal_io(error.to_string(), None))?;
                Some(text)
            }
            (None, None, false) if replacement => None,
            _ => {
                return Err(homeboy::core::Error::validation_invalid_argument(
                    "cook_feedback.text",
                    "provide exactly one of --text, --file, or --stdin",
                    None,
                    None,
                ))
            }
        };
    let submission = text.map(|text| service::CookFeedbackSubmission {
        cook_id: args.cook_id.clone(),
        candidate: args.candidate,
        author: args.author,
        source: args.source,
        text,
        idempotency_key: args.idempotency_key,
    });
    let mut result = if replacement {
        service::submit_cook_gate_feedback(&args.cook_id, submission, gates.into())?
    } else {
        service::submit_cook_feedback(submission.expect("feedback text required"))?
    };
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

pub(crate) fn steer(args: super::args::SteerArgs) -> CmdResult<Value> {
    use homeboy::core::provider_input::STEER_PATH;
    let text = if args.message == "-" {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|error| homeboy::core::Error::internal_io(error.to_string(), None))?;
        text
    } else if let Some(path) = args.message.strip_prefix('@') {
        std::fs::read_to_string(path).map_err(|error| {
            homeboy::core::Error::internal_io(error.to_string(), Some(path.into()))
        })?
    } else {
        args.message
    };
    let mut record = homeboy::agents::agent_task_service::steer_cook(
        &args.cook_id,
        std::env::var("USER").unwrap_or_else(|_| "operator".into()),
        text,
        |runner, relay| {
            let response = homeboy::runner::daemon_api_post_json(
                runner,
                STEER_PATH,
                &serde_json::json!(relay),
            )?;
            Ok(homeboy::runner::canonical_daemon_body(&response, "provider input")?.clone())
        },
    )?;
    if record["delivery_mode"] == "continuation" {
        if let Err(error) = wake_feedback_scheduler() {
            record["scheduler_warning"] = serde_json::json!(error.to_string());
        }
    }
    Ok((record, 0))
}

pub(super) fn attach_steers(value: &mut Value, cook_id: &str) {
    if let Ok(store) =
        homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
    {
        let records = homeboy::agents::agent_task_service::cook_steers(&store, cook_id);
        if !records.is_empty() {
            value["steers"] = serde_json::json!(records);
        }
    }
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
