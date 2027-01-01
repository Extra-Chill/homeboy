//! Cook request preparation, admission, and execution transitions.

use super::run::*;
use homeboy::agents::agent_task::WorkspaceEvidence;
use homeboy_engine_primitives::phase_timing::PhaseTimer;

pub(crate) fn record_cook_provision(plan: &mut AgentTaskPlan, provision: Value) {
    plan.metadata["cook_provision"] = provision.clone();
    if let Some(task) = plan.tasks.first_mut() {
        if !task.metadata.is_object() {
            task.metadata = serde_json::json!({});
        }
        task.metadata["worktree_provision"] = provision;
    }
}

/// Validates Cook input authority before destination provisioning, provider
/// discovery, or any other external effect starts.
pub(super) fn validate_cook_source_authority(
    args: &AgentTaskCookArgs,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
) -> homeboy::core::Result<()> {
    if args.no_finalize {
        if let Some(provenance) = provenance {
            provenance
                .require_sources(
                    &["no_finalize"],
                    &[crate::cli_surface::ArgumentSource::CommandLine],
                )
                .map_err(|error| {
                    homeboy::core::Error::validation_invalid_argument(
                        "no_finalize",
                        "--no-finalize must be explicitly authorized on the command line",
                        Some(serde_json::to_string(&error).expect("source policy serializes")),
                        None,
                    )
                })?;
        }
    }
    Ok(())
}

/// Shared ordering boundary for preview, execution, handoff and admission.
/// Repository metadata supplies default gates, but destination/base resolution
/// must not start until the request (including queue-only refusal) is valid.
pub(crate) fn prepare_cook_request(
    args: &mut AgentTaskCookArgs,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
) -> homeboy::core::Result<Option<ResolvedCookRepository>> {
    let preflight = homeboy::core::parsed_command_preflight::captured_result();
    prepare_cook_request_for_placement(args, provenance, preflight.as_ref(), true)
}

pub(super) fn prepare_cook_request_for_placement(
    args: &mut AgentTaskCookArgs,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
    preflight: Option<&homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult>,
    check_branch_claim: bool,
) -> homeboy::core::Result<Option<ResolvedCookRepository>> {
    // Every Cook path prepares here, including a queued admission's replay of
    // its raw argv, so the `--task-url` prompt is derived here too.
    default_cook_prompt_from_task_url(args);
    // Gate files become gate programs here, so controller admission validates
    // the same `--verify-file` program the runner later executes (#19524).
    args.gates.snapshot_file_inputs()?;
    args.repro.snapshot_file_inputs()?;
    // Admission judges the operator's request, exactly as the CLI entry check
    // does. Preview shares the checks except that it can disclose a missing
    // publication gate without refusing to resolve the plan. Component default
    // gates are added afterwards and never satisfy that requirement.
    let repository = validate_cook_inputs(args, provenance, check_branch_claim)?;
    let component = repository.as_ref().map(|repo| &repo.component);
    super::run_linked_components::validate_cook_workspace_placeholders(
        args,
        component.map(|component| component.id.as_str()),
    )?;
    // Queued Lab admission also prepares here, before it persists a replay.
    let mut gates: homeboy::agents::agent_task_gate::VerifyGateOptions = args.gates.clone().into();
    args.repro.apply_to(&mut gates);
    // Preview and queued admission both prepare against the captured placement,
    // before provisioning a destination or starting a provider attempt.
    let cook_uses_lab = preflight.is_some_and(|result| {
        result.placement.selected == homeboy_lab_contract::EffectiveExecutionPlacement::Lab
    });
    gates.validate_gate_environment_placement(cook_uses_lab)?;
    gates.select_extension_inputs()?;
    args.gates.gate_extension_inputs = gates.gate_environment.extension_inputs;
    Ok(repository)
}

/// Validate operator-supplied publication subjects before Cook has side effects.
/// Components whose releases version from commit subjects require conventional
/// subjects; all others accept any non-empty subject.
pub(super) fn validate_cook_subjects(
    title: Option<&str>,
    commit_message: Option<&str>,
    title_policy: PrTitlePolicy,
) -> homeboy::core::Result<()> {
    for (argument, subject) in [
        ("title", title),
        (
            "commit-message",
            commit_message.map(|message| message.lines().next().unwrap_or("")),
        ),
    ] {
        let Some(subject) = subject else {
            continue;
        };
        let message = match title_policy {
            PrTitlePolicy::ConventionalCommit if !homeboy::core::git::is_conventional_subject(subject) => format!(
                "Cook requires a conventional subject for this component: type(scope)?!?: subject; types: {}. Bumps: feat = minor, fix and other types = patch, ! = major",
                homeboy::core::git::CONVENTIONAL_COMMIT_TYPES.join(", ")
            ),
            PrTitlePolicy::Plain if subject.trim().is_empty() => {
                "Cook requires a non-empty, specific subject".to_string()
            }
            _ => continue,
        };
        return Err(homeboy::core::Error::validation_invalid_argument(
            argument,
            message,
            Some(subject.to_string()),
            None,
        ));
    }
    Ok(())
}

/// The Cook admission validation (#20354): every static, pre-provisioning
/// check that can reject a Cook. It covers the argument and gate rules
/// (including test-gate inference), the repository/component identity, and
/// the identity of an already materialized destination. Preview, synchronous
/// submission, the detaching submitting process and the detached child all
/// call this one function before any lifecycle record exists, so a Cook that
/// passes here cannot fail later on any of these checks. It binds the resolved
/// repository identity onto `args` and returns the resolved repository.
pub(crate) fn validate_cook_admission(
    args: &mut AgentTaskCookArgs,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
) -> homeboy::core::Result<Option<ResolvedCookRepository>> {
    validate_cook_inputs(args, provenance, true)
}

fn validate_cook_inputs(
    args: &mut AgentTaskCookArgs,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
    check_branch_claim: bool,
) -> homeboy::core::Result<Option<ResolvedCookRepository>> {
    let repository = resolve_cook_repository(args);
    let component = repository
        .as_ref()
        .ok()
        .and_then(|repo| repo.as_ref())
        .map(|repo| &repo.component);
    let source_cwd = super::run_repository::registered_primary_cook_cwd(args);
    if let Some(path) = &source_cwd {
        super::run_destination::use_primary_cook_source(args, path)?;
    }
    validate_cook_request(args, provenance, PrTitlePolicy::for_component(component))?;
    super::run_destination::validate_cook_destination_inputs(args)?;
    let repository = repository?;
    validate_existing_cook_destination(args)?;
    if check_branch_claim {
        preflight_pull_request_branch_claim(args, repository.as_ref())?;
    }
    super::run_base_admission::validate_explicit_cook_base(args, repository.as_ref())?;
    if !args.preview && cook_needs_publication_gate(args) {
        let inferred = if repository.is_some() && !args.gates.no_component_test_gate {
            let mut resolved = resolve_cook_destination(args.clone(), repository.as_ref())?;
            super::run_destination::prepare_cook_gate_contract(
                &mut resolved,
                repository.as_ref(),
                false,
            )?
            .infers_publication_gate(&resolved)
        } else {
            false
        };
        if !inferred {
            return Err(missing_cook_verify_gate_error());
        }
    }
    Ok(repository)
}

