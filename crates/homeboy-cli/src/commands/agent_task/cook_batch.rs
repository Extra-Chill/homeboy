//! `agent-task fanout cook-batch` and `agent-task batch-prepare`.
//!
//! A cook-batch is a `homeboy/workflow/v1` instance. This module only compiles
//! the operator's one-line batch into that definition and admits it; the
//! workflow driver runs it. The definition has three steps:
//!
//! - `preflight` runs `agent-task batch-preflight`: the single-Cook gate
//!   preflight, once for the batch. It runs inside the admitted instance, so a
//!   slow Lab readiness check never delays admission or loses the submission
//!   (#19514), and its failure is the instance's own durable step failure.
//! - `prepare` runs `agent-task batch-prepare`: it resolves the base once,
//!   names each child's branch and worktree, renders each child's prompt, and
//!   transfers the base commit to the Lab runner once so every child installs
//!   it from the runner's object cache instead of shipping its own bundle.
//! - `cook` needs both, fans out one `agent-task cook` per child, at most
//!   `--max-concurrency` at a time, and its `join` decides the batch outcome.
//!
//! Status, per-child progress, and cancellation are the workflow's own
//! (`homeboy workflow status <instance>` / `homeboy workflow cancel <instance>`).
//! `homeboy agent-task status|diagnose <instance>` rolls every declared child
//! up from those same records: its run and verdict, or `never_started` with
//! the reason it never got a run record.

use homeboy_engine_primitives::identifier::{slugify, SlugStyle};
use homeboy_engine_primitives::text::short_sha;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use homeboy::core::workflow::definition::Join;
use homeboy::core::workflow::{WorkflowDefinition, WORKFLOW_SCHEMA};
use homeboy::core::worktree_provider::native_handle_for_branch;
use homeboy::core::{Error, Result};
use serde_json::{json, Value};

use crate::cli_surface::Placement;

use super::super::CmdResult;
use super::args::{
    AgentTaskBatchPreflightArgs, AgentTaskBatchPrepareArgs, AgentTaskFanoutArgs,
    AgentTaskFanoutCommand, AgentTaskFanoutCookBatchArgs, CookBatchJoin,
};
use super::default_branch::{resolve_default_branch, DefaultBranchRequest};

pub const COOK_BATCH_SCHEMA: &str = "homeboy/agent-task-cook-batch/v1";
pub const BATCH_PREPARE_SCHEMA: &str = "homeboy/agent-task-batch-prepare/v1";
pub const BATCH_PREFLIGHT_SCHEMA: &str = "homeboy/agent-task-batch-preflight/v1";
pub const COOK_BATCH_STATUS_SCHEMA: &str = "homeboy/agent-task-cook-batch-status/v1";
const COOK_BATCH_WORKFLOW_ID: &str = "cook-batch";

pub(super) fn fanout(args: AgentTaskFanoutArgs) -> CmdResult<Value> {
    fanout_with_placement(args, Placement::Auto)
}

pub(crate) fn fanout_with_placement(
    args: AgentTaskFanoutArgs,
    placement: Placement,
) -> CmdResult<Value> {
    match args.command {
        AgentTaskFanoutCommand::CookBatch(args) => cook_batch(*args, placement),
    }
}

/// The variables `--prompt-template` substitutes, in `{name}` form. One owner
/// for rendering, validation, and the error that lists them.
const PROMPT_TEMPLATE_VARIABLES: [&str; 5] =
    ["issue_url", "issue_ref", "repo", "branch", "worktree"];

/// Reject a cook-batch whose inputs are statically invalid: its issues, its
/// `--prompt-template` variables, its `--join`, and the compiled workflow plan.
/// It reads only the invocation and local files, so the controller runs it
/// before placement preflight or any Lab handoff and fails in seconds (#19557).
pub(crate) fn validate_static(args: &AgentTaskFanoutCookBatchArgs) -> Result<()> {
    if args.manifest.is_some() && args.repo.is_none() {
        return Err(Error::validation_missing_argument(vec![
            "--repo is required with --manifest".into(),
        ]));
    }
    if let Some(template) = &args.prompt_template {
        validate_prompt_template(template)?;
    }
    let mut planned = args.clone();
    planned.repo.get_or_insert_with(|| "repo".to_string());
    let definition = compile(&planned, Placement::Auto, None)?;
    let child_count = batch_child_count(&definition, args.issues.len());
    if let CookBatchJoin::MinSucceeded(min) = args.join {
        if min as usize > child_count {
            return Err(Error::validation_invalid_argument(
                "join",
                format!("--join {min} needs more children than the {child_count} tasks given"),
                Some(min.to_string()),
                None,
            ));
        }
    }
    super::super::workflow::validate(&definition)
}

/// Reject a `{{...}}` reference in `--prompt-template`: the workflow engine
/// would treat it as an unknown step reference. Single-brace text that is not
/// a variable stays in the prompt as written.
fn validate_prompt_template(template: &str) -> Result<()> {
    let Some(reference) = template.find("{{").and_then(|start| {
        template[start..]
            .find("}}")
            .map(|end| &template[start..start + end + 2])
    }) else {
        return Ok(());
    };
    let variables = PROMPT_TEMPLATE_VARIABLES
        .iter()
        .map(|name| format!("{{{name}}}"))
        .collect::<Vec<_>>()
        .join(", ");
    Err(Error::validation_invalid_argument(
        "prompt-template",
        format!(
            "unknown prompt template variable `{reference}`; --prompt-template substitutes {variables}"
        ),
        Some(template.to_string()),
        Some(vec![format!(
            "Use single braces, for example `Fix {{issue_url}} on {{branch}}`. Valid variables: {variables}."
        )]),
    ))
}

/// Substitute each `PROMPT_TEMPLATE_VARIABLES` entry with its value.
fn render_prompt_template(template: &str, values: [&str; 5]) -> String {
    PROMPT_TEMPLATE_VARIABLES
        .iter()
        .zip(values)
        .fold(template.to_string(), |prompt, (name, value)| {
            prompt.replace(&format!("{{{name}}}"), value)
        })
}

fn cook_batch(mut args: AgentTaskFanoutCookBatchArgs, placement: Placement) -> CmdResult<Value> {
    validate_static(&args)?;
    let children = parse_issues(&args.issues)?;
    let selection = match args.repo.as_deref() {
        Some(repo) => repo.to_string(),
        None => {
            let repositories = children
                .iter()
                .map(|issue| {
                    issue
                        .key
                        .split('#')
                        .next()
                        .expect("issue key")
                        .to_ascii_lowercase()
                })
                .collect::<BTreeSet<_>>();
            if repositories.len() != 1 {
                return Err(Error::validation_invalid_argument(
                    "repo",
                    "cannot infer --repo: every issue URL must belong to one GitHub repository; pass --repo explicitly",
                    None,
                    None,
                ));
            }
            repositories.into_iter().next().expect("one repository")
        }
    };
    if !args.cook.gates.has_deterministic_gate() && !args.cook.repro.is_declared() {
        return Err(Error::validation_invalid_argument(
            "verify",
            "every cook-batch child needs a deterministic gate: pass --verify, --verify-file, --private-verify, --private-verify-file, --verify-bench, --repro, or --repro-file",
            None,
            None,
        ));
    }
    // Every child shares these gates and the Cook spine rejects a reviewer-
    // unsafe one; reject it here, file gates included, before any wave work
    // exists (#15672).
    let mut visible = args.cook.gates.clone();
    visible.snapshot_file_inputs()?;
    homeboy::agents::agent_task_service::validate_reviewer_visible_gates(
        visible
            .visible_programs()?
            .iter()
            .map(|(flag, program)| (*flag, program.as_str())),
        None,
    )?;
    let mut repro = args.cook.repro.clone();
    repro.snapshot_file_inputs()?;
    homeboy::agents::agent_task_service::validate_reviewer_visible_gates(
        repro
            .programs()?
            .iter()
            .map(|(flag, program)| (*flag, program.as_str())),
        None,
    )?;
    let (_, component) = super::run::cook_repository_names_for_selection(&selection)?;
    args.repo = Some(component.clone());
    let placement = child_placement(&args, placement, resolve_child_preflight)?;
    let bundle_runner = match placement {
        Placement::Lab | Placement::LabOrLocal => lab_runner()?,
        Placement::Auto | Placement::Local => None,
    };
    if super::run::cook_component_path_for_repository_name(&component)?.is_none() {
        return Err(Error::validation_invalid_argument(
            "repo",
            "Cook gate preflight requires a repository checkout",
            Some(selection),
            None,
        ));
    }
    // Gate preflight is the workflow's `preflight` step: neither preview nor
    // admission waits on a Lab readiness check (#19514). Selecting extension
    // inputs is local and pins the same inputs for that step and every child.
    let mut gates: homeboy::agents::agent_task_gate::VerifyGateOptions = visible.into();
    repro.apply_to(&mut gates);
    gates.select_extension_inputs()?;
    args.cook.gates.gate_extension_inputs = gates.gate_environment.extension_inputs;
    let definition = compile(&args, placement, bundle_runner.as_deref())?;
    super::super::workflow::validate(&definition)?;
    let instance = definition.instance_id(&BTreeMap::new(), args.fanout_id.as_deref());
    let notification_resolution = homeboy::core::notification_route::current_resolution();
    if !args.run_plan {
        let children = batch_child_count(&definition, children.len());
        let noun = if children == 1 { "cook" } else { "cooks" };
        let summary = format!(
            "Plan only: nothing admitted. Re-run with --run-plan to start {children} {noun}."
        );
        eprintln!("{summary}");
        return Ok((
            json!({
                "schema": COOK_BATCH_SCHEMA,
                "status": "plan_only",
                "summary": summary,
                "mode": "preview",
                "instance": instance,
                "children": children,
                "max_parallel": cook_step(&definition).max_parallel,
                "join": cook_step(&definition).join,
                "bundle_runner": bundle_runner,
                "notification_resolution": notification_resolution,
                "workflow": definition,
                "run_command": "re-run this command with --run-plan to admit the workflow",
            }),
            0,
        ));
    }
    let (mut view, code) = super::super::workflow::admit(
        &definition,
        &BTreeMap::new(),
        args.fanout_id.as_deref(),
        false,
        "agent-task fanout cook-batch",
    )?;
    view["schema"] = json!(COOK_BATCH_SCHEMA);
    if let Some(instance) = view["instance"].as_str() {
        view["batch_status_command"] =
            json!(format!("homeboy agent-task status --batch {instance}"));
    }
    view["notification_resolution"] = json!(notification_resolution);
    view["ship_command"] = json!(ship_command(view["instance"].as_str().unwrap_or(&instance)));
    Ok((view, code))
}

