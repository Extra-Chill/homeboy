//! Cook workspace validation, base materialization and ancestry.

use super::cook::*;
use crate::agent_task::WorkspaceEvidence;
use crate::agent_task_lifecycle::{
    CookWorkspaceBase, CookWorkspaceBaseSnapshot, SupersededCandidate,
};
use homeboy_core::error::posix_quote_arg;

pub(super) fn resumable_cook_run_id_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    recipe: &super::AgentTaskCookRecipe,
    cook_id: &str,
    initial_run_id: &str,
    requested_attempt: u32,
    verification_pending_continuation: bool,
) -> Option<String> {
    (!verification_pending_continuation)
        .then(|| lifecycle_store.select_cook_candidate(cook_id).ok())
        .flatten()
        .map(|selection| selection.run_id)
        .filter(|run_id| run_id != initial_run_id)
        .filter(|run_id| {
            recipe
                .attempts
                .iter()
                .find(|attempt| attempt.run_id == *run_id)
                .is_some_and(|attempt| attempt.attempt >= requested_attempt)
        })
}

/// A multi-candidate Cook has one controller-owned destination. Reject ambiguous
/// plans before any provider preflight or scheduler execution can spend work.
pub(super) fn validate_cook_candidate_group(plan: &AgentTaskPlan) -> Result<()> {
    if plan.tasks.len() <= 1 {
        return Ok(());
    }
    let group_key = plan.group_key.as_deref().or_else(|| {
        plan.tasks
            .first()
            .and_then(|task| task.group_key.as_deref())
    });
    let Some(group_key) = group_key else {
        return Err(Error::validation_invalid_argument(
            "group_key",
            "Cook candidates require one explicit shared group",
            None,
            None,
        ));
    };
    if plan
        .tasks
        .iter()
        .any(|task| task.group_key.as_deref() != Some(group_key))
    {
        return Err(Error::validation_invalid_argument(
            "group_key",
            "every Cook candidate must use the plan shared group",
            Some(group_key.to_string()),
            None,
        ));
    }
    Ok(())
}

/// Only Cook's authenticated baseline transition may replace a durable task
/// workspace identity. Preserve the predecessor as provenance; callers cannot
/// mint this attestation through an arbitrary provider request.
pub(super) fn bind_dispatch_workspace_attestations(plan: &mut AgentTaskPlan) -> Result<()> {
    for task in &mut plan.tasks {
        let root = task.workspace.root.as_deref().ok_or_else(|| {
            Error::validation_invalid_argument(
                "workspace",
                "Cook dispatch requires a workspace root",
                Some(task.task_id.clone()),
                None,
            )
        })?;
        let prior = WorkspaceEvidence::Identity.get(&task.metadata).cloned();
        let identity =
            crate::agent_task_workspace_identity::attest_workspace(std::path::Path::new(root))?;
        WorkspaceEvidence::Identity.set(&mut task.metadata, identity);
        if let Some(prior) = prior {
            WorkspaceEvidence::Predecessor.set(&mut task.metadata, prior);
        }
    }
    Ok(())
}

pub fn cook_continuation_requires_model_provenance(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> bool {
    !cook_run_record_needs_execution(record)
}

pub(super) fn cook_attempt_needs_execution_with_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> bool {
    lifecycle_store
        .read_record(run_id)
        .map(|record| cook_run_record_needs_execution(&record))
        .unwrap_or(true)
}

pub(super) fn cook_run_record_needs_execution(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> bool {
    !super::cook_admission::lab_admission_wait_exhausted(
        &record.runner_phase().failure()["details"],
    ) && (!agent_task_lifecycle::CookRunState::of(record).terminal
        || retryable_pre_execution_failure(record))
        && !agent_task_lifecycle::CookRunState::accepted_lab_handoff(record)
}

/// Validate the Cook target before a provider can run. An explicit source path
/// is already the authoritative workspace; otherwise resolve the declared
/// handle through the existing local/provider path.
#[cfg(test)]
pub(super) fn validate_cook_workspace(
    options: &CookRequest,
) -> Result<Option<CookWorkspaceBaseSnapshot>> {
    validate_cook_workspace_with_adopted_candidate(
        &AgentTaskLifecycleStore::from_environment()?,
        options,
        false,
        &mut None,
    )
}

pub(super) fn validate_cook_workspace_with_adopted_candidate(
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &CookRequest,
    adopted_dirty_candidate: bool,
    upstream: &mut Option<String>,
) -> Result<Option<CookWorkspaceBaseSnapshot>> {
    let native_record = native_cook_destination_record(options)?;
    let adopted_dirty_candidate = adopted_dirty_candidate
        && native_record.as_ref().is_none_or(|record| {
            cook_has_provider_execution_in_store(lifecycle_store, &options.identity.cook_id)
                .unwrap_or(false)
                && record.run_id.as_deref().is_some_and(|owner| {
                    lifecycle_store
                        .read_cook_index(&options.identity.cook_id)
                        .ok()
                        .is_some_and(|index| {
                            index.attempts.iter().any(|attempt| attempt.run_id == owner)
                        })
                })
        });
    let continuation = tracked_promotion_continuation_in_store(lifecycle_store, options)?;
    let source = options.workspace.source_worktree_path.as_deref();
    let target = if cook_uses_explicit_cwd_workspace(options) {
        source
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "workspace",
                    "explicit Cook workspace is missing its source path",
                    Some(options.workspace.to_worktree.clone()),
                    None,
                )
            })?
            .to_path_buf()
    } else if Path::new(&options.workspace.to_worktree).is_dir() {
        PathBuf::from(&options.workspace.to_worktree)
    } else if let Some(target) =
        homeboy_core::worktree_provider::resolve_native_worktree_mutation_target(
            &options.workspace.to_worktree,
        )?
    {
        target.path
    } else {
        return Err(Error::validation_invalid_argument(
            "to_worktree",
            "Cook requires an active native worktree",
            Some(options.workspace.to_worktree.clone()),
            None,
        ));
    };
    let target = homeboy_core::worktree_provider::require_linked_worktree_mutation_path(
        &target,
        &options.workspace.to_worktree,
    )?;
    let tracked_candidate = continuation.is_some();
    if let Some(continuation) = continuation {
        authenticate_tracked_promotion_continuation(&target, &continuation)?;
    }
    if !tracked_candidate
        && !cook_uses_explicit_cwd_workspace(options)
        && !cook_has_provider_execution_in_store(lifecycle_store, &options.identity.cook_id)?
    {
        supersede_previous_cook_candidate(lifecycle_store, options, &target)?;
    }
    preflight_cook_workspace_base_ancestry_with_provider(
        &target,
        options,
        adopted_dirty_candidate,
        tracked_candidate,
        upstream,
    )
    .map_err(|error| with_pre_execution_phase(error, "workspace_base_ancestry_preflight"))
}

/// Retire only an exact, unpublished destination candidate. A fingerprint binds
/// the entire tree, changed path set, destination and HEAD, not just overlapping
/// paths. Keep a Git-owned durable copy before removing anything from disk.
pub(super) fn supersede_previous_cook_candidate(
    store: &AgentTaskLifecycleStore,
    options: &CookRequest,
    target: &Path,
) -> Result<()> {
    let actual = candidate_fingerprint(target.to_string_lossy().as_ref())?;
    let AgentTaskPromotionCandidate::Git { fingerprint } = &actual else {
        return Ok(());
    };
    if fingerprint.changed_files.is_empty() {
        return Ok(());
    }
    // Do not discard index-only edits hidden by the final workspace tree.
    // Candidate placement stages the whole candidate; an independently edited
    // or partially staged index is not sufficient supersession authority.
    let index_tree =
        homeboy_core::git::run_git(target, &["write-tree"], "inspect candidate index")?;
    let head_tree = homeboy_core::git::run_git(
        target,
        &["rev-parse", "HEAD^{tree}"],
        "inspect candidate base",
    )?;
    if index_tree.trim() != fingerprint.tree && index_tree.trim() != head_tree.trim() {
        return Ok(());
    }
    for old in agent_task_lifecycle::list_records_in_store(store)? {
        if old.run_id == options.identity.initial_run_id || old.superseded_by_run_id().is_some() {
            continue;
        }
        let Some(delivery) = old.cook_delivery().delivery() else {
            continue;
        };
        if delivery.publication.is_some() {
            continue;
        }
        let Some(promotion) = super::recorded_promotion_report(old.cook_delivery())? else {
            continue;
        };
        let expected = promotion
            .pointer("/provenance/candidate")
            .cloned()
            .and_then(|value| serde_json::from_value::<AgentTaskPromotionCandidate>(value).ok());
        if expected.as_ref() != Some(&actual) {
            continue;
        }
        // Destination identity is included in the fingerprint. Only stopped
        // cooks may surrender it; never steal a live provider's workspace. A
        // Cook cancelled mid-gate leaves its promoted candidate staged just
        // like a failed one (#17910), so it surrenders it too once its driver
        // has exited.
        let state = agent_task_lifecycle::CookRunState::of(&old);
        if !state.recoverable && !state.retryable {
            continue;
        }
        if let Some(recipe) = super::load_recipe_for_attempt(&old.run_id, Some(&old))? {
            if super::cook::cook_driver_is_live(&recipe.cook_id)? {
                continue;
            }
        }
        let message = format!("homeboy: superseded candidate of {}", old.run_id);
        homeboy_core::git::run_git(
            target,
            &["stash", "push", "--include-untracked", "-m", &message],
            "preserve superseded Cook candidate",
        )?;
        let stash = homeboy_core::git::run_git(
            target,
            &["rev-parse", "refs/stash"],
            "resolve superseded Cook candidate stash",
        )?;
        let status = homeboy_core::git::run_git(
            target,
            &["status", "--porcelain=v1", "--untracked-files=all"],
            "verify superseded candidate was removed",
        )?;
        if !status.trim().is_empty() {
            return Err(Error::validation_invalid_argument("workspace",
                "Superseded candidate was stashed but the destination is still dirty; refusing provider execution",
                Some(target.display().to_string()), None));
        }
        // A dedicated ref survives stash-list edits and ordinary Git GC.
        let preserved_ref = format!("refs/homeboy/superseded/{}", stash.trim());
        homeboy_core::git::run_git(
            target,
            &["update-ref", &preserved_ref, stash.trim()],
            "retain superseded Cook candidate",
        )?;
        let evidence = SupersededCandidate {
            superseded_run_id: old.run_id.clone(),
            preserved_ref,
            stash_oid: stash.trim().to_owned(),
            workspace: target.to_path_buf(),
        };
        store.advance_cook_workspace(&options.identity.initial_run_id, |binding| {
            binding.superseded_candidate = Some(evidence.clone());
        })?;
        store.advance_cook_workspace(&old.run_id, |binding| {
            binding.superseded_by_run_id = Some(options.identity.initial_run_id.clone());
            binding.superseded_candidate = Some(evidence.clone());
        })?;
        return Ok(());
    }
    Ok(())
}

