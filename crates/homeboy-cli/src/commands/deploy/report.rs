//! `homeboy deploy report`: one deploy-completion notification built from one
//! or more deploy results.
//!
//! A CI run often deploys in several invocations (for example external
//! components and a monorepo), each writing its own result file. This command
//! reads them all, classifies the combined outcome, renders version lines and
//! the combined deployment log within a character budget, and delivers the
//! report through the run's notification transport. Delivery is
//! vendor-neutral: the report travels as the ordinary notification argv
//! (`--status` carries the outcome class), so any installed transport can
//! present it.

use std::collections::BTreeSet;
use std::path::PathBuf;

use clap::Args;
use serde::{Deserialize, Serialize};

use homeboy::core::notification_payload::{
    NotifyEventKind, NotifyLink, NotifyPayload, NotifySubject,
};
use homeboy::core::notify::{self, NotifyEvent, NotifyOutcome};

use super::CmdResult;

/// Default body budget: Discord-compatible embeds cap descriptions at 4096
/// characters; the margin leaves room for transport decoration.
const DEFAULT_BUDGET: usize = 4000;

#[derive(Args)]
pub struct DeployReportArgs {
    /// Deploy result files: the JSON envelope `homeboy deploy` writes (for
    /// example the action's `operations-*.json`), or its `data` object
    #[arg(long = "from", value_name = "FILE", num_args = 1..)]
    pub from: Vec<PathBuf>,
    /// What was deployed to, named in the report title (defaults to the project IDs)
    #[arg(long)]
    pub subject: Option<String>,
    /// Link to the run that produced the results
    #[arg(long, value_name = "URL")]
    pub run_url: Option<String>,
    /// The surrounding workflow failed; distinguishes a workflow failure from a deploy failure
    #[arg(long)]
    pub workflow_failed: bool,
    /// Character budget for the report body
    #[arg(long, default_value_t = DEFAULT_BUDGET)]
    pub budget: usize,
    /// Render the report without delivering it
    #[arg(long)]
    pub dry_run: bool,
}

/// The combined outcome of every deploy result the report covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeployReportStatus {
    /// Something shipped and nothing failed.
    Deployed,
    /// A dry run planned deploys.
    DryRun,
    /// Nothing shipped because every candidate was skipped.
    NothingDeployed,
    /// The workflow failed and some components were skipped.
    Misconfigured,
    /// Homeboy reported a deploy failure.
    Failed,
    /// Every deploy succeeded but the surrounding workflow failed.
    WorkflowFailed,
    /// The workflow failed before any deploy produced a result.
    SetupFailed,
    /// Nothing to report: no deploy, plan, skip, or failure.
    NoOp,
}