/// The placement every child Cook runs with. An auto batch resolves it through
/// the same preflight a single `agent-task cook --placement auto` takes; when
/// that selects Lab (ready, or queued for Lab admission) the children are
/// pinned to Lab, so none of them falls back to controller execution. Only an
/// explicit `--placement local` authorizes controller-local children (#20151).
fn child_placement(
    args: &AgentTaskFanoutCookBatchArgs,
    placement: Placement,
    resolve: impl FnOnce(
        &crate::cli_surface::Cli,
    ) -> Result<
        homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult,
    >,
) -> Result<Placement> {
    if placement != Placement::Auto {
        return Ok(placement);
    }
    let preflight = resolve(&child_cook_cli(args, placement)?)?;
    Ok(
        if preflight.placement.selected == homeboy_lab_contract::EffectiveExecutionPlacement::Lab {
            Placement::Lab
        } else {
            placement
        },
    )
}

/// A child Cook as one `agent-task cook` invocation: the batch's resolved repo
/// and the Cook options every child inherits.
fn child_cook_cli(
    args: &AgentTaskFanoutCookBatchArgs,
    placement: Placement,
) -> Result<crate::cli_surface::Cli> {
    use clap::Parser;
    let placement = placement_name(placement);
    let repo = args.repo.as_deref().unwrap_or_default();
    let argv = [
        "homeboy",
        "--placement",
        placement.as_str(),
        "agent-task",
        "cook",
        "--repo",
        repo,
        "--prompt",
        "cook-batch child",
    ];
    let mut cli = crate::cli_surface::Cli::try_parse_from(argv).map_err(|error| {
        Error::internal_unexpected(format!("cook-batch child Cook does not parse: {error}"))
    })?;
    let crate::cli_surface::Commands::AgentTask(super::AgentTaskArgs {
        command: super::AgentTaskCommand::Cook(cook),
    }) = &mut cli.command
    else {
        unreachable!("argv names agent-task cook");
    };
    cook.dispatch.cook = args.cook.clone();
    Ok(cli)
}

/// Live placement resolution for a child Cook, the resolver a single Cook's
/// CLI invocation captures.
fn resolve_child_preflight(
    cli: &crate::cli_surface::Cli,
) -> Result<homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult> {
    let argv = vec!["homeboy".to_string()];
    let input = crate::commands::utils::resource_policy::parsed_command_preflight_input(cli, &argv);
    crate::cli_runtime::resolve_live_parsed_command_preflight(cli, argv, input)
}

/// The Lab runner the children are placed on, whose workspace bundle the
/// batch prepares once.
fn lab_runner() -> Result<Option<String>> {
    if let Some(runner) = homeboy::core::parsed_command_preflight::captured_result()
        .and_then(|preflight| preflight.placement.runner)
    {
        return Ok(Some(runner.runner_id));
    }
    homeboy::runner::resolve_default_lab_runner()
}

/// Compile a cook-batch invocation into its workflow definition.
pub(super) fn compile(
    args: &AgentTaskFanoutCookBatchArgs,
    placement: Placement,
    bundle_runner: Option<&str>,
) -> Result<WorkflowDefinition> {
    let mut prepare = vec![
        "agent-task".to_string(),
        "batch-prepare".to_string(),
        "--repo".to_string(),
        args.repo.clone().ok_or_else(|| {
            Error::validation_missing_argument(vec![
                "--repo must be resolved before compiling a cook-batch".to_string(),
            ])
        })?,
        "--branch-prefix".to_string(),
        args.branch_prefix.clone(),
    ];
    for (flag, value) in [
        ("--base", args.base.as_ref()),
        ("--prompt-template", args.prompt_template.as_ref()),
        (
            "--bundle-runner",
            bundle_runner.map(str::to_string).as_ref(),
        ),
    ] {
        if let Some(value) = value {
            prepare.extend([flag.to_string(), value.clone()]);
        }
    }
    let mut per_task_after = false;
    let (foreach, task_url) = if let Some(path) = &args.manifest {
        let mut children = super::cook_batch_manifest::snapshot(
            path,
            &args.branch_prefix,
            args.repo.as_deref().expect("resolved --repo"),
        )?;
        // A child's own prerequisites join the batch-wide `--after` ones.
        per_task_after = children.iter().any(|child| child.get("after").is_some());
        if per_task_after {
            let shared = args
                .cook
                .after
                .iter()
                .map(|after| after.reference().to_string());
            for child in &mut children {
                let mut after: Vec<String> = shared.clone().collect();
                for own in child["after"].as_array().into_iter().flatten() {
                    let own = own.as_str().unwrap_or_default().to_string();
                    if !after.contains(&own) {
                        after.push(own);
                    }
                }
                child["after"] = json!(after);
            }
        }
        prepare.push("--base-only".into());
        (json!(children), "{{item.task_url}}")
    } else {
        for (url, prompt) in issue_prompt_files(&args.issue_prompt_files, &args.issues)? {
            prepare.extend(["--issue-prompt".to_string(), format!("{url}={prompt}")]);
        }
        prepare.extend(args.issues.iter().cloned());
        (
            json!("{{steps.prepare.output/children}}"),
            "{{item.issue_url}}",
        )
    };

    let mut cook = args.cook.child_flags()?;
    let mut preflight = vec![
        "agent-task".to_string(),
        "batch-preflight".to_string(),
        "--repo".to_string(),
        args.repo.clone().expect("resolved --repo"),
    ];
    if let Some(runner) = bundle_runner {
        preflight.extend(["--lab-runner".to_string(), runner.to_string()]);
    }
    if let Some(base) = &args.base {
        preflight.extend(["--base".to_string(), base.clone()]);
    }
    preflight.extend(flag_argv(&cook)?);
    cook.extend([
        ("repo".into(), json!(args.repo)),
        ("task-url".into(), json!(task_url)),
        ("prompt".into(), json!("{{item.prompt}}")),
        // Each child derives its worktree handle from `--head`, so no batch
        // input can disagree with it (#20064).
        ("head".into(), json!("{{item.branch}}")),
        ("base".into(), json!("{{steps.prepare.output/base}}")),
    ]);
    if per_task_after {
        cook.insert("after".into(), json!("{{item.after}}"));
    }
    if placement != Placement::Auto {
        cook.insert("placement".into(), json!(placement_name(placement)));
    }
    // Each child exports its own lane, exactly as `agent-task cook --priority`.
    if let Some(priority) = &args.priority {
        cook.insert("priority".into(), json!(priority));
    }

    let max_parallel = args
        .max_concurrency
        .map(|max| max as usize)
        .or(homeboy::core::defaults::load_config()
            .agent_task
            .max_batch_concurrency)
        .unwrap_or(homeboy::core::defaults::DEFAULT_AGENT_TASK_MAX_BATCH_CONCURRENCY)
        .max(1);
    let definition = json!({
        "schema": WORKFLOW_SCHEMA,
        "id": COOK_BATCH_WORKFLOW_ID,
        // Credentials a child's provider reads are secret references the
        // daemon resolves when each step spawns, never inherited values.
        "env": { "secrets": args.cook.secret_env },
        "budget": args.max_duration.map(|seconds| json!({ "deadline": format!("{seconds}s") })),
        "steps": [
            { "id": "preflight", "homeboy": preflight },
            { "id": "prepare", "homeboy": prepare },
            {
                "id": "cook",
                "needs": ["preflight", "prepare"],
                "foreach": foreach,
                "max_parallel": max_parallel,
                "join": Value::from(match args.join {
                    CookBatchJoin::All => Join::All,
                    CookBatchJoin::Any => Join::Any,
                    CookBatchJoin::MinSucceeded(min) => Join::MinSucceeded(min),
                }),
                "cook": cook,
            },
        ],
    });
    let mut definition = definition;
    if args.manifest.is_some() {
        definition["steps"][2]["literal_prompt"] = json!(true);
    }
    if definition["budget"].is_null() {
        definition.as_object_mut().expect("object").remove("budget");
    }
    WorkflowDefinition::from_value(definition)
}

/// The `foreach` step of a cook-batch definition that runs the child Cooks.
fn cook_step(
    definition: &WorkflowDefinition,
) -> &homeboy::core::workflow::definition::StepDefinition {
    definition
        .steps
        .iter()
        .find(|step| step.id == "cook")
        .expect("a cook-batch definition has a cook step")
}

/// The Cook flags as the argv of a `homeboy` step: the same flag forms a
/// workflow `cook` step renders for each child.
fn flag_argv(flags: &serde_json::Map<String, Value>) -> Result<Vec<String>> {
    let mut argv = Vec::new();
    for (key, value) in flags {
        let flag = format!("--{key}");
        match value {
            Value::Bool(true) => argv.push(flag),
            Value::Bool(false) | Value::Null => {}
            Value::String(text) => argv.extend([flag, text.clone()]),
            Value::Number(number) => argv.extend([flag, number.to_string()]),
            Value::Array(values) => {
                for value in values {
                    let value = match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    argv.extend([flag.clone(), value]);
                }
            }
            Value::Object(_) => {
                return Err(Error::internal_unexpected(format!(
                    "cook-batch Cook flag `{key}` cannot be an object"
                )))
            }
        }
    }
    Ok(argv)
}

fn batch_child_count(definition: &WorkflowDefinition, issue_count: usize) -> usize {
    cook_step(definition)
        .foreach
        .as_ref()
        .and_then(Value::as_array)
        .map_or(issue_count, Vec::len)
}

fn placement_name(placement: Placement) -> String {
    clap::ValueEnum::to_possible_value(&placement)
        .expect("placement has a clap value")
        .get_name()
        .to_string()
}

/// One GitHub issue of a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IssueRef {
    url: String,
    repo: String,
    number: String,
    key: String,
}

impl IssueRef {
    fn parse(url: &str) -> Result<Self> {
        let trimmed = url.trim();
        let invalid = |message: &str| {
            Error::validation_invalid_argument("issues", message, Some(trimmed.to_string()), None)
        };
        let (prefix, number_part) = trimmed
            .split_once("/issues/")
            .ok_or_else(|| invalid("cook-batch issue inputs must be GitHub issue URLs"))?;
        let number = number_part
            .split(['/', '?', '#'])
            .next()
            .unwrap_or_default();
        if number.is_empty() || !number.chars().all(|ch| ch.is_ascii_digit()) {
            return Err(invalid(
                "GitHub issue URL is missing a numeric issue number",
            ));
        }
        let repository = prefix
            .strip_prefix("https://github.com/")
            .ok_or_else(|| invalid("cook-batch issue inputs must be GitHub issue URLs"))?;
        let mut segments = repository.split('/');
        let owner = segments.next().unwrap_or_default();
        let repo = segments.next().unwrap_or_default();
        if owner.is_empty() || repo.is_empty() || segments.next().is_some() {
            return Err(invalid("GitHub issue URL is missing its owner/repo"));
        }
        Ok(Self {
            url: trimmed.to_string(),
            repo: repo.to_string(),
            number: number.to_string(),
            key: format!("{owner}/{repo}#{number}"),
        })
    }
}

