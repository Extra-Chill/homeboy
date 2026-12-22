use crate::error::{Error, Result};
use crate::worktree;
use std::path::{Path, PathBuf};

/// Canonical read-only ownership for a native Homeboy workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeOwnership {
    pub handle: String,
    pub path: String,
    pub kind: WorktreeWorkspaceKind,
    pub branch: Option<String>,
    pub task_url: Option<String>,
    pub provenance: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeWorkspaceKind {
    TaskWorktree,
    AdoptedWorkspace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeSafety {
    pub dirty: bool,
    pub unpushed: bool,
    pub primary: bool,
    pub missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeWorkspace {
    pub ownership: WorktreeOwnership,
    pub repository: Option<String>,
    pub owner_run_ref: Option<String>,
    pub created_at: Option<String>,
    pub terminal_disposition: Option<String>,
    pub safety: WorktreeSafety,
}

#[derive(Debug, Clone)]
pub struct WorktreeListReport {
    pub native: worktree::WorktreeListOutput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeMutationTarget {
    pub handle: String,
    pub path: PathBuf,
    pub source_kind: Option<String>,
    pub branch: Option<String>,
    pub task_url: Option<String>,
}

/// Lifecycle ownership bound before native provisioning is allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeProvisionLifecycle {
    pub purpose: String,
    pub owner_run_ref: String,
    pub cleanup_policy: WorktreeCleanupPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeCleanupPolicy {
    RemoveOnSuccess,
    PreserveOnFailure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeTerminalDisposition {
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    Interrupted,
}

impl WorktreeTerminalDisposition {
    /// The disposition a run's recorded status settles its worktree with.
    /// `None` while the run is live, and for a handoff, whose outcome belongs
    /// to a remote run.
    pub(crate) fn from_run_status(status: crate::observation::RunStatus) -> Option<Self> {
        use crate::observation::RunStatus;
        match status {
            RunStatus::Running | RunStatus::HandedOff => None,
            RunStatus::Pass => Some(Self::Succeeded),
            RunStatus::Fail | RunStatus::Error => Some(Self::Failed),
            // A cancelled agent task is stored as a skipped row.
            RunStatus::Skipped => Some(Self::Cancelled),
            RunStatus::Stale => Some(Self::Interrupted),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn owner_outcome(self) -> &'static str {
        match self {
            Self::Succeeded => "success",
            Self::Failed | Self::Cancelled | Self::TimedOut | Self::Interrupted => "failure",
        }
    }

    pub fn lifecycle_state(self) -> &'static str {
        match self {
            Self::Succeeded => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WorktreeFinalization {
    pub provider_id: String,
    pub handle: String,
    pub disposition: WorktreeTerminalDisposition,
    pub owner_outcome: String,
    pub lifecycle_state: String,
    pub inspection_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeProvisionIntent {
    pub handle: String,
    pub repo: String,
    pub base: String,
    pub head: String,
    pub task_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeProvisionDestination {
    pub ownership: WorktreeOwnership,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeProvisionPlan {
    Admitted(WorktreeProvisionDestination),
    Planned(WorktreeProvisionDestination),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeProvisionAction {
    Admitted,
    Ensured,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeProvision {
    pub destination: WorktreeProvisionDestination,
    pub action: WorktreeProvisionAction,
    pub idempotency_key: String,
    /// An unrecorded checkout that occupied the destination path (#20023).
    pub orphan: Option<worktree::WorktreeOrphanDisposition>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeFinalizationLookup {
    Finalized(WorktreeFinalization),
    Unsupported,
    NotFound,
}

/// Native worktree lifecycle boundary. It keeps registry identity, safety
/// validation, provisioning, and terminal finalization in one authority.
pub struct NativeWorktreeProvider;

fn missing_active_task(record: &worktree::WorkspaceRefRecord) -> bool {
    matches!(record, worktree::WorkspaceRefRecord::Task(record)
        if record.state.holds_checkout()
            && !Path::new(&record.worktree_path).exists())
}

fn retired_task(record: &worktree::WorkspaceRefRecord) -> bool {
    matches!(record, worktree::WorkspaceRefRecord::Task(record)
        if record.state == worktree::TaskWorktreeState::Removed)
}

/// The branch of a retired (removed) task worktree record at `handle`. A
/// mutation of that handle re-materializes a fresh checkout of this branch
/// instead of reusing one (#20271).
pub fn retired_native_worktree_branch(handle: &str) -> Result<Option<String>> {
    Ok(match worktree::resolve_workspace_ref_if_present(handle)? {
        Some(worktree::WorkspaceRefRecord::Task(record))
            if record.id == handle && record.state == worktree::TaskWorktreeState::Removed =>
        {
            Some(record.branch)
        }
        _ => None,
    })
}

impl NativeWorktreeProvider {
    pub fn resolve(&self, handle: &str) -> Result<Option<WorktreeOwnership>> {
        let Some(record) = worktree::resolve_workspace_ref_if_present(handle)? else {
            return Ok(None);
        };
        if record.handle() != handle {
            return Err(handle_mismatch_error(record.handle(), handle));
        }
        if record.state() == &worktree::TaskWorktreeState::Removed {
            return Ok(None);
        }
        if missing_active_task(&record) {
            return Ok(None);
        }
        let path = PathBuf::from(record.path());
        let (kind, branch, task_url, provenance) = match &record {
            worktree::WorkspaceRefRecord::Task(record) => {
                if record.branch.trim().is_empty() {
                    return Err(Error::validation_invalid_argument(
                        "to_worktree",
                        format!("native worktree `{handle}` has no branch"),
                        Some(handle.to_string()),
                        None,
                    ));
                }
                let record = worktree::resolve_active_task_for_provider_admission(handle)?;
                (
                    WorktreeWorkspaceKind::TaskWorktree,
                    Some(record.branch.clone()),
                    record.task_url.clone(),
                    None,
                )
            }
            worktree::WorkspaceRefRecord::Adopted(_) if !path.is_dir() => {
                return Err(Error::validation_invalid_argument(
                    "to_worktree",
                    format!("adopted workspace `{handle}` points at a missing directory"),
                    Some(path.display().to_string()),
                    None,
                ));
            }
            worktree::WorkspaceRefRecord::Adopted(_) => (
                WorktreeWorkspaceKind::AdoptedWorkspace,
                None,
                None,
                record.provenance().cloned(),
            ),
        };
        Ok(Some(WorktreeOwnership {
            handle: record.handle().to_string(),
            path: path.display().to_string(),
            kind,
            branch,
            task_url,
            provenance,
        }))
    }

    fn workspaces_from_records(
        records: impl IntoIterator<Item = worktree::WorkspaceRefRecord>,
    ) -> (
        Vec<WorktreeWorkspace>,
        Vec<worktree::WorktreeListDiagnostic>,
    ) {
        let mut workspaces = Vec::new();
        let mut diagnostics = Vec::new();
        for record in records {
            if !record.state().holds_checkout() {
                continue;
            }
            match Self::workspace_from_record(&record) {
                Ok(workspace) => workspaces.push(workspace),
                Err(error) => diagnostics.push(worktree::WorktreeListDiagnostic::from_error(
                    error,
                    Some(record.handle().to_string()),
                    Some(record.path().to_string()),
                )),
            }
        }
        (workspaces, diagnostics)
    }

    fn workspace_from_record(record: &worktree::WorkspaceRefRecord) -> Result<WorktreeWorkspace> {
        let (kind, branch, task_url, repository, owner_run_ref, terminal_disposition, safety) =
            match record {
                worktree::WorkspaceRefRecord::Task(record) => {
                    let safety = worktree::safety_report_for_provider(record)?;
                    (
                        WorktreeWorkspaceKind::TaskWorktree,
                        Some(record.branch.clone()),
                        record.task_url.clone(),
                        Some(record.component_id.clone()),
                        record.run_id.clone(),
                        record.terminal_disposition.clone(),
                        WorktreeSafety {
                            dirty: safety.dirty,
                            unpushed: safety.unpushed_commits > 0,
                            primary: safety.primary_checkout,
                            missing: safety.worktree_missing,
                        },
                    )
                }
                worktree::WorkspaceRefRecord::Adopted(record) => (
                    WorktreeWorkspaceKind::AdoptedWorkspace,
                    None,
                    None,
                    None,
                    None,
                    None,
                    WorktreeSafety {
                        dirty: false,
                        unpushed: false,
                        primary: false,
                        missing: !Path::new(&record.path).is_dir(),
                    },
                ),
            };
        Ok(WorktreeWorkspace {
            ownership: WorktreeOwnership {
                handle: record.handle().to_string(),
                path: record.path().to_string(),
                kind,
                branch,
                task_url,
                provenance: record.provenance().cloned(),
            },
            repository,
            owner_run_ref,
            created_at: Some(match record {
                worktree::WorkspaceRefRecord::Task(record) => record.created_at.clone(),
                worktree::WorkspaceRefRecord::Adopted(record) => record.created_at.clone(),
            }),
            terminal_disposition,
            safety,
        })
    }

    pub fn resolve_for_mutation(&self, reference: &str) -> Result<Option<WorktreeMutationTarget>> {
        let Some(record) = worktree::resolve_workspace_ref_if_present(reference)? else {
            return Ok(None);
        };
        if record.handle() != reference {
            return Err(handle_mismatch_error(record.handle(), reference));
        }
        // A retired task record is history, not a claim on the handle: like
        // `resolve` and `worktree::create` (#15838), report no checkout so the
        // caller provisions a fresh one on the same handle (#20271).
        if retired_task(&record) {
            return Ok(None);
        }
        if !record.state().holds_checkout() {
            return Err(Error::validation_invalid_argument(
                "to_worktree",
                format!(
                    "Homeboy workspace '{}' is no longer active",
                    record.handle()
                ),
                Some(reference.to_string()),
                None,
            ));
        }
        if missing_active_task(&record) {
            return Ok(None);
        }
        let path = PathBuf::from(record.path());
        if !path.is_dir() {
            return Err(Error::validation_invalid_argument(
                "to_worktree",
                format!(
                    "Homeboy workspace '{}' points at a missing directory {}; recreate or remove the stale record",
                    record.handle(),
                    path.display()
                ),
                Some(reference.to_string()),
                None,
            ));
        }
        Ok(Some(WorktreeMutationTarget {
            handle: record.handle().to_string(),
            path,
            source_kind: Some(record.source_kind().to_string()),
            branch: match &record {
                worktree::WorkspaceRefRecord::Task(record) => Some(record.branch.clone()),
                worktree::WorkspaceRefRecord::Adopted(_) => None,
            },
            task_url: match &record {
                worktree::WorkspaceRefRecord::Task(record) => record.task_url.clone(),
                worktree::WorkspaceRefRecord::Adopted(_) => None,
            },
        }))
    }

    /// Resolve an active native workspace by its exact filesystem identity.
    /// Paths are accepted at the CLI boundary, but mutations use
    /// the registry handle that owns the linked task worktree.
    fn resolve_for_mutation_by_path(&self, path: &Path) -> Result<Option<WorktreeMutationTarget>> {
        let path = std::fs::canonicalize(path).map_err(|error| {
            Error::internal_io(error.to_string(), Some(path.display().to_string()))
        })?;
        for record in worktree::list_workspace_refs()? {
            if !matches!(record, worktree::WorkspaceRefRecord::Task(_)) {
                continue;
            }
            let registered = Path::new(record.path());
            let Ok(registered) = std::fs::canonicalize(registered) else {
                continue;
            };
            if registered == path {
                return self.resolve_for_mutation(record.handle());
            }
        }
        Ok(None)
    }

    pub fn ensure(
        &self,
        intent: &WorktreeProvisionIntent,
        lifecycle: &WorktreeProvisionLifecycle,
    ) -> Result<WorktreeProvision> {
        self.ensure_with_start(intent, lifecycle, None)
    }

    fn ensure_with_start(
        &self,
        intent: &WorktreeProvisionIntent,
        lifecycle: &WorktreeProvisionLifecycle,
        pinned_start: Option<&str>,
    ) -> Result<WorktreeProvision> {
        let intent = native_provision_intent(intent)?;
        if let Some(ownership) = self.resolve(&intent.handle)? {
            return Ok(WorktreeProvision {
                destination: WorktreeProvisionDestination { ownership },
                action: WorktreeProvisionAction::Admitted,
                idempotency_key: worktree_provision_idempotency_key(&intent),
                orphan: None,
            });
        }
        let created = worktree::create_with_start(
            worktree::WorktreeCreateOptions {
                component_id: intent.repo.clone(),
                branch: intent.head.clone(),
                from: Some(intent.base.clone()),
                task_url: intent.task_url.clone(),
                run_id: Some(lifecycle.owner_run_ref.clone()),
                cleanup_policy: Some(match lifecycle.cleanup_policy {
                    WorktreeCleanupPolicy::RemoveOnSuccess => {
                        worktree::CleanupPolicy::RemoveWhenSafe
                    }
                    WorktreeCleanupPolicy::PreserveOnFailure => {
                        worktree::CleanupPolicy::PreserveOnFailure
                    }
                }),
                require_handoff_freshness: false,
                source_path: None,
            },
            pinned_start,
        )?;
        Ok(WorktreeProvision {
            destination: WorktreeProvisionDestination {
                ownership: WorktreeOwnership {
                    handle: created.record.id,
                    path: created.record.worktree_path,
                    kind: WorktreeWorkspaceKind::TaskWorktree,
                    branch: Some(created.record.branch),
                    task_url: created.record.task_url,
                    provenance: None,
                },
            },
            action: WorktreeProvisionAction::Ensured,
            idempotency_key: worktree_provision_idempotency_key(&intent),
            orphan: created.orphan,
        })
    }

    pub fn finalize(
        &self,
        handle: &str,
        lifecycle: &WorktreeProvisionLifecycle,
        disposition: WorktreeTerminalDisposition,
    ) -> Result<WorktreeFinalizationLookup> {
        self.finalize_with_effect_fence(handle, lifecycle, disposition, || Ok(()))
    }

    pub fn finalize_with_effect_fence(
        &self,
        handle: &str,
        lifecycle: &WorktreeProvisionLifecycle,
        disposition: WorktreeTerminalDisposition,
        before_effect: impl FnOnce() -> Result<()>,
    ) -> Result<WorktreeFinalizationLookup> {
        let Some(workspace) = worktree::resolve_workspace_ref_if_present(handle)? else {
            return Ok(WorktreeFinalizationLookup::NotFound);
        };
        let worktree::WorkspaceRefRecord::Task(record) = workspace else {
            return Ok(WorktreeFinalizationLookup::Unsupported);
        };
        if record.id != handle {
            return Err(handle_mismatch_error(&record.id, handle));
        }
        let record = worktree::finalize_provider_lifecycle_with_effect_fence(
            handle,
            &lifecycle.owner_run_ref,
            disposition,
            before_effect,
        )?;
        Ok(WorktreeFinalizationLookup::Finalized(
            WorktreeFinalization {
                provider_id: "native".to_string(),
                handle: record.id,
                disposition,
                owner_outcome: disposition.owner_outcome().to_string(),
                lifecycle_state: disposition.lifecycle_state().to_string(),
                inspection_path: record.worktree_path,
            },
        ))
    }
}

fn handle_mismatch_error(record_handle: &str, requested_handle: &str) -> Error {
    Error::validation_invalid_argument(
        "to_worktree",
        format!(
            "native worktree registry record `{record_handle}` does not match requested handle `{requested_handle}`"
        ),
        Some(requested_handle.to_string()),
        None,
    )
}

/// Repository identity the native provider names worktrees after: the
/// resolved component id. A local checkout path resolves exactly as worktree
/// creation resolves it, so the checkout directory name never leaks into the
/// handle when it differs from the component id.
fn native_repository_id(repository: &str) -> Result<String> {
    if !Path::new(repository).is_dir() {
        return Ok(repository.to_string());
    }
    let target = crate::component::resolve_target(crate::component::TargetSpec {
        component_id: Some(repository),
        allow_synthetic: true,
        accept_bare_directory: true,
        ..Default::default()
    })?;
    Ok(target.component_id)
}

/// Canonical native handle for a component id or local repository path.
pub fn native_handle_for_branch(repository: &str, head: &str) -> Result<String> {
    Ok(worktree::handle_for_branch(
        &native_repository_id(repository)?,
        head,
    ))
}

/// Validate destination identity without looking up or provisioning a worktree.
pub fn validate_native_handle(handle: &str, repository: &str, head: &str) -> Result<()> {
    let expected = native_handle_for_branch(repository, head)?;
    if handle != expected {
        return Err(Error::validation_invalid_argument(
            "to_worktree",
            format!(
                "native worktree handle `{}` does not match repository `{}` and branch `{}`; expected `{expected}`",
                handle, repository, head
            ),
            Some(handle.to_string()),
            None,
        ));
    }
    Ok(())
}

fn native_provision_intent(intent: &WorktreeProvisionIntent) -> Result<WorktreeProvisionIntent> {
    validate_native_handle(&intent.handle, &intent.repo, &intent.head)?;
    Ok(intent.clone())
}

pub fn resolve_worktree_ownership(handle: &str) -> Result<WorktreeOwnership> {
    NativeWorktreeProvider.resolve(handle)?.ok_or_else(|| {
        Error::validation_invalid_argument(
            "to_worktree",
            format!("native worktree `{handle}` was not found"),
            Some(handle.to_string()),
            None,
        )
    })
}

pub fn resolve_worktree_ownership_if_present(handle: &str) -> Result<Option<WorktreeOwnership>> {
    NativeWorktreeProvider.resolve(handle)
}

pub fn resolve_native_worktree_mutation_target(
    reference: &str,
) -> Result<Option<WorktreeMutationTarget>> {
    NativeWorktreeProvider.resolve_for_mutation(reference)
}

/// Resolve an active native mutation target from an exact linked-worktree path.
pub fn resolve_native_worktree_mutation_target_by_path(
    path: &Path,
) -> Result<Option<WorktreeMutationTarget>> {
    NativeWorktreeProvider.resolve_for_mutation_by_path(path)
}

/// Require Git's registered linked-worktree identity before Homeboy can mutate
/// a path. This excludes primary, separate-git-dir, submodule, and forged
/// gitfile checkouts.
pub fn require_linked_worktree_mutation_path(path: &Path, reference: &str) -> Result<PathBuf> {
    let reason = match worktree::verify_linked_worktree_root(path) {
        Ok(path) => return Ok(path),
        Err(error) => error,
    };

    let mut error = Error::validation_invalid_argument(
        "to_worktree",
        "Homeboy refuses to mutate a primary or non-linked checkout; use a dedicated linked worktree",
        Some(reference.to_string()),
        Some(vec![
            "Create a dedicated linked worktree with `git worktree add <path> -b <branch>`, then rerun the task with that path as its workspace.".to_string(),
        ]),
    );
    error.details["workspace_admission"] = serde_json::json!({
        "schema": "homeboy/linked-worktree-mutation-admission/v1",
        "workspace": reference,
        "classification": "primary_or_non_linked_checkout",
        "admission": "rejected",
        "next_action": "use_dedicated_linked_worktree",
        "reason": reason.message,
    });
    Err(error)
}

pub fn list_worktree_inventory() -> Result<Vec<WorktreeWorkspace>> {
    let (workspaces, _) =
        NativeWorktreeProvider::workspaces_from_records(worktree::list_workspace_refs()?);
    Ok(workspaces)
}

pub fn list_worktrees() -> Result<WorktreeListReport> {
    let mut native = worktree::list()?;
    let (_, mut diagnostics) =
        NativeWorktreeProvider::workspaces_from_records(worktree::list_workspace_refs()?);
    native.diagnostics.append(&mut diagnostics);
    Ok(WorktreeListReport { native })
}

pub fn ensure_worktree_provision(
    intent: &WorktreeProvisionIntent,
    lifecycle: &WorktreeProvisionLifecycle,
) -> Result<WorktreeProvision> {
    NativeWorktreeProvider.ensure(intent, lifecycle)
}

/// Start a fresh native branch at a pinned commit, without changing the
/// declared base used for lifecycle and cleanup operations.
pub fn ensure_worktree_provision_with_start(
    intent: &WorktreeProvisionIntent,
    lifecycle: &WorktreeProvisionLifecycle,
    pinned_start: Option<&str>,
) -> Result<WorktreeProvision> {
    NativeWorktreeProvider.ensure_with_start(intent, lifecycle, pinned_start)
}

pub fn plan_worktree_provision(
    intent: &WorktreeProvisionIntent,
    source: (&str, &Path),
) -> Result<WorktreeProvisionPlan> {
    let intent = native_provision_intent(intent)?;
    if let Some(ownership) = NativeWorktreeProvider.resolve(&intent.handle)? {
        return Ok(WorktreeProvisionPlan::Admitted(
            WorktreeProvisionDestination { ownership },
        ));
    }
    Ok(WorktreeProvisionPlan::Planned(
        WorktreeProvisionDestination {
            ownership: WorktreeOwnership {
                handle: intent.handle.clone(),
                path: worktree::planned_create_path(
                    source.0,
                    source.1,
                    &intent.head,
                    &intent.base,
                )?,
                kind: WorktreeWorkspaceKind::TaskWorktree,
                branch: Some(intent.head.clone()),
                task_url: intent.task_url.clone(),
                provenance: None,
            },
        },
    ))
}

pub fn finalize_worktree(
    handle: &str,
    lifecycle: &WorktreeProvisionLifecycle,
    disposition: WorktreeTerminalDisposition,
) -> Result<WorktreeFinalizationLookup> {
    NativeWorktreeProvider.finalize(handle, lifecycle, disposition)
}

pub fn finalize_worktree_with_effect_fence(
    handle: &str,
    lifecycle: &WorktreeProvisionLifecycle,
    disposition: WorktreeTerminalDisposition,
    before_effect: impl FnOnce() -> Result<()>,
) -> Result<WorktreeFinalizationLookup> {
    NativeWorktreeProvider.finalize_with_effect_fence(handle, lifecycle, disposition, before_effect)
}

pub fn worktree_provision_idempotency_key(intent: &WorktreeProvisionIntent) -> String {
    format!(
        "{}:{}:{}:{}",
        intent.repo,
        intent.base,
        intent.head,
        intent.task_url.as_deref().unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_provision_rejects_a_noncanonical_handle_before_mutation() {
        let intent = WorktreeProvisionIntent {
            repo: "fixture".to_string(),
            base: "main".to_string(),
            head: "fix/13940".to_string(),
            handle: "fixture@wrong".to_string(),
            task_url: None,
        };

        let error = plan_worktree_provision(&intent, ("fixture", Path::new(".")))
            .expect_err("mismatched handle must fail");

        assert_eq!(error.details["field"], "to_worktree");
        assert!(error.message.contains("expected `fixture@fix-13940`"));
    }

    #[test]
    fn native_handle_uses_component_id_not_checkout_directory_name() {
        crate::test_support::with_isolated_home(|home| {
            let checkout = home.path().join("hb-s6i");
            std::fs::create_dir(&checkout).expect("checkout");
            std::fs::write(checkout.join("homeboy.json"), r#"{"id":"homeboy"}"#)
                .expect("homeboy.json");
            for args in [
                &["init", "-q", "-b", "main"][..],
                &["add", "homeboy.json"],
                &[
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=fixture@example.com",
                    "commit",
                    "-q",
                    "-m",
                    "init",
                ],
            ] {
                let status = homeboy_test_support::git::GitFixture::new(&checkout)
                    .try_execute(&args)
                    .map(|output| output.status)
                    .expect("git");
                assert!(status.success(), "git {args:?}");
            }
            let repo = checkout.display().to_string();
            // The provider names the worktree after the resolved component id.
            let target = crate::component::resolve_target(crate::component::TargetSpec {
                component_id: Some(&repo),
                allow_synthetic: true,
                accept_bare_directory: true,
                ..Default::default()
            })
            .expect("resolve checkout");
            assert_eq!(target.component_id, "homeboy");

            let intent = WorktreeProvisionIntent {
                repo: repo.clone(),
                base: "main".to_string(),
                head: "fix/16731".to_string(),
                handle: "homeboy@fix-16731".to_string(),
                task_url: None,
            };
            validate_native_handle(&intent.handle, &repo, &intent.head)
                .expect("component-id handle passes preview");
            let plan = plan_worktree_provision(&intent, (&target.component_id, &checkout))
                .expect("plan provision");
            let WorktreeProvisionPlan::Planned(destination) = plan else {
                panic!("expected a planned destination");
            };
            assert_eq!(destination.ownership.handle, intent.handle);
            assert!(destination
                .ownership
                .path
                .ends_with(&format!("/{}", intent.handle)));
            let created = ensure_worktree_provision(
                &intent,
                &WorktreeProvisionLifecycle {
                    purpose: "agent_task_cook".to_string(),
                    owner_run_ref: "component-identity-test".to_string(),
                    cleanup_policy: WorktreeCleanupPolicy::PreserveOnFailure,
                },
            )
            .expect("provider creates the validated handle");
            assert_eq!(created.destination.ownership, destination.ownership);
            assert_eq!(
                resolve_worktree_ownership(&intent.handle).expect("resolve created handle"),
                created.destination.ownership
            );
            let error = validate_native_handle("hb-s6i@fix-16731", &repo, &intent.head)
                .expect_err("directory-name handle is not an alias");
            assert!(error.message.contains("expected `homeboy@fix-16731`"));
        });
    }

    #[test]
    fn native_provider_keeps_active_and_adopted_workspaces_distinct() {
        crate::test_support::with_isolated_home(|home| {
            let path = home.path().join("adopted-workspace");
            std::fs::create_dir(&path).expect("adopted workspace");
            worktree::adopt(worktree::WorktreeAdoptOptions {
                handle: "fixture@adopted".to_string(),
                path: path.display().to_string(),
                kind: Some("fixture".to_string()),
                provenance: Some(serde_json::json!({ "owner": "contract-test" })),
            })
            .expect("adopt workspace");

            let ownership = NativeWorktreeProvider
                .resolve("fixture@adopted")
                .expect("resolve adopted")
                .expect("owned workspace");
            assert_eq!(ownership.kind, WorktreeWorkspaceKind::AdoptedWorkspace);
            assert_eq!(
                ownership.provenance,
                Some(serde_json::json!({ "owner": "contract-test" }))
            );
            assert!(matches!(
                NativeWorktreeProvider
                    .finalize(
                        "fixture@adopted",
                        &WorktreeProvisionLifecycle {
                            purpose: "test".to_string(),
                            owner_run_ref: "run".to_string(),
                            cleanup_policy: WorktreeCleanupPolicy::RemoveOnSuccess,
                        },
                        WorktreeTerminalDisposition::Succeeded,
                    )
                    .expect("adopted finalization"),
                WorktreeFinalizationLookup::Unsupported
            ));
            std::fs::remove_dir(&path).expect("simulate missing adopted checkout");
            assert!(NativeWorktreeProvider.resolve("fixture@adopted").is_err());
            assert!(resolve_native_worktree_mutation_target("fixture@adopted").is_err());
        });
    }

    #[test]
    fn native_provider_resolves_registered_task_worktree_by_exact_path() {
        crate::test_support::with_isolated_home(|home| {
            let primary = home.path().join("primary");
            let path = home.path().join("native-worktree");
            std::fs::create_dir_all(&primary).expect("primary checkout");
            std::fs::create_dir_all(&path).expect("native worktree");
            worktree::record_active_for_test("fixture@native", &path);

            let target = resolve_native_worktree_mutation_target_by_path(&path)
                .expect("native path lookup")
                .expect("native path is registry-owned");
            assert_eq!(target.handle, "fixture@native");
            assert_eq!(target.path, path);
            assert!(resolve_native_worktree_mutation_target_by_path(&primary)
                .expect("primary path lookup")
                .is_none());
        });
    }

    #[test]
    fn list_report_keeps_valid_inventory_when_a_record_source_is_unrecoverable() {
        crate::test_support::with_isolated_home(|home| {
            let source = tempfile::tempdir_in(home.path()).expect("source checkout");
            for args in [
                vec!["init", "-q", "-b", "main"],
                vec!["config", "user.email", "homeboy@example.test"],
                vec!["config", "user.name", "Homeboy Test"],
            ] {
                assert!(homeboy_test_support::git::GitFixture::new(source.path())
                    .try_execute(&args)
                    .map(|output| output.status)
                    .expect("initialize source")
                    .success());
            }
            std::fs::write(source.path().join("README"), "fixture\n").expect("source file");
            assert!(homeboy_test_support::git::GitFixture::new(source.path())
                .try_execute(&["add", "README"])
                .map(|output| output.status)
                .expect("stage source")
                .success());
            assert!(homeboy_test_support::git::GitFixture::new(source.path())
                .try_execute(&["commit", "-q", "-m", "fixture"])
                .map(|output| output.status)
                .expect("commit source")
                .success());
            crate::test_support::write_component_registration(
                home.path(),
                "fixture",
                source.path(),
            );
            let valid = home.path().join("fixture@valid");
            assert!(homeboy_test_support::git::GitFixture::new(source.path())
                .try_execute(&[
                    "worktree",
                    "add",
                    "-b",
                    "valid",
                    valid.to_str().expect("UTF-8 worktree path"),
                ])
                .map(|output| output.status)
                .expect("create native worktree")
                .success());
            worktree::record_active_for_test("fixture@valid", &valid);
            let records = crate::paths::observation_db()
                .expect("observation database")
                .parent()
                .expect("observation database parent")
                .join("task-worktrees");
            let valid_record = records.join(format!(
                "{}.json",
                crate::paths::sanitize_path_segment("fixture@valid")
            ));
            let missing_record = records.join(format!(
                "{}.json",
                crate::paths::sanitize_path_segment("missing@source")
            ));
            let mut record: serde_json::Value =
                serde_json::from_slice(&std::fs::read(valid_record).expect("valid record"))
                    .expect("parse valid record");
            record["id"] = serde_json::json!("missing@source");
            record["component_id"] = serde_json::json!("unrecoverable-component");
            record["workspace_identity"] =
                serde_json::json!(worktree::task_worktree_workspace_identity(
                    "unrecoverable-component",
                    "missing@source"
                )
                .expect("workspace identity"));
            record["source_checkout"] = serde_json::json!(home.path().join("missing-source"));
            record["worktree_path"] = serde_json::json!(home.path().join("missing-worktree"));
            std::fs::write(
                missing_record,
                serde_json::to_vec_pretty(&record).expect("serialize missing record"),
            )
            .expect("write missing record");

            let report = list_worktrees().expect("list report");
            assert!(report
                .native
                .worktrees
                .iter()
                .any(|record| record.id == "fixture@valid"));
            assert!(report
                .native
                .worktrees
                .iter()
                .any(|record| record.id == "missing@source"));
            assert!(!report.native.diagnostics.is_empty());
        });
    }

    #[test]
    fn native_provider_treats_removed_records_as_not_found() {
        crate::test_support::with_isolated_home(|home| {
            worktree::record_removed_for_test("fixture@removed", &home.path().join("removed"));
            assert!(NativeWorktreeProvider
                .resolve("fixture@removed")
                .expect("removed lookup")
                .is_none());
        });
    }

    /// A PR rework whose task worktree was retired (#20271) re-materializes a
    /// fresh checkout of the PR head from origin on the same handle instead of
    /// refusing the retired record.
    #[test]
    fn retired_task_worktree_rematerializes_from_the_origin_head() {
        crate::test_support::with_isolated_home(|home| {
            let (_root, source) = crate::test_support::shared_committed_git_repo_fixture("fixture");
            crate::test_support::write_component_registration(home.path(), "fixture", &source);
            let remote = home.path().join("origin.git");
            crate::test_support::run_git_fixture_command(
                home.path(),
                &["init", "-q", "--bare", &remote.to_string_lossy()],
            );
            crate::test_support::run_git_fixture_command(
                &source,
                &["remote", "add", "origin", &remote.to_string_lossy()],
            );
            let intent = WorktreeProvisionIntent {
                handle: "fixture@fix-rework".to_string(),
                repo: "fixture".to_string(),
                base: "main".to_string(),
                head: "fix/rework".to_string(),
                task_url: Some("https://example.test/pull/20271".to_string()),
            };
            let lifecycle = WorktreeProvisionLifecycle {
                purpose: "agent_task_cook".to_string(),
                owner_run_ref: "rework-test".to_string(),
                cleanup_policy: WorktreeCleanupPolicy::RemoveOnSuccess,
            };
            let first = ensure_worktree_provision(&intent, &lifecycle).expect("initial provision");
            let path = PathBuf::from(&first.destination.ownership.path);
            std::fs::write(path.join("pr.txt"), "published\n").expect("PR content");
            crate::test_support::run_git_fixture_command(&path, &["add", "pr.txt"]);
            crate::test_support::run_git_fixture_command(&path, &["commit", "-q", "-m", "PR"]);
            crate::test_support::run_git_fixture_command(
                &path,
                &["push", "-q", "origin", "HEAD:refs/heads/fix/rework"],
            );
            crate::test_support::run_git_fixture_command(&source, &["fetch", "-q", "origin"]);
            let pr_head = crate::test_support::git_fixture_output(&path, &["rev-parse", "HEAD"]);
            worktree::remove(worktree::WorktreeRemoveOptions {
                id: intent.handle.clone(),
                force: true,
                cleanup_branch: true,
                allow_unmerged_branch: true,
                reason: None,
                reaper: None,
            })
            .expect("retire the Cook workspace");
            assert!(!path.exists());

            assert_eq!(
                retired_native_worktree_branch(&intent.handle).expect("retired lookup"),
                Some("fix/rework".to_string())
            );
            assert!(resolve_native_worktree_mutation_target(&intent.handle)
                .expect("a retired record is not an error")
                .is_none());
            let fresh = ensure_worktree_provision(&intent, &lifecycle).expect("rematerialize");
            assert_eq!(fresh.action, WorktreeProvisionAction::Ensured);
            assert_eq!(fresh.destination.ownership.handle, intent.handle);
            assert_eq!(
                fresh.destination.ownership.branch.as_deref(),
                Some("fix/rework")
            );
            assert_eq!(
                crate::test_support::git_fixture_output(&path, &["rev-parse", "HEAD"]),
                pr_head
            );
            assert_eq!(
                retired_native_worktree_branch(&intent.handle).expect("active lookup"),
                None
            );
        });
    }

    #[test]
    fn native_provider_rejects_colliding_manifest_identity() {
        crate::test_support::with_isolated_home(|home| {
            worktree::record_removed_for_test("fixture@a/b", &home.path().join("colliding"));
            let error = NativeWorktreeProvider
                .resolve("fixture@a?b")
                .expect_err("colliding handle must not resolve another manifest");
            assert!(error.message.contains("does not match requested handle"));
        });
    }

    #[test]
    fn native_provider_restores_missing_worktree_with_its_original_commits_and_record() {
        crate::test_support::with_isolated_home(|home| {
            let (_root, source) = crate::test_support::shared_committed_git_repo_fixture("fixture");
            crate::test_support::write_component_registration(home.path(), "fixture", &source);
            let intent = WorktreeProvisionIntent {
                handle: "fixture@fix-restore".to_string(),
                repo: "fixture".to_string(),
                base: "main".to_string(),
                head: "fix/restore".to_string(),
                task_url: Some("https://example.test/issues/15565".to_string()),
            };
            let lifecycle = WorktreeProvisionLifecycle {
                purpose: "agent_task_cook".to_string(),
                owner_run_ref: "restore-test".to_string(),
                cleanup_policy: WorktreeCleanupPolicy::PreserveOnFailure,
            };
            let first = ensure_worktree_provision(&intent, &lifecycle).expect("initial provision");
            let path = PathBuf::from(&first.destination.ownership.path);
            std::fs::write(path.join("candidate.txt"), "retained commit\n")
                .expect("candidate content");
            crate::test_support::run_git_fixture_command(&path, &["add", "candidate.txt"]);
            crate::test_support::run_git_fixture_command(
                &path,
                &["commit", "-q", "-m", "retained candidate"],
            );
            let head = crate::test_support::git_fixture_output(&path, &["rev-parse", "HEAD"]);
            let Some(worktree::WorkspaceRefRecord::Task(record)) =
                worktree::resolve_workspace_ref_if_present(&intent.handle)
                    .expect("initial registry")
            else {
                panic!("registered task");
            };
            std::fs::remove_dir_all(&path).expect("simulate deleted checkout");

            assert!(matches!(
                plan_worktree_provision(&intent, ("fixture", &source)).expect("restoration plan"),
                WorktreeProvisionPlan::Planned(_)
            ));
            assert!(!path.exists(), "planning remains read-only");
            assert!(resolve_native_worktree_mutation_target(&intent.handle)
                .expect("unmaterialized task lookup")
                .is_none());
            let restored = ensure_worktree_provision(&intent, &lifecycle).expect("restore task");
            assert_eq!(restored.destination.ownership, first.destination.ownership);
            assert_eq!(
                crate::test_support::git_fixture_output(&path, &["rev-parse", "HEAD"]),
                head
            );
            assert_eq!(
                std::fs::read_to_string(path.join("candidate.txt")).expect("restored content"),
                "retained commit\n"
            );
            let Some(worktree::WorkspaceRefRecord::Task(restored_record)) =
                worktree::resolve_workspace_ref_if_present(&intent.handle)
                    .expect("restored registry")
            else {
                panic!("restored task");
            };
            assert_eq!(
                serde_json::to_value(restored_record).expect("restored record"),
                serde_json::to_value(record).expect("initial record")
            );
            assert_eq!(
                ensure_worktree_provision(&intent, &lifecycle)
                    .expect("repeated provision")
                    .action,
                WorktreeProvisionAction::Admitted
            );
        });
    }

    #[test]
    fn native_provider_admits_clean_committed_worktree_while_cleanup_retains_it() {
        crate::test_support::with_isolated_home(|home| {
            let source = home.path().join("Developer/fixture");
            std::fs::create_dir_all(&source).expect("source checkout");
            for args in [
                vec!["init", "-q", "-b", "main"],
                vec!["config", "user.email", "homeboy@example.test"],
                vec!["config", "user.name", "Homeboy Test"],
            ] {
                assert!(homeboy_test_support::git::GitFixture::new(&source)
                    .try_execute(&args)
                    .map(|output| output.status)
                    .expect("initialize source")
                    .success());
            }
            std::fs::write(source.join("README"), "fixture\n").expect("fixture file");
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .try_execute(&["add", "README"])
                .map(|output| output.status)
                .expect("stage fixture")
                .success());
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .try_execute(&["commit", "-q", "-m", "fixture"])
                .map(|output| output.status)
                .expect("commit fixture")
                .success());
            crate::test_support::write_component_registration(home.path(), "fixture", &source);
            let created = worktree::create(worktree::WorktreeCreateOptions {
                component_id: "fixture".to_string(),
                branch: "fix/admission".to_string(),
                from: Some("main".to_string()),
                task_url: None,
                run_id: None,
                cleanup_policy: None,
                require_handoff_freshness: false,
                source_path: None,
            })
            .expect("create task worktree");
            let path = PathBuf::from(&created.record.worktree_path);
            std::fs::write(path.join("change"), "committed\n").expect("candidate change");
            assert!(NativeWorktreeProvider
                .resolve(&created.record.id)
                .is_err_and(|error| error.message.contains("not safe for reuse")));
            assert!(resolve_native_worktree_mutation_target(&created.record.id)
                .expect("resolve dirty task mutation target")
                .is_some());
            assert!(homeboy_test_support::git::GitFixture::new(&path)
                .try_execute(&["add", "change"])
                .map(|output| output.status)
                .expect("stage candidate")
                .success());
            assert!(homeboy_test_support::git::GitFixture::new(&path)
                .try_execute(&["commit", "-q", "-m", "candidate"])
                .map(|output| output.status)
                .expect("commit candidate")
                .success());

            assert!(NativeWorktreeProvider
                .resolve(&created.record.id)
                .expect("committed task worktree is reusable")
                .is_some());
            let error = worktree::remove(worktree::WorktreeRemoveOptions {
                id: created.record.id,
                force: false,
                cleanup_branch: false,
                allow_unmerged_branch: false,
                reason: None,
                reaper: None,
            })
            .expect_err("cleanup must retain unpushed committed worktree");
            assert!(error.message.contains("not safe to remove"));
        });
    }
}
