use homeboy_core::cook_status::GateVerdict;
use serde_json::json;

use crate::agent_task_promotion::AgentTaskPromotionReport;
use crate::agent_task_review_dossier::{
    enrich_dossier, render_review_dossier_for_worktree, AgentTaskReviewDossier,
    AgentTaskReviewProfile,
};
use homeboy_core::error::{Error, Result};
use homeboy_core::gate::{HomeboyGateKind, HomeboyGateResult, HomeboyGateStatus};
use homeboy_core::run_lifecycle_record::{
    ProviderRuntimeState, RunExecutionState, RunLifecycleRecord,
};

pub use homeboy_core::observation::store::metadata_payloads::AGENT_TASK_PR_FINALIZATION_SCHEMA;
pub const AGENT_TASK_PR_FINALIZATION_OUTCOME_SCHEMA: &str =
    "homeboy/agent-task-pr-finalization-outcome/v1";
pub const AGENT_TASK_PUBLICATION_INTENT_SCHEMA: &str = "homeboy/agent-task-publication-intent/v1";
pub const AGENT_TASK_PUBLICATION_PROOF_SCHEMA: &str = "homeboy/agent-task-publication-proof/v1";

mod backend;
mod proof;
pub use proof::render_finalization_report;
pub(crate) use proof::{finalization_gates, store_finalization_report};
mod publication_write;
mod reverification;
mod schemas;
mod target;

pub(crate) use backend::own_remote_ref;
pub use backend::RealAgentTaskPrFinalizationBackend;
pub use reverification::TargetMove;
pub(crate) use reverification::TargetMoveRefusal;
use schemas::{finalization_outcome_schema, publication_intent_schema, publication_proof_schema};
pub use target::{PublicationTarget, PublicationTargetKind};
mod types;
pub use types::*;

pub fn finalize_pr(
    options: AgentTaskPrFinalizationOptions,
) -> Result<AgentTaskPrFinalizationReport> {
    finalize_pr_with_backend(
        options,
        &mut RealAgentTaskPrFinalizationBackend,
        &crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
    )
}

/// Validate a finalization dossier and its durable candidate without mutation.
pub fn preflight_pr(
    options: AgentTaskPrFinalizationOptions,
) -> Result<AgentTaskPrFinalizationReport> {
    preflight_pr_with_backend(
        options,
        &mut RealAgentTaskPrFinalizationBackend,
        &crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
    )
}

/// Hydrate dependencies for fresh manual gates in their immutable checkout:
/// the root plus the descendant roots `commands` name (#16857).
pub fn hydrate_manual_verification_dependencies(
    checkout: &std::path::Path,
    commands: &[String],
) -> Result<Vec<AgentTaskGateSetupEvidence>> {
    crate::agent_task_gate::hydrate_gate_dependency_roots_for_component(
        checkout,
        true,
        "manual_finalization_checkout",
        &homeboy_core::deps::DependencyHydrationPolicy::default(),
        None,
        Some(commands),
    )
}

pub fn finalize_pr_with_backend<B: AgentTaskPrFinalizationBackend + ?Sized>(
    options: AgentTaskPrFinalizationOptions,
    backend: &mut B,
    lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
) -> Result<AgentTaskPrFinalizationReport> {
    finalize_pr_with_backend_mode(options, backend, true, lifecycle_store, None, |_| Ok(()))
}

/// Checkpoint a recovery receipt and the push about to run (`None` when the
/// commit is already on the head branch) before remote mutation, but only once
/// the finalization engine has validated the candidate and rendered its dossier.
pub(crate) fn finalize_pr_with_checkpoint<B: AgentTaskPrFinalizationBackend + ?Sized>(
    options: AgentTaskPrFinalizationOptions,
    backend: &mut B,
    lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    incomplete_draft_prs: Option<&[String]>,
    checkpoint: impl FnOnce(Option<PublicationPush>) -> Result<()>,
) -> Result<AgentTaskPrFinalizationReport> {
    finalize_pr_with_backend_mode(
        options,
        backend,
        true,
        lifecycle_store,
        incomplete_draft_prs,
        checkpoint,
    )
}

pub fn preflight_pr_with_backend<B: AgentTaskPrFinalizationBackend + ?Sized>(
    options: AgentTaskPrFinalizationOptions,
    backend: &mut B,
    lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
) -> Result<AgentTaskPrFinalizationReport> {
    finalize_pr_with_backend_mode(options, backend, false, lifecycle_store, None, |_| Ok(()))
}

/// Read an existing PR's body and carry its issue relationships into the
/// dossier. Returns the body so the update can keep it.
fn reconcile_existing_pr_body(
    options: &mut AgentTaskPrFinalizationOptions,
    existing: &AgentTaskPrRef,
    existing_body: Option<String>,
) -> Option<String> {
    let revised_body = crate::agent_task_review_dossier::reconcile_existing_pr_relationships(
        &mut options.review_dossier.source_relationships,
        &existing.url,
        existing_body.as_deref().unwrap_or_default(),
    );
    revised_body.or(existing_body)
}

const MANAGED_BODY_START: &str = "<!-- homeboy:publication:start -->";
const MANAGED_BODY_END: &str = "<!-- homeboy:publication:end -->";

/// The PR body to write. Homeboy owns only its marked section: a section it
/// wrote earlier is refreshed in place, and a body a person wrote is kept with
/// the publication appended below it (#20431). An empty body, or one Homeboy
/// rendered before the markers existed, is Homeboy's to replace.
fn managed_pr_body(existing: Option<&str>, rendered: &str) -> String {
    let section = format!("{MANAGED_BODY_START}\n{rendered}\n{MANAGED_BODY_END}");
    let existing = existing.unwrap_or_default();
    if let (Some(start), Some(end)) = (
        existing.find(MANAGED_BODY_START),
        existing.find(MANAGED_BODY_END),
    ) {
        if start < end {
            return format!(
                "{}{section}{}",
                &existing[..start],
                &existing[end + MANAGED_BODY_END.len()..]
            );
        }
    }
    if existing.trim().is_empty() || existing.contains("<a id=\"cook-run\"></a>") {
        return section;
    }
    format!("{}\n\n{section}", existing.trim_end())
}

/// Update the body and title without changing the existing PR's review state.
fn update_existing_pr<B: AgentTaskPrFinalizationBackend + ?Sized>(
    backend: &mut B,
    connection: &PublicationConnection,
    options: &AgentTaskPrFinalizationOptions,
    existing: &AgentTaskPrRef,
    body: &str,
) -> Result<(&'static str, AgentTaskPrRef)> {
    let updated = backend.update_pr(
        connection,
        options.component_id.as_deref(),
        &options.path,
        existing.number,
        &options.title,
        body,
    )?;
    Ok((
        "updated",
        AgentTaskPrRef {
            is_draft: existing.is_draft,
            ..updated
        },
    ))
}

/// Whether a Cook publication completed its task: the review form says
/// `complete` with every gate passing, no item remains undelivered, and no
/// declared repro failed on the candidate. This decides the default `Closes`
/// versus `Refs` wording. A missing repro does not hold the issue open: Cooks
/// rarely declare one, so finished issues stayed open after their PRs merged.
fn cook_completed_task(dossier: &crate::agent_task_review_dossier::AgentTaskReviewDossier) -> bool {
    use crate::agent_task_review_dossier::{AgentTaskReviewRepro, AiReviewCompletion};
    dossier.repro != Some(AgentTaskReviewRepro::FailedOnCandidate)
        && !dossier.has_undelivered_items()
        && dossier.completion == Some(AiReviewCompletion::Complete)
}

/// Whether a Cook publication proved its task (#18931): it completed the task,
/// and either the repro proved the issue or the operator verified acceptance on
/// the green candidate. An unproven Cook opens as a draft.
pub fn cook_proved_task(
    dossier: &crate::agent_task_review_dossier::AgentTaskReviewDossier,
) -> bool {
    use crate::agent_task_review_dossier::AgentTaskReviewRepro;
    matches!(
        dossier.repro,
        Some(AgentTaskReviewRepro::Verified | AgentTaskReviewRepro::OperatorVerified)
    ) && cook_completed_task(dossier)
}