/// An already materialized destination (`--cwd` or `--to-worktree`) must be a
/// linked worktree of the selected repository, and a co-supplied `--cwd` and
/// `--to-worktree` must name the same one. An unmaterialized handle is a
/// provisioning request and is checked when the provider creates it.
fn validate_existing_cook_destination(args: &AgentTaskCookArgs) -> homeboy::core::Result<()> {
    let Some(destination) = args.dispatch.cwd.as_deref().or(args.to_worktree.as_deref()) else {
        return Ok(());
    };
    let Some(path) = cook_workspace_path(destination)? else {
        return Ok(());
    };
    validate_cook_destination_identity(args, &path)?;
    if let (Some(_), Some(handle)) = (&args.dispatch.cwd, &args.to_worktree) {
        validate_cook_cwd_destination_identity(&path, handle)?;
    }
    Ok(())
}

/// The static reviewer-safe gate rule (#15672). The Cook spine enforces it too.
fn validate_cook_reviewer_visible_gates(args: &AgentTaskCookArgs) -> homeboy::core::Result<()> {
    homeboy::agents::agent_task_service::validate_reviewer_visible_gates(
        args.gates
            .visible_programs()?
            .iter()
            .map(|(flag, program)| (*flag, program.as_str())),
        None,
    )?;
    homeboy::agents::agent_task_service::validate_reviewer_visible_gates(
        args.repro
            .programs()?
            .iter()
            .map(|(flag, program)| (*flag, program.as_str())),
        None,
    )
}

/// Whether a finalizing Cook is missing a declared or inferable publication gate.
pub(super) fn cook_needs_publication_gate(args: &AgentTaskCookArgs) -> bool {
    !args.gates.has_deterministic_gate() && !args.repro.is_declared() && !args.no_finalize
}

fn validate_cook_request(
    args: &AgentTaskCookArgs,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
    title_policy: PrTitlePolicy,
) -> homeboy::core::Result<()> {
    validate_cook_source_authority(args, provenance)?;
    if args
        .admission_key
        .as_ref()
        .is_some_and(|key| key.trim().is_empty())
    {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "admission-key",
            "--admission-key must not be empty",
            None,
            None,
        ));
    }
    if let Some(task_url) = args.dispatch.task_url.as_deref() {
        homeboy::agents::agent_task_service::owned_pr_rework_admission(task_url)?;
    }
    validate_cook_subjects(
        args.title.as_deref(),
        args.commit_message.as_deref(),
        title_policy,
    )?;
    if args.dispatch.cwd.is_none() {
        if let (Some(handle), Some(repository), Some(head)) = (
            args.to_worktree.as_deref(),
            cook_provision_repository(args),
            args.head.as_deref(),
        ) {
            // `--head` alone names the destination; a disagreeing explicit
            // handle is refused here, before admission, naming the flag to
            // drop (#20064).
            if !Path::new(handle).is_dir() {
                homeboy::core::worktree_provider::validate_native_handle(handle, &repository, head)
                    .map_err(|mut error| {
                        error.message.push_str(
                            "; drop --to-worktree and Cook derives the worktree handle from --head",
                        );
                        error
                    })?;
            }
        }
    }
    if args.dispatch.core.queue_only {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "queue-only",
            "agent-task cook cannot queue its controller-owned lifecycle",
            None,
            None,
        ));
    }
    // Backend policy is an execution prerequisite. Resolve it before validating
    // unrelated prompt, evidence, and gate inputs so Cook reports the blocker
    // an operator must fix first.
    let mut dispatch = dispatch_args_for_cook(args);
    let request = agent_task_dispatch_service::resolve_dispatch_request(
        dispatch_command_for_cook(args, dispatch.clone()),
    )?;
    if args.goal.is_some() && !args.dispatch.tasks.is_empty() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "task",
            "agent-task cook uses --goal as framing metadata and --prompt as its one source; --goal and --task conflict",
            None,
            Some(vec![
                "Use: homeboy agent-task cook --goal 'Describe the outcome' --prompt @task.txt --to-worktree sample-plugin@fix-issue --verify 'npm test'".to_string(),
            ]),
        ));
    }
    // Resolve @file input before scanning its provider-visible content. The
    // host path is an ingestion detail, not evidence. Stdin remains unread
    // until execution so this preflight cannot consume its prompt bytes.
    if let Some(snapshot) = &args.prompt_snapshot {
        dispatch.prompt = Some(snapshot.content.clone());
        dispatch.prompt_is_literal = true;
    }
    if !dispatch.prompt_is_literal
        && dispatch.prompt.as_deref().is_some_and(|spec| {
            spec.starts_with('@')
                && homeboy::agents::agent_task_prompts::stored_prompt_ref_id(spec).is_none()
        })
    {
        resolve_dispatch_prompt(&mut dispatch)?;
    }
    validate_provider_evidence_inputs(&args.provider_evidence_inputs, dispatch.prompt.as_deref())?;
    agent_task_dispatch_plan::validate_single_cook_prompt_source(
        dispatch.prompt.as_deref(),
        &dispatch.tasks,
        dispatch.core.tasks_json.as_deref(),
    )?;
    validate_cook_reviewer_visible_gates(args)?;
    // Resolve against the same filtered rotation policy that compilation uses,
    // while Cook is still in its no-side-effect validation phase.
    let configured_rotations =
        if args.dispatch.model.is_some() && args.dispatch.acknowledge_model_override {
            0
        } else {
            agent_task_dispatch_service::controller_resolved_execution_policy(&request)
                .rotation
                .as_ref()
                .map(|rotation| {
                    rotation
                        .max_total_attempts()
                        .min(
                            u32::try_from(rotation.entries.len())
                                .unwrap_or(u32::MAX)
                                .saturating_add(1),
                        )
                        .saturating_sub(1)
                })
                .unwrap_or(0)
        };
    homeboy::agents::agent_task_service::resolve_cook_budget(
        args.max_attempts,
        configured_rotations,
        args.dispatch.core.attempts,
        args.dispatch.core.same_provider_retries,
    )?;
    Ok(())
}

