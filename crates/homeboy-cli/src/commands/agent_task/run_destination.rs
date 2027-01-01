//! Cook destination provisioning and source-reference adapters.

use super::run::*;

/// Converge a Cook promotion destination before compiling a task plan. This is
/// controller-owned so local and Lab dispatch use the same managed checkout.
/// Check source history before any durable admission or capacity wait. Preview
/// only plans the fetch; admission performs it once against the source remote.
pub(crate) fn preflight_cook_source_history(
    args: &AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
    preview: bool,
    preflight: Option<&homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult>,
) -> homeboy::core::Result<bool> {
    if preflight.is_some_and(|result| {
        result.placement.selected == homeboy_lab_contract::EffectiveExecutionPlacement::Local
    }) {
        return Ok(false);
    }
    let source = if let Some(repository) = repository {
        PathBuf::from(&repository.source_checkout)
    } else if let Some(path) = args.dispatch.cwd.as_deref().or_else(|| {
        args.to_worktree
            .as_deref()
            .filter(|path| Path::new(path).is_dir())
    }) {
        PathBuf::from(path)
    } else {
        let Some(repo) = cook_provision_repository(args) else {
            return Ok(false);
        };
        let target =
            homeboy::core::component::resolve_target(homeboy::core::component::TargetSpec {
                component_id: Some(&repo),
                allow_synthetic: true,
                accept_bare_directory: true,
                ..Default::default()
            })?;
        PathBuf::from(target.git_root.as_deref().unwrap_or(&target.source_path))
    };
    if preview {
        Ok(homeboy::core::git::shallow_source_remote(&source)?.is_some())
    } else {
        homeboy::core::git::deepen_shallow_source(&source)?;
        Ok(false)
    }
}

pub(crate) fn provision_cook_destination(
    args: &AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
    preview: bool,
) -> homeboy::core::Result<Value> {
    let preflight = homeboy::core::parsed_command_preflight::captured_result();
    provision_cook_destination_for_placement(args, repository, preview, preflight.as_ref())
}

pub(super) fn provision_cook_destination_for_placement(
    args: &AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
    preview: bool,
    preflight: Option<&homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult>,
) -> homeboy::core::Result<Value> {
    let planned_unshallow = preflight_cook_source_history(args, repository, preview, preflight)?;
    let handle = args.to_worktree.as_deref().ok_or_else(|| {
        homeboy::core::Error::validation_missing_argument(vec![
            "--to-worktree is required before provisioning a Cook destination".to_string(),
        ])
    })?;
    let existing = if let Some(cwd) = args.dispatch.cwd.as_deref() {
        Some((PathBuf::from(cwd), Some("explicit_cwd".to_string())))
    } else if Path::new(handle).is_dir() {
        Some((
            PathBuf::from(handle),
            Some("direct_task_worktree".to_string()),
        ))
    } else {
        homeboy::core::worktree_provider::resolve_native_worktree_mutation_target(handle)?
            .map(|target| (target.path, target.source_kind))
    };
    let source_cwd = args
        .repository_identity
        .as_ref()
        .and_then(|identity| identity.get("primary_source_cwd"));
    // Admission (`validate_cook_admission`) already judged an existing
    // destination's worktree root and repository identity.
    if let Some((path, kind)) = existing {
        let path = std::fs::canonicalize(&path).map_err(|error| {
            homeboy::core::Error::validation_invalid_argument(
                "to_worktree",
                format!("cannot use Cook destination: {error}"),
                Some(path.display().to_string()),
                None,
            )
        })?;
        if !preview {
            validate_cook_base_before_provisioning(args, repository)?;
        }
        return Ok(serde_json::json!({
            "action": if preview && planned_unshallow { "planned_unshallow" } else if preview { "planned_reuse" } else { "existing" },
            "kind": if preview { Some("preview_local") } else { kind.as_deref() },
            "handle": handle,
            "path": path,
            "primary_source_cwd": source_cwd,
        }));
    }
    if !preview {
        validate_cook_base_before_provisioning(args, repository)?;
    }
    let intent = cook_provider_provision_intent(args, handle)?;
    let plan = preflight_missing_cook_provider_workspace(&intent, repository)
        .map_err(|error| explain_pull_request_branch_claim(args, error))?;
    if preview {
        let (homeboy::core::worktree_provider::WorktreeProvisionPlan::Admitted(destination)
        | homeboy::core::worktree_provider::WorktreeProvisionPlan::Planned(destination)) = plan;
        let rematerialize = args.pull_request_rematerialize.as_ref();
        return Ok(serde_json::json!({
            "action": if planned_unshallow { "planned_unshallow" } else if rematerialize.is_some() { "rematerialize" } else { "planned_create" }, "kind": "native",
            "rematerialize": rematerialize,
            "handle": destination.ownership.handle, "path": destination.ownership.path,
            "branch": destination.ownership.branch,
            "primary_source_cwd": source_cwd,
            "intent": { "handle": intent.handle, "repo": intent.repo, "base": intent.base,
                "head": intent.head, "task_url": intent.task_url },
        }));
    }
    Ok(serde_json::json!({
        "action": "lookup_pending", "kind": "native", "handle": intent.handle,
        "primary_source_cwd": source_cwd,
        "provision_intent": {
            "repo": intent.repo, "base": intent.base, "head": intent.head, "task_url": intent.task_url,
        },
        "lifecycle_intent": { "purpose": "agent_task_cook", "cleanup_policy": "remove_on_success" },
    }))
}

/// Resolve the native provider identity without creating a worktree. Preview
/// and execution both use this check. Repository, base and head identify the
/// worktree; a task URL is recorded when given but is not needed to create it.
pub(super) fn preflight_missing_cook_provider_workspace(
    intent: &homeboy::core::worktree_provider::WorktreeProvisionIntent,
    repository: Option<&ResolvedCookRepository>,
) -> homeboy::core::Result<homeboy::core::worktree_provider::WorktreeProvisionPlan> {
    let (component_id, source) = cook_provider_source(&intent.repo, repository)?;
    homeboy::core::worktree_provider::plan_worktree_provision(intent, (&component_id, &source))
}

