//! Cook orchestration spine, moved whole without reordering.

use super::cook::*;
use super::cook_pre_execution::{cook_stop_reason, refusal_message};
use homeboy_core::cook_status::GateVerdict;

/// What Cook admission hands the attempt loop: the effective request and
/// recipe, plus the guards that must stay held until the Cook returns.
struct CookSpineAdmission {
    options: CookRequest,
    recipe: super::cook_recipe::AgentTaskCookRecipe,
    verification_pending_continuation: bool,
    notify_component: Option<String>,
    admission_identities: Option<Box<dyn std::any::Any>>,
    _materialization_capacity: Option<homeboy_core::capacity::CapacityReservation>,
    _runtime_generation: homeboy_core::runtime_promotion::RuntimeGenerationPinGuard,
}

/// The request and recipe a Cook admission resolved and materialized as its
/// first durable lifecycle attempt.
struct ResolvedCookAdmission {
    options: CookRequest,
    recipe: super::cook_recipe::AgentTaskCookRecipe,
    existing_recipe: bool,
    materialized_by_invocation: bool,
    persisted_finalization: bool,
    verification_pending_continuation: bool,
}

/// Validates a Cook request, resolves it against any persisted recipe, and
/// completes the recipe/lifecycle materialization saga. Runs in its own stack
/// frame, so its temporaries are released before workspace and preflight work.
fn resolve_cook_admission(
    store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    mut options: CookRequest,
    replay_keeps_recorded_transport: bool,
) -> Result<Box<ResolvedCookAdmission>> {
    // The local detached launcher persists this fence before spawn. Recheck it
    // at each durable/external boundary so a dead launcher cannot revive work.
    lifecycle_store.require_detached_cook_handoff_fence_open(&options.identity.cook_id)?;
    // Validate new Cooks before provider discovery, workspace staging, recipe
    // persistence, or a detached handoff can spend provider work. Historical
    // immutable recipes retain their persisted behavior and receive actionable
    // exhaustion guidance if their legacy budget reaches remediation.
    if !store.recipe_exists(&options.identity.cook_id) {
        validate_effective_cook_budget(
            options.retry_policy.max_attempts,
            &options.identity.initial_plan.options.execution_budget,
        )?;
    }
    if options.gates.verify_ci && options.finalization.no_finalize {
        return Err(Error::validation_invalid_argument(
            "verify_ci",
            "CI-deferred verification requires PR publication",
            None,
            None,
        ));
    }
    if !options.gates.gate_environment.data_inputs.is_empty() {
        crate::agent_task_gate::data_inputs::admit(
            &mut options.gates.gate_environment,
            &crate::agent_task_gate::data_inputs::store_root()?,
        )?;
    }
    project_controller_owned_gate_contract(&mut options);
    project_initial_finalizing_review_form_contract(&mut options)?;
    project_attempt_prompt_template(&mut options);
    validate_reviewer_visible_gates(
        options
            .gates
            .verify
            .iter()
            .map(|program| ("--verify", program.as_str())),
        Some(&options.identity.cook_id),
    )?;
    // A configured provider is controller authority. Resolve it before an
    // external runner can spend a provider attempt; explicit transports are
    // caller-owned overrides and retain their existing behavior.
    let verification_pending_continuation = lifecycle_store
        .read_record(&options.identity.initial_run_id)
        .ok()
        .is_some_and(|record| {
            super::CookDelivery::from_run_metadata(&record.metadata)
                .is_some_and(|delivery| delivery.awaits_verification())
        });
    let persisted_finalization = lifecycle_store
        .read_record(&options.identity.initial_run_id)
        .ok()
        .is_some_and(|record| {
            super::CookDelivery::from_run_metadata(&record.metadata)
                .is_some_and(|delivery| delivery.has_publication_receipt())
        });
    // The durable reconstruction boundary must exist before an external provider
    // can accept the first attempt.
    let adopted_model = if persisted_finalization || verification_pending_continuation {
        None
    } else {
        lifecycle_store
            .read_record(&options.identity.initial_run_id)
            .ok()
            .map(|record| adopted_attempt_is_ready_for_cook_continuation(lifecycle_store, &record))
            .transpose()?
            .flatten()
    };
    // A form-only continuation has already appended and persisted its exact
    // attempt. Re-persisting it as a fresh initial recipe would falsely look
    // like an unsafe post-gate correction because the durable lineage now has
    // more attempts than the caller's one-attempt input.
    let mut admission_key = None;
    if !store.recipe_exists(&options.identity.cook_id) {
        lifecycle_store.require_detached_cook_handoff_fence_open(&options.identity.cook_id)?;
        // Held until this admission is durable, so concurrent submitters with
        // one key admit exactly one Cook (#18450).
        if let Some(key) =
            options.identity.initial_plan.metadata[super::COOK_ADMISSION_KEY_METADATA].as_str()
        {
            admission_key = Some(super::cook_admission_key::acquire(
                store,
                lifecycle_store,
                key,
                &options.identity.cook_id,
            )?);
        }
    }
    let recipe_materialization = match store.load_recipe(&options.identity.cook_id) {
        Ok(recipe)
            if recipe
                .attempts
                .iter()
                .any(|attempt| attempt.run_id == options.identity.initial_run_id) =>
        {
            InitialRecipeMaterialization::reused(recipe)
        }
        Ok(_) | Err(_) => store.persist_initial_recipe_with_outcome(&options)?,
    };
    let existing_recipe = !recipe_materialization.created;
    let recipe = recipe_materialization.recipe;
    // A recipe can survive an interruption before its first lifecycle record.
    // Resume from the validated durable inputs so ambient transport state cannot
    // turn replay into a conflicting new cook.
    let requested_run_id = options.identity.initial_run_id.clone();
    let requested_record = lifecycle_store.read_record(&requested_run_id).ok();
    let local_placement_override = options.provider_transport.attempt_dispatcher.is_none()
        && requested_record
            .as_ref()
            .is_some_and(|record| transport_admission_reset_available(Some(record)));
    let mut options = if existing_recipe {
        let adoption = adopted_model.is_some() || replay_keeps_recorded_transport;
        let mut reconstructed =
            if recipe.preacceptance_fallback.is_some() || (local_placement_override && !adoption) {
                super::reconstruct_options_without_dispatcher(&recipe)?
            } else {
                super::reconstruct_options_with_dispatcher(
                    &recipe,
                    options.provider_transport.attempt_dispatcher,
                )?
            };
        if let Some(attempt) = recipe
            .attempts
            .iter()
            .find(|attempt| attempt.run_id == requested_run_id)
        {
            reconstructed.identity.initial_run_id = attempt.run_id.clone();
            reconstructed.identity.initial_plan = attempt.plan.clone();
            if lifecycle_store.record_exists(&attempt.run_id)? {
                // The recipe freezes the task-worktree handle, while the
                // durable run plan freezes the baseline-bound continuation.
                // Resolve the former back to its active path: the baseline is
                // execution evidence, not a task-worktree identity.
                let continuation_plan = lifecycle_store.read_controller_plan(&attempt.run_id)?;
                rebind_baseline_continuation_workspace(&mut reconstructed, &continuation_plan)?;
                reconstructed.identity.initial_plan = continuation_plan;
                // Recipe-first correction can survive an interruption before
                // the derived controller plan is rewritten.
                if attempt.plan.metadata["cook_base_resolution"]["source"] == "remote_head"
                    && reconstructed.identity.initial_plan.metadata["cook_base_resolution"]
                        ["source"]
                        == "compatibility_fallback"
                {
                    reconstructed.identity.initial_plan.metadata["cook_base_resolution"] =
                        attempt.plan.metadata["cook_base_resolution"].clone();
                    lifecycle_store.write_controller_plan(
                        &attempt.run_id,
                        &reconstructed.identity.initial_plan,
                    )?;
                }
            }
        }
        reconstructed
    } else {
        // The fresh request is the first attempt's live policy; it must gate
        // where its persisted recipe says, not only after a reconstruction.
        let mut options = options;
        options.gates = super::cook_recipe::admitted_gate_policy(&options)?;
        options
    };
    if existing_recipe {
        recover_compatibility_cook_base(store, lifecycle_store, &mut options)?;
    }
    // Recipe persistence and lifecycle materialization are a recoverable saga.
    // Complete it before any capacity, workspace, or provider-facing work so a
    // controller interruption leaves a status-addressable, resumable attempt.
    let materialized_by_invocation = materialize_initial_cook_attempt_with_stores_outcome(
        store,
        lifecycle_store,
        &options,
        recipe_materialization.created,
    )
    .map_err(|mut error| {
        if !error.details.is_object() {
            error.details = serde_json::json!({});
        }
        error.details["cook_admission_run_id"] =
            Value::String(options.identity.initial_run_id.clone());
        error
    })?;
    // Admission completed the recipe/lifecycle saga. Verify the exact record
    // before publishing it, then make the handle visible before any local
    // workspace, base, or capacity work can block the foreground client.
    let materialized_run = lifecycle_store.read_record(&options.identity.initial_run_id)?;
    if materialized_run.run_id != options.identity.initial_run_id {
        return Err(Error::internal_unexpected(
            "materialized Cook lifecycle record does not match its initial run id",
        ));
    }
    if let Some(admission_key) = admission_key {
        admission_key.claim(&options.identity.cook_id)?;
    }
    Ok(Box::new(ResolvedCookAdmission {
        options,
        recipe,
        existing_recipe,
        materialized_by_invocation,
        persisted_finalization,
        verification_pending_continuation,
    }))
}

