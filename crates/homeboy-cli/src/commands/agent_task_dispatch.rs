use clap::Args;

use homeboy::agents::agent_task_dispatch_service::{AgentTaskDispatchCommand, DispatchCoreInputs};

/// Provider dispatch inputs: how the agent task is provisioned and how many
/// times it may run. Controls the task prompts, provider/client context, and
/// the execution/retry budget shared by every dispatch entrypoint.
//
// Implementation note (not shown in `--help`): this group is flattened into
// `DispatchArgs` so the `--tasks/--client-context/--max-provider-executions/--queue-only`
// flags are declared once and stay identical across carriers
// (#5187).
#[derive(Args, Debug, Clone)]
pub struct DispatchCoreArgs {
    /// Reserved batch input. Use `agent-task fanout cook-batch` for task waves.
    #[arg(long = "tasks", value_name = "JSON", hide = true)]
    pub tasks_json: Option<String>,

    /// Opaque client context JSON object, @file, or - for stdin.
    #[arg(long = "client-context", value_name = "JSON")]
    pub client_context: Option<String>,

    /// Maximum total provider executions per task, including same-provider
    /// retries and provider rotations. For Cook, this must be at least
    /// --max-attempts plus the configured rotation allowance; use
    /// --max-same-provider-retries for gate and review-form remediation.
    /// A cap that cannot fund configured rotation is rejected. When omitted,
    /// defaults to the total executions required by the configured policy.
    #[arg(long = "max-provider-executions", value_name = "N")]
    pub attempts: Option<u32>,

    /// Same-provider retries allowed after the first provider execution. Cook
    /// needs one for each possible gate or required review-form remediation;
    /// provider rotations cannot replace those retries. Defaults to 0; a
    /// configured provider rotation never funds these.
    #[arg(long = "max-same-provider-retries", value_name = "N")]
    pub same_provider_retries: Option<u32>,

    /// Persist the run for a daemon/runner but do not execute immediately.
    #[arg(long)]
    pub queue_only: bool,

    /// Provider wall-clock timeout in milliseconds for each provider execution
    /// (default 1200000 = 20 min). This is the base deadline: a provider still
    /// producing output when it arrives is extended in 10-minute steps up to
    /// 3x the base (60 min by default; set a task's `limits.max_timeout_ms` to
    /// change or disable that), while one that has gone quiet stops there. Cook
    /// reports the resolved value in its preamble; a plan's
    /// `options.timeout_ms` carries the same budget into `agent-task run-plan`.
    #[arg(long = "timeout-ms", value_name = "MS")]
    pub timeout_ms: Option<u64>,

    /// Command pattern the provider agent must not run. Repeatable, and
    /// additive to the host-level `agent_task.command_policy` config.
    ///
    /// A pattern is a token sequence matched anywhere in the command line, so
    /// `--deny-command 'cargo test'` also refuses
    /// `timeout 1200 cargo test -p foo`. `*` globs within a token
    /// (`'cargo *'`) and `**` spans whole tokens (`'cargo ** test'`).
    ///
    /// Refusals are structured: the agent receives a `denied` tool result
    /// carrying the reason and the alternative, and the refusal is recorded in
    /// run evidence.
    #[arg(long = "deny-command", value_name = "PATTERN")]
    pub deny_command: Vec<String>,

    /// Command pattern the provider agent may run. Supplying any
    /// `--allow-command` switches the policy to allow-list mode: every command
    /// that does not match one of these patterns is refused.
    #[arg(long = "allow-command", value_name = "PATTERN")]
    pub allow_command: Vec<String>,

    /// Why the command policy exists, returned verbatim to the agent with every
    /// refusal. Telling the agent what to do instead (e.g. "this host routes
    /// builds to CI; make your edits and push") converts a refused command into
    /// correct behaviour rather than a wasted budget.
    #[arg(long = "command-policy-reason", value_name = "TEXT")]
    pub command_policy_reason: Option<String>,

    #[arg(
        long = "resolved-provider-policy",
        hide = true,
        value_name = "JSON",
        value_parser = parse_resolved_provider_policy
    )]
    pub resolved_provider_policy:
        Option<homeboy::agents::agent_task_dispatch_service::ResolvedAgentTaskProviderPolicy>,
}

fn parse_resolved_provider_policy(
    raw: &str,
) -> Result<homeboy::agents::agent_task_dispatch_service::ResolvedAgentTaskProviderPolicy, String> {
    serde_json::from_str(raw)
        .map_err(|error| format!("invalid resolved provider policy JSON: {error}"))
}