/// The component id and source checkout a native Cook worktree is created
/// from: the resolved repository, else the requested repository's target.
fn cook_provider_source(
    repo: &str,
    repository: Option<&ResolvedCookRepository>,
) -> homeboy::core::Result<(String, PathBuf)> {
    if let Some(repository) = repository {
        return Ok((
            repository.component.id.clone(),
            repository.source_checkout.clone(),
        ));
    }
    let target = homeboy::core::component::resolve_target(homeboy::core::component::TargetSpec {
        component_id: Some(repo),
        allow_synthetic: true,
        accept_bare_directory: true,
        ..Default::default()
    })?;
    let source = PathBuf::from(target.git_root.as_deref().unwrap_or(&target.source_path));
    Ok((target.component_id, source))
}

pub(super) fn cook_provider_provision_intent(
    args: &AgentTaskCookArgs,
    handle: &str,
) -> homeboy::core::Result<homeboy::core::worktree_provider::WorktreeProvisionIntent> {
    let (repo, head) = cook_missing_destination_requirements(args)?;
    Ok(homeboy::core::worktree_provider::WorktreeProvisionIntent {
        handle: handle.to_string(),
        repo,
        base: args
            .base
            .clone()
            .expect("Cook base is resolved before provider preflight"),
        head,
        task_url: args.dispatch.task_url.clone(),
    })
}

/// Report all creation inputs together, independently of base inference. A task
/// issue can supply the branch; PR refs have already been resolved by the caller.
pub(super) fn cook_missing_destination_requirements(
    args: &AgentTaskCookArgs,
) -> homeboy::core::Result<(String, String)> {
    let repo = cook_provision_repository(args);
    let head = args.head.clone().or_else(|| {
        args.dispatch
            .task_url
            .as_deref()
            .and_then(|url| derived_cook_branch(url).ok())
    });
    let mut missing = Vec::new();
    if repo.is_none() {
        missing.push(
            "--repo <repo> is required to create a missing --to-worktree destination".to_string(),
        );
    }
    if head.is_none() {
        missing.push(
            "--head <branch> is required to create a missing --to-worktree destination".to_string(),
        );
    }
    if !missing.is_empty() {
        return Err(homeboy::core::Error::validation_missing_argument(missing));
    }
    Ok((
        repo.expect("repository checked"),
        head.expect("branch checked"),
    ))
}

/// Provider worktrees are rooted at a canonical repository primary, while Cook
/// executes the resolved component within that checkout.
pub(super) fn cook_provision_repository(args: &AgentTaskCookArgs) -> Option<String> {
    args.repository_identity
        .as_ref()
        .and_then(|identity| identity.get("repository_path"))
        .and_then(Value::as_str)
        .filter(|repository| !repository.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            args.repository_identity
                .as_ref()
                .and_then(|identity| identity.get("component_id"))
                .and_then(Value::as_str)
                .filter(|component| !component.trim().is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            args.repository_identity
                .as_ref()
                .and_then(|identity| identity.get("repository_name"))
                .and_then(Value::as_str)
                .filter(|repository| !repository.trim().is_empty())
                .map(str::to_string)
        })
        .or_else(|| args.dispatch.repo.primary().map(str::to_string))
}

/// A linked-worktree CWD is the Cook destination. A co-supplied destination
/// can only name that same existing worktree; never consult a provider merely
/// to rediscover a path the operator already supplied.
pub(super) fn validate_cook_cwd_destination_identity(
    cwd: &Path,
    to_worktree: &str,
) -> homeboy::core::Result<()> {
    let destination = if Path::new(to_worktree).is_dir() {
        std::fs::canonicalize(to_worktree)
    } else if let Some(target) =
        homeboy::core::worktree_provider::resolve_native_worktree_mutation_target(to_worktree)?
    {
        std::fs::canonicalize(target.path)
    } else {
        validate_logical_worktree_handle_path_relationship(cwd, to_worktree)?;
        Ok(cwd.to_path_buf())
    }
    .map_err(|error| {
        homeboy::core::Error::validation_invalid_argument(
            "to_worktree",
            format!("cannot use --to-worktree with --cwd: {error}"),
            Some(to_worktree.to_string()),
            None,
        )
    })?;
    if destination != cwd {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "to_worktree",
            "--cwd and --to-worktree must resolve to the same linked task worktree",
            Some(to_worktree.to_string()),
            None,
        ));
    }
    Ok(())
}

pub(crate) fn validate_logical_worktree_handle_path_relationship(
    cwd: &Path,
    handle: &str,
) -> homeboy::core::Result<()> {
    let basename = cwd
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            homeboy::core::Error::validation_invalid_argument(
                "cwd",
                "--cwd must have a UTF-8 worktree basename",
                Some(cwd.display().to_string()),
                None,
            )
        })?;
    if handle == basename {
        return Ok(());
    }
    Err(homeboy::core::Error::validation_invalid_argument(
        "to_worktree",
        "--cwd and --to-worktree must name the same linked task worktree",
        Some(handle.to_string()),
        None,
    ))
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedCookRepository {
    pub(crate) component: homeboy::core::component::Component,
    pub(super) root: PathBuf,
    pub(super) remote: String,
    pub(super) source_checkout: PathBuf,
}

/// Preview and execution infer the lint and changed-component test gates only after PR/default base
/// resolution, so the gate is scoped to the Cook's final base.
pub(crate) fn resolve_cook_destination_with_component_gates(
    args: AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
    retained_gate_contract: bool,
) -> homeboy::core::Result<(AgentTaskCookArgs, Vec<String>)> {
    let mut args = resolve_cook_destination(args, repository)?;
    let contract = prepare_cook_gate_contract(&mut args, repository, false)?;
    let skipped = contract.apply(&mut args, retained_gate_contract)?;
    Ok((args, skipped.tests))
}

pub(super) struct CookGateContract {
    pub preparation: Option<agent_task_service::CookBasePreparation>,
    pub sources: BTreeMap<String, Value>,
    selected_id: Option<String>,
    components: Vec<homeboy::core::component::Component>,
    committed: std::collections::BTreeSet<String>,
}

pub(super) struct SkippedCookGates {
    pub defaults: Vec<String>,
    pub tests: Vec<String>,
}

impl CookGateContract {
    pub(super) fn infers_publication_gate(&self, args: &AgentTaskCookArgs) -> bool {
        let [component] = self.components.as_slice() else {
            return false;
        };
        !super::run_test_gate::single_component_test_gates(args, component).is_empty()
    }

