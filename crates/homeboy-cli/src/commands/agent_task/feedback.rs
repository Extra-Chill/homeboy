use std::io::Read;

use serde_json::Value;

use super::args::CookFeedbackArgs;
use super::CmdResult;

pub(crate) fn feedback(args: CookFeedbackArgs) -> CmdResult<Value> {
    let store = homeboy::agents::agent_task_feedback::CookFeedbackStore::from_current_data_root()?;
    if args.status {
        return Ok((store.status_value(&args.cook_id)?, 0));
    }
    let selection = homeboy::agents::agent_task_service::select_cook_candidate(&args.cook_id)?;
    if selection.incomplete || selection.run_id.is_empty() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "candidate",
            "Cook candidate selection is incomplete; inspect `agent-task status` and retry",
            Some(serde_json::to_string(&selection).unwrap_or_default()),
            None,
        ));
    }
    let selected_identity = homeboy::agents::agent_task_lifecycle::exact_record(&selection.run_id)
        .ok()
        .and_then(|record| homeboy::agents::agent_task_feedback::candidate_sha(&record));
    let candidate = match args.candidate {
        Some(candidate) => candidate,
        None => selected_identity.clone().ok_or_else(|| {
            homeboy::core::Error::validation_invalid_argument(
                "candidate",
                "could not derive a canonical candidate identity; pass --candidate explicitly",
                Some(serde_json::to_string(&selection).unwrap_or_default()),
                None,
            )
        })?,
    };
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
    let normalized_text = text.replace("\r\n", "\n").replace('\r', "\n");
    let idempotency_key = args.idempotency_key.unwrap_or_else(|| {
        let material = serde_json::json!({
            "schema": "homeboy/cook-feedback-idempotency/v1",
            "cook_id": args.cook_id,
            "candidate": candidate,
            "author": args.author,
            "source": args.source,
            "text": normalized_text,
        });
        format!(
            "feedback-{}",
            homeboy_engine_primitives::content_hash::sha256_hex(
                serde_json::to_string(&material)
                    .unwrap_or_default()
                    .as_bytes()
            )
        )
    });
    homeboy::agents::agent_task_service::published_feedback_admission(&args.cook_id)?;
    let (feedback, created) = store.submit(
        &args.cook_id,
        &candidate,
        &args.author,
        &args.source,
        &normalized_text,
        &idempotency_key,
    )?;
    use homeboy::agents::agent_task_service::{plan_cook_recovery, CookRecoveryStep};
    let plan = plan_cook_recovery(&args.cook_id);
    let remediation_queued = plan.as_ref().is_ok_and(|plan| {
        matches!(
            plan.step,
            CookRecoveryStep::Retry | CookRecoveryStep::Continue | CookRecoveryStep::Rearm
        )
    });
    let remediation_blocker = if remediation_queued {
        None
    } else {
        Some(match plan.as_ref().map(|plan| &plan.step) {
            Err(error) => error.message.clone(),
            Ok(step) => match step {
                CookRecoveryStep::None { reason } => reason.clone(),
                CookRecoveryStep::Blocked { blocker, .. } => blocker.clone(),
                step => format!(
                    "Pending operator feedback cannot be consumed by recovery step `{}`",
                    step.action_name().unwrap_or("none")
                ),
            },
        })
    };
    let (recovery, exit_code) = if remediation_queued {
        let parameters = serde_json::from_value(serde_json::json!({}))
            .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?;
        match homeboy::agents::recovery_action::execute(&args.cook_id, parameters) {
            Ok(result) => result,
            Err(error) => {
                let failure = serde_json::json!({
                    "code": error.code.as_str(),
                    "message": error.attributed_message(),
                    "details": error.details,
                });
                (serde_json::json!({"failure": failure}), 1)
            }
        }
    } else {
        (Value::Null, i32::from(remediation_blocker.is_some()))
    };
    let remediation_blocker = remediation_blocker.or_else(|| {
        (exit_code != 0).then(|| {
            recovery["failure"]["message"]
                .as_str()
                .unwrap_or("Recovery did not queue a revision")
                .to_string()
        })
    });
    let remediation_queued = remediation_queued && exit_code == 0;
    Ok((
        serde_json::json!({
            "schema": "homeboy/agent-task-cook-feedback-result/v1",
            "recovery": recovery,
            "created": created,
            "remediation_queued": remediation_queued,
            "remediation_blocker": remediation_blocker,
            "feedback": feedback,
        }),
        exit_code,
    ))
}