/// The local tree whose base and projected capacity Cook validates before it
/// dispatches. A pending runner-owned workspace intentionally has no local path.
pub(super) fn cook_startup_workspace(options: &CookRequest) -> Option<&Path> {
    options
        .workspace
        .source_worktree_path
        .as_deref()
        .or_else(|| {
            Path::new(&options.workspace.to_worktree)
                .is_dir()
                .then_some(Path::new(&options.workspace.to_worktree))
        })
        .or_else(|| {
            options
                .identity
                .initial_plan
                .tasks
                .first()
                .and_then(|task| task.workspace.root.as_deref())
                .map(Path::new)
        })
}

pub(super) fn pin_and_persist_initial_cook_workspace_base(
    store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &mut CookRequest,
) -> Result<Option<String>> {
    let workspace = cook_startup_workspace(options).map(Path::to_path_buf);
    pin_and_persist_cook_base_at(store, lifecycle_store, options, workspace.as_deref())
}

fn pin_and_persist_cook_base_at(
    store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &mut CookRequest,
    workspace: Option<&Path>,
) -> Result<Option<String>> {
    let cook_id = options.identity.cook_id.clone();
    store.with_workspace_base_capture_lock(&cook_id, || {
        let mut recipe = store.load_recipe(&options.identity.cook_id)?;
        let captured = recipe
            .attempts
            .iter()
            .any(|attempt| attempt.plan.cook_workspace_base.is_some());
        // A checkout without an `origin` remote has no remote tip to pin, so
        // its persisted pre-dispatch boundary is the only base it will ever
        // have. Re-entry (daemon restart, recovery) must reuse it rather than
        // fail resolving a remote that does not exist.
        let remote_pinnable = workspace.is_some_and(workspace_has_origin_remote);
        if recipe.finalization["task_base_sha"].is_string()
            && (captured
                || !remote_pinnable
                || cook_has_provider_execution_in_store(lifecycle_store, &cook_id)?)
        {
            apply_persisted_task_base(options, &recipe)?;
            reconcile_persisted_task_base_plan(lifecycle_store, options, &recipe)?;
            return Ok(None);
        }

        let upstream = match workspace {
            Some(workspace) => pin_cook_workspace_base_at(options, workspace)?,
            None => None,
        };
        let Some(task_base_sha) = options.workspace.task_base_sha.as_ref() else {
            return Ok(None);
        };
        let attempt = recipe
            .attempts
            .iter_mut()
            .find(|attempt| attempt.run_id == options.identity.initial_run_id)
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "cook_recipe.attempts",
                    "initial Cook recipe is missing its materialized attempt",
                    Some(options.identity.initial_run_id.clone()),
                    None,
                )
            })?;
        // Only the pinned base joins the frozen attempt. The initial plan may be
        // a run's materialized continuation, and copying it would rewrite the
        // work a retry preparation validates against.
        attempt.plan.cook_workspace_base =
            options.identity.initial_plan.cook_workspace_base.clone();
        // The recipe's sensitive mapping projection is derived from its attempt
        // plans. Replacing a plan must recompute it, as every other recipe write
        // does, or the recipe fails validation the next time it is persisted or
        // loaded (#15338).
        recipe.sensitive_mappings =
            super::cook_recipe::canonical_sensitive_mappings(&recipe.attempts)?;
        recipe.finalization["task_base_sha"] = Value::String(task_base_sha.clone());
        store.persist_recipe(&recipe)?;
        #[cfg(test)]
        if WORKSPACE_BASE_CAPTURE_HOOK
            .lock()
            .expect("workspace base capture hook")
            .as_ref()
            .is_some_and(|hook| {
                hook.fail_after_recipe_persistence
                    .swap(false, Ordering::SeqCst)
            })
        {
            return Err(Error::internal_unexpected(
                "test interruption after Cook recipe base persistence",
            ));
        }
        apply_persisted_task_base(options, &recipe)?;
        reconcile_persisted_task_base_plan(lifecycle_store, options, &recipe)?;
        Ok(upstream)
    })
}

pub(super) fn reconcile_persisted_task_base_plan(
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &CookRequest,
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
) -> Result<()> {
    let attempt = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == options.identity.initial_run_id)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "initial Cook recipe is missing its materialized attempt",
                Some(options.identity.initial_run_id.clone()),
                None,
            )
        })?;
    if let Some(base) = &attempt.plan.cook_workspace_base {
        let run_id = &attempt.run_id;
        if lifecycle_store.record_exists(run_id)? {
            lifecycle_store.advance_when(
                run_id,
                crate::agent_task_lifecycle::AgentTaskAdvance::CookWorkspace,
                |record, write| {
                    let binding = record.cook_workspace_binding_mut(write);
                    if binding.pinned_base.as_ref() == Some(base) {
                        return false;
                    }
                    binding.pinned_base = Some(base.clone());
                    true
                },
            )?;
        }
    }
    // The recipe write precedes the controller plan write. After an interruption,
    // its immutable attempt plan is the only authority needed to repair that
    // second projection without touching origin.
    if lifecycle_store
        .read_controller_plan(&options.identity.initial_run_id)
        .ok()
        .as_ref()
        != Some(&attempt.plan)
    {
        agent_task_lifecycle::persist_controller_plan_in_store(
            lifecycle_store,
            &options.identity.initial_run_id,
            &attempt.plan,
        )?;
    }
    Ok(())
}

pub(super) fn apply_persisted_task_base(
    options: &mut CookRequest,
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
) -> Result<()> {
    let task_base_sha = recipe.finalization["task_base_sha"]
        .as_str()
        .ok_or_else(|| Error::internal_json("persisted Cook task base is not a string", None))?;
    let attempt = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == options.identity.initial_run_id)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "initial Cook recipe is missing its materialized attempt",
                Some(options.identity.initial_run_id.clone()),
                None,
            )
        })?;
    options.workspace.task_base_sha = Some(task_base_sha.to_string());
    options.identity.initial_plan = attempt.plan.clone();
    Ok(())
}

/// The base SHA this Cook pinned at admission. Base gates and the repro base
/// check materialize from it, so a base branch that advances mid-Cook never
/// changes what they run against (#20078).
pub(super) fn pinned_cook_base_sha(options: &CookRequest) -> Option<String> {
    options.workspace.task_base_sha.clone().or_else(|| {
        options
            .identity
            .initial_plan
            .pinned_workspace_base_sha()
            .map(str::to_string)
    })
}

fn plan_targets_issue(plan: &AgentTaskPlan) -> bool {
    plan.tasks
        .first()
        .and_then(|task| task.workspace.task_url.as_deref())
        .or_else(|| {
            plan.metadata
                .pointer("/cook_provision/provision_intent/task_url")?
                .as_str()
        })
        .is_some_and(|url| url.contains("/issues/"))
}

pub fn is_cook_pr_rework(issue_resolution: &Value) -> bool {
    issue_resolution["route"] == "pr_rework"
}