/// Settle the dossier's same-repository issue relationships from
/// `cook_completed_task`, and return whether the publication must be a draft
/// (from `cook_proved_task`). Rework that completes its task turns an earlier
/// `Refs` into `Closes`. Explicit relationship instructions and `Relates to`
/// relationships are untouched. Manual finalization records no repro and keeps
/// its operator-chosen relationships; only partial delivery makes it a draft
/// (#18884).
pub(crate) fn settle_task_proof(
    dossier: &mut crate::agent_task_review_dossier::AgentTaskReviewDossier,
) -> bool {
    use crate::agent_task_review_dossier::AgentTaskReviewIssueRelationshipKind as Kind;
    if dossier.repro.is_none() {
        return dossier.has_undelivered_items();
    }
    let completed = cook_completed_task(dossier);
    for relationship in &mut dossier.source_relationships {
        if !relationship.explicit && relationship.kind != Kind::RelatesTo {
            relationship.kind = if completed { Kind::Closes } else { Kind::Refs };
        }
    }
    !cook_proved_task(dossier)
}

/// `gh pr create` refused because an open PR already exists for this head.
fn is_existing_pr_conflict(message: &str) -> bool {
    message.contains("a pull request for branch") && message.contains("already exists")
}

/// Look the PR up again after a create conflict, giving GitHub's PR list a
/// moment to catch up with a PR created seconds ago.
fn find_open_pr_after_create_conflict<B: AgentTaskPrFinalizationBackend + ?Sized>(
    backend: &mut B,
    connection: &PublicationConnection,
    component_id: Option<&str>,
    path: &str,
    base: &str,
    head: &str,
) -> Result<Option<AgentTaskPrRef>> {
    const ATTEMPTS: u32 = 5;
    for attempt in 0..ATTEMPTS {
        if let Some(pr) = backend.find_open_pr(connection, component_id, path, base, head)? {
            return Ok(Some(pr));
        }
        if attempt + 1 < ATTEMPTS {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    }
    Ok(None)
}

pub(crate) fn guard_incomplete_draft_target(
    owned_prs: Option<&[String]>,
    pr: &AgentTaskPrRef,
) -> Result<()> {
    if owned_prs.is_some_and(|owned| !owned.contains(&pr.url)) {
        let mut error = Error::validation_invalid_argument(
            "head",
            format!("Automatic incomplete publication cannot update {}", pr.url),
            None,
            None,
        );
        error.details["incomplete_draft_foreign_pr"] = json!(pr.url);
        return Err(error);
    }
    Ok(())
}

fn finalize_pr_with_backend_mode<B: AgentTaskPrFinalizationBackend + ?Sized>(
    mut options: AgentTaskPrFinalizationOptions,
    backend: &mut B,
    publish: bool,
    lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    incomplete_draft_prs: Option<&[String]>,
    checkpoint: impl FnOnce(Option<PublicationPush>) -> Result<()>,
) -> Result<AgentTaskPrFinalizationReport> {
    let _git = homeboy_core::git::fixed_read_scope();
    // Everything before the commit: proof validation, base resolution, PR
    // lookup and target observation. Without a span this time was invisible
    // inside `publish.finalization` (#20431).
    let prepare = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
        .into_guard("publish.finalization.prepare");
    if options.gate_failed_draft {
        if options.manual_finalization {
            return Err(Error::validation_invalid_argument(
                "gate_failed_draft",
                "failed-gate drafts require a durable promotion",
                None,
                None,
            ));
        }
        options.draft_pr = true;
    }
    // A candidate the agent reports as partly undelivered settles
    // `succeeded_partial` (#18884). An unproven Cook opens as a draft (#18931).
    let partial_delivery = options.review_dossier.has_undelivered_items();
    if settle_task_proof(&mut options.review_dossier) {
        options.draft_pr = true;
    }
    // Authorization context belongs to durable run evidence, not PR prose.
    backend.publication_context(&options.run_id, lifecycle_store)?;
    let durable_acceptance;
    let mut durable_promotion = None;
    if options.manual_finalization {
        options.review_dossier.ai_assistance.model =
            crate::execution_provenance::ExecutionProvenance::default().model_disclosure();
        durable_acceptance = validate_manual_finalization_policy(lifecycle_store, &options.run_id)?;
        if options.inherited_gate_evidence.is_some()
            || (options.normalized_gate_results.is_empty()
                && options.verified_candidate_tree.is_none())
        {
            let claimed_evidence = options.inherited_gate_evidence.take();
            let inherited =
                backend.hydrate_optional_gate_proof_in_store(lifecycle_store, &options.run_id)?;
            if let Some(gate_proof) = inherited {
                inherit_promotion_gates(&mut options, gate_proof)?;
                if claimed_evidence.is_some()
                    && claimed_evidence.as_ref() != options.inherited_gate_evidence.as_ref()
                {
                    return Err(Error::validation_invalid_argument(
                        "inherited_gate_evidence",
                        "persisted inherited gate evidence no longer matches the current durable promotion receipt; run fresh verification",
                        None,
                        None,
                    ));
                }
            } else if claimed_evidence.is_some() {
                return Err(Error::validation_invalid_argument(
                    "inherited_gate_evidence",
                    "persisted inherited gate evidence has no current durable promotion receipt; run fresh verification",
                    None,
                    None,
                ));
            }
        }
    } else {
        let lifecycle = backend.hydrate_run_in_store(lifecycle_store, &options.run_id)?;
        let gate_proof = backend.hydrate_gate_proof_in_store(lifecycle_store, &options.run_id)?;
        if gate_proof.run_id != options.run_id {
            return Err(Error::validation_invalid_argument(
                "run_id",
                "durable gate proof belongs to a different run",
                None,
                None,
            ));
        }
        validate_gate_proof_binding(&gate_proof, &options)?;
        durable_acceptance =
            validate_durable_acceptance(&options.run_id, &gate_proof.promotion, lifecycle_store)?;
        validate_durable_publication_eligibility(
            &lifecycle,
            &gate_proof.promotion,
            options.gate_failed_draft,
        )?;
        let durable_changed_files = normalize_changed_files(&gate_proof.promotion.changed_files);
        if normalize_changed_files(&options.changed_files) != durable_changed_files {
            return Err(changed_files_mismatch_error(
                &options.run_id,
                &options.changed_files,
                &gate_proof.promotion.changed_files,
            ));
        }
        let gated = gate_proof.promotion.candidate.clone().ok_or_else(|| {
            Error::validation_invalid_argument(
                "candidate",
                "promotion has no gated candidate",
                None,
                None,
            )
        })?;
        if options
            .candidate
            .as_ref()
            .is_some_and(|candidate| candidate.tree_sha != gated.tree_sha)
        {
            return Err(Error::validation_invalid_argument(
                "candidate",
                "publication tree differs from gated tree",
                None,
                None,
            ));
        }
        options.candidate = Some(gated);
        options.normalized_gate_results = gate_proof.promotion.gate_results.clone();
        durable_promotion = Some(gate_proof.promotion);
        if options.normalized_gate_results.is_empty() {
            return Err(Error::validation_invalid_argument(
                "run_id",
                "durable gate proof contains no normalized deterministic gates",
                None,
                None,
            ));
        }
        options.evidence.lifecycle = Some(lifecycle);
    }
    if !options.gate_failed_draft {
        validate_finalization_gates(&options.normalized_gate_results)?;
    }
    options.review_dossier.apply_overrides()?;
    let head = publication_head(&options, backend)?;
    refuse_protected_head(&head, &options.protected_branches)?;
    options.head = Some(head.clone());

    let verified_base_sha = options.verified_base_sha.as_deref().ok_or_else(|| {
        Error::validation_invalid_argument(
            "verified_base_sha",
            "finalization requires the immutable base SHA recorded before declared gates ran",
            None,
            None,
        )
    })?;
    let base = backend.resolve_verified_base(&options.path, verified_base_sha)?;
    let (candidate, mut changed_files) = match options.candidate.clone() {
        Some(candidate) => (candidate, options.changed_files.clone()),
        None => backend.prepare_manual_candidate(&options.path, &base.sha)?,
    };
    for expected in [
        &options.expected_candidate_tree,
        &options.verified_candidate_tree,
    ]
    .into_iter()
    .flatten()
    {
        if expected != &candidate.tree_sha {
            return Err(Error::validation_invalid_argument(
                "candidate",
                "candidate tree changed after verification",
                None,
                None,
            ));
        }
    }
    changed_files.sort();
    changed_files.dedup();
    let added_paths =
        backend.added_candidate_paths(&options.path, &base.sha, &candidate.tree_sha)?;
    flag_committed_evidence(&mut options.review_dossier, &added_paths);
    // The recipe owns the choice, so every publication of one of its attempts,
    // manual finalization included, applies it.
    options.review_dossier.gate_output_withheld_by =
        crate::agent_task_service::CookRecipeStore::new(lifecycle_store.roots().clone())
            .load_recipe_for_attempt(&options.run_id, None)?
            .filter(|recipe| recipe.withholds_gate_output())
            .map(|recipe| recipe.cook_id);
    enrich_dossier(
        &mut options.review_dossier,
        &options.evidence.artifact_refs,
        &options.normalized_gate_results,
    );
    options.review_dossier.verified_base = Some(
        crate::agent_task_review_dossier::AgentTaskReviewVerifiedBase {
            branch: options.base.clone(),
            sha: base.sha.clone(),
            publication_sha: None,
            behind_by: None,
            base_move: None,
        },
    );
    if let Some(PublicationReverificationSkip::OperatorEvidence(evidence)) =
        &options.reverification_skip
    {
        options.review_dossier.evidence.extend(
            crate::agent_task_service::operator_acceptance_evidence(evidence),
        );
    }
    options.review_dossier.evidence.sort_by(|left, right| {
        left.summary()
            .cmp(right.summary())
            .then(left.url.cmp(&right.url))
    });
    options.review_dossier.evidence.dedup();
    options
        .review_dossier
        .validate_preflight_for_publication(&options.review_profile, options.draft_pr)?;
    options
        .review_dossier
        .validate_for_publication(&options.review_profile, options.draft_pr)?;
    let mut intent = build_pr_publication_intent(&options, &head, &changed_files, &base);
    let mut connection =
        backend.publication_connection(&options.path, publish && !changed_files.is_empty())?;
    intent.target.publication_route = connection.route.clone();
    validate_publication_intent(&intent)?;

    if changed_files.is_empty() {
        return Ok(report(
            &options,
            intent,
            &head,
            homeboy_core::cook_status::CookStatus::Gate(
                homeboy_core::cook_status::GateVerdict::NoChanges,
            ),
            "none",
            None,
            None,
            changed_files,
            false,
            false,
            None,
            None,
            None,
            durable_acceptance,
        ));
    }

    let mut git_identity = backend.validate_publication_identity(&options.path)?;
    if !publish {
        git_identity.commit_sha = Some(candidate.candidate_sha.clone());
        return Ok(report(
            &options,
            intent,
            &head,
            homeboy_core::cook_status::CookStatus::Validated,
            "none",
            None,
            None,
            changed_files.clone(),
            false,
            false,
            Some(git_identity),
            None,
            Some(AgentTaskPublicationBinding {
                candidate_sha: candidate.candidate_sha.clone(),
                candidate_tree: candidate.tree_sha.clone(),
                remote_sha: String::new(),
                pr_head_sha: String::new(),
                repository: String::new(),
                head_repository: String::new(),
                changed_files: changed_files.clone(),
            }),
            durable_acceptance,
        ));
    }
    let (existing, observed) =
        backend.read_publication_target_and_pr(&connection, &options, &head, &base.sha, &candidate);
    let existing = existing?;
    let existing_text = match &existing {
        Some(pr) => {
            guard_incomplete_draft_target(incomplete_draft_prs, pr)?;
            backend.open_pr_text(
                &connection,
                options.component_id.as_deref(),
                &options.path,
                pr.number,
            )?
        }
        None => PublicationPrText::default(),
    };
    if let (Some(form_title), Some(existing_title)) =
        (&options.cook_form_title, existing_text.title)
    {
        if !existing_title.trim().is_empty()
            && !existing_title.starts_with("Cook ")
            && existing_title != *form_title
        {
            options.title = existing_title;
        }
    }
    let target::ObservedPublication {
        target,
        head_sha,
        own_head,
        landed,
    } = observed?;
    intent.target.publication_base_sha = target.live_sha.clone();
    intent.target.publication_base_behind_by = target.behind_by;
    if let Some(verified_base) = options.review_dossier.verified_base.as_mut() {
        if target.kind == target::PublicationTargetKind::PrHead {
            verified_base.branch.clone_from(&target.branch);
        }
        verified_base.publication_sha.clone_from(&target.live_sha);
        verified_base.behind_by = target.behind_by;
    }
    let cook_id = crate::agent_task_feedback::publication_cook(lifecycle_store, &options.run_id)?;
    let dates = backend.candidate_dates(&options.path, &candidate.candidate_sha)?;
    drop(prepare);
    let mut timing = homeboy_engine_primitives::phase_timing::PhaseTimer::current();
    let mut published_sha = match &landed {
        Some(landed) => landed.commit.clone(),
        None => timing.time("publish.finalization.commit", || {
            backend.publish_tree(
                &connection,
                &options.path,
                &candidate,
                &base.sha,
                Some(&head),
                &options.commit_message,
                &dates,
            )
        })?,
    };
    let mut reverified = None;
    if let Some(landed) = landed {
        // The commit on the head branch keeps the verdict it was pushed with,
        // however far the target moved since.
        changed_files = landed.changed_files;
        intent.changed_files.clone_from(&changed_files);
        intent.target.publication_base_move = landed.base_move;
        if let Some(base) = options.review_dossier.verified_base.as_mut() {
            base.base_move = landed.base_move;
        }
        if let Some(reverified) = landed.reverified {
            report_reverified_gates(&mut options, reverified);
        }
    } else if target.live_sha.is_some() {
        let verdict = backend.reconcile_with_target(
            &connection,
            &options,
            &target,
            &candidate,
            &base.sha,
            &published_sha,
            durable_promotion.as_ref(),
            lifecycle_store,
        )?;
        // A manual finalization records the verdict and publishes as before.
        if durable_promotion.is_some() {
            if let Some(refusal) =
                verdict.refusal(&target, &candidate.candidate_sha, &options.run_id)
            {
                return Err(refusal);
            }
        }
        let base_move = match verdict {
            TargetMove::Unmoved => Some(PublicationBaseMove::Unmoved),
            TargetMove::Disjoint {
                commit,
                changed_files: disjoint_files,
                target_commits,
            } => {
                published_sha = commit;
                changed_files = disjoint_files;
                intent.changed_files.clone_from(&changed_files);
                Some(PublicationBaseMove::Disjoint { target_commits })
            }
            TargetMove::Reverified {
                commit,
                changed_files: reverified_files,
                gates_reran,
                gates,
                verified_commands,
            } => {
                published_sha = commit;
                changed_files = reverified_files;
                intent.changed_files.clone_from(&changed_files);
                if gates_reran {
                    let rerun = ReverifiedGates {
                        gates,
                        verified_commands,
                    };
                    report_reverified_gates(&mut options, rerun.clone());
                    reverified = Some(rerun);
                    Some(PublicationBaseMove::Reverified)
                } else {
                    Some(PublicationBaseMove::ReusedGates)
                }
            }
            TargetMove::Skipped {
                commit,
                changed_files: replayed_files,
                base_move,
            } => {
                published_sha = commit;
                changed_files = replayed_files;
                intent.changed_files.clone_from(&changed_files);
                Some(base_move)
            }
            // Only a manual finalization publishes past a refusal; it reports
            // the drift it did not reconcile, as before.
            TargetMove::Contained { .. }
            | TargetMove::Conflict { .. }
            | TargetMove::Red { .. }
            | TargetMove::Unverifiable { .. } => Some(PublicationBaseMove::NotReverified),
        };
        intent.target.publication_base_move = base_move;
        if let Some(base) = options.review_dossier.verified_base.as_mut() {
            base.base_move = base_move;
        }
    }
    let existing_body = match &existing {
        Some(pr) => reconcile_existing_pr_body(&mut options, pr, existing_text.body),
        None => None,
    };
    let body = managed_pr_body(
        existing_body.as_deref(),
        &render_review_dossier_for_worktree(
            &options.review_dossier,
            &options.review_profile,
            std::path::Path::new(&options.path),
        ),
    );
    let commit_sha = published_sha.as_str();
    let push = (head_sha.as_deref() != Some(commit_sha)).then(|| PublicationPush {
        commit: published_sha.clone(),
        replaces: head_sha.clone().filter(|_| own_head),
        candidate_sha: candidate.candidate_sha.clone(),
        verified_base_sha: base.sha.clone(),
        target,
        base_move: intent.target.publication_base_move,
        changed_files: changed_files.clone(),
        reverified,
    });
    git_identity.commit_sha = Some(published_sha.clone());
    if let Some(cook_id) = cook_id.filter(|_| push.is_some()) {
        // If the commit is already on the remote, finish the PR and let the
        // feedback continuation revise it.
        crate::agent_task_feedback::refuse_unconsumed_feedback(
            lifecycle_store,
            &cook_id,
            &options.run_id,
        )?;
    }
    checkpoint(push)?;
    let tracking = timing.time("publish.finalization.push", || {
        backend.push_branch(
            &mut connection,
            &options.path,
            commit_sha,
            &head,
            head_sha.as_deref(),
        )
    })?;
    ensure_published_on_remote(&head, commit_sha, Some(&tracking.verified_remote_sha))?;
    let mut newly_created = existing.is_none();
    let mut draft = existing.as_ref().map_or(options.draft_pr, |pr| pr.is_draft);
    let (action, pr) = timing.time("publish.finalization.pr", || match existing {
        Some(existing) => update_existing_pr(backend, &connection, &options, &existing, &body),
        None => match backend.create_pr(
            &connection,
            options.component_id.as_deref(),
            &options.path,
            &options.base,
            &head,
            &options.title,
            &body,
            options.draft_pr,
        ) {
            Ok(created) => Ok(("created", created)),
            // A concurrent publication of this same Cook can open the PR
            // between our lookup and our create: GitHub's PR list is briefly
            // eventually consistent, so the lookup misses a seconds-old PR
            // (#15482). Adopt it as an existing PR. It is classified as
            // existing (never closed on drift), and the publication binding
            // below still requires its head to be this candidate commit.
            Err(error) if is_existing_pr_conflict(&error.message) => {
                let Some(adopted) = find_open_pr_after_create_conflict(
                    backend,
                    &connection,
                    options.component_id.as_deref(),
                    &options.path,
                    &options.base,
                    &head,
                )?
                else {
                    return Err(error);
                };
                guard_incomplete_draft_target(incomplete_draft_prs, &adopted)?;
                newly_created = false;
                draft = adopted.is_draft;
                let text = backend.open_pr_text(
                    &connection,
                    options.component_id.as_deref(),
                    &options.path,
                    adopted.number,
                )?;
                let adopted_body = reconcile_existing_pr_body(&mut options, &adopted, text.body);
                let body = managed_pr_body(
                    adopted_body.as_deref(),
                    &render_review_dossier_for_worktree(
                        &options.review_dossier,
                        &options.review_profile,
                        std::path::Path::new(&options.path),
                    ),
                );
                update_existing_pr(backend, &connection, &options, &adopted, &body)
            }
            Err(error) => Err(error),
        },
    })?;
    let published_draft = if newly_created {
        options.draft_pr
    } else {
        draft
    };

    let binding = timing.time("publish.finalization.verify_pr", || {
        read_publication_head(&options.run_id, &head, commit_sha, |refresh_remote| {
            if refresh_remote {
                let sha = backend.publication_head_sha(&connection, &options.path, &head)?;
                ensure_published_on_remote(&head, commit_sha, sha.as_deref())?;
            }
            backend.verify_publication_binding(
                &connection,
                &options.path,
                &tracking.verified_remote_sha,
                commit_sha,
                &changed_files,
                &pr,
            )
        })
    })?;
    let published_draft = if published_draft && marks_ready(&options) {
        timing.time("publish.finalization.ready", || {
            mark_ready_on_candidate_head(backend, &connection, &options, &pr, &binding, commit_sha)
        })?;
        false
    } else {
        published_draft
    };
    let mut report = report(
        &options,
        intent,
        &head,
        if partial_delivery {
            homeboy_core::cook_status::CookStatus::SucceededPartial
        } else if published_draft {
            homeboy_core::cook_status::CookStatus::DraftPublished
        } else {
            homeboy_core::cook_status::CookStatus::ReviewReady
        },
        action,
        Some(pr.number),
        Some(pr.url),
        changed_files,
        true,
        true,
        Some(git_identity),
        Some(tracking),
        Some(binding),
        durable_acceptance,
    );
    report.pr_draft = Some(published_draft);
    Ok(report)
}

/// Report the gates re-run on the moved target instead of the original ones.
fn report_reverified_gates(
    options: &mut AgentTaskPrFinalizationOptions,
    reverified: ReverifiedGates,
) {
    let ReverifiedGates {
        gates,
        verified_commands,
    } = reverified;
    options.evidence.verification.targeted_checks_run = verified_commands
        .iter()
        .map(|gate| gate.command.clone())
        .collect();
    options.review_dossier.verified_commands = verified_commands;
    enrich_dossier(
        &mut options.review_dossier,
        &options.evidence.artifact_refs,
        &gates,
    );
    options.evidence.attempt_summary = format!(
        "{} deterministic Cook gates passed on the current target tip",
        gates.len()
    );
    options.normalized_gate_results = gates;
}

/// `--publish ready` marks a draft PR ready only when the publication policy
/// itself allows a ready PR: a red, unproven, or partial Cook stays a draft.
fn marks_ready(options: &AgentTaskPrFinalizationOptions) -> bool {
    options.publish_mode == homeboy_core::defaults::AgentTaskPublishMode::Ready && !options.draft_pr
}

/// Mark the published PR ready for review, but only against the current head:
/// the candidate must already be the remote branch tip and the PR head, so
/// the ready transition starts CI once, on this commit (#20636).
fn mark_ready_on_candidate_head<B: AgentTaskPrFinalizationBackend + ?Sized>(
    backend: &mut B,
    connection: &PublicationConnection,
    options: &AgentTaskPrFinalizationOptions,
    pr: &AgentTaskPrRef,
    binding: &AgentTaskPublicationBinding,
    candidate_sha: &str,
) -> Result<()> {
    if binding.remote_sha != candidate_sha || binding.pr_head_sha != candidate_sha {
        let mut error = Error::validation_invalid_argument(
            "publish_mode",
            format!(
                "PR #{} left draft: remote head {} and PR head {} are not the candidate {candidate_sha}, so marking it ready would start CI on a stale commit; retry with `homeboy agent-task recover {}`",
                pr.number, binding.remote_sha, binding.pr_head_sha, options.run_id
            ),
            None,
            None,
        );
        error.retryable = Some(true);
        return Err(error);
    }
    backend.mark_pr_ready(
        connection,
        options.component_id.as_deref(),
        &options.path,
        pr.number,
    )
}

/// The branch a finalization publishes to.
///
/// A durable promotion publishes its pinned candidate by commit, so a
/// requested head is set up from that candidate whatever the worktree has
/// checked out (#19702). Otherwise the candidate comes from the worktree, so
/// the head must be the checked-out branch.
fn publication_head<B: AgentTaskPrFinalizationBackend + ?Sized>(
    options: &AgentTaskPrFinalizationOptions,
    backend: &mut B,
) -> Result<String> {
    if let (Some(head), Some(_), false) = (
        options.head.as_ref(),
        options.candidate.as_ref(),
        options.manual_finalization,
    ) {
        return Ok(head.clone());
    }
    let current_branch = backend.current_branch(&options.path)?;
    if current_branch == "HEAD" {
        let mut error = Error::validation_invalid_argument(
            "head",
            "worktree_detached: the checkout is on a detached HEAD, so it names no publication branch; check out the publication branch or pass the head to publish to, then retry finalization",
            options.head.clone(),
            None,
        );
        error.details["recovery"] = serde_json::json!("worktree_detached");
        return Err(error);
    }
    let head = options
        .head
        .clone()
        .unwrap_or_else(|| current_branch.clone());
    if head != current_branch {
        return Err(Error::validation_invalid_argument(
            "head",
            "requested head does not match the checked-out branch; check out the requested branch before finalizing",
            Some(head),
            None,
        ));
    }
    Ok(head)
}

/// Manual finalization deliberately has no promotion lineage. It still cannot
/// replace an acceptance decision that the durable run's policy requires.
fn validate_manual_finalization_policy(
    lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Option<crate::agent_task_lifecycle::AgentTaskAcceptanceRecord>> {
    let record = match lifecycle_store.read_record(run_id) {
        Ok(record) => record,
        Err(error) if error.message.contains("agent-task run record not found") => return Ok(None),
        Err(error) => return Err(error),
    };
    if record.candidate_acceptance().requirement.is_some() || record.acceptance().is_some() {
        return Err(Error::validation_invalid_argument(
            "acceptance",
            "awaiting_acceptance: manual finalization cannot replace a required durable acceptance decision; record acceptance for the corrected candidate first",
            Some(run_id.to_string()),
            None,
        ));
    }
    Ok(None)
}

fn validate_durable_acceptance(
    run_id: &str,
    promotion: &AgentTaskPromotionReport,
    lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
) -> Result<Option<crate::agent_task_lifecycle::AgentTaskAcceptanceRecord>> {
    let record = match lifecycle_store.read_record(run_id) {
        Ok(record) => record,
        // Durable proofs created before acceptance existed have no lifecycle
        // record to carry an acceptance requirement. Preserve that established
        // compatibility case, but propagate every readable-record failure.
        Err(error) if error.message.contains("agent-task run record not found") => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(acceptance) = record.acceptance() else {
        if record.candidate_acceptance().requirement.is_some() {
            return Err(Error::validation_invalid_argument(
                "acceptance",
                "awaiting_acceptance: finalization requires a durable acceptance record after applied promotion",
                None,
                None,
            ));
        }
        return Ok(None);
    };
    let candidate = promotion
        .provenance
        .pointer("/candidate/fingerprint")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .filter(
            |candidate: &crate::agent_task_promotion::AgentTaskCandidateFingerprint| {
                !candidate.schema.trim().is_empty()
                    && !candidate.target_path.trim().is_empty()
                    && !candidate.head.trim().is_empty()
                    && !candidate.tree.trim().is_empty()
                    && !candidate.tree.trim().is_empty()
            },
        )
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "acceptance",
                "awaiting_acceptance: finalization requires a complete candidate fingerprint",
                None,
                None,
            )
        })?;
    let base_sha = promotion
        .verified_base
        .as_ref()
        .map(|base| base.sha.as_str())
        .unwrap_or_default();
    if acceptance.verdict != crate::agent_task_lifecycle::AgentTaskAcceptanceVerdict::Accepted
        || !acceptance.matches_candidate(&candidate, base_sha)
    {
        return Err(Error::validation_invalid_argument("acceptance", "awaiting_acceptance: finalization requires an accepted durable verdict bound to the current candidate and verified base", None, None));
    }
    let attestation = acceptance.attestation.as_ref().ok_or_else(|| {
        Error::validation_invalid_argument(
            "acceptance",
            "accepted durable verdict has no canonical signed attestation",
            None,
            None,
        )
    })?;
    let request = crate::agent_task_lifecycle::AgentTaskAcceptanceVerificationRequest {
        requirement: acceptance.requirement.clone(),
        verdict: acceptance.verdict,
        candidate: acceptance.candidate.clone(),
        base_sha: acceptance.base_sha.clone(),
        evidence_refs: acceptance.evidence_refs.clone(),
        token: String::new(),
    };
    crate::agent_task_lifecycle::revalidate_durable_attestation(&request, attestation)?;
    Ok(Some(acceptance.clone()))
}