fn parse_issues(issues: &[String]) -> Result<Vec<IssueRef>> {
    let mut seen = BTreeSet::new();
    issues
        .iter()
        .map(|url| {
            let issue = IssueRef::parse(url)?;
            if !seen.insert(issue.key.clone()) {
                return Err(Error::validation_invalid_argument(
                    "issues",
                    "duplicate issue URLs are not allowed in one cook-batch",
                    Some(url.clone()),
                    None,
                ));
            }
            Ok(issue)
        })
        .collect()
}

/// Split one `ISSUE_URL=VALUE` per-child entry and bind it to a batch issue.
fn issue_entry<'a>(
    flag: &str,
    entry: &'a str,
    issues: &[IssueRef],
) -> Result<(&'a str, &'a str, String)> {
    let invalid = |problem: &str| {
        Error::validation_invalid_argument(flag, problem, Some(entry.to_string()), None)
    };
    let (url, value) = entry
        .split_once('=')
        .ok_or_else(|| invalid("expected ISSUE_URL=VALUE"))?;
    let key = IssueRef::parse(url)?.key;
    if !issues.iter().any(|issue| issue.key == key) {
        return Err(invalid("names an issue that is not part of this batch"));
    }
    Ok((url, value, key))
}

/// Snapshot each `--issue-prompt-file ISSUE_URL=PATH` into its prompt text.
fn issue_prompt_files(entries: &[String], issues: &[String]) -> Result<Vec<(String, String)>> {
    let issues = parse_issues(issues)?;
    let mut seen = BTreeSet::new();
    entries
        .iter()
        .map(|entry| {
            let (url, path, key) = issue_entry("issue-prompt-file", entry, &issues)?;
            if !seen.insert(key) {
                return Err(Error::validation_invalid_argument(
                    "issue-prompt-file",
                    "each issue takes one prompt file",
                    Some(entry.clone()),
                    None,
                ));
            }
            let prompt = std::fs::read_to_string(path)
                .map_err(|error| Error::internal_io(error.to_string(), Some(path.to_string())))?;
            Ok((url.to_string(), prompt))
        })
        .collect()
}