    pub(super) fn apply(
        &self,
        args: &mut AgentTaskCookArgs,
        retained: bool,
    ) -> homeboy::core::Result<SkippedCookGates> {
        let selected = self
            .components
            .iter()
            .find(|component| Some(&component.id) == self.selected_id.as_ref());
        let defaults = caller_skipped_component_default_gates(args, selected);
        if let Some(warning) = caller_skipped_component_default_gates_warning(&defaults) {
            eprintln!("{warning}");
        }
        args.gates.component_gate_timeout_seconds =
            selected.and_then(|c| c.agent_task.gate_timeout_seconds);
        apply_component_default_verify_gates(args, selected)?;
        let tests = apply_resolved_component_gates(
            args,
            retained,
            selected,
            &self.components,
            &self.committed,
        )?;
        for skipped in &tests {
            eprintln!("cook: {skipped}");
        }
        let mut gates: homeboy::agents::agent_task_gate::VerifyGateOptions =
            args.gates.clone().into();
        args.repro.apply_to(&mut gates);
        gates.select_extension_inputs()?;
        args.gates.gate_extension_inputs = gates.gate_environment.extension_inputs;
        Ok(SkippedCookGates { defaults, tests })
    }
}

pub(super) fn prepare_cook_gate_contract(
    args: &mut AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
    classify_topology: bool,
) -> homeboy::core::Result<CookGateContract> {
    let mut contract = CookGateContract {
        preparation: None,
        sources: BTreeMap::new(),
        selected_id: None,
        components: Vec::new(),
        committed: Default::default(),
    };
    if let Some(repo) = repository {
        contract.selected_id = Some(repo.component.id.clone());
        contract.components = lint_components_in_checkout(
            &repo.component,
            homeboy::core::component::inventory::registered_base()?,
        );
    }
    let destination = args
        .dispatch
        .cwd
        .as_deref()
        .or(args.to_worktree.as_deref())
        .map(cook_workspace_path)
        .transpose()?
        .flatten();
    let Some((target, base)) = destination
        .as_deref()
        .or_else(|| repository.map(|repo| repo.source_checkout.as_path()))
        .zip(args.base.as_deref())
    else {
        return Ok(contract);
    };
    let pr_head = args.head.as_deref().filter(|_| {
        args.issue_resolution
            .as_ref()
            .is_some_and(agent_task_service::is_cook_pr_rework)
    });
    let use_workspace_head =
        args.dispatch.cwd.is_some() && pr_head.is_none() && args.prepared_base_sha.is_none();
    let preparation = agent_task_service::prepare_cook_workspace_base(
        agent_task_service::CookBaseRequest {
            target,
            base,
            task_url: args.dispatch.task_url.as_deref(),
            pr_head,
            materialized: destination.is_some(),
            classify_topology,
            prepared_sha: args.prepared_base_sha.as_deref(),
            use_workspace_head,
        },
        |graph, sha| {
            for component in &mut contract.components {
                let cwd = component_gate_cwd(component)?;
                let path = Path::new(&component.local_path).join("homeboy.json");
                let relative = if cwd == "." {
                    Path::new("")
                } else {
                    Path::new(&cwd)
                };
                let source = sha.and_then(|sha| {
                    homeboy::core::component::component_at_commit(component, graph, relative, sha)
                        .map(|resolved| (sha, resolved))
                });
                if let Some((sha, resolved)) = source {
                    contract.committed.insert(component.id.clone());
                    contract.sources.insert(
                        component.id.clone(),
                        json!({"commit": sha, "path": relative.join("homeboy.json")}),
                    );
                    *component = resolved;
                } else {
                    contract.sources.insert(
                        component.id.clone(),
                        json!({"path": path, "source": "registration"}),
                    );
                }
            }
            Ok(())
        },
    )?;
    args.prepared_base_sha.clone_from(&preparation.base_sha);
    contract.preparation = Some(preparation);
    Ok(contract)
}

/// A registered primary checkout can attest the source, never the mutation
/// destination. From here on, use the same destination flow as repo-only Cook.
pub(super) fn use_primary_cook_source(
    args: &mut AgentTaskCookArgs,
    path: &Path,
) -> homeboy::core::Result<()> {
    super::run_repository::validate_cook_checkout_remote(args, path)?;
    if args.head.is_none()
        && !args.dispatch.task_url.as_deref().is_some_and(|url| {
            derived_cook_branch(url).is_ok()
                || homeboy::agents::agent_task_service::is_github_pull_request_url(url)
        })
    {
        return Err(primary_cook_branch_required(args, path));
    }
    args.dispatch.cwd = None;
    if let Some(identity) = args.repository_identity.as_mut() {
        identity["primary_source_cwd"] = json!(path);
    }
    Ok(())
}

fn primary_cook_branch_required(args: &AgentTaskCookArgs, path: &Path) -> homeboy::core::Error {
    let component =
        cook_component_id(args).expect("primary Cook source has a registered component");
    use homeboy::core::error::{ActionSafety, ExecutableAction};

    let replay = super::run_preview::primary_cook_replacement_argv(args, component);
    let action = ExecutableAction::new(
        "cook_with_head",
        "Replace <branch> with your task branch and rerun Cook",
        "homeboy",
        replay.into_iter().skip(1),
        ActionSafety::Mutating,
    )
    .requiring_confirmation("Replace <branch> and any redacted arguments before running");
    let command = action.render_command();
    let mut error = homeboy::core::Error::validation_invalid_argument(
        "cwd",
        "Cook cannot use a primary checkout as its destination; supply --head or a GitHub task URL to derive a linked worktree",
        Some(path.display().to_string()),
        None,
    )
    .with_hint(format!("Replace <branch> with your task branch and run: {command}"))
    .with_action(action);
    error.details["next_action_command"] = json!(command);
    error
}

/// The destination inputs a Cook needs before anything is admitted: an
/// explicit `--cwd`/`--to-worktree`, or `--task-url`/`--head` to derive one.
/// `--repo` can come from the task URL, so destination resolution checks it. Admission (including detached submission) and destination
/// resolution both ask this, so a request that can never resolve a destination
/// is refused before it gets a task ID.
pub(crate) fn validate_cook_destination_inputs(
    args: &AgentTaskCookArgs,
) -> homeboy::core::Result<()> {
    if args.dispatch.cwd.is_some() || args.to_worktree.is_some() {
        return Ok(());
    }
    if args.dispatch.task_url.is_none() && args.head.is_none() {
        return Err(homeboy::core::Error::validation_missing_argument(vec![
            "--head <branch> or --task-url <url>: Cook needs a branch to work on (or --to-worktree/--cwd naming an existing worktree)"
                .to_string(),
        ]));
    }
    Ok(())
}

