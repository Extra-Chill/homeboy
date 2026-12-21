use serde_json::Value;

use super::ListArgs;
use crate::commands::CmdResult;
use homeboy::agents::agent_task_service::{list_cooks, CookListOptions};

pub(crate) fn list(args: ListArgs) -> CmdResult<Value> {
    let after = args
        .cursor
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| {
            homeboy::core::Error::invalid_argument(
                "cursor",
                format!("invalid list cursor: {error}"),
            )
        })?;
    let report = list_cooks(CookListOptions {
        active: args.active,
        repo: args.repo,
        task_url: args.task_url,
        limit: args.limit.map(usize::from),
        after,
    })?;
    Ok((serde_json::to_value(report).unwrap_or(Value::Null), 0))
}
