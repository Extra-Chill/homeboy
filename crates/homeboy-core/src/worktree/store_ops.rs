use super::reaping;
use super::*;
use crate::worktree_provider::WorktreeTerminalDisposition;
use base64::Engine;
use homeboy_engine_primitives::shell::shell_arg;
use serde::{Deserialize, Serialize};

const WORKTREE_LIST_CURSOR_SCHEMA: &str = "homeboy/worktree-list-cursor/v1";

/// The filename is the immutable ordering key for a list page. Keep it inside
/// a versioned envelope so the wire cursor is opaque and independently
/// evolvable from task-worktree record IDs.
#[derive(Debug, Serialize, Deserialize)]
struct WorktreeListCursor {
    schema: String,
    manifest_name: String,
}

fn encode_worktree_list_cursor(manifest_name: String) -> String {
    let cursor = WorktreeListCursor {
        schema: WORKTREE_LIST_CURSOR_SCHEMA.to_string(),
        manifest_name,
    };
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&cursor).expect("worktree list cursor serializes"))
}

pub(super) fn decode_worktree_list_cursor(value: &str) -> Result<String> {
    let invalid = || {
        Error::validation_invalid_argument(
            "cursor",
            "must be an opaque worktree-list continuation with schema homeboy/worktree-list-cursor/v1",
            Some(value.to_string()),
            None,
        )
    };
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| invalid())?;
    let cursor: WorktreeListCursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if cursor.schema != WORKTREE_LIST_CURSOR_SCHEMA || cursor.manifest_name.is_empty() {
        return Err(invalid());
    }
    Ok(cursor.manifest_name)
}

pub(super) fn adopt_with_store(
    options: WorktreeAdoptOptions,
    store_dir: &Path,
) -> Result<WorktreeAdoptOutput> {
    if options.handle.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "handle",
            "Adopted workspace handle must not be empty",
            Some(options.handle),
            None,
        ));
    }
    let path = PathBuf::from(&options.path).canonicalize().map_err(|err| {
        Error::validation_invalid_argument(
            "path",
            "Adopted workspace path must exist on the controller",
            Some(format!("{} ({err})", options.path)),
            Some(vec![
                "Pass an existing local checkout or workspace path.".to_string()
            ]),
        )
    })?;
    if !path.is_dir() {
        return Err(Error::validation_invalid_argument(
            "path",
            "Adopted workspace path must be a directory",
            Some(path.display().to_string()),
            None,
        ));
    }
    let record = AdoptedWorkspaceRecord {
        handle: options.handle,
        path: path.display().to_string(),
        kind: options.kind,
        provenance: options.provenance,
        created_at: chrono::Utc::now().to_rfc3339(),
        state: TaskWorktreeState::Active,
    };
    write_adopted_record(store_dir, &record)?;
    Ok(WorktreeAdoptOutput { record })
}

pub(super) fn import_with_store(
    options: WorktreeImportOptions,
    store_dir: &Path,
) -> Result<WorktreeImportOutput> {
    with_task_worktree_registry_write_lock(|| {
        if options.branch.trim().is_empty() {
            return Err(Error::validation_invalid_argument(
                "branch",
                "Imported worktree branch must not be empty",
                None,
                None,
            ));
        }
        if options.base_ref.trim().is_empty() {
            return Err(Error::validation_invalid_argument(
                "base_ref",
                "Imported worktree base ref must not be empty",
                None,
                None,
            ));
        }
        if let Some(created_at) = &options.created_at {
            chrono::DateTime::parse_from_rfc3339(created_at).map_err(|error| {
                Error::validation_invalid_argument(
                    "created_at",
                    "Imported worktree creation timestamp must be RFC 3339",
                    Some(format!("{created_at} ({error})")),
                    None,
                )
            })?;
        }
        let target = component::resolve_target(TargetSpec {
            component_id: Some(&options.component_id),
            path_override: None,
            project: None,
            capability: None,
            allow_synthetic: false,
            accept_bare_directory: false,
            ..TargetSpec::default()
        })?;
        let source_checkout = source_checkout_for_worktree(&target)?;
        let path = PathBuf::from(&options.path)
            .canonicalize()
            .map_err(|error| {
                Error::validation_invalid_argument(
                    "path",
                    "Imported worktree path must exist on the controller",
                    Some(format!("{} ({error})", options.path)),
                    None,
                )
            })?;
        let expected_handle = format!("{}@{}", target.component_id, branch_slug(&options.branch));
        if options.handle != expected_handle {
            return Err(Error::validation_invalid_argument(
                "handle",
                "Imported worktree handle must exactly match its component and branch",
                Some(options.handle),
                Some(vec![format!("expected: {expected_handle}")]),
            ));
        }
        let expected_path = source_checkout
            .parent()
            .ok_or_else(|| Error::internal_unexpected("source checkout has no parent"))?
            .join(&expected_handle);
        if path == source_checkout || path != normalize_missing_path(&expected_path) {
            return Err(Error::validation_invalid_argument(
                "path",
                "Imported worktree must be the exact non-primary path for its native handle",
                Some(path.display().to_string()),
                Some(vec![format!("expected: {}", expected_path.display())]),
            ));
        }
        let registration = branch_worktree_registrations(&source_checkout, &options.branch)?
            .into_iter()
            .find(|registration| registration.path == path && !registration.prunable)
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "path",
                    "Imported path is not the live exact Git worktree registration for its branch",
                    Some(path.display().to_string()),
                    None,
                )
            })?;
        verify_linked_worktree_identity(&source_checkout, &path, &options.branch)?;

        let identity = task_worktree_workspace_identity(&target.component_id, &expected_handle)?;
        if record_path(store_dir, &expected_handle).exists() {
            let record = read_record(store_dir, &expected_handle)?;
            let exact_replay = record.component_id == target.component_id
                && normalize_missing_path(Path::new(&record.source_checkout)) == source_checkout
                && normalize_missing_path(Path::new(&record.worktree_path)) == path
                && record.branch == options.branch
                && record.base_ref == options.base_ref
                && record.task_url == options.task_url
                && record.run_id == options.owner_run_ref
                && record.cleanup_policy == options.cleanup_policy
                && options
                    .created_at
                    .as_ref()
                    .is_none_or(|created_at| &record.created_at == created_at)
                && record.state == TaskWorktreeState::Active
                && record.terminal_disposition.is_none()
                && record.effective_workspace_identity()? == identity;
            if !exact_replay {
                return Err(Error::validation_invalid_argument(
                    "handle",
                    "Imported worktree conflicts with the existing native lifecycle record",
                    Some(expected_handle),
                    None,
                ));
            }
            return Ok(WorktreeImportOutput {
                record,
                imported: false,
            });
        }

        let record = TaskWorktreeRecord {
            id: expected_handle,
            component_id: target.component_id,
            source_checkout: source_checkout.display().to_string(),
            worktree_path: path.display().to_string(),
            branch: options.branch,
            base_ref: options.base_ref,
            workspace_identity: Some(identity),
            task_url: options.task_url,
            run_id: options.owner_run_ref,
            cleanup_policy: options.cleanup_policy,
            terminal_disposition: None,
            branch_cleanup_intent: BranchCleanupIntent::DeleteWhenMerged,
            created_at: options
                .created_at
                .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
            state: TaskWorktreeState::Active,
            lifecycle_revision: 0,
            terminal_workspace_authority: None,
        };
        let _ = registration;
        write_record_unlocked(store_dir, &record)?;
        Ok(WorktreeImportOutput {
            record,
            imported: true,
        })
    })
}

#[cfg(test)]
pub(super) fn cleanup_with_store(
    options: WorktreeCleanupOptions,
    store: &Path,
) -> Result<WorktreeCleanupOutput> {
    cleanup_with_store_page(
        WorktreeCleanupPageOptions {
            cleanup: options,
            limit: usize::MAX,
            cursor: None,
            deadline: None,
        },
        store,
    )
}