pub(crate) fn resolve_cook_destination(
    mut args: AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
) -> homeboy::core::Result<AgentTaskCookArgs> {
    if let Some(cwd) = args.dispatch.cwd.as_deref() {
        let path = std::fs::canonicalize(cwd).map_err(|error| {
            homeboy::core::Error::validation_invalid_argument(
                "cwd",
                format!("cannot use --cwd checkout: {error}"),
                Some(cwd.to_string()),
                None,
            )
        })?;
        // Check registry admission by exact filesystem identity, but never turn
        // the operator's checkout into a handle to be resolved again in replay.
        homeboy::core::worktree_provider::resolve_native_worktree_mutation_target_by_path(&path)?;
        let path = path.display().to_string();
        args.dispatch.cwd = Some(path.clone());
        args.to_worktree = Some(path);
        resolve_cook_issue(&mut args)?;
        resolve_cook_pull_request(&mut args)?;
        resolve_cook_base(&mut args, repository)?;
        return Ok(args);
    }
    if let Some(to_worktree) = args.to_worktree.as_deref() {
        let path = Path::new(to_worktree);
        if path.is_dir() {
            if let Some(target) =
                homeboy::core::worktree_provider::resolve_native_worktree_mutation_target_by_path(
                    path,
                )?
            {
                args.to_worktree = Some(target.handle);
            }
        }
    }
    resolve_cook_issue(&mut args)?;
    resolve_cook_pull_request(&mut args)?;
    if let Some(handle) = args.to_worktree.as_deref() {
        if !Path::new(handle).is_dir()
            && homeboy::core::worktree_provider::resolve_native_worktree_mutation_target(handle)?
                .is_none()
        {
            let (_, head) = cook_missing_destination_requirements(&args)?;
            args.head = Some(head);
        }
        resolve_cook_base(&mut args, repository)?;
        return Ok(args);
    }
    validate_cook_destination_inputs(&args)?;
    // The repository can come from the task URL, which issue resolution has
    // applied by now, so it is checked here rather than at admission.
    let repo = args.dispatch.repo.primary().ok_or_else(|| {
        homeboy::core::Error::validation_missing_argument(vec![
            "--repo <repo> is required when --to-worktree is omitted".to_string(),
        ])
    })?;
    // The task URL names the branch only when --head is omitted.
    let task_url = args
        .dispatch
        .task_url
        .as_deref()
        .map(normalize_cook_task_url);
    args.dispatch.task_url = task_url.clone();
    // Resolve the requested branch before task discovery. An explicit --head is
    // authoritative through candidate reuse, provisioning, and finalization.
    // Native creation by registered ID uses the registered checkout, not a
    // same-remote clone in the current directory. Scan the refs creation can
    // actually adopt, including unpushed remnants of interrupted Cooks.
    let requested = cook_provision_repository(&args);
    let source_checkout = repository
        .map(|repository| repository.root.as_path())
        .or_else(|| {
            requested
                .as_deref()
                .map(Path::new)
                .filter(|path| path.is_dir())
        });
    let handle_repository = requested.as_deref().unwrap_or(repo);
    let head = match args.head.clone() {
        Some(head) => head,
        None => fresh_derived_cook_branch(
            handle_repository,
            &derived_cook_branch(
                task_url
                    .as_deref()
                    .expect("task URL checked when --head is omitted"),
            )?,
            source_checkout,
        )?,
    };
    if args.issue_resolution.is_some() {
        args.issue_resolution.as_mut().unwrap()["head"] = json!(head);
    }
    let handle =
        homeboy::core::worktree_provider::native_handle_for_branch(handle_repository, &head)?;
    args.to_worktree = Some(handle.clone());
    let derived = args.head.is_none();
    if derived {
        args.head = Some(head.clone());
    }
    resolve_cook_base(&mut args, repository)?;
    Ok(args)
}

pub(super) fn resolve_cook_base(
    args: &mut AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
) -> homeboy::core::Result<()> {
    let workspace = args
        .dispatch
        .workspace
        .as_deref()
        .or(args.dispatch.cwd.as_deref())
        .map(Path::new);
    let identity_text = |key: &str| {
        args.repository_identity
            .as_ref()
            .and_then(|identity| identity.get(key))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    // An unregistered local checkout is the repository's own evidence, and an
    // unregistered `owner/name` still has a remote that names its default
    // branch (#20440).
    let repository_path = identity_text("repository_path");
    let remote_url = identity_text("remote_url");
    let component = repository
        .map(|repo| Path::new(&repo.component.local_path))
        .or(repository_path.as_deref().map(Path::new));
    let destination = match args.to_worktree.as_deref() {
        Some(path) if Path::new(path).is_dir() => Some(PathBuf::from(path)),
        Some(handle) => {
            homeboy::core::worktree_provider::resolve_native_worktree_mutation_target(handle)?
                .map(|target| target.path)
        }
        None => None,
    };
    let destination = destination.as_deref();
    let resolution = if let Some(base) = &args.base {
        super::default_branch::DefaultBranchResolution {
            base: base.clone(),
            from: format!("origin/{base}"),
            sha: None,
            source: "explicit".to_string(),
            evidence_path: None,
            precedence: vec!["explicit_base"],
        }
    } else {
        super::default_branch::resolve_default_branch(
            DefaultBranchRequest {
                explicit_base: None,
                explicit_from: None,
                workspace,
                component,
                destination,
                remote_url: remote_url.as_deref(),
            },
            repository.map(|repo| {
                (
                    Path::new(&repo.component.local_path),
                    repo.root.as_path(),
                    repo.remote.as_str(),
                )
            }),
        )?
    };
    args.base = Some(resolution.base.clone());
    args.base_resolution = Some(serde_json::to_value(resolution).map_err(|error| {
        homeboy::core::Error::internal_unexpected(format!(
            "serialize Cook default-branch resolution: {error}"
        ))
    })?);
    if args.head.as_deref() == args.base.as_deref() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "head",
            "Cook PR head must differ from its base",
            args.head.clone(),
            None,
        ));
    }
    Ok(())
}