pub(crate) fn promotion_provider(args: PromotionProviderArgs) -> CmdResult<Value> {
    let mut request = Vec::new();
    std::io::stdin()
        .take(MAX_PROMOTION_PROVIDER_REQUEST_BYTES + 1)
        .read_to_end(&mut request)
        .map_err(|error| {
            homeboy::core::Error::internal_io(
                error.to_string(),
                Some("read agent-task promotion provider request".to_string()),
            )
        })?;
    if request.len() as u64 > MAX_PROMOTION_PROVIDER_REQUEST_BYTES {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "promotion-provider request",
            format!(
                "promotion provider request exceeds {MAX_PROMOTION_PROVIDER_REQUEST_BYTES} bytes"
            ),
            None,
            None,
        ));
    }
    let request = String::from_utf8(request).map_err(|error| {
        homeboy::core::Error::validation_invalid_argument(
            "promotion-provider request",
            format!("promotion provider request is not UTF-8: {error}"),
            None,
            None,
        )
    })?;
    homeboy::agents::agent_task_promotion::apply_materialized_workspace_patch(
        Path::new(&args.workspace),
        &request,
    )
    .and_then(|response| {
        serde_json::from_str(&response).map_err(|error| {
            homeboy::core::Error::internal_json(
                error.to_string(),
                Some("serialize agent-task promotion provider response".to_string()),
            )
        })
    })
    .map(|value| (value, 0))
}

/// Dependencies supplied by the caller for a new Cook execution.
pub(crate) struct CookEntryContext<'a> {
    pub executor: SharedAgentTaskExecutor,
    pub attempt_dispatcher:
        Option<Arc<dyn crate::agents::agent_task_service::AgentTaskCookAttemptDispatcher>>,
    pub progress: super::CookProgress<'a>,
    pub provenance: Option<&'a crate::cli_surface::CommandArgumentProvenance>,
}

pub(crate) fn run_cook(
    mut args: AgentTaskCookArgs,
    context: CookEntryContext<'_>,
) -> CmdResult<Value> {
    let CookEntryContext {
        executor,
        attempt_dispatcher,
        progress,
        provenance,
    } = context;
    // `--after` prerequisites hold every executing Cook here, local or Lab,
    // before it validates its source, resolves its base, or asks for capacity,
    // so it starts on the base tip that carries them (#20593, #20963).
    let mut timer = PhaseTimer::current();
    timer.time("cook.startup.prerequisites", || {
        let _suspended =
            (!args.after.is_empty()).then(crate::runner::StagingIdentityScope::suspend);
        super::prerequisites::await_cook_prerequisites(&args)
    })?;
    let _identities = crate::runner::StagingIdentityScope::enter();
    let retained_gate_contract = args.gates.has_retained_contract();
    let repository = timer.time("cook.startup.repository_resolution", || {
        snapshot_cook_prompt(&mut args)?;
        prepare_cook_request(&mut args, provenance)
    })?;
    if let agent_task_service::TaskCookAdmissionDecision::AlreadyRunning(existing) =
        timer.time("cook.startup.task_admission", || {
            let decision = admit_task_cook_slice(&mut args)?;
            if !matches!(
                decision,
                agent_task_service::TaskCookAdmissionDecision::AlreadyRunning(_)
            ) {
                confirm_model_override(&mut args)?;
            }
            Ok::<_, homeboy::core::Error>(decision)
        })?
    {
        return Ok((existing, 0));
    }
    if !args.no_progress {
        if let Some(progress) = progress {
            progress(
                "destination_resolution",
                None,
                None,
                Some("resolving default base and worktree"),
                None,
            )?;
        }
    }
    let (args, _) = timer.time("cook.startup.destination_resolution", || {
        resolve_cook_destination_with_component_gates(
            args,
            repository.as_ref(),
            retained_gate_contract,
        )
    })?;
    let gate_contract_validation = timer.time("cook.startup.gate_preflight", || {
        let gate_workspace = args.dispatch.cwd.as_deref().map(Path::new).or_else(|| {
            args.to_worktree
                .as_deref()
                .map(Path::new)
                .filter(|path| path.is_dir())
        });
        let gate_contract_validation = validate_gate_contracts(
            args.gates
                .verify
                .iter()
                .chain(&args.gates.private_verify)
                .cloned(),
            gate_workspace,
            &crate::cli_runtime::current_augmented_command_contract(),
        )?;
        reject_gates_unexecutable_under_resolved_placement(
            args.gates
                .verify
                .iter()
                .chain(&args.gates.private_verify)
                .cloned(),
        )?;
        preflight_cook_gates(&args)?;
        Ok::<_, homeboy::core::Error>(gate_contract_validation)
    })?;
    let no_progress = args.no_progress;
    // Deterministic gates exist to make *publication* safe: a green gate is the
    // proof a cook may commit, push, and open a PR. A `--no-finalize` cook does
    // none of those, so a gate is not meaningful there — read-only/exploratory
    // cooks legitimately have nothing to verify. The promotion lifecycle already
    // treats an empty gate set as a vacuously-green run
    // (`run_promotion_gates` -> `PromotionGateRun::without_gates`), so relaxing
    // the requirement here is safe end to end (#7608). Finalizing cooks still
    // require a gate, but now say so with a copy-pasteable example instead of a
    // bare rejection.
    if !no_progress {
        if let Some(progress) = progress {
            progress(
                "destination_provisioning",
                None,
                None,
                Some("checking managed worktree availability"),
                None,
            )?;
        }
    }
    let provision = timer.time("cook.startup.workspace_provisioning", || {
        let mut provision = provision_cook_destination(&args, repository.as_ref(), false)?;
        if let Some(linked) = super::run_linked_components::provision_linked_components(
            &args,
            repository
                .as_ref()
                .map(|repository| repository.component.id.as_str()),
            provision.get("path").and_then(Value::as_str).map(Path::new),
        )? {
            // Recorded with the primary destination in `cook_provision`.
            provision["linked_components"] = serde_json::to_value(linked)
                .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?;
        }
        Ok::<_, homeboy::core::Error>(provision)
    })?;

    run_preflight_cook_execution(
        args,
        executor,
        attempt_dispatcher,
        progress,
        gate_contract_validation,
        provision,
        no_progress,
        provenance,
    )
}

/// Validate the input boundary shared by executable Cook routes. Output-file
/// callers run this before creating their detached handoff parent.
pub(crate) fn preflight_cook_execution_request(
    args: &mut AgentTaskCookArgs,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
) -> homeboy::core::Result<()> {
    snapshot_cook_prompt(&mut *args)?;
    args.gates.snapshot_file_inputs()?;
    args.repro.snapshot_file_inputs()?;
    validate_cook_admission(&mut args.clone(), provenance)?;
    confirm_model_override(args)?;
    Ok(())
}