/// `agent-task batch-prepare`: plan every child of a batch once.
pub(super) fn batch_prepare(args: AgentTaskBatchPrepareArgs) -> CmdResult<Value> {
    let issues = if args.base_only {
        Vec::new()
    } else {
        parse_issues(&args.issues)?
    };
    let mut issue_prompts = BTreeMap::new();
    for entry in &args.issue_prompts {
        let (_, prompt, key) = issue_entry("issue-prompt", entry, &issues)?;
        issue_prompts.insert(key, prompt.to_string());
    }
    let (repository, component) = super::run::cook_repository_names_for_selection(&args.repo)?;
    let path =
        super::run::cook_component_path_for_repository_name(&component)?.ok_or_else(|| {
            Error::validation_invalid_argument(
                "repo",
                format!("--repo `{}` has no registered checkout", args.repo),
                Some(args.repo.clone()),
                None,
            )
        })?;
    let resolution = resolve_default_branch(
        DefaultBranchRequest {
            explicit_base: args.base.as_deref(),
            explicit_from: None,
            workspace: None,
            component: Some(&path),
            destination: None,
            remote_url: None,
        },
        None,
    )?;
    // Resolve the base once: every child is cut from this exact commit.
    let _ = homeboy_core::git::run_git_trimmed(
        &path,
        &["fetch", "--quiet", "origin", &resolution.base],
    );
    let base_sha = homeboy_core::git::run_git_trimmed(
        &path,
        &["rev-parse", &format!("{}^{{commit}}", resolution.from)],
    )?;

    let children = issues
        .iter()
        .map(|issue| {
            let branch = format!(
                "{}/issue-{}-{}",
                args.branch_prefix.trim_matches('/'),
                issue.number,
                slugify(&issue.repo, SlugStyle::CookBatch)
            );
            // Children receive the resolved component as --repo, not the owning remote.
            let worktree = native_handle_for_branch(&component, &branch)?;
            let prompt = match &args.prompt_template {
                _ if issue_prompts.contains_key(&issue.key) => issue_prompts[&issue.key].clone(),
                Some(template) => render_prompt_template(
                    template,
                    [&issue.url, &issue.key, &repository, &branch, &worktree],
                ),
                None => default_task_prompt(&issue.url),
            };
            Ok(json!({
                "issue_url": issue.url,
                "issue_ref": issue.key,
                "branch": branch,
                "worktree": worktree,
                "prompt": prompt,
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    let bundle = match &args.bundle_runner {
        Some(runner) => prepare_workspace_bundle(runner, &path, &base_sha),
        None => {
            json!({ "status": "not_applicable", "reason": "the children are not placed on a Lab runner" })
        }
    };
    Ok((
        json!({
            "schema": BATCH_PREPARE_SCHEMA,
            "repo": repository,
            "component": component,
            "base": resolution.base,
            "base_sha": base_sha,
            "default_branch_resolution": resolution,
            "children": children,
            "workspace_bundle": bundle,
        }),
        0,
    ))
}

/// `agent-task batch-preflight`: the batch's gate preflight, run once as the
/// workflow's `preflight` step. It is the single-Cook admission preflight; its
/// passing Lab readiness checks are reused for this instance (#20123), so a
/// resumed or retried step does not queue them again.
pub(super) fn batch_preflight(args: AgentTaskBatchPreflightArgs) -> CmdResult<Value> {
    let (_, component) = super::run::cook_repository_names_for_selection(&args.repo)?;
    let workspace =
        super::run::cook_component_path_for_repository_name(&component)?.ok_or_else(|| {
            Error::validation_invalid_argument(
                "repo",
                "Cook gate preflight requires a repository checkout",
                Some(args.repo.clone()),
                None,
            )
        })?;
    let mut visible = args.cook.gates.clone();
    visible.snapshot_file_inputs()?;
    let mut repro = args.cook.repro.clone();
    repro.snapshot_file_inputs()?;
    let mut gates: homeboy::agents::agent_task_gate::VerifyGateOptions = visible.into();
    repro.apply_to(&mut gates);
    gates.gate_environment.lab_runner = args.lab_runner.clone();
    let instance = std::env::var(homeboy::core::daemon::workflow_job::WORKFLOW_INSTANCE_ENV).ok();
    let _reuse = instance.as_deref().map(|instance| {
        homeboy::agents::agent_task_gate::preflight_reuse::enter_cook_scope(instance, None)
    });
    super::run::preflight_resolved_cook_gates(&mut gates, Path::new(&workspace))?;
    // Run the shared gates on the batch base once, before fan-out, so no child
    // spends provider time on a gate that is already red there (#16888).
    let resolution = resolve_default_branch(
        DefaultBranchRequest {
            explicit_base: args.base.as_deref(),
            explicit_from: None,
            workspace: None,
            component: Some(&workspace),
            destination: None,
            remote_url: None,
        },
        None,
    )?;
    let _ = homeboy_core::git::run_git_trimmed(
        &workspace,
        &["fetch", "--quiet", "origin", &resolution.base],
    );
    let base_sha = super::run_preview::check_gates_base_sha(&workspace, &resolution.base)?;
    let base_check = super::run_preview::check_cook_gates_on_base(
        &workspace,
        &gates,
        &resolution.base,
        &base_sha,
    )?;
    Ok((
        json!({
            "schema": BATCH_PREFLIGHT_SCHEMA,
            "status": "passed",
            "component": component,
            "lab_runner": gates.gate_environment.lab_runner,
            "base_check": base_check,
        }),
        0,
    ))
}

/// Transfer the batch's base commit to the Lab runner once. Every child at
/// that commit then installs it from the runner's object cache instead of
/// shipping its own bundle (#15677). A failure here costs only the reuse:
/// each child still transfers its own bundle.
fn prepare_workspace_bundle(runner: &str, repository: &Path, base_sha: &str) -> Value {
    let staging = match tempfile::Builder::new()
        .prefix("homeboy-batch-bundle-")
        .tempdir()
    {
        Ok(staging) => staging,
        Err(error) => return bundle_failure(runner, base_sha, error.to_string()),
    };
    let checkout: PathBuf = staging
        .path()
        .join(format!("base-{}", short_sha(&base_sha)));
    let checkout_arg = checkout.display().to_string();
    if let Err(error) = homeboy_core::git::run_git_trimmed(
        repository,
        &[
            "worktree",
            "add",
            "--detach",
            "--quiet",
            &checkout_arg,
            base_sha,
        ],
    ) {
        return bundle_failure(runner, base_sha, error.message);
    }
    let synced = homeboy::runner::runners::sync_workspace(
        runner,
        homeboy::runner::runners::RunnerWorkspaceSyncOptions {
            path: checkout_arg.clone(),
            mode: homeboy::runner::runners::RunnerWorkspaceSyncMode::SnapshotGit,
            controller_routed_git: false,
            changed_since_base: None,
            git_fetch_refs: Vec::new(),
            snapshot_includes: Vec::new(),
            exact_snapshot: false,
            allow_dirty_lab_workspace: false,
            validation_dependency_ids: None,
            run_isolation_token: None,
        },
        &homeboy::runner::runners::WorkspaceControl::default(),
    );
    let _ = homeboy_core::git::run_git_trimmed(
        repository,
        &["worktree", "remove", "--force", &checkout_arg],
    );
    match synced {
        Ok((output, _)) => json!({
            "status": "prepared",
            "runner": runner,
            "source_sha": base_sha,
            "remote_path": output.remote_path,
            "transfer": output.materialization_plan.controller_git_bundle,
        }),
        Err(error) => bundle_failure(runner, base_sha, error.message),
    }
}

fn bundle_failure(runner: &str, base_sha: &str, error: String) -> Value {
    json!({
        "status": "failed",
        "runner": runner,
        "source_sha": base_sha,
        "error": homeboy::core::redaction::redact_string(&error),
    })
}

/// Whether an `agent-task status`/`diagnose` or `runs show` id names a
/// workflow instance.
/// A workflow cook item's run id (`wf-…-cook-i1-n3-a1`) is the Cook id it
/// launched: once that Cook has a durable run record it reads as the Cook,
/// whether or not the workflow instance is still live (#17758).
pub(crate) fn is_workflow_instance(id: &str) -> bool {
    id.starts_with("wf-") && !names_durable_cook(id)
}

fn names_durable_cook(id: &str) -> bool {
    use homeboy::agents::agent_task_lifecycle;
    agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
        .and_then(|store| agent_task_lifecycle::run_record_exists_resolved_in_store(&store, id))
        .unwrap_or(false)
}

/// `agent-task status|diagnose <wf-id>`: read the instance's durable
/// projection, without starting or waiting on the daemon, and roll its
/// children up.
pub(crate) fn batch_rollup_from_store(instance: &str, operation: &str) -> CmdResult<Value> {
    batch_or_child_rollup(
        instance,
        operation,
        homeboy::core::daemon::workflow_job::read_workflow_status,
    )
}

fn batch_or_child_rollup(
    instance: &str,
    operation: &str,
    mut read_workflow: impl FnMut(&str) -> Result<Value>,
) -> CmdResult<Value> {
    if let Some((parent, _)) = instance.rsplit_once("-cook-i") {
        let (batch, code) = batch_rollup(parent, operation, &mut read_workflow)?;
        if let Some(child) = batch["children"]
            .as_array()
            .and_then(|children| children.iter().find(|child| child["child_id"] == instance))
        {
            return Ok((child.clone(), code));
        }
    }
    batch_rollup(instance, operation, read_workflow)
}

/// The per-child rollup of a cook-batch instance, built only from the
/// workflow's durable item records and each child's lifecycle record. Every
/// declared child is listed; a child with no run record is `never_started`
/// with the reason.
pub(super) fn batch_rollup(
    instance: &str,
    operation: &str,
    read_workflow: impl FnOnce(&str) -> Result<Value>,
) -> CmdResult<Value> {
    let view = read_workflow(instance)?;
    require_cook_batch(instance, &view)?;
    let mut rollup = batch_status_view(&view);
    rollup["operation"] = json!(operation);
    Ok((rollup, 0))
}

fn require_cook_batch(instance: &str, view: &Value) -> Result<()> {
    if view["workflow"] != COOK_BATCH_WORKFLOW_ID {
        return Err(Error::validation_invalid_argument(
            "run_id",
            format!(
                "`{instance}` is a `{}` workflow, not a cook-batch; read it with `homeboy runs show {instance}`",
                view["workflow"].as_str().unwrap_or("unknown")
            ),
            Some(instance.to_string()),
            None,
        ));
    }
    Ok(())
}

pub(super) fn compact_batch_status(
    instance: &str,
    read_workflow: impl FnOnce(&str) -> Result<Value>,
) -> CmdResult<Value> {
    use homeboy::agents::{agent_task_lifecycle, agent_task_service};

    let view = read_workflow(instance)?;
    require_cook_batch(instance, &view)?;
    let status = view["status"].as_str().unwrap_or("unknown");
    let reason = view["reason"].as_str().unwrap_or(status);
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let rows: Vec<_> = view["steps"]["cook"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| {
            let record = item["run_id"]
                .as_str()
                .and_then(|id| child_record(&store, id));
            let mut row = if let Some(record) = record {
                agent_task_service::CookStatusRow::from_record(&store, &record)
            } else {
                let child = project_batch_child(instance, item, status, reason, None);
                let mut row = agent_task_service::CookStatusRow::not_found(
                    child["child_id"].as_str().unwrap_or_default(),
                );
                row.state = child["state"].as_str().unwrap_or("unknown").to_string();
                row.phase = child_phase(&child).to_string();
                row.next_action = child["next_action"].as_str().map(str::to_string);
                row
            };
            row.elapsed_ms = item_elapsed_ms(item).or(row.elapsed_ms);
            row
        })
        .collect();
    Ok((
        json!({
            "schema": agent_task_service::COOK_STATUS_BATCH_SCHEMA,
            "instance": instance,
            "count": rows.len(),
            "rows": rows,
        }),
        0,
    ))
}

fn ship_command(instance: &str) -> String {
    format!("homeboy agent-task ship --batch {instance}")
}

fn published_children(children: &[Value]) -> Result<Vec<String>> {
    let invalid = |message| Error::validation_invalid_argument("--batch", message, None, None);
    if children.is_empty() {
        return Err(invalid(
            "the cook-batch has not declared its children".to_string(),
        ));
    }
    children.iter().map(|child| {
        let cook = child["child_id"].as_str().unwrap_or_default();
        match child["pr_url"].as_str().filter(|url| !url.is_empty()) {
            Some(url) if !cook.is_empty() && child["published"] == true => Ok(format!("{cook}={url}")),
            _ => Err(invalid(format!("Cook `{cook}` has no published PR; inspect the batch with `homeboy workflow status` or pass explicit --child inputs"))),
        }
    }).collect()
}

pub(super) fn ship_children(snapshot: &Value) -> Result<Vec<String>> {
    if snapshot["workflow"] != COOK_BATCH_WORKFLOW_ID {
        return Err(Error::validation_invalid_argument(
            "--batch",
            "expected a fanout cook-batch workflow instance",
            None,
            None,
        ));
    }
    let view = batch_status_view(snapshot);
    published_children(
        view["children"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default(),
    )
}

/// Enrich a controller snapshot without replacing its workflow fields.
pub(crate) fn batch_status_view(view: &Value) -> Value {
    if view["workflow"] != COOK_BATCH_WORKFLOW_ID {
        return view.clone();
    }
    let instance = view["instance"].as_str().unwrap_or_default();
    let status = view["status"].as_str().unwrap_or("unknown");
    let terminal = !matches!(status, "running" | "queued");
    let batch_reason = view["reason"].as_str().unwrap_or(status);
    let cook = &view["steps"]["cook"];
    let children = cook["items"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|item| {
            let mut child = batch_child(instance, item, status, batch_reason);
            child["phase"] = json!(child_phase(&child));
            child["elapsed_ms"] = json!(item_elapsed_ms(item));
            child
        })
        .collect::<Vec<_>>();
    let never_started = children
        .iter()
        .filter(|child| child["state"] == homeboy::core::workflow::advance::NEVER_STARTED)
        .count();
    // Each recoverable child with its blocker and the one command that
    // recovers it, as the workflow recorded when the child settled.
    let recoverable = cook["items"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .zip(&children)
        .filter_map(|(item, child)| {
            Some(json!({
                "child_id": child["child_id"],
                "issue_ref": child["issue_ref"],
                "blocker": item["error"],
                "next_action": item["recovery"].as_str()?,
            }))
        })
        .collect::<Vec<_>>();
    let mut counts = json!({
        "queued": 0, "pending_admission": 0, "running": 0, "gating": 0,
        "candidate_recoverable": 0, "succeeded": 0, "failed": 0, "partial": 0,
        UNREADABLE_COOK_STATE: 0
    });
    for child in &children {
        let phase = child["phase"].as_str().unwrap_or("failed");
        counts[phase] = json!(counts[phase].as_u64().unwrap_or_default() + 1);
    }
    let all_terminal = terminal
        && children.iter().all(|child| {
            matches!(
                child["phase"].as_str(),
                Some(
                    "succeeded"
                        | "failed"
                        | "partial"
                        | "candidate_recoverable"
                        | UNREADABLE_COOK_STATE
                )
            )
        });
    let mut rollup = json!({
        "schema": COOK_BATCH_STATUS_SCHEMA,
        "counts": counts,
        "all_terminal": all_terminal,
        "instance": instance,
        "status": status,
        "reason": view["reason"],
        "workflow_children": view["children"],
        "children_total": children.len(),
        "never_started": never_started,
        "recoverable": recoverable,
        "children": children,
        "workflow_command": format!("homeboy workflow status {instance}"),
    });
    if cook["items"].as_array().is_none_or(Vec::is_empty) {
        rollup["children_reason"] = json!(if terminal {
            format!("the batch ended before it declared its children: {batch_reason}")
        } else {
            "the batch has not declared its children yet".to_string()
        });
    }
    if published_children(&children).is_ok() {
        rollup["ship_command"] = json!(ship_command(instance));
    }
    let mut enriched = view.clone();
    if let Some(object) = enriched.as_object_mut() {
        object.extend(rollup.as_object().unwrap().clone());
    }
    enriched
}

fn item_elapsed_ms(item: &Value) -> Option<u64> {
    item["elapsed_ms"]
        .as_u64()
        .or_else(|| item["usage"]["wall_ms"].as_u64())
        .or_else(|| {
            let start = item["started_at_ms"].as_u64()?;
            let end = item["finished_at_ms"].as_u64().or_else(|| {
                (item["phase"] != "done").then(|| {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64
                })
            })?;
            Some(end.saturating_sub(start))
        })
}

/// A child whose workflow item says its Cook ran but whose Cook run cannot be
/// read: its state is unknown, never inferred from the item outcome.
const UNREADABLE_COOK_STATE: &str = "unknown";

fn child_phase(child: &Value) -> &str {
    match child["state"].as_str().unwrap_or("failed") {
        UNREADABLE_COOK_STATE => UNREADABLE_COOK_STATE,
        "pending" | "admitting" | "pending_admission" => "pending_admission",
        "queued" => "queued",
        "running"
            if child["execution_phase"]
                .as_str()
                .is_some_and(|phase| phase.contains("gat") || phase.contains("verif")) =>
        {
            "gating"
        }
        "running" => "running",
        "candidate_recoverable" => "candidate_recoverable",
        "succeeded" if child["publication"] == "succeeded_partial" => "partial",
        "succeeded" => "succeeded",
        "succeeded_partial" | "partial_failure" | "partial" => "partial",
        _ => "failed",
    }
}

fn batch_child(instance: &str, item: &Value, status: &str, batch_reason: &str) -> Value {
    let run = item["run_id"].as_str().and_then(child_run);
    project_batch_child(instance, item, status, batch_reason, run)
}

fn project_batch_child(
    instance: &str,
    item: &Value,
    status: &str,
    batch_reason: &str,
    run: Option<Vec<(&'static str, Value)>>,
) -> Value {
    let terminal = !matches!(status, "running" | "queued");
    let index = item["index"].as_u64().unwrap_or_default();
    let attempt = item["attempt"].as_u64().unwrap_or(1).max(1);
    let declared_id = format!("{instance}-cook-i1-n{index}-a{attempt}");
    let cook_id = item["run_id"].as_str();
    let mut child = json!({
        "index": index,
        "placement": null,
        "child_id": cook_id
            .map(str::to_string)
            .unwrap_or_else(|| declared_id.clone()),
        "task_url": item["item"].get("task_url").unwrap_or(&item["item"]["issue_url"]),
        "issue_ref": item["item"]["issue_ref"],
        "run_id": Value::Null,
        "verdict": Value::Null,
        "candidate": Value::Null,
        "pr_url": Value::Null,
        "merged": Value::Null,
    });
    if let Some(run) = run {
        for (key, value) in run {
            child[key] = value;
        }
        return child;
    }
    let outcome = item["outcome"].as_str();
    let error = item["error"]
        .as_str()
        .filter(|error| !error.trim().is_empty());
    let settled = item["phase"] == "done";
    if settled && outcome == Some("succeeded") {
        // Only the Cook says it succeeded (#19703): a workflow item outcome
        // whose Cook cannot be read is not a published result.
        let cook = cook_id.unwrap_or(&declared_id);
        child["state"] = json!(UNREADABLE_COOK_STATE);
        child["reason"] = json!(format!(
            "the workflow recorded `succeeded` but Cook `{cook}` has no readable run to confirm it"
        ));
        child["next_action"] = json!(format!("homeboy agent-task status {cook}"));
        return child;
    }
    if !terminal && !settled {
        // Still waiting for a slot or for its Cook to write its first record.
        child["state"] = json!("pending_admission");
        child["reason"] =
            json!("pending admission: waiting for a slot or the first durable Cook record");
        child["next_action"] = json!(format!("homeboy runs watch {instance}"));
        return child;
    }
    let reason = match (outcome, error) {
        (Some(homeboy::core::workflow::advance::NEVER_STARTED), Some(error)) => error.to_string(),
        // A stopping terminal settles open items as cancelled with its cause
        // as their error; the batch's own reason is that cause.
        (Some("cancelled"), _) | (None, None) if status == "cancelled" => {
            format!("cancelled before admission: {batch_reason}")
        }
        (_, Some(error)) => format!("admission refused: {error}"),
        (Some(outcome), None) if cook_id.is_some() => format!(
            "admission refused: the child's Cook ended `{outcome}` before it wrote a run record"
        ),
        _ => format!("batch failed first: {batch_reason}"),
    };
    child["state"] = json!(homeboy::core::workflow::advance::NEVER_STARTED);
    child["reason"] = json!(reason);
    child["next_action"] = json!(match item["item"]["issue_url"].as_str() {
        Some(url) => format!("re-run this child: homeboy agent-task fanout cook-batch {url} ..."),
        None => format!("homeboy runs show {instance}"),
    });
    child
}

fn child_record(
    store: &homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
) -> Option<homeboy::agents::agent_task_lifecycle::AgentTaskRunRecord> {
    use homeboy::agents::{agent_task_lifecycle, agent_task_service};
    let subject = agent_task_service::cook_subject_run_id(cook_id).ok()?;
    agent_task_lifecycle::exact_record_bounded_in_store(store, &subject).ok()
}

/// The Cook behind a workflow item, read as `agent-task status <cook>` reads
/// it, or `None` when it never wrote a run.
pub(crate) fn child_run(cook_id: &str) -> Option<Vec<(&'static str, Value)>> {
    use homeboy::agents::agent_task_lifecycle;
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().ok()?;
    let record = child_record(&store, cook_id)?;
    let run = homeboy::agents::agent_task_service::control_plane_run(&record.run_id).ok()?;
    let verdict = crate::commands::cook_verdict::cook_verdict(&run);
    let delivery =
        homeboy::agents::agent_task_service::CookDelivery::from_run_metadata(&record.metadata);
    let pr_url = delivery.as_ref().and_then(|delivery| delivery.pr_url());
    let candidate = record
        .candidate
        .as_ref()
        .map(|candidate| json!(candidate))
        .or_else(|| verdict.candidate.as_ref().map(|state| json!(state)))
        .unwrap_or(Value::Null);
    Some(vec![
        ("placement", json!(run.placement)),
        ("run_id", json!(record.run_id)),
        ("state", json!(verdict.state)),
        ("execution_phase", json!(verdict.phase)),
        (
            "admission_wait",
            run.blocker
                .as_ref()
                .and_then(|blocker| blocker.details.as_ref())
                .map(|details| details["headline"].clone())
                .unwrap_or(Value::Null),
        ),
        ("diagnose", json!(verdict.diagnose_command)),
        ("verdict", json!(verdict.state)),
        ("reason", json!(verdict.reason)),
        ("candidate", candidate),
        ("pr_url", json!(pr_url)),
        (
            "published",
            json!(delivery
                .as_ref()
                .is_some_and(|delivery| delivery.published())),
        ),
        ("publication", json!(verdict.publication)),
        (
            "merged",
            if verdict.publication.as_deref() == Some("merged") {
                json!(true)
            } else {
                Value::Null
            },
        ),
        ("next_action", json!(verdict.next_action)),
    ])
}

/// The prompt a Cook runs when none is given: the task URL itself. Homeboy
/// authors no agent-facing prose (#15818), so the issue is the task. Shared by
/// cook-batch children and a single `agent-task cook --task-url`.
pub(crate) fn default_task_prompt(task_url: &str) -> String {
    task_url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_surface::{Cli, Commands};
    use clap::Parser;

    fn parse(argv: &[&str]) -> AgentTaskFanoutCookBatchArgs {
        let mut full = vec!["homeboy", "agent-task", "fanout", "cook-batch"];
        full.extend_from_slice(argv);
        let cli = Cli::try_parse_from(full).expect("parse cook-batch");
        let Commands::AgentTask(agent_task) = cli.command else {
            panic!("agent-task");
        };
        let super::super::AgentTaskCommand::Fanout(fanout) = agent_task.command else {
            panic!("fanout");
        };
        let AgentTaskFanoutCommand::CookBatch(args) = fanout.command;
        *args
    }

    #[test]
    fn cook_batch_manifest_conflicts_with_positional_issues() {
        let error = Cli::try_parse_from([
            "homeboy",
            "agent-task",
            "fanout",
            "cook-batch",
            "--manifest",
            "tasks.json",
            ISSUES[0],
        ])
        .err()
        .expect("manifest and issues conflict");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(error.to_string().contains("--manifest"));
    }

    /// Finish the batch's `preflight` step successfully: no child Cook is
    /// submitted before it passes.
    fn passed_preflight(
        definition: &WorkflowDefinition,
        state: homeboy::core::workflow::advance::InstanceState,
    ) -> homeboy::core::workflow::advance::InstanceState {
        use homeboy::core::workflow::advance::{advance, Event, FinishedStatus, StepResult};
        let (state, commands) = advance(
            definition,
            &state,
            &Event::StepFinished(StepResult {
                key: state.steps["preflight"].key.clone().unwrap(),
                status: FinishedStatus::Succeeded,
                output: Some(json!({"schema": BATCH_PREFLIGHT_SCHEMA, "status": "passed"})),
                error: None,
                blocker_code: None,
                recovery: None,
                outcome: None,
                run_id: None,
                failure_fingerprint: None,
                usage: None,
            }),
            1,
        );
        assert!(
            commands.is_empty(),
            "children wait for prepare: {commands:?}"
        );
        state
    }

    const ISSUES: [&str; 3] = [
        "https://github.com/chubes4/homeboy-cook-scratch/issues/1",
        "https://github.com/chubes4/homeboy-cook-scratch/issues/2",
        "https://github.com/chubes4/homeboy-cook-scratch/issues/3",
    ];

    /// #16273: batch-prepare admits the `owner/repo` form a single Cook admits,
    /// instead of reading it as a checkout path.
    #[test]
    fn batch_prepare_resolves_owner_repo_like_a_single_cook() {
        crate::test_support::with_isolated_home(|home| {
            let origin = home.path().join("origin.git");
            let checkout = home.path().join("extrachill-events");
            let run = |dir: &Path, args: &[&str]| {
                let status = homeboy_test_support::git::GitFixture::new(dir.as_ref())
                    .try_execute(
                        &[&["-c", "user.name=t", "-c", "user.email=t@t"][..], args].concat(),
                    )
                    .map(|output| output.status)
                    .unwrap();
                assert!(status.success(), "git {args:?}");
            };
            run(
                home.path(),
                &["init", "-q", "--bare", "-b", "main", "origin.git"],
            );
            run(
                home.path(),
                &["clone", "-q", origin.to_str().unwrap(), "extrachill-events"],
            );
            std::fs::write(checkout.join("README"), "x").unwrap();
            run(&checkout, &["add", "README"]);
            run(&checkout, &["commit", "-qm", "init"]);
            run(&checkout, &["push", "-q", "origin", "HEAD:main"]);
            homeboy::core::component::write_standalone_component_config(
                &homeboy::core::component::Component {
                    id: "extrachill-events".to_string(),
                    local_path: checkout.display().to_string(),
                    remote_url: Some(
                        "https://github.com/Extra-Chill/extrachill-events.git".to_string(),
                    ),
                    ..Default::default()
                },
            )
            .unwrap();

            let (value, code) = batch_prepare(AgentTaskBatchPrepareArgs {
                base_only: false,
                issues: vec![
                    "https://github.com/Extra-Chill/extrachill-events/issues/12".into(),
                    "https://github.com/Extra-Chill/extrachill-events/issues/13".into(),
                ],
                repo: "Extra-Chill/extrachill-events".to_string(),
                base: Some("main".to_string()),
                branch_prefix: "fix".to_string(),
                prompt_template: None,
                issue_prompts: vec![
                    "https://github.com/Extra-Chill/extrachill-events/issues/13=Apply the verified patch.".into(),
                ],
                bundle_runner: None,
            })
            .expect("owner/repo is admitted");
            assert_eq!(code, 0);
            assert_eq!(value["component"], "extrachill-events");
            assert_eq!(value["base"], "main");
            // #17837: a child with its own prompt runs it; the others keep the default.
            let prompts: Vec<_> = value["children"]
                .as_array()
                .unwrap()
                .iter()
                .map(|child| child["prompt"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(
                prompts,
                [
                    default_task_prompt(
                        "https://github.com/Extra-Chill/extrachill-events/issues/12"
                    ),
                    "Apply the verified patch.".to_string(),
                ]
            );

            let (preview, _) = cook_batch(
                parse(&[
                    "https://github.com/Extra-Chill/extrachill-events/issues/12",
                    "--verify",
                    "true",
                    "--preview",
                ]),
                Placement::Local,
            )
            .expect("infer registered component from issue URL");
            assert_eq!(
                preview["workflow"]["steps"][2]["cook"]["repo"],
                "extrachill-events"
            );

            let manifest = home.path().join("tasks.json");
            std::fs::write(home.path().join("task.md"), "@Keep {{literal}} intact.\n").unwrap();
            let linear = "https://linear.app/example/issue/ENG-12";
            std::fs::write(
                &manifest,
                json!([
                    {"prompt_file": "task.md", "task_url": ISSUES[0], "branch": "fix/github"},
                    {"prompt_file": "task.md", "task_url": linear, "slug": "linear"},
                    {"prompt_file": "task.md", "branch": "private/no-tracker"}
                ])
                .to_string(),
            )
            .unwrap();
            let (preview, _) = cook_batch(
                parse(&[
                    "--manifest",
                    manifest.to_str().unwrap(),
                    "--repo",
                    "extrachill-events",
                    "--verify",
                    "true",
                    "--max-concurrency",
                    "3",
                    "--join",
                    "2",
                    "--preview",
                ]),
                Placement::Local,
            )
            .unwrap();
            assert_eq!(preview["children"], 3);
            assert_eq!(preview["max_parallel"], 3);
            let definition = WorkflowDefinition::from_value(preview["workflow"].clone()).unwrap();
            use homeboy::core::workflow::advance::{
                advance, Command, Event, FinishedStatus, InstanceState, StepResult, SubmissionKind,
            };
            let state = InstanceState::new(&definition, "wf-manifest-test", BTreeMap::new());
            let (state, _) = advance(&definition, &state, &Event::Start, 1);
            let state = passed_preflight(&definition, state);
            let (_, commands) = advance(
                &definition,
                &state,
                &Event::StepFinished(StepResult {
                    key: state.steps["prepare"].key.clone().unwrap(),
                    status: FinishedStatus::Succeeded,
                    output: Some(json!({"base": "main"})),
                    error: None,
                    blocker_code: None,
                    recovery: None,
                    outcome: None,
                    run_id: None,
                    failure_fingerprint: None,
                    usage: None,
                }),
                2,
            );
            assert_eq!(commands.len(), 3);
            for (command, (branch, url)) in commands.iter().zip([
                ("fix/github", Some(ISSUES[0])),
                ("fix/linear", Some(linear)),
                ("private/no-tracker", None),
            ]) {
                let Command::SubmitStep(step) = command else {
                    panic!("expected a Cook submission")
                };
                let SubmissionKind::Cook {
                    args,
                    prompt_content,
                    ..
                } = &step.kind
                else {
                    panic!("expected a Cook")
                };
                let flag = |name: &str| {
                    args.windows(2)
                        .find(|pair| pair[0] == name)
                        .map(|pair| pair[1].as_str())
                };
                assert_eq!(flag("--head"), Some(branch));
                assert_eq!(flag("--task-url"), url);
                assert_eq!(
                    prompt_content.as_deref(),
                    Some("@Keep {{literal}} intact.\n")
                );
                assert_eq!(flag("--prompt"), None);
            }

            let error = cook_batch(
                parse(&[
                    "https://github.com/Extra-Chill/extrachill-events/issues/12",
                    "--repo",
                    "nope/nope",
                    "--verify",
                    "true",
                ]),
                Placement::Local,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("Registered components"), "{error}");
            assert!(error.contains("extrachill-events"), "{error}");
            assert!(
                error.contains("https://github.com/Extra-Chill/extrachill-events.git"),
                "{error}"
            );
            assert!(error.contains(checkout.to_str().unwrap()), "{error}");
        });
    }

    #[test]
    fn batch_prepare_uses_the_nested_component_for_child_worktree_handles() {
        use crate::test_support::{run_git_fixture_command, shared_committed_git_repo_fixture};
        use homeboy::core::worktree_provider::validate_native_handle;

        crate::test_support::with_isolated_home(|home| {
            let (_fixture, checkout) = shared_committed_git_repo_fixture("checkout");
            let origin = home.path().join("monorepo.git");
            run_git_fixture_command(
                &checkout,
                &["clone", "--bare", ".", origin.to_str().unwrap()],
            );
            run_git_fixture_command(
                &checkout,
                &["remote", "add", "-f", "origin", origin.to_str().unwrap()],
            );
            let component = "monorepo-plugin";
            let nested = checkout.join("plugins").join(component);
            std::fs::create_dir_all(&nested).unwrap();
            homeboy::core::component::write_standalone_component_config(
                &homeboy::core::component::Component {
                    id: component.into(),
                    local_path: nested.display().to_string(),
                    ..Default::default()
                },
            )
            .unwrap();

            let (value, code) = batch_prepare(AgentTaskBatchPrepareArgs {
                base_only: false,
                issues: vec![
                    "https://github.com/example/monorepo/issues/12".into(),
                    "https://github.com/example/monorepo/issues/13".into(),
                ],
                repo: component.into(),
                base: Some("main".into()),
                branch_prefix: "fix".into(),
                prompt_template: Some("Fix {repo} in {worktree}".into()),
                issue_prompts: vec![],
                bundle_runner: None,
            })
            .expect("prepare the nested component batch");
            assert_eq!(code, 0);
            assert_eq!(value["repo"], "monorepo");
            assert_eq!(value["component"], component);
            let children = value["children"].as_array().unwrap();
            assert_eq!(children.len(), 2);
            for child in children {
                let handle = child["worktree"].as_str().unwrap();
                let branch = child["branch"].as_str().unwrap();
                validate_native_handle(handle, component, branch).expect("child handle admits");
                assert_eq!(child["prompt"], format!("Fix monorepo in {handle}"));
            }
        });
    }

    #[test]
    fn cook_batch_inference_rejects_mixed_or_unregistered_repositories() {
        crate::test_support::with_isolated_home(|_| {
            let mixed = cook_batch(
                parse(&[
                    ISSUES[0],
                    "https://github.com/other/repo/issues/1",
                    "--verify",
                    "true",
                ]),
                Placement::Local,
            )
            .unwrap_err()
            .to_string();
            assert!(
                mixed.contains("every issue URL must belong to one GitHub repository"),
                "{mixed}"
            );
            let missing = cook_batch(parse(&[ISSUES[0], "--verify", "true"]), Placement::Local)
                .unwrap_err()
                .to_string();
            assert!(missing.contains("Registered components"), "{missing}");
        });
    }

    /// #20593: a manifest child waits for its own prerequisites plus the
    /// batch-wide `--after` ones; a child without its own waits for the batch's.
    #[test]
    fn batch_children_inherit_after_and_add_their_own_prerequisites() {
        use homeboy::core::workflow::advance::{
            advance, Command, Event, FinishedStatus, InstanceState, StepResult, SubmissionKind,
        };
        crate::test_support::with_isolated_home(|home| {
            let shared = "https://github.com/o/r/pull/1";
            let own = "https://github.com/o/r/issues/2";
            std::fs::write(home.path().join("task.md"), "do it\n").unwrap();
            let manifest = home.path().join("tasks.json");
            std::fs::write(
                &manifest,
                json!([
                    {"prompt_file": "task.md", "slug": "first", "after": [own]},
                    {"prompt_file": "task.md", "slug": "second"}
                ])
                .to_string(),
            )
            .unwrap();
            let args = parse(&[
                "--manifest",
                manifest.to_str().unwrap(),
                "--repo",
                "homeboy-cook-scratch",
                "--verify",
                "true",
                "--after",
                shared,
            ]);
            let definition = compile(&args, Placement::Local, None).unwrap();
            super::super::super::workflow::validate(&definition).expect("validates");
            let state = InstanceState::new(&definition, "wf-after-test", BTreeMap::new());
            let (state, _) = advance(&definition, &state, &Event::Start, 1);
            let state = passed_preflight(&definition, state);
            let (_, commands) = advance(
                &definition,
                &state,
                &Event::StepFinished(StepResult {
                    key: state.steps["prepare"].key.clone().unwrap(),
                    status: FinishedStatus::Succeeded,
                    output: Some(json!({"base": "main"})),
                    error: None,
                    blocker_code: None,
                    recovery: None,
                    outcome: None,
                    run_id: None,
                    failure_fingerprint: None,
                    usage: None,
                }),
                2,
            );
            let afters: Vec<Vec<String>> = commands
                .iter()
                .map(|command| {
                    let Command::SubmitStep(step) = command else {
                        panic!("expected a Cook submission")
                    };
                    let SubmissionKind::Cook { args, .. } = &step.kind else {
                        panic!("expected a Cook")
                    };
                    args.windows(2)
                        .filter(|pair| pair[0] == "--after")
                        .map(|pair| pair[1].clone())
                        .collect()
                })
                .collect();
            assert_eq!(
                afters,
                vec![
                    vec![shared.to_string(), own.to_string()],
                    vec![shared.to_string()]
                ]
            );

            std::fs::write(
                &manifest,
                json!([{"prompt_file": "task.md", "slug": "bad", "after": ["owner/repo#1"]}])
                    .to_string(),
            )
            .unwrap();
            let error = compile(&args, Placement::Local, None).unwrap_err();
            assert!(error.to_string().contains("after:"), "{error}");
        });
    }

    #[test]
    fn cook_batch_compiles_to_a_validated_fan_out_workflow() {
        let mut argv = vec![
            "--repo",
            "homeboy-cook-scratch",
            "--verify",
            "test -f DONE",
            "--max-concurrency",
            "2",
            "--join",
            "2",
            "--secret-env",
            "SCRATCH_TOKEN",
            "--gate-timeout-seconds",
            "60",
        ];
        argv.extend(ISSUES);
        let args = parse(&argv);
        let definition = compile(&args, Placement::Lab, Some("homeboy-lab")).unwrap();
        super::super::super::workflow::validate(&definition).expect("compiled workflow validates");
        let value = serde_json::to_value(&definition).unwrap();
        assert_eq!(value["id"], "cook-batch");
        assert_eq!(value["env"]["secrets"], json!(["SCRATCH_TOKEN"]));
        let prepare = value["steps"][1]["homeboy"].as_array().unwrap();
        assert_eq!(prepare[..2], [json!("agent-task"), json!("batch-prepare")]);
        assert!(prepare.contains(&json!("--bundle-runner")));
        assert_eq!(
            prepare[prepare.len() - 3..],
            ISSUES.map(|issue| json!(issue))
        );
        // Gate preflight runs once, inside the instance, with the children's
        // gates on their runner; every child Cook needs it (#19514).
        let preflight = &value["steps"][0];
        assert_eq!(preflight["id"], "preflight");
        assert_eq!(
            preflight["homeboy"],
            json!([
                "agent-task",
                "batch-preflight",
                "--repo",
                "homeboy-cook-scratch",
                "--lab-runner",
                "homeboy-lab",
                "--gate-timeout-seconds",
                "60",
                "--secret-env",
                "SCRATCH_TOKEN",
                "--verify",
                "test -f DONE",
            ])
        );
        let cook = &value["steps"][2];
        assert_eq!(cook["needs"], json!(["preflight", "prepare"]));
        assert_eq!(cook["foreach"], "{{steps.prepare.output/children}}");
        assert_eq!(cook["max_parallel"], 2);
        assert_eq!(cook["join"], json!({"min_succeeded": 2}));
        assert_eq!(cook["cook"]["task-url"], "{{item.issue_url}}");
        assert_eq!(cook["cook"]["head"], "{{item.branch}}");
        assert!(cook["cook"].get("to-worktree").is_none());
        // #16061: children take title and commit subject from the agent form.
        assert!(cook["cook"].get("title").is_none());
        assert!(cook["cook"].get("commit-message").is_none());
        assert_eq!(cook["cook"]["verify"], json!(["test -f DONE"]));
        assert_eq!(cook["cook"]["placement"], "lab");
        assert_eq!(cook["cook"]["gate-timeout-seconds"], "60");
        assert!(cook["cook"].get("gate-execution-policy").is_none());
        // The same batch names the same instance; a fanout id separates it.
        let instance = definition.instance_id(&BTreeMap::new(), None);
        assert_eq!(
            instance,
            compile(&args, Placement::Lab, Some("homeboy-lab"))
                .unwrap()
                .instance_id(&BTreeMap::new(), None)
        );
        assert!(instance.starts_with("wf-cook-batch-"));
        assert_ne!(
            instance,
            definition.instance_id(&BTreeMap::new(), Some("again"))
        );
    }

    /// #19557: a bad `--prompt-template` reference fails statically, naming
    /// the variables, and `--help` documents those variables.
    #[test]
    fn prompt_template_variables_are_validated_before_submission() {
        let batch = |template: &str| {
            let mut argv = vec!["--verify", "true", "--prompt-template", template];
            argv.extend(ISSUES);
            validate_static(&parse(&argv))
        };
        for bad in ["Fix {{issue.url}}", "Fix {{item.issue_url}}"] {
            let error = batch(bad).unwrap_err().to_string();
            assert!(
                error.contains("unknown prompt template variable"),
                "{error}"
            );
            for name in PROMPT_TEMPLATE_VARIABLES {
                assert!(error.contains(&format!("{{{name}}}")), "{error}");
            }
        }
        batch("Fix {issue_url} ({issue_ref}) in {repo} on {branch} at {worktree}; keep {} and `format!({name})` as is")
            .expect("known variables validate");

        let help = Cli::try_parse_from(["homeboy", "agent-task", "fanout", "cook-batch", "--help"])
            .err()
            .expect("--help exits")
            .to_string();
        assert!(help.contains("--manifest tasks.json"), "{help}");
        assert!(help.contains("\"prompt_file\":\"task.md\""), "{help}");
        for name in PROMPT_TEMPLATE_VARIABLES {
            assert!(help.contains(&format!("{{{name}}}")), "{help}");
        }
    }

    /// #17837: a per-child prompt file is snapshotted into the plan at
    /// submission and must name one of the batch's issues.
    #[test]
    fn issue_prompt_files_are_snapshotted_for_their_child() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "Use the approved design.").unwrap();
        let entry = |issue: &str| format!("{issue}={}", file.path().display());
        let compiled = |issue: &str| {
            let given = entry(issue);
            compile(
                &parse(&[
                    "--repo",
                    "scratch",
                    "--verify",
                    "true",
                    "--issue-prompt-file",
                    &given,
                    ISSUES[0],
                    ISSUES[1],
                ]),
                Placement::Auto,
                None,
            )
        };
        let definition = compiled(ISSUES[1]).unwrap();
        let prepare = definition.steps[1].homeboy.as_ref().unwrap();
        let at = prepare
            .iter()
            .position(|arg| arg == "--issue-prompt")
            .unwrap();
        assert_eq!(
            prepare[at + 1],
            format!("{}=Use the approved design.", ISSUES[1])
        );
        let error = compiled(ISSUES[2]).unwrap_err().to_string();
        assert!(error.contains("not part of this batch"), "{error}");
    }

    #[test]
    fn relative_gate_file_paths_are_anchored_at_the_operator_directory() {
        let args = parse(&[
            "--repo",
            "scratch",
            "--verify-file",
            "public.sh",
            "--private-verify-file",
            "private.sh",
            ISSUES[0],
        ]);
        let definition = compile(&args, Placement::Auto, None).unwrap();
        let child = definition.steps[2].cook.as_ref().unwrap();
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            child["verify-file"],
            json!([cwd.join("public.sh").display().to_string()])
        );
        assert_eq!(
            child["private-verify-file"],
            json!([cwd.join("private.sh").display().to_string()])
        );
    }

    #[test]
    fn priority_flag_propagates_to_every_child_cook() {
        for (flag, expected) in [(None, None), (Some("high"), Some("high"))] {
            let mut argv = vec!["--repo", "scratch", "--verify", "true"];
            if let Some(lane) = flag {
                argv.extend(["--priority", lane]);
            }
            argv.extend(ISSUES);
            let definition = compile(&parse(&argv), Placement::Auto, None).unwrap();
            super::super::super::workflow::validate(&definition)
                .expect("priority is a live cook flag");
            let child = definition.steps[2].cook.as_ref().unwrap();
            assert_eq!(
                child.get("priority").and_then(|value| value.as_str()),
                expected,
                "{flag:?}"
            );
        }
    }

    /// #20151: an auto batch resolves each child's placement through the same
    /// preflight as a single `agent-task cook --placement auto`. A busy Lab
    /// queues the child for Lab admission; it never runs on the controller.
    #[test]
    fn auto_placement_resolves_children_like_a_single_cook_and_join_defaults_to_all() {
        use homeboy::core::workflow::advance::{
            advance, Command, Event, FinishedStatus, InstanceState, StepResult, SubmissionKind,
        };
        let busy_lab = || crate::core::parsed_command_preflight::LabReadinessSnapshot {
            state: homeboy::runner::runners::LabRunnerReadinessState::CapacityBlocked
                .as_str()
                .to_string(),
            selected_runner_id: None,
            available_runner_ids: Vec::new(),
            reasons: vec!["capacity_reached".to_string()],
            remediation_commands: vec!["homeboy runner status".to_string()],
            repair_admitted_runner_ids: Vec::new(),
        };
        let mut argv = vec!["--repo", "scratch", "--verify", "true"];
        argv.extend(ISSUES);
        let args = parse(&argv);
        assert_eq!(
            child_placement(&args, Placement::Local, |_| panic!("explicit placement")).unwrap(),
            Placement::Local
        );
        let placement = child_placement(&args, Placement::Auto, |cli| {
            crate::cli_runtime::resolve_preflight_for_test(cli, Some(busy_lab()))
        })
        .unwrap();
        assert_eq!(placement, Placement::Lab);
        // Without a configured Lab a single auto Cook stays local, and so do
        // the children: they keep auto rather than being pinned anywhere.
        let lab_less = child_placement(&args, Placement::Auto, |cli| {
            let mut absent = busy_lab();
            absent.state = "absent".to_string();
            absent.reasons.clear();
            crate::cli_runtime::resolve_preflight_for_test(cli, Some(absent))
        })
        .unwrap();
        assert_eq!(lab_less, Placement::Auto);

        let definition = compile(&args, placement, None).unwrap();
        let value = serde_json::to_value(&definition).unwrap();
        assert_eq!(value["steps"][2]["cook"]["placement"], "lab");
        assert_eq!(value["steps"][2]["join"], "all");
        assert!(!value["steps"][1]["homeboy"]
            .as_array()
            .unwrap()
            .contains(&json!("--bundle-runner")));

        // The Cook the workflow runs for a child resolves to Lab admission.
        let state = InstanceState::new(&definition, "wf-auto-test", BTreeMap::new());
        let (state, _) = advance(&definition, &state, &Event::Start, 1);
        let state = passed_preflight(&definition, state);
        let (_, commands) = advance(
            &definition,
            &state,
            &Event::StepFinished(StepResult {
                key: state.steps["prepare"].key.clone().unwrap(),
                status: FinishedStatus::Succeeded,
                output: Some(json!({
                    "base": "main",
                    "children": [{
                        "issue_url": ISSUES[0],
                        "prompt": "fix it",
                        "branch": "fix/issue-1",
                        "worktree": "scratch@fix-issue-1",
                    }],
                })),
                error: None,
                blocker_code: None,
                recovery: None,
                outcome: None,
                run_id: None,
                failure_fingerprint: None,
                usage: None,
            }),
            2,
        );
        let Some(Command::SubmitStep(step)) = commands.first() else {
            panic!("expected a child Cook submission: {commands:?}")
        };
        let SubmissionKind::Cook { args, .. } = &step.kind else {
            panic!("expected a Cook")
        };
        let mut child = vec!["homeboy", "--wait", "--output", "/tmp/out.json"];
        child.extend(["agent-task", "cook"]);
        child.extend(args.iter().map(String::as_str));
        child.extend([
            "--cook-id",
            "cook-child",
            "--workflow-instance",
            "wf-auto-test",
        ]);
        let child = Cli::try_parse_from(child).expect("child Cook argv parses");
        let preflight = crate::cli_runtime::resolve_preflight_for_test(&child, Some(busy_lab()))
            .expect("child queues for Lab");
        assert!(preflight.queued_for_lab_admission());
        assert_eq!(
            preflight.placement.selected,
            homeboy_lab_contract::EffectiveExecutionPlacement::Lab
        );
        assert!(
            crate::commands::infra::route::cook_requires_unmaterialized_admission_for_placement(
                child.placement,
                &preflight,
            )
        );
        assert!(matches!(
            crate::commands::infra::route::cook_admission_decision(&preflight),
            crate::commands::infra::route::CookAdmissionDecision::Indeterminate { reason, .. }
                if reason.starts_with("queued for Lab admission")
        ));
    }

    /// #15672: a public `--verify-file` gate naming a machine-local path is
    /// rejected at batch admission, naming the token, before any wave exists.
    #[test]
    fn reviewer_unsafe_verify_file_is_rejected_before_admission() {
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("gate.sh");
        std::fs::write(&gate, "cargo test > /tmp/be-canonical-steps.$$\n").unwrap();
        let gate = gate.display().to_string();
        let mut argv = vec!["--repo", "scratch", "--verify-file", gate.as_str()];
        argv.extend(ISSUES);
        let error = cook_batch(parse(&argv), Placement::Local).expect_err("unsafe gate");
        let problem = error.details["problem"].as_str().expect("problem text");
        assert!(
            problem.contains(
                "--verify-file: `/tmp/be-canonical-steps.$$` (rule: machine-local absolute path)"
            ),
            "{problem}"
        );

        let mut argv = vec![
            "--repo",
            "scratch",
            "--verify",
            "cargo test",
            "--private-verify",
            "check http://localhost:5432",
        ];
        argv.extend(ISSUES);
        let args = parse(&argv);
        let mut visible = args.cook.gates.clone();
        visible.snapshot_file_inputs().unwrap();
        homeboy::agents::agent_task_service::validate_reviewer_visible_gates(
            visible
                .visible_programs()
                .unwrap()
                .iter()
                .map(|(flag, program)| (*flag, program.as_str())),
            None,
        )
        .expect("a private gate is never published to reviewers");
    }

    /// #17708: a cancelled cook-batch lists every declared child. The child
    /// that wrote a run record reports its verdict; the one admitted without a
    /// record and the one never submitted are `never_started` with a reason.
    #[test]
    fn cook_batch_status_rolls_up_every_child_including_never_started() {
        use homeboy::core::workflow::advance::{advance, Event, InstanceState, StepResult};
        crate::test_support::with_isolated_home(|_| {
            let instance = "wf-cook-batch-rollup";
            let definition = WorkflowDefinition::from_value(json!({
                "schema": WORKFLOW_SCHEMA,
                "id": COOK_BATCH_WORKFLOW_ID,
                "steps": [
                    {"id": "prepare", "homeboy": ["agent-task", "batch-prepare"]},
                    {"id": "cook", "needs": ["prepare"],
                     "foreach": "{{steps.prepare.output/children}}", "max_parallel": 2,
                     "cook": {"repo": "scratch", "task-url": "{{item.issue_url}}"}}
                ]
            }))
            .unwrap();
            let initial = InstanceState::new(&definition, instance, BTreeMap::new());
            let (state, _) = advance(&definition, &initial, &Event::Start, 0);
            let prepare_key = state.steps["prepare"].key.clone().unwrap();
            let children = ISSUES
                .iter()
                .map(|url| json!({"issue_url": url}))
                .collect::<Vec<_>>();
            let (state, _) = advance(
                &definition,
                &state,
                &Event::StepFinished(StepResult {
                    key: prepare_key,
                    error: None,
                    status: homeboy::core::workflow::advance::FinishedStatus::Succeeded,
                    blocker_code: None,
                    recovery: None,
                    outcome: None,
                    output: Some(json!({ "children": children })),
                    run_id: None,
                    failure_fingerprint: None,
                    usage: None,
                }),
                1,
            );
            let mut active = homeboy::core::daemon::workflow_job::projection(&state, None);
            active["workflow"] = json!(COOK_BATCH_WORKFLOW_ID);
            let pending = batch_status_view(&active);
            assert_eq!(pending["children_total"], 3);
            assert_eq!(pending["counts"]["pending_admission"], 3);
            assert_eq!(pending["all_terminal"], false);
            assert_eq!(
                pending["children"][2]["child_id"],
                format!("{instance}-cook-i1-n2-a1")
            );
            assert_eq!(pending["children"][2]["state"], "pending_admission");
            let child_id = format!("{instance}-cook-i1-n2-a1");
            let (child, _) = batch_or_child_rollup(&child_id, "status", |id| {
                assert_eq!(id, instance);
                Ok(active.clone())
            })
            .unwrap();
            assert_eq!(child["child_id"], child_id);
            assert_eq!(child["phase"], "pending_admission");
            let (state, _) = advance(
                &definition,
                &state,
                &Event::Cancel {
                    reason: Some("operator stop".to_string()),
                },
                2,
            );
            let first = state.steps["cook"].items[0].run_id.clone().unwrap();
            let plan =
                homeboy::agents::agent_task_schedule::AgentTaskPlan::new("child-0", Vec::new());
            homeboy::agents::agent_task_lifecycle::submit_plan(&plan, Some(&first))
                .expect("persist first child run");
            let mut view = homeboy::core::daemon::workflow_job::projection(&state, None);
            view["workflow"] = json!(COOK_BATCH_WORKFLOW_ID);

            let (rollup, code) = batch_rollup(instance, "status", |id| {
                assert_eq!(id, instance);
                Ok(view)
            })
            .expect("rollup");
            assert_eq!(code, 0);
            assert_eq!(rollup["schema"], COOK_BATCH_STATUS_SCHEMA);
            assert_eq!(rollup["status"], "cancelled");
            assert_eq!(rollup["children_total"], 3);
            assert_eq!(rollup["never_started"], 2);
            let children = rollup["children"].as_array().unwrap();
            for (child, url) in children.iter().zip(ISSUES) {
                assert_eq!(child["task_url"], url);
                assert!(child["next_action"].is_string(), "{child}");
            }
            assert_eq!(children[0]["run_id"], first);
            assert_ne!(children[0]["state"], "never_started");
            assert!(children[0]["verdict"].is_string());
            for child in &children[1..] {
                assert_eq!(child["state"], "never_started", "{child}");
                assert!(child["run_id"].is_null());
                assert_eq!(
                    child["reason"], "cancelled before admission: operator stop",
                    "{child}"
                );
            }
        });
    }

    /// #20478: a cook-batch whose Cooks all end `candidate_recoverable` reads
    /// `recoverable`, not failed, and lists each child with its blocker and
    /// the one command that recovers it.
    #[test]
    fn fanout_cook_batch_reports_recoverable_children_with_their_recover_commands() {
        use homeboy::core::workflow::advance::{
            advance, Event, FinishedStatus, InstanceState, StepResult,
        };
        crate::test_support::with_isolated_home(|_| {
            let instance = "wf-cook-batch-recoverable";
            let definition = WorkflowDefinition::from_value(json!({
                "schema": WORKFLOW_SCHEMA,
                "id": COOK_BATCH_WORKFLOW_ID,
                "steps": [{"id": "cook", "foreach": [{"issue_ref": "r#1"}, {"issue_ref": "r#2"}],
                           "cook": {"repo": "scratch", "prompt": "{{item.issue_ref}}"}}]
            }))
            .unwrap();
            let initial = InstanceState::new(&definition, instance, BTreeMap::new());
            let (mut state, _) = advance(&definition, &initial, &Event::Start, 0);
            for index in 0..2 {
                let item = &state.steps["cook"].items[index];
                let cook = item.run_id.clone().unwrap();
                (state, _) = advance(
                    &definition,
                    &state.clone(),
                    &Event::StepFinished(StepResult {
                        key: item.key.clone().unwrap(),
                        status: FinishedStatus::Failed,
                        error: Some(format!("Cook `{cook}` ended `candidate_recoverable`")),
                        blocker_code: None,
                        recovery: Some(format!("homeboy agent-task recover {cook} --regate")),
                        outcome: Some("candidate_recoverable".to_string()),
                        output: None,
                        run_id: Some(cook),
                        failure_fingerprint: None,
                        usage: None,
                    }),
                    1,
                );
            }
            let mut view = homeboy::core::daemon::workflow_job::projection(&state, None);
            view["workflow"] = json!(COOK_BATCH_WORKFLOW_ID);
            let rollup = batch_status_view(&view);
            assert_eq!(rollup["status"], "recoverable");
            assert_eq!(
                crate::commands::runs::workflow::exit_code(&rollup),
                crate::commands::runs::workflow::RECOVERABLE_EXIT_CODE
            );
            let recoverable = rollup["recoverable"].as_array().unwrap();
            assert_eq!(recoverable.len(), 2);
            for (index, child) in recoverable.iter().enumerate() {
                let cook = format!("{instance}-cook-i1-n{index}-a1");
                assert_eq!(child["child_id"], cook);
                assert_eq!(
                    child["blocker"],
                    format!("Cook `{cook}` ended `candidate_recoverable`")
                );
                assert_eq!(
                    child["next_action"],
                    format!("homeboy agent-task recover {cook} --regate")
                );
            }
        });
    }

    #[test]
    fn cook_batch_status_renders_one_compact_row_per_child() {
        use crate::commands::agent_task_summary::{
            render_agent_task_summary, AgentTaskSummaryKind,
        };
        use homeboy::agents::{
            agent_task_lifecycle as lifecycle, agent_task_schedule::AgentTaskPlan,
        };

        crate::test_support::with_isolated_home(|_| {
            let instance = "wf-cook-batch-compact";
            let published = format!("{instance}-cook-i1-n0-a1");
            let failed = format!("{instance}-cook-i1-n1-a1");
            let waiting = format!("{instance}-cook-i1-n2-a1");
            let pr = "https://github.com/example/scratch/pull/1";
            let plan = AgentTaskPlan::new("compact-child", Vec::new());
            lifecycle::submit_plan(&plan, Some(&published)).unwrap();
            lifecycle::record_promotion(
                &published,
                json!({
                    "status": "verified_no_changes",
                    "deterministic_gates": [{"id": "tests", "status": "succeeded"}]
                }),
            )
            .unwrap();
            let store = lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            lifecycle::record_cook_finalization_in_store(
                &store,
                &published,
                json!({
                    "status": "review_ready", "pr_number": 1, "pr_url": pr,
                }),
            )
            .unwrap();
            lifecycle::submit_plan(&plan, Some(&failed)).unwrap();
            lifecycle::record_promotion(
                &failed,
                json!({
                    "status": "gate_failed",
                    "deterministic_gates": [
                        {"id": "tests", "status": "failed"},
                        {"id": "lint", "status": "skipped"}
                    ]
                }),
            )
            .unwrap();
            let parse_status = |selectors: &[&str]| {
                let cli = Cli::try_parse_from(
                    ["homeboy", "agent-task", "status"]
                        .into_iter()
                        .chain(selectors.iter().copied()),
                )
                .unwrap();
                let Commands::AgentTask(args) = cli.command else {
                    panic!("expected agent-task")
                };
                let super::super::AgentTaskCommand::Status(args) = args.command else {
                    panic!("expected status")
                };
                args
            };
            let args = parse_status(&["--batch", instance]);
            let (report, code) = super::super::status::status_with_workflow_reader(args, |id| {
                assert_eq!(id, instance);
                Ok(json!({
                    "instance": instance, "workflow": "cook-batch", "status": "running",
                    "steps": {"cook": {"items": [
                        {"index": 0, "phase": "done", "run_id": published, "elapsed_ms": 1234},
                        {"index": 1, "phase": "done", "run_id": failed, "usage": {"wall_ms": 456}},
                        {"index": 2, "phase": "pending"}
                    ]}}
                }))
            })
            .unwrap();
            assert_eq!(code, 0);
            assert_eq!(report["count"], 3);
            assert_eq!(
                report["rows"][0]["gates"],
                json!({"passed": 1, "failed": 0, "pending": 0})
            );
            assert_eq!(report["rows"][0]["elapsed_ms"], 1234);
            assert!(report["rows"][2]["elapsed_ms"].is_null());
            let (many, _) =
                super::super::status::status(parse_status(&[&published, &failed])).unwrap();
            for index in 0..2 {
                for field in ["cook_id", "state", "pr_url", "gates"] {
                    assert_eq!(many["rows"][index][field], report["rows"][index][field]);
                }
                assert!(many["rows"][index]["elapsed_ms"].is_u64());
            }
            let text = render_agent_task_summary(AgentTaskSummaryKind::Status, &report).unwrap();
            assert_eq!(
                text.lines().skip(1).collect::<Vec<_>>(),
                [
                    format!("{published}\treview_ready\t{pr}\t1/0/0\t1.234s"),
                    format!("{failed}\tgate_failed\t-\t0/1/1\t0.456s"),
                    format!("{waiting}\tpending_admission\t-\t-\t-"),
                ]
            );
        });
    }

    #[test]
    fn batch_child_phase_counts_cover_execution_and_recovery() {
        assert_eq!(
            child_phase(&json!({
                "state": "succeeded", "publication": "succeeded_partial"
            })),
            "partial"
        );
        for (state, execution_phase, expected) in [
            ("queued", "admission", "queued"),
            ("running", "provider", "running"),
            ("running", "verifying", "gating"),
            ("candidate_recoverable", "done", "candidate_recoverable"),
            ("succeeded", "done", "succeeded"),
            ("failed", "done", "failed"),
            ("partial_failure", "done", "partial"),
            ("pending_admission", "", "pending_admission"),
        ] {
            assert_eq!(
                child_phase(&json!({"state": state, "execution_phase": execution_phase})),
                expected
            );
        }
    }

    #[test]
    fn cook_batch_status_refuses_other_workflows() {
        let error = batch_rollup("wf-other-1", "status", |_| {
            Ok(json!({"workflow": "other", "status": "running"}))
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("not a cook-batch"), "{error}");
    }

    #[test]
    fn issues_are_parsed_once_and_duplicates_refused() {
        let issues = parse_issues(&ISSUES.map(str::to_string)).unwrap();
        assert_eq!(issues[1].key, "chubes4/homeboy-cook-scratch#2");
        assert!(parse_issues(&[ISSUES[0].to_string(), ISSUES[0].to_string()]).is_err());
        assert!(parse_issues(&["https://example.test/pulls/1".to_string()]).is_err());
    }
}