impl From<DispatchCoreArgs> for DispatchCoreInputs {
    fn from(args: DispatchCoreArgs) -> Self {
        DispatchCoreInputs {
            tasks_json: args.tasks_json,
            provider_config: None,
            client_context: args.client_context,
            attempts: args.attempts,
            same_provider_retries: args.same_provider_retries,
            queue_only: args.queue_only,
            timeout_ms: args.timeout_ms,
            resolved_provider_policy: args.resolved_provider_policy,
            deny_command: args.deny_command,
            allow_command: args.allow_command,
            command_policy_reason: args.command_policy_reason,
            acknowledge_model_override: false,
        }
    }
}

/// `--repo` selectors in declared order. The first is the primary repository
/// the Cook works in; each further one is a linked component of a
/// multi-component Cook (#20274).
#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct CookRepos {
    /// Repository or configured component slug, e.g. sample-plugin. Cook also
    /// accepts a local checkout path or a GitHub owner/repo, configured
    /// component aliases, preserves the canonical owning repository
    /// for provisioning and task grouping, and resolves the execution component
    /// separately. It infers both from an explicit --workspace or --cwd Git
    /// checkout when its configured remote mapping is unambiguous; an explicit
    /// value must match the checkout.
    ///
    /// Repeat --repo for one task that spans several components. The first is
    /// the primary component the provider works in; each further component
    /// gets its own Homeboy-managed worktree on the Cook branch, which verify
    /// gates reach as `{workspace:<component>}`. Finalization opens one linked
    /// pull request per changed component, merged in --repo order.
    #[arg(id = "repo", long = "repo", value_name = "REPO")]
    selectors: Vec<String>,
}

impl CookRepos {
    pub fn from_selectors(selectors: impl IntoIterator<Item = String>) -> Self {
        Self {
            selectors: selectors.into_iter().collect(),
        }
    }

    /// The primary repository selector.
    pub fn primary(&self) -> Option<&str> {
        self.selectors.first().map(String::as_str)
    }

    /// Replace the primary selector with its resolved identity.
    pub fn set_primary(&mut self, repo: String) {
        match self.selectors.first_mut() {
            Some(primary) => *primary = repo,
            None => self.selectors.push(repo),
        }
    }

    /// Linked component selectors, in declared order.
    pub fn linked(&self) -> &[String] {
        self.selectors.get(1..).unwrap_or_default()
    }
}

#[derive(Args, Debug, Clone)]
pub struct DispatchArgs {
    /// Inline prompt, `@<path>` to read a file, `-` to read stdin, or
    /// `@prompt:<id>` for a stored prompt.
    ///
    /// Prefer `@<path>` or `-` for anything containing Markdown code spans,
    /// quotes, or `$` expressions: an inline prompt is interpreted by your shell
    /// before Homeboy receives it. Bytes and newlines are preserved exactly.
    ///
    ///   --prompt @task.md
    ///   cat task.md | homeboy agent-task cook --prompt - ...
    #[arg(long, value_name = "PROMPT")]
    pub prompt: Option<String>,
    #[arg(skip)]
    pub prompt_is_literal: bool,

    /// Reserved batch input retained for forward-compatible command decoding.
    #[arg(long = "task", value_name = "PROMPT", hide = true)]
    pub tasks: Vec<String>,

    /// Existing local repo checkout or worktree path to cook in. For Cook,
    /// omitting --repo infers its configured component when the Git remote maps
    /// unambiguously to one registered component.
    #[arg(long, value_name = "PATH")]
    pub cwd: Option<String>,

    /// Homeboy workspace ID or existing local workspace path to cook in. For
    /// Cook, omitting --repo infers its configured component when the workspace
    /// Git remote maps unambiguously to one registered component.
    #[arg(long, value_name = "ID_OR_PATH")]
    pub workspace: Option<String>,

    #[command(flatten)]
    pub repo: CookRepos,

    /// Issue, PR, or tracker URL recorded as task provenance. When Cook derives
    /// a destination, accepts GitHub issues (https://github.com/<owner>/<repo>/issues/<n>),
    /// GitHub PRs (https://github.com/<owner>/<repo>/pull/<n>), or Linear issues
    /// (https://linear.app/<workspace>/issue/<KEY-N>[/<slug>]).
    #[arg(long, value_name = "URL")]
    pub task_url: Option<String>,

    #[command(flatten)]
    pub cook: super::agent_task::args::CookOptions,

    /// Controller-owned abstract executor capabilities compiled from workflow declarations.
    #[arg(skip)]
    pub required_capabilities: Vec<String>,

    /// Maximum number of task cells to run at once.
    #[arg(long, default_value_t = 1, value_name = "N")]
    pub concurrency: usize,

    /// Optional durable run id. Generated when omitted.
    #[arg(long, value_name = "ID")]
    pub run_id: Option<String>,