pub(super) fn cleanup_with_store_page(
    page: WorktreeCleanupPageOptions,
    store: &Path,
) -> Result<WorktreeCleanupOutput> {
    let options = page.cleanup.clone();
    if !options.dry_run {
        retire_residue_with_store(store)?;
    }
    let settled = if options.dry_run {
        plan_terminal_records(store)?
    } else {
        settle_terminal_records(store, None)?
    };
    let mut candidates = Vec::new();
    let mut removed = Vec::new();
    let mut skipped = Vec::new();
    let mut reclaimed_bytes = 0u64;
    // A cursor into the unrecorded phase means every record was already
    // processed by an earlier page.
    let mut records = scan_with_settled(store, &settled)?
        .into_iter()
        .filter(|record| {
            page.cursor.as_ref().is_none_or(|cursor| {
                !cursor.starts_with(unrecorded::UNRECORDED_CURSOR_PREFIX) && record.id > *cursor
            })
        });
    let concurrency = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(8)
        .min(page.limit.max(1));
    // Workers only observe state. Consume results in registry order and keep
    // mutations serial, under the existing removal fences.
    let mut records = std::iter::from_fn(|| {
        let batch: Vec<_> = records.by_ref().take(concurrency).collect();
        if batch.is_empty() {
            return None;
        }
        Some(std::thread::scope(|scope| {
            let workers: Vec<_> = batch
                .into_iter()
                .map(|record| {
                    if cleanup_probe_eligible(&record) && !deadline_exhausted(page.deadline) {
                        eprintln!("Inspecting task worktree {}", record.id);
                    }
                    scope.spawn(move || {
                        let probe = (cleanup_probe_eligible(&record)
                            && !deadline_exhausted(page.deadline))
                        .then(|| inspect_cleanup_record(&record, page.deadline));
                        (record, probe)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().expect("worktree probe worker panicked"))
                .collect::<Vec<_>>()
        }))
    })
    .flatten();
    let mut next_cursor = None;
    let mut continuation = None;
    // Only advance the cursor after a record has been fully inspected. If the
    // deadline interrupts an inspection, resuming after that record would drop
    // it from every subsequent page.
    let mut last_id = None;
    let mut inspected = 0usize;
    for (record, probe) in records.by_ref() {
        // A record this pass just settled still gets the audited missing-path
        // retirement below.
        if task_worktree_liveness(&record, false).residue()
            && !settled.iter().any(|settled| settled.id == record.id)
        {
            last_id = Some(record.id.clone());
            continue;
        }
        if inspected == page.limit.max(1) {
            next_cursor = last_id.clone();
            continuation = Some(cleanup_continuation(&page, next_cursor.as_deref()));
            break;
        }
        inspected += 1;
        if page
            .deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            next_cursor = last_id.clone().or_else(|| page.cursor.clone());
            continuation = Some(cleanup_continuation(&page, next_cursor.as_deref()));
            break;
        }
        if !record.state.holds_checkout() {
            last_id = Some(record.id.clone());
            continue;
        }
        // A missing checkout needs no discard authority: nothing remains at
        // the path to delete. Retire only metadata under the normal lease and
        // claim fence, preserving any local branch regardless of flags.
        if !Path::new(&record.worktree_path).exists() {
            let owners = live_workspace_owners(&record, store)?;
            if owners.is_empty() {
                let safety = orphan_safety_report(&record);
                let branch_cleanup =
                    branch_cleanup_unknown(&record, "missing path; branch preserved".to_string());
                candidates.push(WorktreeCleanupCandidate {
                    estimated_bytes: measure_cleanup_candidate(
                        Path::new(&record.worktree_path),
                        page.deadline,
                    ),
                    record: record.clone(),
                    safety,
                    branch_cleanup,
                });
                if !options.dry_run {
                    match with_task_worktree_registry_write_lock(|| {
                        let current = read_record(store, &record.id)?;
                        if Path::new(&current.worktree_path).exists() {
                            return Err(Error::internal_unexpected(
                                "worktree reappeared during metadata reconciliation",
                            ));
                        }
                        retire_orphan_record(
                            WorktreeRemoveOptions {
                                id: current.id.clone(),
                                force: false,
                                cleanup_branch: false,
                                allow_unmerged_branch: false,
                                reason: Some("cleanup missing worktree metadata".to_string()),
                                reaper: options.reaper.clone(),
                            },
                            store,
                            current,
                        )
                    }) {
                        Ok(output) => removed.push(output),
                        Err(error) => skipped.push(WorktreeCleanupSkipped {
                            record: record.clone(),
                            safety: None,
                            reasons: vec![error.message],
                        }),
                    }
                }
                last_id = Some(record.id.clone());
                continue;
            }
        }
        if record.cleanup_policy == CleanupPolicy::PreserveOnFailure {
            last_id = Some(record.id.clone());
            continue;
        }
        let probe = probe.unwrap_or_else(|| inspect_cleanup_record(&record, page.deadline));
        let safety = match probe.safety {
            Ok(safety) => safety,
            Err(error) => {
                if deadline_exhausted(page.deadline) {
                    next_cursor = last_id.clone().or_else(|| page.cursor.clone());
                    continuation = Some(cleanup_continuation(&page, next_cursor.as_deref()));
                    break;
                }
                skipped.push(WorktreeCleanupSkipped {
                    record: record.clone(),
                    safety: None,
                    reasons: vec![error.message],
                });
                last_id = Some(record.id.clone());
                continue;
            }
        };
        let branch_cleanup = match probe.branch_cleanup {
            Ok(report) => report,
            Err(_error) if deadline_exhausted(page.deadline) => {
                next_cursor = last_id.clone().or_else(|| page.cursor.clone());
                continuation = Some(cleanup_continuation(&page, next_cursor.as_deref()));
                break;
            }
            Err(error) => branch_cleanup_unknown(&record, error.message),
        };
        let live_owners = live_workspace_owners(&record, store)?;
        if !live_owners.is_empty() {
            // Attribute the refusal to the exact holder session/run so an
            // operator can see which live loop owns the checkout.
            skipped.push(WorktreeCleanupSkipped {
                record: record.clone(),
                safety: Some(safety.clone()),
                reasons: vec![format!(
                    "refuses to remove workspace claimed by {} durable live owner lease(s); holder session/run(s): {}",
                    live_owners.len(),
                    owners_display(&live_owners)
                )],
            });
            last_id = Some(record.id.clone());
            continue;
        }
        if deadline_exhausted(page.deadline) {
            next_cursor = last_id.clone().or_else(|| page.cursor.clone());
            continuation = Some(cleanup_continuation(&page, next_cursor.as_deref()));
            break;
        }
        let branch_never_moved = probe.branch_never_moved;
        let skip_reasons = cleanup_skip_reasons(
            &record,
            &safety,
            &branch_cleanup,
            branch_never_moved,
            options.force,
            &live_owners,
        );
        if !skip_reasons.is_empty() {
            skipped.push(WorktreeCleanupSkipped {
                record: record.clone(),
                safety: Some(safety),
                reasons: skip_reasons,
            });
            last_id = Some(record.id.clone());
            continue;
        }

        let estimated_bytes =
            measure_cleanup_candidate(Path::new(&record.worktree_path), page.deadline);
        candidates.push(WorktreeCleanupCandidate {
            record: record.clone(),
            safety: safety.clone(),
            branch_cleanup: branch_cleanup.clone(),
            estimated_bytes,
        });

        if !options.dry_run {
            if page
                .deadline
                .is_some_and(|deadline| std::time::Instant::now() >= deadline)
            {
                next_cursor = last_id.clone();
                continuation = Some(cleanup_continuation(&page, next_cursor.as_deref()));
                break;
            }
            match remove_with_store_until(
                WorktreeRemoveOptions {
                    id: record.id.clone(),
                    force: options.force,
                    cleanup_branch: options.cleanup_branches,
                    allow_unmerged_branch: options.allow_unmerged_branches,
                    reason: Some("cleanup --include task-worktrees".to_string()),
                    reaper: options.reaper.clone(),
                },
                store,
                page.deadline,
            ) {
                Ok(output) => {
                    reclaimed_bytes += estimated_bytes;
                    removed.push(output);
                }
                Err(error) => skipped.push(WorktreeCleanupSkipped {
                    record: record.clone(),
                    safety: Some(safety),
                    reasons: vec![error.message],
                }),
            }
        }
        last_id = Some(record.id.clone());
    }
    if next_cursor.is_none() && records.next().is_some() {
        next_cursor = last_id;
        continuation = Some(cleanup_continuation(&page, next_cursor.as_deref()));
    }
    let branch_delete_candidates = candidates
        .iter()
        .filter(|candidate| candidate.branch_cleanup.safe_delete)
        .count();
    let unmerged_branches = candidates
        .iter()
        .filter(|candidate| candidate.branch_cleanup.status == BranchCleanupStatus::Unmerged)
        .count();
    let branches_deleted = removed
        .iter()
        .filter(|output| output.branch_cleanup.deleted)
        .count();
    let reconciliation_blockers = skipped
        .iter()
        .filter(|skipped| {
            skipped
                .safety
                .as_ref()
                .is_some_and(|safety| safety.worktree_missing)
        })
        .count();
    let counts = WorktreeCleanupCounts {
        candidates: candidates.len(),
        removed: removed.len(),
        skipped: skipped.len(),
        reconciliation_blockers,
        branch_delete_candidates,
        branches_deleted,
        unmerged_branches,
        estimated_bytes: candidates
            .iter()
            .map(|candidate| candidate.estimated_bytes)
            .sum(),
        reclaimed_bytes,
    };
    Ok(WorktreeCleanupOutput {
        dry_run: options.dry_run,
        counts,
        candidates,
        removed,
        skipped,
        next_cursor,
        continuation,
    })
}

/// Size one cleanup candidate, recorded or unrecorded, so the plan reports
/// what removal frees. A measurement the deadline cut short is a lower bound;
/// a path that no longer exists measures zero.
pub(super) fn measure_cleanup_candidate(
    worktree: &Path,
    deadline: Option<std::time::Instant>,
) -> u64 {
    crate::cleanup::path_usage::measure_path(
        worktree,
        crate::cleanup::path_usage::PathUsageOptions {
            deadline,
            allow_first_step: true,
            ignore_errors: true,
            ..Default::default()
        },
    )
    .map(|measured| measured.usage.logical_bytes)
    .unwrap_or_default()
}

struct CleanupProbe {
    safety: Result<WorktreeSafetyReport>,
    branch_cleanup: Result<WorktreeBranchCleanupReport>,
    branch_never_moved: bool,
}

fn cleanup_probe_eligible(record: &TaskWorktreeRecord) -> bool {
    record.state.holds_checkout()
        && record.cleanup_policy != CleanupPolicy::PreserveOnFailure
        && Path::new(&record.worktree_path).exists()
}

fn inspect_cleanup_record(
    record: &TaskWorktreeRecord,
    deadline: Option<std::time::Instant>,
) -> CleanupProbe {
    // Each worker has its own timeout, bounded by the page deadline.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let deadline = Some(deadline.map_or(end, |page_end| page_end.min(end)));
    let safety = safety_report_until(record, deadline);
    let branch_cleanup = branch_cleanup_report_until(record, deadline);
    let branch_never_moved = branch_cleanup.as_ref().is_ok_and(|report| {
        report.status == BranchCleanupStatus::Merged
            && branch_never_moved_since_creation(record, deadline)
    });
    CleanupProbe {
        safety,
        branch_cleanup,
        branch_never_moved,
    }
}

pub(super) fn cleanup_continuation(
    page: &WorktreeCleanupPageOptions,
    cursor: Option<&str>,
) -> String {
    let cursor = cursor
        .map(|cursor| format!(" --cursor {}", shell_arg(cursor)))
        .unwrap_or_default();
    let apply = (!page.cleanup.dry_run)
        .then_some(" --apply")
        .unwrap_or_default();
    format!(
        "homeboy cleanup --include task-worktrees --limit {}{apply}{cursor}",
        page.limit.max(1)
    )
}

pub(super) fn deadline_exhausted(deadline: Option<std::time::Instant>) -> bool {
    deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline)
}

pub(super) fn cleanup_skip_reasons(
    record: &TaskWorktreeRecord,
    safety: &WorktreeSafetyReport,
    branch_cleanup: &WorktreeBranchCleanupReport,
    branch_never_moved: bool,
    force: bool,
    live_owners: &[String],
) -> Vec<String> {
    let mut reasons = Vec::new();
    // A branch merged into the cleanup base ref is the same terminal evidence
    // plain `worktree remove` accepts without --force (#16147): the landed
    // content already lives in the base (including GitHub squash/rebase
    // merges, via the shared content-containment probe), so cleanup nominates
    // the worktree whether or not its lifecycle owner recorded a succeeded
    // finalization. Unmerged owned work still waits for that finalization so
    // in-flight loops are never reaped out from under their owner. A branch
    // that never moved since it was created is "merged" only because its tip
    // is the base it started from: no work exists yet, so it is no evidence
    // that anything landed. That is the Lab Cook destination, which stays
    // pristine until promotion and must survive until its owner finalizes.
    let branch_merged = branch_cleanup.status == BranchCleanupStatus::Merged && !branch_never_moved;
    if let Some(owner) = record
        .run_id
        .as_deref()
        .filter(|_| record.terminal_disposition.as_deref() != Some("succeeded"))
        .filter(|_| !branch_merged)
    {
        reasons.push(format!(
            "cleanup requires explicit succeeded finalization from lifecycle owner `{owner}`"
        ));
    }
    if safety.primary_checkout {
        reasons.push("refuses to remove primary checkout".to_string());
    }
    if !safety.path_contained {
        reasons.push("worktree path is outside the component checkout parent".to_string());
    }
    if safety.worktree_missing {
        reasons.push("missing active worktree requires `worktree inventory --apply` reconciliation authority".to_string());
    }
    if safety
        .reasons
        .iter()
        .any(|reason| reason == LIVE_CWD_REASON)
    {
        reasons.push(LIVE_CWD_REASON.to_string());
    }
    if !live_owners.is_empty() {
        reasons.push(format!(
            "refuses to remove workspace claimed by {} durable live owner lease(s); holder session/run(s): {}",
            live_owners.len(),
            owners_display(live_owners)
        ));
    }
    if !force {
        reasons.extend(
            safety
                .reasons
                .iter()
                .filter(|reason| reason.starts_with("stash entry belongs to this worktree:"))
                .cloned(),
        );
        if safety.dirty {
            reasons.push("dirty worktree".to_string());
        }
        if safety.unpushed_commits > 0 {
            reasons.push(format!("{} unpushed commit(s)", safety.unpushed_commits));
        }
    }
    reasons
}

/// Pin the repository-local commit identity in a freshly materialized
/// worktree to whatever the target remote's host policy declares, instead of
/// leaving it to fall back to whatever ambient `~/.gitconfig` identity the
/// provisioning environment happens to carry (#13647). Linked worktrees share
/// their source checkout's repository config, so this also corrects the
/// identity used by any sibling worktree of the same remote going forward.
///
/// A no-op when no policy is configured for the remote's host — Homeboy does
/// not invent an identity, it only pins one that is already declared.
fn pin_worktree_identity(worktree_path: &Path) -> Result<()> {
    let path = worktree_path.to_string_lossy();
    if let Some(identity) = git::resolve_host_identity_policy(&path)? {
        git::configure_identity(&path, &identity)?;
    }
    Ok(())
}

pub(super) fn create_with_store(
    options: WorktreeCreateOptions,
    store_dir: &Path,
) -> Result<WorktreeCreateOutput> {
    create_at_with_store(options, store_dir, None, None)
}

pub(super) fn create_at_with_store(
    options: WorktreeCreateOptions,
    store_dir: &Path,
    destination: Option<&Path>,
    pinned_start: Option<&str>,
) -> Result<WorktreeCreateOutput> {
    with_task_worktree_registry_write_lock(|| {
        create_with_store_unlocked(options, store_dir, destination, pinned_start)
    })
}

fn create_with_store_unlocked(
    options: WorktreeCreateOptions,
    store_dir: &Path,
    destination: Option<&Path>,
    pinned_start: Option<&str>,
) -> Result<WorktreeCreateOutput> {
    let target = resolve_create_target(&options.component_id, options.source_path.as_deref())?;
    let source_checkout = source_checkout_for_worktree(&target)?;
    let git_transport = git::git_transport_env_for_command(
        &source_checkout,
        &["fetch", "origin"],
        &target.component.github,
    );
    let hydration_transport = git::git_transport_env_for_command(
        &source_checkout,
        &["worktree", "add"],
        &target.component.github,
    );

    let parent = source_checkout.parent().ok_or_else(|| {
        Error::internal_unexpected(format!(
            "source checkout has no parent: {}",
            source_checkout.display()
        ))
    })?;
    let id = format!("{}@{}", target.component_id, branch_slug(&options.branch));
    let worktree_path = destination
        .map(normalize_missing_path)
        .unwrap_or_else(|| parent.join(&id));
    let existing = record_path(store_dir, &id)
        .exists()
        .then(|| read_record(store_dir, &id))
        .transpose()?;
    // A removed record is terminal history, not a claim on the handle (#15838).
    // Creation supersedes it: the handle is allocated afresh below and the new
    // record continues the old lifecycle revision, while the removal itself
    // stays auditable in the reaping audit and this create's reconciliation.
    let (existing, superseded) = match existing {
        Some(record) if record.state == TaskWorktreeState::Removed => (None, Some(record)),
        existing => (existing, None),
    };
    let identity = task_worktree_workspace_identity(&target.component_id, &id)?;
    if let Some(record) = &existing {
        verify_create_record_identity(
            record,
            &target.component_id,
            &source_checkout,
            &worktree_path,
            &options.branch,
            &identity,
        )?;
    }
    let desired_path = normalize_missing_path(&worktree_path);
    let mut registrations = branch_worktree_registrations(&source_checkout, &options.branch)?;
    // A claimant whose path is gone (Git reports it prunable) is stale
    // residue, not an owner: drop exactly that registration and continue
    // (#19787). Live claimants keep refusing.
    //
    // A live claimant that is a finalized (succeeded) task worktree is a
    // completed loop, not an owner: the next Cook of the same branch reclaims
    // it through the guarded finalized-removal path (clean, pushed, no live
    // owner), whatever its path is named. A component rename leaves exactly
    // this behind: the old-id path still holds the rework branch (#20224).
    let mut pruned_stale_claimant = false;
    let mut reclaimed_claimants = Vec::new();
    for registration in registrations
        .iter()
        .filter(|registration| registration.path != desired_path)
    {
        match branch_claimant(store_dir, &options.branch, registration)? {
            BranchClaimant::Stale => {
                if !remove_exact_stale_worktree_registration(&source_checkout, &registration.path)?
                {
                    return Err(branch_ownership_error(&options.branch, registration));
                }
            }
            BranchClaimant::Finished(record) => {
                let claimant = reclaim_finalized_branch_claimant(
                    store_dir,
                    &options.branch,
                    registration,
                    *record,
                )?;
                reclaimed_claimants.push(claimant);
            }
        }
        pruned_stale_claimant = true;
    }
    if pruned_stale_claimant {
        registrations = branch_worktree_registrations(&source_checkout, &options.branch)?;
        if let Some(registration) = registrations
            .iter()
            .find(|registration| registration.path != desired_path)
        {
            return Err(branch_ownership_error(&options.branch, registration));
        }
    }
    let handoff_base_ref = existing
        .as_ref()
        .map(|record| record.base_ref.as_str())
        .or(options.from.as_deref())
        .unwrap_or("HEAD");
    let handoff_observation = options
        .require_handoff_freshness
        .then(|| prepare_handoff_freshness(&source_checkout, handoff_base_ref, &git_transport))
        .transpose()?;
    // An unrecorded checkout at the path is an orphan: reclaim it when Git
    // proves nothing would be lost, otherwise snapshot its work to a ref and
    // remove it, then create afresh (#20023).
    let orphan = match &existing {
        None if worktree_path.exists() => {
            unrecorded::retire_orphan_at_admission(&source_checkout, &worktree_path)?
        }
        _ => None,
    };
    if worktree_path.exists() {
        let record = existing.ok_or_else(|| {
            Error::validation_invalid_argument(
                "branch",
                format!(
                    "Task worktree path {} exists without a matching active Homeboy record",
                    worktree_path.display()
                ),
                Some(worktree_path.display().to_string()),
                Some(vec![
                    "Inspect the existing checkout and adopt or remove it explicitly.".to_string(),
                ]),
            )
        })?;
        let _registration = registrations
            .iter()
            .find(|registration| registration.path == desired_path)
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "branch",
                    "Task worktree path is not registered for the declared branch",
                    Some(worktree_path.display().to_string()),
                    None,
                )
            })?;
        restore_recorded_branch_if_missing(&source_checkout, &record)?;
        verify_linked_worktree_identity(&source_checkout, &worktree_path, &options.branch)?;
        return Ok(WorktreeCreateOutput {
            reclaimed_claimants,
            orphan: None,
            handoff_freshness: handoff_observation
                .map(|observation| complete_handoff_freshness(&record, observation))
                .transpose()?,
            record,
            reconciliation: None,
        });
    }

    if let Some(record) = existing {
        if let Some(registration) = registrations
            .iter()
            .find(|registration| registration.path == desired_path)
        {
            if !registration.prunable {
                return Err(Error::validation_invalid_argument(
                    "branch",
                    "Task worktree registration is missing its path but is not safely prunable",
                    Some(registration.path.display().to_string()),
                    Some(vec![
                        "Inspect the Git worktree registration before retrying.".to_string(),
                    ]),
                ));
            }
            if !remove_exact_stale_worktree_registration(&source_checkout, &desired_path)? {
                return Err(Error::validation_invalid_argument(
                    "branch",
                    "Git stale task worktree registration changed before exact cleanup",
                    Some(worktree_path.display().to_string()),
                    None,
                ));
            }
        }
        restore_recorded_branch_if_missing(&source_checkout, &record)?;
        let previous = create_evidence(&record, "missing".to_string())?;
        let worktree_owner = ownership::owner_for_path_or_ancestor(parent)?;
        git::run_git_with_env(
            &source_checkout,
            &[
                "worktree",
                "add",
                &worktree_path.to_string_lossy(),
                &options.branch,
            ],
            "git worktree add restore",
            &hydration_transport,
        )?;
        ownership::normalize_created_path(
            &worktree_path,
            worktree_owner,
            true,
            "git worktree add",
        )?;
        pin_worktree_identity(&worktree_path)?;
        let current = create_evidence(&record, "registered".to_string())?;
        return Ok(WorktreeCreateOutput {
            reclaimed_claimants,
            orphan: None,
            handoff_freshness: handoff_observation
                .map(|observation| complete_handoff_freshness(&record, observation))
                .transpose()?,
            record,
            reconciliation: Some(WorktreeCreateReconciliation {
                action: WorktreeCreateAction::Restored,
                previous,
                current,
            }),
        });
    }

    let worktree_owner = ownership::owner_for_path_or_ancestor(parent)?;
    let base_ref = shared_start_point(
        &source_checkout,
        &options.from.unwrap_or_else(|| "HEAD".to_string()),
    )?;
    if branch_exists(&source_checkout, &options.branch)? {
        // The branch already exists locally (e.g. an operator's branch for this
        // task) and, per the ownership check above, is not checked out
        // anywhere else. Adopt it instead of failing `worktree add -b` with
        // "a branch named ... already exists" (#15364). Its history is kept;
        // the recorded base stays the declared start point, which promotion
        // diffs against.
        git::run_git_with_env(
            &source_checkout,
            &[
                "worktree",
                "add",
                &worktree_path.to_string_lossy(),
                &options.branch,
            ],
            "git worktree add existing branch",
            &hydration_transport,
        )?;
    } else {
        let remote_branch = format!("refs/remotes/origin/{}", options.branch);
        let remote_exists = git::run_git(
            &source_checkout,
            &["show-ref", "--verify", "--quiet", &remote_branch],
            "git show-ref remote task branch",
        )
        .is_ok();
        let mut args = vec!["worktree", "add", "-b", &options.branch];
        if remote_exists {
            args.push("--track");
        }
        let path = worktree_path.to_string_lossy();
        args.push(&path);
        args.push(if remote_exists {
            &remote_branch
        } else {
            pinned_start.unwrap_or(&base_ref)
        });
        git::run_git_with_env(
            &source_checkout,
            &args,
            "git worktree add",
            &hydration_transport,
        )?;
    }
    ownership::normalize_created_path(&worktree_path, worktree_owner, true, "git worktree add")?;
    pin_worktree_identity(&worktree_path)?;

    let record = TaskWorktreeRecord {
        id,
        component_id: target.component_id,
        source_checkout: source_checkout.to_string_lossy().to_string(),
        worktree_path: worktree_path.to_string_lossy().to_string(),
        branch: options.branch,
        base_ref,
        workspace_identity: Some(identity),
        task_url: options.task_url,
        run_id: options.run_id.clone(),
        cleanup_policy: options
            .cleanup_policy
            .unwrap_or_else(|| CleanupPolicy::default_for_run(options.run_id.as_deref())),
        terminal_disposition: None,
        branch_cleanup_intent: BranchCleanupIntent::DeleteWhenMerged,
        created_at: chrono::Utc::now().to_rfc3339(),
        state: TaskWorktreeState::Active,
        // Superseding keeps the revision monotonic so a fence captured against
        // the removed record can never match its successor.
        lifecycle_revision: superseded
            .as_ref()
            .map_or(0, |previous| previous.lifecycle_revision.saturating_add(1)),
        terminal_workspace_authority: None,
    };
    let reconciliation = superseded
        .map(|previous| -> Result<WorktreeCreateReconciliation> {
            Ok(WorktreeCreateReconciliation {
                action: WorktreeCreateAction::Superseded,
                previous: create_evidence(&previous, "removed".to_string())?,
                current: create_evidence(&record, "registered".to_string())?,
            })
        })
        .transpose()?;
    write_record_unlocked(store_dir, &record)?;
    Ok(WorktreeCreateOutput {
        reclaimed_claimants,
        orphan,
        handoff_freshness: handoff_observation
            .map(|observation| complete_handoff_freshness(&record, observation))
            .transpose()?,
        record,
        reconciliation,
    })
}