/// Keep the candidate publishable, but make misplaced per-task notes visible
/// in the same PR evidence section that should have contained their content.
fn flag_committed_evidence(
    dossier: &mut crate::agent_task_review_dossier::AgentTaskReviewDossier,
    added_paths: &[String],
) {
    let mut paths: Vec<_> = added_paths
        .iter()
        .filter(|path| path.starts_with("evidence/") || path.starts_with("docs/evidence/"))
        .cloned()
        .collect();
    paths.sort();
    paths.dedup();
    if !paths.is_empty() {
        dossier.evidence.push(crate::agent_task_review_dossier::AgentTaskReviewEvidence::new(
            format!(
                "Warning: candidate adds repository evidence notes: {}. Move verification evidence to the review form and PR body; remove these files before merge. Durable documentation belongs in the relevant docs page.",
                paths.join(", ")
            ),
            None,
        ));
    }
}

pub(crate) fn normalize_changed_files(changed_files: &[String]) -> Vec<String> {
    let mut normalized = changed_files.to_vec();
    normalized.sort();
    normalized.dedup();
    normalized
}

/// Maximum number of individual paths listed in a changed-file mismatch
/// diagnostic before the remainder is summarized as an omitted count. Keeps the
/// fail-closed error bounded on large divergences while still naming the paths
/// an operator needs to resolve the common small cases (#9870).
const CHANGED_FILE_DIAGNOSTIC_PATH_LIMIT: usize = 20;