/// Check the durable identities before asking the runner about eligibility.
/// Returns the in-flight Cook this submission follows instead of admitting a
/// second one: the owner of its admission key, or an identical Cook for its
/// task URL.
pub(crate) fn precheck_cook_submission(
    args: &mut AgentTaskCookArgs,
    argv: &mut Vec<String>,
) -> homeboy::core::Result<Option<serde_json::Value>> {
    if let Some(key) = args.admission_key.as_deref() {
        if let Some(report) = agent_task_service::precheck_cook_admission_key(
            key,
            args.dispatch.run_id.as_deref().or(args.cook_id.as_deref()),
        )? {
            return serde_json::to_value(report)
                .map(Some)
                .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None));
        }
    }
    match admit_task_cook_slice(args)? {
        agent_task_service::TaskCookAdmissionDecision::Admit(Some(head)) => {
            let owned = crate::command_capability::homeboy_owned_args(argv).len();
            argv.splice(owned..owned, ["--head".to_string(), head]);
            Ok(None)
        }
        agent_task_service::TaskCookAdmissionDecision::Admit(None) => Ok(None),
        agent_task_service::TaskCookAdmissionDecision::AlreadyRunning(existing) => {
            Ok(Some(existing))
        }
    }
}

/// Admit a Cook for a `--task-url` beside the Cooks already in flight for it
/// (#19372, #19715, #19799, #20476). The same Cook launched again (same
/// prompt, no differing base or gates) follows the in-flight Cook. A Cook
/// without `--head` whose prompt differs from theirs runs on its own derived
/// slice head, which this sets; any other difference is refused.
/// `--allow-concurrent-task` admits even an identical launch rather than
/// following it, and derives a fresh slice head for an issue Cook without
/// `--head`. Workflow Cook steps (fanout) keep their per-item identity. The
/// Cook's own identity never blocks itself, and a replayed pending admission
/// is not re-judged.
pub(crate) fn admit_task_cook_slice(
    args: &mut AgentTaskCookArgs,
) -> homeboy::core::Result<agent_task_service::TaskCookAdmissionDecision> {
    let admit = agent_task_service::TaskCookAdmissionDecision::Admit(None);
    let Some(task_url) = cook_task_admission_url(args) else {
        return Ok(admit);
    };
    let prompt_ref = cook_prompt_ref(args);
    let slice_base = super::run::derived_cook_branch(task_url).ok();
    let gates = [args.gates.verify.clone(), args.gates.private_verify.clone()].concat();
    let decision = agent_task_service::admit_task_cook(agent_task_service::TaskCookAdmission {
        task_url,
        head: args.head.as_deref(),
        prompt_ref: prompt_ref.as_deref(),
        base: args.base.as_deref(),
        gates: &gates,
        slice_base: slice_base.as_deref(),
        allow_concurrent_task: args.allow_concurrent_task,
        own_cook_id: task_admission_cook_id(args),
    })?;
    if let agent_task_service::TaskCookAdmissionDecision::Admit(Some(head)) = &decision {
        args.head = Some(head.clone());
    }
    Ok(decision)
}

fn cook_task_admission_url(args: &AgentTaskCookArgs) -> Option<&str> {
    args.dispatch
        .task_url
        .as_deref()
        .filter(|url| args.workflow_instance.is_none() && !url.trim().is_empty())
}

fn task_admission_cook_id(args: &AgentTaskCookArgs) -> Option<&str> {
    args.dispatch.run_id.as_deref().or(args.cook_id.as_deref())
}

/// The reservation identity after a successful precheck that did not follow another Cook.
pub(super) fn cook_task_reservation_identity(args: &AgentTaskCookArgs) -> Option<(&str, &str)> {
    Some((
        cook_task_admission_url(args)?,
        task_admission_cook_id(args)?,
    ))
}

/// The identity of the prompt a Cook dispatches, or `None` when it cannot be
/// read without consuming an unsnapshotted stdin stream.
pub(crate) fn cook_prompt_ref(args: &AgentTaskCookArgs) -> Option<String> {
    let mut args = args.clone();
    default_cook_prompt_from_task_url(&mut args);
    if args.prompt_snapshot.is_none()
        && args
            .dispatch
            .prompt
            .as_deref()
            .is_some_and(|spec| spec.trim() == "-")
    {
        return None;
    }
    let prompt = resolved_dispatch_args_for_cook(&args).ok()?.prompt?;
    Some(agent_task_service::task_prompt_ref(&prompt))
}

/// Non-interactive form of the model-override check every Cook admission path
/// must run (#15009). A queued Lab admission is created out of process, with
/// no TTY to prompt against, so it must be refused here at submit time with
/// the same typed error a replay would otherwise only discover later, deep
/// inside a spawned replay worker, after an admission record already exists.
pub(crate) fn require_model_override_acknowledgement_for_cook(
    args: &AgentTaskCookArgs,
) -> homeboy::core::Result<()> {
    if args.dispatch.acknowledge_model_override {
        return Ok(());
    }
    let dispatch: agent_task_dispatch_service::AgentTaskDispatchCommand =
        resolved_dispatch_args_for_cook(args)?.into();
    let request = agent_task_dispatch_service::resolve_dispatch_request(dispatch)?;
    agent_task_dispatch_service::require_model_override_acknowledgement(&request)
}

pub(super) fn confirm_model_override(args: &mut AgentTaskCookArgs) -> homeboy::core::Result<()> {
    if let Err(error) = require_model_override_acknowledgement_for_cook(args) {
        if !crate::commands::utils::tty::require_tty_for_interactive() {
            return Err(error);
        }
        let answer = crate::commands::utils::tty::prompt(&format!(
            "{} Continue with this model? [y/N] ",
            error.message
        ))?;
        if !matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes") {
            return Err(error);
        }
        args.dispatch.acknowledge_model_override = true;
    }
    Ok(())
}