#[derive(Debug)]
struct PendingHandoffFreshness {
    resolved_base_ref: String,
    resolved_base_sha: String,
    remote_default_ref: String,
    remote_default_sha: String,
}

fn restore_recorded_branch_if_missing(source: &Path, record: &TaskWorktreeRecord) -> Result<()> {
    if branch_exists(source, &record.branch)? {
        return Ok(());
    }
    // Restore the recorded identity, never a caller's newer --from. A
    // surviving remote PR head is authoritative over the original base.
    let remote = format!("refs/remotes/origin/{}", record.branch);
    let start = if git::output_optional(
        source,
        &["rev-parse", "--verify", &format!("{remote}^{{commit}}")],
    )
    .is_some()
    {
        remote
    } else {
        shared_start_point(source, &record.base_ref)?
    };
    git::run_git(
        source,
        &["branch", &record.branch, &start],
        "recreate missing recorded task branch",
    )?;
    Ok(())
}

fn prepare_handoff_freshness(
    source: &Path,
    base_ref: &str,
    git_transport: &[(String, String)],
) -> Result<PendingHandoffFreshness> {
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
    super::convergence::retry_fetch(|| {
        git::fetch_remote_tracking_refs_until(
            source,
            &["fetch", "origin"],
            "git fetch origin for worktree handoff",
            git_transport,
            std::time::Instant::now() + TIMEOUT,
        )
    })?;
    let advertised = git::run_git_with_env_timeout(
        source,
        &["ls-remote", "--symref", "origin", "HEAD"],
        "git ls-remote origin HEAD for worktree handoff",
        git_transport,
        TIMEOUT,
    )?;
    let remote_head = advertised.lines().find_map(|line| {
        line.strip_prefix("ref: refs/heads/")
            .and_then(|value| value.strip_suffix("\tHEAD"))
    });
    let advertised_sha = advertised.lines().find_map(|line| {
        let (sha, name) = line.split_once('\t')?;
        (name == "HEAD"
            && (40..=64).contains(&sha.len())
            && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| sha.to_ascii_lowercase())
    });
    let (remote_head, advertised_sha) = remote_head.zip(advertised_sha).ok_or_else(|| {
        Error::validation_invalid_argument(
            "handoff_freshness",
            "Remote origin did not advertise an unambiguous default branch and commit",
            None,
            Some(vec![
                "Configure origin/HEAD or provide a reachable remote.".to_string()
            ]),
        )
    })?;
    let remote_default_ref = format!("refs/remotes/origin/{remote_head}");
    let remote_default_sha = git::run_git_with_env_timeout(
        source,
        &[
            "rev-parse",
            "--verify",
            &format!("{remote_default_ref}^{{commit}}"),
        ],
        "resolve fetched remote default for worktree handoff",
        &[],
        TIMEOUT,
    )?
    .trim()
    .to_ascii_lowercase();
    if remote_default_sha != advertised_sha {
        return Err(Error::validation_invalid_argument(
            "handoff_freshness",
            "Remote default changed during worktree handoff verification",
            Some(remote_default_ref),
            Some(vec!["Retry to verify one remote advertisement.".to_string()]),
        ));
    }
    let resolved_base_sha = git::run_git_with_env_timeout(
        source,
        &["rev-parse", "--verify", &format!("{base_ref}^{{commit}}")],
        "resolve worktree handoff base",
        &[],
        TIMEOUT,
    )?
    .trim()
    .to_ascii_lowercase();
    Ok(PendingHandoffFreshness {
        resolved_base_ref: base_ref.to_string(),
        resolved_base_sha,
        remote_default_ref,
        remote_default_sha,
    })
}

fn complete_handoff_freshness(
    record: &TaskWorktreeRecord,
    observation: PendingHandoffFreshness,
) -> Result<WorktreeHandoffFreshness> {
    let worktree_sha = git::run_git(
        Path::new(&record.worktree_path),
        &["rev-parse", "--verify", "HEAD^{commit}"],
        "resolve worktree handoff HEAD",
    )?
    .trim()
    .to_ascii_lowercase();
    Ok(WorktreeHandoffFreshness {
        status: "verified".to_string(),
        proof: WorktreeHandoffFreshnessProof {
            schema: "homeboy/worktree-handoff-freshness/v1".to_string(),
            proof_id: uuid::Uuid::new_v4().to_string(),
            handle: record.id.clone(),
            worktree_sha,
            resolved_base_ref: observation.resolved_base_ref,
            resolved_base_sha: observation.resolved_base_sha,
            remote_default_ref: observation.remote_default_ref,
            remote_default_sha: observation.remote_default_sha.clone(),
            remote_default_advertised_sha: observation.remote_default_sha,
            verified_at: chrono::Utc::now().to_rfc3339(),
        },
    })
}

#[derive(Debug)]
struct BranchWorktreeRegistration {
    path: PathBuf,
    prunable: bool,
    status: String,
}

fn branch_worktree_registrations(
    source: &Path,
    branch: &str,
) -> Result<Vec<BranchWorktreeRegistration>> {
    let output = git::run_git(
        source,
        &["worktree", "list", "--porcelain"],
        "git worktree list",
    )?;
    let mut registrations = Vec::new();
    for block in output.split("\n\n") {
        let mut path = None;
        let mut registered_branch = None;
        let mut prunable = false;
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("worktree ") {
                path = Some(normalize_missing_path(Path::new(value)));
            } else if let Some(value) = line.strip_prefix("branch refs/heads/") {
                registered_branch = Some(value);
            } else if line.starts_with("prunable") {
                prunable = true;
            }
        }
        if registered_branch == Some(branch) {
            if let Some(path) = path {
                registrations.push(BranchWorktreeRegistration {
                    path,
                    prunable,
                    status: if prunable { "prunable" } else { "registered" }.to_string(),
                });
            }
        }
    }
    Ok(registrations)
}

/// A live worktree of the repository at `worktree`, other than `worktree`
/// itself, that has `branch` checked out. Moving that branch's ref would
/// rewrite the other checkout's HEAD under its index and files (#20291).
pub fn branch_checked_out_elsewhere(worktree: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let toplevel = git::run_git(
        worktree,
        &["rev-parse", "--show-toplevel"],
        "git rev-parse --show-toplevel",
    )?;
    let own = normalize_missing_path(Path::new(toplevel.trim()));
    Ok(branch_worktree_registrations(worktree, branch)?
        .into_iter()
        .find(|registration| !registration.prunable && registration.path != own)
        .map(|registration| registration.path))
}

/// Resolve the start point a task worktree should branch from.
///
/// A declared base names the shared branch the work targets, but a local branch
/// of that name is only one contributor's copy of it. A primary checkout that is
/// behind, ahead, or mid-merge would otherwise seed every task worktree with
/// that drift, and the work would be diverged from its own declared base before
/// any of it ran.
///
/// When the declared base is a local branch tracking a remote, the
/// remote-tracking ref is the shared base and is used instead. A branch that
/// exists only as `origin/<branch>` resolves to that ref explicitly rather than
/// through git's version-dependent remote guessing. Anything else — a commit, a
/// tag, an explicit `origin/...` ref, or an untracked local branch — is already
/// an exact start point and is preserved.
fn shared_start_point(source: &Path, declared: &str) -> Result<String> {
    if !branch_exists(source, declared)? {
        let resolves = |reference: &str| {
            git::run_git(
                source,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{reference}^{{commit}}"),
                ],
                "git resolve task worktree base",
            )
            .is_ok()
        };
        let remote = format!("refs/remotes/origin/{declared}");
        return Ok(if !resolves(declared) && resolves(&remote) {
            format!("origin/{declared}")
        } else {
            declared.to_string()
        });
    }
    let upstream = git::run_git(
        source,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            &format!("{declared}@{{upstream}}"),
        ],
        "git resolve task worktree base upstream",
    );
    let Ok(upstream) = upstream else {
        return Ok(declared.to_string());
    };
    let upstream = upstream.trim();
    if upstream.is_empty() {
        return Ok(declared.to_string());
    }
    Ok(upstream.to_string())
}

fn branch_exists(source: &Path, branch: &str) -> Result<bool> {
    Ok(git::run_git(
        source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
        "git show-ref task branch",
    )
    .is_ok())
}

pub fn verify_linked_worktree_root(worktree: &Path) -> Result<PathBuf> {
    verify_linked_worktree_root_until(worktree, None)
}

pub(super) fn verify_linked_worktree_root_until(
    worktree: &Path,
    deadline: Option<std::time::Instant>,
) -> Result<PathBuf> {
    let worktree = worktree
        .canonicalize()
        .map_err(|_| linked_worktree_identity_error(worktree, "worktree root is unavailable"))?;
    let root = run_inventory_git_until(
        &worktree,
        &["rev-parse", "--show-toplevel"],
        "git worktree root",
        deadline,
    )?;
    let root = Path::new(root.trim()).canonicalize().map_err(|_| {
        linked_worktree_identity_error(&worktree, "Git did not resolve a canonical worktree root")
    })?;
    if root != worktree {
        return Err(linked_worktree_identity_error(
            &worktree,
            "path is not the Git worktree root",
        ));
    }
    let git_dir = run_inventory_git_until(
        &worktree,
        &["rev-parse", "--absolute-git-dir"],
        "git worktree directory",
        deadline,
    )?;
    let git_dir = Path::new(git_dir.trim()).canonicalize().map_err(|_| {
        linked_worktree_identity_error(&worktree, "Git worktree directory is unavailable")
    })?;
    let common_dir = git::git_common_dir(&worktree, deadline)?;
    let registrations = common_dir.join("worktrees");
    if git_dir == common_dir || git_dir.parent() != Some(registrations.as_path()) {
        return Err(linked_worktree_identity_error(
            &worktree,
            "Git metadata is not a registered linked-worktree directory",
        ));
    }
    let pointer = fs::read_to_string(worktree.join(".git")).map_err(|_| {
        linked_worktree_identity_error(&worktree, "worktree .git pointer is unavailable")
    })?;
    let registration = pointer
        .trim()
        .strip_prefix("gitdir:")
        .map(str::trim)
        .and_then(|pointer| resolve_gitdir_pointer(&worktree, pointer))
        .ok_or_else(|| {
            linked_worktree_identity_error(
                &worktree,
                "worktree .git is not a linked-worktree pointer",
            )
        })?;
    if registration.parent() != Some(registrations.as_path())
        || !registration.is_dir()
        || fs::read_to_string(registration.join("gitdir"))
            .ok()
            .is_none_or(|pointer| {
                resolve_gitdir_pointer(&registration, pointer.trim())
                    != worktree.join(".git").canonicalize().ok()
            })
    {
        return Err(linked_worktree_identity_error(
            &worktree,
            "linked-worktree registration does not point back to the declared path",
        ));
    }
    Ok(worktree)
}

fn verify_linked_worktree_identity(source: &Path, worktree: &Path, branch: &str) -> Result<()> {
    let worktree = verify_linked_worktree_root(worktree)?;
    if git::git_common_dir(source, None)? != git::git_common_dir(&worktree, None)? {
        return Err(linked_worktree_identity_error(
            &worktree,
            "linked-worktree registration belongs to a different repository",
        ));
    }
    let current_branch = git::run_git(&worktree, &["branch", "--show-current"], "git branch")?;
    let head = git::run_git(&worktree, &["rev-parse", "HEAD"], "git rev-parse HEAD")?;
    let branch_head = git::run_git(
        source,
        &["rev-parse", &format!("refs/heads/{branch}")],
        "git rev-parse branch",
    )?;
    if current_branch.trim() != branch || head.trim() != branch_head.trim() {
        return Err(linked_worktree_identity_error(
            &worktree,
            "linked-worktree branch or HEAD does not match the declared branch",
        ));
    }
    Ok(())
}

pub(super) fn resolve_active_task_for_provider_admission_with_store(
    id: &str,
    store_dir: &Path,
) -> Result<TaskWorktreeRecord> {
    with_task_worktree_registry_read_lock(|| {
        let record = read_record(store_dir, id)?;
        if !record.state.holds_checkout() {
            return Err(Error::validation_invalid_argument(
                "to_worktree",
                format!("native worktree `{id}` is no longer active"),
                Some(id.to_string()),
                None,
            ));
        }

        let source = resolved_source_checkout(&record)?;
        let raw_worktree = Path::new(&record.worktree_path);
        let worktree = match raw_worktree.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                normalize_missing_path(raw_worktree)
            }
            Err(error) => {
                return Err(Error::internal_io(
                    error.to_string(),
                    Some(record.worktree_path.clone()),
                ));
            }
        };
        let worktree_missing = !raw_worktree.exists();
        let parent = source.parent().ok_or_else(|| {
            Error::internal_unexpected(format!(
                "source checkout has no parent: {}",
                source.display()
            ))
        })?;
        let primary_checkout = source == worktree;
        let path_contained = worktree.starts_with(parent) && worktree != source;
        let mut reasons = Vec::new();
        if worktree_missing {
            reasons.push("worktree directory is missing".to_string());
        }
        // Dirt that is exactly a preserved Homeboy candidate is accounted for:
        // the tree stays reachable from its candidate ref, so discarding the
        // staging loses nothing (#19532). Any other dirt blocks reuse.
        let dirty = !worktree_missing && is_dirty_until(&worktree, None)?;
        let preserved_candidate_staging = dirty && staging_is_preserved_candidate(&worktree)?;
        if dirty && !preserved_candidate_staging {
            reasons.push("dirty worktree".to_string());
        }
        if primary_checkout {
            reasons.push("refuses to use primary checkout as a task worktree".to_string());
        }
        if !path_contained {
            reasons.push("worktree path is outside the component checkout parent".to_string());
        }
        if !reasons.is_empty() {
            let dirty_hint = reasons.iter().any(|reason| reason == "dirty worktree");
            let error = Error::validation_invalid_argument(
                "to_worktree",
                format!("native worktree `{id}` is not safe for reuse"),
                Some(id.to_string()),
                Some(reasons),
            );
            return Err(if dirty_hint {
                error.with_hint(format!(
                    "The changes in {} are not a preserved Homeboy candidate. Inspect them with `git -C {} status`, then commit or discard them before retrying.",
                    worktree.display(),
                    shell_arg(&worktree.display().to_string())
                ))
            } else {
                error
            });
        }

        verify_linked_worktree_identity(&source, &worktree, &record.branch)?;
        if preserved_candidate_staging {
            git::run_git(&worktree, &["reset", "--hard", "HEAD"], "git reset")?;
        }
        Ok(record)
    })
}