pub(super) fn pin_cook_workspace_base_at(
    options: &mut CookRequest,
    workspace: &Path,
) -> Result<Option<String>> {
    if let Some(sha) = options.identity.initial_plan.pinned_workspace_base_sha() {
        // A deferred destination can already have a controller-plan pin
        // when the Cook first resumes with a materialized workspace.
        options
            .workspace
            .task_base_sha
            .get_or_insert_with(|| sha.to_string());
        return Ok(None);
    }
    // No configured origin means there is no remote base to resolve (a purely
    // local repository). An unreachable origin still fails closed below.
    if !workspace_has_origin_remote(workspace) {
        return Ok(None);
    }
    #[cfg(test)]
    if let Some(counter) = WORKSPACE_BASE_CAPTURE_HOOK
        .lock()
        .expect("workspace base capture counter")
        .clone()
        .filter(|counter| counter.workspace == workspace)
    {
        counter.count.fetch_add(1, Ordering::SeqCst);
    }
    // For non-PR work, an unprepared explicit `--cwd` keeps the operator's
    // chosen HEAD rather than converging to origin (#20169).
    let pr_rework =
        is_cook_pr_rework(&options.identity.initial_plan.metadata["cook_issue_resolution"]);
    let pr_head = options.finalization.head.as_deref().filter(|_| pr_rework);
    let prepared = options
        .identity
        .initial_plan
        .cook_prepared_base_sha
        .as_deref();
    let explicit_head = cook_uses_explicit_cwd_workspace(options) && !pr_rework;
    let base = &options.finalization.base;
    let (pinned, upstream) = if let Some(prepared) = prepared {
        let caller_head = explicit_head
            && homeboy_core::git::rev_parse(workspace, "HEAD").as_deref() == Some(prepared);
        let upstream = if caller_head {
            None
        } else {
            Some(crate::agent_task_promotion::verify_declared_base_on_origin(
                workspace, base, prepared,
            )?)
        };
        (
            CookWorkspaceBasePin {
                base: if caller_head {
                    "HEAD".into()
                } else {
                    base.clone()
                },
                sha: prepared.to_string(),
                provenance: "preview_prepared",
                remote_freshness: if caller_head {
                    "not_applicable"
                } else {
                    "checked"
                },
            },
            upstream,
        )
    } else if explicit_head {
        (
            CookWorkspaceBasePin {
                base: "HEAD".to_string(),
                sha: homeboy_core::git::run_git(
                    workspace,
                    &["rev-parse", "--verify", "HEAD^{commit}"],
                    "resolve explicit Cook workspace HEAD",
                )?
                .trim()
                .to_string(),
                provenance: "explicit_cwd_head",
                remote_freshness: "not_applicable",
            },
            None,
        )
    } else {
        let Some((pin, upstream)) = resolve_cook_base(workspace, workspace, base, pr_head)? else {
            return Ok(None);
        };
        (pin, Some(upstream))
    };
    options.workspace.task_base_sha = Some(pinned.sha.clone());
    options.identity.initial_plan.cook_workspace_base = Some(CookWorkspaceBase {
        base: pinned.base,
        sha: pinned.sha,
        provenance: pinned.provenance.to_owned(),
        remote_freshness: pinned.remote_freshness.to_owned(),
    });
    Ok(upstream)
}

/// Whether the checkout declares an `origin` remote. This reads local config
/// only; reachability is proven by the subsequent `ls-remote`.
pub(super) fn workspace_has_origin_remote(workspace: &Path) -> bool {
    homeboy_core::git::output_optional(workspace, &["remote", "get-url", "origin"])
        .is_some_and(|url| !url.trim().is_empty())
}

pub(super) struct CookWorkspaceBasePin {
    base: String,
    sha: String,
    provenance: &'static str,
    remote_freshness: &'static str,
}

pub(super) fn native_cook_destination_record(
    options: &CookRequest,
) -> Result<Option<homeboy_core::worktree::TaskWorktreeRecord>> {
    let handle = &options.workspace.to_worktree;
    if Path::new(handle).is_absolute() || handle.contains(std::path::MAIN_SEPARATOR) {
        return Ok(None);
    }
    Ok(
        match homeboy_core::worktree::resolve_workspace_ref_if_present(handle)? {
            Some(homeboy_core::worktree::WorkspaceRefRecord::Task(record)) => Some(record),
            _ => None,
        },
    )
}

pub(super) fn preflight_cook_workspace_base_ancestry_with_provider(
    target: &Path,
    options: &CookRequest,
    adopted_dirty_candidate: bool,
    tracked_candidate: bool,
    upstream: &mut Option<String>,
) -> Result<Option<CookWorkspaceBaseSnapshot>> {
    crate::agent_task_promotion::destination::check(target, Some(&options.identity.cook_id))?;
    let plan = &options.identity.initial_plan;
    let task_url = plan
        .tasks
        .first()
        .and_then(|task| task.workspace.task_url.as_deref());
    let pin = plan.pinned_workspace_base_sha();
    let pr_rework = is_cook_pr_rework(&plan.metadata["cook_issue_resolution"]);
    // PR rework starts at its head, and explicit CWDs are caller-owned. Neither
    // route may converge the checkout to the pinned base.
    let readonly_pin = if pr_rework && !tracked_candidate {
        pin
    } else if cook_uses_explicit_cwd_workspace(options) {
        plan.cook_prepared_base_sha.as_deref()
    } else {
        None
    };
    if let Some(pin) = readonly_pin {
        let base = &options.finalization.base;
        // An explicit CWD may have pinned its own starting HEAD, which need
        // not be on origin. PR pins are still verified against the PR base.
        let resolved = if upstream.is_some()
            || (!pr_rework && homeboy_core::git::rev_parse(target, "HEAD").as_deref() == Some(pin))
        {
            pin.to_string()
        } else {
            materialize_prepared_cook_base(target, base, pin)?
        };
        if pr_rework {
            if let Some(head) = options.finalization.head.as_deref() {
                require_cook_pr_head(target, head)?;
            }
            if !homeboy_core::git::is_ancestor(&target.to_string_lossy(), &resolved, "HEAD")? {
                return Err(Error::validation_invalid_argument(
                    "base_ref",
                    "recorded Cook base is not an ancestor of the PR head; start a fresh Cook",
                    Some(resolved),
                    None,
                ));
            }
        }
        return preflight_cook_workspace_resolved_base_ancestry(
            target,
            target,
            base,
            base,
            &resolved,
            adopted_dirty_candidate,
            task_url,
        );
    }
    let base = pin.unwrap_or(&options.finalization.base);
    if tracked_candidate {
        // Authentication happened before this call. Neither convergence nor a
        // scheduler snapshot may replace the gate-verified candidate's HEAD.
        return Ok(None);
    }
    let native_owned = matches!(
        native_cook_destination_record(options)?,
        Some(record)
            if record.state.holds_checkout()
                && std::fs::canonicalize(&record.worktree_path).ok().as_deref()
                    == std::fs::canonicalize(target).ok().as_deref()
    );
    if !cook_uses_explicit_cwd_workspace(options) && native_owned {
        // This is the sole mutation boundary before provider execution. Preview
        // classifies only; caller-owned checkouts retain snapshot semantics.
        let Some(pin) = pin else {
            // Base capture owns resolution. Converge only after it has pinned
            // the immutable base, not in the earlier read-only preflight.
            return Ok(None);
        };
        crate::agent_task_promotion::destination::before_reset(target, &options.identity.cook_id)?;
        let issue_owned = plan_targets_issue(plan);
        // Issue convergence classifies unique work against the advertised tip,
        // not the pin or a potentially stale tracking ref.
        if issue_owned && upstream.is_none() {
            *upstream = Some(crate::agent_task_promotion::verify_declared_base_on_origin(
                target,
                &options.finalization.base,
                pin,
            )?);
        }
        let resolved = if upstream.is_some() {
            verify_prepared_cook_base(target, pin)?
        } else {
            materialize_prepared_cook_base(target, &options.finalization.base, pin)?
        };
        homeboy_core::worktree::convergence::converge_destination(
            target,
            &resolved,
            upstream.as_deref(),
            adopted_dirty_candidate,
            issue_owned,
            task_url,
        )?;
        // An issue-owned attempt that adopts no earlier candidate must start
        // from the exact pinned base and a clean tree (#16292).
        if issue_owned && !adopted_dirty_candidate {
            super::cook_attempt_workspace::assert_attempt_workspace_at_base(target, &resolved)?;
        }
        return Ok(None);
    }
    if let Some(pin) = pin.filter(|_| upstream.is_some()) {
        return preflight_cook_workspace_resolved_base_ancestry(
            target,
            target,
            pin,
            &options.finalization.base,
            pin,
            adopted_dirty_candidate,
            task_url,
        );
    }
    preflight_cook_workspace_base_ancestry(
        target,
        &options.finalization.base,
        base,
        adopted_dirty_candidate,
        task_url,
    )
}

/// A candidate diff is meaningful only when its destination contains the
/// resolved base. Otherwise base-only files appear to be provider changes.
/// A clean destination that is strictly behind is not mutated. Instead, the
/// returned immutable base pin authorizes the scheduler's isolated attempt
/// workspace. This keeps provider-managed destinations under their owner while
/// ensuring provider output is based on the observed remote base.
pub(super) fn preflight_cook_workspace_base_ancestry(
    target: &Path,
    declared_base: &str,
    base: &str,
    adopted_dirty_candidate: bool,
    task_url: Option<&str>,
) -> Result<Option<CookWorkspaceBaseSnapshot>> {
    // A provider-owned Git destination can intentionally have no origin. When
    // origin is configured, resolve its authoritative base directly instead of
    // trusting a potentially absent shallow or single-branch tracking ref.
    let origin = homeboy_core::git::run_git_output(
        target,
        &["remote", "get-url", "origin"],
        "read workspace origin",
    )
    .map_err(|error| Error::git_command_failed(error.to_string()))?;
    if !origin.status.success() {
        return Ok(None);
    }
    let (declared_base, resolved_base) = if base.len() == 40
        && base.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        (
            declared_base.to_string(),
            materialize_prepared_cook_base(target, declared_base, base)?,
        )
    } else {
        let Some(base) = crate::agent_task_promotion::capture_declared_base(target, Some(base))?
        else {
            return Ok(None);
        };
        (base.base, base.sha)
    };
    preflight_cook_workspace_resolved_base_ancestry(
        target,
        target,
        base,
        &declared_base,
        &resolved_base,
        adopted_dirty_candidate,
        task_url,
    )
}

pub(super) fn materialize_prepared_cook_base(
    target: &Path,
    declared_base: &str,
    base_sha: &str,
) -> Result<String> {
    crate::agent_task_promotion::materialize_declared_base_sha(target, declared_base, base_sha)?;
    verify_prepared_cook_base(target, base_sha)
}

fn verify_prepared_cook_base(target: &Path, base_sha: &str) -> Result<String> {
    Ok(homeboy_core::git::run_git(
        target,
        &["rev-parse", "--verify", &format!("{base_sha}^{{commit}}")],
        "verify prepared Cook base",
    )?
    .trim()
    .to_string())
}