pub(super) fn run_preflight_cook_execution(
    args: AgentTaskCookArgs,
    executor: SharedAgentTaskExecutor,
    attempt_dispatcher: Option<
        Arc<dyn crate::agents::agent_task_service::AgentTaskCookAttemptDispatcher>,
    >,
    progress: super::CookProgress<'_>,
    gate_contract_validation: GateContractValidation,
    provision: Value,
    no_progress: bool,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
) -> CmdResult<Value> {
    let linked_components = provision
        .get("linked_components")
        .cloned()
        .map(
            serde_json::from_value::<
                homeboy::agents::agent_task_linked_components::AgentTaskLinkedComponents,
            >,
        )
        .transpose()
        .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?;
    let dispatch = PhaseTimer::current().time("cook.startup.dispatch_inputs", || {
        resolved_dispatch_args_for_cook(&args)
    })?;
    let run_id = dispatch.run_id.as_deref().map_or_else(
        || format!("agent-task-{}", uuid::Uuid::new_v4()),
        |cook_id| {
            args.attempt_run_id
                .clone()
                .unwrap_or_else(|| agent_task_lifecycle::cook_attempt_run_id(cook_id, 1))
        },
    );
    let cook_id = dispatch.run_id.clone().unwrap_or_else(|| run_id.clone());
    if !no_progress {
        if let Some(progress) = progress {
            progress(
                "preparing",
                Some(&cook_id),
                Some(&run_id),
                Some("preparing durable Cook inputs"),
                None,
            )?;
        }
    }
    let (run_id, mut initial_plan) =
        PhaseTimer::current().time("cook.startup.plan_preparation", || {
            let (run_id, mut initial_plan) =
                if let Some(attempt_plan) = args.attempt_plan.as_deref() {
                    (run_id, agent_task_service::read_plan(attempt_plan)?)
                } else {
                    let mut plan =
                        compile_cook_plan_from_dispatch(&args, dispatch, provision.clone(), None)?;
                    snapshot_cook_task_source(&args, &mut plan);
                    (run_id, plan)
                };
            if args.attempt_plan.is_some() {
                record_cook_provision(&mut initial_plan, provision);
                record_cook_goal(&mut initial_plan, args.goal.as_deref());
            }
            if let Some(linked) = &linked_components {
                // The provider edits linked components in their own worktrees.
                let section = linked.provider_prompt_section();
                for task in &mut initial_plan.tasks {
                    if !task.instructions.contains(section.trim_start()) {
                        task.instructions.push_str(&section);
                    }
                }
            }
            initial_plan.metadata["gate_contract_validation"] =
                serde_json::to_value(gate_contract_validation).map_err(|error| {
                    homeboy::core::Error::internal_json(error.to_string(), None)
                })?;
            resolve_cook_execution_budget(&args, &mut initial_plan)?;
            if let Some(preflight) = homeboy::core::parsed_command_preflight::captured_result() {
                if preflight.placement.selected
                    == homeboy_lab_contract::EffectiveExecutionPlacement::Lab
                {
                    let placement = serde_json::json!({
                        "selected": "lab",
                        "selected_runner": preflight.selected_runner_id,
                    });
                    preflight_preview_lab_provider_secret_env(&placement, &initial_plan)?;
                }
            }
            Ok::<_, homeboy::core::Error>((run_id, initial_plan))
        })?;
    if !no_progress {
        eprintln!(
            "{}",
            cook_resolved_policy_disclosure(args.max_attempts, &initial_plan)
        );
        eprintln!("{}", cook_rotation_disclosure(&initial_plan));
        eprintln!("{}", cook_provider_timeout_disclosure(&initial_plan));
        if !args.no_finalize {
            let state = if args.draft_pr || !args.repro.is_declared() {
                "draft"
            } else {
                "ready only if the repro is verified (otherwise draft)"
            };
            eprintln!("cook: new PR state: {state}; existing PRs keep their state");
        }
        if !args.repro.is_declared() {
            eprintln!(
                "cook: warning: {}",
                homeboy::agents::agent_task_gate::NO_REPRO_GATE_WARNING
            );
        }
    }
    if let Some(provenance) = provenance {
        record_cook_argument_provenance(&mut initial_plan, provenance);
    }
    if let Some(key) = &args.admission_key {
        initial_plan.metadata[agent_task_service::COOK_ADMISSION_KEY_METADATA] =
            Value::String(key.clone());
    }
    // Admission itself reads the exported HOMEBOY_LAB_PRIORITY step environment.
    if let Some(priority) = &args.priority {
        initial_plan.metadata["lab_priority"] = Value::String(priority.clone());
    }
    if args.require_acceptance {
        let authority = args.acceptance_authority.clone().ok_or_else(|| {
            homeboy::core::Error::validation_invalid_argument(
                "acceptance-authority",
                "--require-acceptance requires --acceptance-authority",
                None,
                None,
            )
        })?;
        let policy = args.acceptance_policy.clone().ok_or_else(|| {
            homeboy::core::Error::validation_invalid_argument(
                "acceptance-policy",
                "--require-acceptance requires --acceptance-policy",
                None,
                None,
            )
        })?;
        if authority.trim().is_empty() || policy.trim().is_empty() {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "acceptance",
                "--require-acceptance requires non-empty --acceptance-authority and --acceptance-policy",
                None,
                None,
            ));
        }
        initial_plan.metadata["acceptance"] =
            serde_json::json!({ "authority": authority, "policy": policy });
    }
    // Capture the resolved task workspace before dispatch. The provider may
    // commit and leave a clean tree, so resolving this after it runs would
    // silently widen the promotion range.
    let source_worktree_path = initial_plan
        .tasks
        .first()
        .and_then(|task| task.workspace.root.as_ref())
        .map(std::path::PathBuf::from);
    let pr_rework = args
        .issue_resolution
        .as_ref()
        .is_some_and(agent_task_service::is_cook_pr_rework);
    let task_base_sha = PhaseTimer::current().time_ok("cook.startup.workspace_baseline", || {
        args.prepared_base_sha.clone().or_else(|| {
            // The service pins the PR's merge-base before dispatch. Its HEAD is
            // the starting commit, not a provisional value for that boundary.
            if pr_rework {
                None
            } else {
                source_worktree_path.as_deref().and_then(git_head_sha)
            }
        })
    });
    if let Some(prepared_base_sha) = &args.prepared_base_sha {
        initial_plan.cook_prepared_base_sha = Some(prepared_base_sha.clone());
    }
    // Empty recipe title delegates to the validated agent form after candidate gates.
    let title = args.title.clone().unwrap_or_default();
    // Empty commit message likewise delegates to the validated PR title at
    // finalization: a Cook PR has one commit, and GitHub squash-merges a
    // single-commit PR under that commit's subject (#16052).
    let commit_message = args.commit_message.clone().unwrap_or_default();
    let (recipe_store, lifecycle_store) =
        PhaseTimer::current().time("cook.startup.store_setup", || {
            Ok::<_, homeboy::core::Error>((
                agent_task_service::CookRecipeStore::from_current_data_root()?,
                agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
            ))
        })?;
    let durable_observer = |event: &agent_task_service::CookProgressEvent<'_>| {
        if no_progress && event.phase != "durable_identity" {
            return Ok(());
        }
        // The observer renders the activity sample here rather than passing the
        // struct on, so foreground clients (TTY, machine log, `--output` file)
        // all describe a running provider with the same bounded sentence.
        let activity = event.activity_summary();
        let phase_wait = format!(
            "elapsed={}ms; wait_owner={}",
            event.elapsed_ms, event.wait_owner
        );
        let terminal_outcome =
            event
                .terminal_success
                .map(|succeeded| if succeeded { "succeeded" } else { "failed" });
        progress
            .map(|progress| {
                progress(
                    event.phase,
                    Some(event.cook_id),
                    Some(event.run_id),
                    terminal_outcome.or_else(|| {
                        event
                            .detail
                            .or(activity.as_deref())
                            .or(Some(phase_wait.as_str()))
                    }),
                    event.terminal_retry_command,
                )
            })
            .unwrap_or(Ok(()))
    };
    let request = agent_task_service::CookRequest {
        identity: homeboy::agents::agent_task_service::CookIdentity {
            cook_id,
            initial_run_id: run_id,
            initial_plan,
        },
        workspace: homeboy::agents::agent_task_service::CookWorkspace {
            to_worktree: args.to_worktree.expect("Cook destination is resolved"),
            source_worktree_path,
            task_base_sha,
            source_refs: args.dispatch.task_url.into_iter().collect(),
        },
        provider_transport: homeboy::agents::agent_task_service::CookProviderTransport {
            provider_invocation: (!args.provider_argv.is_empty()).then(|| CommandInvocation {
                argv: args.provider_argv,
                ..Default::default()
            }),
            attempt_dispatcher,
        },
        gates: {
            let mut gates = args.dispatch.cook.values.gates.into();
            args.dispatch.cook.values.repro.apply_to(&mut gates);
            args.dispatch.cook.values.self_review.apply_to(&mut gates);
            gates.withhold_gate_output = args.dispatch.cook.values.withhold_gate_output;
            gates.moved_target = args.dispatch.cook.values.moved_target;
            // Keep auto intent on the durable gate policy, even when the
            // provider itself was admitted on the controller.
            gates.gate_environment.auto_offload = linked_components.is_none()
                && homeboy::core::parsed_command_preflight::captured_result().is_some_and(
                    |result| {
                        result.placement.requested == homeboy_lab_contract::Placement::Auto
                            && result.placement.selected
                                == homeboy_lab_contract::EffectiveExecutionPlacement::Local
                    },
                );
            gates.linked_components = linked_components;
            gates
        },
        retry_policy: homeboy::agents::agent_task_service::CookRetryPolicy {
            max_attempts: args.dispatch.cook.values.max_attempts,
        },
        finalization: homeboy::agents::agent_task_service::CookFinalization {
            publish_mode: homeboy::core::defaults::AgentTaskPublishMode::resolve(args.publish),
            publish_incomplete_draft: args.dispatch.cook.values.publish_incomplete_draft,
            no_finalize: args.no_finalize,
            draft_pr: args.draft_pr,
            base: args.base.expect("Cook base is resolved before execution"),
            head: args.head,
            title,
            commit_message,
            protected_branches: args.protected_branches,
        },
        harvest_context:
            homeboy::agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()?,
    };
    // A workflow step keeps its process alive until the Cook is terminal; the
    // engine owns that wait.
    // The service owns its own gate and admission scopes; startup evidence
    // must not survive its prerequisite, capacity or provider waits.
    let _suspended = crate::runner::StagingIdentityScope::suspend();
    let result = agent_task_service::CookService::run(
        request,
        agent_task_service::CookRuntime::production_with_observer(
            executor,
            &recipe_store,
            &lifecycle_store,
            &durable_observer,
        )
        .as_workflow_step(args.workflow_instance.clone()),
    )?;
    Ok((
        super::status::compact_cook_report(
            cook_report_with_continuation(
                serde_json::to_value(result.value).unwrap_or(Value::Null),
            ),
            args.full,
        ),
        result.exit_code,
    ))
}

