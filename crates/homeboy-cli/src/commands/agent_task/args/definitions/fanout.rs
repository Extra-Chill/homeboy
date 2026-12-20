use clap::{Args, Subcommand};

use super::cook::CookOptions;

#[derive(Args, Debug)]
pub struct AgentTaskFanoutArgs {
    #[command(subcommand)]
    pub command: AgentTaskFanoutCommand,
}

#[derive(Subcommand, Debug)]
pub enum AgentTaskFanoutCommand {
    /// Plan a wave of independent Cooks, or admit it with `--run-plan`.
    ///
    /// Shorthand for a `homeboy/workflow/v1` instance: a `preflight` step
    /// (`agent-task batch-preflight`) checks the shared gates once after
    /// admission, a `prepare` step
    /// (`agent-task batch-prepare`) resolves the base once, names each child's
    /// branch, and seeds the Lab runner with the shared base workspace bundle;
    /// a `cook` fan-out step then needs both and runs one `agent-task cook` per task, at most
    /// `--max-concurrency` at a time, and its `--join` decides whether the batch
    /// succeeded. Without `--run-plan` the command prints the compiled workflow
    /// and admits nothing. Observe the instance and its child Cook ids with
    /// `homeboy workflow status <instance>` and cancel it with `homeboy workflow
    /// cancel <instance>`; re-running the same command reports
    /// the same instance.
    ///
    /// Every child requires a deterministic gate from shared --verify/
    /// --private-verify inputs. A child that cannot verify its work cannot
    /// promote it (#9838).
    #[command(
        override_usage = "homeboy agent-task fanout cook-batch [OPTIONS] [--run-plan] <ISSUE_URL>...\n       homeboy agent-task fanout cook-batch [OPTIONS] [--run-plan] --manifest <FILE>",
        after_help = "Quick start (admit the batch):\n  homeboy agent-task fanout cook-batch --run-plan --repo REPO --verify 'homeboy review test REPO' ISSUE_URL...\n  homeboy agent-task fanout cook-batch --run-plan --repo REPO --verify 'homeboy review test REPO' --manifest tasks.json\n  tasks.json: [{\"prompt_file\":\"task.md\",\"slug\":\"private-task\"}]\n\nOmit --repo to infer a registered component from issue URLs in one GitHub repository. Pass --repo explicitly to select a component.\n\nTwo phases: without --run-plan, cook-batch prints the compiled workflow and admits nothing. Add --run-plan to admit it; then list its child Cook ids, states, candidates, and next actions with `homeboy workflow status <instance>`, follow it with `homeboy runs watch <instance>`, and stop it with `homeboy workflow cancel <instance>`.\n\nVerification is required: every child needs a shared --verify/--private-verify gate.\n\nPrompts: each child's prompt is its issue URL, or --prompt-template. Template variables use single braces: {issue_url}, {issue_ref}, {repo}, {branch}, {worktree}; other {name} text stays as written, and a {{...}} reference is rejected before submission. Give one child its own prompt with --issue-prompt-file ISSUE_URL=PATH (repeatable).\n\nPlacement: run every child on Lab with:\n  homeboy agent-task fanout cook-batch --placement lab --repo REPO --verify 'homeboy review test REPO' ISSUE_URL... --run-plan\n--placement places each child Cook; the batch itself always runs on this controller.\n\nJoin: `--join all` (default) needs every child to succeed; `--join any` one; `--join N` at least N.\n\nUse --help-full for provider, gate, and environment controls."
    )]
    CookBatch(Box<AgentTaskFanoutCookBatchArgs>),
}