fn require_cook_pr_head(target: &Path, head: &str) -> Result<()> {
    if homeboy_core::git::current_branch(target).as_deref() != Some(head) {
        return Err(Error::validation_invalid_argument(
            "head",
            format!(
                "Cook PR rework requires a checkout of `{head}` at {}",
                target.display()
            ),
            Some(head.to_string()),
            None,
        ));
    }
    Ok(())
}

/// A PR's starting HEAD and its diff base are different commits. Use the
/// advertised tip (not a potentially stale tracking ref) to find the boundary.
fn resolve_cook_base(
    target: &Path,
    graph: &Path,
    base: &str,
    pr_head: Option<&str>,
) -> Result<Option<(CookWorkspaceBasePin, String)>> {
    let Some(resolved) = crate::agent_task_promotion::capture_declared_base(graph, Some(base))?
    else {
        return Ok(None);
    };
    let (sha, provenance) = if let Some(branch) = pr_head {
        require_cook_pr_head(target, branch)?;
        let head = homeboy_core::git::run_git_trimmed(target, &["rev-parse", "HEAD"])?;
        let fork =
            homeboy_core::git::run_git_trimmed(graph, &["merge-base", &head, &resolved.sha])?;
        (fork, "origin_merge_base")
    } else {
        (resolved.sha.clone(), "origin_ls_remote")
    };
    Ok(Some((
        CookWorkspaceBasePin {
            base: resolved.base,
            sha,
            provenance,
            remote_freshness: "checked",
        },
        resolved.sha,
    )))
}

pub struct CookBaseRequest<'a> {
    pub target: &'a Path,
    pub base: &'a str,
    pub task_url: Option<&'a str>,
    pub pr_head: Option<&'a str>,
    pub materialized: bool,
    pub classify_topology: bool,
    pub prepared_sha: Option<&'a str>,
    pub use_workspace_head: bool,
}

/// Resolve one authoritative Cook base, and let the caller inspect it before
/// the isolated Git graph is dropped. Preview serializes the SHA into replay.
pub fn prepare_cook_workspace_base(
    request: CookBaseRequest<'_>,
    inspect: impl FnOnce(&Path, Option<&str>) -> Result<()>,
) -> Result<CookBasePreparation> {
    let CookBaseRequest {
        target,
        base,
        task_url,
        pr_head,
        materialized,
        classify_topology,
        prepared_sha,
        use_workspace_head,
    } = request;
    let origin = homeboy_core::git::run_git_output(
        target,
        &["remote", "get-url", "origin"],
        "read workspace origin",
    )
    .map_err(|error| Error::git_command_failed(error.to_string()))?;
    let mut preparation = deferred_cook_base_preparation(base);
    if !origin.status.success() || use_workspace_head {
        let reference = prepared_sha.unwrap_or(if materialized { "HEAD" } else { base });
        preparation.base_sha = homeboy_core::git::output_optional(
            target,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ],
        );
        preparation.provenance = if use_workspace_head {
            "explicit_cwd_head"
        } else {
            "origin_unavailable"
        };
        if classify_topology && use_workspace_head && origin.status.success() {
            if let Some(sha) = preparation.base_sha.as_deref() {
                preparation.topology = preflight_cook_workspace_resolved_base_ancestry(
                    target, target, base, base, sha, false, task_url,
                )?
                .map(|snapshot| snapshot.request_evidence());
            }
        }
        inspect(target, preparation.base_sha.as_deref())?;
        return Ok(preparation);
    }
    let origin = String::from_utf8_lossy(&origin.stdout).trim().to_string();
    let graph = isolated_cook_base_repository(target, &origin)?;
    let resolved = if let Some(sha) = prepared_sha {
        // Replays can inspect an existing pin without another fetch. The
        // service still verifies it when admitting the destination.
        if homeboy_core::git::output_optional(
            graph.path(),
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{sha}^{{commit}}"),
            ],
        )
        .is_none()
        {
            crate::agent_task_promotion::materialize_declared_base_sha(graph.path(), base, sha)?;
        }
        Some(CookWorkspaceBasePin {
            base: base.to_string(),
            sha: sha.to_string(),
            provenance: "preview_prepared",
            remote_freshness: "deferred",
        })
    } else if let Some(branch) = pr_head.filter(|_| !materialized) {
        tolerate_retryable_cook_base_resolution((|| {
            let Some((mut pin, _)) = resolve_cook_base(target, graph.path(), base, None)? else {
                return Ok(None);
            };
            let Some(head) =
                crate::agent_task_promotion::capture_declared_base(graph.path(), Some(branch))?
            else {
                return Ok(None);
            };
            pin.sha = homeboy_core::git::run_git_trimmed(
                graph.path(),
                &["merge-base", &head.sha, &pin.sha],
            )?;
            pin.provenance = "origin_merge_base";
            Ok(Some(pin))
        })())?
    } else {
        tolerate_retryable_cook_base_resolution(resolve_cook_base(
            target,
            graph.path(),
            base,
            pr_head,
        ))?
        .map(|(pin, _)| pin)
    };
    if let Some(resolved) = resolved {
        if classify_topology && materialized {
            preparation.topology = preflight_cook_workspace_resolved_base_ancestry(
                target,
                graph.path(),
                base,
                &resolved.base,
                &resolved.sha,
                false,
                task_url,
            )?
            .map(|snapshot| snapshot.request_evidence());
        }
        preparation.base_sha = Some(resolved.sha);
        preparation.provenance = resolved.provenance;
        preparation.remote_freshness = resolved.remote_freshness;
    }
    inspect(graph.path(), preparation.base_sha.as_deref())?;
    Ok(preparation)
}

pub(super) fn isolated_cook_base_repository(
    target: &Path,
    origin: &str,
) -> Result<tempfile::TempDir> {
    let graph = tempfile::tempdir().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("create isolated Cook base preparation repository".to_string()),
        )
    })?;
    homeboy_core::git::run_git(
        graph.path(),
        &["init", "--bare", "--quiet"],
        "initialize isolated Cook base preparation repository",
    )?;
    homeboy_core::git::run_git(
        graph.path(),
        &["remote", "add", "origin", origin],
        "configure isolated Cook base preparation origin",
    )?;
    let common_dir = homeboy_core::git::git_common_dir(target, None)?;
    let alternates = graph.path().join("objects/info/alternates");
    std::fs::write(&alternates, format!("{}/objects\n", common_dir.display())).map_err(
        |error| Error::internal_io(error.to_string(), Some(alternates.display().to_string())),
    )?;
    Ok(graph)
}

pub(super) fn deferred_cook_base_preparation(base: &str) -> CookBasePreparation {
    CookBasePreparation {
        schema: "homeboy/cook-base-preparation/v1",
        declared_base: base.to_string(),
        base_sha: None,
        provenance: "base_unresolved",
        remote_freshness: "deferred",
        topology: None,
    }
}

/// Preview must not present an unverified fallback as an admitted base. A
/// retryable authoritative probe instead produces the same deferred contract as
/// an unavailable declared base, so replay cannot silently claim parity.
pub(super) fn tolerate_retryable_cook_base_resolution<T>(
    result: Result<Option<T>>,
) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(value),
        Err(error) if error.retryable == Some(true) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn preflight_cook_workspace_resolved_base_ancestry(
    target: &Path,
    graph: &Path,
    base: &str,
    declared_base: &str,
    resolved_base: &str,
    adopted_dirty_candidate: bool,
    task_url: Option<&str>,
) -> Result<Option<CookWorkspaceBaseSnapshot>> {
    let _ancestry = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
        .into_guard("resolve.git_base.destination_ancestry");
    let AgentTaskPromotionCandidate::Git { fingerprint } =
        candidate_fingerprint(target.to_string_lossy().as_ref())?
    else {
        return Ok(None);
    };
    let counts = homeboy_core::git::run_git(
        graph,
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{resolved_base}...{}", fingerprint.head),
        ],
        "compare Cook destination to resolved base",
    )?;
    let Some((behind, ahead)) = counts
        .split_whitespace()
        .collect::<Vec<_>>()
        .get(..2)
        .and_then(|parts| Some((parts[0].parse::<u64>().ok()?, parts[1].parse::<u64>().ok()?)))
    else {
        return Err(Error::git_command_failed(
            "could not classify Cook destination ancestry against resolved base".to_string(),
        ));
    };
    let status = homeboy_core::git::run_git(
        target,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        "verify Cook destination cleanliness before base snapshot",
    )?;
    let dirty_paths = status
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(|entry| entry.strip_prefix("?? ").unwrap_or(entry))
        .collect::<Vec<_>>();
    if !dirty_paths.is_empty() && !adopted_dirty_candidate {
        let mut error = Error::validation_invalid_argument(
            "workspace",
            format!(
                "Cook cannot attribute uncommitted destination changes: {}. Preserve them with `git -C {} stash push --include-untracked -m 'before Cook retry'`, then retry the Cook",
                dirty_paths.join(", "),
                posix_quote_arg(target.to_string_lossy().as_ref())
            ),
            Some(target.display().to_string()),
            None,
        );
        error.details["workspace_base_ancestry"] = serde_json::json!({
            "schema": "homeboy/cook-workspace-base-ancestry/v1",
            "base": declared_base,
            "resolved_base": resolved_base,
            "destination_head": fingerprint.head,
            "direction": "dirty",
            "base_only_commits": behind,
            "candidate_only_commits": ahead,
            "next_action": "clean_destination_before_provider",
        });
        error.details["dirty_candidate_adoption"] = serde_json::json!({
            "workspace": target,
            "reason": "first_provider_admission",
        });
        return Err(error);
    }
    if behind == 0 {
        // An unchanged or ahead-only candidate already has a meaningful base
        // relative to its source HEAD; preserve its existing dispatch path.
        return Ok(None);
    }
    if ahead == 0 {
        // Managed destinations converge at admission. Read-only preview and
        // caller-owned checkouts project the immutable scheduler snapshot.
        return Ok(Some(CookWorkspaceBaseSnapshot {
            base: declared_base.to_owned(),
            resolved_base: resolved_base.to_owned(),
            destination_head: fingerprint.head,
            base_only_commits: Some(behind),
            candidate_only_commits: Some(ahead),
            delivery_repair: false,
        }));
    }
    let direction = "diverged";
    let branch = homeboy_core::git::run_git(
        target,
        &["symbolic-ref", "--short", "HEAD"],
        "identify existing candidate branch",
    )?;
    if homeboy_core::worktree::convergence::is_pr_rework(target, branch.trim(), task_url)? {
        return Ok(None);
    }
    homeboy_core::worktree::convergence::require_issue_destination_without_pr(
        target,
        branch.trim(),
    )?;
    let mut error = homeboy_core::worktree::convergence::diverged_route(branch.trim(), task_url);
    let next_action = error.details["destination_convergence"]["next_action"].clone();
    error.details["workspace_base_ancestry"] = serde_json::json!({
        "schema": "homeboy/cook-workspace-base-ancestry/v1",
        "base": base,
        "resolved_base": resolved_base,
        "destination_head": fingerprint.head,
        "direction": direction,
        "base_only_commits": behind,
        "candidate_only_commits": ahead,
        "next_action": next_action,
    });
    // Divergence requires an operator merge/rebase; retrying without one can
    // never change the outcome, so it is deterministic and consumes no
    // transport retries (#14699).
    Err(error)
}