impl DeployReportStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Deployed => "deployed",
            Self::DryRun => "dry_run",
            Self::NothingDeployed => "nothing_deployed",
            Self::Misconfigured => "misconfigured",
            Self::Failed => "failed",
            Self::WorkflowFailed => "workflow_failed",
            Self::SetupFailed => "setup_failed",
            Self::NoOp => "no_op",
        }
    }

    fn needs_attention(self) -> bool {
        !matches!(self, Self::Deployed | Self::DryRun | Self::NoOp)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeployReport {
    pub status: DeployReportStatus,
    pub title: String,
    pub body: String,
    pub deployed: usize,
    pub planned: usize,
    pub skipped: usize,
    pub failed: usize,
}

#[derive(Serialize)]
pub struct DeployReportOutput {
    pub command: &'static str,
    pub report: DeployReport,
    pub delivered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notification: Option<NotifyOutcome>,
}

/// The fields of one deploy result row the report reads.
#[derive(Debug, Clone, Deserialize)]
struct ReportRow {
    id: String,
    status: String,
    skip_reason: Option<homeboy_deploy::SkipReason>,
    #[serde(default)]
    local_version: Option<String>,
    #[serde(default)]
    previous_version: Option<String>,
    #[serde(default)]
    changes: Vec<ReportChange>,
    #[serde(default)]
    warnings: Vec<String>,
    #[serde(skip)]
    project_id: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ReportChange {
    #[serde(default)]
    text: Option<String>,
}

/// Every deploy result row across the input files, in input order.
#[derive(Debug, Default)]
struct ReportInput {
    rows: Vec<ReportRow>,
    projects: Vec<String>,
    deploy_run_id: Option<String>,
    /// Deploy results read; zero means no deploy produced a result.
    results_read: usize,
    /// An input envelope reported `success: false`.
    command_failed: bool,
}

pub(super) fn run(args: DeployReportArgs) -> CmdResult<DeployReportOutput> {
    let mut input = ReportInput::default();
    for path in &args.from {
        let raw = std::fs::read_to_string(path).map_err(|error| {
            homeboy::core::Error::validation_invalid_argument(
                "from",
                format!("Cannot read deploy result '{}': {error}", path.display()),
                None,
                None,
            )
        })?;
        let value: serde_json::Value = serde_json::from_str(&raw).map_err(|error| {
            homeboy::core::Error::validation_invalid_argument(
                "from",
                format!("Deploy result '{}' is not JSON: {error}", path.display()),
                None,
                None,
            )
        })?;
        input.add(&value).map_err(|error| {
            homeboy::core::Error::validation_invalid_argument(
                "from",
                format!("Deploy result '{}': {error}", path.display()),
                None,
                None,
            )
        })?;
    }

    let report = build_report(
        &input,
        args.subject.as_deref(),
        args.workflow_failed,
        args.budget,
    );
    if report.status == DeployReportStatus::NoOp || args.dry_run {
        return Ok((
            DeployReportOutput {
                command: "deploy.report",
                skipped_reason: Some(if args.dry_run { "dry_run" } else { "no_op" }),
                report,
                delivered: false,
                notification: None,
            },
            0,
        ));
    }

    let run_id = input
        .deploy_run_id
        .clone()
        .unwrap_or_else(|| "deploy-report".to_string());
    let event = report_event(&report, &run_id, args.run_url.as_deref())
        .with_route(homeboy::core::notification_route::current().as_ref());
    let outcome = notify::dispatch(&event);
    let delivered = outcome.delivered;
    Ok((
        DeployReportOutput {
            command: "deploy.report",
            report,
            delivered,
            skipped_reason: outcome.skipped().then_some("transport_skipped"),
            notification: Some(outcome),
        },
        if delivered { 0 } else { 1 },
    ))
}

impl ReportInput {
    /// Read one deploy envelope (or its `data`), single- or multi-project.
    fn add(&mut self, value: &serde_json::Value) -> Result<(), String> {
        self.results_read += 1;
        if value.get("success").and_then(serde_json::Value::as_bool) == Some(false) {
            self.command_failed = true;
        }
        let data = value.get("data").unwrap_or(value);
        if self.deploy_run_id.is_none() {
            self.deploy_run_id = data
                .get("deploy_run_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
        }
        let projects: Vec<&serde_json::Value> = match data.get("projects") {
            Some(serde_json::Value::Array(projects)) => projects.iter().collect(),
            _ => vec![data],
        };
        for project in projects {
            let project_id = project
                .get("project_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let Some(results) = project.get("results") else {
                continue;
            };
            let rows: Vec<ReportRow> =
                serde_json::from_value(results.clone()).map_err(|error| error.to_string())?;
            if !project_id.is_empty() && !self.projects.contains(&project_id) {
                self.projects.push(project_id.clone());
            }
            self.rows.extend(rows.into_iter().map(|mut row| {
                row.project_id = project_id.clone();
                row
            }));
        }
        Ok(())
    }
}

/// Classify the combined outcome and render the report body.
fn build_report(
    input: &ReportInput,
    subject: Option<&str>,
    workflow_failed: bool,
    budget: usize,
) -> DeployReport {
    let deployed: Vec<&ReportRow> = input
        .rows
        .iter()
        .filter(|row| row.status == "deployed")
        .collect();
    let planned = input
        .rows
        .iter()
        .filter(|row| row.status == "planned")
        .count();
    let failed = input
        .rows
        .iter()
        .filter(|row| matches!(row.status.as_str(), "failed" | "applied_unverified"))
        .count();
    // Count actionable skips once even if several invocations report them.
    let skip_lines: BTreeSet<String> = input
        .rows
        .iter()
        .filter(|row| {
            matches!(row.status.as_str(), "skipped" | "unavailable")
                && row.skip_reason != Some(homeboy_deploy::SkipReason::NotDeployable)
        })
        .map(|row| {
            let reason = row.warnings.join("; ");
            format!(
                "- [{}] {}: {}",
                row.project_id,
                row.id,
                if reason.is_empty() {
                    "no reason given"
                } else {
                    &reason
                }
            )
        })
        .collect();
    let skipped = skip_lines.len();

    let subject = subject
        .map(str::to_string)
        .filter(|subject| !subject.trim().is_empty())
        .unwrap_or_else(|| {
            if input.projects.is_empty() {
                "homeboy".to_string()
            } else {
                input.projects.join(", ")
            }
        });
    let any_failure = failed > 0 || input.command_failed;
    let (status, title, body) = if workflow_failed && input.results_read == 0 && !any_failure {
        (
            DeployReportStatus::SetupFailed,
            format!("Deploy did not run: setup failed - {subject}"),
            "The workflow failed before any deploy produced a result, so nothing changed on the server. Investigate the run's setup steps.".to_string(),
        )
    } else if any_failure {
        (
            DeployReportStatus::Failed,
            format!("Deploy failed - {subject}"),
            "Homeboy reported a failure; nothing changed unless listed below.".to_string(),
        )
    } else if workflow_failed && skipped > 0 {
        (
            DeployReportStatus::Misconfigured,
            format!("{skipped} component(s) misconfigured for deploy - {subject}"),
            "Anything listed as updated did deploy and is live. The components below were not attempted because their deploy configuration is incomplete - they stay behind until it is corrected.".to_string(),
        )
    } else if workflow_failed {
        (
            DeployReportStatus::WorkflowFailed,
            format!("Deploy OK, workflow failed - {subject}"),
            "Every Homeboy command succeeded and no component needs deploy configuration or source fixes; a later workflow step failed. The server is in the state listed below - investigate the run, not the deploy.".to_string(),
        )
    } else if planned > 0 && deployed.is_empty() {
        (
            DeployReportStatus::DryRun,
            format!("Deploy planned (dry run) - {subject}"),
            format!("{planned} component(s) would deploy."),
        )
    } else if deployed.is_empty() && skipped > 0 {
        (
            DeployReportStatus::NothingDeployed,
            format!("Nothing deployed - {skipped} component(s) misconfigured"),
            "Homeboy did not attempt these because their deploy configuration is incomplete, so they stay behind until it is corrected.".to_string(),
        )
    } else if deployed.is_empty() {
        (DeployReportStatus::NoOp, String::new(), String::new())
    } else {
        let body = if skipped > 0 {
            format!("{} component(s) updated.", deployed.len())
        } else {
            String::new()
        };
        (
            DeployReportStatus::Deployed,
            format!("Deployed to {subject}"),
            body,
        )
    };

    let mut tail = String::new();
    if !skip_lines.is_empty() {
        tail.push_str(&format!(
            "\n\nNot attempted ({skipped}) - deploy config needs fixing:"
        ));
        for line in &skip_lines {
            tail.push('\n');
            tail.push_str(line);
        }
    }

    // Only a clean deploy that shipped something carries the deployment log.
    let show_log = status == DeployReportStatus::Deployed;
    let lines_budget = budget.saturating_sub(char_len(&body) + char_len(&tail) + 1);
    let lines = deployment_lines(&deployed, show_log, lines_budget);
    let mut text = body;
    if !lines.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&lines);
    }
    text.push_str(&tail);

    DeployReport {
        status,
        title,
        body: text,
        deployed: deployed.len(),
        planned,
        skipped,
        failed,
    }
}

/// Version lines for every deployed result and, with `log`, the combined
/// deployment log: one bullet per shipped changelog entry labelled with its
/// component, exact duplicates dropped. Entries that do not fit `budget`
/// characters are summarised as `+N more (see run)`.
fn deployment_lines(deployed: &[&ReportRow], log: bool, budget: usize) -> String {
    let versions = deployed
        .iter()
        .map(|row| {
            let from = match row.previous_version.as_deref().filter(|v| !v.is_empty()) {
                Some(previous) => format!("{previous} → "),
                None => "-> ".to_string(),
            };
            format!(
                "- {} {from}{}",
                row.id,
                row.local_version.as_deref().unwrap_or("?")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut items: Vec<String> = Vec::new();
    if log {
        for row in deployed {
            for change in &row.changes {
                let text = change
                    .text
                    .as_deref()
                    .unwrap_or_default()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if text.is_empty() {
                    continue;
                }
                let bullet = format!("• {text} ({})", row.id);
                if !items.contains(&bullet) {
                    items.push(bullet);
                }
            }
        }
    }
    if items.is_empty() {
        return versions;
    }
    let render = |shown: usize| {
        let mut out = format!("{versions}\n\n**Deployment log**");
        for item in &items[..shown] {
            out.push('\n');
            out.push_str(item);
        }
        if shown < items.len() {
            out.push_str(&format!("\n+{} more (see run)", items.len() - shown));
        }
        out
    };
    (0..=items.len())
        .rev()
        .map(render)
        .find(|out| char_len(out) <= budget)
        .unwrap_or(versions)
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

/// The notification for a report: the prose half is the report itself; the
/// structured half carries the outcome and the run link.
fn report_event(report: &DeployReport, run_id: &str, run_url: Option<&str>) -> NotifyEvent {
    let kind = if report.status.needs_attention() {
        NotifyEventKind::NeedsAttention
    } else {
        NotifyEventKind::Completed
    };
    let mut payload = NotifyPayload::new(kind, NotifySubject::new("deploy", run_id))
        .with_fact("Report", report.body.clone());
    payload.title = Some(report.title.clone());
    if let Some(url) = run_url.filter(|url| !url.trim().is_empty()) {
        payload = payload.with_link(NotifyLink::new("Run", url).as_primary());
    }
    let mut event = NotifyEvent::lifecycle(kind, run_id, report.status.as_str())
        .with_title(report.title.clone());
    event.body = report.body.clone();
    event.payload = Some(payload);
    event
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn input(envelopes: &[serde_json::Value]) -> ReportInput {
        let mut input = ReportInput::default();
        for envelope in envelopes {
            input.add(envelope).expect("valid deploy result");
        }
        input
    }

    fn deployed(
        id: &str,
        previous: Option<&str>,
        version: &str,
        changes: &[&str],
    ) -> serde_json::Value {
        json!({
            "id": id,
            "status": "deployed",
            "previous_version": previous,
            "local_version": version,
            "changes": changes.iter().map(|text| json!({"version": version, "type": "Fixed", "text": text})).collect::<Vec<_>>(),
        })
    }

    fn envelope(project: &str, results: Vec<serde_json::Value>) -> serde_json::Value {
        json!({"success": true, "data": {"command": "deploy.run", "project_id": project, "results": results}})
    }

    #[test]
    fn deployed_report_has_version_lines_and_deduplicated_combined_log() {
        let input = input(&[
            envelope(
                "site",
                vec![deployed(
                    "theme",
                    Some("1.0.0"),
                    "1.1.0",
                    &["fix  header\n spacing", "add footer"],
                )],
            ),
            envelope(
                "monorepo",
                vec![
                    deployed("plugin", None, "2.0.0", &["add footer", "speed up search"]),
                    deployed("plugin", None, "2.0.0", &["speed up search"]),
                ],
            ),
        ]);
        let report = build_report(&input, Some("example.com"), false, DEFAULT_BUDGET);

        assert_eq!(report.status, DeployReportStatus::Deployed);
        assert_eq!(report.title, "Deployed to example.com");
        assert_eq!(
            report.body,
            "- theme 1.0.0 → 1.1.0\n- plugin -> 2.0.0\n- plugin -> 2.0.0\n\n**Deployment log**\n• fix header spacing (theme)\n• add footer (theme)\n• add footer (plugin)\n• speed up search (plugin)"
        );
    }

    #[test]
    fn deployment_log_is_capped_to_the_budget_with_a_remainder_line() {
        let changes: Vec<String> = (0..50).map(|n| format!("change number {n:02}")).collect();
        let refs: Vec<&str> = changes.iter().map(String::as_str).collect();
        let input = input(&[envelope(
            "site",
            vec![deployed("theme", Some("1.0.0"), "2.0.0", &refs)],
        )]);
        let report = build_report(&input, None, false, 200);

        assert!(char_len(&report.body) <= 200, "{}", report.body);
        let shown = report.body.matches("• ").count();
        assert!(shown > 0 && shown < 50, "{}", report.body);
        assert!(report
            .body
            .ends_with(&format!("\n+{} more (see run)", 50 - shown)));
        assert!(report.body.starts_with(
            "- theme 1.0.0 → 2.0.0\n\n**Deployment log**\n• change number 00 (theme)"
        ));

        // A budget too small for any log keeps the version lines.
        let report = build_report(&input, None, false, 10);
        assert_eq!(report.body, "- theme 1.0.0 → 2.0.0");
    }

    #[test]
    fn classifies_failures_skips_dry_runs_and_no_ops() {
        let skipped = json!({"id": "broken", "status": "skipped", "warnings": ["skipped: missing extension wordpress"]});
        let failed = json!({"id": "theme", "status": "failed", "error": "boom"});

        let report = build_report(
            &input(&[envelope(
                "site",
                vec![deployed("ok", Some("1.0.0"), "1.0.1", &["a"]), failed],
            )]),
            None,
            false,
            DEFAULT_BUDGET,
        );
        assert_eq!(report.status, DeployReportStatus::Failed);
        assert_eq!(report.title, "Deploy failed - site");
        // Version lines still show what shipped; the log is reserved for clean deploys.
        assert_eq!(
            report.body,
            "Homeboy reported a failure; nothing changed unless listed below.\n- ok 1.0.0 → 1.0.1"
        );

        let both = input(&[
            envelope(
                "site",
                vec![deployed("ok", Some("1.0.0"), "1.0.1", &[]), skipped.clone()],
            ),
            envelope("site", vec![skipped.clone()]),
        ]);
        let report = build_report(&both, Some("example.com"), false, DEFAULT_BUDGET);
        assert_eq!(report.status, DeployReportStatus::Deployed);
        assert_eq!(
            report.body,
            "1 component(s) updated.\n- ok 1.0.0 → 1.0.1\n\nNot attempted (1) - deploy config needs fixing:\n- [site] broken: skipped: missing extension wordpress"
        );
        let report = build_report(&both, Some("example.com"), true, DEFAULT_BUDGET);
        assert_eq!(report.status, DeployReportStatus::Misconfigured);
        assert_eq!(
            report.title,
            "1 component(s) misconfigured for deploy - example.com"
        );

        let only_skip = input(&[envelope("site", vec![skipped])]);
        let report = build_report(&only_skip, None, false, DEFAULT_BUDGET);
        assert_eq!(report.status, DeployReportStatus::NothingDeployed);
        assert_eq!(
            report.title,
            "Nothing deployed - 1 component(s) misconfigured"
        );

        let plan = input(&[
            json!({"command": "deploy.run", "project_id": "site", "results": [
                {"id": "theme", "status": "planned", "previous_version": "1.0.0", "local_version": "1.1.0"}
            ]}),
        ]);
        let report = build_report(&plan, None, false, DEFAULT_BUDGET);
        assert_eq!(report.status, DeployReportStatus::DryRun);
        assert_eq!(report.title, "Deploy planned (dry run) - site");
        assert_eq!(report.body, "1 component(s) would deploy.");

        let informational_skip = input(&[envelope(
            "site",
            vec![json!({
                "id": "docs", "status": "skipped", "skip_reason": "not_deployable"
            })],
        )]);
        let report = build_report(&informational_skip, None, false, DEFAULT_BUDGET);
        assert_eq!(report.status, DeployReportStatus::NoOp);
        let report = build_report(&informational_skip, None, true, DEFAULT_BUDGET);
        assert_eq!(report.status, DeployReportStatus::WorkflowFailed);
        let report = build_report(&ReportInput::default(), None, true, DEFAULT_BUDGET);
        assert_eq!(report.status, DeployReportStatus::SetupFailed);
        let report = build_report(
            &input(&[json!({"success": false, "error": {"message": "no components"}})]),
            None,
            false,
            DEFAULT_BUDGET,
        );
        assert_eq!(report.status, DeployReportStatus::Failed);
    }

    #[test]
    fn reads_multi_project_results() {
        let input = input(&[
            json!({"success": true, "data": {"command": "deploy.multi", "projects": [
                {"project_id": "a", "results": [deployed("x", Some("1.0.0"), "1.0.1", &[])]},
                {"project_id": "b", "results": [deployed("y", None, "0.1.0", &[])]},
            ]}}),
        ]);
        let report = build_report(&input, None, false, DEFAULT_BUDGET);
        assert_eq!(report.title, "Deployed to a, b");
        assert_eq!(report.body, "- x 1.0.0 → 1.0.1\n- y -> 0.1.0");
    }

    #[test]
    fn report_event_carries_outcome_class_title_body_and_run_link() {
        let input = input(&[envelope(
            "site",
            vec![deployed("x", Some("1.0.0"), "1.0.1", &[])],
        )]);
        let report = build_report(&input, None, false, DEFAULT_BUDGET);
        let event = report_event(&report, "deploy-1", Some("https://ci.example/run/1"));
        assert_eq!(event.status, "deployed");
        assert_eq!(event.title, "Deployed to site");
        assert_eq!(event.body, "- x 1.0.0 → 1.0.1");
        let payload = event.payload.expect("payload");
        assert_eq!(payload.links[0].url, "https://ci.example/run/1");
        assert!(payload.links[0].primary);
    }
}