pub(crate) fn record_cook_argument_provenance(
    plan: &mut AgentTaskPlan,
    provenance: &crate::cli_surface::CommandArgumentProvenance,
) {
    provenance.project_into(&mut plan.metadata);
}

pub(super) fn dispatch_args_for_cook(args: &AgentTaskCookArgs) -> DispatchArgs {
    let mut dispatch_args = args.dispatch.clone();
    let has_explicit_work = dispatch_args.prompt.is_some()
        || !dispatch_args.tasks.is_empty()
        || dispatch_args.core.tasks_json.is_some();
    if !has_explicit_work {
        dispatch_args.prompt = args.goal.clone();
    }
    dispatch_args
}

/// Resolve a Cook prompt without treating an ingress snapshot as another
/// structured spec. The original `dispatch.prompt` remains source provenance;
/// the typed snapshot supplies literal task content.
pub(super) fn resolved_dispatch_args_for_cook(
    args: &AgentTaskCookArgs,
) -> homeboy::core::Result<DispatchArgs> {
    let mut dispatch = dispatch_args_for_cook(args);
    if let Some(snapshot) = &args.prompt_snapshot {
        dispatch.prompt = Some(snapshot.content.clone());
        dispatch.prompt_is_literal = true;
    } else {
        resolve_dispatch_prompt(&mut dispatch)?;
    }
    Ok(dispatch)
}

pub(super) fn resolve_cook_execution_budget(
    args: &AgentTaskCookArgs,
    plan: &mut AgentTaskPlan,
) -> homeboy::core::Result<()> {
    let core = &args.dispatch.core;
    let pinned_route = args.dispatch.model.is_some() && args.dispatch.acknowledge_model_override;
    let configured_rotations = if pinned_route {
        0
    } else {
        plan.options.execution_budget.max_provider_rotations
    };
    let resolved = homeboy::agents::agent_task_service::resolve_cook_budget(
        args.max_attempts,
        configured_rotations,
        core.attempts,
        core.same_provider_retries,
    )?;
    plan.options.execution_budget =
        homeboy::agents::agent_task_scheduler::AgentTaskExecutionBudget::new(
            resolved.provider_executions,
            resolved.same_provider_remediations,
            resolved.provider_rotations,
        );
    let effective_route = plan.tasks.first().map(|task| {
        serde_json::json!({
            "backend": task.executor.backend,
            "selector": task.executor.selector,
            "model": task.executor.model,
            "model_selection": plan.metadata["model_selection"],
        })
    });
    plan.metadata["cook_retry_policy"] = serde_json::json!({
        "operator_intent": {
            "max_attempts": args.max_attempts,
            "max_provider_executions": core.attempts,
            "max_same_provider_retries": core.same_provider_retries,
        },
        "route": {
            "requested": {
                "backend": args.dispatch.backend,
                "model": args.dispatch.model,
            },
            "effective": effective_route,
            "fallback": {
                "mode": if pinned_route { "pinned" } else { "rotatable" },
                "configured_rotations": plan.options.rotation.as_ref().map_or(0, |rotation| rotation.entries.len()),
                "enabled": resolved.provider_rotations > 0,
                "model_override_acknowledged": pinned_route,
            },
        },
        "resolved": {
            "max_attempts": resolved.requested_attempts,
            "max_provider_executions": resolved.provider_executions,
            "max_same_provider_retries": resolved.same_provider_remediations,
            "max_provider_rotations": resolved.provider_rotations,
        },
        "requested": {
            "max_attempts": resolved.requested_attempts,
            "max_provider_executions": resolved.requested_provider_executions,
            "max_same_provider_retries": resolved.same_provider_remediations,
            "max_provider_rotations": resolved.provider_rotations,
        },
        "effective": {
            "max_attempts": resolved.requested_attempts,
            "max_provider_executions": resolved.provider_executions,
            "max_same_provider_retries": resolved.same_provider_remediations,
            "max_provider_rotations": resolved.provider_rotations,
        },
        "timeouts": {
            "provider_timeout_ms": homeboy::agents::agent_task_timeout::effective_provider_timeout_ms(
                plan.tasks.first().and_then(|task| task.limits.timeout_ms).or(plan.options.timeout_ms),
                plan.tasks.first().and_then(|task| task.limits.max_runtime_ms),
            ),
        },
    });
    Ok(())
}