/// Admit a locally committed, unpushed provider checkout only when Cook can
/// bind the exception to the exact clean, issue-owned linked worktree and the
/// task's immutable base. The provider resolver consumes the existing
/// path+HEAD capability; no broader unpushed exception is introduced here.
pub(super) fn preflight_initial_cook_workspace_provider(options: &CookRequest) -> Result<()> {
    if cook_uses_explicit_cwd_workspace(options)
        || Path::new(&options.workspace.to_worktree).is_dir()
    {
        return Ok(());
    }
    homeboy_core::worktree_provider::resolve_native_worktree_mutation_target(
        &options.workspace.to_worktree,
    )?
    .ok_or_else(|| {
        Error::validation_invalid_argument(
            "to_worktree",
            "Cook requires an active native worktree",
            Some(options.workspace.to_worktree.clone()),
            None,
        )
    })?;
    Ok(())
}

pub(crate) fn cook_uses_explicit_cwd_workspace(options: &CookRequest) -> bool {
    options
        .identity
        .initial_plan
        .tasks
        .first()
        .is_some_and(|task| {
            task.metadata
                .pointer("/worktree_provision/kind")
                .and_then(Value::as_str)
                == Some("explicit_cwd")
        })
}

pub(super) fn admit_explicit_cook_workspace_before_provider(
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &CookRequest,
) -> Result<()> {
    if !cook_uses_explicit_cwd_workspace(options)
        || cook_has_provider_execution_in_store(lifecycle_store, &options.identity.cook_id)?
    {
        return Ok(());
    }
    let source = options
        .workspace
        .source_worktree_path
        .as_deref()
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "workspace",
                "explicit Cook workspace is missing its source path",
                Some(options.workspace.to_worktree.clone()),
                None,
            )
        })?;
    let source = std::fs::canonicalize(source).map_err(|error| {
        Error::internal_io(error.to_string(), Some(source.display().to_string()))
    })?;
    let status = homeboy_core::git::run_git(
        &source,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        "verify explicitly targeted Cook checkout cleanliness",
    )?;
    let dirty_paths = status
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(|entry| entry.strip_prefix("?? ").unwrap_or(entry))
        .collect::<Vec<_>>();
    if !dirty_paths.is_empty() {
        let mut error = Error::validation_invalid_argument(
            "to_worktree",
            "explicit Cook checkout must be clean before its first provider execution",
            Some(options.workspace.to_worktree.clone()),
            None,
        );
        error.details["dirty_candidate_adoption"] = serde_json::json!({
            "workspace": source,
            "reason": "first_provider_admission",
        });
        return Err(error);
    }
    Ok(())
}