/// Whether the worktree's only changes are a staged tree that a
/// `refs/homeboy/candidates/*` commit already preserves: no unstaged edits,
/// no untracked files, and the index tree matches a recorded candidate tree.
fn staging_is_preserved_candidate(worktree: &Path) -> Result<bool> {
    let unstaged = git::run_git(worktree, &["diff", "--name-only"], "git diff")?;
    let untracked = git::run_git(
        worktree,
        &["ls-files", "--others", "--exclude-standard"],
        "git ls-files",
    )?;
    if !unstaged.trim().is_empty() || !untracked.trim().is_empty() {
        return Ok(false);
    }
    // An index with unmerged entries has no tree, so it cannot be preserved.
    let Ok(staged_tree) = git::run_git(worktree, &["write-tree"], "git write-tree") else {
        return Ok(false);
    };
    let candidate_trees = git::run_git(
        worktree,
        &[
            "for-each-ref",
            "--format=%(tree)",
            "refs/homeboy/candidates/",
        ],
        "git for-each-ref",
    )?;
    Ok(candidate_trees
        .lines()
        .any(|tree| tree.trim() == staged_tree.trim()))
}

fn resolve_gitdir_pointer(base: &Path, pointer: &str) -> Option<PathBuf> {
    let pointer = resolve_gitdir_pointer_path(base, pointer);
    pointer.canonicalize().ok()
}

fn resolve_gitdir_pointer_path(base: &Path, pointer: &str) -> PathBuf {
    let pointer = PathBuf::from(pointer);
    let pointer = if pointer.is_absolute() {
        pointer
    } else {
        base.join(pointer)
    };
    let mut normalized = PathBuf::new();
    for component in pointer.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn remove_exact_stale_worktree_registration(source: &Path, worktree: &Path) -> Result<bool> {
    if worktree.exists() {
        return Ok(false);
    }
    let expected_gitdir = resolve_gitdir_pointer_path(worktree, ".git");
    let registrations = git::git_common_dir(source, None)?.join("worktrees");
    let entries = fs::read_dir(&registrations).map_err(|error| {
        Error::internal_io(error.to_string(), Some(registrations.display().to_string()))
    })?;
    for entry in entries {
        let directory = entry
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(registrations.display().to_string()))
            })?
            .path();
        let matches = fs::read_to_string(directory.join("gitdir"))
            .ok()
            .is_some_and(|pointer| {
                resolve_gitdir_pointer_path(&directory, pointer.trim()) == expected_gitdir
            });
        if !matches {
            continue;
        }
        if directory.join("locked").exists()
            || worktree.exists()
            || fs::read_to_string(directory.join("gitdir"))
                .ok()
                .is_none_or(|pointer| {
                    resolve_gitdir_pointer_path(&directory, pointer.trim()) != expected_gitdir
                })
        {
            return Ok(false);
        }
        fs::remove_dir_all(&directory).map_err(|error| {
            Error::internal_io(error.to_string(), Some(directory.display().to_string()))
        })?;
        return Ok(true);
    }
    Ok(false)
}

fn linked_worktree_identity_error(worktree: &Path, reason: &str) -> Error {
    Error::validation_invalid_argument(
        "branch",
        "Existing task worktree does not prove linked-worktree identity",
        Some(worktree.display().to_string()),
        Some(vec![reason.to_string()]),
    )
}

pub(super) fn verify_create_record_identity(
    record: &TaskWorktreeRecord,
    component_id: &str,
    source_checkout: &Path,
    worktree_path: &Path,
    branch: &str,
    workspace_identity: &WorkspaceIdentity,
) -> Result<()> {
    let expected_path = normalize_missing_path(worktree_path);
    let record_path = normalize_missing_path(Path::new(&record.worktree_path));
    let record_source = Path::new(&record.source_checkout).canonicalize().ok();
    debug_assert!(record.state.holds_checkout());
    if record.component_id != component_id
        || record.branch != branch
        || record_path != expected_path
        || record_source.as_deref() != Some(source_checkout)
        || record.effective_workspace_identity()? != *workspace_identity
    {
        let error = Error::validation_invalid_argument(
            "branch",
            "Existing task-worktree record does not prove the declared worktree identity",
            Some(record.id.clone()),
            Some(vec!["Record component, source checkout, contained path, branch, and workspace identity must match exactly.".to_string()]),
        );
        return Err(with_orphan_record_hint(error, record));
    }
    Ok(())
}

/// A Git worktree, other than the one creation would use, that holds a
/// branch and does not refuse creation.
enum BranchClaimant {
    /// Its path is gone and Git reports it prunable: stale residue (#19787).
    Stale,
    /// A finished task worktree: its lifecycle owner recorded a terminal
    /// disposition and no live lease or claim still owns the workspace.
    Finished(Box<TaskWorktreeRecord>),
}

/// Judge one worktree holding `branch` at a path other than the one creation
/// would use. Anything that is neither stale nor finished refuses creation:
/// an unrecorded checkout, a record whose owner has not recorded a terminal
/// disposition, or a live owner. Creation and its read-only plan both ask
/// this, so a preview refuses exactly the claimants creation refuses.
fn branch_claimant(
    store_dir: &Path,
    branch: &str,
    registration: &BranchWorktreeRegistration,
) -> Result<BranchClaimant> {
    if registration.prunable && !registration.path.exists() {
        return Ok(BranchClaimant::Stale);
    }
    let refusal = |reason: String| claimant_refusal(branch, registration, Some(reason));
    let (records, _) = scan_registry(store_dir)?;
    let Some(record) = records.into_iter().find(|record| {
        record.branch == branch
            && normalize_missing_path(Path::new(&record.worktree_path)) == registration.path
    }) else {
        return Err(refusal("claimant has no task-worktree record".to_string()));
    };
    let claims = workspace_claim_store_for_worktrees(store_dir)?;
    if record.terminal_disposition.is_none() || registry_active(&record, &claims) {
        return Err(refusal(format!(
            "claimant task worktree '{}' is still owned: no terminal disposition or a live owner",
            record.id
        )));
    }
    Ok(BranchClaimant::Finished(Box::new(record)))
}

/// Refuse a planned creation of `branch` at `desired_path` when another Git
/// worktree holds the branch and creation would refuse it. Read-only.
pub(super) fn refuse_claimed_branch(
    store_dir: &Path,
    source_checkout: &Path,
    branch: &str,
    desired_path: &Path,
) -> Result<()> {
    let desired_path = normalize_missing_path(desired_path);
    for registration in branch_worktree_registrations(source_checkout, branch)?
        .iter()
        .filter(|registration| registration.path != desired_path)
    {
        branch_claimant(store_dir, branch, registration)?;
    }
    Ok(())
}

/// Remove the finished task worktree holding `branch` at another path, and
/// return its evidence. `branch_claimant` judged it finished.
///
/// A clean, pushed claimant goes through the guarded finalized-removal path.
/// Any other finished claimant holds residue from its terminal attempt (#20217
/// class: staged gate edits, unpushed commits): its work is snapshotted under
/// `refs/homeboy/preserved/` first, exactly like an orphan at admission
/// (#20023), and the snapshot ref is recorded in the evidence.
///
/// A finished claimant still in use (a live cwd or build lock) keeps refusing.
fn reclaim_finalized_branch_claimant(
    store_dir: &Path,
    branch: &str,
    registration: &BranchWorktreeRegistration,
    record: TaskWorktreeRecord,
) -> Result<WorktreeReclaimedClaimant> {
    let refusal = |reason: String| claimant_refusal(branch, registration, Some(reason));
    let remove = |record: &TaskWorktreeRecord, force: bool| {
        remove_with_store_unlocked_until(
            WorktreeRemoveOptions {
                id: record.id.clone(),
                force,
                cleanup_branch: false,
                allow_unmerged_branch: false,
                reason: Some(format!(
                    "declared branch '{branch}' reclaimed by a new task worktree"
                )),
                reaper: Some("worktree create".to_string()),
            },
            store_dir,
            None,
            (!force).then(|| record.clone()),
        )
    };
    let mut evidence = WorktreeReclaimedClaimant {
        claimant: create_evidence(&record, "removed".to_string())?,
        preserved_ref: None,
    };
    if remove(&record, false).is_err() {
        let disposition =
            unrecorded::retire_orphan_at_admission(Path::new(&record.source_checkout), &registration.path)?
                .ok_or_else(|| {
                    refusal(format!(
                        "finished claimant '{}' is in use (live cwd or build lock) or not a linked checkout of this repository",
                        record.id
                    ))
                })?;
        remove(&record, true)?;
        evidence.preserved_ref = disposition.preserved_ref;
    }
    Ok(evidence)
}

fn branch_ownership_error(branch: &str, registration: &BranchWorktreeRegistration) -> Error {
    claimant_refusal(branch, registration, None)
}

fn claimant_refusal(
    branch: &str,
    registration: &BranchWorktreeRegistration,
    reason: Option<String>,
) -> Error {
    let mut tried = vec![
        format!("owner_path={}", registration.path.display()),
        format!("registration={}", registration.status),
    ];
    tried.extend(reason);
    let mut error = Error::validation_invalid_argument(
        "branch",
        "Declared branch is already claimed by another Git worktree path",
        Some(branch.to_string()),
        Some(tried),
    );
    error.details["branch_claim"] = serde_json::json!({
        "branch": branch,
        "owner_path": registration.path,
        "registration": registration.status,
    });
    error
}

fn create_evidence(
    record: &TaskWorktreeRecord,
    git_registration: String,
) -> Result<WorktreeCreateEvidence> {
    Ok(WorktreeCreateEvidence {
        task_worktree_id: record.id.clone(),
        component_id: record.component_id.clone(),
        source_checkout: record.source_checkout.clone(),
        worktree_path: record.worktree_path.clone(),
        branch: record.branch.clone(),
        workspace_identity: record.effective_workspace_identity()?,
        git_registration,
    })
}

pub(super) fn task_worktree_liveness(
    record: &TaskWorktreeRecord,
    live_claim: bool,
) -> crate::reaping::RecordLiveness {
    crate::reaping::RecordLiveness::new(
        Path::new(&record.worktree_path).exists(),
        live_claim || record.state == TaskWorktreeState::Active,
    )
}

/// The one answer to "is this task worktree registry-active?". A record is
/// active until its lifecycle owner records a terminal disposition; after that
/// it stays active only while a live run lease or reconciliation claim still
/// owns the workspace, which also covers a later run reusing a terminal
/// checkout. A record whose identity cannot be verified stays active.
pub(super) fn registry_active(
    record: &TaskWorktreeRecord,
    claims: &crate::workspace_claim::WorkspaceClaimStore,
) -> bool {
    if !record.state.holds_checkout() {
        return false;
    }
    if record.state == TaskWorktreeState::Active && record.terminal_disposition.is_none() {
        return true;
    }
    record
        .effective_workspace_identity()
        .and_then(|workspace| claims.has_live_authority(&workspace, now_ms()))
        .unwrap_or(true)
}

/// Bind `disposition` to a record its owner is done with. Only a successful
/// worktree becomes removable; every other one is preserved.
pub(super) fn record_terminal_disposition(
    record: &mut TaskWorktreeRecord,
    disposition: WorktreeTerminalDisposition,
) -> Result<()> {
    let revision = record.lifecycle_revision.checked_add(1).ok_or_else(|| {
        Error::validation_invalid_argument(
            "lifecycle_revision",
            "task worktree lifecycle revision overflowed during finalization",
            Some(record.id.clone()),
            None,
        )
    })?;
    record.lifecycle_revision = revision;
    record.cleanup_policy = if disposition == WorktreeTerminalDisposition::Succeeded {
        CleanupPolicy::RemoveWhenSafe
    } else {
        CleanupPolicy::PreserveOnFailure
    };
    record.terminal_disposition = Some(disposition.as_str().to_string());
    record.terminal_workspace_authority = None;
    Ok(())
}

/// Move a finished, unowned record out of `active` (#19830). Returns whether
/// the record changed; the caller persists it under the registry write lock.
///
/// A record its owner never finalized takes `run_outcome`, the disposition its
/// ended run recorded (#20267); without one it stays active. A record that
/// already has a disposition keeps it and its lifecycle revision. A settled
/// record whose checkout is gone is residue, which holds nothing.
pub(super) fn settle_terminal_record(
    record: &mut TaskWorktreeRecord,
    run_outcome: Option<WorktreeTerminalDisposition>,
    claims: &crate::workspace_claim::WorkspaceClaimStore,
) -> Result<bool> {
    if record.state != TaskWorktreeState::Active {
        return Ok(false);
    }
    let mut settled = record.clone();
    if let (None, Some(outcome)) = (&settled.terminal_disposition, run_outcome) {
        record_terminal_disposition(&mut settled, outcome)?;
    }
    if registry_active(&settled, claims) {
        return Ok(false);
    }
    settled.state = TaskWorktreeState::Terminal;
    *record = settled;
    Ok(true)
}

/// Settle every active record that finished and that no live run, lease or
/// claim owns, and return the settled records. This is how a record whose
/// owner died, errored out or never finalized leaves `active`.
///
/// Run outcomes are read before the write lock is taken, so a pass with
/// nothing to settle never blocks registry writers.
pub(super) fn settle_terminal_records(
    store_dir: &Path,
    deadline: Option<std::time::SystemTime>,
) -> Result<Vec<TaskWorktreeRecord>> {
    let finished = finished_records(store_dir, deadline)?;
    if finished.is_empty() {
        return Ok(Vec::new());
    }
    with_task_worktree_registry_write_lock_at(store_dir, || {
        let claims = workspace_claim_store_for_worktrees(store_dir)?;
        let mut settled = Vec::new();
        for (observed, outcome) in finished {
            // A record that changed since it was judged waits for the next pass.
            let path = record_path(store_dir, &observed.id);
            let Some(mut record) = read_record_path(&path)
                .ok()
                .filter(|record| *record == observed)
            else {
                continue;
            };
            if settle_terminal_record(&mut record, outcome, &claims)? {
                write_record_unlocked(store_dir, &record)?;
                settled.push(record);
            }
        }
        Ok(settled)
    })
}

/// The records [`settle_terminal_records`] would settle, without writing them.
pub(super) fn plan_terminal_records(store_dir: &Path) -> Result<Vec<TaskWorktreeRecord>> {
    let claims = workspace_claim_store_for_worktrees(store_dir)?;
    let mut planned = Vec::new();
    for (mut record, outcome) in finished_records(store_dir, None)? {
        if settle_terminal_record(&mut record, outcome, &claims)? {
            planned.push(record);
        }
    }
    Ok(planned)
}

/// The registry as it reads once `settled` is written, so a preview judges
/// the same records an apply does.
fn scan_with_settled(
    store_dir: &Path,
    settled: &[TaskWorktreeRecord],
) -> Result<Vec<TaskWorktreeRecord>> {
    let mut records = scan_registry(store_dir)?.0;
    for record in &mut records {
        if let Some(settled) = settled.iter().find(|settled| settled.id == record.id) {
            *record = settled.clone();
        }
    }
    Ok(records)
}

/// Active records that are finalized, or whose run ended with the returned
/// outcome. Outcomes that cannot be read are unknown, so their records are
/// left alone.
fn finished_records(
    store_dir: &Path,
    deadline: Option<std::time::SystemTime>,
) -> Result<Vec<(TaskWorktreeRecord, Option<WorktreeTerminalDisposition>)>> {
    let mut active = scan_registry(store_dir)?.0;
    active.retain(|record| record.state == TaskWorktreeState::Active);
    let run_ids: std::collections::BTreeSet<_> = active
        .iter()
        .filter(|record| record.terminal_disposition.is_none())
        .filter_map(|record| record.run_id.clone())
        .collect();
    let run_ids: Vec<_> = run_ids.into_iter().collect();
    let data_root = store_dir.parent().unwrap_or(store_dir);
    let outcomes =
        crate::observation::runs_service::ended_run_dispositions(data_root, &run_ids, deadline)
            .unwrap_or_else(|error| {
                crate::log_status!(
                    "worktree",
                    "Task worktree run outcomes unavailable: {}",
                    error
                );
                Default::default()
            });
    Ok(active
        .into_iter()
        .filter_map(|record| {
            let outcome = record
                .run_id
                .as_ref()
                .and_then(|run_id| outcomes.get(run_id))
                .copied();
            (record.terminal_disposition.is_some() || outcome.is_some())
                .then_some((record, outcome))
        })
        .collect())
}