/// Admits a resolved Cook up to its first attempt: workspace and base
/// capture, capacity, and preflights.
/// `Break` carries a report that ends the Cook before any attempt runs.
fn admit_cook_spine(
    store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    resolved: Box<ResolvedCookAdmission>,
    durable_observer: Option<&CookProgressObserver<'_>>,
) -> Result<ControlFlow<AgentTaskRunResult<AgentTaskCookReport>, CookSpineAdmission>> {
    let stores = CookStores {
        recipe: store,
        lifecycle: lifecycle_store,
    };
    let ResolvedCookAdmission {
        mut options,
        mut recipe,
        existing_recipe,
        materialized_by_invocation,
        persisted_finalization,
        verification_pending_continuation,
    } = *resolved;
    report_cook_progress(
        lifecycle_store,
        durable_observer,
        &options.identity.cook_id,
        &options.identity.initial_run_id,
        "durable_identity",
        1,
        None,
    )?;
    let notify_component = cook_component(&options);
    crate::agent_task_notify::cook_started(
        lifecycle_store,
        &options.identity.cook_id,
        &options.identity.initial_run_id,
        &options.finalization.title,
        notify_component.as_deref(),
        &options.finalization.base,
        options.retry_policy.max_attempts,
        &options
            .identity
            .initial_plan
            .tasks
            .first()
            .map(|task| task.executor.backend.clone())
            .unwrap_or_default(),
    );
    if !verification_pending_continuation
        && !persisted_finalization
        && cook_attempt_needs_execution_with_store(
            lifecycle_store,
            &options.identity.initial_run_id,
        )
    {
        super::cook_task_pr::recheck_cook_task_pr(&options.identity.initial_plan)?;
        if super::cook_preacceptance::resolve_before_provisioning(
            store,
            lifecycle_store,
            &mut recipe,
            &mut options,
            durable_observer,
            homeboy_core::substrate_wait::SUBSTRATE_WAIT_DEADLINE,
        )?
        .is_break()
        {
            return Ok(ControlFlow::Break(queued_for_runner_capacity(
                stores, &options,
            )));
        }
    }
    // Canonicalization and native-worktree discovery can block on provider
    // runtime state. The recipe and lifecycle attempt above must therefore own
    // their result before either check begins.
    let startup_cook_id = options.identity.cook_id.clone();
    let startup_run_id = options.identity.initial_run_id.clone();
    run_cook_startup_phase(
        lifecycle_store,
        durable_observer,
        &startup_cook_id,
        &startup_run_id,
        "workspace_provider_canonicalization",
        || canonicalize_cook_provider_workspace(&mut options),
    )
    .map_err(|mut error| {
        error.details["cook_materialized_by_invocation"] = materialized_by_invocation.into();
        error
    })?;
    if !existing_recipe
        && !persisted_finalization
        && !verification_pending_continuation
        && !cook_workspace_lookup_pending(&options.identity.initial_plan)
        && options.provider_transport.attempt_dispatcher.is_none()
        && options.workspace.source_worktree_path.is_none()
        && options.provider_transport.provider_invocation.is_none()
    {
        run_cook_startup_phase(
            lifecycle_store,
            durable_observer,
            &options.identity.cook_id,
            &options.identity.initial_run_id,
            "workspace_provider_preflight",
            || preflight_initial_cook_workspace_provider(&options),
        )
        .map_err(|mut error| {
            error.details["cook_materialized_by_invocation"] = materialized_by_invocation.into();
            error
        })?;
    }
    // The destination marker and its owner's driver lock are authoritative,
    // including for existing and explicit workspace paths. Yield before dispatch.
    if !persisted_finalization
        && !verification_pending_continuation
        && cook_attempt_needs_execution_with_store(
            lifecycle_store,
            &options.identity.initial_run_id,
        )
        && !cook_workspace_lookup_pending(&options.identity.initial_plan)
        && !cook_has_provider_execution_in_store(lifecycle_store, &options.identity.cook_id)?
    {
        if let Some(report) = supersede_by_live_destination_owner(stores, &options)? {
            return Ok(ControlFlow::Break(report));
        }
    }
    // A re-cook of the same issue derives the same native worktree, which can
    // still hold the previous failed Cook's uncommitted candidate. Preserve it
    // under a recoverable ref and start from a clean base, before any
    // workspace validation, adoption, or Lab snapshot observes it (#15775).
    if !persisted_finalization
        && !verification_pending_continuation
        && cook_attempt_needs_execution_with_store(
            lifecycle_store,
            &options.identity.initial_run_id,
        )
        && !cook_workspace_lookup_pending(&options.identity.initial_plan)
        && !cook_has_provider_execution_in_store(lifecycle_store, &options.identity.cook_id)?
        && matches!(
            tracked_promotion_continuation_in_store(lifecycle_store, &options),
            Ok(None)
        )
        // Only a destination owned by a different, terminal, unsuccessful run
        // enters the phase; every other Cook keeps its startup sequence.
        && matches!(
            super::cook_prior_candidate::prior_failed_attempt_owner(lifecycle_store, &options),
            Ok(Some(_))
        )
    {
        run_cook_startup_phase(
            lifecycle_store,
            durable_observer,
            &options.identity.cook_id,
            &options.identity.initial_run_id,
            "prior_attempt_candidate_preservation",
            || {
                super::cook_prior_candidate::preserve_prior_attempt_candidate(
                    lifecycle_store,
                    &options,
                )
            },
        )
        .map_err(|mut error| {
            error.details["cook_materialized_by_invocation"] = materialized_by_invocation.into();
            error
        })?;
    }
    // Identity checks are read-only and precede remote access. State repair
    // itself runs only after base capture, in destination convergence below.
    if cook_attempt_needs_execution_with_store(lifecycle_store, &options.identity.initial_run_id)
        && !cook_workspace_lookup_pending(&options.identity.initial_plan)
    {
        if let Some(source) = options.workspace.source_worktree_path.as_deref() {
            homeboy_core::worktree_provider::require_linked_worktree_mutation_path(
                source,
                &options.workspace.to_worktree,
            )?;
        }
    }
    // Lab preacceptance can wait for capacity. Refresh the task state before
    // reading destination refs that may have disappeared during that wait.
    if !persisted_finalization
        && !verification_pending_continuation
        && cook_attempt_needs_execution_with_store(
            lifecycle_store,
            &options.identity.initial_run_id,
        )
        && lifecycle_store
            .read_record(&options.identity.initial_run_id)?
            .lab_preacceptance()
            .is_some()
    {
        super::cook_task_pr::recheck_cook_task_pr(&options.identity.initial_plan)?;
    }
    // Base resolution reaches origin. Keep its transport failure behind the
    // recipe/run saga so retry and replay have durable zero-provider evidence.
    let cook_id = options.identity.cook_id.clone();
    let run_id = options.identity.initial_run_id.clone();
    // Even a runner-owned workspace can wait on this Cook's shared capture
    // lock, so keep the durable attempt live regardless of whether the
    // controller has a local path to pin.
    let base_capture = run_cook_startup_phase(
        lifecycle_store,
        durable_observer,
        &cook_id,
        &run_id,
        "workspace_base_capture",
        || pin_and_persist_initial_cook_workspace_base(store, lifecycle_store, &mut options),
    );
    base_capture.map_err(|error| {
        let mut error = error;
        error.details["cook_materialized_by_invocation"] = Value::Bool(true);
        error
    })?;
    // A persisted recipe can replace the just-validated inputs. Re-check its
    // workspace and candidate topology before it reaches transport preparation
    // or a resumed attempt.
    // A detached transport may own workspace materialization on the runner.
    // Its initial handoff has no controller-local source path to validate yet;
    // requiring one here turns an accepted detached retry into a local failure.
    if cook_attempt_needs_execution_with_store(lifecycle_store, &options.identity.initial_run_id)
        && !cook_workspace_lookup_pending(&options.identity.initial_plan)
        && lifecycle_store
            .read_record_bounded(&run_id)?
            .delivery_repair_base()
            .is_none()
        && (options.provider_transport.attempt_dispatcher.is_none()
            || options.workspace.source_worktree_path.is_some())
    {
        let workspace_base = run_cook_startup_phase(
            lifecycle_store,
            durable_observer,
            &options.identity.cook_id,
            &options.identity.initial_run_id,
            "workspace_base_convergence",
            || {
                validate_cook_workspace_with_adopted_candidate(
                    lifecycle_store,
                    &options,
                    verification_pending_continuation
                        || (options.workspace.source_worktree_path.is_some()
                            && !cook_uses_explicit_cwd_workspace(&options)),
                )
            },
        )
        .map_err(|mut error| {
            error.details["cook_materialized_by_invocation"] = materialized_by_invocation.into();
            error
        })?;
        if let Some(workspace_base) = workspace_base {
            match workspace_base {
                CookWorkspaceBaseValidation::Snapshot(snapshot) => {
                    lifecycle_store.record_metadata_value(
                        &options.identity.initial_run_id,
                        "cook_workspace_base_snapshot",
                        snapshot,
                    )?;
                }
                CookWorkspaceBaseValidation::Convergence(evidence) => {
                    record_cook_workspace_base_convergence(
                        lifecycle_store,
                        &options.identity.initial_run_id,
                        evidence,
                    )?;
                }
            }
        }
    }
    validate_cook_candidate_group(&options.identity.initial_plan)?;
    // Surface disk pressure in orchestration terms BEFORE the byte reserve:
    // an advisory below the reserve is recorded on the run, and an exhausted
    // filesystem refuses admission here with measured, attributed evidence
    // rather than leaving an unrelated build to fail opaque on the reserve.
    let disk_pressure = run_cook_startup_phase(
        lifecycle_store,
        durable_observer,
        &options.identity.cook_id,
        &options.identity.initial_run_id,
        "workspace_disk_pressure",
        || preflight_cook_materialization_capacity(lifecycle_store),
    )?;
    if !disk_pressure.is_exhausted() {
        record_cook_disk_pressure_advisory(
            lifecycle_store,
            &options.identity.initial_run_id,
            &disk_pressure,
        )?;
    } else if let Some(error) = disk_pressure.error() {
        let mut error = error;
        error.details["cook_disk_pressure_preflight"] = serde_json::json!({
            "subject": disk_pressure.subject,
            "path": disk_pressure.path,
            "reclaim_actions": [
                "homeboy worktree reclaim --apply",
                "homeboy cleanup --apply",
            ],
        });
        return Err(error);
    }
    // Reserve the source tree's projected copy before the scheduler creates its
    // controller scratch lease or detached workspace. This includes dependency
    // trees (for example node_modules and vendor), whose inode demand can be
    // decisive even when their byte footprint is small.
    let _materialization_capacity = cook_startup_workspace(&options)
        .map(|workspace| {
            run_cook_startup_phase(
                lifecycle_store,
                durable_observer,
                &options.identity.cook_id,
                &options.identity.initial_run_id,
                "workspace_capacity_reservation",
                || reserve_cook_materialization_capacity(lifecycle_store, workspace),
            )
        })
        .transpose()?;
    lifecycle_store.require_detached_cook_handoff_fence_open(&options.identity.cook_id)?;
    let Some(_runtime_generation) = super::execution_step::pin_execution_generation_or_defer(
        lifecycle_store,
        &options.identity.initial_run_id,
    )?
    else {
        return Ok(ControlFlow::Break(stores.report(CookReportInput {
            cook_id: options.identity.cook_id.clone(),
            status: CookStatus::Queued,
            disposition: CookDisposition::InFlight,
            attempts: Vec::new(),
            finalization: None,
            stop_reason: Some("queued before provisioning behind runtime promotion".into()),
            exit_code: 75,
            invocation_latest_run_id: Some(&options.identity.initial_run_id),
        })));
    };
    if !persisted_finalization && !verification_pending_continuation {
        let run_id = &options.identity.initial_run_id;
        if let Ok(record) = lifecycle_store.read_record(run_id) {
            let evidence = &record.metadata["cook_gate_baseline"];
            if let Some(reason) = evidence.as_array().into_iter().flatten().find_map(|gate| {
                super::cook_baseline::baseline_red_reason(
                    gate,
                    gate["base_sha"].as_str()?,
                    options.gates.baseline_policy,
                )
            }) {
                return Ok(ControlFlow::Break(stop_on_red_base(
                    &stores,
                    &options,
                    run_id,
                    Vec::new(),
                    evidence,
                    reason,
                )?));
            }
        }
    }
    let baseline_pending = !persisted_finalization
        && !verification_pending_continuation
        && cook_attempt_needs_execution_with_store(
            lifecycle_store,
            &options.identity.initial_run_id,
        )
        && super::cook_baseline::has_base_gates(&options.gates);
    let mut baseline_checked = false;
    if baseline_pending {
        let source = cook_baseline_startup_source(&options)?;
        let base = cook_gate_base_sha(&options).or_else(|| {
            // Without origin, native creation starts from the declared base.
            let source = source.as_deref()?;
            homeboy_core::git::output_optional(
                source,
                &[
                    "rev-parse",
                    "--verify",
                    &format!("{}^{{commit}}", options.finalization.base),
                ],
            )
            .map(|sha| sha.trim().to_owned())
        });
        if let (Some(source), Some(base)) = (source, base) {
            if let Some(report) =
                check_cook_baseline(&stores, &options, &source, &base, durable_observer)?
            {
                return Ok(ControlFlow::Break(report));
            }
            baseline_checked = true;
        }
    }
    if cook_workspace_lookup_pending(&options.identity.initial_plan) {
        report_cook_progress(
            lifecycle_store,
            durable_observer,
            &options.identity.cook_id,
            &options.identity.initial_run_id,
            "worktree_provider_lookup",
            1,
            Some("starting bounded provider workspace lookup"),
        )?;
        // Core owns process-tree supervision; Cook owns the durable lifecycle
        // record. Keep that record live while the external provider command runs.
        let (lookup_stop, lookup_wait) = mpsc::channel();
        let lookup_cook_id = options.identity.cook_id.clone();
        let lookup_run_id = options.identity.initial_run_id.clone();
        // Bound before the `move` closure: naming the store inside it would
        // capture the store itself by value rather than this borrow.
        let lookup_lifecycle_store = &lifecycle_store;
        let lookup_result = std::thread::scope(|scope| {
            scope.spawn(homeboy_core::observation::phase_context::inherit(
                move || {
                    let mut next_heartbeat = Instant::now() + COOK_HEARTBEAT_INTERVAL;
                    loop {
                        match lookup_wait.recv_timeout(COOK_PROVIDER_TERMINAL_POLL_INTERVAL) {
                            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                        }
                        if lookup_lifecycle_store
                            .read_record(&lookup_run_id)
                            .ok()
                            .is_some_and(|record| {
                                record.state()
                                    == homeboy_lifecycle_contract::RunExecutionState::Cancelled
                            })
                        {
                            break;
                        }
                        if Instant::now() >= next_heartbeat {
                            next_heartbeat = Instant::now() + COOK_HEARTBEAT_INTERVAL;
                            let phase = lookup_lifecycle_store
                                .read_record(&lookup_run_id)
                                .ok()
                                .and_then(|record| {
                                    record.metadata["cook_progress"]["phase"]
                                        .as_str()
                                        .map(str::to_string)
                                })
                                .filter(|phase| {
                                    matches!(
                                        phase.as_str(),
                                        "worktree_provider_lookup" | "worktree_provider_ensure"
                                    )
                                })
                                .unwrap_or_else(|| "worktree_provider_lookup".to_string());
                            let _ = report_cook_progress(
                                lookup_lifecycle_store,
                                durable_observer,
                                &lookup_cook_id,
                                &lookup_run_id,
                                &phase,
                                1,
                                Some("bounded provider workspace lookup is still running"),
                            );
                        }
                    }
                },
            ));
            let wait_cook_id = options.identity.cook_id.clone();
            let wait_run_id = options.identity.initial_run_id.clone();
            let lookup_cancelled =
                || provider_lookup_cancelled(lifecycle_store, &wait_cook_id, &wait_run_id);
            let result = lookup_through_substrate_waits(
                homeboy_core::substrate_wait::SUBSTRATE_WAIT_DEADLINE,
                lookup_cancelled,
                |error, waited| {
                    let _ = report_cook_progress(
                        lifecycle_store,
                        durable_observer,
                        &wait_cook_id,
                        &wait_run_id,
                        "worktree_provider_lookup",
                        1,
                        Some(&format!(
                            "waiting through retryable runner condition (waited {}s): {}",
                            waited.as_secs(),
                            error.message
                        )),
                    );
                },
                || materialize_pending_cook_workspace(store, lifecycle_store, &mut options),
            );
            let _ = lookup_stop.send(());
            result
        });
        // The pre-dispatch owner check above cannot see a destination that
        // was still being looked up. A concurrent Cook on the same issue may
        // have claimed it meanwhile, whether this lookup then found its
        // worktree or lost the marker claim: follow that Cook (#18307).
        let lost_claim = lookup_result.as_ref().err().is_none_or(|error| {
            std::error::Error::source(error).is_some_and(|source| {
                source.is::<crate::agent_task_promotion::destination::DestinationOwnerMismatch>()
            })
        });
        if lost_claim {
            if let Some(report) = supersede_by_live_destination_owner(stores, &options)? {
                return Ok(ControlFlow::Break(report));
            }
        }
        if let Err(error) = lookup_result {
            if lifecycle_store
                .read_record(&options.identity.initial_run_id)
                .ok()
                .is_some_and(|record| {
                    record.state() == homeboy_lifecycle_contract::RunExecutionState::Cancelled
                })
            {
                return Ok(ControlFlow::Break(stores.report(CookReportInput {
                    cook_id: options.identity.cook_id.clone(),
                    status: CookStatus::Cancelled,
                    disposition: CookDisposition::Terminal,
                    attempts: Vec::new(),
                    finalization: None,
                    stop_reason: Some(cook_stop_reason(
                        "Cook cancelled before the agent started",
                        &refusal_message(&error),
                        "No recovery is needed unless you want to restart the task",
                    )),
                    exit_code: 1,
                    invocation_latest_run_id: Some(&options.identity.initial_run_id),
                })));
            }
            let mut error = with_pre_execution_phase(error, "worktree_provider_lookup");
            if let Some(report) = super::cook_pre_execution::defer_transient_transport_failure(
                stores,
                &options.identity.cook_id,
                &options.identity.initial_run_id,
                &mut error,
            )? {
                return Ok(ControlFlow::Break(report));
            }
            CookExecutionPreparation::new(store, lifecycle_store).record_pre_execution_failure(
                &options.identity.cook_id,
                &options.identity.initial_run_id,
                "worktree_provider_lookup",
                &error,
            )?;
            return Ok(ControlFlow::Break(pre_execution_failure_report(
                stores,
                options.identity.cook_id.clone(),
                Vec::new(),
                pre_execution_failure_details(
                    lifecycle_store
                        .read_record(&options.identity.initial_run_id)
                        .ok()
                        .as_ref(),
                    &error,
                ),
                error,
                Some(&options.identity.initial_run_id),
            )));
        }
    }
    record_active_cook_worktree_warning(lifecycle_store, &options)?;
    if let Some(warning) = options.gates.lint_overlap_warning() {
        lifecycle_store.record_metadata_value(
            &options.identity.initial_run_id,
            "cook_gate_overlap_warning",
            serde_json::json!({"policy": "warn", "message": warning}),
        )?;
        eprintln!("Cook gate admission warning: {warning}");
    }
    // Admission through the first dispatch observes each runner identity once.
    let admission_identities = crate::agent_task_gate::placement::runner_identity_scope();
    if options.gates.has_npm_run_declaration() {
        let gate_workspace = options
            .workspace
            .source_worktree_path
            .as_deref()
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "workspace",
                    "Cook requires a workspace before gate declaration preflight",
                    Some(options.workspace.to_worktree.clone()),
                    None,
                )
            })?;
        if let Err(error) = options.gates.preflight_declarations(gate_workspace) {
            let error = with_pre_execution_phase(error, "gate_declaration_preflight");
            record_pre_execution_failure(
                lifecycle_store,
                &options.identity.initial_plan,
                &options.identity.initial_run_id,
                &error,
                "gate_declaration_preflight",
            )?;
            return Ok(ControlFlow::Break(pre_execution_failure_report(
                stores,
                options.identity.cook_id.clone(),
                Vec::new(),
                pre_execution_failure_details(
                    agent_task_lifecycle::exact_record_in_store(
                        lifecycle_store,
                        &options.identity.initial_run_id,
                    )
                    .ok()
                    .as_ref(),
                    &error,
                ),
                error,
                Some(&options.identity.initial_run_id),
            )));
        }
    }
    let required_toolchains = options.gates.required_toolchains();
    let preflight = if required_toolchains.is_empty()
        && options.gates.gate_target_probes().is_empty()
        && options.gates.gate_package_artifacts.is_empty()
        && options.gates.gate_environment.extension_inputs.is_empty()
        && options.gates.gate_environment.data_inputs.is_empty()
        && options.gates.self_review.is_none()
    {
        Ok(())
    } else {
        let gate_workspace = options
            .workspace
            .source_worktree_path
            .as_deref()
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "workspace",
                    "Cook requires a workspace before gate toolchain preflight",
                    Some(options.workspace.to_worktree.clone()),
                    None,
                )
            })?;
        // A readiness probe can wait on a Lab runner for many minutes; keep
        // it a named, heartbeating startup phase status can report (#19554).
        run_cook_startup_phase(
            lifecycle_store,
            durable_observer,
            &options.identity.cook_id,
            &options.identity.initial_run_id,
            "gate_toolchain_preflight",
            || {
                // Retries and attempts of this Cook reuse a passing Lab
                // preflight instead of re-queueing it (#20123).
                let evidence = lifecycle_store
                    .open_observation_initialized()
                    .ok()
                    .map(|store| {
                        (
                            store.database_path().to_path_buf(),
                            options.identity.initial_run_id.clone(),
                        )
                    });
                let _reuse = crate::agent_task_gate::preflight_reuse::enter_cook_scope(
                    &options.identity.cook_id,
                    evidence,
                );
                Ok(options.gates.preflight(gate_workspace))
            },
        )?
    };
    let preflight = defer_gate_preflight_transport_failure(preflight);
    if let Err(error) = preflight {
        let error = with_pre_execution_phase(error, "gate_toolchain_preflight");
        record_pre_execution_failure(
            lifecycle_store,
            &options.identity.initial_plan,
            &options.identity.initial_run_id,
            &error,
            "gate_toolchain_preflight",
        )?;
        return Ok(ControlFlow::Break(pre_execution_failure_report(
            stores,
            options.identity.cook_id.clone(),
            Vec::new(),
            pre_execution_failure_details(
                agent_task_lifecycle::exact_record_in_store(
                    lifecycle_store,
                    &options.identity.initial_run_id,
                )
                .ok()
                .as_ref(),
                &error,
            ),
            error,
            Some(&options.identity.initial_run_id),
        )));
    }
    // Local gate setup installs dependencies on this controller. Check its
    // tools before spending a provider attempt (#15364). Lab checks its own
    // package-manager versions while hydrating the runner workspace.
    if options.gates.hydrate_dependencies && !verification_pending_continuation {
        let dependency_preflight = run_cook_startup_phase(
            lifecycle_store,
            durable_observer,
            &options.identity.cook_id,
            &options.identity.initial_run_id,
            "dependency_tool_preflight",
            || dependency_tool_preflight_error(&options),
        )?;
        if let Some(error) = dependency_preflight {
            let error = with_pre_execution_phase(error, "dependency_tool_preflight");
            record_pre_execution_failure(
                lifecycle_store,
                &options.identity.initial_plan,
                &options.identity.initial_run_id,
                &error,
                "dependency_tool_preflight",
            )?;
            return Ok(ControlFlow::Break(pre_execution_failure_report(
                stores,
                options.identity.cook_id.clone(),
                Vec::new(),
                pre_execution_failure_details(
                    agent_task_lifecycle::exact_record_in_store(
                        lifecycle_store,
                        &options.identity.initial_run_id,
                    )
                    .ok()
                    .as_ref(),
                    &error,
                ),
                error,
                Some(&options.identity.initial_run_id),
            )));
        }
    }
    if baseline_pending && !baseline_checked {
        if let (Some(source), Some(base)) = (
            options.workspace.source_worktree_path.as_deref(),
            cook_gate_base_sha(&options),
        ) {
            if let Some(report) =
                check_cook_baseline(&stores, &options, source, &base, durable_observer)?
            {
                return Ok(ControlFlow::Break(report));
            }
        }
    }
    // A repro must fail on the pinned base before any provider work starts;
    // one that passes there does not reproduce the issue (#17653).
    if !options.gates.repro.is_empty()
        && !verification_pending_continuation
        && recipe.attempts.len() == 1
        && cook_attempt_needs_execution_with_store(
            lifecycle_store,
            &options.identity.initial_run_id,
        )
        && !cook_has_provider_execution_in_store(lifecycle_store, &options.identity.cook_id)?
        && super::cook_repro::recorded_repro_base_evidence(
            lifecycle_store,
            &options.identity.cook_id,
        )
        .is_none_or(|evidence| !evidence.reproduces())
    {
        let base_sha = pinned_cook_base_sha(&options);
        let evidence = run_cook_startup_phase(
            lifecycle_store,
            durable_observer,
            &options.identity.cook_id,
            &options.identity.initial_run_id,
            "repro_base_check",
            || {
                let base_sha = base_sha.as_deref().ok_or_else(|| {
                    Error::validation_invalid_argument(
                        "repro",
                        "--repro needs a pinned Cook base to run against before dispatch",
                        Some(options.workspace.to_worktree.clone()),
                        None,
                    )
                })?;
                let evidence = super::cook_repro::run_repro_on_base(&options, base_sha)?;
                super::cook_repro::record_repro_base_evidence(
                    lifecycle_store,
                    &options.identity.cook_id,
                    &options.identity.initial_run_id,
                    &evidence,
                )?;
                Ok(evidence)
            },
        );
        let evidence = match evidence {
            Ok(evidence) => evidence,
            Err(error) => {
                let error = with_pre_execution_phase(error, "repro_base_check");
                record_pre_execution_failure(
                    lifecycle_store,
                    &options.identity.initial_plan,
                    &options.identity.initial_run_id,
                    &error,
                    "repro_base_check",
                )?;
                return Ok(ControlFlow::Break(pre_execution_failure_report(
                    stores,
                    options.identity.cook_id.clone(),
                    Vec::new(),
                    pre_execution_failure_details(
                        agent_task_lifecycle::exact_record_in_store(
                            lifecycle_store,
                            &options.identity.initial_run_id,
                        )
                        .ok()
                        .as_ref(),
                        &error,
                    ),
                    error,
                    Some(&options.identity.initial_run_id),
                )));
            }
        };
        if !evidence.reproduces() {
            let stop_reason = super::cook_repro::repro_passes_on_base_stop_reason(&evidence);
            let mut error = with_pre_execution_phase(
                Error::validation_invalid_argument(
                    "repro",
                    stop_reason.clone(),
                    Some(evidence.base_sha.clone()),
                    None,
                ),
                "repro_base_check",
            );
            error.details["classification"] =
                Value::String(super::cook_repro::REPRO_PASSES_ON_BASE.to_string());
            record_pre_execution_failure(
                lifecycle_store,
                &options.identity.initial_plan,
                &options.identity.initial_run_id,
                &error,
                "repro_base_check",
            )?;
            let mut report = stores.report(CookReportInput {
                cook_id: options.identity.cook_id.clone(),
                status: CookStatus::ReproPassesOnBase,
                disposition: CookDisposition::Terminal,
                attempts: Vec::new(),
                finalization: None,
                stop_reason: Some(stop_reason),
                exit_code: 1,
                invocation_latest_run_id: Some(&options.identity.initial_run_id),
            });
            report.value.terminal_phase = Some("repro_base_check".to_string());
            report.value.terminal_failure_classification =
                Some(super::cook_repro::REPRO_PASSES_ON_BASE.to_string());
            return Ok(ControlFlow::Break(report));
        }
    }
    if let Some(latest_attempt) = recipe.attempts.last() {
        // Recipe attempts retain logical input provenance. The controller plan
        // is the canonical dispatch contract once pending workspace resolution
        // has authenticated and projected a concrete root into it.
        let plan = if lifecycle_store.record_exists(&latest_attempt.run_id)? {
            lifecycle_store.read_controller_plan(&latest_attempt.run_id)?
        } else {
            latest_attempt.plan.clone()
        };
        materialize_cook_attempt_with_stores(
            store,
            lifecycle_store,
            &recipe.cook_id,
            &latest_attempt.run_id,
            &plan,
        )?;
    }
    // Hold the authoritative generation pin before transport preparation can
    // provision a destination or contact a provider. Contention only commits
    // a durable, budget-free successor above.
    if !verification_pending_continuation {
        if let Some(dispatcher) = options
            .provider_transport
            .attempt_dispatcher
            .as_ref()
            .filter(|dispatcher| dispatcher.placement_decision().is_none())
        {
            match super::cook_preacceptance::prepare_through_admission(
                lifecycle_store,
                durable_observer,
                &options.identity.cook_id,
                &options.identity.initial_run_id,
                dispatcher.as_ref(),
                homeboy_core::substrate_wait::SUBSTRATE_WAIT_DEADLINE,
            ) {
                Ok(ControlFlow::Continue(())) => {}
                Ok(ControlFlow::Break(())) => {
                    return Ok(ControlFlow::Break(queued_for_runner_capacity(
                        stores, &options,
                    )));
                }
                Err(mut error) => {
                    if let Some(report) =
                        super::cook_pre_execution::defer_transient_transport_failure(
                            stores,
                            &options.identity.cook_id,
                            &options.identity.initial_run_id,
                            &mut error,
                        )?
                    {
                        return Ok(ControlFlow::Break(report));
                    }
                    lifecycle_store.record_pre_execution_failure(
                        &options.identity.initial_run_id,
                        &options.identity.initial_plan,
                        dispatcher.pre_execution_failure_phase(),
                        &error,
                    )?;
                    return Err(error);
                }
            }
        }
    }
    report_cook_progress(
        lifecycle_store,
        durable_observer,
        &options.identity.cook_id,
        &options.identity.initial_run_id,
        "provider_ready",
        1,
        None,
    )?;
    Ok(ControlFlow::Continue(CookSpineAdmission {
        options,
        recipe,
        verification_pending_continuation,
        notify_component,
        admission_identities,
        _materialization_capacity,
        _runtime_generation,
    }))
}