#[derive(Args, Debug, Clone)]
#[command(disable_help_flag = true)]
pub struct AgentTaskFanoutCookBatchArgs {
    /// Show compact task-first cook-batch help. Use `--help-full` for the
    /// complete cook-batch option reference.
    #[arg(short = 'h', long, action = clap::ArgAction::HelpShort)]
    pub help: Option<bool>,
    /// Show the complete cook-batch option reference.
    #[arg(long = "help-full", action = clap::ArgAction::HelpLong)]
    pub help_full: Option<bool>,
    /// GitHub issue URL cooked by one child of the wave. Repeat for multiple
    /// issues; every URL must be unique. Without --repo, all URLs must belong
    /// to one GitHub repository mapping to exactly one registered component.
    #[arg(value_name = "ISSUE_URL", required_unless_present = "manifest")]
    pub issues: Vec<String>,
    /// JSON task array. Prompt paths are relative to the manifest.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["issues", "prompt_template", "issue_prompt_files"])]
    pub manifest: Option<std::path::PathBuf>,
    /// Registered repository/component slug, `owner/repo`, or exact registered
    /// primary checkout path, resolved as `agent-task cook --repo` resolves it.
    #[arg(long = "repo", value_name = "REPO_SLUG_OR_PRIMARY_PATH")]
    pub repo: Option<String>,
    /// Pull-request base branch every child is cut from and targets. When
    /// omitted, `batch-prepare` resolves the repository's remote default branch.
    #[arg(long = "base", value_name = "BRANCH")]
    pub base: Option<String>,
    /// Prefix for generated child branches. Each child branch is
    /// `<PREFIX>/issue-<number>-<repo-slug>` (default `fix`).
    #[arg(long = "branch-prefix", default_value = "fix", value_name = "PREFIX")]
    pub branch_prefix: String,
    /// Workflow instance name. Distinct names run the same batch separately;
    /// the same name (or none) re-attaches to the existing instance.
    #[arg(long = "fanout-id", value_name = "ID")]
    pub fanout_id: Option<String>,
    /// Prompt template rendered for every child cook. Its variables use single
    /// braces: `{issue_url}` (the child's issue URL), `{issue_ref}`
    /// (`owner/repo#N`), `{repo}` (repository name), `{branch}` (the child's
    /// branch), and `{worktree}` (the child's worktree handle). Other `{name}`
    /// text stays as written; a `{{...}}` reference is rejected before submission. When
    /// omitted, each child's prompt is its issue URL.
    #[arg(long = "prompt-template", value_name = "TEXT")]
    pub prompt_template: Option<String>,
    /// Prompt for one child, read from a file: `ISSUE_URL=PATH`. That child's
    /// prompt is the file's text instead of the template or its issue URL.
    /// Repeat for each child that needs its own context. Homeboy snapshots
    /// the file at submission; relative paths use the invocation directory.
    #[arg(long = "issue-prompt-file", value_name = "ISSUE_URL=PATH")]
    pub issue_prompt_files: Vec<String>,
    #[command(flatten)]
    pub cook: CookOptions,
    /// Lab admission lane every child Cook inherits, as `agent-task cook
    /// --priority`: `high` waiters take a freed Lab slot before `normal` ones.
    /// Defaults to `normal`, or to HOMEBOY_LAB_PRIORITY when set.
    #[arg(long, value_name = "LANE", value_parser = ["normal", "high"])]
    pub priority: Option<String>,
    /// Maximum number of child cooks to run at once. Defaults to the host's
    /// `/agent_task/max_batch_concurrency` config or 4.
    #[arg(
        long = "max-concurrency",
        value_parser = clap::value_parser!(u32).range(1..),
        value_name = "N"
    )]
    pub max_concurrency: Option<u32>,
    /// Wall-clock budget, in seconds, for the whole batch. On expiry the
    /// workflow ends `budget_exhausted` and cancels every running child.
    #[arg(
        long = "max-duration",
        value_parser = clap::value_parser!(u64).range(1..),
        value_name = "SECONDS"
    )]
    pub max_duration: Option<u64>,
    /// When the batch succeeds: `all` (default) every child, `any` at least
    /// one, or a number N for at least N children.
    #[arg(long = "join", default_value = "all", value_name = "all|any|N", value_parser = parse_join)]
    pub join: CookBatchJoin,
    /// Validate the batch and print the compiled workflow without admitting it.
    /// This is also the default without `--run-plan`.
    #[arg(long = "preview", conflicts_with = "run_plan")]
    pub preview: bool,
    /// Admit the compiled workflow instance and return its identity.
    #[arg(long = "run-plan")]
    pub run_plan: bool,
}

/// The `--join` fan-in policy of a cook-batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CookBatchJoin {
    All,
    Any,
    MinSucceeded(u32),
}

fn parse_join(value: &str) -> Result<CookBatchJoin, String> {
    match value {
        "all" => Ok(CookBatchJoin::All),
        "any" => Ok(CookBatchJoin::Any),
        number => number
            .parse::<u32>()
            .ok()
            .filter(|min| *min >= 1)
            .map(CookBatchJoin::MinSucceeded)
            .ok_or_else(|| "expected `all`, `any`, or a positive number of children".to_string()),
    }
}

/// `agent-task batch-prepare`: the planning step of a cook-batch workflow.
#[derive(Args, Debug, Clone)]
pub struct AgentTaskBatchPrepareArgs {
    /// GitHub issue URL of one child. Repeat for every child of the batch.
    #[arg(value_name = "ISSUE_URL", required_unless_present = "base_only")]
    pub issues: Vec<String>,
    /// Only prepare the shared base; child inputs are in the workflow.
    #[arg(long, conflicts_with = "issues", hide = true)]
    pub base_only: bool,
    /// Registered repository/component slug, `owner/repo`, or exact registered
    /// primary checkout path, resolved as `agent-task cook --repo` resolves it.
    #[arg(long = "repo", value_name = "REPO_SLUG_OR_PRIMARY_PATH")]
    pub repo: String,
    /// Base branch. When omitted, the repository's remote default branch.
    #[arg(long = "base", value_name = "BRANCH")]
    pub base: Option<String>,
    /// Prefix for generated child branches (default `fix`).
    #[arg(long = "branch-prefix", default_value = "fix", value_name = "PREFIX")]
    pub branch_prefix: String,
    /// Prompt template rendered for every child; see `fanout cook-batch`.
    #[arg(long = "prompt-template", value_name = "TEXT")]
    pub prompt_template: Option<String>,
    /// One child's own prompt, `ISSUE_URL=TEXT`; see `--issue-prompt-file`.
    #[arg(long = "issue-prompt", value_name = "ISSUE_URL=TEXT")]
    pub issue_prompts: Vec<String>,
    /// Lab runner the children run on. Its workspace bundle for the base
    /// commit is transferred once here and reused by every child.
    #[arg(long = "bundle-runner", value_name = "RUNNER_ID")]
    pub bundle_runner: Option<String>,
}

/// `agent-task batch-preflight`: the gate readiness step of a cook-batch
/// workflow. It runs the single-Cook gate preflight once for the batch, after
/// the instance is admitted, and every child Cook step needs it.
#[derive(Args, Debug, Clone)]
pub struct AgentTaskBatchPreflightArgs {
    /// Registered repository/component slug whose checkout the gates run in.
    #[arg(long = "repo", value_name = "REPO_SLUG_OR_PRIMARY_PATH")]
    pub repo: String,
    /// Lab runner the children run on; its gates are preflighted there.
    #[arg(long = "lab-runner", value_name = "RUNNER_ID")]
    pub lab_runner: Option<String>,
    /// Base branch the children are cut from; its gates must pass there
    /// (default: the repository default branch).
    #[arg(long = "base", value_name = "BRANCH")]
    pub base: Option<String>,
    #[command(flatten)]
    pub cook: CookOptions,
}