/// Run one `gh` lookup that resolves the Cook's `task_url`. GitHub server and
/// network faults (5xx, TLS or connection timeouts) are retried through the
/// shared GitHub retry. Only "not found" is the caller's bad `task_url`; any
/// other failure that outlasts the retry means GitHub was unreachable, so it is
/// reported as retryable rather than as invalid input.
fn task_url_github_lookup(
    output: homeboy::core::Result<std::process::Output>,
    what: &str,
    url: &str,
) -> homeboy::core::Result<std::process::Output> {
    let output = output?;
    if output.status.success() {
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if ["Could not resolve", "Not Found", "HTTP 404"]
        .iter()
        .any(|missing| stderr.contains(missing))
    {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "task_url",
            format!("could not resolve {what}: {stderr}"),
            Some(url.to_string()),
            None,
        ));
    }
    Err(homeboy::core::Error::new(
        homeboy::core::ErrorCode::RemoteCommandFailed,
        format!("GitHub was unreachable while resolving {what}; retry the Cook: {stderr}"),
        serde_json::json!({ "command": format!("gh {what}"), "task_url": url, "stderr": stderr }),
    )
    .with_retryable(true))
}

/// Open pull requests GitHub links to close the issue: a closing keyword or a
/// Development-sidebar link. A pull request that only mentions the issue is
/// not one, nor is one already merged or closed.
pub(super) fn issue_closing_pull_requests(
    owner: &str,
    repo: &str,
    number: &str,
    url: &str,
    preview: bool,
) -> homeboy::core::Result<Vec<String>> {
    const QUERY: &str = "query($owner:String!,$repo:String!,$number:Int!){repository(owner:$owner,name:$repo){issue(number:$number){closedByPullRequestsReferences(first:20,includeClosedPrs:false){nodes{url state}}}}}";
    let args = [
        "api",
        "graphql",
        "-f",
        &format!("query={QUERY}"),
        "-f",
        &format!("owner={owner}"),
        "-f",
        &format!("repo={repo}"),
        "-F",
        &format!("number={number}"),
        "--jq",
        ".data.repository.issue.closedByPullRequestsReferences.nodes",
    ];
    let output = task_url_github_lookup(
        homeboy_core::git::GhClient::for_host("github.com")
            .output(&destination_api_args(&args, preview)),
        "issue's linked PRs",
        url,
    )?;
    // `includeClosedPrs:false` still returns merged PRs; only an open PR is a
    // candidate this Cook can rework.
    #[derive(serde::Deserialize)]
    struct Node {
        url: String,
        state: String,
    }
    let nodes: Vec<Node> = serde_json::from_slice(&output.stdout)
        .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?;
    // A PR from another repository is context, not the PR this Cook reworks
    // (#17759): only one in the issue's own repository qualifies.
    Ok(nodes
        .into_iter()
        .filter(|node| node.state == "OPEN")
        .filter(|node| pull_request_in_repository(&node.url, owner, repo))
        .map(|node| node.url)
        .collect())
}

/// Whether `url` is a pull request URL in GitHub repository `owner/repo`.
pub(super) fn pull_request_in_repository(url: &str, owner: &str, repo: &str) -> bool {
    let prefix = format!("https://github.com/{owner}/{repo}/pull/").to_ascii_lowercase();
    url.to_ascii_lowercase()
        .strip_prefix(&prefix)
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

/// Resolve linked PRs from the issue, not from a guessed branch name.
pub(super) fn resolve_cook_issue(args: &mut AgentTaskCookArgs) -> homeboy::core::Result<()> {
    let Some(url) = args
        .dispatch
        .task_url
        .as_deref()
        .filter(|url| url.starts_with("https://github.com/") && url.contains("/issues/"))
    else {
        return Ok(());
    };
    let url = normalize_cook_task_url(url);
    derived_cook_branch(&url)?;
    let path = url.strip_prefix("https://github.com/").ok_or_else(|| {
        homeboy::core::Error::validation_invalid_argument(
            "task_url",
            "expected a GitHub issue URL",
            Some(url.clone()),
            None,
        )
    })?;
    let mut parts = path.splitn(4, '/');
    let (Some(owner), Some(repo), Some(_), Some(number)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "task_url",
            "expected a GitHub issue URL",
            Some(url.clone()),
            None,
        ));
    };
    let prs: std::collections::BTreeSet<String> =
        issue_closing_pull_requests(owner, repo, number, &url, args.preview)?
            .into_iter()
            .collect();
    if prs.len() > 1 {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "task_url",
            format!(
                "--task-url `{url}` has several open PRs in {owner}/{repo} that close it; pass one as --task-url <PR URL> to rework it: {}",
                prs.iter().cloned().collect::<Vec<_>>().join(", ")
            ),
            Some(url),
            Some(
                prs.iter()
                    .map(|pr| format!("homeboy agent-task cook --task-url {pr} ..."))
                    .collect(),
            ),
        ));
    }
    if let Some(pr) = prs.into_iter().next() {
        eprintln!("cook: --task-url {url} resolved to its open PR {pr}; running as pr_rework");
        args.issue_resolution = Some(json!({"route": "pr_rework", "issue_url": url, "pr_url": pr}));
        args.dispatch.task_url = Some(pr);
    } else {
        args.issue_resolution = Some(json!({"route": "fresh_branch", "issue_url": url}));
    }
    Ok(())
}

/// Handles are identities, not directories; missing destinations must not become
/// subprocess working directories or remote lookup paths.
pub(super) fn cook_pull_request_checkout(
    args: &AgentTaskCookArgs,
) -> homeboy::core::Result<Option<PathBuf>> {
    if let Some(workspace) = args.dispatch.workspace.as_deref() {
        if Path::new(workspace).is_dir() {
            return Ok(Some(PathBuf::from(workspace)));
        }
        if let Some(record) = homeboy::core::worktree::resolve_workspace_ref_if_present(workspace)?
        {
            let path = PathBuf::from(record.path());
            if path.is_dir() {
                return Ok(Some(path));
            }
        }
    }
    Ok(args
        .dispatch
        .cwd
        .as_deref()
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .or_else(|| {
            cook_provision_repository(args)
                .map(PathBuf::from)
                .filter(|path| path.is_dir())
        }))
}

/// The `cook_issue_resolution` route of a fresh branch that carries a pull
/// request as context instead of reworking it.
pub(crate) const FRESH_BRANCH_PR_CONTEXT_ROUTE: &str = "fresh_branch_pr_context";

/// Whether this Cook reworks the pull request its task URL names: a PR task
/// URL that has not been routed to a fresh branch with the PR as context.
fn reworks_task_pull_request(args: &AgentTaskCookArgs) -> Option<&str> {
    let fresh = args
        .issue_resolution
        .as_ref()
        .is_some_and(|resolution| resolution["route"] == FRESH_BRANCH_PR_CONTEXT_ROUTE);
    args.dispatch.task_url.as_deref().filter(|url| {
        !fresh && homeboy::agents::agent_task_service::is_github_pull_request_url(url)
    })
}