/// Build a self-diagnosing changed-file mismatch error for finalization.
///
/// Instead of only stating the invariant, this reports the expected/actual
/// counts, the paths `missing_from_caller` (expected but not supplied) and
/// `unexpected_from_caller` (supplied but not expected), each bounded with an
/// omitted count, and an exact inspection command for the full sets. This makes
/// the fail-closed error self-diagnosing regardless of whether the root cause is
/// a caller typo, a stale promotion scope, or genuine Git candidate divergence
/// (#9870).
pub(crate) fn changed_files_mismatch_error(
    run_id: &str,
    caller_changed_files: &[String],
    expected_changed_files: &[String],
) -> Error {
    let caller = normalize_changed_files(caller_changed_files);
    let expected = normalize_changed_files(expected_changed_files);
    let missing_from_caller: Vec<String> = expected
        .iter()
        .filter(|path| !caller.contains(*path))
        .cloned()
        .collect();
    let unexpected_from_caller: Vec<String> = caller
        .iter()
        .filter(|path| !expected.contains(*path))
        .cloned()
        .collect();

    let problem = format!(
        "caller changed files must exactly match the persisted promotion report before \
         finalization. expected_count={} actual_count={}; missing_from_caller={}; \
         unexpected_from_caller={}. Inspect the full recorded set with \
         `homeboy agent-task diagnose {run_id} --full` (promotion.changed_files). A caller \
         typo lists an unexpected path; a stale promotion scope inflates the expected set \
         beyond the current PR diff (see #9706 for adoption scope).",
        expected.len(),
        caller.len(),
        bounded_path_summary(&missing_from_caller),
        bounded_path_summary(&unexpected_from_caller),
    );

    Error::validation_invalid_argument("changed-file", problem, None, None)
}