    #[command(flatten)]
    pub core: DispatchCoreArgs,
}

impl std::ops::Deref for DispatchArgs {
    type Target = super::agent_task::args::CookOptionValues;
    fn deref(&self) -> &Self::Target {
        &self.cook.values
    }
}

impl std::ops::DerefMut for DispatchArgs {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.cook.values
    }
}

impl From<DispatchArgs> for AgentTaskDispatchCommand {
    fn from(args: DispatchArgs) -> Self {
        let mut core: DispatchCoreInputs = args.core.into();
        core.provider_config = args.cook.values.provider_config;
        core.acknowledge_model_override = args.cook.values.acknowledge_model_override;
        AgentTaskDispatchCommand {
            prompt: args.prompt,
            prompt_is_literal: args.prompt_is_literal,
            tasks: args.tasks,
            cwd: args.cwd,
            workspace: args.workspace,
            repo: args.repo.primary().map(str::to_string),
            component: None,
            task_url: args.task_url,
            backend: args.cook.values.backend,
            selector: args.cook.values.selector,
            model: args.cook.values.model,
            required_capabilities: args.required_capabilities,
            secret_env: args.cook.values.secret_env,
            concurrency: args.concurrency,
            run_id: args.run_id,
            task_id: None,
            core,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::with_isolated_home;
    use homeboy::agents::agent_task::AgentTaskRequest;
    use homeboy::agents::agent_task::{AgentTaskOutcome, AgentTaskOutcomeStatus};
    use homeboy::agents::agent_task_dispatch_service;
    use homeboy::agents::agent_task_dispatch_service::ResolvedAgentTaskProviderPolicy;
    use homeboy::agents::agent_task_prompts;
    use homeboy::agents::agent_task_schedule::AgentTaskExecutionContext;
    use homeboy::agents::agent_task_schedule::AgentTaskPlan;
    use homeboy::agents::agent_task_scheduler::AgentTaskExecutorAdapter;

    use std::sync::Arc;

    #[test]
    fn dispatch_adapter_preserves_queue_only_envelope_shape() {
        with_isolated_home(|_| {
            let workspace = tempfile::tempdir().expect("workspace");

            let (value, exit_code) = agent_task_dispatch_service::run_dispatch_command(
                dispatch_args(DispatchArgOverrides {
                    prompt: Some("Queue this minion.".to_string()),
                    cwd: Some(workspace.path().display().to_string()),
                    run_id: Some("dispatch-queued".to_string()),
                    core: DispatchCoreInputs {
                        queue_only: true,
                        ..DispatchCoreInputs::default()
                    },
                    ..DispatchArgOverrides::default()
                })
                .into(),
                Arc::new(NoopExecutor),
            )
            .expect("dispatch queued");

            assert_eq!(exit_code, 0);
            assert_eq!(
                value["schema"],
                agent_task_dispatch_service::DISPATCH_RESULT_SCHEMA
            );
            assert_eq!(value["run_id"], "dispatch-queued");
            assert_eq!(value["queued"], true);
            assert_eq!(value["state"], "queued");
            assert!(value["plan_path"]
                .as_str()
                .expect("plan path")
                .ends_with("plan.json"));
        });
    }

    #[test]
    fn dispatch_adapter_resolves_stored_prompt_reference_before_queueing_plan() {
        with_isolated_home(|_| {
            agent_task_prompts::save_prompt("homeboy-7388", "Cook from stored prompt.")
                .expect("save prompt");

            let (value, exit_code) = agent_task_dispatch_service::run_dispatch_command(
                dispatch_args(DispatchArgOverrides {
                    prompt: Some("@prompt:homeboy-7388".to_string()),
                    run_id: Some("dispatch-stored-prompt".to_string()),
                    core: DispatchCoreInputs {
                        queue_only: true,
                        ..DispatchCoreInputs::default()
                    },
                    ..DispatchArgOverrides::default()
                })
                .into(),
                Arc::new(NoopExecutor),
            )
            .expect("dispatch queued");

            assert_eq!(exit_code, 0);
            let plan_path = value["plan_path"].as_str().expect("plan path");
            let raw = std::fs::read_to_string(plan_path).expect("read queued plan");
            let plan: AgentTaskPlan = serde_json::from_str(&raw).expect("decode queued plan");

            assert_eq!(plan.tasks[0].instructions, "Cook from stored prompt.");
            assert_eq!(
                plan.tasks[0].metadata["prompt_source"],
                "@prompt:homeboy-7388"
            );
            assert_eq!(
                plan.tasks[0].metadata["prompt_store"]["reference"],
                "prompt:homeboy-7388"
            );
        });
    }

    #[test]
    fn dispatch_request_uses_declared_default_backend_when_backend_is_absent() {
        let request = agent_task_dispatch_service::resolve_dispatch_request_with_default(
            DispatchArgs {
                prompt: Some("run with default".to_string()),
                prompt_is_literal: false,
                tasks: Vec::new(),
                cwd: None,
                workspace: None,
                repo: CookRepos::default(),
                task_url: None,
                cook: Default::default(),
                required_capabilities: Vec::new(),
                concurrency: 1,
                run_id: None,
                core: DispatchCoreArgs {
                    tasks_json: None,
                    client_context: None,
                    attempts: Some(1),
                    same_provider_retries: Some(0),
                    queue_only: false,
                    timeout_ms: None,
                    resolved_provider_policy: None,
                    deny_command: Vec::new(),
                    allow_command: Vec::new(),
                    command_policy_reason: None,
                },
            }
            .into(),
            || Some("fake-default".to_string()),
        )
        .expect("default backend request");

        assert_eq!(request.backend, "fake-default");
    }

    #[test]
    fn submitted_provider_policy_ignores_runner_default_backend() {
        let mut args = dispatch_args(DispatchArgOverrides::default());
        args.backend = None;
        args.model = Some("controller-model".to_string());
        args.required_capabilities = vec!["runner-capability".to_string()];
        args.secret_env = vec!["RUNNER_SECRET".to_string()];
        args.core.resolved_provider_policy = Some(ResolvedAgentTaskProviderPolicy {
            backend: "controller-backend".to_string(),
            selector: Some("controller-selector".to_string()),
            model: Some("controller-model".to_string()),
            rotation: None,
            rotation_starts_with_first_entry: false,
            retry: Default::default(),
            liveness_timeout_ms: None,
        });

        let request =
            agent_task_dispatch_service::resolve_dispatch_request_with_default(args.into(), || {
                Some("runner-backend".to_string())
            })
            .expect("submitted policy request");

        assert_eq!(request.backend, "controller-backend");
        assert_eq!(request.selector.as_deref(), Some("controller-selector"));
        assert_eq!(request.model.as_deref(), Some("controller-model"));
        assert_eq!(request.required_capabilities, ["runner-capability"]);
        assert_eq!(request.secret_env, ["RUNNER_SECRET"]);
    }

    struct NoopExecutor;

    impl AgentTaskExecutorAdapter for NoopExecutor {
        fn execute(
            &self,
            request: AgentTaskRequest,
            _context: AgentTaskExecutionContext,
        ) -> AgentTaskOutcome {
            AgentTaskOutcome {
                task_id: request.task_id,
                status: AgentTaskOutcomeStatus::Succeeded,
                summary: Some("ok".to_string()),
                ..Default::default()
            }
        }
    }

    #[derive(Default)]
    struct DispatchArgOverrides {
        prompt: Option<String>,
        cwd: Option<String>,
        workspace: Option<String>,
        repo: Option<String>,
        task_url: Option<String>,
        secret_env: Vec<String>,
        concurrency: usize,
        run_id: Option<String>,
        backend: Option<String>,
        core: DispatchCoreInputs,
    }

    fn dispatch_args(overrides: DispatchArgOverrides) -> DispatchArgs {
        let mut cook = super::super::agent_task::args::CookOptions::default();
        cook.backend = Some(overrides.backend.unwrap_or_else(|| "fixture".to_string()));
        cook.secret_env = overrides.secret_env;
        cook.provider_config = overrides.core.provider_config;
        cook.acknowledge_model_override = overrides.core.acknowledge_model_override;
        DispatchArgs {
            prompt: overrides.prompt,
            prompt_is_literal: false,
            tasks: Vec::new(),
            cwd: overrides.cwd,
            workspace: overrides.workspace,
            repo: CookRepos::from_selectors(overrides.repo),
            task_url: overrides.task_url,
            cook,
            required_capabilities: Vec::new(),
            concurrency: if overrides.concurrency == 0 {
                1
            } else {
                overrides.concurrency
            },
            run_id: overrides.run_id,
            core: DispatchCoreArgs {
                tasks_json: overrides.core.tasks_json,
                client_context: overrides.core.client_context,
                attempts: overrides.core.attempts,
                same_provider_retries: overrides.core.same_provider_retries,
                queue_only: overrides.core.queue_only,
                timeout_ms: overrides.core.timeout_ms,
                resolved_provider_policy: overrides.core.resolved_provider_policy,
                deny_command: overrides.core.deny_command,
                allow_command: overrides.core.allow_command,
                command_policy_reason: overrides.core.command_policy_reason,
            },
        }
    }
}