/// A consumed provider execution is the durable boundary after which provider
/// candidate changes are expected to remain in the explicit checkout.
pub(super) fn cook_has_provider_execution_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<bool> {
    let index = match lifecycle_store.read_cook_index(cook_id) {
        Ok(index) => index,
        Err(_) => return Ok(false),
    };
    if index.attempts.is_empty() {
        return Ok(false);
    }
    for attempt in index.attempts {
        if lifecycle_store
            .read_record(&attempt.run_id)
            .is_ok_and(|record| record.provider_executions_consumed() > 0)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A Cook whose destination is owned by another live Cook yields to it and
/// follows its result (#18307).
pub(super) fn supersede_by_live_destination_owner(
    stores: CookStores<'_>,
    options: &CookRequest,
) -> Result<Option<AgentTaskRunResult<AgentTaskCookReport>>> {
    let lifecycle_store = stores.lifecycle;
    let Some(owner) = super::cook_prior_candidate::require_destination_free_of_live_cook(
        lifecycle_store,
        options,
    )?
    else {
        return Ok(None);
    };
    lifecycle_store.advance_cook_workspace(&options.identity.initial_run_id, |binding| {
        binding.superseded_by_active_cook = Some(owner.clone());
    })?;
    // The attempt never executes: settle it so no queued record is
    // left for status, sweeps, or upgrade admission to wait on.
    agent_task_lifecycle::cancel_run_in_store(
        lifecycle_store,
        &options.identity.initial_run_id,
        Some("superseded_by_active_cook"),
    )?;
    Ok(Some(stores.report(CookReportInput {
        cook_id: options.identity.cook_id.clone(),
        status: homeboy_core::cook_status::CookStatus::SupersededByActiveCook,
        disposition: CookDisposition::Terminal,
        attempts: Vec::new(),
        finalization: None,
        stop_reason: Some(format!(
            "destination owned by active Cook {}",
            owner.cook_id
        )),
        exit_code: 0,
        invocation_latest_run_id: Some(&options.identity.initial_run_id),
    })))
}

pub(super) fn cook_workspace_lookup_pending(plan: &AgentTaskPlan) -> bool {
    let provision = plan.metadata.get("cook_provision").or_else(|| {
        plan.tasks
            .first()
            .and_then(|task| task.metadata.get("worktree_provision"))
    });
    matches!(
        provision
            .and_then(|provision| provision.get("action"))
            .and_then(Value::as_str),
        Some("lookup_pending")
    )
}

pub(super) fn materialize_pending_cook_workspace(
    store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &mut CookRequest,
) -> Result<Option<String>> {
    if options.workspace.task_base_sha.is_none() {
        options.workspace.task_base_sha = options
            .identity
            .initial_plan
            .pinned_workspace_base_sha()
            .map(str::to_string);
    }
    let provider = homeboy_core::worktree_provider::NativeWorktreeProvider;
    let (destination, orphan, upstream) = match provider.resolve(&options.workspace.to_worktree)? {
        Some(ownership) => (
            homeboy_core::worktree_provider::WorktreeProvisionDestination { ownership },
            None,
            None,
        ),
        None => {
            let (provision, upstream) =
                provision_pending_cook_workspace(store, lifecycle_store, options)?;
            (provision.destination, provision.orphan, upstream)
        }
    };
    if destination.ownership.handle != options.workspace.to_worktree {
        return Err(Error::validation_invalid_argument(
            "to_worktree",
            "worktree provider did not resolve the declared exact Cook handle",
            Some(options.workspace.to_worktree.clone()),
            None,
        ));
    }
    let target = PathBuf::from(&destination.ownership.path);
    let target = std::fs::canonicalize(&target).map_err(|error| {
        Error::internal_io(error.to_string(), Some(target.display().to_string()))
    })?;
    validate_pending_cook_repository_identity(&options.identity.initial_plan, &target)?;
    bind_materialized_cook_component_workspace(
        &mut options.identity.initial_plan,
        &target,
        options
            .gates
            .gate_environment
            .admitted_component_id
            .as_deref(),
    )?;
    // Deferred provider materialization has no checkout at initial recipe
    // persistence. Capture and persist this immutable boundary before Cook can
    // admit or dispatch the materialized destination.
    let upstream = pin_cook_workspace_base_at(options, &target)?.or(upstream);
    record_cook_candidate_commit(
        &mut options.identity.initial_plan,
        &target,
        Some(options.finalization.commit_message.as_str()),
        options.finalization.head.as_deref(),
    );
    for task in &mut options.identity.initial_plan.tasks {
        task.workspace.root = Some(target.display().to_string());
        WorkspaceEvidence::Identity.set(
            &mut task.metadata,
            crate::agent_task_workspace_identity::attest_workspace(&target)?,
        );
    }
    options.identity.initial_plan.metadata["cook_provision"]["provider_identity"] =
        Value::String("native".to_string());
    options.identity.initial_plan.metadata["cook_provision"]["action"] =
        Value::String("existing".to_string());
    // The Cook's own record says what happened to a checkout it displaced.
    if let Some(orphan) = orphan {
        options.identity.initial_plan.metadata["cook_provision"]["orphan"] =
            serde_json::to_value(orphan)
                .map_err(|error| Error::internal_json(error.to_string(), None))?;
    }
    options.workspace.source_worktree_path = Some(target);
    agent_task_lifecycle::persist_controller_plan_in_store(
        lifecycle_store,
        &options.identity.initial_run_id,
        &options.identity.initial_plan,
    )?;
    Ok(upstream)
}

/// Check tools for local gate hydration before any provider runs (#15364).
pub(super) fn dependency_tool_preflight_error(options: &CookRequest) -> Result<Option<Error>> {
    if options.gates.gate_environment.lab_runner.is_some()
        || options
            .provider_transport
            .attempt_dispatcher
            .as_ref()
            .and_then(|dispatcher| dispatcher.placement_decision())
            .is_some_and(|decision| {
                decision.selected == homeboy_lab_contract::EffectiveExecutionPlacement::Lab
            })
    {
        return Ok(None);
    }
    let Some(dependency_workspace) = options.workspace.source_worktree_path.as_deref() else {
        return Ok(None);
    };
    if !dependency_workspace.is_dir() {
        return Ok(None);
    }
    let component_id = admitted_registration_id(options);
    let missing = crate::agent_task_gate::preflight_gate_dependency_tools(
        dependency_workspace,
        &options.gates.gate_environment,
        &crate::agent_task_promotion::promotion_gate_commands(&options.gates),
        component_id.as_deref(),
    )?;
    if missing.is_empty() {
        return Ok(None);
    }
    let (mismatched, missing): (Vec<_>, Vec<_>) = missing
        .into_iter()
        .partition(|tool| tool.version_mismatch.is_some());
    if missing.is_empty() {
        return Ok(Some(dependency_tool_version_error(
            dependency_workspace,
            &mismatched,
        )));
    }
    let summary = missing
        .iter()
        .map(|tool| {
            format!(
                "`{}` (needed by `{}` in {} for: {})",
                tool.program,
                tool.provider_id,
                tool.package_root,
                tool.install_command.join(" ")
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let mut programs = missing
        .iter()
        .map(|tool| tool.program.clone())
        .collect::<Vec<_>>();
    programs.dedup();
    let mut error = Error::validation_invalid_argument(
        "dependency_tools",
        format!(
            "this controller is missing dependency tool(s) its gates need: {summary}"
        ),
        Some(dependency_workspace.display().to_string()),
        Some(vec![format!(
            "Install {} where the Homeboy controller runs gates (or put it on PATH), then start Cook again. No provider attempt was spent.",
            programs.join(", ")
        )]),
    );
    error.details["missing_dependency_tools"] = serde_json::to_value(&missing)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    Ok(Some(error))
}

/// A host package manager does not satisfy the version its package root
/// declares (#19826). The host can be fixed and the Cook retried, so this is a
/// retryable `workspace_setup` failure rather than a caller mistake.
fn dependency_tool_version_error(
    dependency_workspace: &std::path::Path,
    mismatched: &[homeboy_core::deps::MissingDependencyTool],
) -> Error {
    let summary = mismatched
        .iter()
        .filter_map(|tool| {
            let mismatch = tool.version_mismatch.as_ref()?;
            Some(format!(
                "{} (provider `{}` in {})",
                mismatch.message(&tool.program),
                tool.provider_id,
                tool.package_root
            ))
        })
        .collect::<Vec<_>>()
        .join("; ");
    let details = serde_json::json!({
        "field": "dependency_tools",
        "classification": "workspace_setup",
        "workspace": dependency_workspace.display().to_string(),
        "dependency_tool_version_mismatches": mismatched,
    });
    Error::new(
        homeboy_core::ErrorCode::DependencyStepFailed,
        format!("this controller's dependency tool version(s) do not match what the repository declares: {summary}"),
        details,
    )
    .with_retryable(true)
    .with_hint(
        "Install a compatible package-manager version where the Homeboy controller runs gates, then start Cook again. No provider attempt was spent.",
    )
}

/// The component recorded at admission, with the gate environment taking precedence.
pub(super) fn admitted_registration_id(options: &CookRequest) -> Option<String> {
    options
        .gates
        .gate_environment
        .component_id()
        .map(str::to_owned)
        .or_else(|| cook_repository_identity_component_id(&options.identity.initial_plan))
}

pub fn cook_repository_identity_component_id(plan: &AgentTaskPlan) -> Option<String> {
    admitted_component_id(plan.metadata.get("cook_repository_identity"))
}

/// The explicitly registered component identity recorded at Cook admission. Callers that
/// already have this identity must not re-resolve it from a worktree path.
pub fn admitted_component_id(identity: Option<&Value>) -> Option<String> {
    crate::agent_task_lifecycle::CookRepositoryComponent::from_admission(identity?)?
        .admitted_id()
        .map(str::to_string)
}

/// Cook selects repository-owned registration before project attachments.
pub fn cook_registered_component_by_id(
    component_id: &str,
) -> Result<Option<homeboy_core::component::Component>> {
    if let Some(component) =
        homeboy_core::component::inventory::registered_primary_by_id(component_id)?
    {
        return Ok(Some(component));
    }
    homeboy_core::component::registered_by_id(component_id)
}

/// Resolve a registered component inside a materialized Cook repository.
/// Preserve the caller's root spelling after verifying canonical containment.
pub(super) fn resolve_cook_component_workspace(
    component_id: &str,
    repository_root: &Path,
    component_cwd: Option<&str>,
) -> Result<PathBuf> {
    let Some(component) = cook_registered_component_by_id(component_id)? else {
        return Err(Error::validation_invalid_argument(
            "component workspace",
            format!("configured component `{component_id}` is no longer registered"),
            Some(component_id.to_string()),
            None,
        ));
    };
    let canonical_root = repository_root.canonicalize().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(repository_root.display().to_string()),
        )
    })?;
    // A component ID is not its owning repository name. Validate the owner by
    // remote, then project the component's relative path into that checkout.
    if let Some(expected_url) = component.remote_url.as_deref() {
        let remote = homeboy_core::git::resolve_default_remote(&canonical_root);
        let actual_url = homeboy_core::git::remote_url(&canonical_root, &remote);
        let expected = cook_remote_identity(expected_url);
        let actual = actual_url.as_deref().and_then(cook_remote_identity);
        if actual_url.as_deref() != Some(expected_url) && (expected.is_none() || actual != expected)
        {
            return Err(Error::validation_invalid_argument(
                "component workspace",
                format!(
                    "Cook component `{component_id}` owning repository `{expected_url}` does not match destination repository `{}`",
                    actual_url.as_deref().unwrap_or("<missing remote>")
                ),
                Some(repository_root.display().to_string()),
                None,
            ));
        }
    }
    let effective = match component_cwd {
        Some(component_cwd) => homeboy_core::resolve_contained_local_path(
            &canonical_root,
            component_cwd,
            "component_cwd",
        )?,
        None => homeboy_core::component::resolution::rebase_component_path_to_checkout(
            &component,
            &canonical_root,
        ),
    };
    if !effective.is_dir() {
        return Err(Error::validation_invalid_argument(
            "component workspace",
            format!(
                "resolved component `{component_id}` of owning repository `{}` is not present in materialized Cook workspace",
                component.remote_url.as_deref().unwrap_or(&component.local_path)
            ),
            Some(effective.display().to_string()),
            None,
        ));
    }
    let effective = effective.canonicalize().map_err(|error| {
        Error::internal_io(error.to_string(), Some(effective.display().to_string()))
    })?;
    let component_cwd = effective.strip_prefix(&canonical_root).map_err(|_| {
        Error::validation_invalid_argument(
            "component workspace",
            "resolved component workspace escapes the materialized repository root",
            Some(effective.display().to_string()),
            None,
        )
    })?;
    Ok(repository_root.join(component_cwd))
}

pub(super) fn cook_remote_identity(url: &str) -> Option<String> {
    let url = url.trim();
    let (host, path) = if let Some((_, rest)) = url.split_once("://") {
        let (authority, path) = rest.split_once('/')?;
        (authority.rsplit('@').next()?, path)
    } else {
        let (authority, path) = url.split_once(':')?;
        (authority.rsplit('@').next()?, path)
    };
    let path = path.trim_matches('/').trim_end_matches(".git");
    (!host.is_empty() && !path.is_empty()).then(|| {
        format!(
            "{}/{}",
            host.to_ascii_lowercase(),
            path.to_ascii_lowercase()
        )
    })
}

/// Record on every task the author and message its candidate commit is written
/// under: the identity configured in `destination` (the controller's checkout)
/// and a subject derived from the task, plus the remote-tracking ref of the
/// Cook's branch `head`, whose commits are the task's own. The request carries
/// both to the runner, so harvest there decides and writes the same.
pub fn record_cook_candidate_commit(
    plan: &mut AgentTaskPlan,
    destination: &Path,
    explicit_message: Option<&str>,
    head: Option<&str>,
) {
    let goal = plan.metadata["cook_goal"].as_str().map(str::to_string);
    // An unresolvable publication route is publication's to refuse; a Cook
    // that never publishes still runs.
    let own_remote_ref =
        crate::agent_task_finalization::own_remote_ref(&destination.to_string_lossy(), head)
            .ok()
            .flatten();
    for task in &mut plan.tasks {
        task.workspace.candidate_commit =
            Some(crate::agent_task::AgentTaskCandidateCommit::resolve(
                destination,
                explicit_message,
                goal.as_deref(),
                task.workspace.task_url.as_deref(),
            ));
        task.workspace.own_remote_ref.clone_from(&own_remote_ref);
    }
}

/// Bind component-relative execution and gate evidence through the same resolver
/// for CLI plans, fanout plans, and deferred materialization.
pub fn bind_materialized_cook_component_workspace(
    plan: &mut AgentTaskPlan,
    repository_root: &Path,
    selected_component_id: Option<&str>,
) -> Result<()> {
    if crate::caller_context::caller_workspace(&plan.metadata).is_none() {
        if let Some(repository) = plan.metadata["repo"].as_str().map(str::to_owned) {
            crate::caller_context::put_caller_workspace(
                &mut plan.metadata,
                serde_json::json!({
                    "repository": repository,
                    "working_directory": repository_root,
                }),
            );
        }
    }
    let Some(component_id) = selected_component_id
        .map(str::to_string)
        .or_else(|| cook_repository_identity_component_id(plan))
    else {
        return Ok(());
    };
    let effective = resolve_cook_component_workspace(
        &component_id,
        repository_root,
        plan.metadata
            .pointer("/cook_repository_identity/component_cwd")
            .and_then(Value::as_str),
    )?;
    let component_cwd = effective
        .strip_prefix(repository_root)
        .expect("resolved contained workspace");
    if component_cwd.as_os_str().is_empty() {
        return Ok(());
    }
    plan.metadata["gate_workspace"] = serde_json::json!({
        "requested_cwd": repository_root,
        "effective_cwd": effective,
        "component_cwd": component_cwd,
        "component_id": component_id,
    });
    for task in &mut plan.tasks {
        if !task.executor.config.is_object() {
            task.executor.config = serde_json::json!({});
        }
        task.executor.config["component_cwd"] = Value::String(component_cwd.display().to_string());
    }
    Ok(())
}

/// A deferred native lookup can prove absence only after Cook owns a durable
/// identity. It then creates and records the native worktree lifecycle.
fn provision_pending_cook_workspace(
    store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &mut CookRequest,
) -> Result<(
    homeboy_core::worktree_provider::WorktreeProvision,
    Option<String>,
)> {
    let intent = &options.identity.initial_plan.metadata["cook_provision"]["provision_intent"];
    let required = |field: &str| {
        intent.get(field).and_then(Value::as_str).filter(|value| !value.trim().is_empty()).ok_or_else(|| {
            Error::validation_missing_argument(vec![format!(
                "--{field} is required to create missing provider worktree `{}` after durable Cook admission",
                options.workspace.to_worktree
            )])
        })
    };
    let create_intent = homeboy_core::worktree_provider::WorktreeProvisionIntent {
        handle: options.workspace.to_worktree.clone(),
        repo: required("repo")?.to_string(),
        base: required("base")?.to_string(),
        head: required("head")?.to_string(),
        task_url: intent
            .get("task_url")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string),
    };
    let lifecycle = options
        .identity
        .initial_plan
        .metadata
        .pointer("/cook_provision/lifecycle_intent")
        .filter(|value| value.is_object())
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_provision.lifecycle_intent",
                "native Cook provisioning requires a durable lifecycle intent",
                Some(options.workspace.to_worktree.clone()),
                None,
            )
        })?;
    let purpose = lifecycle
        .get("purpose")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("agent_task_cook")
        .to_string();
    let cleanup_policy = match lifecycle.get("cleanup_policy").and_then(Value::as_str) {
        None | Some("remove_on_success") => {
            homeboy_core::worktree_provider::WorktreeCleanupPolicy::RemoveOnSuccess
        }
        Some("preserve_on_failure") => {
            homeboy_core::worktree_provider::WorktreeCleanupPolicy::PreserveOnFailure
        }
        Some(value) => {
            return Err(Error::validation_invalid_argument(
                "cook_provision.lifecycle_intent.cleanup_policy",
                "Cook provider lifecycle cleanup policy is invalid",
                Some(value.to_string()),
                None,
            ));
        }
    };
    // A fresh issue branch and its gates must use the same base snapshot.
    // Resolve it in the source repository before native creation can consult
    // a moving tracking ref, and persist it before mutating the destination.
    let mut upstream = None;
    let pinned_start = if plan_targets_issue(&options.identity.initial_plan)
        && !is_cook_pr_rework(&options.identity.initial_plan.metadata["cook_issue_resolution"])
    {
        let source = homeboy_core::worktree::create_source_checkout(&create_intent.repo)?;
        if workspace_has_origin_remote(&source) {
            upstream =
                pin_and_persist_cook_base_at(store, lifecycle_store, options, Some(&source))?;
            let pin = options.identity.initial_plan.pinned_workspace_base_sha();
            pin.map(|sha| {
                if upstream.is_none() {
                    upstream = Some(crate::agent_task_promotion::verify_declared_base_on_origin(
                        &source,
                        &create_intent.base,
                        sha,
                    )?);
                }
                verify_prepared_cook_base(&source, sha)
            })
            .transpose()?
        } else {
            None
        }
    } else {
        None
    };
    // Bind the pending lifecycle intent to its stable durable run before the
    // native mutation so continuation observes the same ownership.
    options.identity.initial_plan.metadata["cook_provision"]["lifecycle_intent"] = serde_json::json!({
        "purpose": purpose,
        "owner_run_ref": options.identity.initial_run_id,
        "cleanup_policy": match cleanup_policy {
            homeboy_core::worktree_provider::WorktreeCleanupPolicy::RemoveOnSuccess => "remove_on_success",
            homeboy_core::worktree_provider::WorktreeCleanupPolicy::PreserveOnFailure => "preserve_on_failure",
        },
    });
    agent_task_lifecycle::persist_controller_plan_in_store(
        lifecycle_store,
        &options.identity.initial_run_id,
        &options.identity.initial_plan,
    )?;
    let provision = homeboy_core::worktree_provider::ensure_worktree_provision_with_start(
        &create_intent,
        &homeboy_core::worktree_provider::WorktreeProvisionLifecycle {
            purpose,
            owner_run_ref: options.identity.initial_run_id.clone(),
            cleanup_policy,
        },
        pinned_start.as_deref(),
    )?;
    crate::agent_task_promotion::destination::record(
        Path::new(&provision.destination.ownership.path),
        &options.identity.cook_id,
    )?;
    Ok((provision, upstream))
}