/// Render a bounded, human-readable summary of a path set: up to
/// [`CHANGED_FILE_DIAGNOSTIC_PATH_LIMIT`] paths followed by an omitted count.
fn bounded_path_summary(paths: &[String]) -> String {
    if paths.is_empty() {
        return "[]".to_string();
    }
    let shown: Vec<&String> = paths
        .iter()
        .take(CHANGED_FILE_DIAGNOSTIC_PATH_LIMIT)
        .collect();
    let omitted = paths.len().saturating_sub(shown.len());
    let joined = shown
        .iter()
        .map(|path| path.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if omitted > 0 {
        format!("[{joined}, +{omitted} more]")
    } else {
        format!("[{joined}]")
    }
}

fn validate_gate_proof_binding(
    gate_proof: &AgentTaskPrDurableGateProof,
    options: &AgentTaskPrFinalizationOptions,
) -> Result<()> {
    use crate::agent_task_promotion::AgentTaskPromotionStatus;
    if options.gate_failed_draft
        && (options.manual_finalization
            || gate_proof.promotion.changed_files.is_empty()
            || (!gate_proof.promotion.infrastructure_only_blocking_gates()
                && !(gate_proof.promotion.status
                    == AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
                    && gate_proof.promotion.deterministic_gates.iter().any(|gate| {
                        gate.status == crate::agent_task_gate::AgentTaskGateStatus::Failed
                    }))))
    {
        return Err(Error::validation_invalid_argument(
            "gate_failed_draft",
            "failed-gate draft mode requires a non-empty gate-failed candidate",
            None,
            None,
        ));
    }
    if !options.gate_failed_draft
        && gate_proof.promotion.status != AgentTaskPromotionStatus::Applied
        && !(gate_proof.promotion.status == AgentTaskPromotionStatus::VerifiedNoChanges
            && !gate_proof.promotion.changed_files.is_empty()
            && gate_proof.promotion.finalization_eligible())
    {
        return Err(Error::validation_invalid_argument(
            "run_id",
            "durable gate proof must record an applied promotion or a verified existing-candidate delta",
            None,
            None,
        ));
    }
    if gate_proof.promotion.source.run_id.as_deref() != Some(gate_proof.run_id.as_str()) {
        return Err(Error::validation_invalid_argument(
            "run_id",
            "durable gate proof promotion source belongs to a different run",
            None,
            None,
        ));
    }
    if gate_proof.promotion.target.path.as_deref() != Some(options.path.as_str()) {
        return Err(Error::validation_invalid_argument(
            "path",
            "durable gate proof promotion target does not match finalization path",
            None,
            None,
        ));
    }
    Ok(())
}

fn inherit_promotion_gates(
    options: &mut AgentTaskPrFinalizationOptions,
    gate_proof: AgentTaskPrDurableGateProof,
) -> Result<()> {
    validate_gate_proof_binding(&gate_proof, options)?;
    let promotion = gate_proof.promotion;
    if promotion.schema != crate::agent_task_promotion::AGENT_TASK_PROMOTION_REPORT_SCHEMA
        || promotion.to_worktree.trim().is_empty()
        || promotion.target.worktree != promotion.to_worktree
    {
        return Err(Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion",
            "green promotion reuse requires a current receipt bound to one exact target worktree",
            None,
            None,
        ));
    }
    let verified_base = promotion.verified_base.clone().ok_or_else(|| {
        Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.verified_base",
            "green promotion reuse requires the immutable base captured before its gates ran",
            None,
            None,
        )
    })?;
    if verified_base.base != options.base
        || options.verified_base_sha.as_deref() != Some(verified_base.sha.as_str())
    {
        return Err(Error::validation_invalid_argument(
            "verified_base_sha",
            "manual finalization base does not match the green promotion receipt; run fresh verification for the current base",
            options.verified_base_sha.clone(),
            None,
        ));
    }
    if !promotion.finalization_eligible()
        || promotion.gate_outcome().gate_results != promotion.gate_results
    {
        return Err(Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.gate_results",
            "manual finalization can inherit only authoritative green promotion gates; run fresh verification",
            None,
            None,
        ));
    }
    let candidate: crate::agent_task_gate::AgentTaskGateCandidateCheckout = serde_json::from_value(
        promotion.provenance["candidate_checkout"].clone(),
    )
    .map_err(|_| {
        Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.provenance.candidate_checkout",
            "green promotion reuse requires an immutable candidate checkout identity",
            None,
            None,
        )
    })?;
    let promoted_candidate: crate::agent_task_promotion::AgentTaskPromotionCandidate =
        serde_json::from_value(promotion.provenance["candidate"].clone()).map_err(|_| {
            Error::validation_invalid_argument(
                "cook_delivery.artifacts.promotion.provenance.candidate",
                "green promotion reuse requires the exact promoted Git candidate fingerprint",
                None,
                None,
            )
        })?;
    let crate::agent_task_promotion::AgentTaskPromotionCandidate::Git { fingerprint } =
        promoted_candidate
    else {
        return Err(Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.provenance.candidate",
            "green promotion reuse requires the exact promoted Git candidate fingerprint",
            None,
            None,
        ));
    };
    if candidate.schema != "homeboy/agent-task-gate-candidate-checkout/v2"
        || candidate.commit.trim().is_empty()
        || candidate.tree.trim().is_empty()
        || candidate.tree != fingerprint.tree
    {
        return Err(Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.provenance.candidate_checkout",
            "green promotion gate checkout does not match the exact promoted candidate tree; run fresh verification",
            None,
            None,
        ));
    }
    let gate_bindings = promotion
        .deterministic_gates
        .iter()
        .map(|gate| {
            let invocation = gate.invocation()?;
            if gate.id.trim().is_empty()
                || gate.candidate_checkout.as_ref() != Some(&candidate)
            {
                return Err(Error::validation_invalid_argument(
                    "cook_delivery.artifacts.promotion.deterministic_gates",
                    "green promotion gate commands and candidate identities do not match their durable receipt; run fresh verification",
                    None,
                    None,
                ));
            }
            Ok((
                gate.id.clone(),
                invocation.identity_digest()?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let gate_command_sha256: std::collections::BTreeMap<_, _> =
        gate_bindings.iter().cloned().collect();
    if gate_command_sha256.len() != gate_bindings.len() {
        return Err(Error::validation_invalid_argument(
            "cook_delivery.artifacts.promotion.deterministic_gates.id",
            "green promotion reuse requires unique non-empty retained gate ids",
            None,
            None,
        ));
    }
    let gate_ids = gate_bindings
        .into_iter()
        .map(|(gate_id, _)| gate_id)
        .collect::<Vec<_>>();
    let verified_commands =
        crate::agent_task_review_dossier::verified_commands_from_promotion(&promotion);
    options.evidence.verification.targeted_checks_run = verified_commands
        .iter()
        .map(|verified| verified.command.clone())
        .collect();
    options.review_dossier.verified_commands = verified_commands;
    options.review_dossier.evidence.push(
        crate::agent_task_review_dossier::AgentTaskReviewEvidence::new(
            format!(
                "Verified inherited promotion evidence: {} exact candidate-bound gate(s) from {}.",
                gate_ids.len(),
                gate_proof.run_id
            ),
            None,
        ),
    );
    options.gate_results = promotion
        .gate_results
        .iter()
        .map(|gate| AgentTaskGateResult {
            name: gate.name.clone(),
            status: "passed".to_string(),
            detail: Some("verified inherited promotion evidence".to_string()),
        })
        .collect();
    options.candidate = promotion.candidate.clone();
    options.changed_files = promotion.changed_files.clone();
    options.normalized_gate_results = promotion.gate_results;
    options.inherited_gate_evidence = Some(AgentTaskInheritedGateEvidence {
        schema: AGENT_TASK_INHERITED_GATE_EVIDENCE_SCHEMA.to_string(),
        status: "verified_inherited".to_string(),
        source_run_id: gate_proof.run_id,
        promotion_schema: promotion.schema,
        target_worktree: promotion.to_worktree,
        target_path: options.path.clone(),
        verified_base,
        candidate,
        gate_ids,
        gate_command_sha256,
    });
    Ok(())
}

/// Error detail holding the bounded output of each red gate a finalization
/// refusal names.
pub(crate) const RED_GATE_OUTPUT_KEY: &str = "red_gate_output";

/// The bounded failure excerpt of every red gate, in gate order.
fn red_gate_output(gates: &[HomeboyGateResult]) -> Vec<serde_json::Value> {
    gates
        .iter()
        .filter(|gate| gate.status != HomeboyGateStatus::Passed)
        .filter_map(|gate| {
            let value = serde_json::to_value(gate).ok()?;
            let output =
                crate::agent_task_gate::failure_excerpt::gate_failure_excerpt_from_value(&value)?;
            Some(json!({ "gate": gate.name, "output": output }))
        })
        .collect()
}

/// The red gates' output a finalization refusal retained, joined for a
/// delivery blocker.
pub(crate) fn red_gate_output_of(error: &Error) -> Option<String> {
    let output = error.details[RED_GATE_OUTPUT_KEY]
        .as_array()?
        .iter()
        .filter_map(|gate| gate["output"].as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    (!output.is_empty()).then_some(output)
}

pub(crate) fn validate_finalization_gates(gates: &[HomeboyGateResult]) -> Result<()> {
    if gates.is_empty() {
        return Err(Error::validation_invalid_argument(
            "gate_results",
            "at least one deterministic green gate is required before PR finalization",
            None,
            None,
        ));
    }
    let red: Vec<String> = gates
        .iter()
        // A gate that also fails on base does not verify the candidate (#19943).
        .filter(|gate| gate.status != HomeboyGateStatus::Passed)
        .map(|gate| match gate.evidence["exit_code"].as_i64() {
            Some(exit_code) => format!("{}={:?} (exit {exit_code})", gate.name, gate.status),
            None => format!("{}={:?}", gate.name, gate.status),
        })
        .collect();
    if !red.is_empty() {
        // A gate that never executed (its runner was unavailable) did not
        // judge the candidate; running it again can make progress.
        let unexecuted = gates.iter().all(|gate| {
            matches!(
                gate.status,
                HomeboyGateStatus::Passed | HomeboyGateStatus::Blocked
            )
        });
        let mut refusal = Error::validation_invalid_argument(
            "gate_results",
            format!(
                "finalization requires green gates; red gates: {}",
                red.join(", ")
            ),
            None,
            None,
        )
        .with_retryable(unexecuted);
        // The refusal keeps each red gate's own output: a re-verification's
        // gate run is not recorded anywhere else (#20461).
        refusal.details[RED_GATE_OUTPUT_KEY] = json!(red_gate_output(gates));
        // A gate that ran and failed is the Cook's gate verdict, not a
        // controller fault: delivery ends the Cook as `gate_failed` (#20241).
        if unexecuted {
            return Err(refusal);
        }
        return Err(crate::agent_task_service::CookDeliveryBlockerCode::Gate(
            GateVerdict::GateFailed,
        )
        .mark(refusal));
    }
    Ok(())
}

/// Render the recorded target move consistently across publication surfaces.
pub(crate) fn reverification_label(base_move: PublicationBaseMove, tip: &str) -> String {
    let reverified = match base_move {
        PublicationBaseMove::Unmoved => return "unchanged".to_string(),
        PublicationBaseMove::Disjoint { target_commits: 1 } => {
            "skipped (disjoint, 1 commit)".to_string()
        }
        PublicationBaseMove::Disjoint { target_commits } => {
            format!("skipped (disjoint, {target_commits} commits)")
        }
        PublicationBaseMove::Reverified => "yes".to_string(),
        PublicationBaseMove::ReusedGates => "skipped (same gated tree)".to_string(),
        PublicationBaseMove::SkippedWithOperatorEvidence => {
            "skipped (infrastructure blocked; operator evidence supplied)".to_string()
        }
        PublicationBaseMove::SkippedForPrCi => {
            "skipped (left to the pull request's checks)".to_string()
        }
        PublicationBaseMove::NotReverified => "no".to_string(),
    };
    format!("target now {tip}, re-verified: {reverified}")
}

fn is_green_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "green" | "passed" | "pass" | "succeeded" | "success" | "ok"
    )
}

impl From<AgentTaskGateResult> for HomeboyGateResult {
    fn from(gate: AgentTaskGateResult) -> Self {
        let status = if is_green_status(&gate.status) {
            HomeboyGateStatus::Passed
        } else {
            HomeboyGateStatus::Failed
        };
        let summary = match gate
            .detail
            .as_deref()
            .filter(|detail| !detail.trim().is_empty())
        {
            Some(detail) => format!("{}: {} ({detail})", gate.name, gate.status),
            None => format!("{}: {}", gate.name, gate.status),
        };

        HomeboyGateResult::new(
            format!("finalization.gate.{}", gate.name),
            gate.name.clone(),
            HomeboyGateKind::Command,
            status,
        )
        .summary(summary)
        .evidence(json!({
            "name": gate.name,
            "status": gate.status,
            "detail": gate.detail,
        }))
        .retryable(status == HomeboyGateStatus::Failed)
        .provenance(json!({
            "source_type": "AgentTaskGateResult",
        }))
    }
}

fn refuse_protected_head(head: &str, protected_branches: &[String]) -> Result<()> {
    if protected_branches.iter().any(|branch| branch == head) {
        return Err(Error::validation_invalid_argument(
            "head",
            format!(
                "refusing to finalize directly on protected branch '{}'",
                head
            ),
            None,
            Some(protected_branches.to_vec()),
        ));
    }
    Ok(())
}

pub fn validate_publication_intent(intent: &AgentTaskPublicationIntent) -> Result<()> {
    if intent.schema != AGENT_TASK_PUBLICATION_INTENT_SCHEMA {
        return Err(Error::validation_invalid_argument(
            "publication_intent.schema",
            "publication intent schema is not supported",
            None,
            Some(vec![intent.schema.clone()]),
        ));
    }
    if intent.run_id.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "publication_intent.run_id",
            "publication intent requires a run id",
            None,
            None,
        ));
    }
    if intent.action.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "publication_intent.action",
            "publication intent requires an action",
            None,
            None,
        ));
    }
    if intent.target.kind.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "publication_intent.target.kind",
            "publication intent requires a target kind",
            None,
            None,
        ));
    }
    if intent
        .target
        .head
        .as_deref()
        .unwrap_or_default()
        .trim()
        .is_empty()
    {
        return Err(Error::validation_invalid_argument(
            "publication_intent.target.head",
            "publication intent requires a target head ref",
            None,
            None,
        ));
    }
    Ok(())
}