/// Paths of the records that are registry-active right now.
pub(super) fn registry_active_paths(store_dir: &Path) -> Result<Vec<String>> {
    let claims = workspace_claim_store_for_worktrees(store_dir)?;
    Ok(list_with_store(store_dir)?
        .worktrees
        .into_iter()
        .filter(|record| registry_active(record, &claims))
        .map(|record| record.worktree_path)
        .collect())
}

fn delete_record_unlocked(store_dir: &Path, id: &str) -> Result<()> {
    let path = record_path(store_dir, id);
    fs::remove_file(&path)
        .map_err(|error| Error::internal_io(error.to_string(), Some(path.display().to_string())))
}

pub(super) fn retire_residue_with_store(store_dir: &Path) -> Result<Vec<String>> {
    with_task_worktree_registry_write_lock(|| retire_residue_unlocked(store_dir))
}

pub(super) fn retire_residue_unlocked(store_dir: &Path) -> Result<Vec<String>> {
    if !store_dir.exists() {
        return Ok(Vec::new());
    }
    let mut retired = Vec::new();
    for record in scan_registry(store_dir)?.0 {
        let live_claim = !live_workspace_owners(&record, store_dir)?.is_empty();
        if !task_worktree_liveness(&record, live_claim).residue() {
            continue;
        }
        delete_record_unlocked(store_dir, &record.id)?;
        retired.push(record.id);
    }
    Ok(retired)
}

pub(super) fn scan_registry(
    store_dir: &Path,
) -> Result<(Vec<TaskWorktreeRecord>, Vec<WorktreeListDiagnostic>)> {
    let mut worktrees = Vec::new();
    let mut diagnostics = Vec::new();
    if !store_dir.exists() {
        return Ok((worktrees, diagnostics));
    }
    let mut entries: Vec<_> = fs::read_dir(store_dir)
        .map_err(|err| Error::internal_io(err.to_string(), Some(store_dir.display().to_string())))?
        .collect::<std::result::Result<_, _>>()
        .map_err(|err| {
            Error::internal_io(err.to_string(), Some(store_dir.display().to_string()))
        })?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        match read_record_path(&entry.path()) {
            Ok(record) => worktrees.push(record),
            Err(error) => diagnostics.push(WorktreeListDiagnostic::from_error(
                error,
                None,
                Some(entry.path().display().to_string()),
            )),
        }
    }
    worktrees.sort_by(|a, b| a.id.cmp(&b.id));
    Ok((worktrees, diagnostics))
}

pub(super) fn list_with_store(store_dir: &Path) -> Result<WorktreeListOutput> {
    let (worktrees, diagnostics) = scan_registry(store_dir)?;
    Ok(WorktreeListOutput {
        worktrees: crate::reaping::live_only(worktrees, |record| {
            task_worktree_liveness(record, false)
        }),
        cursor: None,
        next_cursor: None,
        next_command: None,
        limit: usize::MAX,
        truncated: false,
        diagnostics,
    })
}

pub(super) fn list_page_with_store(
    store_dir: &Path,
    options: WorktreeListOptions,
) -> Result<WorktreeListOutput> {
    let limit = options.limit.clamp(1, 500);
    // Decoded input is compared only to names discovered from the directory;
    // it never forms a filesystem path.
    let boundary = options
        .cursor
        .as_deref()
        .map(decode_worktree_list_cursor)
        .transpose()?;
    let mut entries = if store_dir.exists() {
        fs::read_dir(store_dir)
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(store_dir.display().to_string()))
            })?
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    entries.sort_by_key(|entry| entry.file_name());
    let start = boundary.as_ref().map_or(0, |boundary| {
        entries.partition_point(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .trim_end_matches(".json")
                <= boundary.as_str()
        })
    });
    let mut worktrees = Vec::new();
    let mut diagnostics = Vec::new();
    let mut last_manifest = None;
    let mut truncated = false;
    for entry in entries.into_iter().skip(start) {
        let manifest_name = entry
            .file_name()
            .to_string_lossy()
            .trim_end_matches(".json")
            .to_string();
        match read_record_path(&entry.path()) {
            Ok(record) if task_worktree_liveness(&record, false).residue() => continue,
            Ok(record) => {
                if worktrees.len() + diagnostics.len() == limit {
                    truncated = true;
                    break;
                }
                worktrees.push(record);
            }
            Err(error) => {
                if worktrees.len() + diagnostics.len() == limit {
                    truncated = true;
                    break;
                }
                diagnostics.push(WorktreeListDiagnostic::from_error(
                    error,
                    Some(manifest_name.clone()),
                    Some(entry.path().display().to_string()),
                ));
            }
        }
        last_manifest = Some(manifest_name);
    }
    let next_cursor = truncated
        .then_some(last_manifest)
        .flatten()
        .map(encode_worktree_list_cursor);
    let next_command = next_cursor
        .as_ref()
        .map(|cursor| format!("homeboy worktree list --limit {limit} --cursor {cursor}"));
    Ok(WorktreeListOutput {
        worktrees,
        cursor: options.cursor,
        next_cursor,
        next_command,
        limit,
        truncated,
        diagnostics,
    })
}

pub(super) fn inventory_with_store_and_authority(
    options: WorktreeInventoryOptions,
    store_dir: &Path,
    adopted_store_dir: &Path,
    authority: &dyn WorktreeReconciliationAuthority,
) -> Result<WorktreeInventoryOutput> {
    const APPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);
    let limit = options.limit.max(1);
    let apply = options.apply;
    let apply_deadline = apply.then(|| {
        options
            .apply_deadline
            .unwrap_or_else(|| std::time::Instant::now() + APPLY_TIMEOUT)
    });
    if apply {
        retire_residue_with_store(store_dir)?;
    }
    let mut manifest_paths = if store_dir.exists() {
        fs::read_dir(store_dir)
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(store_dir.display().to_string()))
            })?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    manifest_paths.sort();
    let mut live_paths = Vec::new();
    for path in manifest_paths {
        match read_record_path(&path) {
            Ok(record) if task_worktree_liveness(&record, false).residue() => {}
            _ => live_paths.push(path),
        }
    }
    let total = live_paths.len();
    let manifest_paths = live_paths;
    let start = options.cursor.as_ref().map_or(0, |cursor| {
        let cursor = paths::sanitize_path_segment(cursor);
        manifest_paths.partition_point(|path| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|id| id <= cursor.as_str())
        })
    });
    // Probe one extra physical manifest. The boundary is the filename, not a
    // decoded record ID, so deletion or corruption of returned rows is safe.
    let page_paths = manifest_paths
        .into_iter()
        .skip(start)
        .take(limit + 1)
        .collect::<Vec<_>>();
    let has_more = page_paths.len() > limit;
    let page_paths = page_paths.into_iter().take(limit).collect::<Vec<_>>();
    let mut diagnostics = Vec::new();
    let records_page = page_paths
        .iter()
        .filter_map(|path| match read_record_path(path) {
            Ok(record) => Some(record),
            Err(error) => {
                diagnostics.push(WorktreeListDiagnostic::from_error(
                    error,
                    path.file_stem()
                        .and_then(|stem| stem.to_str())
                        .map(str::to_string),
                    Some(path.display().to_string()),
                ));
                None
            }
        })
        .collect::<Vec<_>>();
    let mut next_cursor = has_more.then(|| {
        page_paths
            .last()
            .and_then(|path| path.file_stem())
            .and_then(|stem| stem.to_str())
            .expect("JSON manifest names are valid cursor boundaries")
            .to_string()
    });
    let mut truncated = next_cursor.is_some();
    let mut records = Vec::new();
    let mut apply_continuation = None;

    for mut record in records_page {
        if apply_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            let cursor = records
                .last()
                .map(|item: &WorktreeInventoryRecord| item.record.id.clone())
                .or_else(|| options.cursor.clone());
            apply_continuation = Some(inventory_apply_continuation(limit, cursor.as_deref()));
            next_cursor = cursor;
            truncated = true;
            break;
        }
        let mut path_exists = Path::new(&record.worktree_path).exists();
        let mut missing_active = if record.state == TaskWorktreeState::Active && !path_exists {
            Some(missing_active_worktree(&record, apply_deadline, authority))
        } else {
            None
        };
        if apply_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            let cursor = records
                .last()
                .map(|item: &WorktreeInventoryRecord| item.record.id.clone())
                .or_else(|| options.cursor.clone());
            apply_continuation = Some(inventory_apply_continuation(limit, cursor.as_deref()));
            next_cursor = cursor;
            truncated = true;
            break;
        }
        let reconciliation = if apply
            && missing_active.as_ref().is_some_and(|missing| {
                missing.reason == MissingActiveWorktreeReason::RequiresAuthoritativeLiveness
            }) {
            let deadline = apply_deadline.expect("apply has an authority deadline");
            if std::time::Instant::now() >= deadline {
                let cursor = records
                    .last()
                    .map(|item: &WorktreeInventoryRecord| item.record.id.clone())
                    .or_else(|| options.cursor.clone());
                apply_continuation = Some(inventory_apply_continuation(limit, cursor.as_deref()));
                next_cursor = cursor;
                truncated = true;
                break;
            }
            let authority_snapshot = authority.acquire(&record, deadline)?;
            if std::time::Instant::now() >= deadline {
                if let WorktreeLivenessAuthority::Terminal { claim, .. } = &authority_snapshot {
                    let _ = release_claim(authority, claim);
                }
                let cursor = records
                    .last()
                    .map(|item: &WorktreeInventoryRecord| item.record.id.clone())
                    .or_else(|| options.cursor.clone());
                apply_continuation = Some(inventory_apply_continuation(limit, cursor.as_deref()));
                next_cursor = cursor;
                truncated = true;
                break;
            }
            if let WorktreeLivenessAuthority::Terminal { claim, .. } = &authority_snapshot {
                let validation = claim
                    .verify_shape(chrono::Utc::now().timestamp_millis().max(0) as u64)
                    .and_then(|_| authority.validate(&record, claim, deadline));
                let valid = match validation {
                    Ok(valid) => valid,
                    Err(error) => {
                        // A validation transport failure still owns a fence.
                        // Release it before returning a typed, non-mutating refusal.
                        let release = release_claim(authority, claim);
                        records.push(WorktreeInventoryRecord {
                            record,
                            path_exists,
                            missing_active,
                            reconciliation: Some(WorktreeReconciliationResult {
                                action: WorktreeReconciliationAction::Refused,
                                provenance: "workspace reconciliation claim validation".to_string(),
                                reason: Some(error.message),
                            }),
                        });
                        if release.is_err() && std::time::Instant::now() >= deadline {
                            let cursor = records.last().map(|item| item.record.id.clone());
                            apply_continuation =
                                Some(inventory_apply_continuation(limit, cursor.as_deref()));
                            next_cursor = cursor;
                            truncated = true;
                            break;
                        }
                        continue;
                    }
                };
                if !valid {
                    let release = release_claim(authority, claim);
                    records.push(WorktreeInventoryRecord {
                        record,
                        path_exists,
                        missing_active,
                        reconciliation: Some(WorktreeReconciliationResult {
                            action: WorktreeReconciliationAction::Refused,
                            provenance: "workspace reconciliation claim validation".to_string(),
                            reason: Some("workspace owner rejected, expired, or does not support the reconciliation claim".to_string()),
                        }),
                    });
                    if release.is_err() && std::time::Instant::now() >= deadline {
                        let cursor = records.last().map(|item| item.record.id.clone());
                        apply_continuation =
                            Some(inventory_apply_continuation(limit, cursor.as_deref()));
                        next_cursor = cursor;
                        truncated = true;
                        break;
                    }
                    continue;
                }
            }
            if std::time::Instant::now() >= deadline {
                if let WorktreeLivenessAuthority::Terminal { claim, .. } = &authority_snapshot {
                    let _ = release_claim(authority, claim);
                }
                let cursor = records
                    .last()
                    .map(|item: &WorktreeInventoryRecord| item.record.id.clone())
                    .or_else(|| options.cursor.clone());
                apply_continuation = Some(inventory_apply_continuation(limit, cursor.as_deref()));
                next_cursor = cursor;
                truncated = true;
                break;
            }
            let reconciliation = reconcile_missing_record_with_store(
                store_dir,
                &record,
                &authority_snapshot,
                authority,
                deadline,
            );
            let release = match &authority_snapshot {
                WorktreeLivenessAuthority::Terminal { claim, .. } => {
                    release_claim(authority, claim)
                }
                _ => Ok(()),
            };
            // Reconciliation may have committed a state transition, so a
            // failed release is never safe to hide from the caller.
            let (reread, reread_path_exists, result) = reconciliation?;
            release?;
            record = reread;
            path_exists = reread_path_exists;
            missing_active = (record.state == TaskWorktreeState::Active && !path_exists)
                .then(|| missing_active_worktree(&record, apply_deadline, authority));
            Some(result)
        } else {
            None
        };
        records.push(WorktreeInventoryRecord {
            record,
            path_exists,
            missing_active,
            reconciliation,
        });
    }

    // Cross-tab reflects returned post-apply records rather than their
    // pre-apply snapshots.
    let cross_tab = records
        .iter()
        .fold(WorktreeInventoryCrossTab::default(), |mut tab, item| {
            match (&item.record.state, item.path_exists) {
                (TaskWorktreeState::Active, true) => tab.active_path_present += 1,
                (TaskWorktreeState::Active, false) => tab.active_path_missing += 1,
                (TaskWorktreeState::Terminal, true) => tab.terminal_path_present += 1,
                (TaskWorktreeState::Terminal, false) => tab.terminal_path_missing += 1,
                (TaskWorktreeState::Removed, true) => tab.removed_path_present += 1,
                (TaskWorktreeState::Removed, false) => tab.removed_path_missing += 1,
            }
            tab
        });
    let adopted = list_adopted_with_store(adopted_store_dir)?;
    let adopted_total = adopted.len();
    let mut adopted = adopted.into_iter().filter(|record| {
        options
            .adopted_cursor
            .as_ref()
            .is_none_or(|cursor| record.handle.as_str() > cursor.as_str())
    });
    let adopted_records: Vec<_> = adopted
        .by_ref()
        .take(limit)
        .map(|record| AdoptedWorkspaceInventoryRecord {
            path_exists: Path::new(&record.path).exists(),
            continuation: format!(
                "Restore or re-adopt workspace handle `{}` before use.",
                record.handle
            ),
            reason: MissingActiveWorktreeReason::AdoptedWorkspace,
            record,
        })
        .collect();
    let adopted_next_cursor = adopted.next().map(|_| {
        adopted_records
            .last()
            .expect("a page with a following record is non-empty")
            .record
            .handle
            .clone()
    });
    let adopted_truncated = adopted_next_cursor.is_some();

    Ok(WorktreeInventoryOutput {
        schema: "homeboy/worktree-inventory/v1",
        authorization: if apply {
            WorktreeInventoryAuthorization::ExplicitApply
        } else {
            WorktreeInventoryAuthorization::Preview
        },
        apply_continuation,
        cursor: options.cursor,
        next_cursor,
        limit,
        total,
        truncated,
        cross_tab_scope: "task_worktree_page",
        cross_tab,
        records,
        diagnostics,
        adopted: WorktreeAdoptedInventoryPage {
            cursor: options.adopted_cursor,
            next_cursor: adopted_next_cursor,
            total: adopted_total,
            truncated: adopted_truncated,
            records: adopted_records,
        },
    })
}

fn inventory_apply_continuation(limit: usize, cursor: Option<&str>) -> String {
    let cursor = cursor
        .map(|cursor| format!(" --cursor {}", shell_arg(cursor)))
        .unwrap_or_default();
    format!("homeboy worktree inventory --apply --limit {limit}{cursor}")
}

/// Whether `worktree inventory --apply` would attempt to reconcile `record`
/// under `authority`: the same classification inventory itself applies.
pub fn inventory_apply_would_reconcile(
    record: &TaskWorktreeRecord,
    authority: &dyn WorktreeReconciliationAuthority,
) -> bool {
    // The policy and authority checks are cheap prefilters of the same
    // classification; local git evidence runs only for records that pass them.
    record.state == TaskWorktreeState::Active
        && !Path::new(&record.worktree_path).exists()
        && record.cleanup_policy != CleanupPolicy::PreserveOnFailure
        && authority.local_refusal(record).is_none()
        && missing_active_worktree(record, None, authority).reason
            == MissingActiveWorktreeReason::RequiresAuthoritativeLiveness
}