/// Resolve `--prompt` through the structured-input contract its help already
/// advertises: `@file`, `-` for stdin, and stored `@prompt:<id>` references.
///
/// Cook previously took `--prompt` as a literal string, so a large Markdown
/// prompt had to travel as one shell argument. Backticks, `$` expressions and
/// quotes were then interpreted by the caller's shell before Homeboy ever saw
/// them — in one case executing prompt text as commands (#10100).
///
/// Bytes and newlines are preserved exactly; no trimming.
pub(super) fn resolve_dispatch_prompt(
    dispatch_args: &mut DispatchArgs,
) -> homeboy::core::Result<()> {
    let Some(spec) = dispatch_args.prompt.as_deref() else {
        return Ok(());
    };
    let resolved = homeboy::agents::agent_task_prompts::read_prompt_input(spec)?;
    dispatch_args.prompt = Some(resolved);
    dispatch_args.prompt_is_literal = true;
    Ok(())
}

/// Snapshot stdin at the Cook ingress boundary. Later compilation may happen in
/// a detached child or retry a plan, neither of which owns the original stream.
pub(crate) fn snapshot_cook_prompt(args: &mut AgentTaskCookArgs) -> homeboy::core::Result<()> {
    default_cook_prompt_from_task_url(args);
    if args.prompt_snapshot.is_some()
        || args.attempt_plan.is_some()
        || !args
            .dispatch
            .prompt
            .as_deref()
            .is_some_and(|spec| spec.trim() == "-")
    {
        return Ok(());
    }

    let content = homeboy::agents::agent_task_prompts::read_prompt_input("-")?;
    let size_bytes = content.len();
    let sha256 = format!(
        "sha256:{}",
        homeboy_engine_primitives::content_hash::sha256_hex(content.as_bytes())
    );
    args.prompt_snapshot = Some(super::args::CookPromptSnapshot {
        content,
        source: "stdin".to_string(),
        sha256,
        size_bytes,
    });
    Ok(())
}

/// Without `--prompt` or `--goal`, Cook runs the `--task-url` task exactly as
/// cook-batch children do. The prompt is a pure function of the task URL, so it
/// is derived on every path, including a controller that carries a compiled
/// attempt plan. An explicit `--goal` is the dispatched prompt instead (#18467).
pub(super) fn default_cook_prompt_from_task_url(args: &mut AgentTaskCookArgs) {
    if args.dispatch.prompt.is_some() || args.prompt_snapshot.is_some() || args.goal.is_some() {
        return;
    }
    if let Some(task_url) = args.dispatch.task_url.as_deref() {
        args.dispatch.prompt = Some(super::cook_batch::default_task_prompt(task_url));
    }
}

/// Snapshot the GitHub task at admission (#18884): the issue's title, body
/// and comments, or a reworked PR's body plus the comments and reviews posted
/// since its head commit. Each task carries it as `inputs.homeboy.task_source`
/// and its `task` source ref records the snapshot revision. A task GitHub
/// cannot serve leaves the Cook on its URL alone, with the reason recorded.
fn snapshot_cook_task_source(args: &AgentTaskCookArgs, plan: &mut AgentTaskPlan) {
    use homeboy::agents::agent_task_source_snapshot as source;
    let Some(task_url) = args.dispatch.task_url.as_deref() else {
        return;
    };
    let linked_issue = args
        .issue_resolution
        .as_ref()
        .filter(|resolution| resolution["route"] == "pr_rework")
        .and_then(|resolution| resolution["issue_url"].as_str());
    let snapshot = source::capture_task_source(task_url).and_then(|snapshot| {
        let Some(snapshot) = snapshot else {
            return Ok(None);
        };
        Ok(Some(match linked_issue {
            Some(issue_url) => match source::capture_task_source(issue_url)? {
                Some(issue) => source::with_linked_issue(snapshot, issue),
                None => snapshot,
            },
            None => snapshot,
        }))
    });
    match snapshot {
        Ok(Some(snapshot)) => {
            for task in &mut plan.tasks {
                source::apply_task_source_snapshot(task, &snapshot);
            }
            plan.metadata["cook_task_source"] = serde_json::json!({
                "url": snapshot.url,
                "revision": snapshot.revision,
            });
        }
        Ok(None) => {}
        Err(error) => {
            eprintln!(
                "cook: could not snapshot task source {task_url}: {}",
                error.message
            );
            plan.metadata["cook_task_source"] = serde_json::json!({
                "url": task_url,
                "error": error.message,
            });
        }
    }
}

/// Preview uses the same literal snapshot contract as live Cook, but bounds the
/// original stream before the read-only planner begins.
pub(super) fn snapshot_cook_prompt_bounded(
    args: &mut AgentTaskCookArgs,
    timeout: Duration,
) -> homeboy::core::Result<()> {
    if args.prompt_snapshot.is_some() || args.attempt_plan.is_some() {
        return Ok(());
    }
    let content = homeboy::agents::agent_task_prompts::read_prompt_input_bounded("-", timeout)?;
    let size_bytes = content.len();
    let sha256 = format!(
        "sha256:{}",
        homeboy_engine_primitives::content_hash::sha256_hex(content.as_bytes())
    );
    args.prompt_snapshot = Some(super::args::CookPromptSnapshot {
        content,
        source: "stdin".to_string(),
        sha256,
        size_bytes,
    });
    Ok(())
}

/// Compile the one durable provider-cell plan used by local Cook and Lab handoff.
pub(crate) fn compile_cook_plan(
    args: &AgentTaskCookArgs,
    provision: Value,
    projected_evidence: Option<&[Value]>,
) -> homeboy::core::Result<AgentTaskPlan> {
    compile_cook_plan_from_dispatch(
        args,
        resolved_dispatch_args_for_cook(args)?,
        provision,
        projected_evidence,
    )
}