/// The one owner of "did the publication commit reach the remote branch".
/// A push that reports success while the remote branch is absent or holds a
/// different commit is lost work, so publication stops with the typed
/// `publication_not_on_remote` blocker naming both SHAs (#19786).
pub(crate) fn ensure_published_on_remote(
    head: &str,
    expected_sha: &str,
    observed_sha: Option<&str>,
) -> Result<()> {
    let observed = observed_sha.map(str::trim).filter(|sha| !sha.is_empty());
    if observed == Some(expected_sha) {
        return Ok(());
    }
    let observed_label = observed.unwrap_or("<absent>");
    let mut error = Error::validation_invalid_argument(
        "publication_not_on_remote",
        format!(
            "remote branch `{head}` is at `{observed_label}`, not the publication commit `{expected_sha}`; nothing was published"
        ),
        Some(head.to_string()),
        None,
    );
    error.details["blocker"] = json!({
        "kind": "publication_not_on_remote",
        "branch": head,
        "expected_sha": expected_sha,
        "observed_sha": observed,
    });
    Err(error)
}

fn read_publication_head(
    run_id: &str,
    head: &str,
    published_sha: &str,
    mut observe: impl FnMut(bool) -> Result<AgentTaskPublicationBinding>,
) -> Result<AgentTaskPublicationBinding> {
    let mut diagnostic = String::new();
    let mut refresh_remote = false;
    for attempt in 0..3 {
        match observe(refresh_remote) {
            Ok(binding) => {
                // GitHub's PR head may lag; a mismatched remote ref is not PR lag.
                ensure_published_on_remote(head, published_sha, Some(&binding.remote_sha))?;
                if binding.pr_head_sha == published_sha {
                    return Ok(binding);
                }
                diagnostic = format!("expected {published_sha}, observed {}", binding.pr_head_sha);
                refresh_remote = true;
            }
            Err(error) if error.details["blocker"]["kind"] == "publication_not_on_remote" => {
                return Err(error)
            }
            Err(error) => {
                diagnostic = error.message;
                break;
            }
        }
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    let mut error = Error::validation_invalid_argument("publication_binding", format!("PR left open; head read-back failed: {diagnostic}; retry with `homeboy agent-task recover {run_id}`"), None, None);
    error.retryable = Some(true);
    Err(error)
}

fn build_pr_publication_intent(
    options: &AgentTaskPrFinalizationOptions,
    head: &str,
    changed_files: &[String],
    base: &AgentTaskPrResolvedBase,
) -> AgentTaskPublicationIntent {
    AgentTaskPublicationIntent {
        schema: AGENT_TASK_PUBLICATION_INTENT_SCHEMA.to_string(),
        run_id: options.run_id.clone(),
        action: "review_request".to_string(),
        target: AgentTaskPublicationTarget {
            kind: "code_review".to_string(),
            publication_route: None,
            adapter: Some("github_pull_request".to_string()),
            path: Some(options.path.clone()),
            base: Some(options.base.clone()),
            verified_base_sha: Some(base.sha.clone()),
            publication_base_sha: None,
            publication_base_behind_by: None,
            publication_base_move: None,
            head: Some(head.to_string()),
            url: None,
        },
        changed_files: changed_files.to_vec(),
        source_refs: options.evidence.source_refs.clone(),
        artifact_refs: options.evidence.artifact_refs.clone(),
    }
}

fn publication_proof(
    intent: &AgentTaskPublicationIntent,
    status: &str,
    adapter_action: &str,
    adapter_ref: Option<String>,
    git_identity: Option<homeboy_core::git::GitIdentityProof>,
    git_tracking: Option<AgentTaskPublicationGitTracking>,
    binding: Option<AgentTaskPublicationBinding>,
) -> AgentTaskPublicationProof {
    let mut target = intent.target.clone();
    target.url = adapter_ref.clone();
    AgentTaskPublicationProof {
        schema: AGENT_TASK_PUBLICATION_PROOF_SCHEMA.to_string(),
        run_id: intent.run_id.clone(),
        status: status.to_string(),
        intent_schema: intent.schema.clone(),
        publication_sha: git_tracking
            .as_ref()
            .map(|tracking| tracking.verified_remote_sha.clone()),
        target,
        adapter_action: (adapter_action != "none").then(|| adapter_action.to_string()),
        adapter_ref,
        git_identity,
        git_tracking,
        binding,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "finalization report preserves independently persisted publication proof fields"
)]
fn report(
    options: &AgentTaskPrFinalizationOptions,
    publication_intent: AgentTaskPublicationIntent,
    head: &str,
    status: homeboy_core::cook_status::CookStatus,
    pr_action: &str,
    pr_number: Option<u64>,
    pr_url: Option<String>,
    changed_files: Vec<String>,
    committed: bool,
    pushed: bool,
    git_identity: Option<homeboy_core::git::GitIdentityProof>,
    git_tracking: Option<AgentTaskPublicationGitTracking>,
    binding: Option<AgentTaskPublicationBinding>,
    acceptance: Option<crate::agent_task_lifecycle::AgentTaskAcceptanceRecord>,
) -> AgentTaskPrFinalizationReport {
    let publication_proof = publication_proof(
        &publication_intent,
        status.as_str(),
        pr_action,
        pr_url.clone(),
        git_identity,
        git_tracking,
        binding,
    );
    let finalization_outcome = finalization_outcome(
        &publication_intent,
        &publication_proof,
        status.as_str(),
        pr_action,
        pr_number,
        pr_url.clone(),
        &changed_files,
        committed,
        pushed,
    );
    AgentTaskPrFinalizationReport {
        schema: AGENT_TASK_PR_FINALIZATION_SCHEMA.to_string(),
        run_id: options.run_id.clone(),
        status,
        path: options.path.clone(),
        base: options.base.clone(),
        head: head.to_string(),
        title: options.title.clone(),
        pr_action: pr_action.to_string(),
        pr_number,
        pr_url,
        changed_files,
        gate_results: options.gate_results.clone(),
        proof: proof::build_finalization_proof(options),
        publication_intent,
        publication_proof,
        finalization_outcome,
        acceptance,
        review_dossier: options.review_dossier.clone(),
        manual_finalization: options.manual_finalization,
        inherited_gate_evidence: options.inherited_gate_evidence.clone(),
        pr_draft: None,
        evidence: options.evidence.clone(),
    }
}

pub(crate) fn authorized_replacement_gate_proof(promotion: &AgentTaskPromotionReport) -> bool {
    let proof = &promotion.provenance["replacement_gate_proof"];
    proof["schema"] == "homeboy/agent-task-replacement-gate-proof/v1"
        && proof["externally_produced"] == true
        && proof["operator_authorization"]
            .as_str()
            .is_some_and(|value| !value.trim().is_empty())
        && proof["original_history"]["run_id"].as_str() == promotion.source.run_id.as_deref()
        && proof["original_history"]["sha256"]
            .as_str()
            .is_some_and(|digest| digest.len() == 64)
        && promotion.finalization_eligible()
}

fn validate_durable_publication_eligibility(
    run: &AgentTaskPrDurableRun,
    promotion: &AgentTaskPromotionReport,
    gate_failed_draft: bool,
) -> Result<()> {
    let lifecycle = &run.lifecycle;
    let producing_runtime = run
        .provider_runtime
        .iter()
        .rev()
        .find(|runtime| runtime.task_id == promotion.source.task_id);
    let fingerprinted_candidate = matches!(
        serde_json::from_value::<crate::agent_task_promotion::AgentTaskPromotionCandidate>(
            promotion.provenance["candidate"].clone(),
        ),
        Ok(crate::agent_task_promotion::AgentTaskPromotionCandidate::Git { .. })
    );
    let failed_draft = gate_failed_draft
        && (promotion.status
            == crate::agent_task_promotion::AgentTaskPromotionStatus::Gate(
                GateVerdict::GateFailed,
            )
            || promotion.infrastructure_only_blocking_gates());
    if failed_draft && !promotion.changed_files.is_empty() && promotion.candidate.is_some() {
        // The typed gated candidate is checked against the request and the
        // publication tree by the engine, including for failed-gate drafts.
        return Ok(());
    }
    let green_gates = promotion.finalization_eligible();
    // Retry history is durable and intentionally retains failed attempts. It
    // must not veto publication when every recorded runtime succeeded.
    let all_provider_runtimes_succeeded = !run.provider_runtime.is_empty()
        && run
            .provider_runtime
            .iter()
            .all(|runtime| runtime.state == ProviderRuntimeState::Succeeded);
    // Publication rests on the recorded candidate and the gates bound to it
    // (#16441, #16602, #17375). Homeboy's own promotion binds its gates to the
    // fingerprint it records with them; an operator replacement binds them
    // through its authorized proof. The producing runtime's terminal state is
    // not an extra requirement: a provider can time out or be cancelled after
    // producing the candidate, and recording green delivery advances execution
    // to Succeeded while that runtime stays Failed.
    let verified_candidate = producing_runtime.is_some()
        && fingerprinted_candidate
        && match promotion.provenance.get("replacement_gate_proof") {
            None => promotion.applied_with_passing_verdict(),
            Some(_) => authorized_replacement_gate_proof(promotion),
        };
    let publishable_execution = matches!(
        lifecycle.execution.state,
        RunExecutionState::Succeeded
            | RunExecutionState::PartialFailure
            | RunExecutionState::CandidateRecoverable
    );
    if (lifecycle.execution.state == RunExecutionState::Succeeded
        && all_provider_runtimes_succeeded)
        || (publishable_execution && verified_candidate)
    {
        return Ok(());
    }

    let recovery = promotion.provenance.pointer("/adoption/recovery");
    let candidate_ref = promotion.provenance["adoption"]["candidate_ref"].as_str();
    let candidate_head = promotion
        .provenance
        .pointer("/candidate/fingerprint/head")
        .and_then(serde_json::Value::as_str);
    let authenticated_adoption = matches!(
        lifecycle.execution.state,
        RunExecutionState::Cancelled | RunExecutionState::Failed
    ) && no_real_provider_execution(&run.provider_runtime)
        && promotion.provenance["adoption"]["source_run_id"]
            == promotion.source.run_id.clone().unwrap_or_default()
        && candidate_ref.is_some_and(is_git_commit_identity)
        && candidate_ref == candidate_head
        && recovery.is_some_and(|recovery| {
            crate::agent_task_lifecycle::candidate_adoption_recovery_eligibility(recovery).is_some()
        })
        && green_gates;
    if authenticated_adoption {
        return Ok(());
    }

    // An externally prepared commit has no successful provider runtime to
    // attest. Its authenticated adoption promotion supplies equivalent,
    // candidate-bound evidence instead.
    let committed_change_provenance = promotion.provenance["change_source"] == "local_commits"
        && promotion
            .provenance
            .get("commit_range")
            .and_then(serde_json::Value::as_str)
            .and_then(|range| range.rsplit_once(".."))
            .is_some_and(|(_, candidate)| Some(candidate) == candidate_head)
        && promotion
            .provenance
            .get("commits")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|commits| !commits.is_empty());
    let candidate_is_bound = candidate_ref.is_some_and(|candidate_ref| {
        is_git_commit_identity(candidate_ref)
            && candidate_head.is_some_and(|candidate_head| {
                is_full_git_commit_identity(candidate_head)
                    && (candidate_ref == candidate_head
                        || candidate_head.starts_with(candidate_ref))
            })
    });
    let authenticated_external_adoption = promotion.applied_with_passing_verdict()
        && promotion.provenance["adoption"]["source_run_id"]
            == promotion.source.run_id.clone().unwrap_or_default()
        && candidate_is_bound
        && committed_change_provenance;
    if authenticated_external_adoption {
        return Ok(());
    }

    let reason = if !green_gates {
        "publication refused: gates are not green; at least one passing gate is required"
    } else if !fingerprinted_candidate {
        "publication refused: candidate is not fingerprinted"
    } else if promotion.status != crate::agent_task_promotion::AgentTaskPromotionStatus::Applied {
        "publication refused: candidate is not applied"
    } else if !publishable_execution {
        "publication refused: wrong execution state without authenticated candidate adoption"
    } else {
        "publication refused: no provider runtime is recorded for the candidate's task, or its candidate-bound replacement/adoption proof is invalid"
    };
    Err(
        crate::agent_task_service::CookDeliveryBlockerCode::PublishRefused.mark(
            Error::validation_invalid_argument("run_id", reason, None, None),
        ),
    )
}