pub(super) fn validate_pending_cook_repository_identity(
    _plan: &AgentTaskPlan,
    _target: &Path,
) -> Result<()> {
    // Native provisioning already binds the component and branch in its durable record.
    Ok(())
}

pub(super) struct TrackedPromotionContinuation {
    path: PathBuf,
    branch: String,
    candidate: crate::agent_task_promotion::AgentTaskPromotionCandidate,
}

/// A gate-failed promotion may be committed by Cook's recovery path before its
/// final push. Accept only one direct child of the recorded pre-promotion HEAD
/// whose tree is the recorded promoted candidate; this proves the commit did
/// not add unrelated work.
pub(super) fn cook_owned_unpushed_destination(
    continuation: &TrackedPromotionContinuation,
) -> Result<bool> {
    let crate::agent_task_promotion::AgentTaskPromotionCandidate::Git { fingerprint } =
        &continuation.candidate
    else {
        return Ok(false);
    };
    let path = &continuation.path;
    let clean = homeboy_core::git::run_git(
        path,
        &["status", "--porcelain=v1", "--untracked-files=all"],
        "verify Cook-owned committed candidate cleanliness",
    )?
    .trim()
    .is_empty();
    if !clean {
        return Ok(false);
    }
    let head = homeboy_core::git::run_git(
        path,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        "resolve Cook-owned committed candidate HEAD",
    )?
    .trim()
    .to_string();
    if head == fingerprint.head {
        return Ok(false);
    }
    let parents = homeboy_core::git::run_git(
        path,
        &["rev-list", "--parents", "-n", "1", "HEAD"],
        "resolve Cook-owned committed candidate parents",
    )?
    .split_whitespace()
    .map(str::to_string)
    .collect::<Vec<_>>();
    if parents.len() != 2 {
        let mut error = Error::validation_invalid_argument(
            "to_worktree",
            "clean unpushed checkout is not a single-parent Cook-owned promoted candidate",
            Some(path.display().to_string()),
            None,
        );
        error.details["workspace"] = serde_json::json!({
            "classification": "workspace.cook_owned_unpushed_commit_mismatch",
            "reason": "merge_commit",
            "owning_layer": "cook",
            "path": path,
            "parents": parents,
        });
        return Err(error);
    }
    let parent = &parents[1];
    let tree = homeboy_core::git::run_git(
        path,
        &["rev-parse", "--verify", "HEAD^{tree}"],
        "resolve Cook-owned committed candidate tree",
    )?
    .trim()
    .to_string();
    if parent != &fingerprint.head || tree != fingerprint.tree {
        let mut error = Error::validation_invalid_argument(
            "to_worktree",
            "clean unpushed checkout is not the exact one-commit Cook-owned promoted candidate",
            Some(path.display().to_string()),
            None,
        );
        error.details["workspace"] = serde_json::json!({
            "classification": "workspace.cook_owned_unpushed_commit_mismatch",
            "reason": if parent != &fingerprint.head { "divergent_ancestry" } else { "unrelated_unpushed_commit" },
            "owning_layer": "cook",
            "path": path,
            "expected_parent": fingerprint.head,
            "actual_parent": parent,
            "expected_tree": fingerprint.tree,
            "actual_tree": tree,
        });
        return Err(error);
    }
    Ok(true)
}

