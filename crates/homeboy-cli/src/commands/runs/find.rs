//! `homeboy runs find <query>`: resolve a PR, SHA, branch or id handle to
//! persisted runs. Matching is owned by
//! [`runs_service::find_runs`]; this adapter only picks the store (local, or a
//! connected runner's daemon) and wraps the report in the runs envelope.

use clap::Args;
use serde::Serialize;

use homeboy::core::execution_contract::encode_uri_component;
use homeboy::core::observation::runs_service::{self, RunFindReport, RUN_FIND_DEFAULT_LIMIT};
use homeboy::core::observation::ObservationStore;
use homeboy::core::Error;
use homeboy::runner::runners as runner;

use super::{CmdResult, RunsOutput};

#[derive(Args, Clone)]
pub struct RunsFindArgs {
    /// PR or task URL, owner/repo#N, repo#N, bare PR number, commit SHA
    /// prefix, branch, repo@branch-slug worktree handle, or run/agent-task/
    /// workflow id fragment.
    pub query: String,
    /// Maximum runs to return (newest first).
    #[arg(long, default_value_t = RUN_FIND_DEFAULT_LIMIT, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=runs_service::RUN_FIND_MAX_LIMIT as u64))]
    pub limit: usize,
    /// Query a connected runner's run index through its daemon API.
    #[arg(long)]
    pub runner: Option<String>,
    /// Print the JSON envelope instead of the compact human summary.
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
pub struct RunsFindOutput {
    pub command: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_id: Option<String>,
    #[serde(flatten)]
    pub report: RunFindReport,
}

pub(super) fn find(store: &ObservationStore, args: RunsFindArgs) -> CmdResult<RunsOutput> {
    let report = match args.runner.as_deref() {
        Some(runner_id) => runner_find(runner_id, &args)?,
        None => runs_service::find_runs(store, &args.query, args.limit)?,
    };
    Ok((
        RunsOutput::Find(RunsFindOutput {
            command: "runs.find",
            runner_id: args.runner,
            report,
        }),
        0,
    ))
}

fn runner_find(runner_id: &str, args: &RunsFindArgs) -> homeboy::core::Result<RunFindReport> {
    let data = runner::daemon_api_get(
        runner_id,
        &format!(
            "/runs/find?q={}&limit={}",
            encode_uri_component(&args.query),
            args.limit
        ),
    )?;
    let report: RunFindReport =
        serde_json::from_value(data["body"]["report"].clone()).map_err(|err| {
            Error::internal_json(
                err.to_string(),
                Some(format!(
                    "parse runner `{runner_id}` daemon runs find report; the runner may predate `runs find`"
                )),
            )
        })?;
    Ok(report.for_runner(runner_id))
}

/// Compact operator summary of a `runs find` envelope.
pub(crate) fn render_summary(payload: &serde_json::Value) -> Option<String> {
    if payload.get("variant")?.as_str()? != "find" {
        return None;
    }
    let report: RunFindReport = serde_json::from_value(payload.get("payload")?.clone()).ok()?;
    let mut out = String::new();
    if report.runs.is_empty() {
        out.push_str(&format!("No persisted runs match `{}`.\n", report.query));
    }
    for run in &report.runs {
        let field = |value: &Option<String>| value.clone().unwrap_or_else(|| "-".to_string());
        out.push_str(&format!(
            "{}  {}  {}  {}\n  repo: {}  task: {}  head: {}  placement: {}\n  show: {}\n  artifacts: {}\n",
            run.id,
            run.kind,
            run.status,
            run.created_at,
            field(&run.repo),
            field(&run.task_url),
            field(&run.head_sha),
            run.placement,
            run.commands.show,
            run.commands.artifacts,
        ));
    }
    if report.truncated {
        out.push_str("More runs match; raise --limit to see them.\n");
    }
    if !report.search.complete {
        out.push_str(&format!(
            "Scanned the newest {} run rows only; an older run may still match.\n",
            report.search.scanned_rows
        ));
    }
    Some(out)
}