fn no_real_provider_execution(
    provider_runtime: &[homeboy_core::run_lifecycle_record::ProviderRuntimeLifecycle],
) -> bool {
    provider_runtime.iter().all(|runtime| {
        runtime.external_runtime_ids.is_empty()
            && runtime.metadata["evidence_source"] == "canonical_executor_outcome"
    })
}

fn is_git_commit_identity(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_full_git_commit_identity(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[expect(
    clippy::too_many_arguments,
    reason = "outcome fields mirror the durable finalization schema"
)]
fn finalization_outcome(
    intent: &AgentTaskPublicationIntent,
    publication_proof: &AgentTaskPublicationProof,
    status: &str,
    pr_action: &str,
    pr_number: Option<u64>,
    pr_url: Option<String>,
    changed_files: &[String],
    committed: bool,
    pushed: bool,
) -> AgentTaskPrFinalizationOutcome {
    let published = matches!(pr_action, "created" | "updated" | "already_merged");
    AgentTaskPrFinalizationOutcome {
        schema: AGENT_TASK_PR_FINALIZATION_OUTCOME_SCHEMA.to_string(),
        run_id: intent.run_id.clone(),
        status: status.to_string(),
        publication_status: publication_proof.status.clone(),
        publication_action: pr_action.to_string(),
        target: publication_proof.target.clone(),
        base: intent.target.base.clone().unwrap_or_default(),
        head: intent.target.head.clone().unwrap_or_default(),
        pr_number,
        pr_url,
        changed_files: changed_files.to_vec(),
        committed,
        pushed,
        published,
    }
}

#[cfg(test)]
pub(crate) mod tests;