/// Name the PR-rework route when the PR's head branch is checked out in
/// another worktree, and the two ways out (#20442).
pub(super) fn explain_pull_request_branch_claim(
    args: &AgentTaskCookArgs,
    mut error: homeboy::core::Error,
) -> homeboy::core::Error {
    let (Some(url), Some(branch), Some(path)) = (
        reworks_task_pull_request(args),
        error.details["branch_claim"]["branch"].as_str(),
        error.details["branch_claim"]["owner_path"].as_str(),
    ) else {
        return error;
    };
    error.message = format!(
        "{url} is a pull request, so Cook reworks its branch {branch}, which is checked out at {path}. Pass an issue URL, or a fresh --head <branch> to start a new branch with the PR as context."
    );
    error.details["pull_request"] = json!(url);
    error
}

/// Admission's claimed-branch check for PR rework (#20442): a launch returns
/// its task id before provisioning, so refuse a PR head branch held by another
/// worktree here, with the same judgment provisioning applies. Lab placement
/// is checked too: the controller provisions the destination in its own
/// checkout for both placements.
pub(super) fn preflight_pull_request_branch_claim(
    args: &AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
) -> homeboy::core::Result<()> {
    if reworks_task_pull_request(args).is_none()
        || args.dispatch.cwd.is_some()
        || args.dispatch.workspace.is_some()
    {
        return Ok(());
    }
    let mut resolved = args.clone();
    // Admission reads; re-materializing a retired head is execution's job.
    resolved.preview = true;
    resolve_cook_pull_request(&mut resolved)?;
    let (Some(handle), Some(head), Some(repo)) = (
        resolved.to_worktree.as_deref(),
        resolved.head.as_deref(),
        cook_provision_repository(&resolved),
    ) else {
        return Ok(());
    };
    if reworks_task_pull_request(&resolved).is_none()
        || Path::new(handle).is_dir()
        || homeboy::core::worktree_provider::resolve_native_worktree_mutation_target(handle)?
            .is_some()
    {
        return Ok(());
    }
    // A repository with no local checkout is judged where it is provisioned.
    let Ok((component_id, source)) = cook_provider_source(&repo, repository) else {
        return Ok(());
    };
    homeboy::core::worktree::refuse_claimed_branch(&component_id, &source, head)
        .map_err(|error| explain_pull_request_branch_claim(&resolved, error))
}

pub(super) fn resolve_cook_pull_request(args: &mut AgentTaskCookArgs) -> homeboy::core::Result<()> {
    let Some(url) = args
        .dispatch
        .task_url
        .as_deref()
        .filter(|url| url.contains("/pull/"))
    else {
        return Ok(());
    };
    let path = cook_pull_request_checkout(args)?;
    // A pull request in another repository is context for the task, not the
    // pull request this Cook updates, so its base and head do not apply.
    // Compare repository names so a fork-first checkout still matches.
    let repository_name = |url: &str| {
        homeboy::core::git::release_download::parse_github_url(url)
            .map(|repo| repo.repo.to_ascii_lowercase())
    };
    // The resolved repository's remote names the repository this Cook updates;
    // without one, only a supplied checkout (never the process cwd) attests it.
    let checkout = args
        .repository_identity
        .as_ref()
        .and_then(|identity| identity.get("remote_identity"))
        .and_then(Value::as_str)
        .and_then(|remote| remote.trim_end_matches(".git").rsplit('/').next())
        .filter(|name| !name.is_empty())
        .map(str::to_ascii_lowercase)
        .or_else(|| {
            path.as_deref()
                .and_then(homeboy::core::git::remote_origin_url)
                .as_deref()
                .and_then(repository_name)
        });
    if let (Some(task), Some(checkout)) = (repository_name(url), checkout) {
        if task != checkout {
            return Ok(());
        }
    }
    let CookPullRequestRefs {
        base,
        head,
        head_sha,
    } = cook_pull_request_refs(url, args.preview).map_err(|error| {
        // Only a daemon step names its Cook this way. Its workflow reads the
        // Cook's record, not this refusal (#20363).
        if let Some(cook_id) = args.cook_id.as_deref() {
            if let Err(failure) =
                homeboy::agents::agent_task_service::supersede_refused_cook(cook_id, &error)
            {
                eprintln!("cook: could not record {cook_id} as superseded: {failure}");
            }
        }
        error
    })?;
    // A pull request given directly with a --head other than its own head is
    // context for a fresh branch, not the branch this Cook reworks (#20442).
    let routed_fresh = args
        .issue_resolution
        .as_ref()
        .is_some_and(|resolution| resolution["route"] == FRESH_BRANCH_PR_CONTEXT_ROUTE);
    if args.issue_resolution.is_none() || routed_fresh {
        if let Some(fresh) = args.head.clone().filter(|explicit| *explicit != head) {
            eprintln!(
                "cook: --head {fresh} is not pull request {url}'s head {head}; starting a fresh branch with the PR as context"
            );
            args.issue_resolution = Some(json!({
                "route": FRESH_BRANCH_PR_CONTEXT_ROUTE,
                "pr_url": url,
                "pr_head": head,
                "head": fresh,
            }));
            args.base.get_or_insert(base);
            return Ok(());
        }
    }
    for (flag, explicit, canonical) in [("base", &args.base, &base), ("head", &args.head, &head)] {
        if let Some(value) = explicit.as_deref().filter(|value| value != canonical) {
            return Err(homeboy::core::Error::validation_invalid_argument(
                flag,
                format!(
                    "explicit Cook --{flag} {value} does not match pull request {url}'s {flag} {canonical}"
                ),
                explicit.clone(),
                None,
            ));
        }
    }
    // A PR given directly is reworked on its own base, which may be another
    // slice branch (#20477).
    args.issue_resolution
        .get_or_insert_with(|| json!({"route": "pr_rework", "pr_url": url}));
    // Without a supplied checkout, the PR head determines the provider handle.
    if args.dispatch.workspace.is_none() && args.dispatch.cwd.is_none() {
        if let Some(repo) = cook_provision_repository(args) {
            let handle = homeboy::core::worktree_provider::native_handle_for_branch(&repo, &head)?;
            args.to_worktree = match args.to_worktree.take() {
                Some(supplied) if supplied == handle || checkout_on_branch(&supplied, &head)? => {
                    Some(supplied)
                }
                Some(supplied) => {
                    eprintln!(
                        "cook: --to-worktree {supplied} does not name pull request head {head}; using {handle}"
                    );
                    Some(handle.clone())
                }
                None => Some(handle.clone()),
            };
            if args.to_worktree.as_deref() == Some(handle.as_str())
                && homeboy::core::worktree_provider::retired_native_worktree_branch(&handle)?
                    .is_some()
            {
                args.pull_request_rematerialize = Some(prepare_pull_request_rematerialization(
                    url,
                    path.as_deref(),
                    &handle,
                    &head,
                    head_sha,
                    args.preview,
                )?);
            }
        }
    }
    args.base = Some(base);
    args.head = Some(head);
    Ok(())
}