fn check_cook_baseline(
    stores: &CookStores<'_>,
    options: &CookRequest,
    source: &Path,
    base: &str,
    durable_observer: Option<&CookProgressObserver<'_>>,
) -> Result<Option<AgentTaskRunResult<AgentTaskCookReport>>> {
    let lifecycle_store = stores.lifecycle;
    let admission = run_cook_startup_phase(
        lifecycle_store,
        durable_observer,
        &options.identity.cook_id,
        &options.identity.initial_run_id,
        "baseline_gate_admission",
        || {
            // Which gate runs where, or whose base-gate lock this
            // Cook waits on, for `agent-task status` (#19554).
            let progress_store = lifecycle_store.clone();
            let cook_id = options.identity.cook_id.clone();
            let run_id = options.identity.initial_run_id.clone();
            let progress = move |evidence: serde_json::Value| {
                let detail =
                    agent_task_lifecycle::CookBaseGate::from_evidence(&evidence, None).detail();
                let _ = report_cook_progress_with_evidence(
                    &progress_store,
                    None,
                    &cook_id,
                    &run_id,
                    "baseline_gate_admission",
                    1,
                    Some(&detail),
                    serde_json::json!({ "baseline_gate_admission": evidence }),
                );
            };
            super::cook_baseline::admit_base_gates_observed(
                options,
                source,
                &lifecycle_store.open_observation_initialized()?,
                base,
                std::sync::Arc::new(progress),
            )
        },
    );
    let admission = match admission {
        Err(error) => {
            let phase = if error.code == homeboy_core::ErrorCode::DependencyHydrationFailed {
                "dependency_hydration"
            } else {
                "baseline_gate_admission"
            };
            let mut error = with_pre_execution_phase(error, phase);
            let run_id = &options.identity.initial_run_id;
            if let Some(report) = super::cook_pre_execution::defer_transient_transport_failure(
                *stores,
                &options.identity.cook_id,
                run_id,
                &mut error,
            )? {
                return Ok(Some(report));
            }
            record_pre_execution_failure(
                lifecycle_store,
                &options.identity.initial_plan,
                run_id,
                &error,
                phase,
            )?;
            let record = lifecycle_store.read_record(run_id)?;
            return Ok(Some(pre_execution_failure_report(
                *stores,
                options.identity.cook_id.clone(),
                Vec::new(),
                pre_execution_failure_details(Some(&record), &error),
                error,
                Some(run_id),
            )));
        }
        Ok(admission) => admission,
    };
    if let Some(reason) = admission.as_array().into_iter().flatten().find_map(|gate| {
        super::cook_baseline::baseline_red_reason(gate, base, options.gates.baseline_policy)
    }) {
        return Ok(Some(stop_on_red_base(
            stores,
            options,
            &options.identity.initial_run_id,
            Vec::new(),
            &admission,
            reason,
        )?));
    }
    lifecycle_store.record_metadata_value(
        &options.identity.initial_run_id,
        "cook_gate_baseline",
        admission,
    )?;
    Ok(None)
}

fn cook_gate_base_sha(options: &CookRequest) -> Option<String> {
    // A local checkout without an origin has no remote base pin. Its
    // committed HEAD, not its dirty candidate, is the provider's base.
    pinned_cook_base_sha(options).or_else(|| {
        options
            .workspace
            .source_worktree_path
            .as_deref()
            .and_then(homeboy_core::git::head_sha)
    })
}

fn stop_on_red_base(
    stores: &CookStores<'_>,
    options: &CookRequest,
    run_id: &str,
    attempts: Vec<AgentTaskCookAttemptReport>,
    evidence: &Value,
    reason: String,
) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
    stores
        .lifecycle
        .record_metadata_value(run_id, "cook_gate_baseline", evidence.clone())?;
    Ok(stores.report(CookReportInput {
        cook_id: options.identity.cook_id.clone(),
        status: CookStatus::BaselineRed,
        disposition: CookDisposition::Terminal,
        attempts,
        finalization: None,
        stop_reason: Some(reason),
        exit_code: 1,
        invocation_latest_run_id: Some(run_id),
    }))
}

/// The report for an attempt that returned to resource admission because its
/// Lab runner is out of capacity.
fn queued_for_runner_capacity(
    stores: CookStores<'_>,
    options: &CookRequest,
) -> AgentTaskRunResult<AgentTaskCookReport> {
    stores.report(CookReportInput {
        cook_id: options.identity.cook_id.clone(),
        status: CookStatus::Queued,
        disposition: CookDisposition::InFlight,
        attempts: Vec::new(),
        finalization: None,
        stop_reason: Some("queued for Lab runner capacity".into()),
        exit_code: 75,
        invocation_latest_run_id: Some(&options.identity.initial_run_id),
    })
}