/// A dirty destination is reusable only for the exact post-apply candidate
/// checkpoint owned by this Cook attempt. Core verifies the supplied baseline
/// during provider resolution; Cook binds it to this attempt's target identity.
pub(super) fn tracked_promotion_continuation_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &CookRequest,
) -> Result<Option<TrackedPromotionContinuation>> {
    if !lifecycle_store.record_exists(&options.identity.initial_run_id)? {
        return Ok(None);
    }
    if lifecycle_store
        .read_record(&options.identity.initial_run_id)?
        .superseded_by_run_id()
        .is_some()
    {
        return Err(Error::validation_invalid_argument(
            "run_id", "This candidate was superseded by a newer Cook; use its preserved Git stash instead of resuming",
            Some(options.identity.initial_run_id.clone()), None,
        ));
    }
    if lifecycle_store
        .read_record(&options.identity.initial_run_id)?
        .cook_delivery()
        .delivery()
        .is_some_and(|delivery| delivery.has_publication_receipt())
    {
        return Ok(None);
    }
    let Some(promotion) = persisted_promotion_for_attempt_in_store(
        lifecycle_store,
        &options.identity.initial_run_id,
    )?
    else {
        return Ok(None);
    };
    let has_post_apply_checkpoint = ["/post_apply", "/resumed_post_apply_promotion"]
        .into_iter()
        .any(|pointer| promotion.provenance.pointer(pointer) == Some(&Value::Bool(true)));
    let normal_continuation = matches!(
        promotion.status,
        AgentTaskPromotionStatus::VerificationPending | AgentTaskPromotionStatus::Applied
    ) && has_post_apply_checkpoint;
    // A gate-failed candidate remains eligible only when its immutable recipe,
    // indexed attempt, and run record all identify this Cook. This survives a
    // failed controller process without treating caller-controlled route or
    // plan metadata as authorization for dirty-worktree reuse.
    let route_authorized_gate_failure = promotion.status.gate_failed()
        && has_post_apply_checkpoint
        && cook_owns_attempt_in_store(lifecycle_store, options)?;
    if !(normal_continuation || route_authorized_gate_failure) {
        return Ok(None);
    }
    if promotion.to_worktree != options.workspace.to_worktree
        || promotion.target.worktree != options.workspace.to_worktree
    {
        return Err(Error::validation_invalid_argument(
            "to_worktree",
            "Cook continuation destination does not match its tracked post-apply promotion",
            Some(options.workspace.to_worktree.clone()),
            None,
        ));
    }
    let path = promotion.target.path.as_deref().ok_or_else(|| {
        Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.target.path",
            "Cook continuation requires the tracked post-apply promotion destination path",
            Some(options.identity.initial_run_id.clone()),
            None,
        )
    })?;
    let branch = promotion
        .target
        .branch
        .filter(|branch| !branch.is_empty())
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_delivery.artifacts.promotion.target.branch",
                "Cook continuation requires the tracked post-apply promotion destination branch",
                Some(options.identity.initial_run_id.clone()),
                None,
            )
        })?;
    let candidate = promotion
        .provenance
        .get("candidate")
        .cloned()
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_delivery.artifacts.promotion.provenance.candidate",
                "Cook continuation requires the tracked post-apply candidate fingerprint",
                Some(options.identity.initial_run_id.clone()),
                None,
            )
        })?;
    let candidate = serde_json::from_value(candidate).map_err(|_| {
        Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.provenance.candidate",
            "Cook continuation tracked candidate fingerprint is invalid",
            Some(options.identity.initial_run_id.clone()),
            None,
        )
    })?;
    Ok(Some(TrackedPromotionContinuation {
        path: PathBuf::from(path),
        branch,
        candidate,
    }))
}

pub(super) fn cook_owns_attempt_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &CookRequest,
) -> Result<bool> {
    let recipe_store = CookRecipeStore::for_lifecycle_store(lifecycle_store);
    let recipe = match recipe_store.load_recipe(&options.identity.cook_id) {
        Ok(recipe) => recipe,
        Err(_) => return Ok(false),
    };
    let Some(attempt) = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == options.identity.initial_run_id)
    else {
        return Ok(false);
    };
    let recipe_tasks = attempt
        .plan
        .tasks
        .iter()
        .map(|task| task.workspace.task_url.as_deref())
        .collect::<Vec<_>>();
    let option_tasks = options
        .identity
        .initial_plan
        .tasks
        .iter()
        .map(|task| task.workspace.task_url.as_deref())
        .collect::<Vec<_>>();
    if recipe_tasks != option_tasks
        || recipe
            .finalization
            .get("to_worktree")
            .and_then(Value::as_str)
            != Some(options.workspace.to_worktree.as_str())
    {
        return Ok(false);
    }
    let record = lifecycle_store.read_record(&options.identity.initial_run_id)?;
    Ok(record.cook_id() == Some(options.identity.cook_id.as_str())
        && record.cook_attempt() == Some(attempt.attempt))
}

pub(super) fn authenticate_tracked_promotion_continuation(
    target: &std::path::Path,
    continuation: &TrackedPromotionContinuation,
) -> Result<()> {
    let expected_path = std::fs::canonicalize(&continuation.path).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(continuation.path.display().to_string()),
        )
    })?;
    if target != expected_path {
        return Err(Error::validation_invalid_argument(
            "to_worktree",
            "Cook continuation destination path differs from its tracked post-apply promotion",
            Some(target.display().to_string()),
            None,
        ));
    }
    let branch = homeboy_core::git::current_branch(target).ok_or_else(|| {
        Error::validation_invalid_argument(
            "to_worktree",
            "Cook continuation destination has no branch",
            Some(target.display().to_string()),
            None,
        )
    })?;
    if branch != continuation.branch {
        return Err(Error::validation_invalid_argument(
            "to_worktree",
            "Cook continuation destination branch differs from its tracked post-apply promotion",
            Some(target.display().to_string()),
            None,
        ));
    }
    let actual =
        crate::agent_task_promotion::candidate_fingerprint(target.to_string_lossy().as_ref())?;
    if actual != continuation.candidate && !cook_owned_unpushed_destination(continuation)? {
        return Err(Error::validation_invalid_argument(
            "to_worktree",
            "Cook continuation destination differs from its exact tracked post-apply candidate",
            Some(target.display().to_string()),
            None,
        ));
    }
    Ok(())
}

/// A baseline is immutable provider evidence. Continue provider and controller
/// work from the active task-worktree named by the recipe, never from that
/// temporary baseline path.
pub(super) fn rebind_baseline_continuation_workspace(
    options: &mut CookRequest,
    continuation_plan: &AgentTaskPlan,
) -> Result<()> {
    if let (Some(root), Some(handle)) = (
        continuation_plan.metadata["cook_provision"]["published_workspace"]["root"].as_str(),
        continuation_plan.metadata["cook_provision"]["published_workspace"]["handle"].as_str(),
    ) {
        options.workspace.source_worktree_path = Some(root.into());
        options.workspace.to_worktree = handle.to_string();
        return Ok(());
    }
    let baseline_bound_continuation = continuation_plan.tasks.first().is_some_and(|task| {
        task.inputs
            .pointer("/cook_loop/artifact_provenance/source_run_id")
            .is_some()
            || task.initial_candidate_baseline().is_some()
    });
    if !baseline_bound_continuation {
        if continuation_plan
            .metadata
            .pointer("/cook_provision/action")
            .and_then(Value::as_str)
            == Some("existing")
        {
            if let Some(root) = continuation_plan
                .tasks
                .first()
                .and_then(|task| task.workspace.root.as_deref())
            {
                options.workspace.source_worktree_path = Some(root.into());
            }
        }
        return Ok(());
    }
    if std::path::Path::new(&options.workspace.to_worktree).is_dir() {
        options.workspace.source_worktree_path = Some(options.workspace.to_worktree.clone().into());
    } else if let Some(worktree) =
        homeboy_core::worktree_provider::resolve_native_worktree_mutation_target(
            &options.workspace.to_worktree,
        )?
    {
        options.workspace.source_worktree_path = Some(worktree.path);
    }
    Ok(())
}

/// Canonicalize independently owned workspace paths without turning a candidate
/// source checkout into the destination selected for provider execution.
pub(super) fn canonicalize_cook_provider_workspace(options: &mut CookRequest) -> Result<()> {
    if canonicalize_native_cook_workspace(options)? {
        return Ok(());
    }
    if let Some(source) = options.workspace.source_worktree_path.as_deref() {
        options.workspace.source_worktree_path =
            Some(std::fs::canonicalize(source).map_err(|error| {
                Error::internal_io(error.to_string(), Some(source.display().to_string()))
            })?);
    }
    if Path::new(&options.workspace.to_worktree).is_dir() {
        let target = std::fs::canonicalize(&options.workspace.to_worktree).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(options.workspace.to_worktree.clone()),
            )
        })?;
        options.workspace.to_worktree = target.display().to_string();
    }
    Ok(())
}

pub(super) fn canonicalize_native_cook_workspace(options: &mut CookRequest) -> Result<bool> {
    let path = options
        .workspace
        .source_worktree_path
        .as_deref()
        .or_else(|| {
            std::path::Path::new(&options.workspace.to_worktree)
                .is_dir()
                .then_some(std::path::Path::new(&options.workspace.to_worktree))
        });
    let Some(path) = path else {
        return Ok(false);
    };
    if let Some(target) =
        homeboy_core::worktree_provider::resolve_native_worktree_mutation_target_by_path(path)?
    {
        if !std::path::Path::new(&options.workspace.to_worktree).is_dir()
            && options.workspace.to_worktree != target.handle
        {
            return Err(Error::validation_invalid_argument(
                "to_worktree",
                "Cook source path and native worktree handle identify different worktrees",
                Some(options.workspace.to_worktree.clone()),
                None,
            ));
        }
        options.workspace.to_worktree = target.handle;
        options.workspace.source_worktree_path = Some(target.path);
        return Ok(true);
    }
    Ok(false)
}