/// Whether a supplied worktree (path or workspace handle) is an existing
/// checkout of `branch`, so a PR-URL Cook can adopt it as the destination.
fn checkout_on_branch(worktree: &str, branch: &str) -> homeboy::core::Result<bool> {
    let path = if Path::new(worktree).is_dir() {
        PathBuf::from(worktree)
    } else if let Some(record) =
        homeboy::core::worktree::resolve_workspace_ref_if_present(worktree)?
    {
        PathBuf::from(record.path())
    } else {
        return Ok(false);
    };
    Ok(path.is_dir() && homeboy::core::git::current_branch(&path).as_deref() == Some(branch))
}

/// The pull request's head ref, read before a retired task worktree on that
/// head is re-materialized (#20271). A head that is gone from the remote is
/// refused; otherwise execution fetches it and fast-forwards a stale local
/// branch so the fresh checkout starts at the PR's current head.
fn prepare_pull_request_rematerialization(
    url: &str,
    checkout: Option<&Path>,
    handle: &str,
    head: &str,
    head_sha: Option<String>,
    preview: bool,
) -> homeboy::core::Result<Value> {
    let remote_sha = match checkout {
        // The PR lookup already checked that the head exists. Preview uses
        // that cached API response rather than probing the remote again.
        Some(_) if preview && head_sha.is_some() => None,
        Some(path) => {
            let path_str = path.to_string_lossy();
            let Some(sha) = homeboy::core::git::remote_branch_commit(&path_str, head)? else {
                return Err(pull_request_head_refusal(
                    url,
                    "pr_head_missing",
                    format!("PR head branch {head} no longer exists on the remote; its retired workspace {handle} cannot be re-materialized"),
                ));
            };
            if !preview {
                let remote = homeboy::core::git::resolve_default_remote(path);
                let tracking = format!("refs/remotes/{remote}/{head}");
                homeboy::core::git::run_git(
                    path,
                    &["fetch", &remote, &format!("+refs/heads/{head}:{tracking}")],
                    "git fetch pull request head",
                )?;
                let local = format!("refs/heads/{head}");
                if homeboy::core::git::output_optional(
                    path,
                    &["rev-parse", "--verify", "--quiet", &local],
                )
                .is_some()
                    && homeboy::core::git::is_ancestor(&path_str, &local, &tracking)?
                {
                    homeboy::core::git::run_git(
                        path,
                        &["branch", "-f", head, &tracking],
                        "git fast-forward pull request head",
                    )?;
                }
            }
            Some(sha)
        }
        None => None,
    };
    let head_sha = remote_sha.or(head_sha);
    eprintln!(
        "cook: workspace {handle} for pull request {url} was retired; re-materializing {head} at {}",
        head_sha.as_deref().unwrap_or("its remote head")
    );
    Ok(json!({
        "action": "rematerialize",
        "handle": handle,
        "branch": head,
        "head_sha": head_sha,
        "pull_request": url,
    }))
}

fn pull_request_head_refusal(url: &str, reason: &str, problem: String) -> homeboy::core::Error {
    let mut error = homeboy::core::Error::validation_invalid_argument(
        "task_url",
        problem,
        Some(url.to_string()),
        None,
    );
    error.details["reason"] = json!(reason);
    error
}

/// Canonical refs of the pull request a Cook reworks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CookPullRequestRefs {
    pub(super) base: String,
    pub(super) head: String,
    pub(super) head_sha: Option<String>,
}

fn destination_api_args<'a>(args: &[&'a str], preview: bool) -> Vec<&'a str> {
    let mut args = args.to_vec();
    if preview {
        args.extend(["--cache", "60s"]);
    }
    args
}

pub(super) fn cook_pull_request_refs(
    url: &str,
    preview: bool,
) -> homeboy::core::Result<CookPullRequestRefs> {
    let invalid_url = || {
        homeboy::core::Error::validation_invalid_argument(
            "task_url",
            "expected a GitHub pull request URL",
            Some(url.to_string()),
            None,
        )
    };
    let normalized = normalize_cook_task_url(url);
    let (repository, number) = normalized.rsplit_once("/pull/").ok_or_else(invalid_url)?;
    let repo = homeboy_core::git::release_download::parse_github_url(repository)
        .ok_or_else(invalid_url)?;
    let number = number.parse::<u64>().map_err(|_| invalid_url())?;
    let endpoint = format!("repos/{}/{}/pulls/{number}", repo.owner, repo.repo);
    // The PR's base repository supplies its default branch in the same response.
    let output = task_url_github_lookup(
        homeboy_core::git::GhClient::for_repo(&repo).output(&destination_api_args(
            &["api", &endpoint, "--hostname", &repo.host],
            preview,
        )),
        "canonical pull request refs",
        url,
    )?;
    let pr: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?;
    // REST reports a merged PR as `closed` with `merged: true`.
    let state = match (pr["merged"].as_bool(), pr["state"].as_str()) {
        (Some(true), _) => "MERGED",
        (_, Some("closed")) => "CLOSED",
        _ => "OPEN",
    };
    if let Some(error) = homeboy::agents::agent_task_service::closed_cook_pull_request(
        url,
        state,
        pr["merged_at"].as_str(),
    ) {
        return Err(error);
    }
    let branch = |value: &'_ Value| {
        value
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned)
    };
    // A stacked PR targets another slice branch; Cook reworks it on that base.
    let (Some(base), Some(head)) = (branch(&pr["base"]["ref"]), branch(&pr["head"]["ref"])) else {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "task_url",
            "pull request lookup returned no canonical base or head",
            Some(url.to_string()),
            None,
        ));
    };
    // REST reports a deleted head repository (or fork) as `head.repo: null`.
    if pr["head"].get("repo").is_some_and(Value::is_null) {
        return Err(pull_request_head_refusal(
            url,
            "pr_head_missing",
            format!("PR head {head} no longer exists: its repository was deleted"),
        ));
    }
    let full_name = |side: &str| {
        pr[side]["repo"]["full_name"]
            .as_str()
            .map(str::to_ascii_lowercase)
    };
    if let (Some(head_repo), Some(base_repo)) = (full_name("head"), full_name("base")) {
        let pushable = pr["maintainer_can_modify"].as_bool() == Some(true)
            || pr["head"]["repo"]["permissions"]["push"].as_bool() == Some(true);
        if head_repo != base_repo && !pushable {
            return Err(pull_request_head_refusal(
                url,
                "pr_head_not_pushable",
                format!("PR head {head} is in {head_repo}, which this Cook cannot push to"),
            ));
        }
    }
    Ok(CookPullRequestRefs {
        base,
        head,
        head_sha: branch(&pr["head"]["sha"]),
    })
}