/// The Cook spine, bound to explicit recipe and lifecycle roots. Every durable
/// write on this path resolves through the two passed stores, so a caller can
/// place a Cook's recipe and its lifecycle records wherever it owns them
/// instead of wherever the process environment happens to point (#7505).
pub(super) fn run_cook_spine(
    store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    options: CookRequest,
    executor: SharedAgentTaskExecutor,
    side_effects: &mut CookSideEffects<'_>,
    durable_observer: Option<&CookProgressObserver<'_>>,
    replay_keeps_recorded_transport: bool,
) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
    // Admission runs in its own stack frame, so its temporaries are released
    // before the attempt loop dispatches a provider through the deep
    // scheduler and lifecycle call chain below.
    let CookSpineAdmission {
        options,
        recipe,
        verification_pending_continuation,
        notify_component,
        mut admission_identities,
        _materialization_capacity,
        _runtime_generation,
    } = match admit_cook_spine(
        store,
        lifecycle_store,
        resolve_cook_admission(
            store,
            lifecycle_store,
            options,
            replay_keeps_recorded_transport,
        )?,
        durable_observer,
    )? {
        ControlFlow::Break(report) => return Ok(report),
        ControlFlow::Continue(admission) => admission,
    };
    let stores = CookStores {
        recipe: store,
        lifecycle: lifecycle_store,
    };
    let max_attempts = options.retry_policy.max_attempts.max(1);
    let mut attempts = Vec::new();
    // A retry may already be durably dispatched when this controller resumes.
    // Continue from that exact recorded attempt rather than re-entering the
    // original attempt and re-binding its immutable recipe identity.
    let requested_attempt = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == options.identity.initial_run_id)
        .map(|attempt| attempt.attempt)
        .unwrap_or(1);
    let resumed_run_id = resumable_cook_run_id_in_store(
        lifecycle_store,
        &recipe,
        &options.identity.cook_id,
        &options.identity.initial_run_id,
        requested_attempt,
        verification_pending_continuation,
    );
    let mut run_id = resumed_run_id
        .clone()
        .unwrap_or_else(|| options.identity.initial_run_id.clone());
    let mut next_plan = resumed_run_id
        .is_none()
        .then(|| options.identity.initial_plan.clone());
    let cook_id = options.identity.cook_id.clone();
    let mut budget_limit = None;
    let mut observed_budget_used = ExecutionBudgetUsage::default();
    let mut remediation_category_usage = ExecutionBudgetUsage::default();
    // Transient substrate failures of the current semantic attempt: when the
    // first was observed, and how many replacements they took (#17801).
    let mut transient_failures: Option<(u32, std::time::Instant, usize)> = None;

    let first_attempt = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == run_id)
        .map(|attempt| attempt.attempt)
        .unwrap_or(1);
    // A review rework after a publication runs on its own attempt budget.
    let attempt_limit = max_attempts.saturating_add(super::cook_recovery::review_rework_base(
        lifecycle_store,
        &recipe,
        first_attempt,
    )?);
    let mut attempt = first_attempt;
    let scope = CookAttemptScope {
        stores,
        options: &options,
        executor: &executor,
        durable_observer,
        cook_id: &cook_id,
        verification_pending_continuation,
        attempt_limit,
    };
    while attempt <= attempt_limit {
        // Attempt boundary. Checked before any provider work is dispatched, so
        // an expired budget costs nothing further and the attempt that would
        // have run is never started rather than started and killed.
        if let Some(deadline) = expired_cook_deadline() {
            return Ok(cook_deadline_report(
                stores,
                cook_id,
                attempts,
                &run_id,
                &deadline,
                &format!("attempt {attempt} could be started"),
            ));
        }
        let plan = match next_plan.take() {
            Some(plan) => plan,
            None => lifecycle_store.read_controller_plan(&run_id)?,
        };
        // A lost controller watch must adopt the existing daemon result, not
        // consume another provider attempt or retain the transport failure.
        agent_task_lifecycle::recover_disconnected_runner_in_store(lifecycle_store, &run_id)?;
        let recorded_transient_failure = lifecycle_store
            .read_record(&run_id)
            .is_ok_and(|record| durable_transient_pre_execution_failure(&record));
        let needs_execution = !recorded_transient_failure
            && cook_attempt_needs_execution_with_store(lifecycle_store, &run_id);
        if needs_execution {
            // The local detached launcher persists this fence before spawn.
            // Recheck immediately before this attempt can publish provider work.
            lifecycle_store.require_detached_cook_handoff_fence_open(&cook_id)?;
            // `provider_start` is a durable lifecycle transition. Create the
            // record before reporting it so a new Cook run is observable before
            // any preflight or provider work can block.
            if !lifecycle_store.record_exists(&run_id)? {
                lifecycle_store.submit_plan_with_current_runtime(&plan, &run_id)?;
            }
            report_cook_progress(
                lifecycle_store,
                durable_observer,
                &cook_id,
                &run_id,
                if attempt == 1 {
                    "provider_start"
                } else {
                    "retry"
                },
                attempt,
                None,
            )?;
            // Attempt boundaries only. The first attempt is already covered by
            // the started event, and the fifteen-second heartbeat is internal
            // liveness with no decision attached to it.
            if attempt > 1 {
                crate::agent_task_notify::cook_retrying(
                    &cook_id,
                    &run_id,
                    notify_component.as_deref(),
                    attempt,
                    attempt_limit,
                );
            }
            let mut failed_dispatch_plan = None;
            let execution = (|| {
                let preparation = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                    .into_guard("cook.prepare_attempt");
                let record = lifecycle_store.read_record_bounded(&run_id)?;
                let repair_snapshot =
                    super::cook_attempt_workspace::delivery_repair_snapshot(&record, &plan)?;
                let workspace_base = if let Some(snapshot) = repair_snapshot {
                    Some(CookWorkspaceBaseValidation::Snapshot(snapshot))
                } else if options.provider_transport.attempt_dispatcher.is_none()
                    || options.workspace.source_worktree_path.is_some()
                {
                    super::cook_task_pr::recheck_cook_task_pr(&plan)?;
                    validate_cook_workspace_with_adopted_candidate(
                        lifecycle_store,
                        &options,
                        options.workspace.source_worktree_path.is_some()
                            && !cook_uses_explicit_cwd_workspace(&options),
                    )?
                } else {
                    None
                };
                let base_snapshot = match workspace_base {
                    Some(CookWorkspaceBaseValidation::Snapshot(snapshot)) => Some(snapshot),
                    Some(CookWorkspaceBaseValidation::Convergence(evidence)) => {
                        record_cook_workspace_base_convergence(lifecycle_store, &run_id, evidence)?;
                        None
                    }
                    None => None,
                }
                .or_else(|| record.metadata.get("cook_workspace_base_snapshot").cloned());
                if options.provider_transport.attempt_dispatcher.is_none() {
                    homeboy_core::cleanup::admit_reconstructable_artifact_work(
                        plan.tasks
                            .iter()
                            .filter_map(|task| task.workspace.root.as_ref())
                            .map(PathBuf::from)
                            .collect(),
                        None,
                    )
                    .map_err(|error| {
                        with_pre_execution_phase(error, "worktree_capacity_admission")
                    })?;
                }
                let initial_baseline = if attempt == 1 {
                    materialize_initial_candidate_baseline(
                        &plan,
                        options.workspace.source_worktree_path.as_deref(),
                        &run_id,
                    )
                    .map_err(|error| {
                        with_pre_execution_phase(error, "materialize_initial_candidate_baseline")
                    })?
                } else {
                    None
                };
                // For follow-up attempts (attempt > 1), the plan's workspace.root
                // was set by a previous dispatch_cook_follow_up to a baseline
                // worktree path. If that worktree was reaped (e.g. by tmp cleanup,
                // disk-pressure cleanup, or git worktree prune), re-materialize it
                // at the same path so the provider preflight check passes.
                let re_materialized_baseline = if attempt > 1 && initial_baseline.is_none() {
                    let root = plan
                        .tasks
                        .first()
                        .and_then(|t| t.workspace.root.as_deref())
                        .map(std::path::Path::new);
                    match root {
                        Some(path) if !path.exists() => {
                            let source_run_id = plan.tasks[0]
                                .inputs["cook_loop"]["artifact_provenance"]["source_run_id"]
                                .as_str()
                                .ok_or_else(|| {
                                    with_pre_execution_phase(
                                        Error::validation_invalid_argument(
                                            "cook_loop.artifact_provenance.source_run_id",
                                            "follow-up plan missing source run id for baseline re-materialization",
                                            None,
                                            None,
                                        ),
                                        "re_materialize_follow_up_baseline",
                                    )
                                })?;
                            let promotion = persisted_promotion_for_attempt_in_store(
                                lifecycle_store,
                                source_run_id,
                            )?
                            .ok_or_else(|| {
                                with_pre_execution_phase(
                                    Error::validation_invalid_argument(
                                        "promotion",
                                        format!(
                                            "source attempt {source_run_id} has no persisted \
                                                 promotion for baseline re-materialization"
                                        ),
                                        Some(source_run_id.to_string()),
                                        None,
                                    ),
                                    "re_materialize_follow_up_baseline",
                                )
                            })?;
                            let task_id = &plan.tasks[0].task_id;
                            Some(
                                re_materialize_follow_up_baseline(
                                    &promotion,
                                    path,
                                    source_run_id,
                                    task_id,
                                )
                                .map_err(|error| {
                                    with_pre_execution_phase(
                                        error,
                                        "re_materialize_follow_up_baseline",
                                    )
                                })?,
                            )
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                let effective_baseline = initial_baseline
                    .as_ref()
                    .or(re_materialized_baseline.as_ref());
                // Live admission belongs to the scheduler on the execution
                // host. Keep the complete route policy intact so local
                // persistence and external transports retain restart authority.
                let mut dispatch_plan = plan.clone();
                if let Some(snapshot) = base_snapshot {
                    lifecycle_store.record_metadata_value(
                        &run_id,
                        "cook_workspace_base_snapshot",
                        snapshot.clone(),
                    )?;
                    for task in &mut dispatch_plan.tasks {
                        task.metadata["cook_workspace_base_snapshot"] = snapshot.clone();
                    }
                }
                if let Some(baseline) = effective_baseline {
                    for task in &mut dispatch_plan.tasks {
                        // The baseline is immutable evidence for this dispatch,
                        // never the durable workspace a retry continues in.
                        task.metadata["cook_continuation_workspace"] = serde_json::json!({
                            "candidate_source_root": options.workspace.source_worktree_path,
                            "task_workspace": {
                                "root": task.workspace.root.clone(),
                                "kind": task.workspace.kind.clone(),
                                "materialization": task.workspace.materialization.clone(),
                            },
                        });
                        task.workspace.root = Some(baseline.path.display().to_string());
                        task.metadata["cook_initial_candidate_baseline"] = serde_json::json!({
                            "source_root": options.workspace.source_worktree_path,
                            "commit": baseline.capability.commit(),
                            "tree": baseline.capability.tree(),
                        });
                    }
                }
                // A detached engine reads its own data root, which holds none
                // of this Cook's operator feedback: hand it over in the plan.
                let detached_feedback = options
                    .provider_transport
                    .attempt_dispatcher
                    .as_ref()
                    .map(|_| {
                        crate::agent_task_feedback::hand_off_for_detached_dispatch(
                            &mut dispatch_plan,
                            lifecycle_store,
                            &cook_id,
                        )
                    })
                    .transpose()?;
                // A controller-owned baseline replaces the admitted workspace
                // for both local and detached dispatch. Attest that exact
                // replacement before either path can persist or hand it off.
                if effective_baseline.is_some()
                    || options.provider_transport.attempt_dispatcher.is_none()
                {
                    bind_dispatch_workspace_attestations(&mut dispatch_plan)?;
                }
                failed_dispatch_plan = Some(dispatch_plan.clone());
                drop(preparation);
                if let Some(dispatcher) = &options.provider_transport.attempt_dispatcher {
                    admit_explicit_cook_workspace_before_provider(
                        lifecycle_store,
                        &options,
                        &run_id,
                    )?;
                    let dispatched = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                        .time("cook.dispatch_provider", || {
                            super::cook_task_pr::recheck_cook_task_pr(&dispatch_plan)?;
                            dispatcher.dispatch_attempt(
                                dispatch_plan,
                                &run_id,
                                effective_baseline.map(CookFollowUpBaseline::capability),
                            )
                        });
                    // A detached dispatcher hands the baseline to Lab staging,
                    // which materializes it from a separate controller job
                    // after `dispatch_attempt` returns. Dropping the guard at
                    // the end of this scope ran `git worktree remove` under
                    // that job, failing every first-attempt Lab Cook with
                    // "workspace identity does not match its admission
                    // attestation" (IO error). Transfer cleanup to the durable
                    // Cook lifecycle on handoff; a rejected dispatch still drops
                    // its local guard.
                    if dispatched.is_ok() {
                        // An unacknowledged finding stays pending and is
                        // handed to the next revision again; nothing is lost.
                        if let Some((store, pending)) = &detached_feedback {
                            let _ = store.acknowledge_attempt(&cook_id, pending, Some(&run_id));
                        }
                        if let Some(baseline) = initial_baseline {
                            baseline.preserve_for_retry();
                        }
                        if let Some(baseline) = re_materialized_baseline {
                            baseline.preserve_for_retry();
                        }
                    }
                    dispatched
                } else {
                    admit_explicit_cook_workspace_before_provider(
                        lifecycle_store,
                        &options,
                        &run_id,
                    )?;
                    // Host-level admission for this local attempt only. The
                    // slot is held while the provider runs and released when
                    // this dispatch scope ends.
                    let _local_dispatch_lease =
                        super::cook_local_dispatch::admit_local_provider_attempt(
                            lifecycle_store,
                            durable_observer,
                            &cook_id,
                            &run_id,
                            attempt,
                        )?;
                    super::cook_task_pr::recheck_cook_task_pr(&dispatch_plan)?;
                    let (heartbeat_stop, heartbeat_wait) = mpsc::channel();
                    let heartbeat_run_id = run_id.clone();
                    let heartbeat_cook_id = cook_id.clone();
                    // Bind the probe to the workspace this dispatch actually
                    // hands the provider, not to the cook's configured
                    // destination: a follow-up attempt runs in a baseline
                    // worktree, and measuring the wrong tree would report
                    // "no files written" while the provider was editing.
                    let heartbeat_activity = CookActivityProbe::new(
                        dispatch_plan
                            .tasks
                            .first()
                            .and_then(|task| task.workspace.root.as_deref())
                            .map(PathBuf::from)
                            .or_else(|| options.workspace.source_worktree_path.clone()),
                    );
                    // The provider runs as a descendant of this controller
                    // process, so the controller pid is the root of the tree to
                    // sample — and, when a budget orders a stop, the root of
                    // the tree to terminate. `terminate_process_tree` excludes
                    // the calling process, so this ends the provider's work
                    // without ending the controller that has to record why.
                    let heartbeat_owner_pid = std::process::id();
                    // Resolved before the thread so a malformed policy document
                    // fails the attempt loudly. An operator who declared a stop
                    // budget and silently got none believes this host is
                    // protected and is not (#7015).
                    let supervision_policy = resolve_supervision_policy()?;
                    let supervision_backend = dispatch_plan
                        .tasks
                        .first()
                        .map(|task| task.executor.backend.clone());
                    let heartbeat_provider_timeout_ms = dispatch_plan
                        .tasks
                        .first()
                        .map(|task| {
                            crate::agent_task_timeout::effective_provider_timeout_ms(
                                task.limits.timeout_ms.or(dispatch_plan.options.timeout_ms),
                                task.limits.max_runtime_ms,
                            )
                        })
                        .unwrap_or(crate::agent_task_timeout::DEFAULT_PROVIDER_TIMEOUT_MS);
                    // Captured before the spawn: the budget lives in a
                    // thread-local, and the heartbeat runs on a thread of its
                    // own that would otherwise start unbudgeted.
                    let heartbeat_deadline = capture_cook_deadline();
                    // Bound before the `move` closure: naming the store inside
                    // it would capture the store itself by value rather than
                    // this borrow.
                    let heartbeat_lifecycle_store = &lifecycle_store;
                    std::thread::scope(|scope| {
                        scope.spawn(homeboy_core::observation::phase_context::inherit(move || {
                            let mut supervisor =
                                CookSupervisor::new(supervision_policy, supervision_backend);
                            let provider_started_at = Instant::now();
                            let mut deadline_stop_issued = false;
                            let mut next_heartbeat = Instant::now() + COOK_HEARTBEAT_INTERVAL;
                            loop {
                                let poll_for = next_heartbeat
                                    .saturating_duration_since(Instant::now())
                                    .min(COOK_PROVIDER_TERMINAL_POLL_INTERVAL);
                                match heartbeat_wait.recv_timeout(poll_for) {
                                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                                }
                                // The scheduler records harvesting at provider exit.
                                // Stop provider supervision rather than overwriting
                                // subsequent phases with synthetic harvest heartbeats.
                                if !agent_task_lifecycle::has_active_provider_execution_in_store(heartbeat_lifecycle_store, &heartbeat_run_id,
                                )
                                .unwrap_or(true)
                                {
                                    break;
                                }
                                if Instant::now() < next_heartbeat {
                                    continue;
                                }
                                next_heartbeat = Instant::now() + COOK_HEARTBEAT_INTERVAL;
                                let activity_owner_pid = agent_task_lifecycle::running_owner_pid_in_store(heartbeat_lifecycle_store, &heartbeat_run_id,
                                )
                                .ok()
                                .flatten()
                                .unwrap_or(heartbeat_owner_pid);
                                let activity = heartbeat_activity.sample(activity_owner_pid);
                                let tick = supervisor.observe(&activity);
                                let detail = tick.detail_line();
                                let remaining_ms = heartbeat_provider_timeout_ms
                                    .saturating_sub(provider_started_at.elapsed().as_millis() as u64)
                                    .min(heartbeat_deadline
                                        .deadline()
                                        .map(|deadline| deadline.remaining_ms())
                                        .unwrap_or(u64::MAX));
                                let progress_detail = provider_timeout_heartbeat_detail(
                                    heartbeat_provider_timeout_ms,
                                    remaining_ms,
                                    detail.as_deref(),
                                    &activity,
                                );
                                let _ = report_cook_progress_with_activity(
                                    heartbeat_lifecycle_store,
                                    durable_observer,
                                    &heartbeat_cook_id,
                                    &heartbeat_run_id,
                                    "heartbeat",
                                    attempt,
                                    Some(&progress_detail),
                                    (!activity.is_empty()).then_some(&activity),
                                    None,
                                    None,
                                );
                                // Supervision evidence is written even when the
                                // policy is undeclared: the resource timeline is
                                // how "was this run expensive?" stops being a
                                // question only answerable by having watched it.
                                if !tick.is_empty() {
                                    let _ = agent_task_lifecycle::record_cook_supervision_in_store(
                                        heartbeat_lifecycle_store,
                                        &heartbeat_run_id,
                                        attempt,
                                        (!tick.sample.is_empty())
                                            .then(|| serde_json::to_value(tick.sample))
                                            .and_then(std::result::Result::ok),
                                        tick.decisions
                                            .iter()
                                            .filter_map(|decision| {
                                                serde_json::to_value(decision).ok()
                                            })
                                            .collect(),
                                    );
                                }
                                if tick.stop_now {
                                    let outcome = match homeboy_core::process::terminate_process_tree(
                                        heartbeat_owner_pid,
                                        homeboy_core::process::PROCESS_TREE_SIGTERM_GRACE,
                                    ) {
                                        Ok(termination) => serde_json::json!({
                                            "status": "terminated",
                                            "signal": termination.signal,
                                            "signalled_pids": termination.signalled_pids,
                                            "killed_pids": termination.killed_pids,
                                            "surviving_pids": termination.surviving_pids,
                                            "recovery_commands": termination.recovery_commands,
                                        }),
                                        // A host that cannot terminate a tree
                                        // (no process-tree cancellation, a pid
                                        // that outlives SIGKILL) must say so.
                                        // Recording the order alone would let a
                                        // reader conclude the run was stopped.
                                        Err(error) => serde_json::json!({
                                            "status": "termination_failed",
                                            "error": error.to_string(),
                                            "recovery_commands":
                                                homeboy_core::process::process_tree_recovery_commands(
                                                    heartbeat_owner_pid,
                                                ),
                                        }),
                                    };
                                    let _ =
                                        agent_task_lifecycle::record_cook_supervision_stop_in_store(
                                            heartbeat_lifecycle_store,
                                        &heartbeat_run_id,
                                        attempt,
                                        outcome,
                                        );
                                }
                                // A deadline that only fired at attempt and
                                // gate boundaries would not bound a single
                                // provider execution that runs past it, so the
                                // budget would be advisory for exactly the case
                                // it exists to bound. Expiry therefore takes
                                // the same route a supervision stop does:
                                // terminate the provider's process tree, from
                                // the same thread, recorded through the same
                                // durable evidence. Issued once — a second
                                // SIGKILL adds nothing and would overwrite the
                                // first outcome record.
                                if !deadline_stop_issued
                                    && heartbeat_deadline
                                        .deadline()
                                        .is_some_and(|deadline| deadline.is_expired())
                                {
                                    deadline_stop_issued = true;
                                    let outcome = match homeboy_core::process::terminate_process_tree(
                                        heartbeat_owner_pid,
                                        homeboy_core::process::PROCESS_TREE_SIGTERM_GRACE,
                                    ) {
                                        Ok(termination) => serde_json::json!({
                                            "status": "terminated",
                                            "cause": "cook_deadline",
                                            "signal": termination.signal,
                                            "signalled_pids": termination.signalled_pids,
                                            "killed_pids": termination.killed_pids,
                                            "surviving_pids": termination.surviving_pids,
                                            "recovery_commands": termination.recovery_commands,
                                        }),
                                        // Same reasoning as the supervision
                                        // stop above: a host that cannot
                                        // terminate the tree must say so rather
                                        // than let a reader conclude the
                                        // provider was stopped.
                                        Err(error) => serde_json::json!({
                                            "status": "termination_failed",
                                            "cause": "cook_deadline",
                                            "error": error.to_string(),
                                            "recovery_commands":
                                                homeboy_core::process::process_tree_recovery_commands(
                                                    heartbeat_owner_pid,
                                                ),
                                        }),
                                    };
                                    let _ =
                                        agent_task_lifecycle::record_cook_supervision_stop_in_store(
                                            heartbeat_lifecycle_store,
                                            &heartbeat_run_id,
                                            attempt,
                                            outcome,
                                        );
                                }
                            }
                        }));
                        let baseline = effective_baseline.map(CookFollowUpBaseline::capability);
                        let harvest_context =
                            Some(cook_attempt_harvest_context(&options.harvest_context));
                        let result = if lifecycle_store.read_record(&run_id)?.state()
                            == homeboy_lifecycle_contract::RunExecutionState::Running
                        {
                            run_claimed_loaded_plan_with_derived_cook_baseline_in_store(
                                lifecycle_store,
                                dispatch_plan,
                                &run_id,
                                executor.clone(),
                                baseline,
                                harvest_context,
                            )
                        } else {
                            run_loaded_plan_with_derived_cook_baseline_in_store(
                                lifecycle_store,
                                dispatch_plan,
                                Some(&run_id),
                                executor.clone(),
                                baseline,
                                harvest_context,
                            )
                        }
                        .map(|_| ());
                        let _ = heartbeat_stop.send(());
                        result
                    })
                }
            })();
            if let Err(error) = execution {
                let cursor = CookAttemptCursor {
                    run_id,
                    attempt,
                    attempts,
                    next_plan,
                    budget_limit,
                    observed_budget_used,
                    remediation_category_usage,
                    transient_failures,
                };
                match settle_failed_dispatch(&scope, cursor, plan, failed_dispatch_plan, error)? {
                    ControlFlow::Break(report) => return Ok(report),
                    ControlFlow::Continue(cursor) => {
                        CookAttemptCursor {
                            run_id,
                            attempt,
                            attempts,
                            next_plan,
                            budget_limit,
                            observed_budget_used,
                            remediation_category_usage,
                            transient_failures,
                        } = cursor;
                        continue;
                    }
                }
            }
        }
        // Provider waits, promotion and gate rounds observe identity afresh.
        drop(admission_identities.take());
        // Settlement runs in its own stack frame, so its temporaries are not
        // held under the next attempt's provider dispatch.
        let cursor = CookAttemptCursor {
            run_id,
            attempt,
            attempts,
            next_plan,
            budget_limit,
            observed_budget_used,
            remediation_category_usage,
            transient_failures,
        };
        match settle_cook_attempt(&scope, side_effects, cursor)? {
            ControlFlow::Break(report) => return Ok(report),
            ControlFlow::Continue(cursor) => {
                CookAttemptCursor {
                    run_id,
                    attempt,
                    attempts,
                    next_plan,
                    budget_limit,
                    observed_budget_used,
                    remediation_category_usage,
                    transient_failures,
                } = cursor;
            }
        }
    }

    publish_cook_candidate(
        &cook_id,
        CookPublication::ExhaustedDraft(&options),
        &mut crate::agent_task_finalization::RealAgentTaskPrFinalizationBackend,
        stores,
    )?;
    let reason = cook_stop_reason(
        "Cook stopped retrying",
        "the configured attempt budget ran out",
        &format!("Inspect the last attempt with `homeboy agent-task diagnose {cook_id}`"),
    );
    Ok(stores.report(CookReportInput {
        cook_id,
        status: CookStatus::RetriesExhausted,
        disposition: CookDisposition::Terminal,
        attempts,
        finalization: None,
        stop_reason: Some(reason),
        exit_code: 1,
        invocation_latest_run_id: Some(&run_id),
    }))
}

/// The Cook-wide inputs one attempt settlement reads.
struct CookAttemptScope<'a, 'o> {
    stores: CookStores<'a>,
    options: &'a CookRequest,
    executor: &'a SharedAgentTaskExecutor,
    durable_observer: Option<&'a CookProgressObserver<'o>>,
    cook_id: &'a str,
    verification_pending_continuation: bool,
    attempt_limit: u32,
}

/// The attempt-loop position a settlement advances.
struct CookAttemptCursor {
    run_id: String,
    attempt: u32,
    attempts: Vec<AgentTaskCookAttemptReport>,
    next_plan: Option<AgentTaskPlan>,
    budget_limit: Option<AgentTaskExecutionBudget>,
    observed_budget_used: ExecutionBudgetUsage,
    remediation_category_usage: ExecutionBudgetUsage,
    /// Transient substrate failures of the current semantic attempt: the
    /// attempt they were observed on, when the first was observed, and how
    /// many replacements they took (#17801).
    transient_failures: Option<(u32, std::time::Instant, usize)>,
}

/// Settles an attempt whose dispatch failed: records the pre-execution
/// failure, then stops the Cook or replaces the attempt's run for a bounded
/// transport retry.
fn settle_failed_dispatch(
    scope: &CookAttemptScope<'_, '_>,
    cursor: CookAttemptCursor,
    plan: AgentTaskPlan,
    failed_dispatch_plan: Option<AgentTaskPlan>,
    error: Error,
) -> Result<ControlFlow<AgentTaskRunResult<AgentTaskCookReport>, CookAttemptCursor>> {
    let CookAttemptScope {
        stores,
        options,
        cook_id,
        ..
    } = *scope;
    let store = stores.recipe;
    let lifecycle_store = stores.lifecycle;
    let cook_id = cook_id.to_owned();
    let CookAttemptCursor {
        mut run_id,
        attempt,
        mut attempts,
        next_plan: _,
        budget_limit,
        observed_budget_used,
        remediation_category_usage,
        mut transient_failures,
    } = cursor;
    // The loop took this attempt's plan; a replacement run inherits it.
    let next_plan;
    if let Some(dispatch_plan) = failed_dispatch_plan.as_ref() {
        // Baseline cleanup runs when the dispatch scope exits. Restore
        // the exact continuation contract only after that cleanup so
        // retry never loses its controller-owned plan.
        agent_task_lifecycle::persist_controller_plan_in_store(
            lifecycle_store,
            &run_id,
            dispatch_plan,
        )?;
    }
    let mut error = error;
    if let Some(report) = super::cook_pre_execution::defer_transient_transport_failure(
        stores, &cook_id, &run_id, &mut error,
    )? {
        return Ok(ControlFlow::Break(report));
    }
    let record = match rooted_status(lifecycle_store, &run_id) {
        Ok(record)
            if record.state().is_terminal()
                || (record.state() == homeboy_lifecycle_contract::RunExecutionState::Running
                    && !super::cook_recipe::has_unambiguous_zero_execution(&record)) =>
        {
            Some(record)
        }
        // A busy or pressured runner still refusing the dispatch after its
        // in-process admission wait is a wait, never a terminal failure
        // (#19858): the zero-execution attempt returns to resource admission
        // without spending provider or recovery budget.
        _ if !lab_admission_wait_exhausted(&error.details)
            && error.details.get("substrate_waited_seconds").is_some()
            && homeboy_core::admission_verdict::AdmissionVerdict::for_error(&error).is_wait()
            && !provider_lookup_cancelled(lifecycle_store, &cook_id, &run_id)
            && agent_task_lifecycle::defer_cook_runtime_admission_in_store(
                lifecycle_store,
                &run_id,
                None,
            )? =>
        {
            return Ok(ControlFlow::Break(queued_for_runner_capacity(
                stores, options,
            )));
        }
        _ => {
            // A queue claim marks the controller Running before any
            // provider receives work. Record its admission failure
            // through the same owner as an unclaimed Queued attempt.
            // Accepted/ambiguous execution and terminal winners stay
            // owned by their existing lifecycle above.
            let phase = pre_execution_failure_phase(
                &error,
                options.provider_transport.attempt_dispatcher.as_deref(),
            );
            record_pre_execution_failure(lifecycle_store, &plan, &run_id, &error, phase)?;
            rooted_status(lifecycle_store, &run_id).ok()
        }
    };
    let pre_execution_failure = pre_execution_failure_details(record.as_ref(), &error);
    lifecycle_store.record_cook_attempt(&cook_id, attempt, &run_id)?;
    attempts.push(AgentTaskCookAttemptReport {
        attempt,
        run_id: run_id.clone(),
        run_state: record
            .as_ref()
            .map(|record| format!("{:?}", record.state()))
            .unwrap_or_else(|| "DispatchFailed".to_string()),
        promotion: None,
        feedback: None,
    });
    // A dispatch error can arrive after the agent's result. Do
    // not spend a transport retry on an already-executed attempt.
    let retry = if error.code == homeboy_core::ErrorCode::GitTransientTransport
        || super::cook_pre_execution::environment_repair(&error).is_some()
    {
        PreProviderRetry::Stop
    } else if super::cook_pre_execution::cook_attempt_reached_agent(lifecycle_store, &run_id) {
        if record
            .as_ref()
            .is_some_and(|record| record.state().is_terminal() && record.has_cook_agent_progress())
        {
            // The dispatch boundary above left the terminal result
            // alone. Attach the failure without replacing its output.
            let phase = pre_execution_failure_phase(
                &error,
                options.provider_transport.attempt_dispatcher.as_deref(),
            );
            record_pre_execution_failure(lifecycle_store, &plan, &run_id, &error, phase)?;
        }
        PreProviderRetry::Stop
    } else if !lab_admission_wait_exhausted(&error.details)
        && record
            .as_ref()
            .is_some_and(durable_transient_pre_execution_failure)
        && (!transient_infrastructure_failure(&error)
            || error.details["observation_unavailable"] == true
                && error.details.get("substrate_waited_seconds").is_some())
    {
        // A durable transient refusal (including one reported as
        // validation) gets a bounded replacement, unless the Lab
        // handoff already spent its admission budget.
        PreProviderRetry::Replace
    } else {
        pre_provider_retry(&error, &pre_execution_failure)
    };
    let transient = retry == PreProviderRetry::Wait;
    if retry == PreProviderRetry::Stop {
        return Ok(ControlFlow::Break(pre_execution_failure_report(
            stores,
            cook_id,
            attempts,
            pre_execution_failure,
            error,
            Some(&run_id),
        )));
    }
    let (started, exempt) = match transient_failures {
        Some((recorded, started, exempt)) if recorded == attempt => (started, exempt),
        _ => (std::time::Instant::now(), 0),
    };
    if transient {
        if !wait_out_transient_failure(lifecycle_store, &cook_id, started, exempt, &error) {
            if provider_lookup_cancelled(lifecycle_store, &cook_id, &run_id) {
                return Ok(ControlFlow::Break(stores.report(CookReportInput {
                    cook_id,
                    status: CookStatus::Cancelled,
                    disposition: CookDisposition::Terminal,
                    attempts,
                    finalization: None,
                    stop_reason: Some(cook_stop_reason(
                        "Cook cancelled before the agent started",
                        "the admission wait was cancelled",
                        "No recovery is needed unless you want to restart the task",
                    )),
                    exit_code: 1,
                    invocation_latest_run_id: Some(&run_id),
                })));
            }
            let exhausted = cook_admission_exhausted(
                format!(
                    "the admission wait timed out after {}",
                    super::cook_activity::format_duration(started.elapsed().as_secs())
                ),
                error,
            );
            return Ok(ControlFlow::Break(pre_execution_failure_report(
                stores,
                cook_id,
                attempts,
                pre_execution_failure,
                exhausted,
                Some(&run_id),
            )));
        }
        transient_failures = Some((attempt, started, exempt + 1));
    } else if !transport_retry_available(store, &cook_id, attempt, exempt)?
        && !transport_admission_reset_available(record.as_ref())
    {
        let exhausted = cook_admission_exhausted("no transport retries remain", error);
        return Ok(ControlFlow::Break(pre_execution_failure_report(
            stores,
            cook_id,
            attempts,
            pre_execution_failure,
            exhausted,
            Some(&run_id),
        )));
    }
    let next_run_id = next_transport_retry_run_id(&run_id);
    store.record_recipe_attempt_replacement(&cook_id, &run_id, &next_run_id)?;
    materialize_cook_attempt_with_stores(store, lifecycle_store, &cook_id, &next_run_id, &plan)?;
    run_id = next_run_id;
    next_plan = Some(plan);
    Ok(ControlFlow::Continue(CookAttemptCursor {
        run_id,
        attempt,
        attempts,
        next_plan,
        budget_limit,
        observed_budget_used,
        remediation_category_usage,
        transient_failures,
    }))
}

/// Report the end of admission without replacing the attempt's durable refusal.
fn cook_admission_exhausted(outcome: impl std::fmt::Display, refusal: Error) -> Error {
    let mut error = Error::new(
        homeboy_core::ErrorCode::CookAdmissionExhausted,
        format!("{outcome}; last refusal: {}", refusal_message(&refusal)),
        Value::Null,
    );
    error.hints = refusal.hints;
    if refusal.details["substrate_wait"] == "runner_connect" {
        let runner_id = refusal.details["runner_id"].as_str().or_else(|| {
            (refusal.details["field"] == "runner")
                .then_some(refusal.details["id"].as_str())
                .flatten()
        });
        if let Some(runner_id) = runner_id {
            let command = format!("homeboy runner connect {runner_id}");
            if !error.message.contains(&command)
                && !error
                    .hints
                    .iter()
                    .any(|hint| hint.message.contains(&command))
            {
                error = error.with_hint(format!("Reconnect the runner with `{command}`"));
            }
        }
    }
    error
}

/// A dispatched attempt's durable outcome, read back for its decision.
struct ObservedCookAttempt {
    record: agent_task_lifecycle::AgentTaskRunRecord,
    plan: AgentTaskPlan,
    source_request: crate::agent_task::AgentTaskRequest,
    aggregate: AgentTaskAggregate,
}

/// What reading a dispatched attempt back yields.
enum CookAttemptObservation {
    /// The attempt already ended the Cook or advanced the loop.
    Settled(ControlFlow<AgentTaskRunResult<AgentTaskCookReport>, CookAttemptCursor>),
    /// The attempt's durable outcome, awaiting a decision.
    Observed(CookAttemptCursor, Box<ObservedCookAttempt>),
}

/// Settles one dispatched attempt: reads its durable outcome, then verifies
/// and promotes its candidate and decides the next step. Each phase runs in
/// its own stack frame. `Break` carries the Cook's report; `Continue` carries
/// the cursor for the next attempt.
fn settle_cook_attempt(
    scope: &CookAttemptScope<'_, '_>,
    side_effects: &mut CookSideEffects<'_>,
    cursor: CookAttemptCursor,
) -> Result<ControlFlow<AgentTaskRunResult<AgentTaskCookReport>, CookAttemptCursor>> {
    let record = read_dispatched_attempt_record(scope, &cursor)?;
    // Do not interrupt an accepted provider job. Consume a sibling's red
    // verdict as soon as this attempt returns, before any follow-up dispatch.
    if record.state().is_terminal() && !scope.verification_pending_continuation {
        if let Some((gate, reason)) = super::cook_baseline::workflow_red_base(
            scope.options,
            scope.stores.lifecycle,
            cook_gate_base_sha,
        )? {
            let mut attempts = cursor.attempts;
            attempts.push(AgentTaskCookAttemptReport {
                attempt: cursor.attempt,
                run_id: cursor.run_id.clone(),
                run_state: format!("{:?}", record.state()),
                promotion: None,
                feedback: None,
            });
            return Ok(ControlFlow::Break(stop_on_red_base(
                &scope.stores,
                scope.options,
                &cursor.run_id,
                attempts,
                &serde_json::json!([gate]),
                reason,
            )?));
        }
    }
    match observe_cook_attempt(scope, cursor, record)? {
        CookAttemptObservation::Settled(step) => Ok(step),
        CookAttemptObservation::Observed(cursor, observed) => {
            decide_cook_attempt(scope, side_effects, cursor, *observed)
        }
    }
}

/// Records a dispatched attempt on its Cook and reads back its converged
/// lifecycle record. Runs in its own stack frame: status convergence re-enters
/// the lifecycle store and Cook recipe.
fn read_dispatched_attempt_record(
    scope: &CookAttemptScope<'_, '_>,
    cursor: &CookAttemptCursor,
) -> Result<Box<agent_task_lifecycle::AgentTaskRunRecord>> {
    let lifecycle_store = scope.stores.lifecycle;
    let CookAttemptCursor {
        run_id, attempt, ..
    } = cursor;
    lifecycle_store.record_cook_attempt(scope.cook_id, *attempt, run_id)?;
    let rooted_promotion_continuation = scope.verification_pending_continuation;
    let mut record = if rooted_promotion_continuation {
        lifecycle_store.read_record(run_id)?
    } else {
        rooted_status(lifecycle_store, run_id)?
    };
    // A local controller can disappear after the provider ledger records a
    // terminal result but before the run projection is terminalized. Repair
    // only this Cook attempt, never the active fleet, before deciding whether
    // an absent aggregate is safe to continue from.
    if record.state() == homeboy_lifecycle_contract::RunExecutionState::Running
        && record.is_stale_running()
        && record.totals.is_none()
    {
        super::reconcile_run_in_store(lifecycle_store, run_id, false)?;
        record = if rooted_promotion_continuation {
            lifecycle_store.read_record(run_id)?
        } else {
            rooted_status(lifecycle_store, run_id)?
        };
    }
    Ok(Box::new(record))
}

/// Reads a dispatched attempt's durable record, plan, and aggregate, settling
/// the attempts that end or replace themselves before a decision.
fn observe_cook_attempt(
    scope: &CookAttemptScope<'_, '_>,
    cursor: CookAttemptCursor,
    record: Box<agent_task_lifecycle::AgentTaskRunRecord>,
) -> Result<CookAttemptObservation> {
    let CookAttemptScope {
        stores,
        options,
        cook_id,
        attempt_limit,
        ..
    } = *scope;
    let store = stores.recipe;
    let lifecycle_store = stores.lifecycle;
    let cook_id = cook_id.to_owned();
    let CookAttemptCursor {
        mut run_id,
        mut attempt,
        mut attempts,
        mut next_plan,
        mut budget_limit,
        mut observed_budget_used,
        remediation_category_usage,
        transient_failures,
    } = cursor;
    let record = *record;
    let controller_owned_staging = record.lab_staging_controller_job_id().is_some();
    // This invocation owns the exact attempt, not its mission's latest
    // retry. Cancellation must end the observer and release its pin.
    if record.state() == homeboy_lifecycle_contract::RunExecutionState::Cancelled {
        attempts.push(AgentTaskCookAttemptReport {
            attempt,
            run_id: run_id.clone(),
            run_state: format!("{:?}", record.state()),
            promotion: None,
            feedback: None,
        });
        return Ok(CookAttemptObservation::Settled(ControlFlow::Break(
            stores.report(CookReportInput {
                cook_id,
                status: CookStatus::Cancelled,
                disposition: CookDisposition::Terminal,
                attempts,
                finalization: None,
                stop_reason: Some("exact Cook attempt was cancelled".to_string()),
                exit_code: 1,
                invocation_latest_run_id: Some(&run_id),
            }),
        )));
    }
    if matches!(
        record.state(),
        homeboy_lifecycle_contract::RunExecutionState::Queued
            | homeboy_lifecycle_contract::RunExecutionState::Running
    ) && (record.runner_job_id().is_some() || controller_owned_staging)
    {
        // Detached staging or runner handoff has a durable owner. It owns
        // timeout and provider rotation, so Cook must not read a future
        // aggregate before that owner has produced it.
        attempts.push(AgentTaskCookAttemptReport {
            attempt,
            run_id: run_id.clone(),
            run_state: format!("{:?}", record.state()),
            promotion: None,
            feedback: None,
        });
        return Ok(CookAttemptObservation::Settled(ControlFlow::Break(
            stores.report(CookReportInput {
                cook_id,
                status: CookStatus::InFlight,
                disposition: CookDisposition::InFlight,
                attempts,
                finalization: None,
                stop_reason: Some("provider attempt accepted by the runner daemon".to_string()),
                exit_code: 0,
                invocation_latest_run_id: Some(&run_id),
            }),
        )));
    }
    let plan = lifecycle_store.read_controller_plan(&run_id)?;
    budget_limit.get_or_insert_with(|| plan.options.execution_budget.clone());
    let Some(source_request) = plan.tasks.first().cloned() else {
        return Ok(CookAttemptObservation::Settled(ControlFlow::Break(
            stores.report(CookReportInput {
                cook_id,
                status: CookStatus::PolicyFailure,
                disposition: CookDisposition::Terminal,
                attempts,
                finalization: None,
                stop_reason: Some(
                    "agent-task cook requires a plan with one source task".to_string(),
                ),
                exit_code: 1,
                invocation_latest_run_id: Some(&run_id),
            }),
        )));
    };
    validate_cook_candidate_group(&plan)?;
    if let Some(finalization) = super::recorded_finalization_receipt(&record.metadata)
        .filter(|finalization| !finalization.is_null())
        .cloned()
    {
        // A terminal child may outlive its coordinator. Its finalization is
        // the durable completion receipt, so harvesting it must not repeat
        // promotion, gates, or any provider-facing work.
        let (status, published) = super::cook_delivery::publication_status(&finalization);
        let exit_code = if published { 0 } else { 1 };
        attempts.push(AgentTaskCookAttemptReport {
            attempt,
            run_id: run_id.clone(),
            run_state: format!("{:?}", record.state()),
            promotion: None,
            feedback: None,
        });
        return Ok(CookAttemptObservation::Settled(ControlFlow::Break(
            stores.report(CookReportInput {
                cook_id,
                status,
                disposition: CookDisposition::Terminal,
                attempts,
                finalization: Some(finalization),
                stop_reason: None,
                exit_code,
                invocation_latest_run_id: Some(&run_id),
            }),
        )));
    }
    let failure = &record.metadata["pre_execution_failure"];
    let failure_code =
        homeboy_core::ErrorCode::from_str(failure["error_code"].as_str().unwrap_or_default());
    let terminal_dispatch_failure = if lab_admission_wait_exhausted(&failure["details"]) {
        Some((
            failure_code.unwrap_or(homeboy_core::ErrorCode::RunnerLabUnavailable),
            "Lab admission wait expired",
        ))
    } else if failure_code == Some(homeboy_core::ErrorCode::DependencyHydrationFailed) {
        Some((
            homeboy_core::ErrorCode::DependencyHydrationFailed,
            "Lab dependency hydration failed",
        ))
    } else {
        None
    };
    if let Some((code, default_message)) = terminal_dispatch_failure {
        let error = Error::new(
            code,
            failure["message"].as_str().unwrap_or(default_message),
            failure["details"].clone(),
        );
        attempts.push(AgentTaskCookAttemptReport {
            attempt,
            run_id: run_id.clone(),
            run_state: format!("{:?}", record.state()),
            promotion: None,
            feedback: None,
        });
        return Ok(CookAttemptObservation::Settled(ControlFlow::Break(
            pre_execution_failure_report(
                stores,
                cook_id,
                attempts,
                pre_execution_failure_details(Some(&record), &error),
                error,
                Some(&run_id),
            ),
        )));
    }
    if durable_transient_pre_execution_failure(&record)
        && transport_retry_available(store, &cook_id, attempt, 0)?
    {
        // A resumed or detached attempt can publish its failure aggregate
        // before the Cook sees it. Replay the recipe, not that aggregate.
        agent_task_lifecycle::admit_lab_pre_execution_replay(&record, &plan)?;
        if let Some((_, next_run_id)) = claim_pre_artifact_interruption_retry_with_stores(
            (store, lifecycle_store),
            &cook_id,
            attempt,
            &run_id,
            &plan,
            true,
        )? {
            materialize_cook_attempt_with_stores(
                store,
                lifecycle_store,
                &cook_id,
                &next_run_id,
                &plan,
            )?;
            attempts.push(AgentTaskCookAttemptReport {
                attempt,
                run_id,
                run_state: format!("{:?}", record.state()),
                promotion: None,
                feedback: None,
            });
            run_id = next_run_id;
            next_plan = Some(plan);
            return Ok(CookAttemptObservation::Settled(ControlFlow::Continue(
                CookAttemptCursor {
                    run_id,
                    attempt,
                    attempts,
                    next_plan,
                    budget_limit,
                    observed_budget_used,
                    remediation_category_usage,
                    transient_failures,
                },
            )));
        }
    }
    let persisted_terminal_promotion = if super::CookDelivery::from_run_metadata(&record.metadata)
        .is_some_and(|delivery| delivery.awaits_verification())
    {
        None
    } else {
        super::cook_promotion::persisted_promotion_for_attempt_in_store(lifecycle_store, &run_id)?
    };
    let aggregate = match lifecycle_store.read_aggregate(&run_id) {
        Ok(aggregate) => aggregate,
        // An aggregate path is authoritative evidence that an aggregate was
        // committed. Its read failure must surface for repair rather than be
        // misclassified as an interruption and bypass immutable output.
        Err(_error) if record.state().is_terminal() && record.totals.is_none() => {
            if let Some(promotion) = persisted_terminal_promotion {
                let feedback = evaluate_cook_loop(AgentTaskCookLoopOptions {
                    source_request,
                    promotion_report: promotion.clone(),
                    attempt,
                    max_attempts: attempt_limit,
                    source_run_id: Some(run_id.clone()),
                    current_diff: gate_feedback_current_diff(&promotion),
                    review_form: None,
                    metadata: serde_json::json!({
                        "previous_failure_set": Value::Null,
                        "intentional_no_change": Value::Null,
                    }),
                });
                attempts.push(AgentTaskCookAttemptReport {
                    attempt,
                    run_id: run_id.clone(),
                    run_state: format!("{:?}", record.state()),
                    promotion: Some(promotion.clone()),
                    feedback: Some(feedback.clone()),
                });
                let (status, stop_reason, exit_code) = match feedback.status {
                        AgentTaskCookLoopStatus::GreenCompleted
                            if options.finalization.no_finalize =>
                        {
                            (
                                CookStatus::GreenNoFinalize,
                                super::cook_delivery::deliver_local_candidate(
                                    lifecycle_store, &cook_id, &run_id, &promotion,
                                )?,
                                0,
                            )
                        }
                        AgentTaskCookLoopStatus::BaselineRed => (
                            CookStatus::BaselineRed,
                            "loaded the terminal persisted promotion with inherited baseline failures",
                            1,
                        ),
                        AgentTaskCookLoopStatus::Gate(GateVerdict::NoChanges) => (
                            CookStatus::Gate(GateVerdict::NoChanges),
                            "loaded the terminal persisted no-changes promotion",
                            1,
                        ),
                        AgentTaskCookLoopStatus::AgentReportedIncomplete => (
                            CookStatus::CandidateRecoverable,
                            "loaded the terminal persisted promotion; the agent's review form declares the task incomplete, so it was not published",
                            1,
                        ),
                        AgentTaskCookLoopStatus::Gate(GateVerdict::NoChangesGateFailed) => (
                            CookStatus::Gate(GateVerdict::NoChangesGateFailed),
                            "loaded the terminal persisted no-changes gate failure",
                            1,
                        ),
                        _ => (
                            CookStatus::DurableFailure,
                            "loaded the terminal persisted promotion, but finalization evidence is absent from the authoritative source observation",
                            1,
                        ),
                    };
                return Ok(CookAttemptObservation::Settled(ControlFlow::Break(
                    stores.report(CookReportInput {
                        cook_id,
                        status,
                        disposition: CookDisposition::Terminal,
                        attempts,
                        finalization: None,
                        stop_reason: Some(stop_reason.to_string()),
                        exit_code,
                        invocation_latest_run_id: Some(&run_id),
                    }),
                )));
            }
            let phase = pre_artifact_interruption_phase(&record);
            if let Some(stop) = homeboy_runner_contract::find_resource_guard_stop(&record.metadata)
            {
                // The runner stopped the job at its resource guard: the
                // same attempt would hit it again, so it is never a
                // transport retry (#18418).
                attempts.push(AgentTaskCookAttemptReport {
                    attempt,
                    run_id: run_id.clone(),
                    run_state: format!("{:?}", record.state()),
                    promotion: None,
                    feedback: None,
                });
                let mut report = pre_artifact_interruption_report(
                        stores,
                        cook_id,
                        attempts,
                        &run_id,
                        phase,
                        format!(
                            "attempt {attempt}'s runner job was stopped by its resource guard ({}); the Cook stopped instead of retrying it",
                            stop.violation.operator_message()
                        ),
                        1,
                    );
                apply_resource_guard_stop(
                    &mut report,
                    &record.metadata,
                    &record.run_id,
                    record.runner_id(),
                );
                return Ok(CookAttemptObservation::Settled(ControlFlow::Break(report)));
            }
            if phase == PreArtifactInterruptionPhase::RunnerResultNotProjected {
                attempts.push(AgentTaskCookAttemptReport {
                    attempt,
                    run_id: run_id.clone(),
                    run_state: format!("{:?}", record.state()),
                    promotion: None,
                    feedback: None,
                });
                return Ok(CookAttemptObservation::Settled(ControlFlow::Break(pre_artifact_interruption_report(stores,
                        cook_id,
                        attempts,
                        &run_id,
                        phase,
                        format!(
                            "attempt {attempt}'s runner job succeeded, but no agent-task aggregate could be projected from its result; the provider's work is retained in the runner result, so the Cook stopped instead of running the provider again. Inspect it with `homeboy runs show {run_id}`"
                        ),
                        1,
                    ))));
            }
            // Aggregates normally provide this accounting. A missing
            // aggregate must still carry only ledger-proven executions
            // into later remediation budget decisions.
            observed_budget_used.executions = observed_budget_used
                .executions
                .saturating_add(pre_artifact_execution_count(&record));
            attempts.push(AgentTaskCookAttemptReport {
                attempt,
                run_id: run_id.clone(),
                run_state: format!("{:?}", record.state()),
                promotion: None,
                feedback: None,
            });
            let replace_semantic_attempt =
                phase == PreArtifactInterruptionPhase::BeforeProviderStart;
            if !replace_semantic_attempt && attempt >= attempt_limit {
                publish_cook_candidate(
                    &cook_id,
                    CookPublication::ExhaustedDraft(options),
                    &mut crate::agent_task_finalization::RealAgentTaskPrFinalizationBackend,
                    stores,
                )?;
                return Ok(CookAttemptObservation::Settled(ControlFlow::Break(pre_artifact_interruption_report(stores,
                        cook_id,
                        attempts,
                        &run_id,
                        phase,
                        format!(
                            "attempt {attempt} is terminal without aggregate evidence ({}) and the Cook retry budget is exhausted; inspect durable provider execution metadata before starting a new Cook",
                            phase.name(),
                        ),
                        1,
                    ))));
            }
            let budget_limit = budget_limit
                .as_ref()
                .expect("budget is initialized from the loaded attempt plan");
            if budget_remaining(budget_limit, observed_budget_used).is_none() {
                return Ok(CookAttemptObservation::Settled(ControlFlow::Break(pre_artifact_interruption_report(stores,
                        cook_id,
                        attempts,
                        &run_id,
                        phase,
                        format!(
                            "attempt {attempt} is terminal without aggregate evidence ({}) and its ledger-proven provider execution exhausts the Cook provider budget; inspect the durable attempt before increasing the budget",
                            phase.name(),
                        ),
                        1,
                    ))));
            }
            if replace_semantic_attempt
                && !transport_retry_available(
                    store,
                    &cook_id,
                    attempt,
                    transient_failures
                        .filter(|(recorded, _, _)| *recorded == attempt)
                        .map_or(0, |(_, _, exempt)| exempt),
                )?
                && !transport_admission_reset_available(Some(&record))
            {
                return Ok(CookAttemptObservation::Settled(ControlFlow::Break(pre_artifact_interruption_report(stores,
                        cook_id,
                        attempts,
                        &run_id,
                        phase,
                        format!(
                            "attempt {attempt} stopped before provider start after its bounded transport retry; repair the runner or controller transport before continuing"
                        ),
                        1,
                    ))));
            }
            match claim_pre_artifact_interruption_retry_with_stores(
                (store, lifecycle_store),
                &cook_id,
                attempt,
                &run_id,
                &plan,
                replace_semantic_attempt,
            )? {
                Some((next_attempt, next_run_id)) => {
                    run_id = next_run_id;
                    next_plan = Some(plan);
                    if !replace_semantic_attempt {
                        attempt = next_attempt;
                    }
                    return Ok(CookAttemptObservation::Settled(ControlFlow::Continue(
                        CookAttemptCursor {
                            run_id,
                            attempt,
                            attempts,
                            next_plan,
                            // The shadowed limit is the initialized budget.
                            budget_limit: Some(budget_limit.clone()),
                            observed_budget_used,
                            remediation_category_usage,
                            transient_failures,
                        },
                    )));
                }
                None => {
                    return Ok(CookAttemptObservation::Settled(ControlFlow::Break(pre_artifact_interruption_report(stores,
                            cook_id,
                            attempts,
                            &run_id,
                            phase,
                            format!(
                                "attempt {attempt} is terminal without aggregate evidence ({}) and another controller is claiming its retry; resume Cook after the durable claim completes",
                                phase.name(),
                            ),
                            0,
                        ))));
                }
            }
        }
        Err(error) => return Err(error),
    };
    Ok(CookAttemptObservation::Observed(
        CookAttemptCursor {
            run_id,
            attempt,
            attempts,
            next_plan,
            budget_limit,
            observed_budget_used,
            remediation_category_usage,
            transient_failures,
        },
        Box::new(ObservedCookAttempt {
            record,
            plan,
            source_request,
            aggregate,
        }),
    ))
}

/// Verifies and promotes an observed attempt's candidate and decides whether
/// the Cook ends, retries, or dispatches a follow-up.
fn decide_cook_attempt(
    scope: &CookAttemptScope<'_, '_>,
    side_effects: &mut CookSideEffects<'_>,
    cursor: CookAttemptCursor,
    observed: ObservedCookAttempt,
) -> Result<ControlFlow<AgentTaskRunResult<AgentTaskCookReport>, CookAttemptCursor>> {
    let CookAttemptScope {
        stores,
        options,
        executor,
        durable_observer,
        cook_id,
        verification_pending_continuation,
        attempt_limit,
        ..
    } = *scope;
    let store = stores.recipe;
    let lifecycle_store = stores.lifecycle;
    let cook_id = cook_id.to_owned();
    let CookAttemptCursor {
        mut run_id,
        mut attempt,
        mut attempts,
        next_plan,
        budget_limit,
        mut observed_budget_used,
        mut remediation_category_usage,
        transient_failures,
    } = cursor;
    let ObservedCookAttempt {
        record,
        plan,
        source_request,
        aggregate,
    } = observed;
    // A failed harvest never produced a promotable outcome, even when the
    // lifecycle record allows the driver to enter terminal continuation.
    if let Some(diagnostic) = aggregate
        .outcomes
        .iter()
        .find_map(crate::agent_task::AgentTaskOutcome::committed_harvest_git_failure)
        .filter(|_| {
            record.state() != homeboy_lifecycle_contract::RunExecutionState::Cancelled
                && record.candidate_adoption.is_none()
        })
    {
        let pre_provider = record.provider_executions_consumed() == 0;
        attempts.push(AgentTaskCookAttemptReport {
            attempt,
            run_id: run_id.clone(),
            run_state: format!("{:?}", record.state()),
            promotion: None,
            feedback: None,
        });
        let reason = format!(
            "{}: {}",
            diagnostic.class,
            redact_diagnostic_text(&diagnostic.message)
        );
        let mut report = stores.report(CookReportInput {
            cook_id,
            status: if pre_provider {
                CookStatus::PreExecutionFailure
            } else {
                CookStatus::DurableFailure
            },
            disposition: CookDisposition::Terminal,
            attempts,
            finalization: None,
            stop_reason: Some(reason),
            exit_code: 1,
            invocation_latest_run_id: Some(&run_id),
        });
        report.value.terminal_phase = Some(
            if pre_provider {
                "committed_harvest_preflight"
            } else {
                "committed_harvest"
            }
            .into(),
        );
        report.value.terminal_failure_classification = Some(diagnostic.class.clone());
        return Ok(ControlFlow::Break(report));
    }
    let rooted_promotion_continuation = verification_pending_continuation;
    let replayed_runner_result = record.metadata["terminal_transport_recovery"]
        == agent_task_lifecycle::DAEMON_RUNNER_RESULT_REPLAY;
    if aggregate.outcomes.iter().any(|outcome| {
        outcome.status == crate::agent_task::AgentTaskOutcomeStatus::Failed
            && outcome.diagnostics.iter().any(|diagnostic| {
                diagnostic.class == "agent_task.workspace_snapshot_invalidated"
                    && diagnostic.data["pre_provider"] == Value::Bool(true)
            })
    }) {
        let error = Error::validation_invalid_argument(
            "workspace",
            "Cook workspace snapshot was invalidated before provider execution",
            Some(run_id.clone()),
            None,
        )
        .with_retryable(true);
        let transitioned =
            lifecycle_store.record_workspace_snapshot_fence_invalidation(&run_id, &plan, &error)?;
        if transitioned.metadata["pre_execution_failure"]["phase"]
            == Value::String("workspace_snapshot_fence".to_string())
            && transitioned.metadata["pre_execution_failure"]["retryable"] == Value::Bool(true)
            && transitioned.provider_executions_consumed() == 0
        {
            let failure = pre_execution_failure_details(Some(&transitioned), &error);
            attempts.push(AgentTaskCookAttemptReport {
                attempt,
                run_id: run_id.clone(),
                run_state: format!("{:?}", transitioned.state()),
                promotion: None,
                feedback: None,
            });
            return Ok(ControlFlow::Break(pre_execution_failure_report(
                stores,
                cook_id,
                attempts,
                failure,
                error,
                Some(&run_id),
            )));
        }
    }
    observed_budget_used.add(execution_budget_usage(&aggregate));
    let mut budget_used = observed_budget_used;
    budget_used.same_provider_retries = budget_used
        .same_provider_retries
        .saturating_add(remediation_category_usage.same_provider_retries);
    budget_used.provider_rotations = budget_used
        .provider_rotations
        .saturating_add(remediation_category_usage.provider_rotations);
    let adopted_continuation = if rooted_promotion_continuation {
        None
    } else {
        adopted_attempt_is_ready_for_cook_continuation(lifecycle_store, &record)?
    };
    // A verification-pending marker is not a promotion report: its
    // operation owner must finish before Cook inspects candidate proof.
    let verification_pending = record
        .metadata
        .pointer("/cook_delivery/artifacts/promotion/status")
        .and_then(Value::as_str)
        == Some("verification_pending");
    let review_form_unavailable = !verification_pending
        && persisted_promotion_for_attempt_in_store(lifecycle_store, &run_id)?
            .is_some_and(|promotion| promotion.applied_with_passing_verdict())
        && !matches!(review_form_from_aggregate(&aggregate), Ok(Some(form)) if form.validate(crate::agent_task_review_dossier::PrTitlePolicy::from_plan(&options.identity.initial_plan)).is_ok());
    let recorded_status =
        super::CookOutcome::from_run_metadata(&record.metadata).and_then(|outcome| outcome.status);
    if let Some(status @ (CookStatus::IntentionalNoChange | CookStatus::NoCandidate)) =
        recorded_status
    {
        let declaration = intentional_no_change_from_aggregate(&aggregate).ok_or_else(|| {
            Error::validation_invalid_argument(
                "intentional_no_change",
                "persisted no-change terminal status requires its durable provider declaration",
                Some(run_id.clone()),
                None,
            )
        })?;
        let review_form = review_form_from_aggregate(&aggregate)?;
        attempts.push(AgentTaskCookAttemptReport {
            attempt,
            run_id: run_id.clone(),
            run_state: format!("{:?}", record.state()),
            promotion: None,
            feedback: None,
        });
        let is_refusal = status == CookStatus::NoCandidate;
        let mut report = stores.report(CookReportInput {
                cook_id,
                status,
                disposition: CookDisposition::Terminal,
                attempts,
                finalization: None,
                stop_reason: Some("Cook restored its exact verified intentional no-change terminal result from durable state".to_string()),
                exit_code: i32::from(is_refusal),
                invocation_latest_run_id: Some(&run_id),
            });
        report.value.intentional_no_change = Some(AgentTaskCookIntentionalNoChangeReport {
            declaration,
            review_form,
        });
        if is_refusal {
            report.value.terminal_phase = Some("candidate_selection".to_string());
            report.value.terminal_failure_classification = Some("no_candidate".to_string());
        }
        return Ok(ControlFlow::Break(report));
    }
    // Only the adopted attempt itself carries adoption authority past a
    // terminal state; a failed form-only continuation of it does not.
    use agent_task_lifecycle::CookRunPhase::{Continuing, Succeeded};
    let state = agent_task_lifecycle::CookRunState::of(&record);
    if !(state.recoverable || matches!(state.phase, Succeeded | Continuing))
        && (adopted_continuation.is_none() || record.candidate_adoption.is_none())
        && !review_form_unavailable
    {
        attempts.push(AgentTaskCookAttemptReport {
            attempt,
            run_id: run_id.clone(),
            run_state: format!("{:?}", record.state()),
            promotion: None,
            feedback: None,
        });
        let remaining_budget = budget_limit
            .as_ref()
            .and_then(|budget| budget_remaining(budget, budget_used));
        let no_candidate_reason = (record.state()
            == homeboy_lifecycle_contract::RunExecutionState::Failed)
            .then(|| incomplete_no_candidate_reason(&aggregate))
            .flatten();
        let cargo_admission_failure = aggregate
            .outcomes
            .iter()
            .flat_map(|outcome| &outcome.diagnostics)
            .find(|diagnostic| {
                crate::agent_task_provider::is_cargo_admission_failure(&diagnostic.class)
                    && diagnostic.data["pre_provider"] == Value::Bool(true)
            });
        let credentials_rejected = record.state()
            != homeboy_lifecycle_contract::RunExecutionState::Cancelled
            && aggregate
                .outcomes
                .iter()
                .any(crate::agent_task_provider::credentials_rejected);
        if credentials_rejected {
            lifecycle_store.mutate_record(&run_id, |record| {
                record.metadata["cook_provider_auth_blocked"] = Value::Bool(true);
                true
            })?;
            return Ok(ControlFlow::Break(stores.report(CookReportInput {
                status: CookStatus::BlockedEnvironment,
                disposition: CookDisposition::Terminal,
                stop_reason: Some(format!("provider credentials were rejected; repair the configured credentials with `homeboy agent-task auth` (see `--help`), then run `homeboy agent-task recover {cook_id}`")),
                cook_id,
                attempts,
                finalization: None,
                exit_code: 1,
                invocation_latest_run_id: Some(&run_id),
            })));
        }
        let status = if recorded_status == Some(CookStatus::PreExecutionFailure)
            || cargo_admission_failure.is_some()
        {
            CookStatus::PreExecutionFailure
        } else if no_candidate_reason.is_some() {
            CookStatus::NoCandidate
        } else {
            terminal_fallback_status(record.state())
        };
        let cancelled = status == CookStatus::Cancelled;
        if !cancelled && attempt >= attempt_limit {
            publish_cook_candidate(
                &cook_id,
                CookPublication::ExhaustedDraft(options),
                &mut crate::agent_task_finalization::RealAgentTaskPrFinalizationBackend,
                stores,
            )?;
        }
        let mut report = stores.report(CookReportInput {
            cook_id,
            status,
            disposition: CookDisposition::Terminal,
            attempts,
            finalization: None,
            stop_reason: if let Some(diagnostic) = cargo_admission_failure {
                Some(redact_diagnostic_text(&diagnostic.message))
            } else if let Some(reason) = no_candidate_reason {
                Some(reason)
            } else if cancelled {
                Some(format!(
                    "Cook was cancelled: {}",
                    record.cancellation_reason().unwrap_or("cancel requested")
                ))
            } else {
                Some(terminal_stop_reason(&run_id, record.state(), &aggregate))
            },
            exit_code: 1,
            invocation_latest_run_id: Some(&run_id),
        });
        if cancelled {
            report.value.terminal_phase = Some("cancellation".to_string());
            report.value.terminal_failure_classification = Some("cancelled".to_string());
        } else if let Some(diagnostic) = cargo_admission_failure {
            report.value.terminal_phase = Some("cargo_target_admission".to_string());
            report.value.terminal_failure_classification = Some(diagnostic.class.clone());
        } else if status == CookStatus::NoCandidate {
            report.value.terminal_phase = Some("candidate_selection".to_string());
            report.value.terminal_failure_classification = Some("no_candidate".to_string());
        } else {
            make_provider_timeout_actionable(
                Some(lifecycle_store),
                &mut report,
                &aggregate,
                &plan,
                &run_id,
                remaining_budget,
                agent_task_lifecycle::has_active_provider_execution_in_store(
                    lifecycle_store,
                    &run_id,
                )
                .unwrap_or(true),
            );
            make_provider_rotation_actionable(
                Some(lifecycle_store),
                &mut report,
                &aggregate,
                &run_id,
            );
            make_startup_without_output_actionable(
                Some(lifecycle_store),
                &mut report,
                &aggregate,
                &run_id,
            );
            if report.value.terminal_phase.is_none() {
                if let Some((phase, classification, _)) = pre_provider_diagnostic_cause(
                    record.provider_executions_consumed(),
                    aggregate
                        .outcomes
                        .iter()
                        .flat_map(|outcome| &outcome.diagnostics),
                ) {
                    report.value.terminal_phase = Some(phase);
                    report.value.terminal_failure_classification = Some(classification);
                }
            }
        }
        apply_resource_guard_stop(
            &mut report,
            &record.metadata,
            &record.run_id,
            record.runner_id(),
        );
        if let Some(failure) = aggregate.outcomes.iter().find_map(|outcome| {
            outcome.diagnostics.iter().find_map(|diagnostic| {
                let code = diagnostic.data.get("failure_code")?.as_str()?;
                Some((
                    code,
                    diagnostic
                        .data
                        .get("executed_model")
                        .and_then(Value::as_str),
                    diagnostic
                        .data
                        .get("final_message_excerpt")
                        .and_then(Value::as_str),
                ))
            })
        }) {
            report.value.terminal_phase = Some("provider".to_string());
            report.value.terminal_failure_classification = Some(failure.0.to_string());
            report.value.stop_reason = Some(format!(
                    "provider finished without acceptable output (failure_code: {}; executed_model: {}; final_message: {})",
                    failure.0,
                    failure.1.unwrap_or("unknown"),
                    failure.2.unwrap_or("no final message")
                ));
        }
        return Ok(ControlFlow::Break(report));
    }

    if let Some(declaration) = intentional_no_change_from_aggregate(&aggregate) {
        let review_form = review_form_from_aggregate(&aggregate)?;
        let requires_candidate =
            no_change_requires_substantive_candidate(&declaration, &source_request);
        attempts.push(AgentTaskCookAttemptReport {
            attempt,
            run_id: run_id.clone(),
            run_state: format!("{:?}", record.state()),
            promotion: None,
            feedback: None,
        });
        let mut report = stores.report(CookReportInput {
                    cook_id,
                    status: if requires_candidate {
                        CookStatus::NoCandidate
                    } else {
                        CookStatus::IntentionalNoChange
                    },
                    disposition: CookDisposition::Terminal,
                    attempts,
                    finalization: None,
                    stop_reason: Some(
                        if declaration.verdict == AgentTaskIntentionalNoChangeVerdict::Blocked {
                            format!(
                        "provider returned a verified blocked verdict; promotion and publication were skipped{}",
                        declaration
                            .next_action
                            .is_empty()
                            .then(String::new)
                            .unwrap_or_else(|| format!("; next action: {}", declaration.next_action))
                    )
                        } else if requires_candidate {
                            format!(
                        "provider completed a verified {} review, but task policy requires a substantive candidate patch",
                        declaration.verdict
                    )
                        } else {
                            format!(
                        "provider completed a verified {} evidence-only review without a candidate patch; promotion and publication were skipped",
                        declaration.verdict
                    )
                        },
                    ),
                    exit_code: i32::from(requires_candidate),
                    invocation_latest_run_id: Some(&run_id),
                },
            );
        report.value.intentional_no_change = Some(AgentTaskCookIntentionalNoChangeReport {
            declaration,
            review_form,
        });
        if requires_candidate {
            report.value.terminal_phase = Some("candidate_selection".to_string());
            report.value.terminal_failure_classification = Some("no_candidate".to_string());
        }
        return Ok(ControlFlow::Break(report));
    }

    // Arms that end the Cook without delivery use the spine's state directly.
    let mut delivery = CookDeliveryContext {
        store,
        lifecycle_store,
        options: &options,
        side_effects,
        observer: durable_observer,
        cook_id: &cook_id,
        run_id: &run_id,
        attempt,
        attempts: &mut attempts,
    };
    let promotion = match super::cook_delivery::ensure_verified(&mut delivery, &record)? {
        ControlFlow::Continue(promotion) => promotion,
        ControlFlow::Break(report) => return Ok(ControlFlow::Break(report)),
    };

    // Keep post-gate feedback, failure recording and successor dispatch on
    // the timeline even when an early return terminalizes the attempt.
    let terminal_timing = match lifecycle_store.open_observation_initialized() {
        Ok(store) => Some(store),
        Err(error) => {
            homeboy_core::log_status!("observe", "terminal timing persistence failed: {}", error);
            None
        }
    };
    let terminal_phase = terminal_timing
        .as_ref()
        .map(|store| store.phase_timer(&run_id).into_guard("terminal.decision"));
    let review_form = if review_form_unavailable {
        None
    } else {
        review_form_from_aggregate(&aggregate).ok().flatten()
    };
    let intentional_no_change = intentional_no_change_from_aggregate(&aggregate);
    let previous_failure_set = delivery
        .attempts
        .last()
        .and_then(|attempt| attempt.feedback.as_ref())
        .and_then(|feedback| feedback.follow_up_request.as_ref())
        .and_then(|request| request.inputs.pointer("/cook_loop/failure_set"))
        .cloned()
        .unwrap_or(Value::Null);
    let feedback_promotion = promotion.clone();
    let loop_options = AgentTaskCookLoopOptions {
        source_request: source_request.clone(),
        promotion_report: feedback_promotion,
        attempt,
        max_attempts: attempt_limit,
        source_run_id: Some(run_id.clone()),
        current_diff: gate_feedback_current_diff(&promotion),
        // The form is publication evidence. A no-finalize Cook preserves
        // the verified patch for review without entering finalization.
        review_form: review_form.clone(),
        metadata: serde_json::json!({
            "previous_failure_set": previous_failure_set,
            "intentional_no_change": intentional_no_change,
            "pending_operator_feedback": crate::agent_task_feedback::has_pending(lifecycle_store, &cook_id),
        }),
    };
    let mut feedback = evaluate_cook_loop(loop_options.clone());
    // Self-review runs once the gates pass and before publication (#19588).
    // A blocking review is gate feedback for the next attempt; with the
    // budget spent, the candidate publishes as a draft carrying it.
    if feedback.status == AgentTaskCookLoopStatus::GreenCompleted
        && !options.finalization.no_finalize
        && !promotion.changed_files.is_empty()
    {
        if let Some(review) = super::cook_self_review::review_green_candidate(
            &options,
            lifecycle_store,
            &run_id,
            &promotion,
        )? {
            if review.blocks() {
                crate::agent_task_cook_loop::request_post_gate_fix(
                    &loop_options,
                    &mut feedback,
                    review.gate_failure(&run_id),
                );
            }
        }
    }
    let feedback_status = feedback.status;
    let follow_up_request = feedback.follow_up_request.clone();
    // An attempt without a candidate keeps the agent's own reason for the
    // Cook summary's attempt line (#18916).
    if promotion.changed_files.is_empty() {
        if let Some(reason) = review_form
            .as_ref()
            .and_then(|form| form.incomplete_reason())
            .and_then(super::cook_summary::bounded_attempt_reason)
        {
            let _ = lifecycle_store.mutate_record(&run_id, |record| {
                record.metadata[super::cook_summary::NO_CHANGE_REASON_KEY] =
                    Value::String(reason.clone());
                true
            });
        }
    }
    delivery.attempts.push(AgentTaskCookAttemptReport {
        attempt,
        run_id: run_id.clone(),
        run_state: format!("{:?}", record.state()),
        promotion: Some(promotion.clone()),
        feedback: Some(feedback.clone()),
    });
    // Before another attempt or a final gate failure, a task already resolved
    // outside this Cook ends it as superseded instead (#20209).
    if matches!(
        feedback_status,
        AgentTaskCookLoopStatus::RetryRequested
            | AgentTaskCookLoopStatus::RetriesExhausted
            | AgentTaskCookLoopStatus::Gate(GateVerdict::GateFailed)
    ) {
        if let Some(resolution) = super::cook_external_resolution::external_resolution(
            lifecycle_store,
            &cook_id,
            &options.finalization.base,
            Some(&promotion),
        ) {
            return super::cook_external_resolution::supersede(
                stores,
                cook_id,
                &run_id,
                attempts,
                &resolution,
            )
            .map(ControlFlow::Break);
        }
    }

    match feedback_status {
        AgentTaskCookLoopStatus::IntentionalNoChange => {
            let declaration = feedback
                .intentional_no_change
                .expect("intentional no-change feedback carries its declaration");
            if !options.finalization.no_finalize && !promotion.changed_files.is_empty() {
                let mut report = super::cook_delivery::publish_accepted(
                    &mut delivery,
                    &promotion,
                    "verified intentional no-change review accepted an existing candidate",
                    Some(CookStatus::IntentionalNoChange),
                    None,
                )?;
                report.value.intentional_no_change = Some(AgentTaskCookIntentionalNoChangeReport {
                    declaration,
                    review_form,
                });
                return Ok(ControlFlow::Break(report));
            }
            let mut report = stores.report(CookReportInput {
                    cook_id,
                    status: CookStatus::IntentionalNoChange,
                    disposition: CookDisposition::Terminal,
                    attempts,
                    finalization: None,
                    stop_reason: Some(format!(
                        "provider completed a verified {} review without a candidate patch; publication was skipped{}",
                        declaration.verdict,
                        declaration
                            .next_action
                            .is_empty()
                            .then(String::new)
                            .unwrap_or_else(|| format!("; next action: {}", declaration.next_action))
                    )),
                    exit_code: 0,
                    invocation_latest_run_id: Some(&run_id),
                });
            report.value.intentional_no_change = Some(AgentTaskCookIntentionalNoChangeReport {
                declaration,
                review_form,
            });
            return Ok(ControlFlow::Break(report));
        }
        AgentTaskCookLoopStatus::GreenCompleted => {
            // The session ended before its review: one review-only
            // continuation writes it before publication (#20482).
            let reviewed = review_form_unavailable
                && !replayed_runner_result
                && !options.finalization.no_finalize
                && super::cook_review_continuation::continue_missing_review(
                    lifecycle_store,
                    executor.clone(),
                    &options,
                    &run_id,
                    &promotion,
                );
            let mut report =
                super::cook_delivery::ensure_published(&mut delivery, promotion.clone())?;
            if review_form_unavailable
                && !reviewed
                && report.exit_code == 0
                && !options.finalization.no_finalize
            {
                report.value.terminal_phase = Some("review_form".to_string());
                report.value.stop_reason = Some(
                    "review form unavailable; published the gated candidate as a draft".to_string(),
                );
            }
            return Ok(ControlFlow::Break(report));
        }
        AgentTaskCookLoopStatus::BaselineRed => {
            let stop_reason = super::cook_recovery::baseline_red_refusal(&cook_id, &promotion);
            return Ok(ControlFlow::Break(stores.report(CookReportInput {
                cook_id,
                status: CookStatus::BaselineRed,
                disposition: CookDisposition::Terminal,
                attempts,
                finalization: None,
                stop_reason: Some(stop_reason),
                exit_code: 1,
                invocation_latest_run_id: Some(&run_id),
            })));
        }
        AgentTaskCookLoopStatus::Gate(GateVerdict::NoChanges) => {
            if attempt >= attempt_limit {
                publish_cook_candidate(
                    &cook_id,
                    CookPublication::ExhaustedDraft(options),
                    &mut crate::agent_task_finalization::RealAgentTaskPrFinalizationBackend,
                    stores,
                )?;
            }
            return Ok(ControlFlow::Break(stores.report(CookReportInput {
                cook_id,
                status: CookStatus::Gate(GateVerdict::NoChanges),
                disposition: CookDisposition::Terminal,
                attempts,
                finalization: None,
                stop_reason: Some(no_change_stop_reason(
                    &promotion,
                    &aggregate,
                    review_form.as_ref(),
                    attempt,
                    attempt_limit,
                )),
                exit_code: 1,
                invocation_latest_run_id: Some(&run_id),
            })));
        }
        AgentTaskCookLoopStatus::AgentReportedIncomplete => {
            let reason = review_form
                .as_ref()
                .and_then(|form| form.incomplete_reason())
                .unwrap_or("no reason recorded")
                .to_string();
            lifecycle_store.record_cook_delivery_blocker(
                &run_id,
                super::cook_delivery::CookDeliveryBlocker {
                    code: super::cook_delivery::CookDeliveryBlockerCode::ReviewFormIncomplete,
                    message: format!(
                        "The agent's review form declares the task incomplete: {reason}"
                    ),
                    paths: Vec::new(),
                    next_action: Some(super::cook_recovery::incomplete_review_recovery_command(
                        &run_id,
                    )),
                    cause: None,
                    evidence: "/cook_delivery/blocker".to_string(),
                    target_move: None,
                    output: None,
                },
            )?;
            return Ok(ControlFlow::Break(stores.report(CookReportInput {
                    cook_id,
                    status: CookStatus::CandidateRecoverable,
                    disposition: CookDisposition::Terminal,
                    attempts,
                    finalization: None,
                    stop_reason: Some(format!(
                        "the agent's review form declares the task incomplete, so the green candidate was kept for recovery and not published: {reason}"
                    )),
                    exit_code: 1,
                    invocation_latest_run_id: Some(&run_id),
                })));
        }
        AgentTaskCookLoopStatus::Gate(GateVerdict::NoChangesGateFailed) => {
            if attempt >= attempt_limit {
                publish_cook_candidate(
                    &cook_id,
                    CookPublication::ExhaustedDraft(options),
                    &mut crate::agent_task_finalization::RealAgentTaskPrFinalizationBackend,
                    stores,
                )?;
            }
            return Ok(ControlFlow::Break(
                stores.report(CookReportInput {
                    cook_id,
                    status: CookStatus::Gate(GateVerdict::NoChangesGateFailed),
                    disposition: CookDisposition::Terminal,
                    attempts,
                    finalization: None,
                    stop_reason: Some(
                        "provider produced no patch and the pinned candidate failed \
     deterministic verification"
                            .to_string(),
                    ),
                    exit_code: 1,
                    invocation_latest_run_id: Some(&run_id),
                }),
            ));
        }
        // #14731: a gate that could not execute under the resolved
        // placement is control-plane evidence, not a candidate verdict.
        // The candidate patch is already durably promoted; this is
        // deliberately not `policy_failure` and does not run
        // differential-baseline comparison (no failure exists to
        // compare). Retry re-verifies from the existing candidate rather
        // than spending another provider execution.
        AgentTaskCookLoopStatus::BlockedEnvironment
        | AgentTaskCookLoopStatus::Gate(GateVerdict::GateEnvironmentUnavailable) => {
            let blocked = feedback_status == AgentTaskCookLoopStatus::BlockedEnvironment;
            let environment_failure = feedback.failed_gates.iter().find(|gate| {
                gate.classification
                    == crate::agent_task_gate::AgentTaskGateFailureClassification::Environment
            });
            let (status, stop_reason) = if blocked {
                (
                    CookStatus::BlockedEnvironment,
                    cook_stop_reason(
                        "Cook paused for an environment repair and kept the candidate",
                        &feedback.quality.summary,
                        &format!("After repairing the gate environment, run `homeboy agent-task recover {cook_id} --regate`"),
                    ),
                )
            } else {
                (
                    CookStatus::Gate(GateVerdict::GateEnvironmentUnavailable),
                    match environment_failure {
                        Some(failure) => cook_stop_reason(
                            "Cook stopped verification and kept the candidate",
                            &format!(
                                "gate `{}` hit an environment failure: {}",
                                failure.gate_id, failure.summary
                            ),
                            &format!("After fixing the environment, run `homeboy agent-task recover {cook_id} --regate`, or run `homeboy agent-task recover {cook_id} --candidate-ref HEAD` from the local candidate worktree"),
                        ),
                        None => gate_environment_unavailable_stop_reason(&promotion, &cook_id),
                    },
                )
            };
            requeue_unpublished_feedback(lifecycle_store, &cook_id, &run_id)?;
            return Ok(ControlFlow::Break(stores.report(CookReportInput {
                cook_id,
                status,
                disposition: CookDisposition::Terminal,
                attempts,
                finalization: None,
                stop_reason: Some(stop_reason),
                exit_code: 1,
                invocation_latest_run_id: Some(&run_id),
            })));
        }
        // #18554: a supervision stop is infrastructure, not a candidate
        // verdict. The gate was already re-gated once on this candidate;
        // stop as unavailable verification with a
        // concrete re-gate step rather than `gate_failed`.
        AgentTaskCookLoopStatus::GateBudgetExceeded => {
            let stop_reason = gate_budget_exceeded_stop_reason(&promotion, &cook_id);
            requeue_unpublished_feedback(lifecycle_store, &cook_id, &run_id)?;
            return Ok(ControlFlow::Break(stores.report(CookReportInput {
                cook_id,
                status: CookStatus::Gate(GateVerdict::GateEnvironmentUnavailable),
                disposition: CookDisposition::Terminal,
                attempts,
                finalization: None,
                stop_reason: Some(stop_reason),
                exit_code: 1,
                invocation_latest_run_id: Some(&run_id),
            })));
        }
        AgentTaskCookLoopStatus::GateDeclarationInvalid => {
            return Ok(ControlFlow::Break(stores.report(CookReportInput {
                    cook_id,
                    status: CookStatus::GateDeclarationInvalid,
                    disposition: CookDisposition::Terminal,
                    attempts,
                    finalization: None,
                    stop_reason: Some(
                        "a declared deterministic gate is invalid or selects an inadmissible test population; correct the gate declaration and start Cook again"
                            .to_string(),
                    ),
                    exit_code: 1,
                    invocation_latest_run_id: Some(&run_id),
                })));
        }
        AgentTaskCookLoopStatus::RetryRequested => {
            if replayed_runner_result {
                return Ok(ControlFlow::Break(stores.report(CookReportInput {
                    cook_id,
                    status: CookStatus::CandidateRecoverable,
                    disposition: CookDisposition::Terminal,
                    attempts,
                    finalization: None,
                    stop_reason: Some("Recovered the runner result and recorded gate feedback without starting another provider execution; inspect the attempt before requesting further work".to_string()),
                    exit_code: 1,
                    invocation_latest_run_id: Some(&run_id),
                })));
            }
            let Some(follow_up_request) = follow_up_request else {
                return Ok(ControlFlow::Break(stores.report(CookReportInput {
                    cook_id,
                    status: CookStatus::PolicyFailure,
                    disposition: CookDisposition::Terminal,
                    attempts,
                    finalization: None,
                    stop_reason: Some(
                        "cook feedback requested retry without a follow-up request".to_string(),
                    ),
                    exit_code: 1,
                    invocation_latest_run_id: Some(&run_id),
                })));
            };
            if let Some((gate, reason)) = super::cook_baseline::workflow_red_base(
                options,
                lifecycle_store,
                cook_gate_base_sha,
            )? {
                return Ok(ControlFlow::Break(stop_on_red_base(
                    &stores,
                    options,
                    &run_id,
                    attempts,
                    &serde_json::json!([gate]),
                    reason,
                )?));
            }
            let budget_limit = budget_limit
                .as_ref()
                .expect("budget is initialized from the loaded attempt plan");
            // The decision is made. A local follow-up runs the next attempt
            // inside this call, and that time belongs to the next attempt.
            drop(terminal_phase);
            match dispatch_cook_follow_up(
                (store, lifecycle_store),
                &options,
                executor.clone(),
                &cook_id,
                attempt,
                &run_id,
                &plan,
                &aggregate,
                &promotion,
                follow_up_request,
                false,
                CookFollowUpBudgetScope::Cook,
                budget_limit,
                budget_used,
                &mut remediation_category_usage,
            )? {
                CookFollowUpDispatch::Dispatched {
                    run_id: next_run_id,
                } => {
                    run_id = next_run_id;
                    attempt = attempt.saturating_add(1);
                }
                CookFollowUpDispatch::BudgetExhausted { reason } => {
                    return Ok(ControlFlow::Break(stores.report(CookReportInput {
                        cook_id,
                        status: CookStatus::ExecutionBudgetExhausted,
                        disposition: CookDisposition::Terminal,
                        attempts,
                        finalization: None,
                        stop_reason: Some(exhausted_budget_guidance(
                            attempt_limit,
                            budget_limit,
                            &reason,
                        )),
                        exit_code: 1,
                        invocation_latest_run_id: Some(&run_id),
                    })));
                }
                CookFollowUpDispatch::PolicyFailure { reason } => {
                    return Ok(ControlFlow::Break(stores.report(CookReportInput {
                        cook_id,
                        status: CookStatus::PolicyFailure,
                        disposition: CookDisposition::Terminal,
                        attempts,
                        finalization: None,
                        stop_reason: Some(reason),
                        exit_code: 1,
                        invocation_latest_run_id: Some(&run_id),
                    })));
                }
            }
        }
        AgentTaskCookLoopStatus::RetriesExhausted => {
            publish_cook_candidate(
                &cook_id,
                CookPublication::ExhaustedDraft(options),
                &mut crate::agent_task_finalization::RealAgentTaskPrFinalizationBackend,
                stores,
            )?;
            let reason = cook_stop_reason(
                "Cook stopped retrying",
                "the gates still failed after the configured attempt budget ran out",
                &format!("Inspect the gate failures with `homeboy agent-task diagnose {cook_id}`"),
            );
            return Ok(ControlFlow::Break(stores.report(CookReportInput {
                cook_id,
                status: CookStatus::RetriesExhausted,
                disposition: CookDisposition::Terminal,
                attempts,
                finalization: None,
                stop_reason: Some(reason),
                exit_code: 1,
                invocation_latest_run_id: Some(&run_id),
            })));
        }
        // The cook loop reports a red patched candidate as a retry
        // decision; a bare gate-failed verdict is terminal.
        AgentTaskCookLoopStatus::Gate(GateVerdict::GateFailed) => {
            let reason = cook_stop_reason(
                "Cook stopped without publishing",
                "deterministic gates rejected the candidate",
                &format!("Inspect the gate failures with `homeboy agent-task diagnose {cook_id}`"),
            );
            return Ok(ControlFlow::Break(stores.report(CookReportInput {
                cook_id,
                status: CookStatus::Gate(GateVerdict::GateFailed),
                disposition: CookDisposition::Terminal,
                attempts,
                finalization: None,
                stop_reason: Some(reason),
                exit_code: 1,
                invocation_latest_run_id: Some(&run_id),
            })));
        }
    }
    Ok(ControlFlow::Continue(CookAttemptCursor {
        run_id,
        attempt,
        attempts,
        next_plan,
        budget_limit,
        observed_budget_used,
        remediation_category_usage,
        transient_failures,
    }))
}

/// A candidate that settles with gates that never executed was not published,
/// so the operator feedback its attempt received did not reach the PR: it
/// returns to pending, carried by the candidate a re-gate publishes (#19693).
fn requeue_unpublished_feedback(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
) -> Result<()> {
    crate::agent_task_feedback::CookFeedbackStore::new(lifecycle_store.data_root())
        .requeue_attempt(cook_id, run_id)
        .map(|_| ())
}

/// Whether the operator cancelled the Cook while a pre-provider substrate wait
/// (Lab preacceptance, provider workspace lookup) was running.
pub(super) fn provider_lookup_cancelled(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
) -> bool {
    lifecycle_store
        .read_record(run_id)
        .ok()
        .is_some_and(|record| {
            record.state() == homeboy_lifecycle_contract::RunExecutionState::Cancelled
        })
        || lifecycle_store
            .read_cook_index(cook_id)
            .ok()
            .is_some_and(|index| index.cancellation_fence.is_some())
}

/// Run the provider workspace lookup through the shared substrate wait. A
/// retryable runner condition (observation deadline, pressure, a runner that
/// is momentarily unobserved) keeps the Cook queued with backoff instead of
/// terminalizing it in `worktree_provider_lookup` (#17918). Any other failure,
/// or a transient one that outlives `deadline`, is returned unchanged.
fn lookup_through_substrate_waits<T>(
    deadline: std::time::Duration,
    cancelled: impl Fn() -> bool,
    on_wait: impl FnMut(&Error, std::time::Duration),
    attempt: impl FnMut() -> Result<T>,
) -> Result<T> {
    homeboy_core::substrate_wait::wait_through(
        "Cook provider workspace lookup",
        deadline,
        cancelled,
        on_wait,
        attempt,
    )
}

#[cfg(test)]
mod provider_lookup_wait_tests {
    use super::*;
    use std::cell::Cell;

    fn degraded_runner_refusal() -> Error {
        let mut error = Error::validation_invalid_argument(
            "runner",
            "Lab offload runner `homeboy-lab` is connected but is not ready for remote execution: connected runner `homeboy-lab` is degraded: observation_unavailable; runner observation unavailable (retryable): runner observation deadline exhausted",
            Some("homeboy-lab".to_string()),
            None,
        );
        error.details["substrate_wait"] = serde_json::json!("runner_connect");
        error.with_retryable(true)
    }

    #[test]
    fn retryable_runner_condition_waits_and_then_runs() {
        let attempts = Cell::new(0);
        let waits = Cell::new(0);
        let result = lookup_through_substrate_waits(
            std::time::Duration::from_secs(60),
            || false,
            |_, _| waits.set(waits.get() + 1),
            || {
                attempts.set(attempts.get() + 1);
                if attempts.get() < 3 {
                    Err(degraded_runner_refusal())
                } else {
                    Ok("materialized")
                }
            },
        );
        assert_eq!(result.expect("lookup recovers"), "materialized");
        assert_eq!(attempts.get(), 3);
        assert_eq!(waits.get(), 2);
    }

    #[test]
    fn deterministic_lookup_failure_is_not_retried() {
        let attempts = Cell::new(0);
        let error = lookup_through_substrate_waits::<()>(
            std::time::Duration::from_secs(60),
            || false,
            |_, _| panic!("a deterministic failure must not wait"),
            || {
                attempts.set(attempts.get() + 1);
                Err(Error::validation_invalid_argument(
                    "to_worktree",
                    "worktree provider did not resolve the declared exact Cook handle",
                    None,
                    None,
                ))
            },
        )
        .expect_err("deterministic failure surfaces");
        assert_eq!(attempts.get(), 1);
        assert!(error.message.contains("exact Cook handle"));
    }

    #[test]
    fn exhausted_admission_wait_reports_cause_and_recovery() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = "cook-admission-deadline";
            let options = super::super::cook::tests::compile_options(cook_id);
            let lifecycle = AgentTaskLifecycleStore::from_environment().unwrap();
            let recipe = CookRecipeStore::for_lifecycle_store(&lifecycle);
            recipe.persist_initial_recipe(&options).unwrap();
            let stores = CookStores {
                recipe: &recipe,
                lifecycle: &lifecycle,
            };
            let plan = options.identity.initial_plan.clone();
            let run_id = options.identity.initial_run_id.clone();
            materialize_cook_attempt_with_stores(&recipe, &lifecycle, cook_id, &run_id, &plan)
                .unwrap();
            let mut refusal = Error::invalid_argument_for(
                "runner",
                "homeboy-lab is not connected",
                "homeboy-lab",
            );
            refusal.details["substrate_wait"] = serde_json::json!("runner_connect");
            let executor: SharedAgentTaskExecutor =
                std::sync::Arc::new(super::super::cook::tests::UnusedExecutor);
            let scope = CookAttemptScope {
                stores,
                options: &options,
                executor: &executor,
                durable_observer: None,
                cook_id,
                verification_pending_continuation: false,
                attempt_limit: 1,
            };
            let cursor = CookAttemptCursor {
                run_id,
                attempt: 1,
                attempts: Vec::new(),
                next_plan: None,
                budget_limit: None,
                observed_budget_used: Default::default(),
                remediation_category_usage: Default::default(),
                transient_failures: Some((
                    1,
                    std::time::Instant::now()
                        - homeboy_core::substrate_wait::SUBSTRATE_WAIT_DEADLINE,
                    0,
                )),
            };
            let ControlFlow::Break(report) =
                settle_failed_dispatch(&scope, cursor, plan, None, refusal).unwrap()
            else {
                panic!("exhausted wait should stop Cook");
            };
            assert_eq!(report.value.status, CookStatus::PreExecutionFailure);
            assert_eq!(
                report.value.terminal_failure_classification.as_deref(),
                Some("cook.admission_exhausted")
            );
            let reason = report.value.stop_reason.unwrap();
            assert!(
                reason.starts_with("Stopped before the agent started:"),
                "{reason}"
            );
            assert!(reason.contains("timed out after 30m"), "{reason}");
            assert!(reason.contains("homeboy-lab is not connected"), "{reason}");
            assert!(
                reason.contains("homeboy runner connect homeboy-lab"),
                "{reason}"
            );
            assert!(
                reason.contains("homeboy agent-task recover cook-admission-deadline"),
                "{reason}"
            );
            for machine_text in ["Invalid argument", "transport_retry", "classified as"] {
                assert!(!reason.contains(machine_text), "{reason}");
            }
        });
    }

    #[test]
    fn cancellation_stops_the_wait() {
        let attempts = Cell::new(0);
        let error = lookup_through_substrate_waits::<()>(
            std::time::Duration::from_secs(60),
            || true,
            |_, _| {},
            || {
                attempts.set(attempts.get() + 1);
                Err(degraded_runner_refusal())
            },
        )
        .expect_err("cancelled lookup surfaces its last refusal");
        assert_eq!(attempts.get(), 1);
        assert_eq!(error.details["substrate_wait"], "runner_connect");
    }
}