fn missing_active_worktree(
    record: &TaskWorktreeRecord,
    deadline: Option<std::time::Instant>,
    authority: &dyn WorktreeReconciliationAuthority,
) -> MissingActiveWorktree {
    if record.cleanup_policy == CleanupPolicy::PreserveOnFailure {
        return MissingActiveWorktree {
            reason: MissingActiveWorktreeReason::PreserveOnFailure,
            local_evidence: local_inventory_evidence(record, deadline),
            continuation: format!(
                "Inspect preserved task worktree `{}` and explicitly remove it when terminal.",
                record.id
            ),
        };
    }
    let evidence = local_inventory_evidence(record, deadline);
    let reason = if !evidence.source_checkout_exists {
        MissingActiveWorktreeReason::SourceCheckoutUnavailable
    } else if evidence.source_dirty == Some(true) {
        MissingActiveWorktreeReason::SourceDirty
    } else if evidence
        .unpushed_branch_commits
        .is_some_and(|count| count > 0)
    {
        MissingActiveWorktreeReason::UnpushedBranch
    } else if evidence.unavailable_reason.is_some() {
        MissingActiveWorktreeReason::BranchEvidenceUnavailable
    } else if let Some(refusal) = authority.local_refusal(record) {
        return MissingActiveWorktree {
            reason: refusal.reason,
            local_evidence: evidence,
            continuation: format!("Preserve `{}`: {}.", record.id, refusal.detail),
        };
    } else {
        MissingActiveWorktreeReason::RequiresAuthoritativeLiveness
    };
    let continuation = if reason == MissingActiveWorktreeReason::RequiresAuthoritativeLiveness {
        format!(
            "`homeboy worktree inventory --apply` reconciles `{}` under a leased workspace reconciliation claim.",
            record.id
        )
    } else {
        format!(
            "Preserve `{}` until its local source and task-branch evidence is clean.",
            record.id
        )
    };
    MissingActiveWorktree {
        reason,
        local_evidence: evidence,
        continuation,
    }
}

/// Time granted to release a held reconciliation claim.
///
/// Release is cleanup the page owes whether or not its apply budget remains:
/// bounded by an exhausted apply deadline it cannot take the config lock, and
/// the claim's acquisition intent outlives the run.
const CLAIM_RELEASE_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);

fn release_claim(
    authority: &dyn WorktreeReconciliationAuthority,
    claim: &crate::workspace_claim::WorkspaceClaim,
) -> Result<()> {
    authority.release(claim, std::time::Instant::now() + CLAIM_RELEASE_BUDGET)
}

fn reconcile_missing_record_with_store(
    store_dir: &Path,
    expected: &TaskWorktreeRecord,
    authority_snapshot: &WorktreeLivenessAuthority,
    authority: &dyn WorktreeReconciliationAuthority,
    deadline: std::time::Instant,
) -> Result<(TaskWorktreeRecord, bool, WorktreeReconciliationResult)> {
    with_task_worktree_registry_write_lock_until(deadline, || {
        // Re-read under the exclusive registry lease. Any concurrent publisher must
        // finish before this snapshot is evaluated and conditionally written.
        let mut record = read_record(store_dir, &expected.id)?;
        if record.state != TaskWorktreeState::Active
            || record.id != expected.id
            || record.worktree_path != expected.worktree_path
            || record.effective_workspace_identity()? != expected.effective_workspace_identity()?
            || record.lifecycle_revision != expected.lifecycle_revision
            || record.run_id != expected.run_id
            || Path::new(&record.worktree_path).exists()
        {
            let path_exists = Path::new(&record.worktree_path).exists();
            return Ok((
                record,
                path_exists,
                WorktreeReconciliationResult {
                    action: WorktreeReconciliationAction::Preserved,
                    provenance: "leased manifest re-read".to_string(),
                    reason: Some(
                        "manifest state or workspace path changed before apply".to_string(),
                    ),
                },
            ));
        }
        let evidence = local_inventory_evidence(&record, Some(deadline));
        let shared_active_owner = list_with_store(store_dir)?
            .worktrees
            .into_iter()
            .any(|other| {
                other.id != record.id
                    && other.state.holds_checkout()
                    && other.worktree_path == record.worktree_path
            });
        if shared_active_owner {
            return Ok((
                record,
                false,
                WorktreeReconciliationResult {
                    action: WorktreeReconciliationAction::Preserved,
                    provenance: "leased manifest re-read".to_string(),
                    reason: Some(
                        "another active task-worktree manifest owns this workspace path"
                            .to_string(),
                    ),
                },
            ));
        }
        let local_safe = record.cleanup_policy != CleanupPolicy::PreserveOnFailure
            && evidence.source_checkout_exists
            && evidence.source_dirty == Some(false)
            && evidence.unpushed_branch_commits == Some(0)
            && evidence.unavailable_reason.is_none();
        if !local_safe {
            return Ok((
                record,
                false,
                WorktreeReconciliationResult {
                    action: WorktreeReconciliationAction::Preserved,
                    provenance: "leased manifest re-read plus local git evidence".to_string(),
                    reason: Some(
                        "local dirty or task-branch evidence is not safely terminal".to_string(),
                    ),
                },
            ));
        }
        // Revalidate the record-scoped authority evidence at mutation time: a
        // handoff or remote claim recorded since preflight preserves the record.
        if let Some(refusal) = authority.local_refusal(&record) {
            return Ok((
                record,
                false,
                WorktreeReconciliationResult {
                    action: WorktreeReconciliationAction::Preserved,
                    provenance: "leased manifest re-read plus local authority evidence".to_string(),
                    reason: Some(refusal.detail),
                },
            ));
        }
        match authority_snapshot {
            WorktreeLivenessAuthority::Terminal { claim, provenance } => {
                let identity = record.effective_workspace_identity()?;
                if claim.workspace != identity
                    || std::time::Instant::now() >= deadline
                    || (authority.requires_terminal_workspace_authority_proof()
                        && !record
                            .terminal_workspace_authority
                            .as_ref()
                            .is_some_and(|proof| {
                                proof.exact_for(&record, record.run_id.as_deref())
                            }))
                    || !authority.ready_to_commit(claim)
                {
                    return Ok((record, false, WorktreeReconciliationResult {
                        action: WorktreeReconciliationAction::Refused,
                        provenance: "leased manifest re-read".to_string(),
                        reason: Some("workspace identity changed or the reconciliation authority budget expired before commit".to_string()),
                    }));
                }
                record.state = TaskWorktreeState::Removed;
                record.lifecycle_revision =
                    record.lifecycle_revision.checked_add(1).ok_or_else(|| {
                        Error::validation_invalid_argument(
                            "lifecycle_revision",
                            "task worktree lifecycle revision overflowed during reconciliation",
                            Some(record.id.clone()),
                            None,
                        )
                    })?;
                write_record_unlocked(store_dir, &record)?;
                Ok((
                    record,
                    false,
                    WorktreeReconciliationResult {
                        action: WorktreeReconciliationAction::Reconciled,
                        provenance: format!("leased manifest re-read; {provenance}"),
                        reason: None,
                    },
                ))
            }
            WorktreeLivenessAuthority::Live { provenance } => Ok((
                record,
                false,
                WorktreeReconciliationResult {
                    action: WorktreeReconciliationAction::Preserved,
                    provenance: provenance.clone(),
                    reason: Some("authoritative run is live".to_string()),
                },
            )),
            WorktreeLivenessAuthority::Incomplete { reason } => Ok((
                record,
                false,
                WorktreeReconciliationResult {
                    action: WorktreeReconciliationAction::Refused,
                    provenance: "leased manifest re-read".to_string(),
                    reason: Some(format!("liveness authority is incomplete: {reason}")),
                },
            )),
        }
    })
}

fn local_inventory_evidence(
    record: &TaskWorktreeRecord,
    deadline: Option<std::time::Instant>,
) -> WorktreeInventoryLocalEvidence {
    let source = Path::new(&record.source_checkout);
    if !source.is_dir() {
        return WorktreeInventoryLocalEvidence {
            source_checkout_exists: false,
            source_dirty: None,
            unpushed_branch_commits: None,
            unavailable_reason: Some("recorded source checkout is unavailable".to_string()),
        };
    }
    let source_dirty = is_dirty_until(source, deadline).ok();
    let unpushed_branch_commits =
        unpushed_branch_commit_count_until(source, &record.branch, &record.base_ref, deadline).ok();
    let unavailable_reason = match (&source_dirty, &unpushed_branch_commits) {
        (None, _) => Some("could not inspect source checkout dirtiness".to_string()),
        (_, None) => Some("could not inspect task branch push state".to_string()),
        _ => None,
    };
    WorktreeInventoryLocalEvidence {
        source_checkout_exists: true,
        source_dirty,
        unpushed_branch_commits,
        unavailable_reason,
    }
}

fn unpushed_branch_commit_count_until(
    source: &Path,
    branch: &str,
    base_ref: &str,
    deadline: Option<std::time::Instant>,
) -> Result<u32> {
    run_inventory_git_until(
        source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
        "git show-ref task branch",
        deadline,
    )?;
    let upstream = run_inventory_git_until(
        source,
        &[
            "rev-parse",
            "--abbrev-ref",
            &format!("{branch}@{{upstream}}"),
        ],
        "git task branch upstream",
        deadline,
    );
    let range = match upstream {
        Ok(upstream) if !upstream.trim().is_empty() => format!("{}..{branch}", upstream.trim()),
        _ => format!("{base_ref}..{branch}"),
    };
    let count = run_inventory_git_until(
        source,
        &["rev-list", "--count", &range],
        "git task branch rev-list",
        deadline,
    )?;
    count.trim().parse::<u32>().map_err(|error| {
        Error::internal_unexpected(format!("invalid task branch commit count: {error}"))
    })
}

pub(super) fn run_inventory_git_until(
    source: &Path,
    args: &[&str],
    context: &str,
    deadline: Option<std::time::Instant>,
) -> Result<String> {
    match deadline {
        Some(deadline) => {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .ok_or_else(|| {
                    Error::internal_unexpected(
                        "worktree inventory apply deadline exhausted during local git preflight",
                    )
                })?;
            git::run_git_with_env_timeout(source, args, context, &[], remaining)
        }
        None => git::run_git(source, args, context),
    }
}

pub(super) fn list_adopted_with_store(store_dir: &Path) -> Result<Vec<AdoptedWorkspaceRecord>> {
    if !store_dir.exists() {
        return Ok(Vec::new());
    }
    let mut records = Vec::new();
    for entry in fs::read_dir(store_dir)
        .map_err(|err| Error::internal_io(err.to_string(), Some(store_dir.display().to_string())))?
    {
        let entry = entry.map_err(|err| Error::internal_io(err.to_string(), None))?;
        if entry.path().extension().and_then(|ext| ext.to_str()) == Some("json") {
            records.push(read_adopted_record_path(&entry.path())?);
        }
    }
    records.sort_by(|left, right| left.handle.cmp(&right.handle));
    Ok(records)
}

pub(super) fn status_with_store(id: &str, store_dir: &Path) -> Result<WorktreeStatusOutput> {
    let id = match unrecorded::resolve_record_handle(store_dir, id)? {
        Some(handle) => handle,
        None => match unrecorded::status(id)? {
            Some(output) => return Ok(output),
            None => id.to_string(),
        },
    };
    let mut record = read_record(store_dir, &id)?;
    if record.state == TaskWorktreeState::Removed {
        return Ok(WorktreeStatusOutput {
            record,
            safety: None,
        });
    }
    if is_orphan_record(&record) && !orphan_recovers_contained_checkout(&record) {
        let safety = Some(orphan_safety_report(&record));
        return Ok(WorktreeStatusOutput { record, safety });
    }
    repair_record_source_checkout_if_needed(&mut record, store_dir)?;
    let safety = Some(safety_report(&record)?);
    Ok(WorktreeStatusOutput { record, safety })
}

/// An orphan is an active record whose worktree path AND recorded source
/// checkout are both gone. Nothing exists on disk to inspect or delete, so the
/// record can only be reported and retired as metadata (#16028). A record with
/// either path still present is never an orphan and keeps every gate.
pub(super) fn is_orphan_record(record: &TaskWorktreeRecord) -> bool {
    record.state.holds_checkout()
        && !Path::new(&record.worktree_path).exists()
        && !Path::new(&record.source_checkout).exists()
}

/// Whether the existing source-checkout repair would adopt a component checkout
/// whose parent still contains the recorded worktree path. Only then does
/// status keep repairing an orphan; otherwise it reports the orphan as-is
/// rather than persisting a checkout the record was never created from.
fn orphan_recovers_contained_checkout(record: &TaskWorktreeRecord) -> bool {
    recovered_component_source_checkout(record).is_ok_and(|source| {
        source.parent().is_some_and(|parent| {
            normalize_missing_path(Path::new(&record.worktree_path)).starts_with(parent)
        })
    })
}

fn orphan_remove_command(record: &TaskWorktreeRecord) -> String {
    format!("homeboy worktree remove {}", shell_arg(&record.id))
}

fn with_orphan_record_hint(error: Error, record: &TaskWorktreeRecord) -> Error {
    if !is_orphan_record(record) {
        return error;
    }
    error.with_hint(format!(
        "Task-worktree record '{}' is an orphan: its worktree path and source checkout no longer exist. Retire the metadata with `{}`.",
        record.id,
        orphan_remove_command(record)
    ))
}

fn orphan_safety_report(record: &TaskWorktreeRecord) -> WorktreeSafetyReport {
    let source_checkout_missing = !Path::new(&record.source_checkout).exists();
    let mut reasons = vec![format!("worktree_missing: {}", record.worktree_path)];
    if source_checkout_missing {
        reasons.push(format!(
            "source_checkout_missing: {}",
            record.source_checkout
        ));
    }
    reasons.push(format!(
        "orphan record; retire metadata with `{}`",
        orphan_remove_command(record)
    ));
    WorktreeSafetyReport {
        dirty: false,
        unpushed_commits: 0,
        primary_checkout: false,
        // Containment is vacuous: no path exists that a removal could touch.
        path_contained: true,
        worktree_missing: true,
        source_checkout_missing,
        safe: false,
        reasons,
    }
}

pub(super) fn remove_with_store(
    options: WorktreeRemoveOptions,
    store_dir: &Path,
) -> Result<WorktreeRemoveOutput> {
    remove_with_store_until(options, store_dir, None)
}

pub(super) fn remove_finalized(
    finalized: &TaskWorktreeRecord,
    reason: &str,
    reaper: &str,
    store_dir: &Path,
) -> Result<()> {
    with_task_worktree_registry_write_lock(|| {
        let current = read_record(store_dir, &finalized.id)?;
        if &current != finalized
            || !current.state.holds_checkout()
            || current.terminal_disposition.as_deref() != Some("succeeded")
        {
            return Err(Error::validation_invalid_argument(
                "worktree",
                "worktree no longer matches the successful finalization",
                Some(finalized.id.clone()),
                None,
            ));
        }
        remove_with_store_unlocked_until(
            WorktreeRemoveOptions {
                id: current.id.clone(),
                force: false,
                cleanup_branch: false,
                allow_unmerged_branch: false,
                reason: Some(reason.to_string()),
                reaper: Some(reaper.to_string()),
            },
            store_dir,
            None,
            Some(current),
        )?;
        Ok(())
    })
}

pub(super) fn remove_with_store_until(
    options: WorktreeRemoveOptions,
    store_dir: &Path,
    deadline: Option<std::time::Instant>,
) -> Result<WorktreeRemoveOutput> {
    match deadline {
        Some(deadline) => with_task_worktree_registry_write_lock_until(deadline, || {
            remove_with_store_unlocked_until(options, store_dir, Some(deadline), None)
        }),
        None => with_task_worktree_registry_write_lock(|| {
            remove_with_store_unlocked_until(options, store_dir, None, None)
        }),
    }
}