pub(super) fn validate_cook_base_before_provisioning(
    args: &AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
) -> homeboy::core::Result<()> {
    let Some(base) = args.base.as_deref() else {
        return Ok(());
    };
    let path = args
        .dispatch
        .workspace
        .as_deref()
        .or(args.dispatch.cwd.as_deref())
        .map(PathBuf::from)
        .or_else(|| {
            args.to_worktree
                .as_deref()
                .map(PathBuf::from)
                .filter(|path| path.is_dir())
        })
        .or_else(|| repository.map(|repo| PathBuf::from(&repo.component.local_path)));
    let Some(path) = path else {
        return Ok(());
    };
    let remote = repository
        .filter(|repo| Path::new(&repo.component.local_path) == path || repo.root == path)
        .map(|repo| repo.remote.clone())
        .unwrap_or_else(|| homeboy::core::git::resolve_default_remote(&path));
    let remote_base = format!("{remote}/{base}");
    let resolves = || {
        homeboy::core::git::output_optional(
            &path,
            &["rev-parse", "--verify", "--quiet", &remote_base],
        )
        .is_some()
            || homeboy::core::git::output_optional(
                &path,
                &["rev-parse", "--verify", "--quiet", base],
            )
            .is_some()
    };
    if resolves() {
        return Ok(());
    }
    let pull_request = args
        .dispatch
        .task_url
        .as_deref()
        .filter(|url| homeboy::agents::agent_task_service::is_github_pull_request_url(url));
    // A stacked PR's base is another slice branch this checkout may never
    // have fetched (#20477).
    if pull_request.is_some() {
        let _ = homeboy::core::git::run_git(
            &path,
            &[
                "fetch",
                "--quiet",
                &remote,
                &format!("+refs/heads/{base}:refs/remotes/{remote}/{base}"),
            ],
            "git fetch pull request base",
        );
        if resolves() {
            return Ok(());
        }
    }
    let replay_argv = if pull_request.is_none() {
        homeboy::core::git::default_branch_name(&path)
            .map(|corrected| corrected_cook_base_replay_argv(args, &corrected))
    } else {
        None
    };
    let mut error = homeboy::core::Error::validation_invalid_argument(
        "base",
        format!("resolved Cook base `{base}` is unavailable before worktree provisioning"),
        Some(base.to_string()),
        replay_argv.as_ref().map(|argv| {
            vec![format!(
                "Replay with the repository default base: {}",
                quote_args(argv)
            )]
        }),
    );
    if let Some(pr) = pull_request {
        error.details["pull_request"] = serde_json::json!(pr);
    }
    if let Some(argv) = replay_argv {
        error.details["correction_argv"] = serde_json::json!(argv);
    }
    Err(error)
}

/// Build the correction as typed argv first. The rendered shell command is a
/// display projection only, so branch and worktree values never become syntax.
pub(crate) fn corrected_cook_base_replay_argv(
    args: &AgentTaskCookArgs,
    corrected_base: &str,
) -> Vec<String> {
    let mut corrected = args.clone();
    corrected.base = Some(corrected_base.to_string());
    cook_replay_argv(&corrected)
}

/// Preview must report the same fail-closed first-provider admission when the
/// resolved local checkout can be inspected without mutating it.
pub(super) fn project_preview_dirty_admission(provision: &mut Value) {
    let Some(path) = provision.get("path").and_then(Value::as_str) else {
        return;
    };
    let output = homeboy_core::git::run_git_output(
        path.as_ref(),
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        "git",
    );
    let Ok(output) = output else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let mut tracked = 0;
    let mut staged = 0;
    let mut untracked = 0;
    let mut files = Vec::new();
    for entry in output.stdout.split(|byte| *byte == b'\0') {
        if entry.len() < 2 {
            continue;
        }
        if entry.len() > 3 {
            files.push(String::from_utf8_lossy(&entry[3..]).into_owned());
        }
        if entry.starts_with(b"??") {
            untracked += 1;
        } else {
            staged += usize::from(entry[0] != b' ');
            tracked += usize::from(entry[1] != b' ');
        }
    }
    if tracked + staged + untracked > 0 {
        provision["admission"] = serde_json::json!({
            "status": "would_refuse_dirty_candidate",
            "reason": "Cook requires attributable changes or a clean destination before provider execution",
            "files": files,
            "recovery_command": "git stash push --include-untracked",
            "changes": { "tracked": tracked, "staged": staged, "untracked": untracked },
        });
    }
}

#[cfg(test)]
mod issue_pull_request_scope_tests {
    use super::pull_request_in_repository;

    #[test]
    fn only_pull_requests_in_the_issue_repository_qualify() {
        let url = "https://github.com/Extra-Chill/blocks-engine/pull/42";
        assert!(pull_request_in_repository(
            url,
            "Extra-Chill",
            "blocks-engine"
        ));
        assert!(pull_request_in_repository(
            url,
            "extra-chill",
            "Blocks-Engine"
        ));
        assert!(!pull_request_in_repository(
            url,
            "fork-owner",
            "blocks-engine"
        ));
        assert!(!pull_request_in_repository(url, "Extra-Chill", "blocks"));
        assert!(!pull_request_in_repository(
            "https://github.com/Extra-Chill/blocks-engine/issues/42",
            "Extra-Chill",
            "blocks-engine"
        ));
    }
}