fn compile_cook_plan_from_dispatch(
    args: &AgentTaskCookArgs,
    mut dispatch: DispatchArgs,
    provision: Value,
    projected_evidence: Option<&[Value]>,
) -> homeboy::core::Result<AgentTaskPlan> {
    let pending_lookup = matches!(
        provision.get("action").and_then(Value::as_str),
        Some("lookup_pending" | "planned_create" | "planned_unshallow")
    );
    let requested_workspace = (!pending_lookup)
        .then(|| {
            provision
                .get("path")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .flatten();
    if requested_workspace.is_none() && !pending_lookup {
        return Err(homeboy::core::Error::internal_unexpected(
            "Cook destination provisioning did not return a task worktree path".to_string(),
        ));
    }
    // Provisioning makes an explicit --cwd authoritative, otherwise this is the
    // resolved managed destination. Pass that exact linked worktree downstream.
    dispatch.cwd = None;
    dispatch.workspace = requested_workspace.clone();
    let admitted_evidence = admit_provider_evidence_inputs(&args.provider_evidence_inputs)?;
    // The controller store snapshots evidence before a deferred native
    // workspace is materialized. Its content-addressed paths are independent
    // of the eventual checkout, so keep the same projection in the durable
    // plan for both existing and deferred destinations.
    // Preview already planned and validated these immutable identities. Reuse
    // that projection and its allowlist instead of clearing declarations and
    // rejecting our own rewritten paths (or copying evidence during preview).
    let evidence = match projected_evidence {
        Some(evidence) => evidence.to_vec(),
        None => project_admitted_provider_evidence_inputs(
            &args.provider_evidence_inputs,
            &admitted_evidence,
        )?,
    };
    let projected_paths = projected_provider_evidence_paths(&evidence);
    rewrite_provider_evidence_prompt(
        &mut dispatch.prompt,
        &args.provider_evidence_inputs,
        &admitted_evidence,
        &evidence,
        &projected_paths,
    )?;
    let mut request = agent_task_dispatch_service::resolve_dispatch_request(
        dispatch_command_for_cook(args, dispatch),
    )?;
    let mut plan = match agent_task_dispatch_service::build_controller_dispatch_plan(&mut request) {
        Ok(plan) => plan,
        // A managed promotion handle may be intentionally unavailable until
        // after provider execution. Keep the compiled task durable and let
        // promotion report its established controlled policy failure.
        Err(error)
            if request.workspace.as_deref() == args.to_worktree.as_deref()
                && error.message.contains(
                    "neither an existing directory nor a resolvable managed worktree handle",
                ) =>
        {
            request.workspace = None;
            agent_task_dispatch_service::build_controller_dispatch_plan(&mut request)?
        }
        Err(error) => return Err(error),
    };
    plan.options.candidate_completion = args.candidate_completion;
    plan.options.ship = args.ship;
    record_cook_provision(&mut plan, provision);
    if let Some(identity) = &args.repository_identity {
        plan.metadata["cook_repository_identity"] = identity.clone();
    }
    if let Some(workspace) = requested_workspace.as_deref() {
        agent_task_service::bind_materialized_cook_component_workspace(
            &mut plan,
            Path::new(workspace),
            args.component.as_deref(),
        )?;
    }
    if let Some(resolution) = &args.base_resolution {
        plan.metadata["cook_base_resolution"] = resolution.clone();
    }
    if let Some(resolution) = &args.issue_resolution {
        plan.metadata["cook_issue_resolution"] = resolution.clone();
    }
    if let Some(snapshot) = &args.prompt_snapshot {
        for task in &mut plan.tasks {
            task.metadata["prompt_source"] = serde_json::json!(args.dispatch.prompt);
        }
        plan.metadata["prompt_input_v1"] = serde_json::to_value(snapshot)
            .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?;
    }
    for task in &mut plan.tasks {
        if pending_lookup {
            continue;
        }
        let root = task.workspace.root.as_deref().ok_or_else(|| {
            homeboy::core::Error::validation_invalid_argument(
                "workspace",
                "Cook requires a bound task worktree",
                None,
                None,
            )
        })?;
        WorkspaceEvidence::Identity.set(
            &mut task.metadata,
            workspace_identity_attestation(Path::new(root))?,
        );
    }
    // Part of the durable plan, so retries and continuations keep the same
    // attempt-workspace dependency policy as the promotion gates.
    for task in &mut plan.tasks {
        task.metadata["cook_hydrate_dependencies"] =
            serde_json::json!(!crate::commands::skip_deps_hydration());
    }
    record_cook_goal(&mut plan, args.goal.as_deref());
    // A deferred destination records it once materialized.
    if let Some(workspace) = requested_workspace.as_deref() {
        agent_task_service::record_cook_candidate_commit(
            &mut plan,
            Path::new(workspace),
            args.commit_message.as_deref(),
            args.head.as_deref(),
        );
    }
    if !args.provider_evidence_inputs.is_empty() {
        for task in &mut plan.tasks {
            if !task.executor.config.is_object() {
                task.executor.config = serde_json::json!({});
            }
            task.executor.config["evidence_inputs"] = serde_json::to_value(&evidence)
                .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?;
        }
    }
    // Admission must see Cook's pinned-route/rotation budget rather than the
    // broader configured policy. Callers resolve again after admission to
    // refresh the persisted effective-route disclosure.
    resolve_cook_execution_budget(args, &mut plan)?;
    let catalog = homeboy::agents::agent_task_provider::AgentTaskProviderCatalog::discover();
    validate_cook_provider_execution_plan(&plan, &catalog)?;
    Ok(plan)
}

/// Admit a compiled Cook plan for the selected placement and return the plan
/// readiness bound: the first trusted rotation route, with every skipped entry
/// recorded on the task. Compile and preview share the process-local readiness
/// cache, so preview reuses compile's probes instead of re-running them.
pub(super) fn validate_cook_provider_execution_plan(
    plan: &homeboy::agents::agent_task_schedule::AgentTaskPlan,
    catalog: &homeboy::agents::agent_task_provider::AgentTaskProviderCatalog,
) -> homeboy::core::Result<homeboy::agents::agent_task_schedule::AgentTaskPlan> {
    let mut readiness_cache =
        homeboy::agents::agent_task_provider::ProviderRuntimeReadinessCache::process_local();
    let preflight = homeboy_core::parsed_command_preflight::captured_result();
    // Routing persists this Cook as a queued admission that selects its
    // placement on replay, so the absent placement is a wait, not a rejection.
    if preflight.as_ref().is_some_and(|preflight| {
        crate::commands::infra::route::cook_requires_unmaterialized_admission_for_placement(
            preflight.placement.requested,
            preflight,
        )
    }) {
        return homeboy::agents::agent_task_provider::admit_deferred_plan_provider_dispatchability(
            plan,
            catalog,
            &mut readiness_cache,
        );
    }
    // A Lab-placed Cook proves provider readiness on the runner with the
    // runner's credentials; controller-local credentials must not reject it.
    let selected_plan = homeboy::agents::agent_task_provider::admit_plan_provider_dispatchability(
        &plan,
        &catalog,
        &mut readiness_cache,
        preflight.as_ref().map(|result| &result.placement),
    )?;
    Ok(selected_plan)
}