fn remove_with_store_unlocked_until(
    options: WorktreeRemoveOptions,
    store_dir: &Path,
    deadline: Option<std::time::Instant>,
    finalized: Option<TaskWorktreeRecord>,
) -> Result<WorktreeRemoveOutput> {
    // The registry lease fences the complete decision and Git mutation.
    let mut options = options;
    let require_pushed = finalized.is_some();
    let mut record = if let Some(record) = finalized {
        record
    } else {
        match unrecorded::resolve_record_handle(store_dir, &options.id)? {
            Some(handle) => options.id = handle,
            None => {
                if let Some(output) = unrecorded::remove(&options, store_dir, deadline)? {
                    return Ok(output);
                }
            }
        }
        read_record(store_dir, &options.id)?
    };
    if is_orphan_record(&record) {
        return retire_orphan_record(options, store_dir, record);
    }
    if !Path::new(&record.source_checkout).exists() {
        record.source_checkout = recovered_component_source_checkout(&record)?
            .to_string_lossy()
            .to_string();
    }
    let safety = safety_report_until(&record, deadline)?;
    if !options.force && !safety.safe {
        return Err(Error::validation_invalid_argument(
            "worktree",
            "Task worktree is not safe to remove",
            Some(record.id.clone()),
            Some(safety.reasons.clone()),
        ));
    }
    if safety.primary_checkout || !safety.path_contained {
        return Err(Error::validation_invalid_argument(
            "worktree",
            "Task worktree failed hard removal safety gates",
            Some(record.id.clone()),
            Some(safety.reasons.clone()),
        ));
    }
    if safety
        .reasons
        .iter()
        .any(|reason| reason == LIVE_CWD_REASON)
    {
        return Err(Error::validation_invalid_argument(
            "worktree",
            "Task worktree contains the caller's live current working directory",
            Some(record.id.clone()),
            Some(safety.reasons.clone()),
        ));
    }
    refuse_live_workspace_owners(&record, store_dir)?;

    let claims = workspace_claim_store_for_worktrees(store_dir)?;
    let claim = claims.acquire(
        record.effective_workspace_identity()?,
        crate::workspace_claim::MAX_WORKSPACE_CLAIM_TTL_MS,
        now_ms(),
    )?;
    let worktree_parent = Path::new(&record.worktree_path)
        .parent()
        .map(Path::to_path_buf);
    let git_common_dir = git::git_common_dir(Path::new(&record.source_checkout), deadline)?;
    let result = claims.with_reconciliation_fence(&claim, || {
        if require_pushed && !safety.worktree_missing {
            let worktree = Path::new(&record.worktree_path);
            verify_linked_worktree_identity(
                Path::new(&record.source_checkout),
                worktree,
                &record.branch,
            )?;
            if unrecorded::commits_outside_remote_refs(worktree, deadline)? != 0 {
                return Err(Error::validation_invalid_argument(
                    "worktree",
                    "finalized worktree HEAD is not fully pushed",
                    Some(record.id.clone()),
                    None,
                ));
            }
        }
        if !safety.worktree_missing {
            let mut args = vec!["worktree", "remove"];
            if options.force {
                args.push("--force");
            }
            args.push(&record.worktree_path);
            run_inventory_git_until(
                Path::new(&record.source_checkout),
                &args,
                "git worktree remove",
                deadline,
            )?;
        }
        if let Some(parent) = &worktree_parent {
            fs::File::open(parent)
                .and_then(|directory| directory.sync_all())
                .map_err(|error| {
                    Error::internal_io(error.to_string(), Some(parent.display().to_string()))
                })?;
        }
        let registrations = git_common_dir.join("worktrees");
        let git_metadata_parent = if registrations.exists() {
            registrations.as_path()
        } else {
            git_common_dir.as_path()
        };
        fs::File::open(git_metadata_parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some(git_metadata_parent.display().to_string()),
                )
            })?;
        let mut branch_cleanup = branch_cleanup_report_until(&record, deadline)
            .unwrap_or_else(|error| branch_cleanup_unknown(&record, error.message));
        // The worktree is physically gone at this point. Publish that durable
        // fact before optional branch cleanup so a branch-delete failure cannot
        // leave an active manifest pointing at a removed checkout.
        record.state = TaskWorktreeState::Removed;
        record.lifecycle_revision = record.lifecycle_revision.checked_add(1).ok_or_else(|| {
            Error::validation_invalid_argument(
                "lifecycle_revision",
                "task worktree lifecycle revision overflowed during removal",
                Some(record.id.clone()),
                None,
            )
        })?;
        write_record_unlocked(store_dir, &record)?;
        // Audit the reaping while the removal fact is fence-held and durable.
        // A branch-delete failure after this point still has a complete,
        // attributable answer for "who reclaimed this workspace".
        let store_parent = store_dir.parent().map(Path::to_path_buf);
        if let Some(data_root) = store_parent {
            let branch_deleted =
                options.cleanup_branch && branch_cleanup.status == BranchCleanupStatus::Deleted;
            reaping::append_reaping_audit_in_root(
                &data_root,
                &record,
                now_ms(),
                options.reason.as_deref(),
                options.reaper.as_deref(),
                options.force,
                branch_deleted,
            )?;
        }
        if options.cleanup_branch {
            branch_cleanup = apply_branch_cleanup_until(
                &record,
                branch_cleanup,
                options.allow_unmerged_branch,
                deadline,
            )
            .unwrap_or_else(|error| branch_cleanup_unknown(&record, error.message));
        }
        Ok(WorktreeRemoveOutput {
            record,
            safety,
            branch_cleanup,
            removed: true,
        })
    });
    let release = claims.release(&claim, now_ms());
    match result {
        Err(error) => Err(error),
        Ok(output) => {
            release?;
            Ok(output)
        }
    }
}

fn refuse_live_workspace_owners(record: &TaskWorktreeRecord, store_dir: &Path) -> Result<()> {
    let live_owners = live_workspace_owners(record, store_dir)?;
    if live_owners.is_empty() {
        return Ok(());
    }
    Err(Error::validation_invalid_argument(
        "workspace_claim",
        format!(
            "refuses to remove workspace claimed by {} durable live owner lease(s); holder session/run(s): {}",
            live_owners.len(),
            owners_display(&live_owners)
        ),
        Some(record.id.clone()),
        Some(live_owners),
    ))
}

/// Retire an orphan record (#16028) as a metadata-only lifecycle transition.
///
/// Both the worktree and its recorded source checkout are gone, so there is no
/// filesystem path to contain, delete, or sync and no checkout whose branch may
/// be touched: containment and primary-checkout gates have nothing to guard.
/// Live owner leases still refuse, and the transition runs under the same
/// workspace-claim fence and reaping audit as a physical removal.
fn retire_orphan_record(
    options: WorktreeRemoveOptions,
    store_dir: &Path,
    mut record: TaskWorktreeRecord,
) -> Result<WorktreeRemoveOutput> {
    refuse_live_workspace_owners(&record, store_dir)?;
    let mut safety = orphan_safety_report(&record);
    safety.reasons = vec![format!(
        "missing worktree path {}; retiring metadata only, preserving branch",
        record.worktree_path
    )];
    let claims = workspace_claim_store_for_worktrees(store_dir)?;
    let claim = claims.acquire(
        record.effective_workspace_identity()?,
        crate::workspace_claim::MAX_WORKSPACE_CLAIM_TTL_MS,
        now_ms(),
    )?;
    let result = claims.with_reconciliation_fence(&claim, || {
        record.state = TaskWorktreeState::Removed;
        record.lifecycle_revision = record.lifecycle_revision.checked_add(1).ok_or_else(|| {
            Error::validation_invalid_argument(
                "lifecycle_revision",
                "task worktree lifecycle revision overflowed during removal",
                Some(record.id.clone()),
                None,
            )
        })?;
        write_record_unlocked(store_dir, &record)?;
        if let Some(data_root) = store_dir.parent() {
            reaping::append_reaping_audit_in_root(
                data_root,
                &record,
                now_ms(),
                options.reason.as_deref(),
                options.reaper.as_deref(),
                options.force,
                false,
            )?;
        }
        let branch_cleanup = WorktreeBranchCleanupReport {
            branch: record.branch.clone(),
            base_ref: record.base_ref.clone(),
            intent: record.branch_cleanup_intent.clone(),
            status: BranchCleanupStatus::Preserved,
            safe_delete: false,
            deleted: false,
            reason: Some(
                if safety.source_checkout_missing {
                    "orphan record: source checkout is missing, so no branch was inspected or deleted"
                } else {
                    "missing worktree path: metadata reconciled; no branch was inspected or deleted"
                }.to_string(),
            ),
            cleanup_command: format!(
                "homeboy worktree remove {} --cleanup-branch",
                shell_arg(&record.id)
            ),
        };
        Ok(WorktreeRemoveOutput {
            record,
            safety,
            branch_cleanup,
            removed: true,
        })
    });
    let release = claims.release(&claim, now_ms());
    match result {
        Err(error) => Err(error),
        Ok(output) => {
            release?;
            Ok(output)
        }
    }
}

fn live_workspace_owners(record: &TaskWorktreeRecord, store_dir: &Path) -> Result<Vec<String>> {
    let claims = workspace_claim_store_for_worktrees(store_dir)?;
    Ok(claims
        .owner_status(&record.effective_workspace_identity()?, now_ms())?
        .into_iter()
        .map(|owner| owner.owner_id)
        .collect())
}

pub(super) fn workspace_claim_store_for_worktrees(
    store_dir: &Path,
) -> Result<crate::workspace_claim::WorkspaceClaimStore> {
    let data_root = store_dir.parent().ok_or_else(|| {
        Error::internal_unexpected(format!(
            "task worktree store `{}` has no data root",
            store_dir.display()
        ))
    })?;
    Ok(crate::workspace_claim::WorkspaceClaimStore::in_data_root(
        data_root,
    ))
}

/// True when the branch reflog holds only its creation entry, so the branch
/// has never moved since it was created. Unknown (no reflog, git failure)
/// answers false.
fn branch_never_moved_since_creation(
    record: &TaskWorktreeRecord,
    deadline: Option<std::time::Instant>,
) -> bool {
    let Ok(source) = resolved_source_checkout(record) else {
        return false;
    };
    let reflog = run_inventory_git_until(
        &source,
        &[
            "reflog",
            "show",
            "--format=%gs",
            &format!("refs/heads/{}", record.branch),
            "--",
        ],
        "git reflog task branch",
        deadline,
    )
    .unwrap_or_default();
    let mut entries = reflog.lines().filter(|line| !line.trim().is_empty());
    matches!(
        (entries.next(), entries.next()),
        (Some(only), None) if only.starts_with("branch: Created from")
    )
}

fn owners_display(owners: &[String]) -> String {
    owners
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

fn branch_cleanup_report_until(
    record: &TaskWorktreeRecord,
    deadline: Option<std::time::Instant>,
) -> Result<WorktreeBranchCleanupReport> {
    let cleanup_command = format!(
        "homeboy worktree remove {} --cleanup-branch",
        shell_arg(&record.id)
    );
    if record.branch_cleanup_intent == BranchCleanupIntent::Preserve {
        return Ok(WorktreeBranchCleanupReport {
            branch: record.branch.clone(),
            base_ref: record.base_ref.clone(),
            intent: record.branch_cleanup_intent.clone(),
            status: BranchCleanupStatus::Preserved,
            safe_delete: false,
            deleted: false,
            reason: Some("branch cleanup intent preserves this branch".to_string()),
            cleanup_command,
        });
    }
    let source = resolved_source_checkout(record)?;
    let branch = record.branch.as_str();
    let exists = run_inventory_git_until(
        &source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
        "git show-ref branch",
        deadline,
    )
    .is_ok();
    if !exists {
        return Ok(WorktreeBranchCleanupReport {
            branch: record.branch.clone(),
            base_ref: record.base_ref.clone(),
            intent: record.branch_cleanup_intent.clone(),
            status: BranchCleanupStatus::Missing,
            safe_delete: false,
            deleted: false,
            reason: Some("local branch is already missing".to_string()),
            cleanup_command,
        });
    }
    let base_ref = branch_cleanup_base_ref(record);
    // Plain ancestry is the cheap, exact test for an ordinary fast-forward or
    // merge-commit merge, but it is permanently `false` for a GitHub squash
    // or rebase merge: both rewrite the landed commit(s), so the branch's
    // original commit objects are never reachable from `base_ref` even
    // though every line they touch already lives there. Fall back to the
    // content-containment probe, which survives that rewrite (#14745).
    let merged = run_inventory_git_until(
        &source,
        &["merge-base", "--is-ancestor", branch, &base_ref],
        "git merge-base branch cleanup",
        deadline,
    )
    .is_ok()
        || branch_content_merged_until(&source, branch, &base_ref, deadline).unwrap_or(false);
    Ok(WorktreeBranchCleanupReport {
        branch: record.branch.clone(),
        base_ref,
        intent: record.branch_cleanup_intent.clone(),
        status: if merged {
            BranchCleanupStatus::Merged
        } else {
            BranchCleanupStatus::Unmerged
        },
        safe_delete: merged,
        deleted: false,
        reason: if merged {
            Some("branch is merged into the cleanup base ref".to_string())
        } else {
            Some("branch is not merged into the cleanup base ref".to_string())
        },
        cleanup_command,
    })
}

fn apply_branch_cleanup_until(
    record: &TaskWorktreeRecord,
    mut report: WorktreeBranchCleanupReport,
    allow_unmerged_branch: bool,
    deadline: Option<std::time::Instant>,
) -> Result<WorktreeBranchCleanupReport> {
    if report.status == BranchCleanupStatus::Missing || report.deleted {
        return Ok(report);
    }
    if !report.safe_delete && !allow_unmerged_branch {
        return Ok(report);
    }
    let source = resolved_source_checkout(record)?;
    // Homeboy has already verified this branch is contained in its configured cleanup base.
    // Use that proof instead of Git's separate upstream-based `-d` heuristic.
    let delete_flag = "-D";
    run_inventory_git_until(
        &source,
        &["branch", delete_flag, &record.branch],
        "git branch delete task worktree branch",
        deadline,
    )?;
    report.deleted = true;
    report.status = BranchCleanupStatus::Deleted;
    report.reason = Some(if report.safe_delete {
        "merged branch deleted".to_string()
    } else {
        "unmerged branch deleted by explicit allow flag".to_string()
    });
    Ok(report)
}

pub(super) fn branch_cleanup_unknown(
    record: &TaskWorktreeRecord,
    reason: String,
) -> WorktreeBranchCleanupReport {
    WorktreeBranchCleanupReport {
        branch: record.branch.clone(),
        base_ref: record.base_ref.clone(),
        intent: record.branch_cleanup_intent.clone(),
        status: BranchCleanupStatus::Unknown,
        safe_delete: false,
        deleted: false,
        reason: Some(reason),
        cleanup_command: format!(
            "homeboy worktree remove {} --cleanup-branch",
            shell_arg(&record.id)
        ),
    }
}

fn branch_cleanup_base_ref(record: &TaskWorktreeRecord) -> String {
    let trimmed = record.base_ref.trim();
    if trimmed.is_empty() || trimmed == "HEAD" {
        return "HEAD".to_string();
    }
    trimmed
        .strip_prefix("origin/")
        .unwrap_or(trimmed)
        .to_string()
}

pub(super) fn safety_report(record: &TaskWorktreeRecord) -> Result<WorktreeSafetyReport> {
    safety_report_until(record, None)
}

fn safety_report_until(
    record: &TaskWorktreeRecord,
    deadline: Option<std::time::Instant>,
) -> Result<WorktreeSafetyReport> {
    let source = resolved_source_checkout(record)?;
    let parent = source.parent().ok_or_else(|| {
        Error::internal_unexpected(format!(
            "source checkout has no parent: {}",
            source.display()
        ))
    })?;
    let raw_worktree = Path::new(&record.worktree_path);
    let worktree = match raw_worktree.canonicalize() {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            normalize_missing_path(raw_worktree)
        }
        Err(err) => {
            return Err(Error::internal_io(
                err.to_string(),
                Some(record.worktree_path.clone()),
            ))
        }
    };
    let worktree_missing = !raw_worktree.exists();
    let primary_checkout = source == worktree;
    let path_contained = worktree.starts_with(parent) && worktree != source;
    let caller_cwd =
        std::env::current_dir().map_err(|error| Error::internal_io(error.to_string(), None))?;
    let caller_cwd = normalize_missing_path(&caller_cwd);
    let live_caller_cwd =
        !worktree_missing && (caller_cwd == worktree || caller_cwd.starts_with(&worktree));
    let dirty = !worktree_missing && is_dirty_until(&worktree, deadline)?;
    let unpushed_commits = if worktree_missing {
        0
    } else {
        unpushed_commit_count_until(&worktree, &record.base_ref, deadline)?
    };
    let mut reasons = Vec::new();
    if dirty {
        reasons.push("dirty worktree".to_string());
    }
    if !worktree_missing {
        let head = run_inventory_git_until(
            &worktree,
            &["rev-parse", "HEAD"],
            "git rev-parse HEAD",
            deadline,
        )?;
        let branch = run_inventory_git_until(
            &worktree,
            &["branch", "--show-current"],
            "git branch",
            deadline,
        )?;
        if let Some(stash) = unrecorded::matching_stash(
            &worktree,
            Some(branch.trim()).filter(|branch| !branch.is_empty()),
            head.trim(),
            deadline,
        )? {
            reasons.push(format!("stash entry belongs to this worktree: {stash}"));
        }
    }
    if unpushed_commits > 0 {
        reasons.push(format!("{unpushed_commits} unpushed commit(s)"));
    }
    if primary_checkout {
        reasons.push("refuses to remove primary checkout".to_string());
    }
    if !path_contained {
        reasons.push("worktree path is outside the component checkout parent".to_string());
    }
    if live_caller_cwd {
        reasons.push(LIVE_CWD_REASON.to_string());
    }
    let safe = reasons.is_empty();
    Ok(WorktreeSafetyReport {
        dirty,
        unpushed_commits,
        primary_checkout,
        path_contained,
        worktree_missing,
        source_checkout_missing: false,
        safe,
        reasons,
    })
}

