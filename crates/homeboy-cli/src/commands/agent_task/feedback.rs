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
    let result = homeboy::agents::agent_task_service::submit_cook_feedback(
        homeboy::agents::agent_task_service::CookFeedbackSubmission {
            cook_id: args.cook_id,
            candidate: args.candidate,
            author: args.author,
            source: args.source,
            text,
            idempotency_key: args.idempotency_key,
        },
    )?;
    Ok((result, 0))
}