pub(super) const LIVE_CWD_REASON: &str =
    "refuses to remove the caller's live current working directory";

fn is_dirty_until(path: &Path, deadline: Option<std::time::Instant>) -> Result<bool> {
    Ok(
        !run_inventory_git_until(path, &["status", "--porcelain=v1"], "git status", deadline)?
            .trim()
            .is_empty(),
    )
}

fn unpushed_commit_count_until(
    path: &Path,
    base_ref: &str,
    deadline: Option<std::time::Instant>,
) -> Result<u32> {
    let upstream = run_inventory_git_until(
        path,
        &["rev-parse", "--abbrev-ref", "@{u}"],
        "git upstream",
        deadline,
    );
    let range = if let Ok(upstream) = upstream {
        let upstream = upstream.trim();
        if upstream.is_empty() {
            format!("{base_ref}..HEAD")
        } else {
            format!("{upstream}..HEAD")
        }
    } else {
        format!("{base_ref}..HEAD")
    };
    let count = run_inventory_git_until(
        path,
        &["rev-list", "--count", &range],
        "git rev-list",
        deadline,
    )?;
    let count = count.trim().parse::<u32>().unwrap_or(0);
    if count == 0 {
        return Ok(0);
    }
    // `rev-list` above walks plain commit ancestry, which a GitHub squash or
    // rebase merge permanently defeats: both rewrite the landed commit(s),
    // so HEAD's original commits are never reachable from `base_ref` even
    // though their content already is. Confirm genuine non-containment with
    // the content probe before reporting these as unpushed/unmerged (#14745).
    // Any probe failure (including a mid-command deadline) falls back to the
    // conservative, already-established answer: report the raw count rather
    // than risk treating a real problem as content containment.
    if branch_content_merged_until(path, "HEAD", base_ref, deadline).unwrap_or(false) {
        return Ok(0);
    }
    Ok(count)
}

/// Whether `branch_ref`'s content is already present in `target_ref`,
/// surviving a GitHub squash or rebase merge that rewrites the landed
/// commit(s) and permanently breaks `git merge-base --is-ancestor` (#14745).
///
/// This is the shared containment primitive behind both
/// `unpushed_commit_count_until` (is a worktree reclaimable?) and
/// `branch_cleanup_report_until` (is its branch safe to delete?). A squash or
/// rebase merge means `branch_ref`'s original commit objects are never
/// reachable from `target_ref` by ancestry, even though every line they
/// touch already lives there. Two content-based fallbacks recover that
/// signal without depending on which merge style upstream used:
///
///   - `git cherry` patch-id equivalence per commit, which recognizes a
///     rebase merge: each original commit is rebased individually onto the
///     target with the same diff/patch-id, only its hash and parent change.
///   - a synthetic commit carrying the *aggregate* diff between `branch_ref`
///     and its merge-base with `target_ref`, probed the same way, which
///     recognizes a squash merge: many branch commits collapse into one
///     rewritten commit on the target, so no single original commit's
///     patch-id lines up on its own.
///
/// A branch that is genuinely unmerged fails both probes: its commits (and
/// their aggregate) have no patch-id equivalent anywhere in `target_ref`.
///
/// The synthetic-commit fallback covers multi-commit worktree branches, which
/// a single-SHA patch-id compare cannot: a squash of N commits has no
/// individual commit whose patch-id matches the combined squash commit.
pub(super) fn branch_content_merged_until(
    path: &Path,
    branch_ref: &str,
    target_ref: &str,
    deadline: Option<std::time::Instant>,
) -> Result<bool> {
    if commits_patch_equivalent_in_target_until(path, branch_ref, target_ref, deadline)? {
        return Ok(true);
    }
    squash_diff_in_target_until(path, branch_ref, target_ref, deadline)
}

/// `git cherry <target_ref> <branch_ref>` lists every commit reachable from
/// `branch_ref` that git's ancestry walk cannot find in `target_ref`,
/// tagging each `-` if an equivalent-patch commit already exists somewhere
/// in `target_ref` and `+` if not. Every line `-` (including the vacuous
/// case of an empty list, i.e. `branch_ref` is already a plain ancestor)
/// means `branch_ref` is fully absorbed by content, not just by ancestry.
fn commits_patch_equivalent_in_target_until(
    path: &Path,
    branch_ref: &str,
    target_ref: &str,
    deadline: Option<std::time::Instant>,
) -> Result<bool> {
    let output = run_inventory_git_until(
        path,
        &["cherry", target_ref, branch_ref],
        "git cherry",
        deadline,
    )?;
    Ok(output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .all(|line| line.starts_with('-')))
}

/// Squash-merge fallback for `branch_content_merged_until`: every path the
/// branch touched since its merge-base already has identical content in the
/// target.
///
/// A squash merge collapses many commits into one rewritten commit, so no
/// individual commit's patch-id lines up and the per-commit probe above
/// cannot see it. Comparing content per path recognizes that without
/// depending on commit shape at all.
///
/// This is deliberately read-only. An earlier form built a synthetic commit
/// with `git commit-tree` so the aggregate diff could be patch-id compared,
/// but that writes a commit object into the repository being inspected.
/// Worktree inventory and cleanup must not mutate the object database of a
/// checkout they are only reporting on.
///
/// Conservative by construction: if the target later changed one of those
/// paths again, the contents differ and containment is not claimed, so the
/// worktree is retained rather than reclaimed on a weaker signal.
fn squash_diff_in_target_until(
    path: &Path,
    branch_ref: &str,
    target_ref: &str,
    deadline: Option<std::time::Instant>,
) -> Result<bool> {
    let merge_base = run_inventory_git_until(
        path,
        &["merge-base", branch_ref, target_ref],
        "git merge-base squash probe",
        deadline,
    )?;
    let merge_base = merge_base.trim();
    if merge_base.is_empty() {
        return Ok(false);
    }
    let changed = run_inventory_git_until(
        path,
        &["diff", "--name-only", merge_base, branch_ref],
        "git diff branch paths",
        deadline,
    )?;
    let changed: Vec<&str> = changed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if changed.is_empty() {
        return Ok(false);
    }

    let mut args = vec!["diff", "--quiet", branch_ref, target_ref, "--"];
    args.extend(changed.iter().copied());
    Ok(run_inventory_git_until(path, &args, "git diff branch against target", deadline).is_ok())
}

pub(super) fn canonical_existing_path(path: &str) -> Result<PathBuf> {
    Path::new(path)
        .canonicalize()
        .map_err(|err| Error::internal_io(err.to_string(), Some(path.to_string())))
}

fn repair_record_source_checkout_if_needed(
    record: &mut TaskWorktreeRecord,
    store_dir: &Path,
) -> Result<()> {
    if Path::new(&record.source_checkout).exists() {
        return Ok(());
    }

    let source = recovered_component_source_checkout(record)?;
    let repaired = source.to_string_lossy().to_string();
    if record.source_checkout != repaired {
        record.source_checkout = repaired;
        write_record(store_dir, record)?;
    }
    Ok(())
}

fn resolved_source_checkout(record: &TaskWorktreeRecord) -> Result<PathBuf> {
    if Path::new(&record.source_checkout).exists() {
        return canonical_existing_path(&record.source_checkout);
    }

    recovered_component_source_checkout(record)
}

fn recovered_component_source_checkout(record: &TaskWorktreeRecord) -> Result<PathBuf> {
    let target = component::resolve_target(TargetSpec {
        component_id: Some(&record.component_id),
        path_override: None,
        project: None,
        capability: None,
        allow_synthetic: false,
        accept_bare_directory: false,
        ..TargetSpec::default()
    })
    .map_err(|error| missing_source_checkout_error(record, Some(error.message)))?;
    let source = super::queue_ops::source_checkout_for_worktree(&target)
        .map_err(|error| missing_source_checkout_error(record, Some(error.message)))?;
    let worktree = Path::new(&record.worktree_path)
        .canonicalize()
        .unwrap_or_else(|_| normalize_missing_path(Path::new(&record.worktree_path)));

    if source == worktree {
        return Err(missing_source_checkout_error(
            record,
            Some("resolved component checkout is the task worktree itself".to_string()),
        ));
    }

    Ok(source)
}

fn missing_source_checkout_error(
    record: &TaskWorktreeRecord,
    recovery_error: Option<String>,
) -> Error {
    let mut tried = vec![format!(
        "recorded source_checkout: {}",
        record.source_checkout
    )];
    if let Some(recovery_error) = recovery_error {
        tried.push(format!(
            "component checkout resolution for '{}': {recovery_error}",
            record.component_id
        ));
    } else {
        tried.push(format!(
            "component checkout resolution for '{}'",
            record.component_id
        ));
    }

    let error = Error::validation_invalid_argument(
        "source_checkout",
        "Task worktree source checkout is missing and Homeboy could not safely recover a component checkout",
        Some(record.id.clone()),
        Some(tried),
    )
    .with_hint(format!(
        "Restore the source checkout path or update component '{}' to an existing git checkout, then retry.",
        record.component_id
    ))
    .with_hint(format!(
        "If the task worktree is intentionally gone, remove or repair the metadata record for '{}'.",
        record.id
    ));
    with_orphan_record_hint(error, record)
}

pub(super) fn normalize_missing_path(path: &Path) -> PathBuf {
    let Some(parent) = path.parent() else {
        return path.to_path_buf();
    };
    let Some(file_name) = path.file_name() else {
        return path.to_path_buf();
    };
    parent
        .canonicalize()
        .map(|parent| parent.join(file_name))
        .unwrap_or_else(|_| path.to_path_buf())
}

pub(super) fn metadata_dir() -> Result<PathBuf> {
    Ok(metadata_dir_in_root(&data_root_of(
        &paths::observation_db()?,
    )?))
}

/// [`metadata_dir`] below an explicitly injected data root.
pub(super) fn metadata_dir_in_root(data_root: &Path) -> PathBuf {
    data_root.join("task-worktrees")
}

pub(super) fn adopted_metadata_dir() -> Result<PathBuf> {
    Ok(adopted_metadata_dir_in_root(&data_root_of(
        &paths::observation_db()?,
    )?))
}

/// [`adopted_metadata_dir`] below an explicitly injected data root.
pub(super) fn adopted_metadata_dir_in_root(data_root: &Path) -> PathBuf {
    data_root.join("adopted-workspaces")
}

/// The data root that owns an observation database file.
///
/// Both registries are siblings of the SQLite store, so they are derived from
/// one resolution rather than each re-resolving the data root.
fn data_root_of(observation_db: &Path) -> Result<PathBuf> {
    observation_db
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            Error::internal_unexpected(format!(
                "observation database path `{}` has no parent directory",
                observation_db.display()
            ))
        })
}

pub(super) fn record_path(store_dir: &Path, id: &str) -> PathBuf {
    store_dir.join(format!("{}.json", paths::sanitize_path_segment(id)))
}

pub(super) fn write_record(store_dir: &Path, record: &TaskWorktreeRecord) -> Result<()> {
    record.effective_workspace_identity()?;
    with_task_worktree_registry_write_lock(|| write_record_unlocked(store_dir, record))
}

pub(super) fn write_record_unlocked(store_dir: &Path, record: &TaskWorktreeRecord) -> Result<()> {
    let store_owner = ownership::owner_for_path_or_ancestor(store_dir)?;
    crate::engine::local_files::create_dir_all_durably(store_dir)?;
    let json = serde_json::to_string_pretty(record)
        .map_err(|err| Error::internal_json(err.to_string(), Some(record.id.clone())))?;
    let path = record_path(store_dir, &record.id);
    crate::io::write_output_file_atomically(
        &path,
        format!("{json}\n"),
        crate::io::OutputWriteOptions::file(),
    )
    .map_err(|err| Error::internal_io(err.to_string(), Some(record.id.clone())))?;
    ownership::normalize_created_path(store_dir, store_owner, false, "write worktree metadata")?;
    ownership::normalize_created_path(&path, store_owner, false, "write worktree metadata")?;
    Ok(())
}

pub(super) fn write_adopted_record(
    store_dir: &Path,
    record: &AdoptedWorkspaceRecord,
) -> Result<()> {
    let store_owner = ownership::owner_for_path_or_ancestor(store_dir)?;
    fs::create_dir_all(store_dir).map_err(|err| {
        Error::internal_io(err.to_string(), Some(store_dir.display().to_string()))
    })?;
    let json = serde_json::to_string_pretty(record)
        .map_err(|err| Error::internal_json(err.to_string(), Some(record.handle.clone())))?;
    let path = record_path(store_dir, &record.handle);
    fs::write(&path, format!("{json}\n"))
        .map_err(|err| Error::internal_io(err.to_string(), Some(record.handle.clone())))?;
    ownership::normalize_created_path(
        store_dir,
        store_owner,
        false,
        "write adopted workspace metadata",
    )?;
    ownership::normalize_created_path(
        &path,
        store_owner,
        false,
        "write adopted workspace metadata",
    )?;
    Ok(())
}

pub(super) fn read_record(store_dir: &Path, id: &str) -> Result<TaskWorktreeRecord> {
    let path = record_path(store_dir, id);
    if !path.exists() {
        // An absent handle is a lookup answer, not an I/O fault (#15838).
        // Records live in the data root of the host that created them, so a
        // runner-owned worktree is never visible from the controller.
        return Err(Error::validation_invalid_argument(
            "id",
            "No task-worktree record exists for this handle in this host's Homeboy data root",
            Some(id.to_string()),
            Some(vec![format!("record path: {}", path.display())]),
        )
        .with_hint(
            "Run `homeboy worktree list` on the host that created the worktree (for a runner: `homeboy runner exec <runner> -- homeboy worktree status <id>`).",
        ));
    }
    read_record_path(&path)
}

/// Read one manifest. A manifest without a valid workspace identity is
/// malformed: `write_record` refuses to write one, so it can only come from an
/// older homeboy. Rejecting it here turns it into a scan diagnostic and a
/// quarantine candidate instead of an error in every consumer that later asks
/// for its identity, so one bad manifest cannot abort a cleanup pass (#17234).
pub(super) fn read_record_path(path: &Path) -> Result<TaskWorktreeRecord> {
    let raw = fs::read_to_string(path)
        .map_err(|err| Error::internal_io(err.to_string(), Some(path.display().to_string())))?;
    let record: TaskWorktreeRecord = serde_json::from_str(&raw)
        .map_err(|err| Error::internal_json(err.to_string(), Some(path.display().to_string())))?;
    record.effective_workspace_identity()?;
    Ok(record)
}

pub(super) fn read_adopted_record_path(path: &Path) -> Result<AdoptedWorkspaceRecord> {
    let raw = fs::read_to_string(path)
        .map_err(|err| Error::internal_io(err.to_string(), Some(path.display().to_string())))?;
    serde_json::from_str(&raw)
        .map_err(|err| Error::internal_json(err.to_string(), Some(path.display().to_string())))
}

pub(super) fn branch_slug(branch: &str) -> String {
    branch
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect()
}
