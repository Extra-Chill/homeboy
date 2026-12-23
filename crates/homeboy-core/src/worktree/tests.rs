use super::*;
use crate::test_support::write_component_registration;
use base64::Engine;

/// A caller reading a "missing handle" error needs the handle creation would
/// actually produce, so the slug rule has to be reachable outside this module.
#[test]
fn handle_for_branch_slugifies_the_branch_the_way_creation_does() {
    assert_eq!(
        handle_for_branch("homeboy", "fix/11168-wire-compiler-warning-provider"),
        "homeboy@fix-11168-wire-compiler-warning-provider"
    );
    assert_eq!(handle_for_branch("homeboy", "main"), "homeboy@main");
    assert_eq!(
        handle_for_branch("homeboy", "feat/a_b.c"),
        "homeboy@feat-a_b-c"
    );
}

#[test]
fn registry_read_lease_blocks_active_worktree_publication() {
    crate::test_support::with_isolated_home(|_| {
        let worktree = tempfile::tempdir().expect("worktree");
        let (reader_ready_tx, reader_ready_rx) = std::sync::mpsc::channel();
        let (reader_release_tx, reader_release_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            with_task_worktree_registry_read_lock(|| {
                reader_ready_tx.send(()).expect("announce read lease");
                reader_release_rx.recv().expect("release read lease");
                Ok(())
            })
        });
        reader_ready_rx.recv().expect("read lease acquired");

        let path = worktree.path().to_path_buf();
        let (writer_done_tx, writer_done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            record_active_for_test("admitted-during-cleanup", &path);
            writer_done_tx.send(()).expect("announce published record");
        });
        assert!(
            writer_done_rx
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "active worktree publication must wait for the cleanup read lease"
        );

        reader_release_tx.send(()).expect("release reader");
        reader.join().expect("join reader").expect("reader result");
        // Wait on the condition, not a fixed budget: a loaded host may take
        // arbitrarily long to schedule the writer once the lease is released.
        writer_done_rx
            .recv()
            .expect("writer completes after read lease release");
        writer.join().expect("join writer");
        assert!(list()
            .expect("list worktrees")
            .worktrees
            .iter()
            .any(|record| record.id == "admitted-during-cleanup"));
    });
}

use crate::test_support::run_git_command as run_git;

fn initialize_git_repository(path: &Path) {
    std::fs::create_dir_all(path).expect("create repository");
    run_git(path, &["init", "-q", "-b", "main"]);
    run_git(path, &["config", "user.email", "homeboy@example.test"]);
    run_git(path, &["config", "user.name", "Homeboy Test"]);
    std::fs::write(path.join("tracked"), "base\n").expect("write tracked file");
    run_git(path, &["add", "tracked"]);
    run_git(path, &["commit", "-q", "-m", "base"]);
}

#[test]
fn recorded_worktree_stash_rule_matches_branch_or_head_only() {
    for (case, stash_branch, same_head, blocked) in [
        ("unrelated", "other", false, false),
        ("branch", "task", false, true),
        ("head", "other", true, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        initialize_git_repository(&source);
        run_git(&source, &["checkout", "-q", "-b", stash_branch]);
        std::fs::write(source.join("tracked"), "stashed\n").unwrap();
        run_git(&source, &["stash", "push", "-q", "-m", case]);
        if !same_head {
            std::fs::write(source.join("tracked"), "new head\n").unwrap();
            run_git(&source, &["commit", "-q", "-am", "advance"]);
        }
        run_git(&source, &["checkout", "-q", "main"]);
        let worktree = dir.path().join("linked");
        if stash_branch == "task" {
            run_git(
                &source,
                &["worktree", "add", "-q", worktree.to_str().unwrap(), "task"],
            );
        } else {
            run_git(
                &source,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "task",
                    worktree.to_str().unwrap(),
                    stash_branch,
                ],
            );
        }
        let mut record = fixture_record(&source, &worktree);
        record.branch = "task".to_string();
        record.base_ref = "HEAD".to_string();
        let safety = safety_report(&record).unwrap();
        assert_eq!(safety.safe, !blocked, "{case}: {:?}", safety.reasons);
        let stash_reason = safety
            .reasons
            .iter()
            .find(|reason| reason.starts_with("stash entry belongs to this worktree:"));
        assert_eq!(stash_reason.is_some(), blocked, "{case}");
        if let Some(reason) = stash_reason {
            assert!(reason.contains("stash@{0}"), "{reason}");
            assert!(reason.contains(case), "{reason}");
        }
        let branch_cleanup = branch_cleanup_unknown(&record, "test".to_string());
        let reasons =
            store_ops::cleanup_skip_reasons(&record, &safety, &branch_cleanup, false, false, &[]);
        assert_eq!(
            reasons.iter().any(|reason| reason.contains("stash@{0}")),
            blocked,
            "{case}"
        );
    }
}

#[test]
fn linked_worktree_root_proof_rejects_untrusted_git_metadata() {
    let child =
        crate::test_support::harness_test_name(module_path!(), "linked_worktree_root_proof_child");
    let path = homeboy_engine_primitives::command_path::runner_tool_path(None, None)
        .expect("system Git tool path");
    // Fixture setup and all three rev-parse probes inherit their process's
    // environment. The release_download timeout test shadows Git on PATH with
    // a sleeping script that can succeed with empty stdout; push_transport's
    // rewrite tests inject GIT_CONFIG_COUNT and its key/value slots.
    let output = crate::test_support::run_child_test(
        std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", &child, "--ignored"])
            .current_dir("/")
            .env_clear()
            .env("PATH", path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1"),
        &child,
    );
    assert!(
        output.status.success(),
        "linked-worktree proof fixture failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "runs under the parent test with an isolated Git environment"]
fn linked_worktree_root_proof_child() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let primary = temporary.path().join("primary");
    initialize_git_repository(&primary);

    let linked = temporary.path().join("linked");
    run_git(
        &primary,
        &[
            "worktree",
            "add",
            "--detach",
            linked.to_str().expect("linked path"),
            "HEAD",
        ],
    );
    assert_eq!(
        verify_linked_worktree_root(&linked).expect("registered detached worktree"),
        linked.canonicalize().expect("canonical linked worktree")
    );

    let forged = temporary.path().join("forged");
    std::fs::create_dir(&forged).expect("create forged checkout");
    std::fs::write(forged.join(".git"), "gitdir: ../missing\n").expect("write forged gitfile");
    assert!(verify_linked_worktree_root(&forged).is_err());

    let submodule_source = temporary.path().join("submodule-source");
    initialize_git_repository(&submodule_source);
    run_git(
        &primary,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            submodule_source.to_str().expect("submodule source path"),
            "submodule",
        ],
    );
    assert!(verify_linked_worktree_root(&primary.join("submodule")).is_err());

    let separate = temporary.path().join("separate-primary");
    let separate_git_dir = temporary.path().join("separate-git-dir");
    let output = std::process::Command::new("git")
        .args([
            "init",
            "-q",
            "--separate-git-dir",
            separate_git_dir.to_str().expect("separate git directory"),
            separate.to_str().expect("separate primary path"),
        ])
        .current_dir(temporary.path())
        .output()
        .expect("initialize separate-git-dir primary");
    assert!(
        output.status.success(),
        "initialize separate-git-dir primary failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(verify_linked_worktree_root(&separate).is_err());
}

fn fixture_record(source: &Path, worktree: &Path) -> TaskWorktreeRecord {
    TaskWorktreeRecord {
        id: "fixture@task".to_string(),
        component_id: "fixture".to_string(),
        source_checkout: source.to_string_lossy().to_string(),
        worktree_path: worktree.to_string_lossy().to_string(),
        branch: "task".to_string(),
        base_ref: "HEAD".to_string(),
        workspace_identity: Some(
            task_worktree_workspace_identity("fixture", "fixture@task").unwrap(),
        ),
        task_url: Some("https://example.com/task".to_string()),
        run_id: None,
        cleanup_policy: CleanupPolicy::RemoveWhenSafe,
        terminal_disposition: None,
        branch_cleanup_intent: BranchCleanupIntent::DeleteWhenMerged,
        created_at: "2026-01-01T00:00:00Z".to_string(),
        state: TaskWorktreeState::Active,
        lifecycle_revision: 0,
        terminal_workspace_authority: None,
    }
}

/// Give `record` the stable handle `id`, with the persisted identity that handle
/// and its component derive.
fn rebind_handle(record: &mut TaskWorktreeRecord, id: impl Into<String>) {
    record.id = id.into();
    record.workspace_identity =
        Some(task_worktree_workspace_identity(&record.component_id, &record.id).unwrap());
}

fn succeeded_record(source: &Path, worktree: &Path) -> TaskWorktreeRecord {
    let mut record = fixture_record(source, worktree);
    record.run_id = Some("completed-owner".to_string());
    record.terminal_disposition = Some("succeeded".to_string());
    record.lifecycle_revision = 1;
    record
}

fn exact_terminal_proof(record: &TaskWorktreeRecord) -> TerminalWorkspaceAuthorityProof {
    let authority_set = vec!["controller".to_string()];
    TerminalWorkspaceAuthorityProof {
        schema: TERMINAL_WORKSPACE_AUTHORITY_SCHEMA.to_string(),
        capability: TERMINAL_WORKSPACE_AUTHORITY_CAPABILITY.to_string(),
        capability_version: 1,
        workspace: record.effective_workspace_identity().expect("identity"),
        task_worktree_id: record.id.clone(),
        manifest_revision: record.lifecycle_revision,
        run_id: record.run_id.clone(),
        controller_state: "Succeeded".to_string(),
        controller_version: 1,
        accepted_runner_id: None,
        accepted_runner_job_id: None,
        authority_set_fingerprint: authority_set_fingerprint(&authority_set),
        authority_set,
        observations: vec![TerminalWorkspaceAuthorityObservation {
            authority: "controller".to_string(),
            capability: TERMINAL_WORKSPACE_AUTHORITY_CAPABILITY.to_string(),
            capability_version: 1,
            status: "terminal".to_string(),
            evidence: "succeeded".to_string(),
            run_id: record.run_id.clone(),
            runner_job_id: None,
        }],
        issued_evidence: vec![match record.run_id.as_deref() {
            Some(run_id) => format!("controller-run:{run_id}"),
            None => "controller-no-run-id".to_string(),
        }],
    }
}

#[test]
fn terminal_authority_proof_requires_exact_run_terminal_state_and_complete_unique_authorities() {
    let temporary = tempfile::tempdir().expect("temporary paths");
    let mut record = fixture_record(temporary.path(), temporary.path());
    record.run_id = Some("run-a".to_string());
    let proof = exact_terminal_proof(&record);
    assert!(proof.exact_for(&record, Some("run-a")));
    assert!(!proof.exact_for(&record, Some("run-b")));
    assert!(!proof.exact_for(&record, None));

    let mut active = proof.clone();
    active.controller_state = "Running".to_string();
    assert!(!active.exact_for(&record, Some("run-a")));
    let mut wrong_capability = proof.clone();
    wrong_capability.observations[0].capability = "other".to_string();
    assert!(!wrong_capability.exact_for(&record, Some("run-a")));
    let mut duplicate = proof.clone();
    duplicate
        .observations
        .push(duplicate.observations[0].clone());
    assert!(!duplicate.exact_for(&record, Some("run-a")));
    let mut missing = proof.clone();
    missing.observations.clear();
    assert!(!missing.exact_for(&record, Some("run-a")));
    let mut extra = proof.clone();
    extra.authority_set.push("runner-a".to_string());
    extra.authority_set_fingerprint = authority_set_fingerprint(&extra.authority_set);
    assert!(!extra.exact_for(&record, Some("run-a")));

    let no_run_record = fixture_record(temporary.path(), temporary.path());
    let no_run_proof = exact_terminal_proof(&no_run_record);
    assert!(no_run_proof.exact_for(&no_run_record, None));
    assert!(!no_run_proof.exact_for(&no_run_record, Some("run-a")));
}

fn terminal_claim() -> crate::workspace_claim::WorkspaceClaim {
    crate::workspace_claim::WorkspaceClaim {
        schema: crate::workspace_claim::WORKSPACE_CLAIM_SCHEMA.to_string(),
        protocol: crate::workspace_claim::WorkspaceClaimProtocol::current(),
        workspace: WorkspaceIdentity::new("task-worktree", "fixture/fixture@task").unwrap(),
        lifecycle_revision: 1,
        token: "test-fence".to_string(),
        expires_at_ms: u64::MAX,
    }
}

struct FixedLivenessAuthority(WorktreeLivenessAuthority);

impl WorktreeReconciliationAuthority for FixedLivenessAuthority {
    fn acquire(
        &self,
        _: &TaskWorktreeRecord,
        _: std::time::Instant,
    ) -> Result<WorktreeLivenessAuthority> {
        Ok(self.0.clone())
    }

    fn validate(
        &self,
        _: &TaskWorktreeRecord,
        _: &crate::workspace_claim::WorkspaceClaim,
        _: std::time::Instant,
    ) -> Result<bool> {
        Ok(true)
    }

    fn ready_to_commit(&self, _: &crate::workspace_claim::WorkspaceClaim) -> bool {
        true
    }
}

struct FailingReleaseAuthority;

impl WorktreeReconciliationAuthority for FailingReleaseAuthority {
    fn acquire(
        &self,
        _: &TaskWorktreeRecord,
        _: std::time::Instant,
    ) -> Result<WorktreeLivenessAuthority> {
        Ok(WorktreeLivenessAuthority::Terminal {
            claim: terminal_claim(),
            provenance: "terminal claim with failed release".to_string(),
        })
    }

    fn validate(
        &self,
        _: &TaskWorktreeRecord,
        _: &crate::workspace_claim::WorkspaceClaim,
        _: std::time::Instant,
    ) -> Result<bool> {
        Ok(true)
    }

    fn release(
        &self,
        _: &crate::workspace_claim::WorkspaceClaim,
        _: std::time::Instant,
    ) -> Result<()> {
        Err(Error::internal_unexpected("test authority release failed"))
    }
}

/// A remote claim authority is configured: records it names hold a remote
/// claim and must be preserved without acquisition; every other record is
/// locally provable and reconciles under a controller-local claim.
struct RemoteClaimAuthority {
    remote_claimed: Vec<String>,
    acquired: std::sync::Mutex<Vec<String>>,
}

impl RemoteClaimAuthority {
    fn new(remote_claimed: &[&str]) -> Self {
        Self {
            remote_claimed: remote_claimed.iter().map(|id| id.to_string()).collect(),
            acquired: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl WorktreeReconciliationAuthority for RemoteClaimAuthority {
    fn local_refusal(&self, record: &TaskWorktreeRecord) -> Option<WorktreeAuthorityRefusal> {
        self.remote_claimed
            .contains(&record.id)
            .then(|| WorktreeAuthorityRefusal {
                reason: MissingActiveWorktreeReason::RemoteClaimReleaseUnsupported,
                detail: "owning run was dispatched to a runner that may hold a workspace claim"
                    .to_string(),
            })
    }

    fn acquire(
        &self,
        record: &TaskWorktreeRecord,
        _: std::time::Instant,
    ) -> Result<WorktreeLivenessAuthority> {
        assert!(
            !self.remote_claimed.contains(&record.id),
            "a remote-claimed record must never acquire a reconciliation claim"
        );
        self.acquired.lock().unwrap().push(record.id.clone());
        let mut claim = terminal_claim();
        claim.workspace = record.effective_workspace_identity().unwrap();
        Ok(WorktreeLivenessAuthority::Terminal {
            claim,
            provenance: "controller-local terminal run and workspace reconciliation claim"
                .to_string(),
        })
    }

    fn validate(
        &self,
        _: &TaskWorktreeRecord,
        _: &crate::workspace_claim::WorkspaceClaim,
        _: std::time::Instant,
    ) -> Result<bool> {
        Ok(true)
    }

    fn ready_to_commit(&self, _: &crate::workspace_claim::WorkspaceClaim) -> bool {
        true
    }
}

struct RestoreAuthority(PathBuf);

impl WorktreeReconciliationAuthority for RestoreAuthority {
    fn acquire(
        &self,
        _: &TaskWorktreeRecord,
        _: std::time::Instant,
    ) -> Result<WorktreeLivenessAuthority> {
        fs::create_dir_all(&self.0).unwrap();
        Ok(WorktreeLivenessAuthority::Terminal {
            claim: terminal_claim(),
            provenance: "test authority restored the workspace".to_string(),
        })
    }

    fn validate(
        &self,
        _: &TaskWorktreeRecord,
        _: &crate::workspace_claim::WorkspaceClaim,
        _: std::time::Instant,
    ) -> Result<bool> {
        Ok(true)
    }
}

struct CountingAuthority(std::sync::atomic::AtomicUsize);

impl WorktreeReconciliationAuthority for CountingAuthority {
    fn acquire(
        &self,
        _: &TaskWorktreeRecord,
        _: std::time::Instant,
    ) -> Result<WorktreeLivenessAuthority> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(WorktreeLivenessAuthority::Incomplete {
            reason: "test authority must not be called".to_string(),
        })
    }
}

/// Exhausts the apply deadline while acquiring, then records whether the
/// claim release was still granted time to run.
#[derive(Default)]
struct DeadlineAuthority {
    released_with_budget: std::sync::atomic::AtomicBool,
}

impl WorktreeReconciliationAuthority for DeadlineAuthority {
    fn acquire(
        &self,
        _: &TaskWorktreeRecord,
        deadline: std::time::Instant,
    ) -> Result<WorktreeLivenessAuthority> {
        while std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        Ok(WorktreeLivenessAuthority::Terminal {
            claim: terminal_claim(),
            provenance: "authority observed the supplied deadline".to_string(),
        })
    }

    fn release(
        &self,
        _: &crate::workspace_claim::WorkspaceClaim,
        deadline: std::time::Instant,
    ) -> Result<()> {
        self.released_with_budget.store(
            std::time::Instant::now() < deadline,
            std::sync::atomic::Ordering::SeqCst,
        );
        Ok(())
    }
}

#[test]
fn task_worktree_identity_is_path_independent_and_rejects_conflicts() {
    let source = tempfile::tempdir().expect("source");
    let first = fixture_record(source.path(), &source.path().join("one"));
    let second = fixture_record(source.path(), &source.path().join("two"));
    let identity = first
        .effective_workspace_identity()
        .expect("persisted identity");

    assert_eq!(
        identity,
        second
            .effective_workspace_identity()
            .expect("same identity")
    );
    assert_eq!(identity.kind, "task-worktree");
    assert_eq!(identity.locator, "fixture/fixture@task");

    let claim_store = tempfile::tempdir().expect("claim store");
    let claims = crate::workspace_claim::WorkspaceClaimStore::in_data_root(claim_store.path());
    let owner = claims
        .register_owner(identity.clone(), "agent-task-run", 1_000, 1)
        .expect("register task-worktree owner");
    assert_eq!(owner.workspace, identity);
    assert!(claims
        .acquire(
            second
                .effective_workspace_identity()
                .expect("record identity"),
            1_000,
            2
        )
        .is_err());

    let mut conflicting = first;
    conflicting.workspace_identity = Some(
        crate::workspace_claim::WorkspaceIdentity::new("task-worktree", "other/record")
            .expect("identity"),
    );
    assert!(conflicting.effective_workspace_identity().is_err());
}

#[test]
fn ownership_probe_names_the_live_holder_for_a_nested_checkout_path() {
    let data_root = tempfile::tempdir().expect("data root");
    let checkout = tempfile::tempdir().expect("checkout");
    let nested = checkout.path().join("crates/component");
    fs::create_dir_all(&nested).expect("nested component");
    let mut record = fixture_record(checkout.path(), checkout.path());
    record.run_id = Some("ses_live_holder".to_string());
    write_record(&metadata_dir_in_root(data_root.path()), &record).expect("record worktree");
    let claims = crate::workspace_claim::WorkspaceClaimStore::in_data_root(data_root.path());
    claims
        .register_owner(
            record.effective_workspace_identity().expect("identity"),
            "ses_live_holder",
            10_000,
            1_000,
        )
        .expect("register holder");

    let probe = ownership_probe_in_root(&nested, data_root.path(), 2_000)
        .expect("probe succeeds")
        .expect("managed checkout");

    assert_eq!(probe.holder.as_deref(), Some("ses_live_holder"));
    assert_eq!(probe.lifecycle_state, "active");
    assert_eq!(probe.activity, WorktreeLeaseActivity::Live);
    assert!(probe.heartbeat_fresh);
    assert_eq!(probe.lease_expires_at_ms, Some(11_000));
}

fn git_repo() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    run_git(temp.path(), &["init", "-q"]);
    run_git(
        temp.path(),
        &["config", "user.email", "homeboy@example.com"],
    );
    run_git(temp.path(), &["config", "user.name", "Homeboy Test"]);
    fs::write(temp.path().join("README.md"), "initial\n").unwrap();
    run_git(temp.path(), &["add", "."]);
    run_git(temp.path(), &["commit", "-q", "-m", "initial"]);
    temp
}

fn merged_task_branch_with_stale_upstream(source: &Path, worktree: &Path) {
    run_git(
        source,
        &["worktree", "add", "-b", "task", &worktree.to_string_lossy()],
    );
    fs::write(worktree.join("task.txt"), "task\n").unwrap();
    run_git(worktree, &["add", "."]);
    run_git(worktree, &["commit", "-q", "-m", "task"]);
    run_git(source, &["branch", "stale-upstream"]);
    run_git(
        source,
        &["remote", "add", "origin", &source.to_string_lossy()],
    );
    run_git(source, &["fetch", "-q", "origin", "stale-upstream"]);
    run_git(
        source,
        &["branch", "--set-upstream-to=origin/stale-upstream", "task"],
    );
    run_git(source, &["merge", "--no-ff", "-m", "merge task", "task"]);
    run_git(source, &["worktree", "remove", &worktree.to_string_lossy()]);
    assert!(!std::process::Command::new("git")
        .args(["branch", "-d", "task"])
        .current_dir(source)
        .status()
        .unwrap()
        .success());
}

fn registered_create_fixture(home: &Path, id: &str) -> (PathBuf, WorktreeCreateOptions) {
    let parent = home.join("Developer");
    let source = parent.join(id);
    fs::create_dir_all(&source).expect("source directory");
    run_git(&source, &["init", "-q"]);
    run_git(&source, &["config", "user.email", "homeboy@example.com"]);
    run_git(&source, &["config", "user.name", "Homeboy Test"]);
    fs::write(source.join("README.md"), "initial\n").expect("initial file");
    fs::write(source.join("homeboy.json"), format!(r#"{{"id":"{id}"}}"#))
        .expect("component manifest");
    run_git(&source, &["add", "."]);
    run_git(&source, &["commit", "-q", "-m", "initial"]);
    write_component_registration(home, id, &source);
    (
        source,
        WorktreeCreateOptions {
            component_id: id.to_string(),
            branch: "fix/restore".to_string(),
            from: Some("HEAD".to_string()),
            task_url: Some("https://example.com/tasks/restore".to_string()),
            run_id: None,
            cleanup_policy: None,
            require_handoff_freshness: false,
            source_path: None,
        },
    )
}

#[test]
fn create_uses_registered_local_path_regardless_of_caller_cwd() {
    crate::test_support::with_isolated_home(|home| {
        let (source, options) = registered_create_fixture(home.path(), "cwd-fixture");
        let source = source.canonicalize().expect("canonical source");
        let neutral = home.path().join("neutral");
        fs::create_dir_all(&neutral).expect("neutral directory");
        let clone = home.path().join("elsewhere/cwd-fixture");
        fs::create_dir_all(clone.parent().unwrap()).expect("clone parent");
        run_git(
            clone.parent().unwrap(),
            &["clone", "-q", &source.to_string_lossy(), "cwd-fixture"],
        );
        // A matching origin is what makes the general-purpose resolver prefer
        // a different clone in the caller's CWD over the registered checkout.
        run_git(
            &source,
            &["remote", "add", "origin", &source.to_string_lossy()],
        );

        let snapshot = home.path().join("snapshot");
        fs::create_dir_all(&snapshot).expect("snapshot directory");
        fs::copy(source.join("homeboy.json"), snapshot.join("homeboy.json"))
            .expect("snapshot manifest");
        let _snapshot = crate::test_support::EnvVarGuard::set(
            crate::observation::SOURCE_SNAPSHOT_METADATA_ENV,
            serde_json::json!({ "remote_path": snapshot }).to_string(),
        );

        for cwd in [&neutral, &source, &clone, &snapshot] {
            let _cwd = CurrentDirGuard::set(cwd);
            let created = create(options.clone())
                .unwrap_or_else(|error| panic!("create from {}: {}", cwd.display(), error.message));
            assert_eq!(
                PathBuf::from(&created.record.source_checkout),
                source,
                "create from {} must use the registered local_path",
                cwd.display()
            );
        }
    });
}

#[test]
fn create_reports_the_resolved_non_git_source_path() {
    crate::test_support::with_isolated_home(|home| {
        let (source, options) = registered_create_fixture(home.path(), "non-git-fixture");
        fs::remove_dir_all(source.join(".git")).expect("remove Git metadata");
        let _cwd = CurrentDirGuard::set(home.path());
        let error = create(options).expect_err("non-Git source must be rejected");
        assert!(error.message.contains("non-git-fixture"));
        assert!(error.message.contains(source.to_str().unwrap()));
    });
}

#[test]
fn create_branches_from_the_shared_base_when_the_primary_checkout_has_drifted() {
    crate::test_support::with_isolated_home(|home| {
        let parent = home.path().join("Developer");
        let upstream = home.path().join("upstream.git");
        let source = parent.join("drift-fixture");
        fs::create_dir_all(&source).expect("source directory");
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "homeboy@example.com"]);
        run_git(&source, &["config", "user.name", "Homeboy Test"]);
        fs::write(source.join("README.md"), "initial\n").expect("initial file");
        run_git(&source, &["add", "."]);
        run_git(&source, &["commit", "-q", "-m", "initial"]);

        // The shared base advances with work every task must build on.
        fs::create_dir_all(&upstream).expect("upstream directory");
        run_git(&upstream, &["init", "-q", "--bare"]);
        run_git(
            &source,
            &["remote", "add", "origin", &upstream.to_string_lossy()],
        );
        run_git(
            &source,
            &["push", "-q", "-u", "origin", "HEAD:refs/heads/main"],
        );
        run_git(&source, &["branch", "--set-upstream-to=origin/main"]);
        fs::write(source.join("shared.txt"), "shared base work\n").expect("shared file");
        run_git(&source, &["add", "."]);
        run_git(&source, &["commit", "-q", "-m", "shared base work"]);
        run_git(&source, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        let shared_base = crate::git::output_optional(&source, &["rev-parse", "origin/main"])
            .expect("shared base sha");

        // The contributor's own branch then drifts away from that shared base.
        run_git(&source, &["reset", "-q", "--hard", "HEAD~1"]);
        fs::write(source.join("local-only.txt"), "unpushed local work\n").expect("local file");
        run_git(&source, &["add", "."]);
        run_git(&source, &["commit", "-q", "-m", "unpushed local work"]);
        let drifted_head =
            crate::git::output_optional(&source, &["rev-parse", "HEAD"]).expect("drifted head sha");
        assert_ne!(drifted_head, shared_base, "the fixture must actually drift");

        let created = create(WorktreeCreateOptions {
            component_id: source.to_string_lossy().to_string(),
            branch: "fix/drifted-base".to_string(),
            from: Some("main".to_string()),
            task_url: Some("https://example.com/tasks/drift".to_string()),
            run_id: None,
            cleanup_policy: None,
            require_handoff_freshness: false,
            source_path: None,
        })
        .expect("create from a drifted primary checkout");

        let worktree = Path::new(&created.record.worktree_path);
        let worktree_head = crate::git::output_optional(worktree, &["rev-parse", "HEAD"])
            .expect("worktree head sha");
        assert_eq!(
            worktree_head, shared_base,
            "a task worktree starts from the shared base, not the contributor's drift"
        );
        assert!(
            worktree.join("shared.txt").is_file(),
            "shared base work is present in the task worktree"
        );
        assert!(
            !worktree.join("local-only.txt").is_file(),
            "unpushed local work does not leak into a task worktree"
        );
    });
}

#[test]
fn create_accepts_an_existing_repository_path_without_component_registration() {
    crate::test_support::with_isolated_home(|home| {
        let parent = home.path().join("Developer");
        let source = parent.join("repository-fixture");
        fs::create_dir_all(&source).expect("source directory");
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "homeboy@example.com"]);
        run_git(&source, &["config", "user.name", "Homeboy Test"]);
        fs::write(source.join("README.md"), "initial\n").expect("initial file");
        run_git(&source, &["add", "."]);
        run_git(&source, &["commit", "-q", "-m", "initial"]);

        let created = create(WorktreeCreateOptions {
            component_id: source.to_string_lossy().to_string(),
            branch: "fix/repository-path".to_string(),
            from: Some("HEAD".to_string()),
            task_url: Some("https://example.com/tasks/repository-path".to_string()),
            run_id: None,
            cleanup_policy: None,
            require_handoff_freshness: false,
            source_path: None,
        })
        .expect("create from repository path");

        assert_eq!(created.record.component_id, "repository-fixture");
        assert_eq!(created.record.id, "repository-fixture@fix-repository-path");
        assert_eq!(created.record.source_checkout, source.to_string_lossy());
        assert_eq!(
            created.record.worktree_path,
            parent
                .join("repository-fixture@fix-repository-path")
                .to_string_lossy()
        );
        assert_eq!(created.record.branch, "fix/repository-path");
        assert!(Path::new(&created.record.worktree_path).is_dir());
    });
}

/// #15364: a cook whose head branch already exists locally (an operator's
/// branch for the task, not checked out anywhere) adopts it instead of failing
/// `git worktree add -b` with "a branch named ... already exists". A
/// remote-only branch is tracked the same way.
#[test]
fn create_adopts_an_existing_unclaimed_local_or_remote_only_branch() {
    for remote_only in [false, true] {
        assert_create_adopts_existing_branch(remote_only);
    }
}

fn assert_create_adopts_existing_branch(remote_only: bool) {
    crate::test_support::with_isolated_home(|home| {
        let parent = home.path().join("Developer");
        let source = parent.join("adopt-fixture");
        fs::create_dir_all(&source).expect("source directory");
        run_git(&source, &["init", "-q", "-b", "main"]);
        run_git(&source, &["config", "user.email", "homeboy@example.com"]);
        run_git(&source, &["config", "user.name", "Homeboy Test"]);
        fs::write(source.join("README.md"), "initial\n").expect("initial file");
        run_git(&source, &["add", "."]);
        run_git(&source, &["commit", "-q", "-m", "initial"]);
        // An existing branch carrying the operator's work, not checked out.
        run_git(&source, &["branch", "refactor/existing"]);
        run_git(&source, &["checkout", "-q", "refactor/existing"]);
        fs::write(source.join("work.txt"), "operator work\n").expect("work");
        run_git(&source, &["add", "."]);
        run_git(&source, &["commit", "-q", "-m", "operator work"]);
        let branch_head = git::run_git(&source, &["rev-parse", "HEAD"], "head")
            .unwrap()
            .trim()
            .to_string();
        run_git(&source, &["checkout", "-q", "main"]);
        if remote_only {
            let remote = home.path().join("remote.git");
            run_git(&source, &["init", "--bare", remote.to_str().unwrap()]);
            run_git(
                &source,
                &["remote", "add", "origin", remote.to_str().unwrap()],
            );
            run_git(&source, &["push", "origin", "main", "refactor/existing"]);
            run_git(&source, &["branch", "-D", "refactor/existing"]);
        }

        let created = create(WorktreeCreateOptions {
            component_id: source.to_string_lossy().to_string(),
            branch: "refactor/existing".to_string(),
            from: Some("main".to_string()),
            task_url: None,
            run_id: None,
            cleanup_policy: None,
            require_handoff_freshness: false,
            source_path: None,
        })
        .expect("adopt the existing branch");

        let path = PathBuf::from(&created.record.worktree_path);
        assert_eq!(created.record.branch, "refactor/existing");
        assert_eq!(
            git::run_git(&path, &["rev-parse", "HEAD"], "head")
                .unwrap()
                .trim(),
            branch_head,
            "the operator's commits are kept"
        );
        assert!(path.join("work.txt").is_file());
        if remote_only {
            assert_eq!(
                git::run_git(&path, &["rev-parse", "HEAD"], "head").unwrap(),
                git::run_git(
                    &source,
                    &["rev-parse", "origin/refactor/existing"],
                    "remote head"
                )
                .unwrap(),
            );
            assert_eq!(
                git::run_git(
                    &path,
                    &["rev-parse", "--abbrev-ref", "@{upstream}"],
                    "upstream"
                )
                .unwrap()
                .trim(),
                "origin/refactor/existing",
            );
            assert_eq!(created.record.base_ref, "main");
        }
        assert_eq!(
            git::run_git(&path, &["branch", "--show-current"], "branch")
                .unwrap()
                .trim(),
            "refactor/existing"
        );
    });
}

/// CI has no component registry and runs from wherever the job happens to be,
/// so a caller that already resolved a component must be able to create its
/// worktree from that checkout. An unregistered monorepo component, named by
/// id alone, is only reachable through `source_path` (#14952).
#[test]
fn create_resolves_an_unregistered_component_from_its_source_path() {
    crate::test_support::with_isolated_home(|home| {
        let parent = home.path().join("Developer");
        let source = parent.join("monorepo");
        let package = source.join("packages").join("example");
        fs::create_dir_all(&package).expect("package directory");
        run_git(&source, &["init", "-q", "-b", "main"]);
        run_git(&source, &["config", "user.email", "homeboy@example.com"]);
        run_git(&source, &["config", "user.name", "Homeboy Test"]);
        fs::write(
            package.join("homeboy.json"),
            "{\"id\":\"example-package\"}\n",
        )
        .expect("component config");
        run_git(&source, &["add", "."]);
        run_git(&source, &["commit", "-q", "-m", "initial"]);

        let options = |source_path: Option<String>| WorktreeCreateOptions {
            component_id: "example-package".to_string(),
            branch: "release-example".to_string(),
            from: Some("HEAD".to_string()),
            task_url: None,
            run_id: None,
            cleanup_policy: None,
            require_handoff_freshness: false,
            source_path,
        };

        // Run from a directory unrelated to the checkout, as a CI job may.
        let unrelated = home.path().join("elsewhere");
        fs::create_dir_all(&unrelated).expect("unrelated directory");
        let previous = std::env::current_dir().expect("current dir");
        std::env::set_current_dir(&unrelated).expect("enter unrelated directory");

        let by_id_alone = create(options(None));
        let with_source = create(options(Some(package.to_string_lossy().to_string())));

        std::env::set_current_dir(previous).expect("restore current dir");

        let error = by_id_alone.expect_err("an unregistered id alone cannot be resolved");
        assert_eq!(error.code.as_str(), "component.not_found");

        let created = with_source.expect("create from the resolved source path");
        assert_eq!(created.record.component_id, "example-package");
        assert_eq!(
            Path::new(&created.record.source_checkout)
                .canonicalize()
                .expect("source checkout"),
            source.canonicalize().expect("repository root"),
            "the worktree is a checkout of the whole repository"
        );
        assert!(Path::new(&created.record.worktree_path)
            .join("packages/example/homeboy.json")
            .is_file());
    });
}

#[test]
fn import_records_an_exact_existing_worktree_without_changing_git_and_replays_idempotently() {
    crate::test_support::with_isolated_home(|home| {
        let (source, _) = registered_create_fixture(home.path(), "import-fixture");
        let branch = "fix/import";
        let handle = "import-fixture@fix-import";
        let path = source.parent().expect("source parent").join(handle);
        run_git(
            &source,
            &[
                "worktree",
                "add",
                "-b",
                branch,
                &path.to_string_lossy(),
                "HEAD",
            ],
        );
        let head_before = git::run_git(&path, &["rev-parse", "HEAD"], "git head").unwrap();
        let status_before = git::run_git(&path, &["status", "--porcelain"], "git status").unwrap();
        let options = WorktreeImportOptions {
            component_id: "import-fixture".to_string(),
            handle: handle.to_string(),
            path: path.display().to_string(),
            branch: branch.to_string(),
            base_ref: "HEAD~0".to_string(),
            task_url: Some("https://example.com/tasks/import".to_string()),
            owner_run_ref: Some("run-import".to_string()),
            cleanup_policy: CleanupPolicy::PreserveOnFailure,
            created_at: Some("2026-01-02T03:04:05Z".to_string()),
        };

        let imported = import(options.clone()).expect("import exact worktree");
        let replay = import(options).expect("replay exact import");

        assert!(imported.imported);
        assert!(!replay.imported);
        assert_eq!(replay.record, imported.record);
        assert_eq!(imported.record.created_at, "2026-01-02T03:04:05Z");
        assert_eq!(imported.record.run_id.as_deref(), Some("run-import"));
        assert_eq!(
            list()
                .expect("list imported worktree")
                .worktrees
                .into_iter()
                .find(|record| record.id == handle)
                .expect("imported record is listed"),
            imported.record
        );
        assert_eq!(
            status(handle).expect("status imported worktree").record,
            imported.record
        );
        assert_eq!(
            git::run_git(&path, &["rev-parse", "HEAD"], "git head").unwrap(),
            head_before
        );
        assert_eq!(
            git::run_git(&path, &["status", "--porcelain"], "git status").unwrap(),
            status_before
        );

        let finalized = finalize_provider_lifecycle(
            handle,
            "run-import",
            crate::worktree_provider::WorktreeTerminalDisposition::Failed,
        )
        .expect("finalize imported worktree");
        assert_eq!(finalized.terminal_disposition.as_deref(), Some("failed"));
        let cleanup = cleanup(WorktreeCleanupOptions {
            force: false,
            dry_run: true,
            cleanup_branches: false,
            allow_unmerged_branches: false,
            reaper: None,
        })
        .expect("preview imported worktree cleanup");
        assert!(cleanup.dry_run);
        assert!(path.exists(), "cleanup preview must preserve the worktree");
    });
}

#[test]
fn import_refuses_primary_mismatched_handle_and_conflicting_replay() {
    crate::test_support::with_isolated_home(|home| {
        let (source, _) = registered_create_fixture(home.path(), "import-conflict");
        let branch = "fix/import";
        let handle = "import-conflict@fix-import";
        let path = source.parent().expect("source parent").join(handle);
        run_git(
            &source,
            &[
                "worktree",
                "add",
                "-b",
                branch,
                &path.to_string_lossy(),
                "HEAD",
            ],
        );
        let options = WorktreeImportOptions {
            component_id: "import-conflict".to_string(),
            handle: handle.to_string(),
            path: path.display().to_string(),
            branch: branch.to_string(),
            base_ref: "HEAD".to_string(),
            task_url: None,
            owner_run_ref: Some("run-import".to_string()),
            cleanup_policy: CleanupPolicy::RemoveWhenSafe,
            created_at: None,
        };

        let mut primary = options.clone();
        primary.path = source.display().to_string();
        assert!(import(primary).is_err());
        let mut wrong_handle = options.clone();
        wrong_handle.handle = "import-conflict@wrong".to_string();
        assert!(import(wrong_handle).is_err());
        let mut malformed = options.clone();
        malformed.created_at = Some("not-a-timestamp".to_string());
        assert!(import(malformed).is_err());
        import(options.clone()).expect("initial import");
        let mut conflicting = options;
        conflicting.base_ref = "origin/main".to_string();
        assert!(import(conflicting).is_err());
    });
}

#[test]
fn finalization_is_owner_bound_idempotent_conflict_safe_and_never_cleans_up() {
    crate::test_support::with_isolated_home(|home| {
        let (_, mut options) = registered_create_fixture(home.path(), "finalize-fixture");
        options.run_id = Some("run-finalize".to_string());
        let created = create(options).expect("create task worktree");
        let path = PathBuf::from(&created.record.worktree_path);

        assert!(finalize_provider_lifecycle(
            &created.record.id,
            "wrong-owner",
            crate::worktree_provider::WorktreeTerminalDisposition::Failed,
        )
        .is_err());
        let finalized = finalize_provider_lifecycle(
            &created.record.id,
            "run-finalize",
            crate::worktree_provider::WorktreeTerminalDisposition::Failed,
        )
        .expect("finalize worktree");
        let replay = finalize_provider_lifecycle(
            &created.record.id,
            "run-finalize",
            crate::worktree_provider::WorktreeTerminalDisposition::Failed,
        )
        .expect("replay finalization");

        assert_eq!(replay, finalized);
        assert_eq!(finalized.lifecycle_revision, 1);
        assert_eq!(finalized.terminal_disposition.as_deref(), Some("failed"));
        assert_eq!(
            finalized.state,
            TaskWorktreeState::Terminal,
            "finalization with no live owner leaves active"
        );
        assert_eq!(finalized.cleanup_policy, CleanupPolicy::PreserveOnFailure);
        assert!(path.exists(), "finalization must not clean up the worktree");
        assert!(finalize_provider_lifecycle(
            &created.record.id,
            "run-finalize",
            crate::worktree_provider::WorktreeTerminalDisposition::Succeeded,
        )
        .is_err());
    });
}

#[test]
fn default_ownerless_create_remains_eligible_for_safe_cleanup() {
    crate::test_support::with_isolated_home(|home| {
        let (_, options) = registered_create_fixture(home.path(), "ownerless-cleanup");
        let created = create(options).expect("create ownerless task worktree");
        let path = PathBuf::from(&created.record.worktree_path);
        assert_eq!(created.record.run_id, None);
        assert_eq!(created.record.terminal_disposition, None);
        assert_eq!(created.record.cleanup_policy, CleanupPolicy::RemoveWhenSafe);

        let output = cleanup(WorktreeCleanupOptions {
            force: false,
            dry_run: false,
            cleanup_branches: false,
            allow_unmerged_branches: false,
            reaper: None,
        })
        .expect("clean up ownerless task worktree");

        assert_eq!(output.counts.removed, 1);
        assert_eq!(output.counts.skipped, 0);
        assert!(!path.exists());
    });
}

#[test]
fn owned_remove_when_safe_worktree_requires_succeeded_terminal_finalization() {
    let data_root = tempfile::tempdir().unwrap();
    let source = git_repo();
    let worktree = sibling_worktree_path(source.path(), "owned-nonterminal-cleanup");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "owned-nonterminal-cleanup",
            &worktree.to_string_lossy(),
        ],
    );
    let store = data_root.path().join("task-worktrees");
    let mut record = fixture_record(source.path(), &worktree);
    record.run_id = Some("lifecycle-owner".to_string());
    write_record(&store, &record).unwrap();

    for terminal_disposition in [None, Some("failed".to_string())] {
        record.terminal_disposition = terminal_disposition;
        write_record(&store, &record).unwrap();
        let output = cleanup_with_store(
            WorktreeCleanupOptions {
                force: true,
                dry_run: false,
                cleanup_branches: false,
                allow_unmerged_branches: false,
                reaper: None,
            },
            &store,
        )
        .unwrap();

        assert_eq!(output.counts.removed, 0);
        assert_eq!(output.counts.skipped, 1);
        assert!(output.skipped[0].reasons.iter().any(|reason| {
            reason.contains("explicit succeeded finalization from lifecycle owner")
        }));
        assert!(worktree.exists());
    }
}

#[test]
fn owned_worktree_survives_push_and_pr_boundary_until_finalization_and_cwd_exit() {
    crate::test_support::with_isolated_home(|home| {
        let developer = home.path().join("Developer");
        let remote = home.path().join("remote.git");
        let source = developer.join("lifecycle-fixture");
        fs::create_dir_all(&developer).expect("developer directory");
        fs::create_dir_all(&remote).expect("remote directory");
        run_git(&remote, &["init", "--bare", "-q"]);
        run_git(
            &developer,
            &[
                "clone",
                "-q",
                &remote.to_string_lossy(),
                "lifecycle-fixture",
            ],
        );
        run_git(&source, &["config", "user.email", "homeboy@example.com"]);
        run_git(&source, &["config", "user.name", "Homeboy Test"]);
        fs::write(source.join("README.md"), "initial\n").expect("initial file");
        fs::write(source.join("homeboy.json"), r#"{"id":"lifecycle-fixture"}"#)
            .expect("component manifest");
        run_git(&source, &["add", "."]);
        run_git(&source, &["commit", "-q", "-m", "initial"]);
        run_git(&source, &["branch", "-M", "main"]);
        run_git(&source, &["push", "-q", "-u", "origin", "main"]);
        write_component_registration(home.path(), "lifecycle-fixture", &source);

        let owner = "cook-lifecycle-attempt-1";
        let created = create(WorktreeCreateOptions {
            component_id: "lifecycle-fixture".to_string(),
            branch: "fix/lifecycle".to_string(),
            from: Some("main".to_string()),
            task_url: Some("https://github.com/Extra-Chill/homeboy/issues/13971".to_string()),
            run_id: Some(owner.to_string()),
            cleanup_policy: Some(CleanupPolicy::RemoveWhenSafe),
            require_handoff_freshness: false,
            source_path: None,
        })
        .expect("owned worktree");
        let path = PathBuf::from(&created.record.worktree_path);
        fs::write(path.join("fix.txt"), "fixed\n").expect("task change");
        run_git(&path, &["add", "."]);
        run_git(&path, &["commit", "-q", "-m", "fix lifecycle"]);
        {
            let _cwd = CurrentDirGuard::set(&path);
            run_git(&path, &["push", "-q", "-u", "origin", "fix/lifecycle"]);

            let active_status = status(&created.record.id).expect("active owned status");
            assert!(
                active_status
                    .safety
                    .expect("active record safety")
                    .reasons
                    .iter()
                    .any(|reason| reason.contains("live current working directory")),
                "active lookup must report why the caller workspace cannot be removed"
            );
            let before_pr = cleanup(WorktreeCleanupOptions {
                force: true,
                dry_run: false,
                cleanup_branches: false,
                allow_unmerged_branches: false,
                reaper: None,
            })
            .expect("cleanup before PR creation");
            assert_eq!(before_pr.counts.removed, 0);
            assert!(before_pr.skipped[0]
                .reasons
                .iter()
                .any(|reason| reason.contains("explicit succeeded finalization")));
            assert!(path.exists(), "a clean push is not terminal owner evidence");

            let bin = home.path().join("bin");
            fs::create_dir(&bin).expect("fake gh bin");
            let gh_log = home.path().join("gh-cwd.log");
            let fake_gh = bin.join("gh");
            homeboy_test_support::write_executable(
                &fake_gh,
                r#"#!/bin/sh
if [ "$1 $2" = "pr create" ]; then
  test -d "$PWD" || exit 2
  pwd > "$HOMEBOY_FAKE_GH_CWD_LOG"
  printf '%s\n' 'https://github.com/example/lifecycle-fixture/pull/13971'
fi
"#,
                0o755,
            )
            .expect("write fake gh");

            let mut command_path = std::ffi::OsString::from(bin.as_os_str());
            command_path.push(":");
            command_path.push(std::env::var_os("PATH").unwrap_or_default());
            let _path_env = crate::test_support::EnvVarGuard::set("PATH", command_path);
            let _gh_log_env =
                crate::test_support::EnvVarGuard::set("HOMEBOY_FAKE_GH_CWD_LOG", &gh_log);
            fs::write(
                home.path()
                    .join(".config/homeboy/components/lifecycle-fixture.json"),
                serde_json::json!({
                    "local_path": source,
                    "remote_path": "wp-content/plugins/lifecycle-fixture",
                    "remote_url": "https://github.com/example/lifecycle-fixture.git"
                })
                .to_string(),
            )
            .expect("GitHub component registration");

            let pr = crate::git::pr_create(
                Some("lifecycle-fixture"),
                crate::git::PrCreateOptions {
                    base: "main".to_string(),
                    head: "fix/lifecycle".to_string(),
                    title: "Fix lifecycle".to_string(),
                    body: "Lifecycle fixture".to_string(),
                    draft: false,
                    path: Some(path.display().to_string()),
                },
            )
            .expect("create PR through fake gh");
            assert_eq!(pr.number, Some(13971));
            assert_eq!(
                PathBuf::from(fs::read_to_string(&gh_log).expect("fake gh cwd").trim()),
                path.canonicalize().expect("canonical worktree")
            );
            assert!(
                path.exists(),
                "PR creation must retain its caller workspace"
            );

            finalize_provider_lifecycle(
                &created.record.id,
                owner,
                crate::worktree_provider::WorktreeTerminalDisposition::Succeeded,
            )
            .expect("explicit terminal owner finalization");
            let finalized_status = status(&created.record.id).expect("finalized status");
            assert_eq!(finalized_status.record.run_id.as_deref(), Some(owner));
            assert_eq!(
                finalized_status.record.terminal_disposition.as_deref(),
                Some("succeeded")
            );
            assert_eq!(finalized_status.record.lifecycle_revision, 1);

            let direct_remove = remove(WorktreeRemoveOptions {
                id: created.record.id.clone(),
                force: true,
                cleanup_branch: false,
                allow_unmerged_branch: false,
                reason: None,
                reaper: None,
            })
            .expect_err("forced direct removal cannot remove the caller cwd");
            assert!(direct_remove
                .message
                .contains("live current working directory"));
            let live_cwd = cleanup(WorktreeCleanupOptions {
                force: true,
                dry_run: false,
                cleanup_branches: false,
                allow_unmerged_branches: false,
                reaper: None,
            })
            .expect("cleanup while caller cwd is live");
            assert_eq!(live_cwd.counts.removed, 0);
            assert!(live_cwd.skipped[0]
                .reasons
                .iter()
                .any(|reason| reason.contains("live current working directory")));
            assert!(path.exists());
        }

        let after_cwd_exit = cleanup(WorktreeCleanupOptions {
            force: false,
            dry_run: false,
            cleanup_branches: false,
            allow_unmerged_branches: false,
            reaper: None,
        })
        .expect("cleanup after terminal finalization and cwd exit");
        assert_eq!(after_cwd_exit.counts.removed, 1);
        assert!(!path.exists());
    });
}

#[test]
fn create_restores_missing_active_record_from_an_unclaimed_existing_branch() {
    crate::test_support::with_isolated_home(|home| {
        let (source, options) = registered_create_fixture(home.path(), "restore-fixture");
        let created = create(options.clone()).expect("create task worktree");
        let path = PathBuf::from(&created.record.worktree_path);
        run_git(&source, &["worktree", "remove", &path.to_string_lossy()]);

        let restored = create(options).expect("restore task worktree");

        let reconciliation = restored.reconciliation.expect("restore evidence");
        assert_eq!(reconciliation.action, WorktreeCreateAction::Restored);
        assert_eq!(reconciliation.previous.git_registration, "missing");
        assert_eq!(reconciliation.current.git_registration, "registered");
        assert!(path.exists());
        assert_eq!(
            git::run_git(&path, &["branch", "--show-current"], "git branch")
                .unwrap()
                .trim(),
            "fix/restore"
        );
    });
}

#[test]
fn create_recreates_missing_recorded_branch_from_recorded_base() {
    crate::test_support::with_isolated_home(|home| {
        let (source, mut options) = registered_create_fixture(home.path(), "missing-branch");
        let created = create(options.clone()).unwrap();
        let path = PathBuf::from(&created.record.worktree_path);
        let base = git::run_git(&path, &["rev-parse", "HEAD"], "base").unwrap();
        run_git(&source, &["worktree", "remove", &path.to_string_lossy()]);
        run_git(&source, &["branch", "-D", &options.branch]);
        options.from = Some("does-not-exist".into());
        let restored = create(options).expect("restore using record rather than caller input");
        assert_eq!(restored.record, created.record);
        assert_eq!(
            git::run_git(&path, &["rev-parse", "HEAD"], "head").unwrap(),
            base
        );
    });
}

#[test]
fn create_recreates_missing_recorded_branch_from_surviving_remote_head() {
    crate::test_support::with_isolated_home(|home| {
        let (source, options) = registered_create_fixture(home.path(), "missing-remote-branch");
        let created = create(options.clone()).unwrap();
        let path = PathBuf::from(&created.record.worktree_path);
        fs::write(path.join("candidate.txt"), "candidate").unwrap();
        run_git(&path, &["add", "."]);
        run_git(&path, &["commit", "-m", "candidate"]);
        let head = git::run_git(&path, &["rev-parse", "HEAD"], "head").unwrap();
        run_git(
            &source,
            &[
                "update-ref",
                &format!("refs/remotes/origin/{}", options.branch),
                head.trim(),
            ],
        );
        run_git(&source, &["worktree", "remove", &path.to_string_lossy()]);
        run_git(&source, &["branch", "-D", &options.branch]);
        create(options).expect("restore remote head");
        assert_eq!(
            git::run_git(&path, &["rev-parse", "HEAD"], "head").unwrap(),
            head
        );
    });
}

#[test]
fn create_returns_existing_matching_task_worktree_idempotently() {
    crate::test_support::with_isolated_home(|home| {
        let (_, options) = registered_create_fixture(home.path(), "existing-fixture");
        let created = create(options.clone()).expect("create task worktree");
        let existing = create(options).expect("reuse task worktree");

        assert_eq!(existing.record, created.record);
        assert!(created.reconciliation.is_none());
        assert!(existing.reconciliation.is_none());
    });
}

fn local_branch_present(source: &Path, branch: &str) -> bool {
    git::run_git(
        source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
        "git show-ref",
    )
    .is_ok()
}

fn remove_for_recreate(id: &str, cleanup_branch: bool) -> WorktreeRemoveOutput {
    remove(WorktreeRemoveOptions {
        id: id.to_string(),
        force: true,
        cleanup_branch,
        allow_unmerged_branch: false,
        reason: Some("recreate fixture".to_string()),
        reaper: None,
    })
    .expect("remove task worktree")
}

fn assert_superseded_recreate(
    removed: &TaskWorktreeRecord,
    recreated: WorktreeCreateOutput,
    branch: &str,
) {
    assert_eq!(recreated.record.id, removed.id);
    assert_eq!(recreated.record.state, TaskWorktreeState::Active);
    assert!(
        recreated.record.lifecycle_revision > removed.lifecycle_revision,
        "successor revision must stay monotonic past the removed record"
    );
    let reconciliation = recreated.reconciliation.expect("supersede evidence");
    assert_eq!(reconciliation.action, WorktreeCreateAction::Superseded);
    assert_eq!(reconciliation.previous.git_registration, "removed");
    assert_eq!(reconciliation.current.git_registration, "registered");
    let path = PathBuf::from(&recreated.record.worktree_path);
    assert!(path.exists());
    assert_eq!(
        git::run_git(&path, &["branch", "--show-current"], "git branch")
            .unwrap()
            .trim(),
        branch
    );
    let status = status(&removed.id).expect("status of recreated handle");
    assert_eq!(status.record.state, TaskWorktreeState::Active);
}

#[test]
fn create_supersedes_a_removed_record_whether_or_not_its_empty_branch_survived() {
    for cleanup_branch in [true, false] {
        crate::test_support::with_isolated_home(|home| {
            let (source, options) = registered_create_fixture(home.path(), "supersede-fixture");
            let created = create(options.clone()).expect("create task worktree");
            let removed = remove_for_recreate(&created.record.id, cleanup_branch);
            assert_eq!(removed.record.state, TaskWorktreeState::Removed);
            assert!(!PathBuf::from(&removed.record.worktree_path).exists());
            assert_eq!(
                local_branch_present(&source, &options.branch),
                !cleanup_branch
            );

            let recreated = create(options).expect("re-create the removed handle");

            assert_superseded_recreate(&removed.record, recreated, "fix/restore");
        });
    }
}

#[test]
fn create_refuses_a_removed_record_whose_path_reappeared() {
    crate::test_support::with_isolated_home(|home| {
        let (_, options) = registered_create_fixture(home.path(), "supersede-path");
        let created = create(options.clone()).expect("create task worktree");
        let removed = remove_for_recreate(&created.record.id, true);
        let path = PathBuf::from(&removed.record.worktree_path);
        fs::create_dir_all(&path).expect("foreign directory at the handle path");
        fs::write(path.join("keep.txt"), "foreign\n").expect("foreign content");

        let error = create(options).expect_err("unproven path must not be adopted");

        assert!(error.message.contains("without a matching active"));
        assert_eq!(
            fs::read_to_string(path.join("keep.txt")).unwrap(),
            "foreign\n"
        );
        assert_eq!(
            status(&removed.record.id).unwrap().record.state,
            TaskWorktreeState::Removed
        );
    });
}

#[test]
fn status_reports_a_removed_record_and_names_an_absent_handle() {
    crate::test_support::with_isolated_home(|home| {
        let (source, options) = registered_create_fixture(home.path(), "status-removed");
        let created = create(options).expect("create task worktree");
        remove_for_recreate(&created.record.id, true);

        let removed = status(&created.record.id).expect("status of removed record");
        assert_eq!(removed.record.state, TaskWorktreeState::Removed);
        assert!(
            removed.safety.is_none(),
            "a removed record owns no checkout"
        );

        // Neither the retired path nor the source checkout is inspected.
        let path = PathBuf::from(&created.record.worktree_path);
        fs::create_dir_all(&path).expect("unrelated directory at the old path");
        fs::rename(&source, home.path().join("moved-source")).expect("move source away");
        let removed = status(&created.record.id).expect("status without its checkouts");
        assert_eq!(removed.record.state, TaskWorktreeState::Removed);

        let absent = status("status-removed@never-created").expect_err("absent handle");
        assert_eq!(absent.code, crate::ErrorCode::ValidationInvalidArgument);
        assert!(absent.message.contains("No task-worktree record exists"));
    });
}

fn add_bare_origin(home: &Path, source: &Path) -> PathBuf {
    let remote = home.join("remote.git");
    fs::create_dir_all(&remote).expect("remote directory");
    run_git(&remote, &["init", "--bare", "-q"]);
    run_git(source, &["branch", "-M", "main"]);
    run_git(
        source,
        &["remote", "add", "origin", &remote.to_string_lossy()],
    );
    run_git(source, &["push", "-q", "-u", "origin", "main"]);
    run_git(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    remote
}

#[test]
fn freshness_required_create_fetches_an_advanced_remote_base() {
    crate::test_support::with_isolated_home(|home| {
        let (source, mut options) = registered_create_fixture(home.path(), "advanced-fixture");
        let remote = add_bare_origin(home.path(), &source);
        let updater = home.path().join("updater");
        run_git(
            home.path(),
            &[
                "clone",
                "-q",
                &remote.to_string_lossy(),
                &updater.to_string_lossy(),
            ],
        );
        run_git(&updater, &["config", "user.email", "homeboy@example.com"]);
        run_git(&updater, &["config", "user.name", "Homeboy Test"]);
        fs::write(updater.join("advanced.txt"), "advanced\n").expect("advanced file");
        run_git(&updater, &["add", "."]);
        run_git(&updater, &["commit", "-q", "-m", "advance remote"]);
        run_git(&updater, &["push", "-q", "origin", "main"]);
        let advanced_sha = git::run_git(&updater, &["rev-parse", "HEAD"], "advanced sha")
            .unwrap()
            .trim()
            .to_string();

        options.from = Some("origin/main".to_string());
        options.require_handoff_freshness = true;
        let created = create(options).expect("create from refreshed base");
        let freshness = created.handoff_freshness.expect("freshness evidence");
        let proof = freshness.proof;

        assert_eq!(freshness.status, "verified");
        assert_eq!(proof.handle, created.record.id);
        assert_eq!(proof.resolved_base_ref, "origin/main");
        assert_eq!(
            proof.remote_default_sha,
            proof.remote_default_advertised_sha
        );
        assert_eq!(proof.resolved_base_sha, advanced_sha);
        assert_eq!(proof.worktree_sha, advanced_sha);
    });
}

#[test]
fn freshness_failure_refuses_before_worktree_allocation() {
    crate::test_support::with_isolated_home(|home| {
        let (source, mut options) = registered_create_fixture(home.path(), "failed-fixture");
        let missing = home.path().join("missing-remote.git");
        run_git(
            &source,
            &["remote", "add", "origin", &missing.to_string_lossy()],
        );
        options.from = Some("origin/main".to_string());
        options.require_handoff_freshness = true;
        let branch = options.branch.clone();
        let expected_path = source.parent().unwrap().join("failed-fixture@fix-restore");

        create(options).expect_err("unverifiable remote must fail closed");

        assert!(!expected_path.exists());
        assert!(git::run_git(
            &source,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}")
            ],
            "branch absence"
        )
        .is_err());
    });
}

/// #13647: worktree provisioning inherited whatever ambient global Git
/// identity happened to be configured in the surrounding environment,
/// instead of the identity the target remote's host actually requires. A
/// commit made in a freshly created task worktree therefore carried the
/// wrong author. Creation must pin the repository-local identity declared
/// for the remote's host up front, so agent-authored commits carry the
/// right author without anyone remembering to check.
#[test]
fn create_pins_worktree_identity_to_the_target_remotes_host_policy() {
    crate::test_support::with_isolated_home(|home| {
        let (source, options) = registered_create_fixture(home.path(), "identity-fixture");
        run_git(
            &source,
            &[
                "remote",
                "add",
                "origin",
                "git@github-extrachill.example.test:extra-chill/homeboy.git",
            ],
        );

        let mut config = crate::defaults::HomeboyConfig::default();
        config.git_hosts.insert(
            "github-extrachill.example.test".to_string(),
            crate::defaults::GitHostConfig {
                name: "Extra Chill Author".to_string(),
                email: "author@extrachill.example.test".to_string(),
                ..Default::default()
            },
        );
        crate::defaults::save_config(&config).expect("save git host identity policy");

        // Simulate the ambient identity a shared provisioning environment can
        // inherit from an unrelated organization's global gitconfig (#13647).
        run_git(
            home.path(),
            &["config", "--global", "user.name", "Chris Huber"],
        );
        run_git(
            home.path(),
            &[
                "config",
                "--global",
                "user.email",
                "chris.huber@automattic.com",
            ],
        );

        let created = create(options).expect("create task worktree");
        let path = PathBuf::from(&created.record.worktree_path);

        assert_eq!(
            git::run_git(&path, &["config", "user.name"], "git config user.name")
                .unwrap()
                .trim(),
            "Extra Chill Author"
        );
        assert_eq!(
            git::run_git(&path, &["config", "user.email"], "git config user.email")
                .unwrap()
                .trim(),
            "author@extrachill.example.test"
        );

        // The reported defect is the *committed* author, not just config
        // plumbing: make a commit in the new worktree and check it end to end.
        fs::write(path.join("task.txt"), "task\n").unwrap();
        run_git(&path, &["add", "."]);
        run_git(&path, &["commit", "-q", "-m", "task work"]);
        let author = git::run_git(
            &path,
            &["log", "-1", "--format=%an <%ae>"],
            "git log author",
        )
        .unwrap();
        assert_eq!(
            author.trim(),
            "Extra Chill Author <author@extrachill.example.test>"
        );
    });
}

#[test]
fn create_partial_clone_worktree_requires_configured_host_transport() {
    crate::test_support::with_isolated_home(|home| {
        let canonical = "https://127.0.0.1:1/acme/repo.git";
        let bare = seed_partial_clone_remote(home.path());
        let file_url = format!(
            "file://{}",
            bare.canonicalize().expect("bare remote").display()
        );
        let missing =
            materialize_partial_clone(home.path(), "partial-missing-transport", &bare, canonical);
        let routed =
            materialize_partial_clone(home.path(), "partial-configured-route", &bare, canonical);
        write_component_registration(home.path(), "partial-missing-transport", &missing);
        write_component_registration(home.path(), "partial-configured-route", &routed);
        let stored_config = fs::read(routed.join(".git/config")).expect("stored config");

        let missing_err = create(WorktreeCreateOptions {
            component_id: "partial-missing-transport".to_string(),
            branch: "fix/hydrate".to_string(),
            from: Some("HEAD".to_string()),
            task_url: None,
            run_id: None,
            cleanup_policy: None,
            require_handoff_freshness: false,
            source_path: None,
        })
        .expect_err("blobless worktree add cannot reach an unrouted HTTPS origin");
        assert_eq!(missing_err.code.as_str(), "git.command_failed");
        assert!(
            missing_err.message.contains("127.0.0.1")
                || missing_err.to_string().contains("127.0.0.1")
        );

        let mut config = crate::defaults::HomeboyConfig::default();
        config.github_hosts.insert(
            "127.0.0.1".to_string(),
            crate::component::GithubHostConfig {
                proxy: None,
                env: std::collections::HashMap::from([
                    ("GIT_CONFIG_COUNT".to_string(), "2".to_string()),
                    (
                        "GIT_CONFIG_KEY_0".to_string(),
                        format!("url.{file_url}.insteadOf"),
                    ),
                    ("GIT_CONFIG_VALUE_0".to_string(), canonical.to_string()),
                    (
                        "GIT_CONFIG_KEY_1".to_string(),
                        "protocol.file.allow".to_string(),
                    ),
                    ("GIT_CONFIG_VALUE_1".to_string(), "always".to_string()),
                    (
                        "GIT_ASKPASS".to_string(),
                        "/opt/credential-helper".to_string(),
                    ),
                ]),
            },
        );
        crate::defaults::save_config(&config).expect("save host transport");

        let created = create(WorktreeCreateOptions {
            component_id: "partial-configured-route".to_string(),
            branch: "fix/hydrate".to_string(),
            from: Some("HEAD".to_string()),
            task_url: None,
            run_id: None,
            cleanup_policy: None,
            require_handoff_freshness: false,
            source_path: None,
        })
        .expect("configured rewrite hydrates missing checkout blobs");
        let worktree = PathBuf::from(&created.record.worktree_path);

        assert!(worktree.join(".git").is_file(), "must be a linked worktree");
        assert_eq!(
            fs::read_to_string(worktree.join("payload.txt")).expect("hydrated blob"),
            "partial-clone payload\n"
        );
        assert_eq!(
            fs::read(routed.join(".git/config")).expect("stored config after hydration"),
            stored_config,
            "transport must preserve all stored remote and repository settings"
        );
        assert_eq!(
            git::run_git(&routed, &["remote", "get-url", "origin"], "origin url")
                .unwrap()
                .trim(),
            canonical
        );
        assert!(
            git::run_git(
                &routed,
                &["config", "--local", "--get-regexp", r"url\..*\.insteadOf"],
                "local insteadOf",
            )
            .is_err(),
            "HTTPS rewrite must not persist into repository config"
        );
        let listed = git::run_git(
            &routed,
            &["worktree", "list", "--porcelain"],
            "worktree list",
        )
        .unwrap();
        assert!(
            listed.contains(&worktree.to_string_lossy().to_string()),
            "git must register the linked worktree"
        );

        let unrelated = git::git_transport_env(
            "git.example.test",
            &crate::component::GithubConfig::default(),
        );
        assert!(
            !unrelated.iter().any(|(key, value)| {
                key.starts_with("GIT_CONFIG")
                    && (value.contains(&file_url) || value.contains("insteadOf"))
            }),
            "unrelated hosts keep default transport"
        );
    });
}

fn seed_partial_clone_remote(home: &Path) -> PathBuf {
    let seed = home.join("partial-seed");
    let bare = home.join("partial-upstream.git");
    fs::create_dir_all(&seed).expect("seed directory");
    run_git(&seed, &["init", "-q", "-b", "main"]);
    run_git(&seed, &["config", "user.email", "homeboy@example.test"]);
    run_git(&seed, &["config", "user.name", "Homeboy Test"]);
    fs::write(seed.join("payload.txt"), "partial-clone payload\n").expect("payload");
    fs::write(seed.join("homeboy.json"), r#"{"id":"partial-clone"}"#).expect("manifest");
    run_git(&seed, &["add", "."]);
    run_git(&seed, &["commit", "-q", "-m", "payload"]);
    run_git(
        home,
        &[
            "clone",
            "--bare",
            "-q",
            &seed.to_string_lossy(),
            &bare.to_string_lossy(),
        ],
    );
    run_git(&bare, &["config", "uploadpack.allowFilter", "true"]);
    bare
}

fn materialize_partial_clone(home: &Path, id: &str, bare: &Path, origin_url: &str) -> PathBuf {
    let parent = home.join("Developer");
    fs::create_dir_all(&parent).expect("developer directory");
    let source = parent.join(id);
    let file_url =
        reqwest::Url::from_file_path(bare.canonicalize().expect("bare path")).expect("file URL");
    run_git(
        home,
        &[
            "clone",
            "--filter=blob:none",
            "--no-checkout",
            "-q",
            file_url.as_str(),
            &source.to_string_lossy(),
        ],
    );
    run_git(&source, &["remote", "set-url", "origin", origin_url]);
    let tree = git::run_git(&source, &["ls-tree", "-r", "HEAD"], "checkout blobs")
        .expect("tree available without blobs");
    for entry in tree.lines() {
        let fields: Vec<_> = entry.split_whitespace().collect();
        assert_eq!(fields[1], "blob");
        let output = std::process::Command::new("git")
            .current_dir(&source)
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["cat-file", "-e", fields[2]])
            .output()
            .expect("inspect local object database");
        assert!(
            !output.status.success(),
            "checkout blob must actually be absent"
        );
    }
    assert_eq!(
        git::run_git(
            &source,
            &["config", "--get", "remote.origin.partialclonefilter"],
            "partial clone filter",
        )
        .unwrap()
        .trim(),
        "blob:none"
    );
    assert!(
        !source.join("payload.txt").is_file(),
        "blobless clone must not materialize checkout blobs"
    );
    source
}

#[test]
fn create_reuses_and_restores_worktrees_with_relative_gitdir_pointers() {
    crate::test_support::with_isolated_home(|home| {
        let (source, options) = registered_create_fixture(home.path(), "relative-fixture");
        run_git(&source, &["config", "worktree.useRelativePaths", "true"]);
        let created = create(options.clone()).expect("create task worktree");
        let path = PathBuf::from(&created.record.worktree_path);
        let relative_pointer = || {
            fs::read_to_string(path.join(".git"))
                .expect("worktree pointer")
                .trim_start_matches("gitdir:")
                .trim()
                .starts_with("..")
        };
        assert!(relative_pointer());

        let existing = create(options.clone()).expect("reuse relative-pointer worktree");
        assert_eq!(existing.record, created.record);
        assert!(existing.reconciliation.is_none());

        run_git(&source, &["worktree", "remove", &path.to_string_lossy()]);
        let restored = create(options).expect("restore relative-pointer worktree");
        assert!(relative_pointer());
        assert_eq!(
            restored.reconciliation.expect("restore evidence").action,
            WorktreeCreateAction::Restored
        );
    });
}

#[test]
fn create_refuses_a_replaced_path_without_mutating_it() {
    crate::test_support::with_isolated_home(|home| {
        let (source, options) = registered_create_fixture(home.path(), "replaced-fixture");
        let created = create(options.clone()).expect("create task worktree");
        let path = PathBuf::from(created.record.worktree_path);
        run_git(&source, &["worktree", "remove", &path.to_string_lossy()]);
        fs::create_dir(&path).expect("replacement directory");
        fs::write(path.join("sentinel"), "replacement\n").expect("replacement sentinel");

        let error = create(options).expect_err("replacement is not a linked worktree");

        assert!(error.message.contains("not registered"));
        assert_eq!(
            fs::read_to_string(path.join("sentinel")).unwrap(),
            "replacement\n"
        );
    });
}

#[test]
fn create_refuses_branch_claimed_by_another_worktree_path() {
    crate::test_support::with_isolated_home(|home| {
        let (source, options) = registered_create_fixture(home.path(), "conflict-fixture");
        let created = create(options.clone()).expect("create task worktree");
        let path = PathBuf::from(created.record.worktree_path);
        run_git(&source, &["worktree", "remove", &path.to_string_lossy()]);
        let other = source.with_file_name("another-owner");
        run_git(
            &source,
            &["worktree", "add", &other.to_string_lossy(), "fix/restore"],
        );

        let error = create(options).expect_err("branch ownership conflict");

        assert!(error.message.contains("already claimed"));
        assert!(error
            .details
            .get("tried")
            .and_then(serde_json::Value::as_array)
            .expect("bounded ownership evidence")
            .iter()
            .any(|item| item == &format!("owner_path={}", other.display())));
    });
}

#[test]
fn create_prunes_a_stale_claimant_whose_path_is_missing() {
    crate::test_support::with_isolated_home(|home| {
        let (source, options) = registered_create_fixture(home.path(), "stale-claimant-fixture");
        let stale = source.with_file_name("deleted-owner");
        run_git(
            &source,
            &[
                "worktree",
                "add",
                "-b",
                "fix/restore",
                &stale.to_string_lossy(),
            ],
        );
        fs::remove_dir_all(&stale).expect("delete claimant path, keep registration");

        let created = create(options).expect("stale claimant must not block admission");

        let path = PathBuf::from(&created.record.worktree_path);
        assert!(path.exists());
        assert_eq!(created.record.branch, "fix/restore");
        let porcelain = git::run_git(
            &source,
            &["worktree", "list", "--porcelain"],
            "git worktree list",
        )
        .expect("worktree registrations");
        assert!(!porcelain.contains(&format!("worktree {}", stale.display())));
    });
}

#[test]
fn create_prunes_only_a_proven_prunable_registration_before_restoring() {
    crate::test_support::with_isolated_home(|home| {
        let (_, options) = registered_create_fixture(home.path(), "prunable-fixture");
        let created = create(options.clone()).expect("create task worktree");
        let path = PathBuf::from(&created.record.worktree_path);
        fs::remove_dir_all(&path).expect("remove path but retain git registration");

        let restored = create(options).expect("prune and restore task worktree");

        let reconciliation = restored.reconciliation.expect("restore evidence");
        assert_eq!(reconciliation.action, WorktreeCreateAction::Restored);
        assert_eq!(reconciliation.previous.git_registration, "missing");
        assert!(path.exists());
    });
}

/// A component rename leaves the rework branch checked out at the old-id path
/// (#20224). The next create reclaims a finished claimant (terminal
/// disposition, no live owner): a clean pushed one is removed outright, one
/// holding attempt residue is first snapshotted to a preserved ref. A claimant
/// whose owner never recorded a terminal disposition keeps refusing.
#[test]
fn create_reclaims_only_a_finished_branch_claimant_at_another_path() {
    // (disposition, leave staged residue, reclaimed)
    for (disposition, residue, reclaimed) in [
        (Some("succeeded"), false, true),
        (Some("failed"), true, true),
        (None, false, false),
    ] {
        crate::test_support::with_isolated_home(|home| {
            let (source, options) = registered_create_fixture(home.path(), "claimant-fixture");
            let remote = home.path().join("claimant-remote.git");
            run_git(
                home.path(),
                &["init", "-q", "--bare", &remote.to_string_lossy()],
            );
            run_git(
                &source,
                &["remote", "add", "origin", &remote.to_string_lossy()],
            );
            let old = create(options.clone()).expect("create old-id task worktree");
            let old_path = PathBuf::from(&old.record.worktree_path);
            run_git(
                &old_path,
                &["push", "-q", "origin", "HEAD:refs/heads/fix/restore"],
            );
            run_git(&source, &["fetch", "-q", "origin"]);
            if residue {
                fs::write(old_path.join("README.md"), "gate residue\n").unwrap();
                run_git(&old_path, &["add", "README.md"]);
            }
            let mut record = old.record.clone();
            record.terminal_disposition = disposition.map(str::to_string);
            write_record(&metadata_dir().unwrap(), &record).unwrap();
            // The component is re-registered under a new id for the same checkout.
            write_component_registration(home.path(), "claimant-renamed", &source);
            let renamed = source.with_file_name("claimant-renamed@fix-restore");

            let result = create(WorktreeCreateOptions {
                component_id: "claimant-renamed".to_string(),
                ..options
            });

            assert_eq!(result.is_ok(), reclaimed, "{result:?}");
            assert_eq!(old_path.exists(), !reclaimed);
            if let Ok(output) = result {
                let claimant = &output.reclaimed_claimants[0];
                assert_eq!(claimant.claimant.task_worktree_id, old.record.id);
                assert!(renamed.exists());
                assert_eq!(claimant.preserved_ref.is_some(), residue);
                if let Some(preserved) = &claimant.preserved_ref {
                    let readme = git::run_git(
                        &source,
                        &["show", &format!("{preserved}:README.md")],
                        "read preserved residue",
                    )
                    .unwrap();
                    assert_eq!(readme.trim(), "gate residue");
                }
            }
        });
    }
}

#[test]
fn create_exact_stale_relative_cleanup_preserves_foreign_registration() {
    crate::test_support::with_isolated_home(|home| {
        let (source, options) = registered_create_fixture(home.path(), "exact-cleanup-fixture");
        run_git(&source, &["config", "worktree.useRelativePaths", "true"]);
        let created = create(options.clone()).expect("create task worktree");
        let path = PathBuf::from(&created.record.worktree_path);
        let foreign = source.with_file_name("foreign-prunable-worktree");
        run_git(
            &source,
            &[
                "worktree",
                "add",
                "-b",
                "foreign/prunable",
                &foreign.to_string_lossy(),
            ],
        );
        fs::remove_dir_all(&path).expect("remove target path");
        fs::remove_dir_all(&foreign).expect("remove foreign path");

        let restored = create(options).expect("exact cleanup and restore");
        let porcelain = git::run_git(
            &source,
            &["worktree", "list", "--porcelain"],
            "git worktree list",
        )
        .expect("worktree registrations");

        assert_eq!(
            restored.reconciliation.expect("restore evidence").action,
            WorktreeCreateAction::Restored
        );
        assert!(porcelain.contains(&format!("worktree {}", foreign.display())));
        assert!(porcelain.contains("prunable"));
    });
}

#[test]
fn create_restoration_preserves_dirty_source_and_unpushed_branch_commit() {
    crate::test_support::with_isolated_home(|home| {
        let (source, options) = registered_create_fixture(home.path(), "preserve-fixture");
        let created = create(options.clone()).expect("create task worktree");
        let path = PathBuf::from(&created.record.worktree_path);
        fs::write(path.join("candidate.txt"), "candidate\n").expect("candidate change");
        run_git(&path, &["add", "."]);
        run_git(&path, &["commit", "-q", "-m", "candidate"]);
        fs::write(source.join("source-dirty.txt"), "dirty\n").expect("dirty source");
        run_git(
            &source,
            &["worktree", "remove", "--force", &path.to_string_lossy()],
        );

        let restored = create(options).expect("restore without discarding local state");

        assert_eq!(
            restored.reconciliation.expect("restore evidence").action,
            WorktreeCreateAction::Restored
        );
        assert!(source.join("source-dirty.txt").exists());
        assert_eq!(
            fs::read_to_string(path.join("candidate.txt")).unwrap(),
            "candidate\n"
        );
    });
}

#[test]
fn provider_admission_rejects_dirty_missing_primary_outside_and_branch_mismatch_worktrees() {
    let source = git_repo();
    let store = tempfile::tempdir().unwrap();
    let worktree = sibling_worktree_path(source.path(), "provider-admission");
    run_git(
        source.path(),
        &["worktree", "add", "-b", "task", &worktree.to_string_lossy()],
    );

    let rejected = |record: TaskWorktreeRecord| {
        write_record(store.path(), &record).unwrap();
        resolve_active_task_for_provider_admission_with_store(&record.id, store.path())
            .expect_err("unsafe worktree must not be admitted")
    };

    fs::write(worktree.join("dirty.txt"), "dirty\n").unwrap();
    assert!(rejected(fixture_record(source.path(), &worktree))
        .message
        .contains("not safe for reuse"));
    fs::remove_file(worktree.join("dirty.txt")).unwrap();

    assert!(rejected(fixture_record(
        source.path(),
        &sibling_worktree_path(source.path(), "provider-missing"),
    ))
    .message
    .contains("not safe for reuse"));

    assert!(rejected(fixture_record(source.path(), source.path()))
        .message
        .contains("not safe for reuse"));

    let outside = tempfile::tempdir_in(
        source
            .path()
            .parent()
            .and_then(Path::parent)
            .expect("source checkout has a grandparent"),
    )
    .unwrap();
    let outside_worktree = outside.path().join("worktree");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "outside-task",
            &outside_worktree.to_string_lossy(),
        ],
    );
    let mut outside_record = fixture_record(source.path(), &outside_worktree);
    outside_record.branch = "outside-task".to_string();
    assert!(rejected(outside_record)
        .message
        .contains("not safe for reuse"));

    let mut mismatch = fixture_record(source.path(), &worktree);
    mismatch.branch = "other-task".to_string();
    assert!(rejected(mismatch).message.contains("git rev-parse branch"));
}

#[test]
fn provider_admission_discards_staging_that_a_candidate_ref_preserves() {
    let git_stdout =
        |path: &Path, args: &[&str]| git::run_git(path, args, "git").unwrap().trim().to_string();
    let source = git_repo();
    let store = tempfile::tempdir().unwrap();
    let worktree = sibling_worktree_path(source.path(), "provider-candidate");
    run_git(
        source.path(),
        &["worktree", "add", "-b", "task", &worktree.to_string_lossy()],
    );
    let record = fixture_record(source.path(), &worktree);
    write_record(store.path(), &record).unwrap();
    let head = git_stdout(&worktree, &["rev-parse", "HEAD"]);

    // A Cook staged its candidate, and the gate failed before cleanup.
    fs::write(worktree.join("candidate.txt"), "candidate\n").unwrap();
    run_git(&worktree, &["add", "candidate.txt"]);
    let error = resolve_active_task_for_provider_admission_with_store(&record.id, store.path())
        .expect_err("unpreserved staging must block reuse");
    assert!(error.message.contains("not safe for reuse"));
    assert!(!error.hints.is_empty(), "unaccounted dirt names a recovery");

    let tree = git_stdout(&worktree, &["write-tree"]);
    let candidate = git_stdout(
        &worktree,
        &["commit-tree", &tree, "-p", &head, "-m", "candidate"],
    );
    run_git(
        &worktree,
        &["update-ref", "refs/homeboy/candidates/cook-1", &candidate],
    );

    resolve_active_task_for_provider_admission_with_store(&record.id, store.path())
        .expect("preserved candidate staging is reclaimed");
    assert!(git_stdout(&worktree, &["status", "--porcelain"]).is_empty());
    assert_eq!(git_stdout(&worktree, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git_stdout(
            &worktree,
            &["rev-parse", "refs/homeboy/candidates/cook-1^{tree}"]
        ),
        tree
    );

    // Extra edits on top of a preserved tree are not accounted for.
    run_git(&worktree, &["read-tree", &tree]);
    run_git(&worktree, &["checkout-index", "-a", "-f"]);
    fs::write(worktree.join("candidate.txt"), "edited\n").unwrap();
    assert!(
        resolve_active_task_for_provider_admission_with_store(&record.id, store.path()).is_err()
    );
}

#[test]
fn identityless_manifest_is_a_diagnostic_and_does_not_stop_residue_retirement() {
    let _home = crate::test_support::HomeGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");

    let mut tombstone = fixture_record(source.path(), &dir.path().join("gone"));
    rebind_handle(&mut tombstone, "fixture@gone".to_string());
    tombstone.state = TaskWorktreeState::Removed;
    write_record(&store, &tombstone).unwrap();

    // A manifest without a workspace identity.
    let mut legacy = fixture_record(source.path(), &dir.path().join("legacy"));
    rebind_handle(&mut legacy, "fixture@legacy".to_string());
    legacy.workspace_identity = None;
    let legacy_path = record_path(&store, &legacy.id);
    fs::write(&legacy_path, serde_json::to_string(&legacy).unwrap()).unwrap();

    assert_eq!(retire_residue_with_store(&store).unwrap(), ["fixture@gone"]);
    let listed = list_with_store(&store).unwrap();
    assert!(listed.worktrees.is_empty());
    assert_eq!(listed.diagnostics.len(), 1);
    assert_eq!(
        listed.diagnostics[0].record_path.as_deref(),
        Some(legacy_path.display().to_string().as_str())
    );

    let quarantined = reconcile_malformed_task_worktree_records_with_store(true, &store).unwrap();
    assert_eq!(quarantined.len(), 1);
    assert_eq!(
        quarantined[0].record_path,
        legacy_path.display().to_string()
    );
    assert!(!legacy_path.exists());
}

/// A record another Homeboy schema wrote (here, a state this binary does not
/// know) is left in place by registry repair, and a record an older binary
/// quarantined comes back once it reads cleanly. An older binary quarantining
/// `state: "terminal"` records hid a draft PR's worktree from its rework Cook.
#[test]
fn registry_repair_keeps_other_schema_records_and_restores_readable_quarantines() {
    let _home = crate::test_support::HomeGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");

    let mut newer = fixture_record(source.path(), &dir.path().join("newer"));
    rebind_handle(&mut newer, "fixture@newer".to_string());
    let mut raw = serde_json::to_value(&newer).unwrap();
    raw["state"] = serde_json::json!("from_a_future_homeboy");
    let newer_path = record_path(&store, &newer.id);
    fs::create_dir_all(&store).unwrap();
    fs::write(&newer_path, raw.to_string()).unwrap();
    let corrupt_path = store.join("corrupt.json");
    fs::write(&corrupt_path, "{\"id\": \"torn").unwrap();

    let quarantined = reconcile_malformed_task_worktree_records_with_store(true, &store).unwrap();
    assert_eq!(quarantined.len(), 1, "{quarantined:?}");
    assert_eq!(
        quarantined[0].record_path,
        corrupt_path.display().to_string()
    );
    assert!(newer_path.exists());

    // What an older binary did to a valid record: move it aside.
    let mut finished = fixture_record(source.path(), &dir.path().join("finished"));
    rebind_handle(&mut finished, "fixture@finished".to_string());
    finished.state = TaskWorktreeState::Terminal;
    write_record(&store, &finished).unwrap();
    let finished_path = record_path(&store, &finished.id);
    let moved = store.join(".quarantine/finished.json-old.json");
    fs::rename(&finished_path, &moved).unwrap();
    let provenance = TaskWorktreeRegistryQuarantine {
        record_path: finished_path.display().to_string(),
        quarantine_path: moved.display().to_string(),
        provenance_path: store
            .join(".quarantine/finished.json-old.provenance.json")
            .display()
            .to_string(),
        reason: "JSON error".to_string(),
        planned: false,
        cleared_at: None,
        quarantined_at: chrono::Utc::now().to_rfc3339(),
    };
    fs::write(
        &provenance.provenance_path,
        serde_json::to_string(&provenance).unwrap(),
    )
    .unwrap();

    let quarantined = reconcile_malformed_task_worktree_records_with_store(true, &store).unwrap();
    assert_eq!(
        quarantined.len(),
        1,
        "only the corrupt record stays quarantined"
    );
    assert_eq!(
        read_record(&store, &finished.id).unwrap().state,
        TaskWorktreeState::Terminal
    );
    assert!(moved.exists(), "quarantined bytes stay as evidence");
}

#[test]
fn tombstoned_missing_worktree_is_retired_and_live_path_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let live_path = sibling_worktree_path(source.path(), "live");
    fs::create_dir_all(&live_path).unwrap();
    let store = dir.path().join("store");

    let mut live = fixture_record(source.path(), &live_path);
    rebind_handle(&mut live, "fixture@live".to_string());
    write_record(&store, &live).unwrap();

    let mut tombstone = fixture_record(source.path(), &dir.path().join("gone"));
    rebind_handle(&mut tombstone, "fixture@gone".to_string());
    tombstone.state = TaskWorktreeState::Removed;
    write_record(&store, &tombstone).unwrap();

    let retired = retire_residue_with_store(&store).unwrap();
    assert_eq!(retired, ["fixture@gone"]);
    assert_eq!(
        read_record(&store, "fixture@live").unwrap().id,
        "fixture@live"
    );
    assert!(read_record(&store, "fixture@gone").is_err());

    let listed = list_with_store(&store).unwrap();
    assert_eq!(
        listed
            .worktrees
            .iter()
            .map(|record| record.id.as_str())
            .collect::<Vec<_>>(),
        ["fixture@live"]
    );
}

#[test]
fn listing_and_cleanup_inventory_count_live_records_not_residue() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let live_path = sibling_worktree_path(source.path(), "live-inventory");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "live-inventory",
            &live_path.to_string_lossy(),
        ],
    );
    let store = dir.path().join("store");
    let mut live = succeeded_record(source.path(), &live_path);
    rebind_handle(&mut live, "fixture@live-inventory".to_string());
    write_record(&store, &live).unwrap();
    let mut tombstone = fixture_record(source.path(), &dir.path().join("gone-inventory"));
    rebind_handle(&mut tombstone, "fixture@gone-inventory".to_string());
    tombstone.state = TaskWorktreeState::Removed;
    write_record(&store, &tombstone).unwrap();

    let listed = list_with_store(&store).unwrap();
    assert_eq!(listed.worktrees.len(), 1);
    assert_eq!(listed.worktrees[0].id, "fixture@live-inventory");

    let cleanup = cleanup_with_store(
        WorktreeCleanupOptions {
            force: false,
            dry_run: true,
            cleanup_branches: false,
            allow_unmerged_branches: false,
            reaper: None,
        },
        &store,
    )
    .unwrap();
    assert_eq!(cleanup.counts.candidates, 1);
    assert_eq!(cleanup.counts.skipped, 0);
    assert_eq!(cleanup.candidates[0].record.id, "fixture@live-inventory");

    let inventory = inventory_with_store_and_authority(
        WorktreeInventoryOptions {
            limit: 10,
            apply: false,
            ..Default::default()
        },
        &store,
        &dir.path().join("adopted"),
        &FixedLivenessAuthority(WorktreeLivenessAuthority::Live {
            provenance: "preview".to_string(),
        }),
    )
    .unwrap();
    assert_eq!(inventory.total, 1);
    assert_eq!(inventory.records.len(), 1);
    assert_eq!(inventory.records[0].record.id, "fixture@live-inventory");
    assert_eq!(inventory.cross_tab.removed_path_missing, 0);
}

#[test]
fn cleanup_and_remove_refuse_durable_live_workspace_owners_even_with_force() {
    let data_root = tempfile::tempdir().unwrap();
    let source = git_repo();
    let worktree = sibling_worktree_path(source.path(), "durably-owned-cleanup");
    run_git(
        source.path(),
        &["worktree", "add", "-b", "task", &worktree.to_string_lossy()],
    );
    let store = data_root.path().join("task-worktrees");
    let mut record = fixture_record(source.path(), &worktree);
    record.run_id = Some("completed-owner".to_string());
    record.terminal_disposition = Some("succeeded".to_string());
    record.lifecycle_revision = 1;
    write_record(&store, &record).unwrap();
    let claims = crate::workspace_claim::WorkspaceClaimStore::in_data_root(data_root.path());
    let now = now_ms();
    let owner = claims
        .register_owner(
            record.effective_workspace_identity().unwrap(),
            "live-agent",
            60_000,
            now,
        )
        .unwrap();

    for force in [false, true] {
        let output = cleanup_with_store(
            WorktreeCleanupOptions {
                force,
                dry_run: false,
                cleanup_branches: false,
                allow_unmerged_branches: false,
                reaper: None,
            },
            &store,
        )
        .unwrap();
        assert_eq!(output.counts.removed, 0);
        assert!(output.skipped[0]
            .reasons
            .iter()
            .any(|reason| reason.contains("durable live owner")));
        assert!(worktree.exists());
    }
    let error = remove_with_store(
        WorktreeRemoveOptions {
            id: record.id.clone(),
            force: true,
            cleanup_branch: false,
            allow_unmerged_branch: false,
            reason: None,
            reaper: None,
        },
        &store,
    )
    .expect_err("direct removal must honor durable ownership");
    assert!(error.message.contains("durable live owner"));

    claims.release_owner(&owner, now + 1).unwrap();
    let removed = remove_with_store(
        WorktreeRemoveOptions {
            id: record.id,
            force: false,
            cleanup_branch: false,
            allow_unmerged_branch: false,
            reason: None,
            reaper: None,
        },
        &store,
    )
    .unwrap();
    assert!(removed.removed);
    assert_eq!(
        removed.record.terminal_disposition.as_deref(),
        Some("succeeded")
    );
    assert_eq!(removed.record.lifecycle_revision, 2);
    assert!(!worktree.exists());
}

#[test]
fn cleanup_offers_missing_active_records_as_metadata_reconciliation_candidates() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");
    for index in 0..4 {
        let mut record = fixture_record(
            source.path(),
            &sibling_worktree_path(source.path(), &format!("missing-{index}")),
        );
        rebind_handle(&mut record, format!("fixture@missing-{index}"));
        write_record(&store, &record).unwrap();
    }

    let output = cleanup_with_store(
        WorktreeCleanupOptions {
            force: false,
            dry_run: true,
            cleanup_branches: false,
            allow_unmerged_branches: false,
            reaper: None,
        },
        &store,
    )
    .unwrap();

    assert_eq!(output.counts.candidates, 4);
    assert_eq!(output.counts.reconciliation_blockers, 0);
    assert_eq!(output.counts.skipped, 0);
    assert_eq!(output.candidates.len(), 4);
    for candidate in &output.candidates {
        assert!(!candidate.safety.source_checkout_missing);
        assert!(!candidate
            .safety
            .reasons
            .iter()
            .any(|reason| reason.starts_with("source_checkout_missing:")));
    }
}

#[test]
fn inventory_reconciles_only_a_leased_terminal_clean_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");
    run_git(source.path(), &["branch", "task"]);
    let mut record = fixture_record(source.path(), &sibling_worktree_path(source.path(), "gone"));
    record.base_ref = "HEAD".to_string();
    write_record(&store, &record).unwrap();
    let authority = FixedLivenessAuthority(WorktreeLivenessAuthority::Terminal {
        claim: terminal_claim(),
        provenance: "authoritative local terminal receipt".to_string(),
    });

    let output = inventory_with_store_and_authority(
        WorktreeInventoryOptions {
            limit: 10,
            apply: true,
            ..Default::default()
        },
        &store,
        &dir.path().join("adopted"),
        &authority,
    )
    .unwrap();

    assert_eq!(
        output.authorization,
        WorktreeInventoryAuthorization::ExplicitApply
    );
    assert_eq!(
        output.records[0].reconciliation.as_ref().unwrap().action,
        WorktreeReconciliationAction::Reconciled
    );
    assert!(output.records[0]
        .reconciliation
        .as_ref()
        .unwrap()
        .provenance
        .contains("leased manifest re-read"));
    assert_eq!(
        read_record(&store, &record.id).unwrap().state,
        TaskWorktreeState::Removed
    );
}

#[test]
fn inventory_does_not_hide_a_failed_authority_release() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");
    run_git(source.path(), &["branch", "task"]);
    let record = fixture_record(source.path(), &sibling_worktree_path(source.path(), "gone"));
    write_record(&store, &record).unwrap();

    let error = inventory_with_store_and_authority(
        WorktreeInventoryOptions {
            limit: 10,
            apply: true,
            ..Default::default()
        },
        &store,
        &dir.path().join("adopted"),
        &FailingReleaseAuthority,
    )
    .expect_err("a completed reconciliation must surface an unreleased authority claim");

    assert!(error.message.contains("test authority release failed"));
}

#[test]
fn inventory_skips_authority_for_locally_blocked_missing_records() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");
    let mut preserve = fixture_record(
        source.path(),
        &sibling_worktree_path(source.path(), "preserve"),
    );
    preserve.cleanup_policy = CleanupPolicy::PreserveOnFailure;
    rebind_handle(&mut preserve, "fixture@preserve".to_string());
    write_record(&store, &preserve).unwrap();

    let mut unavailable = fixture_record(
        dir.path().join("missing-source").as_path(),
        &dir.path().join("gone"),
    );
    rebind_handle(&mut unavailable, "fixture@unavailable".to_string());
    write_record(&store, &unavailable).unwrap();

    let dirty_source = git_repo();
    run_git(dirty_source.path(), &["branch", "task"]);
    fs::write(dirty_source.path().join("dirty-source.txt"), "dirty\n").unwrap();
    let mut dirty = fixture_record(
        dirty_source.path(),
        &sibling_worktree_path(dirty_source.path(), "dirty"),
    );
    rebind_handle(&mut dirty, "fixture@dirty".to_string());
    write_record(&store, &dirty).unwrap();

    let unpushed_source = git_repo();
    let unpushed_path = sibling_worktree_path(unpushed_source.path(), "unpushed");
    merged_task_branch_with_stale_upstream(unpushed_source.path(), &unpushed_path);
    let mut unpushed = fixture_record(unpushed_source.path(), &unpushed_path);
    rebind_handle(&mut unpushed, "fixture@unpushed".to_string());
    write_record(&store, &unpushed).unwrap();

    let authority = CountingAuthority(std::sync::atomic::AtomicUsize::new(0));
    let output = inventory_with_store_and_authority(
        WorktreeInventoryOptions {
            limit: 10,
            apply: true,
            ..Default::default()
        },
        &store,
        &dir.path().join("adopted"),
        &authority,
    )
    .unwrap();

    assert_eq!(authority.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    let reasons = output
        .records
        .iter()
        .map(|item| item.missing_active.as_ref().unwrap().reason.clone())
        .collect::<Vec<_>>();
    assert!(reasons.contains(&MissingActiveWorktreeReason::PreserveOnFailure));
    assert!(reasons.contains(&MissingActiveWorktreeReason::SourceCheckoutUnavailable));
    assert!(reasons.contains(&MissingActiveWorktreeReason::SourceDirty));
    assert!(reasons.contains(&MissingActiveWorktreeReason::UnpushedBranch));
}

#[test]
fn inventory_apply_deadline_returns_a_retry_and_still_releases_the_held_claim() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");
    run_git(source.path(), &["branch", "task"]);
    let record = fixture_record(
        source.path(),
        &sibling_worktree_path(source.path(), "deadline"),
    );
    write_record(&store, &record).unwrap();
    let authority = DeadlineAuthority::default();

    let output = inventory_with_store_and_authority(
        WorktreeInventoryOptions {
            limit: 10,
            cursor: Some("fixture@before".to_string()),
            apply: true,
            // Long enough to reach acquisition, which then exhausts it.
            apply_deadline: Some(std::time::Instant::now() + std::time::Duration::from_secs(2)),
            ..Default::default()
        },
        &store,
        &dir.path().join("adopted"),
        &authority,
    )
    .unwrap();

    assert_eq!(output.records.len(), 0);
    assert_eq!(
        output.apply_continuation.as_deref(),
        Some("homeboy worktree inventory --apply --limit 10 --cursor fixture@before")
    );
    assert!(output.truncated);
    assert_eq!(
        read_record(&store, &record.id).unwrap().state,
        TaskWorktreeState::Active
    );
    // The exhausted apply budget must not strand the claim it acquired.
    assert!(authority
        .released_with_budget
        .load(std::sync::atomic::Ordering::SeqCst));
}

fn mixed_remote_claim_page(store: &Path, source: &Path) -> Vec<TaskWorktreeRecord> {
    run_git(source, &["branch", "task"]);
    ["fixture@local-a", "fixture@remote", "fixture@local-b"]
        .iter()
        .map(|id| {
            let mut record = fixture_record(source, &sibling_worktree_path(source, id));
            rebind_handle(&mut record, id.to_string());
            write_record(store, &record).unwrap();
            record
        })
        .collect()
}

#[test]
fn inventory_apply_reconciles_locally_provable_records_and_preserves_remote_claims() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");
    mixed_remote_claim_page(&store, source.path());
    let authority = RemoteClaimAuthority::new(&["fixture@remote"]);

    let output = inventory_with_store_and_authority(
        WorktreeInventoryOptions {
            limit: 10,
            apply: true,
            ..Default::default()
        },
        &store,
        &dir.path().join("adopted"),
        &authority,
    )
    .unwrap();

    assert_eq!(
        output.authorization,
        WorktreeInventoryAuthorization::ExplicitApply
    );
    assert_eq!(
        *authority.acquired.lock().unwrap(),
        vec!["fixture@local-a".to_string(), "fixture@local-b".to_string()]
    );
    for local in ["fixture@local-a", "fixture@local-b"] {
        let item = output
            .records
            .iter()
            .find(|item| item.record.id == local)
            .unwrap();
        assert_eq!(
            item.reconciliation.as_ref().unwrap().action,
            WorktreeReconciliationAction::Reconciled
        );
        assert!(item.missing_active.is_none());
        assert_eq!(
            read_record(&store, local).unwrap().state,
            TaskWorktreeState::Removed
        );
    }
    let remote = output
        .records
        .iter()
        .find(|item| item.record.id == "fixture@remote")
        .unwrap();
    assert!(remote.reconciliation.is_none());
    assert_eq!(
        remote
            .missing_active
            .as_ref()
            .map(|missing| &missing.reason),
        Some(&MissingActiveWorktreeReason::RemoteClaimReleaseUnsupported)
    );
    assert!(remote
        .missing_active
        .as_ref()
        .unwrap()
        .continuation
        .contains("may hold a workspace claim"));
    assert_eq!(
        read_record(&store, "fixture@remote").unwrap().state,
        TaskWorktreeState::Active
    );
    assert_eq!(output.cross_tab.active_path_missing, 1);
    assert_eq!(output.cross_tab.removed_path_missing, 2);
}

#[test]
fn inventory_preview_reports_per_record_remote_claim_reasons() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");
    let records = mixed_remote_claim_page(&store, source.path());
    let authority = RemoteClaimAuthority::new(&["fixture@remote"]);

    let output = inventory_with_store_and_authority(
        WorktreeInventoryOptions {
            limit: 10,
            ..Default::default()
        },
        &store,
        &dir.path().join("adopted"),
        &authority,
    )
    .unwrap();

    assert_eq!(
        output.authorization,
        WorktreeInventoryAuthorization::Preview
    );
    assert!(authority.acquired.lock().unwrap().is_empty());
    let reasons = output
        .records
        .iter()
        .map(|item| {
            (
                item.record.id.as_str(),
                item.missing_active.as_ref().unwrap().reason.clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reasons,
        vec![
            (
                "fixture@local-a",
                MissingActiveWorktreeReason::RequiresAuthoritativeLiveness
            ),
            (
                "fixture@local-b",
                MissingActiveWorktreeReason::RequiresAuthoritativeLiveness
            ),
            (
                "fixture@remote",
                MissingActiveWorktreeReason::RemoteClaimReleaseUnsupported
            ),
        ]
    );
    // Cleanup's next action uses the same per-record classification.
    let reconcilable = records
        .iter()
        .filter(|record| inventory_apply_would_reconcile(record, &authority))
        .map(|record| record.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(reconcilable, vec!["fixture@local-a", "fixture@local-b"]);
    for record in &records {
        assert_eq!(
            read_record(&store, &record.id).unwrap().state,
            TaskWorktreeState::Active
        );
    }
}

#[test]
fn inventory_preserves_live_and_refuses_incomplete_or_expired_authority() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");
    run_git(source.path(), &["branch", "task"]);
    let record = fixture_record(source.path(), &sibling_worktree_path(source.path(), "gone"));
    write_record(&store, &record).unwrap();
    let mut expired = terminal_claim();
    expired.expires_at_ms = 1;

    for (authority, expected_action) in [
        (
            FixedLivenessAuthority(WorktreeLivenessAuthority::Terminal {
                claim: expired,
                provenance: "expired claim".to_string(),
            }),
            WorktreeReconciliationAction::Refused,
        ),
        (
            FixedLivenessAuthority(WorktreeLivenessAuthority::Live {
                provenance: "remote runner reports active".to_string(),
            }),
            WorktreeReconciliationAction::Preserved,
        ),
        (
            FixedLivenessAuthority(WorktreeLivenessAuthority::Incomplete {
                reason: "external provider cannot enumerate offloaded runs".to_string(),
            }),
            WorktreeReconciliationAction::Refused,
        ),
    ] {
        let output = inventory_with_store_and_authority(
            WorktreeInventoryOptions {
                limit: 10,
                apply: true,
                ..Default::default()
            },
            &store,
            &dir.path().join("adopted"),
            &authority,
        )
        .unwrap();
        assert_eq!(
            output.records[0].reconciliation.as_ref().unwrap().action,
            expected_action
        );
        assert_eq!(
            read_record(&store, &record.id).unwrap().state,
            TaskWorktreeState::Active
        );
    }
}

#[test]
fn inventory_preserves_a_workspace_with_a_second_active_owner() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");
    run_git(source.path(), &["branch", "task"]);
    let path = sibling_worktree_path(source.path(), "shared");
    let mut first = fixture_record(source.path(), &path);
    rebind_handle(&mut first, "fixture@first".to_string());
    let mut second = fixture_record(source.path(), &path);
    rebind_handle(&mut second, "fixture@second".to_string());
    write_record(&store, &first).unwrap();
    write_record(&store, &second).unwrap();
    let authority = FixedLivenessAuthority(WorktreeLivenessAuthority::Terminal {
        claim: terminal_claim(),
        provenance: "terminal".to_string(),
    });

    let output = inventory_with_store_and_authority(
        WorktreeInventoryOptions {
            limit: 10,
            apply: true,
            ..Default::default()
        },
        &store,
        &dir.path().join("adopted"),
        &authority,
    )
    .unwrap();
    assert!(output
        .records
        .iter()
        .all(|item| item.reconciliation.as_ref().unwrap().action
            == WorktreeReconciliationAction::Preserved));
    assert_eq!(
        read_record(&store, &first.id).unwrap().state,
        TaskWorktreeState::Active
    );
    assert_eq!(
        read_record(&store, &second.id).unwrap().state,
        TaskWorktreeState::Active
    );
}

#[test]
fn inventory_reports_a_path_restored_during_authority_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");
    run_git(source.path(), &["branch", "task"]);
    let path = sibling_worktree_path(source.path(), "restored");
    let record = fixture_record(source.path(), &path);
    write_record(&store, &record).unwrap();

    let output = inventory_with_store_and_authority(
        WorktreeInventoryOptions {
            limit: 10,
            apply: true,
            ..Default::default()
        },
        &store,
        &dir.path().join("adopted"),
        &RestoreAuthority(path),
    )
    .unwrap();
    assert!(output.records[0].path_exists);
    assert!(output.records[0].missing_active.is_none());
    assert_eq!(
        read_record(&store, &record.id).unwrap().state,
        TaskWorktreeState::Active
    );
}

#[test]
fn inventory_does_not_hold_the_registry_lease_while_authority_is_slow() {
    use crate::test_support::{bounded_output, HermeticTestContext, TestBinary};

    const CHILD: &str = "HOMEBOY_TEST_INVENTORY_REGISTRY_LEASE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Separate the process-wide registry gate from unrelated test writers.
        // The subprocess budget catches a deadlock if inventory holds the lease.
        let context = HermeticTestContext::new();
        let mut command = context.command(TestBinary::CurrentTest);
        command.env(CHILD, "1").args([
            "--exact",
            "worktree::tests::inventory_does_not_hold_the_registry_lease_while_authority_is_slow",
        ]);
        let output = bounded_output(command);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "registry lease probe failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    struct RegistryReadProbe;
    impl WorktreeReconciliationAuthority for RegistryReadProbe {
        fn acquire(
            &self,
            record: &TaskWorktreeRecord,
            _: std::time::Instant,
        ) -> Result<WorktreeLivenessAuthority> {
            // The reader must finish before authority acquisition can return.
            with_task_worktree_registry_read_lock(|| {
                assert_eq!(
                    read_record(&metadata_dir()?, &record.id)?.state,
                    TaskWorktreeState::Active
                );
                Ok(WorktreeLivenessAuthority::Live {
                    provenance: "registry readable during authority acquisition".to_string(),
                })
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = metadata_dir().unwrap();
    run_git(source.path(), &["branch", "task"]);
    let record = fixture_record(source.path(), &sibling_worktree_path(source.path(), "slow"));
    write_record(&store, &record).unwrap();
    let output = inventory_with_store_and_authority(
        WorktreeInventoryOptions {
            limit: 10,
            apply: true,
            ..Default::default()
        },
        &store,
        &dir.path().join("adopted"),
        &RegistryReadProbe,
    )
    .unwrap();
    assert_eq!(
        output.records[0].reconciliation.as_ref().unwrap().action,
        WorktreeReconciliationAction::Preserved
    );
}

#[test]
fn cleanup_deletes_merged_task_branch_when_requested() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let worktree = sibling_worktree_path(source.path(), "merged-branch-cleanup");
    merged_task_branch_with_stale_upstream(source.path(), &worktree);
    let store = dir.path().join("store");
    let record = succeeded_record(source.path(), &worktree);
    write_record(&store, &record).unwrap();

    let output = cleanup_with_store(
        WorktreeCleanupOptions {
            force: false,
            dry_run: false,
            cleanup_branches: true,
            allow_unmerged_branches: false,
            reaper: None,
        },
        &store,
    )
    .unwrap();

    assert_eq!(output.counts.branch_delete_candidates, 0);
    assert_eq!(output.counts.branches_deleted, 0);
    assert_eq!(output.counts.skipped, 0);
    assert_eq!(output.counts.removed, 1);
    assert!(std::process::Command::new("git")
        .args(["show-ref", "--verify", "--quiet", "refs/heads/task"])
        .current_dir(source.path())
        .status()
        .unwrap()
        .code()
        .is_some_and(|code| code == 0));
    assert!(!worktree.exists());

    let retry = cleanup_with_store(
        WorktreeCleanupOptions {
            force: false,
            dry_run: false,
            cleanup_branches: true,
            allow_unmerged_branches: false,
            reaper: None,
        },
        &store,
    )
    .unwrap();
    assert_eq!(retry.counts.candidates, 0);
    assert_eq!(retry.counts.removed, 0);
    assert_eq!(retry.counts.branches_deleted, 0);
    assert_eq!(retry.counts.reconciliation_blockers, 0);
}

#[test]
fn remove_deletes_merged_branch_with_stale_upstream_when_requested() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let worktree = sibling_worktree_path(source.path(), "exact-merged-branch-cleanup");
    merged_task_branch_with_stale_upstream(source.path(), &worktree);
    let store = dir.path().join("store");
    let record = fixture_record(source.path(), &worktree);
    write_record(&store, &record).unwrap();

    let output = remove_with_store(
        WorktreeRemoveOptions {
            id: record.id.clone(),
            force: false,
            cleanup_branch: true,
            allow_unmerged_branch: false,
            reason: None,
            reaper: None,
        },
        &store,
    )
    .unwrap();

    assert_eq!(output.branch_cleanup.status, BranchCleanupStatus::Deleted);
    assert!(output.branch_cleanup.deleted);
    assert!(std::process::Command::new("git")
        .args(["show-ref", "--verify", "--quiet", "refs/heads/task"])
        .current_dir(source.path())
        .status()
        .unwrap()
        .code()
        .is_some_and(|code| code != 0));
    assert!(!worktree.exists());
}

#[test]
fn cleanup_keeps_branch_when_worktree_removal_fails_and_continues() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let locked_worktree = sibling_worktree_path(source.path(), "locked-cleanup");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "locked-task",
            &locked_worktree.to_string_lossy(),
        ],
    );
    run_git(
        source.path(),
        &["worktree", "lock", &locked_worktree.to_string_lossy()],
    );
    let store = dir.path().join("store");
    let mut locked_record = succeeded_record(source.path(), &locked_worktree);
    rebind_handle(&mut locked_record, "fixture@locked".to_string());
    locked_record.branch = "locked-task".to_string();
    let removable_worktree = sibling_worktree_path(source.path(), "cleanup-continues");
    let mut removable_record = succeeded_record(source.path(), &removable_worktree);
    rebind_handle(&mut removable_record, "fixture@removable".to_string());
    write_record(&store, &locked_record).unwrap();
    write_record(&store, &removable_record).unwrap();

    let output = cleanup_with_store(
        WorktreeCleanupOptions {
            force: false,
            dry_run: false,
            cleanup_branches: true,
            allow_unmerged_branches: false,
            reaper: None,
        },
        &store,
    )
    .unwrap();

    assert_eq!(output.counts.candidates, 2);
    assert_eq!(output.counts.removed, 1);
    assert_eq!(output.counts.skipped, 1);
    assert_eq!(output.counts.reconciliation_blockers, 0);
    assert!(locked_worktree.exists());
    run_git(
        source.path(),
        &["show-ref", "--verify", "--quiet", "refs/heads/locked-task"],
    );
    // The failed removal keeps the record and its checkout; cleanup only
    // settled it out of `active` because its owner finished.
    assert_eq!(
        read_record(&store, &locked_record.id).unwrap().state,
        TaskWorktreeState::Terminal
    );
    assert_eq!(
        read_record(&store, &removable_record.id).unwrap().state,
        TaskWorktreeState::Removed
    );
}

#[test]
fn cleanup_reports_unmerged_task_branch_without_deleting_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    run_git(source.path(), &["checkout", "-q", "-b", "task"]);
    fs::write(source.path().join("task.txt"), "task\n").unwrap();
    run_git(source.path(), &["add", "."]);
    run_git(source.path(), &["commit", "-q", "-m", "task"]);
    run_git(source.path(), &["checkout", "-q", "-"]);
    let worktree = sibling_worktree_path(source.path(), "unmerged-branch-cleanup");
    let store = dir.path().join("store");
    let record = succeeded_record(source.path(), &worktree);
    write_record(&store, &record).unwrap();

    let output = cleanup_with_store(
        WorktreeCleanupOptions {
            force: false,
            dry_run: false,
            cleanup_branches: true,
            allow_unmerged_branches: false,
            reaper: None,
        },
        &store,
    )
    .unwrap();

    assert_eq!(output.counts.branch_delete_candidates, 0);
    assert_eq!(output.counts.branches_deleted, 0);
    assert_eq!(output.counts.unmerged_branches, 0);
    assert_eq!(output.counts.skipped, 0);
    assert_eq!(output.counts.removed, 1);
    run_git(
        source.path(),
        &["show-ref", "--verify", "--quiet", "refs/heads/task"],
    );
}

#[test]
fn status_repairs_missing_source_checkout_from_component_checkout() {
    use crate::test_support::with_isolated_home;

    with_isolated_home(|home| {
        let dir = tempfile::tempdir().unwrap();
        let source = git_repo();
        let missing_source = sibling_worktree_path(source.path(), "removed-source");
        let worktree = sibling_worktree_path(source.path(), "status-repair");
        let store = dir.path().join("store");
        write_component_registration(home.path(), "fixture", source.path());
        let record = fixture_record(&missing_source, &worktree);
        write_record(&store, &record).unwrap();

        let output = status_with_store(&record.id, &store).unwrap();
        let updated = read_record(&store, &record.id).unwrap();

        assert_eq!(
            PathBuf::from(&output.record.source_checkout),
            source.path().canonicalize().unwrap()
        );
        assert_eq!(updated.source_checkout, output.record.source_checkout);
        let safety = output.safety.expect("active record safety");
        assert!(safety.worktree_missing);
        assert!(safety.safe);
    });
}

#[test]
fn status_reports_missing_source_checkout_with_existing_worktree_as_validation_diagnostic() {
    use crate::test_support::with_isolated_home;

    with_isolated_home(|_| {
        let dir = tempfile::tempdir().unwrap();
        let missing_source = dir.path().join("removed-source");
        let worktree = dir.path().join("fixture@task");
        fs::create_dir_all(&worktree).unwrap();
        let store = dir.path().join("store");
        let record = fixture_record(&missing_source, &worktree);
        write_record(&store, &record).unwrap();

        let err = status_with_store(&record.id, &store).unwrap_err();

        assert_eq!(err.code, crate::error::ErrorCode::ValidationInvalidArgument);
        assert_eq!(
            err.details.get("field").and_then(|field| field.as_str()),
            Some("source_checkout")
        );
        assert!(err
            .to_string()
            .contains("Task worktree source checkout is missing"));
        // An existing worktree is not an orphan: no metadata-only remediation.
        assert!(!err
            .hints
            .iter()
            .any(|hint| hint.message.contains("is an orphan")));
    });
}

#[test]
fn list_retains_valid_records_and_diagnoses_malformed_manifests() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");
    let record = fixture_record(source.path(), &dir.path().join("fixture@task"));
    write_record(&store, &record).unwrap();
    // Neither the source checkout nor the worktree of this record exists.
    let mut unrecoverable = fixture_record(
        &dir.path().join("missing-source"),
        &dir.path().join("missing-worktree"),
    );
    rebind_handle(&mut unrecoverable, "missing@source");
    write_record(&store, &unrecoverable).unwrap();
    fs::write(store.join("malformed.json"), "not json\n").unwrap();

    let output = list_with_store(&store).unwrap();

    assert_eq!(output.worktrees, vec![record, unrecoverable]);
    assert_eq!(output.diagnostics.len(), 1);
    let diagnostic = &output.diagnostics[0];
    assert_eq!(diagnostic.code, "internal.json_error");
    assert_eq!(
        diagnostic.record_path.as_deref(),
        Some(store.join("malformed.json").to_str().unwrap())
    );
}

#[test]
fn list_page_walks_opaque_manifest_keysets_without_parsing_the_remainder() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let store = dir.path().join("store");
    for id in ["fixture@a", "fixture@b", "fixture@c"] {
        let mut record = fixture_record(source.path(), &dir.path().join(id));
        rebind_handle(&mut record, id.to_string());
        fs::create_dir_all(&store).unwrap();
        fs::write(
            store.join(format!("{id}.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
    }
    // This would be reported only on a page that reaches it, not parsed during
    // the first page's bounded walk.
    fs::write(store.join("fixture@z.json"), "not json\n").unwrap();

    let first = list_page_with_store(
        &store,
        WorktreeListOptions {
            limit: 2,
            cursor: None,
        },
    )
    .unwrap();
    assert_eq!(
        first
            .worktrees
            .iter()
            .map(|record| &record.id)
            .collect::<Vec<_>>(),
        ["fixture@a", "fixture@b"]
    );
    assert!(first.diagnostics.is_empty());
    let cursor = first.next_cursor.clone().expect("opaque continuation");
    assert_ne!(cursor, "fixture@b");
    assert!(!cursor.contains("fixture@b"));
    assert_eq!(
        super::store_ops::decode_worktree_list_cursor(&cursor).unwrap(),
        "fixture@b"
    );
    assert_eq!(
        first.next_command.as_deref(),
        Some(format!("homeboy worktree list --limit 2 --cursor {cursor}").as_str())
    );
    assert!(first.truncated);

    // The filename keyset boundary still advances when the returned record is
    // deleted between requests.
    fs::remove_file(store.join("fixture@b.json")).unwrap();

    let second = list_page_with_store(
        &store,
        WorktreeListOptions {
            limit: 2,
            cursor: Some(cursor),
        },
    )
    .unwrap();
    assert_eq!(
        second
            .worktrees
            .iter()
            .map(|record| &record.id)
            .collect::<Vec<_>>(),
        ["fixture@c"]
    );
    assert_eq!(second.diagnostics.len(), 1);
    assert!(second.next_cursor.is_none());
    assert!(!second.truncated);
}

#[test]
fn list_page_rejects_malformed_and_version_mismatched_cursors() {
    for cursor in [
        "not-a-worktree-list-cursor".to_string(),
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::json!({
                "schema": "homeboy/worktree-list-cursor/v0",
                "manifest_name": "fixture@a"
            })
            .to_string(),
        ),
    ] {
        let error = super::store_ops::decode_worktree_list_cursor(&cursor).unwrap_err();
        assert_eq!(
            error.code,
            crate::error::ErrorCode::ValidationInvalidArgument
        );
        assert_eq!(error.details["field"], "cursor");
    }
}

#[test]
fn cleanup_retires_missing_worktrees_even_when_the_source_is_gone() {
    use crate::test_support::with_isolated_home;

    with_isolated_home(|_| {
        let dir = tempfile::tempdir().unwrap();
        let source = git_repo();
        let store = dir.path().join("store");
        let mut unrepairable = fixture_record(
            &dir.path().join("removed-source"),
            &dir.path().join("unrepairable@task"),
        );
        unrepairable.component_id = "unrepairable".to_string();
        rebind_handle(&mut unrepairable, "unrepairable@task".to_string());
        write_record(&store, &unrepairable).unwrap();
        let removable_worktree = sibling_worktree_path(source.path(), "cleanup-continues");
        let mut removable = fixture_record(source.path(), &removable_worktree);
        rebind_handle(&mut removable, "fixture@cleanup-continues".to_string());
        write_record(&store, &removable).unwrap();

        let output = cleanup_with_store(
            WorktreeCleanupOptions {
                force: false,
                dry_run: false,
                cleanup_branches: false,
                allow_unmerged_branches: false,
                reaper: None,
            },
            &store,
        )
        .unwrap();
        let skipped = read_record(&store, &unrepairable.id).unwrap();
        let removed = read_record(&store, &removable.id).unwrap();

        assert_eq!(output.counts.candidates, 2);
        assert_eq!(output.counts.removed, 2);
        assert_eq!(output.counts.skipped, 0);
        assert_eq!(output.counts.reconciliation_blockers, 0);
        assert_eq!(skipped.state, TaskWorktreeState::Removed);
        assert_eq!(removed.state, TaskWorktreeState::Removed);
    });
}

#[test]
fn cleanup_skips_dirty_worktree_without_force() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let worktree = sibling_worktree_path(source.path(), "dirty-cleanup-refused");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "dirty-cleanup-refused",
            &worktree.to_string_lossy(),
        ],
    );
    fs::write(worktree.join("dirty.txt"), "dirty\n").unwrap();
    let store = dir.path().join("store");
    let mut dirty_record = fixture_record(source.path(), &worktree);
    rebind_handle(&mut dirty_record, "fixture@dirty".to_string());
    let mut safe_record = fixture_record(
        source.path(),
        &sibling_worktree_path(source.path(), "missing-after-dirty"),
    );
    rebind_handle(&mut safe_record, "fixture@missing".to_string());
    write_record(&store, &dirty_record).unwrap();
    write_record(&store, &safe_record).unwrap();

    let output = cleanup_with_store(
        WorktreeCleanupOptions {
            force: false,
            dry_run: false,
            cleanup_branches: false,
            allow_unmerged_branches: false,
            reaper: None,
        },
        &store,
    )
    .unwrap();
    let updated = read_record(&store, &dirty_record.id).unwrap();

    assert_eq!(output.counts.candidates, 1);
    assert_eq!(output.counts.removed, 1);
    assert_eq!(output.counts.skipped, 1);
    assert_eq!(output.counts.reconciliation_blockers, 0);
    assert_eq!(output.skipped[0].record.id, dirty_record.id);
    assert!(output.skipped[0]
        .reasons
        .iter()
        .any(|reason| reason == "dirty worktree"));
    assert_eq!(updated.state, TaskWorktreeState::Active);
    assert!(worktree.exists());
}

#[test]
fn cleanup_force_still_skips_primary_checkout_hard_gate() {
    // Cleanup takes the registry lease under the ambient home; isolate it so a
    // concurrent test's home teardown cannot race this one.
    crate::test_support::with_isolated_home(|_| {
        let dir = tempfile::tempdir().unwrap();
        let source = git_repo();
        let store = dir.path().join("store");
        let record = fixture_record(source.path(), source.path());
        write_record(&store, &record).unwrap();

        let output = cleanup_with_store(
            WorktreeCleanupOptions {
                force: true,
                dry_run: false,
                cleanup_branches: false,
                allow_unmerged_branches: false,
                reaper: None,
            },
            &store,
        )
        .unwrap();
        let updated = read_record(&store, &record.id).unwrap();

        assert_eq!(output.counts.candidates, 0);
        assert_eq!(output.counts.removed, 0);
        assert_eq!(output.counts.skipped, 1);
        assert_eq!(output.counts.reconciliation_blockers, 0);
        assert!(output.skipped[0]
            .reasons
            .iter()
            .any(|reason| reason == "refuses to remove primary checkout"));
        assert_eq!(updated.state, TaskWorktreeState::Active);
        assert!(source.path().exists());
    });
}

#[test]
fn cleanup_dry_run_reports_safe_candidate_without_removing() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let worktree = sibling_worktree_path(source.path(), "dry-run-cleanup");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "dry-run-cleanup",
            &worktree.to_string_lossy(),
        ],
    );
    let store = dir.path().join("store");
    let record = succeeded_record(source.path(), &worktree);
    write_record(&store, &record).unwrap();

    let output = cleanup_with_store(
        WorktreeCleanupOptions {
            force: false,
            dry_run: true,
            cleanup_branches: false,
            allow_unmerged_branches: false,
            reaper: None,
        },
        &store,
    )
    .unwrap();
    let updated = read_record(&store, &record.id).unwrap();

    assert!(output.dry_run);
    assert_eq!(output.counts.candidates, 1);
    assert_eq!(output.counts.removed, 0);
    assert_eq!(output.counts.skipped, 0);
    assert_eq!(output.candidates[0].record.id, record.id);
    assert!(!output.candidates[0].safety.worktree_missing);
    assert_eq!(updated.state, TaskWorktreeState::Active);
    assert!(worktree.exists());
}

#[test]
fn cleanup_page_paginates_real_candidates_and_preserves_page_options_in_continuation() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let first_path = sibling_worktree_path(source.path(), "page-first");
    let second_path = sibling_worktree_path(source.path(), "page-second");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "page-first",
            &first_path.to_string_lossy(),
        ],
    );
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "page-second",
            &second_path.to_string_lossy(),
        ],
    );
    let store = dir.path().join("store");
    let mut first = succeeded_record(source.path(), &first_path);
    rebind_handle(&mut first, "fixture@page-first".to_string());
    first.branch = "page-first".to_string();
    let mut second = succeeded_record(source.path(), &second_path);
    rebind_handle(&mut second, "fixture@page-second".to_string());
    second.branch = "page-second".to_string();
    write_record(&store, &first).unwrap();
    // Batched probes must return the same registry order on every plan.
    write_record(&store, &second).unwrap();
    for _ in 0..3 {
        let plan = cleanup_with_store(
            WorktreeCleanupOptions {
                force: false,
                dry_run: true,
                cleanup_branches: false,
                allow_unmerged_branches: false,
                reaper: None,
            },
            &store,
        )
        .unwrap();
        assert_eq!(
            plan.candidates
                .iter()
                .map(|candidate| candidate.record.id.as_str())
                .collect::<Vec<_>>(),
            vec![first.id.as_str(), second.id.as_str()]
        );
    }

    let first_page = cleanup_with_store_page(
        WorktreeCleanupPageOptions {
            cleanup: WorktreeCleanupOptions {
                force: false,
                dry_run: true,
                cleanup_branches: false,
                allow_unmerged_branches: false,
                reaper: None,
            },
            limit: 1,
            cursor: None,
            deadline: None,
        },
        &store,
    )
    .unwrap();
    assert_eq!(first_page.candidates.len(), 1);
    assert_eq!(
        first_page.next_cursor.as_deref(),
        Some("fixture@page-first")
    );
    assert_eq!(
        first_page.continuation.as_deref(),
        Some("homeboy cleanup --include task-worktrees --limit 1 --cursor fixture@page-first")
    );

    let second_page = cleanup_with_store_page(
        WorktreeCleanupPageOptions {
            cleanup: WorktreeCleanupOptions {
                force: false,
                dry_run: true,
                cleanup_branches: false,
                allow_unmerged_branches: false,
                reaper: None,
            },
            limit: 1,
            cursor: first_page.next_cursor,
            deadline: None,
        },
        &store,
    )
    .unwrap();
    assert_eq!(second_page.candidates.len(), 1);
    assert_eq!(second_page.candidates[0].record.id, "fixture@page-second");
    assert!(second_page.next_cursor.is_none());
}

#[test]
fn expired_cleanup_apply_keeps_the_unprocessed_candidate_active_and_replays_apply() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let worktree = sibling_worktree_path(source.path(), "expired-cleanup");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "expired-cleanup",
            &worktree.to_string_lossy(),
        ],
    );
    let store = dir.path().join("store");
    let record = succeeded_record(source.path(), &worktree);
    write_record(&store, &record).unwrap();

    let output = cleanup_with_store_page(
        WorktreeCleanupPageOptions {
            cleanup: WorktreeCleanupOptions {
                force: false,
                dry_run: false,
                cleanup_branches: true,
                allow_unmerged_branches: false,
                reaper: None,
            },
            limit: 7,
            cursor: None,
            deadline: Some(std::time::Instant::now()),
        },
        &store,
    )
    .unwrap();

    assert!(output.candidates.is_empty());
    assert!(output.removed.is_empty());
    assert_eq!(output.next_cursor, None);
    assert_eq!(
        output.continuation.as_deref(),
        Some("homeboy cleanup --include task-worktrees --limit 7 --apply")
    );
    // The finished, unowned record settles out of `active`, but the expired
    // page never removes it: it keeps its checkout for the replayed apply.
    assert_eq!(
        read_record(&store, &record.id).unwrap().state,
        TaskWorktreeState::Terminal
    );
    assert!(worktree.exists());
}

#[test]
fn cleanup_force_removes_dirty_worktree_after_homeboy_gates_pass() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let worktree = sibling_worktree_path(source.path(), "dirty-cleanup-forced");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "dirty-cleanup-forced",
            &worktree.to_string_lossy(),
        ],
    );
    fs::write(worktree.join("dirty.txt"), "dirty\n").unwrap();
    let store = dir.path().join("store");
    let record = succeeded_record(source.path(), &worktree);
    write_record(&store, &record).unwrap();

    let output = cleanup_with_store(
        WorktreeCleanupOptions {
            force: true,
            dry_run: false,
            cleanup_branches: false,
            allow_unmerged_branches: false,
            reaper: None,
        },
        &store,
    )
    .unwrap();
    let updated = read_record(&store, &record.id).unwrap();

    assert_eq!(output.counts.candidates, 1);
    assert_eq!(output.counts.removed, 1);
    assert_eq!(output.counts.skipped, 0);
    assert!(output.removed[0].removed);
    assert!(output.removed[0].safety.dirty);
    assert_eq!(updated.state, TaskWorktreeState::Removed);
    assert!(!worktree.exists());
}

fn sibling_worktree_path(source: &Path, suffix: &str) -> PathBuf {
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("source");
    source.with_file_name(format!("{name}-{suffix}-worktree"))
}

fn queue_options() -> WorktreeQueueCreateOptions {
    WorktreeQueueCreateOptions {
        repo: "homeboy".to_string(),
        requests: vec![
            WorktreeQueueCreateRequest {
                branch: "cook/one".to_string(),
                task_url: Some("https://github.com/Extra-Chill/homeboy/issues/5786".to_string()),
                task_ref: Some("Extra-Chill/homeboy#5786".to_string()),
                run_id: None,
                provider_lifecycle: None,
            },
            WorktreeQueueCreateRequest {
                branch: "cook/two".to_string(),
                task_url: Some("https://github.com/Extra-Chill/homeboy/issues/5786".to_string()),
                task_ref: Some("Extra-Chill/homeboy#5786".to_string()),
                run_id: None,
                provider_lifecycle: None,
            },
        ],
        from: "origin/main".to_string(),
        dry_run: true,
        retry_after_seconds: 30,
    }
}

#[test]
fn queue_create_dry_run_returns_queued_rows_with_exact_homeboy_commands() {
    use crate::test_support::with_isolated_home;

    with_isolated_home(|home| {
        let parent = home.path().join("Developer");
        let source = parent.join("queue-fixture");
        fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "homeboy@example.com"]);
        run_git(&source, &["config", "user.name", "Homeboy Test"]);
        fs::write(source.join("homeboy.json"), r#"{"id":"queue-fixture"}"#).unwrap();
        run_git(&source, &["add", "."]);
        run_git(&source, &["commit", "-q", "-m", "initial"]);
        write_component_registration(home.path(), "queue-fixture", &source);

        let mut options = queue_options();
        options.repo = "queue-fixture".to_string();
        options.from = "HEAD".to_string();
        let output = queue_create(options).unwrap();

        assert_eq!(output.schema, "homeboy/worktree-queue-create/v1");
        assert_eq!(output.rows.len(), 2);
        assert_eq!(
            output.rows[0].status,
            WorktreeQueueCreateStatus::WouldCreate
        );
        assert_eq!(output.rows[0].handle, "queue-fixture@cook-one");
        assert_eq!(
            output.rows[0].path.as_deref(),
            Some(
                parent
                    .canonicalize()
                    .unwrap()
                    .join("queue-fixture@cook-one")
                    .to_str()
                    .unwrap()
            )
        );
        assert_eq!(
            output.rows[0].command,
            vec![
                "homeboy",
                "worktree",
                "create",
                "queue-fixture",
                "--branch",
                "cook/one",
                "--from",
                "HEAD",
                "--task-url",
                "https://github.com/Extra-Chill/homeboy/issues/5786",
            ]
        );
        assert!(!parent.join("queue-fixture@cook-one").exists());
    });
}

#[test]
fn queue_create_records_successful_homeboy_worktree() {
    use crate::test_support::with_isolated_home;

    with_isolated_home(|home| {
        let parent = home.path().join("Developer");
        let source = parent.join("queue-fixture");
        let worktree_path = parent.join("queue-fixture@cook-one");
        if parent.exists() {
            fs::remove_dir_all(&parent).unwrap();
        }
        fs::create_dir_all(&parent).unwrap();
        fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "homeboy@example.com"]);
        run_git(&source, &["config", "user.name", "Homeboy Test"]);
        fs::write(source.join("README.md"), "initial\n").unwrap();
        fs::write(source.join("homeboy.json"), r#"{"id":"queue-fixture"}"#).unwrap();
        run_git(&source, &["add", "."]);
        run_git(&source, &["commit", "-q", "-m", "initial"]);
        write_component_registration(home.path(), "queue-fixture", &source);

        let output = queue_create(WorktreeQueueCreateOptions {
            repo: "queue-fixture".to_string(),
            requests: vec![WorktreeQueueCreateRequest {
                branch: "cook/one".to_string(),
                task_url: Some("https://github.com/Extra-Chill/homeboy/issues/5924".to_string()),
                task_ref: None,
                run_id: None,
                provider_lifecycle: None,
            }],
            from: "HEAD".to_string(),
            dry_run: false,
            retry_after_seconds: 30,
        })
        .unwrap();

        assert_eq!(
            output.rows[0].status,
            WorktreeQueueCreateStatus::Created,
            "queue row failed: {:?}",
            output.rows[0].error
        );
        assert_eq!(output.rows[0].handle, "queue-fixture@cook-one");
        assert!(output.rows[0].path.is_some());
        let record = resolve("queue-fixture@cook-one").expect("queued worktree record");
        assert!(Path::new(&record.worktree_path).exists());
        assert_eq!(
            PathBuf::from(&record.worktree_path).canonicalize().unwrap(),
            worktree_path.canonicalize().unwrap()
        );
        assert_eq!(record.branch, "cook/one");
        assert_eq!(record.base_ref, "HEAD");
        assert_eq!(
            record.task_url.as_deref(),
            Some("https://github.com/Extra-Chill/homeboy/issues/5924")
        );
    });
}

#[test]
fn queue_create_uses_runner_checkout_when_lab_snapshot_is_not_git_backed() {
    use crate::test_support::with_isolated_home;

    with_isolated_home(|home| {
        let runner_root = home.path().join("Developer");
        let source = runner_root.join("lab-fixture");
        let snapshot = runner_root.join("_lab_workspaces/job-123");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&snapshot).unwrap();
        run_git(&source, &["init", "-q"]);
        run_git(&source, &["config", "user.email", "homeboy@example.com"]);
        run_git(&source, &["config", "user.name", "Homeboy Test"]);
        fs::write(source.join("README.md"), "initial\n").unwrap();
        fs::write(source.join("homeboy.json"), r#"{"id":"lab-fixture"}"#).unwrap();
        fs::write(snapshot.join("homeboy.json"), r#"{"id":"lab-fixture"}"#).unwrap();
        run_git(&source, &["add", "."]);
        run_git(&source, &["commit", "-q", "-m", "initial"]);
        write_component_registration(home.path(), "lab-fixture", &snapshot);
        let _cwd = CurrentDirGuard::set(home.path());

        let output = queue_create(WorktreeQueueCreateOptions {
            repo: "lab-fixture".to_string(),
            requests: vec![WorktreeQueueCreateRequest {
                branch: "cook/lab".to_string(),
                task_url: None,
                task_ref: None,
                run_id: None,
                provider_lifecycle: None,
            }],
            from: "HEAD".to_string(),
            dry_run: false,
            retry_after_seconds: 30,
        })
        .unwrap();

        assert_eq!(
            output.rows[0].status,
            WorktreeQueueCreateStatus::Created,
            "queue row failed: {:?}",
            output.rows[0].error
        );
        let record = resolve("lab-fixture@cook-lab").expect("queued worktree record");
        assert_eq!(
            PathBuf::from(record.source_checkout),
            source.canonicalize().unwrap()
        );
        assert!(runner_root.join("lab-fixture@cook-lab").exists());
    });
}

struct CurrentDirGuard {
    prior: PathBuf,
}

impl CurrentDirGuard {
    fn set(path: &Path) -> Self {
        let prior = std::env::current_dir().unwrap();
        std::env::set_current_dir(path).unwrap();
        Self { prior }
    }
}

impl Drop for CurrentDirGuard {
    fn drop(&mut self) {
        std::env::set_current_dir(&self.prior).unwrap();
    }
}

fn reclaim_fixture() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    PathBuf,
    TaskWorktreeRecord,
) {
    let data_root = tempfile::tempdir().unwrap();
    let source = git_repo();
    let worktree = sibling_worktree_path(source.path(), "reclaim-fixture");
    run_git(
        source.path(),
        &["worktree", "add", "-b", "task", &worktree.to_string_lossy()],
    );
    let store = data_root.path().join("task-worktrees");
    let record = succeeded_record(source.path(), &worktree);
    write_record(&store, &record).unwrap();
    (data_root, source, worktree, record)
}

#[test]
fn reclaim_dry_run_plans_completed_loops_without_mutating() {
    let (data_root, _source, worktree, _) = reclaim_fixture();
    let output = reclaim_with_store(
        WorktreeReclaimOptions {
            dry_run: true,
            limit: 100,
            cleanup_branches: false,
            allow_unmerged_branches: false,
        },
        &data_root.path().join("task-worktrees"),
    )
    .unwrap();

    assert!(output.dry_run);
    assert_eq!(output.counts.candidates, 1);
    assert_eq!(output.counts.removed, 0);
    assert!(output.counts.reclaimable_bytes > 0);
    assert!(worktree.exists(), "a reclaim plan must not remove anything");
    let audit = reaping::read_task_worktree_reaping_audit_in_root(data_root.path()).unwrap();
    assert!(audit.is_empty(), "a reclaim plan must not audit a removal");
}

#[test]
fn reclaim_apply_removes_completed_loops_and_audits_reaping() {
    let (data_root, _source, worktree, record) = reclaim_fixture();
    let output = reclaim_with_store(
        WorktreeReclaimOptions {
            dry_run: false,
            limit: 100,
            cleanup_branches: false,
            allow_unmerged_branches: false,
        },
        &data_root.path().join("task-worktrees"),
    )
    .unwrap();

    assert_eq!(output.counts.removed, 1);
    assert_eq!(output.counts.skipped, 0);
    assert!(!worktree.exists());
    let audit = reaping::read_task_worktree_reaping_audit_in_root(data_root.path()).unwrap();
    assert_eq!(audit.len(), 1, "every removal must be reaping-audited");
    assert_eq!(audit[0].record_id, record.id);
    assert_eq!(audit[0].reason.as_deref(), Some("worktree reclaim"));
    assert_eq!(audit[0].run_id.as_deref(), Some("completed-owner"));
    assert!(
        audit[0].reaper.is_none(),
        "core reapers carry no CLI identity"
    );
    assert_eq!(audit[0].schema, TASK_WORKTREE_REAPING_AUDIT_SCHEMA);
}

#[test]
fn reclaim_refuses_claimed_workspace_and_names_the_holder() {
    let (data_root, _source, worktree, record) = reclaim_fixture();
    let claims = crate::workspace_claim::WorkspaceClaimStore::in_data_root(data_root.path());
    let workspace = WorkspaceIdentity::new(
        "task-worktree",
        format!("{}/{}", record.component_id, record.id),
    )
    .expect("fixture workspace identity");
    let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let _lease = claims
        .register_owner(
            workspace.clone(),
            "live-run-14709",
            crate::workspace_claim::MAX_WORKSPACE_CLAIM_TTL_MS,
            now,
        )
        .unwrap();

    let output = reclaim_with_store(
        WorktreeReclaimOptions {
            dry_run: true,
            limit: 100,
            cleanup_branches: false,
            allow_unmerged_branches: false,
        },
        &data_root.path().join("task-worktrees"),
    )
    .unwrap();

    assert_eq!(output.counts.removed, 0);
    assert_eq!(output.counts.skipped, 1);
    let skipped = &output.skipped[0];
    assert_eq!(skipped.live_owners, vec!["live-run-14709".to_string()]);
    assert!(
        skipped.reasons.iter().any(|reason| {
            reason.contains("live-run-14709")
                && reason.contains("refuses to reclaim")
                && reason.contains("durable live owner lease(s)")
        }),
        "the reclaim plan must attribute the claim to its holder run"
    );
    assert!(worktree.exists());

    // The lease expired: reclaim durably releases the stale registration.
    // Direct reaping refuses with the same attribution.
    let error = remove_with_store(
        WorktreeRemoveOptions {
            id: record.id.clone(),
            force: true,
            cleanup_branch: false,
            allow_unmerged_branch: false,
            reason: Some("test".to_string()),
            reaper: None,
        },
        &data_root.path().join("task-worktrees"),
    )
    .expect_err("claimed workspaces must refuse direct reaping");
    assert!(error.message.contains("live-run-14709"));
    let released = claims
        .prune_expired_owner_leases(
            &workspace.clone(),
            now + crate::workspace_claim::MAX_WORKSPACE_CLAIM_TTL_MS + 1,
        )
        .unwrap()
        .expect("expired owner lease is released");
    assert_eq!(released, vec!["live-run-14709".to_string()]);
    assert!(claims.owner_status(&workspace, now).unwrap().is_empty());

    let removed = remove_with_store(
        WorktreeRemoveOptions {
            id: record.id,
            force: false,
            cleanup_branch: false,
            allow_unmerged_branch: false,
            reason: Some("post-release".to_string()),
            reaper: Some("session:operator-1".to_string()),
        },
        &data_root.path().join("task-worktrees"),
    )
    .unwrap();
    assert!(removed.removed);
    let audit = reaping::read_task_worktree_reaping_audit_in_root(data_root.path()).unwrap();
    assert_eq!(
        audit.last().unwrap().reaper.as_deref(),
        Some("session:operator-1")
    );
}

#[test]
fn reclaim_skips_nonterminal_loops_without_leadership_over_lifecycle_owner() {
    let data_root = tempfile::tempdir().unwrap();
    let source = git_repo();
    let worktree = sibling_worktree_path(source.path(), "reclaim-nonterminal");
    run_git(
        source.path(),
        &["worktree", "add", "-b", "task", &worktree.to_string_lossy()],
    );
    let store = data_root.path().join("task-worktrees");
    let mut record = fixture_record(source.path(), &worktree);
    record.run_id = Some("live-owner".to_string());
    write_record(&store, &record).unwrap();

    let output = reclaim_with_store(
        WorktreeReclaimOptions {
            dry_run: false,
            limit: 100,
            cleanup_branches: false,
            allow_unmerged_branches: false,
        },
        &store,
    )
    .unwrap();

    assert_eq!(output.counts.removed, 0);
    assert_eq!(output.counts.skipped, 1);
    assert!(output.skipped[0]
        .reasons
        .iter()
        .any(|reason| reason.contains("live-owner")));
    assert!(worktree.exists());
}

#[test]
fn reaping_audit_rows_live_in_the_coordination_audit_and_survive_reopen() {
    let (data_root, _source, _worktree, record) = reclaim_fixture();
    let mut second = record.clone();
    rebind_handle(&mut second, "second-record".to_string());
    second.worktree_path = format!("{}-second", record.worktree_path);
    for (index, entry) in [&record, &second].into_iter().enumerate() {
        reaping::append_reaping_audit_in_root(
            data_root.path(),
            entry,
            2_000 + index as u64,
            Some("reopen"),
            None,
            true,
            index == 1,
        )
        .unwrap();
    }

    // Every append and read opens its own store handle, so this read is the
    // restart path: the rows are durable in the observation database.
    let audit = reaping::read_task_worktree_reaping_audit_in_root(data_root.path()).unwrap();
    let ids: Vec<_> = audit.iter().map(|entry| entry.record_id.as_str()).collect();
    assert_eq!(ids, vec![record.id.as_str(), "second-record"]);
    assert!(audit[1].branch_deleted && audit[0].force);

    let store = crate::observation::ObservationStore::open_initialized_for_lifecycle_at(
        crate::paths::observation_db_in_root(data_root.path()),
    )
    .unwrap();
    let rows = store
        .coordination_audit(
            TASK_WORKTREE_REAPING_AUDIT_NAMESPACE,
            &second.worktree_path,
            10,
        )
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].event, "removed");
    assert_eq!(
        rows[0].payload["schema"],
        TASK_WORKTREE_REAPING_AUDIT_SCHEMA
    );

    // A separate data root is a separate store.
    let other_root = tempfile::tempdir().unwrap();
    assert!(
        reaping::read_task_worktree_reaping_audit_in_root(other_root.path())
            .unwrap()
            .is_empty()
    );
}

// -- #14745: squash/rebase-merged worktree reclamation ----------------------
//
// `git merge-base --is-ancestor` (and the plain `rev-list` ancestry it
// mirrors) is permanently blind to a GitHub squash or rebase merge: both
// rewrite the landed commit(s), so the branch's original commit objects are
// never reachable from the target even though every line they touch already
// lives there. These tests build real repositories reproducing each case
// from the issue and prove `branch_content_merged_until` fixes exactly the
// squash/rebase cases while every existing safety predicate still fires.

/// `git_repo()`'s initial branch name depends on the ambient git
/// configuration. Pin it to a known name so `base_ref` can name it
/// explicitly instead of relying on the worktree-relative "HEAD" most other
/// fixtures in this file use (which resolves to the *worktree's own* tip,
/// not the shared source branch these tests need to diff against).
fn stable_main_branch(source: &Path) -> &'static str {
    run_git(source, &["branch", "-M", "main"]);
    "main"
}

#[test]
fn cleanup_reclaims_task_branch_merged_by_squash_rebase_or_fast_forward() {
    for strategy in ["squash", "rebase", "fast-forward"] {
        let dir = tempfile::tempdir().unwrap();
        let source = git_repo();
        let main = stable_main_branch(source.path());
        let worktree = sibling_worktree_path(source.path(), &format!("{strategy}-merged-cleanup"));
        run_git(
            source.path(),
            &["worktree", "add", "-b", "task", &worktree.to_string_lossy()],
        );
        // Two commits so a squash must combine more than one change: a
        // single-commit probe matching the branch one-for-one against the
        // squash commit would miss this failure mode.
        fs::write(worktree.join("task-1.txt"), "one\n").unwrap();
        run_git(&worktree, &["add", "."]);
        run_git(&worktree, &["commit", "-q", "-m", "task work 1"]);
        fs::write(worktree.join("task-2.txt"), "two\n").unwrap();
        run_git(&worktree, &["add", "."]);
        run_git(&worktree, &["commit", "-q", "-m", "task work 2"]);

        match strategy {
            // GitHub's "Squash and merge": one rewritten commit carries the
            // branch's combined diff.
            "squash" => {
                run_git(source.path(), &["merge", "--squash", "task"]);
                run_git(
                    source.path(),
                    &["commit", "-q", "-m", "squashed task work (#1)"],
                );
            }
            // GitHub's "Rebase and merge": each commit is replayed with a new
            // hash. Advance the target first, or the replay reproduces the
            // original SHAs byte for byte and ancestry still holds.
            "rebase" => {
                fs::write(source.path().join("main-1.txt"), "main\n").unwrap();
                run_git(source.path(), &["add", "."]);
                run_git(source.path(), &["commit", "-q", "-m", "main work 1"]);
                run_git(source.path(), &["cherry-pick", &format!("{main}..task")]);
            }
            // The ordinary case: plain ancestry governs.
            _ => run_git(source.path(), &["merge", "--ff-only", "task"]),
        }
        assert_eq!(
            run_git_status(
                source.path(),
                &["merge-base", "--is-ancestor", "task", main]
            )
            .is_ok(),
            strategy == "fast-forward",
            "{strategy}: only a fast-forward keeps the branch a plain ancestor, \
             or this case proves nothing"
        );

        let store = dir.path().join("store");
        let mut record = succeeded_record(source.path(), &worktree);
        record.base_ref = main.to_string();
        write_record(&store, &record).unwrap();

        let safety = safety_report(&record).unwrap();
        assert_eq!(
            safety.unpushed_commits, 0,
            "{strategy}: merged content must not block reclamation"
        );
        assert!(safety.safe, "{strategy}: {:?}", safety.reasons);

        let output = cleanup_with_store(
            WorktreeCleanupOptions {
                force: false,
                dry_run: false,
                cleanup_branches: true,
                allow_unmerged_branches: false,
                reaper: None,
            },
            &store,
        )
        .unwrap();

        assert_eq!(output.counts.candidates, 1, "{strategy}");
        assert_eq!(output.counts.removed, 1, "{strategy}");
        assert_eq!(output.counts.skipped, 0, "{strategy}");
        assert_eq!(output.counts.branches_deleted, 1, "{strategy}");
        assert!(!worktree.exists(), "{strategy}");
        assert!(
            !local_branch_present(source.path(), "task"),
            "{strategy}: merged branch is deleted"
        );
    }
}

#[test]
fn cleanup_retains_task_branch_with_genuinely_unmerged_commits() {
    // The content-containment probe must not paper over real unmerged work:
    // this branch was never merged into main by any means, squash or
    // otherwise, and must stay retained exactly as before.
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let main = stable_main_branch(source.path());
    let worktree = sibling_worktree_path(source.path(), "genuinely-unmerged-cleanup");
    run_git(
        source.path(),
        &["worktree", "add", "-b", "task", &worktree.to_string_lossy()],
    );
    fs::write(worktree.join("task.txt"), "task\n").unwrap();
    run_git(&worktree, &["add", "."]);
    run_git(&worktree, &["commit", "-q", "-m", "task work"]);

    let store = dir.path().join("store");
    let mut record = succeeded_record(source.path(), &worktree);
    record.base_ref = main.to_string();
    write_record(&store, &record).unwrap();

    let safety = safety_report(&record).unwrap();
    assert_eq!(safety.unpushed_commits, 1);
    assert!(!safety.safe);

    let output = cleanup_with_store(
        WorktreeCleanupOptions {
            force: false,
            dry_run: false,
            cleanup_branches: true,
            allow_unmerged_branches: false,
            reaper: None,
        },
        &store,
    )
    .unwrap();

    assert_eq!(output.counts.candidates, 0);
    assert_eq!(output.counts.removed, 0);
    assert_eq!(output.counts.skipped, 1);
    assert!(output.skipped[0]
        .reasons
        .iter()
        .any(|reason| reason.contains("unpushed commit")));
    assert!(worktree.exists());
}

// -- #16147: cleanup nominates what plain `remove` accepts -------------------
//
// On the Extra Chill controller, `worktree cleanup` listed one candidate
// while fifteen more task worktrees with a merged PR and a clean tree were
// removed by plain `homeboy worktree remove <handle>` (no --force), each
// reporting "branch is merged into the cleanup base ref". Cleanup's
// succeeded-finalization gate was the drift: a merged branch is the same
// terminal evidence `remove` accepts, so cleanup must nominate it whether or
// not the lifecycle owner recorded a succeeded finalization. Unmerged owned
// work still waits for that finalization, and dirty trees stay retained.
#[test]
fn cleanup_nominates_squash_merged_clean_owned_worktree_without_succeeded_finalization() {
    let dir = tempfile::tempdir().unwrap();
    let source = git_repo();
    let main = stable_main_branch(source.path());
    let store = dir.path().join("store");

    // Merged + clean: one commit, squash-merged into main (ancestry rewritten
    // like a GitHub "Squash and merge"), run-owned without a succeeded
    // finalization — exactly what plain `remove` accepted in the field.
    let merged_worktree = sibling_worktree_path(source.path(), "owned-squash-merged");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "task-merged",
            &merged_worktree.to_string_lossy(),
        ],
    );
    fs::write(merged_worktree.join("merged.txt"), "merged work\n").unwrap();
    run_git(&merged_worktree, &["add", "."]);
    run_git(
        &merged_worktree,
        &["commit", "-q", "-m", "merged task work"],
    );
    run_git(source.path(), &["merge", "--squash", "task-merged"]);
    run_git(
        source.path(),
        &["commit", "-q", "-m", "squashed merged task work (#16147)"],
    );
    assert!(
        run_git_status(
            source.path(),
            &["merge-base", "--is-ancestor", "task-merged", main]
        )
        .is_err(),
        "the squash rewrite must actually defeat plain ancestry, or this test proves nothing"
    );
    let mut merged_record = fixture_record(source.path(), &merged_worktree);
    rebind_handle(&mut merged_record, "fixture@task-merged".to_string());
    merged_record.branch = "task-merged".to_string();
    merged_record.base_ref = main.to_string();
    merged_record.run_id = Some("cook-owner-1".to_string());
    merged_record.terminal_disposition = Some("failed".to_string());
    write_record(&store, &merged_record).unwrap();

    // Unmerged + owned: genuine in-flight work that still waits for its
    // lifecycle owner's succeeded finalization.
    let unmerged_worktree = sibling_worktree_path(source.path(), "owned-unmerged");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "task-unmerged",
            &unmerged_worktree.to_string_lossy(),
        ],
    );
    fs::write(unmerged_worktree.join("unmerged.txt"), "in flight\n").unwrap();
    run_git(&unmerged_worktree, &["add", "."]);
    run_git(
        &unmerged_worktree,
        &["commit", "-q", "-m", "unmerged task work"],
    );
    let mut unmerged_record = fixture_record(source.path(), &unmerged_worktree);
    rebind_handle(&mut unmerged_record, "fixture@task-unmerged".to_string());
    unmerged_record.branch = "task-unmerged".to_string();
    unmerged_record.base_ref = main.to_string();
    unmerged_record.run_id = Some("cook-owner-2".to_string());
    unmerged_record.terminal_disposition = None;
    write_record(&store, &unmerged_record).unwrap();

    // Merged + dirty: containment answers "is the committed work landed?",
    // never "is this checkout safe to delete right now?".
    let dirty_worktree = sibling_worktree_path(source.path(), "owned-dirty-merged");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "task-dirty",
            &dirty_worktree.to_string_lossy(),
        ],
    );
    fs::write(dirty_worktree.join("dirty.txt"), "dirty work\n").unwrap();
    run_git(&dirty_worktree, &["add", "."]);
    run_git(&dirty_worktree, &["commit", "-q", "-m", "dirty task work"]);
    run_git(source.path(), &["merge", "--squash", "task-dirty"]);
    run_git(
        source.path(),
        &["commit", "-q", "-m", "squashed dirty task work (#16147)"],
    );
    fs::write(dirty_worktree.join("scratch.txt"), "not committed\n").unwrap();
    let mut dirty_record = fixture_record(source.path(), &dirty_worktree);
    rebind_handle(&mut dirty_record, "fixture@task-dirty".to_string());
    dirty_record.branch = "task-dirty".to_string();
    dirty_record.base_ref = main.to_string();
    dirty_record.run_id = Some("cook-owner-3".to_string());
    dirty_record.terminal_disposition = Some("failed".to_string());
    write_record(&store, &dirty_record).unwrap();

    // Pristine + owned: a Lab Cook destination stays at its base until
    // promotion. Its tip is trivially "merged", but no work exists to have
    // landed, so it waits for its owner like any in-flight work.
    let pristine_worktree = sibling_worktree_path(source.path(), "owned-pristine");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-b",
            "task-pristine",
            &pristine_worktree.to_string_lossy(),
        ],
    );
    let mut pristine_record = fixture_record(source.path(), &pristine_worktree);
    rebind_handle(&mut pristine_record, "fixture@task-pristine".to_string());
    pristine_record.branch = "task-pristine".to_string();
    pristine_record.base_ref = main.to_string();
    pristine_record.run_id = Some("cook-owner-4".to_string());
    pristine_record.terminal_disposition = None;
    write_record(&store, &pristine_record).unwrap();

    // Plain `remove` (no --force) accepts the merged, clean worktree: the
    // shared predicate `cleanup` must nominate the same set.
    let merged_safety = safety_report(&merged_record).unwrap();
    assert!(merged_safety.safe, "reasons: {:?}", merged_safety.reasons);

    let options = WorktreeCleanupOptions {
        force: false,
        dry_run: true,
        cleanup_branches: false,
        allow_unmerged_branches: false,
        reaper: None,
    };
    let plan = cleanup_with_store(options.clone(), &store).unwrap();
    assert_eq!(plan.counts.candidates, 1, "skipped: {:?}", plan.skipped);
    assert_eq!(plan.candidates[0].record.id, "fixture@task-merged");
    assert_eq!(plan.counts.removed, 0, "dry run must not remove");
    assert_eq!(plan.counts.skipped, 3);
    assert!(merged_worktree.exists());

    let applied = cleanup_with_store(
        WorktreeCleanupOptions {
            dry_run: false,
            ..options
        },
        &store,
    )
    .unwrap();

    assert_eq!(applied.counts.candidates, 1);
    assert_eq!(applied.counts.removed, 1);
    assert_eq!(applied.removed[0].record.id, "fixture@task-merged");
    assert!(
        !merged_worktree.exists(),
        "merged, clean worktree must be reclaimed without a succeeded finalization"
    );

    assert_eq!(applied.counts.skipped, 3);
    let skipped_reasons = |id: &str| -> Vec<String> {
        applied
            .skipped
            .iter()
            .find(|skipped| skipped.record.id == id)
            .unwrap_or_else(|| panic!("{id} must be skipped"))
            .reasons
            .clone()
    };
    assert!(
        skipped_reasons("fixture@task-unmerged")
            .iter()
            .any(|reason| reason.contains("explicit succeeded finalization from lifecycle owner")),
        "unmerged owned work still waits for its lifecycle owner"
    );
    assert!(unmerged_worktree.exists());
    assert!(
        skipped_reasons("fixture@task-pristine")
            .iter()
            .any(|reason| reason.contains("explicit succeeded finalization from lifecycle owner")),
        "a branch that never moved is no evidence that work landed"
    );
    assert!(pristine_worktree.exists());
    assert!(
        skipped_reasons("fixture@task-dirty")
            .iter()
            .any(|reason| reason == "dirty worktree"),
        "a dirty tree stays retained even when its branch is merged"
    );
    assert!(dirty_worktree.exists());
}

/// `run_git` (this module's test helper) panics on a nonzero exit; these
/// tests need the exit code itself to assert what plain ancestry does and
/// does not see, so shell out directly instead.
fn run_git_status(path: &Path, args: &[&str]) -> std::result::Result<(), ()> {
    std::process::Command::new("git")
        .args(args)
        .current_dir(path)
        .status()
        .map_err(|_| ())
        .and_then(|status| if status.success() { Ok(()) } else { Err(()) })
}

fn orphan_remove_options(id: &str, force: bool) -> WorktreeRemoveOptions {
    WorktreeRemoveOptions {
        id: id.to_string(),
        force,
        cleanup_branch: true,
        allow_unmerged_branch: false,
        reason: None,
        reaper: None,
    }
}

/// Both the worktree and the recorded source checkout are deleted: the record
/// is an orphan and only its metadata remains (#16028).
fn orphan_record_fixture(data_root: &Path) -> (PathBuf, TaskWorktreeRecord) {
    let scratch = data_root.join("deleted-scratch");
    let source = scratch.join("clone");
    let worktree = scratch.join("clone-task-worktree");
    let store = data_root.join("task-worktrees");
    let record = fixture_record(&source, &worktree);
    write_record(&store, &record).unwrap();
    assert!(!source.exists() && !worktree.exists());
    (store, record)
}

#[test]
fn orphan_worktree_record_is_retired_as_metadata_and_no_longer_listed() {
    let data_root = tempfile::tempdir().unwrap();
    let (store, record) = orphan_record_fixture(data_root.path());

    // A live owner lease still refuses retirement.
    let claims = workspace_claim_store_for_worktrees(&store).unwrap();
    let now = now_ms();
    let owner = claims
        .register_owner(
            record.effective_workspace_identity().unwrap(),
            "live-agent",
            60_000,
            now,
        )
        .unwrap();
    let error = remove_with_store(orphan_remove_options(&record.id, true), &store)
        .expect_err("orphan retirement must honor durable live owners");
    assert!(error.message.contains("durable live owner"));
    claims.release_owner(&owner, now + 1).unwrap();

    let removed = remove_with_store(orphan_remove_options(&record.id, false), &store).unwrap();
    assert!(removed.removed);
    assert_eq!(removed.record.state, TaskWorktreeState::Removed);
    assert_eq!(removed.record.lifecycle_revision, 1);
    assert!(removed.safety.worktree_missing);
    assert!(removed.safety.source_checkout_missing);
    assert!(!removed.branch_cleanup.deleted);
    assert_eq!(
        removed.branch_cleanup.status,
        BranchCleanupStatus::Preserved
    );
    // Metadata-only: no filesystem path was created or touched.
    assert!(!data_root.path().join("deleted-scratch").exists());
    assert_eq!(
        read_record(&store, &record.id).unwrap().state,
        TaskWorktreeState::Removed
    );
    assert!(list_with_store(&store)
        .unwrap()
        .worktrees
        .iter()
        .all(|listed| listed.id != record.id));
}

#[test]
fn orphan_worktree_record_status_reports_missing_flags() {
    use crate::test_support::with_isolated_home;

    with_isolated_home(|home| {
        let data_root = tempfile::tempdir().unwrap();
        let (store, record) = orphan_record_fixture(data_root.path());
        assert_orphan_status(&store, &record);

        // The reported case: the component is registered to a new checkout
        // whose parent does not contain the deleted scratch worktree. Status
        // must still report the orphan instead of adopting that checkout.
        let registered_root = git_repo();
        let registered = registered_root.path().join("checkouts").join("fixture");
        fs::create_dir_all(registered.parent().unwrap()).unwrap();
        run_git(
            registered_root.path(),
            &["clone", "-q", ".", &registered.to_string_lossy()],
        );
        write_component_registration(home.path(), "fixture", &registered);
        assert_orphan_status(&store, &record);
        let removed = remove_with_store(orphan_remove_options(&record.id, true), &store).unwrap();
        assert_eq!(removed.record.state, TaskWorktreeState::Removed);
        assert!(registered.join("README.md").exists());
    });
}

fn assert_orphan_status(store: &Path, record: &TaskWorktreeRecord) {
    let status = status_with_store(&record.id, store).unwrap();
    let safety = status
        .safety
        .expect("orphan status carries a safety report");
    assert!(safety.worktree_missing);
    assert!(safety.source_checkout_missing);
    assert!(!safety.safe);
    assert!(safety
        .reasons
        .iter()
        .any(|reason| reason.starts_with("source_checkout_missing")));
    assert!(safety
        .reasons
        .iter()
        .any(|reason| reason.contains("homeboy worktree remove fixture@task")));
    assert_eq!(status.record.state, TaskWorktreeState::Active);
    assert_eq!(
        read_record(store, &record.id).unwrap().source_checkout,
        record.source_checkout,
        "status must not rewrite the orphan's recorded source checkout"
    );
}

#[test]
fn orphan_worktree_record_create_identity_error_names_remove_command() {
    let data_root = tempfile::tempdir().unwrap();
    let (_store, record) = orphan_record_fixture(data_root.path());
    let source = git_repo();
    let source = source.path().canonicalize().unwrap();
    let worktree = sibling_worktree_path(&source, "task");
    let identity = task_worktree_workspace_identity(&record.component_id, &record.id).unwrap();

    let error = verify_create_record_identity(
        &record,
        &record.component_id,
        &source,
        &worktree,
        &record.branch,
        &identity,
    )
    .expect_err("an orphan record cannot prove a new checkout's identity");
    assert!(error.hints.iter().any(|hint| hint
        .message
        .contains("homeboy worktree remove fixture@task")));
}

#[test]
fn orphan_worktree_record_existing_worktree_outside_parent_is_still_refused() {
    let data_root = tempfile::tempdir().unwrap();
    let store = data_root.path().join("task-worktrees");
    // Nest the checkout so its parent excludes the sibling `elsewhere` dir.
    let source_root = git_repo();
    let source = source_root.path().join("checkouts").join("source");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    run_git(
        source_root.path(),
        &["clone", "-q", ".", &source.to_string_lossy()],
    );
    let worktree = source_root
        .path()
        .join("elsewhere")
        .join("outside-worktree");
    run_git(
        &source,
        &["worktree", "add", "-b", "task", &worktree.to_string_lossy()],
    );
    let record = fixture_record(&source, &worktree);
    write_record(&store, &record).unwrap();
    assert!(!is_orphan_record(&record));

    let error = remove_with_store(orphan_remove_options(&record.id, true), &store)
        .expect_err("an existing worktree outside the parent keeps the hard gate");
    assert!(
        error.message.contains("hard removal safety gates")
            && error
                .details
                .to_string()
                .contains("outside the component checkout parent"),
        "{error:?}"
    );
    assert!(worktree.exists());
    assert_eq!(
        read_record(&store, &record.id).unwrap().state,
        TaskWorktreeState::Active
    );

    // A deleted source checkout does not turn an existing worktree into an
    // orphan: removal still refuses instead of retiring metadata.
    let mut source_gone = record.clone();
    source_gone.source_checkout = data_root
        .path()
        .join("deleted-source")
        .to_string_lossy()
        .to_string();
    write_record(&store, &source_gone).unwrap();
    assert!(!is_orphan_record(&source_gone));
    remove_with_store(orphan_remove_options(&record.id, true), &store)
        .expect_err("an existing worktree is never retired as an orphan");
    assert!(worktree.exists());
    assert_eq!(
        read_record(&store, &record.id).unwrap().state,
        TaskWorktreeState::Active
    );
}

#[test]
fn orphan_worktree_record_missing_worktree_with_existing_source_keeps_current_behavior() {
    let data_root = tempfile::tempdir().unwrap();
    let store = data_root.path().join("task-worktrees");
    let source = git_repo();
    let worktree = sibling_worktree_path(source.path(), "gone");
    let record = fixture_record(source.path(), &worktree);
    write_record(&store, &record).unwrap();
    assert!(!is_orphan_record(&record));

    let status = status_with_store(&record.id, &store).unwrap();
    let safety = status.safety.unwrap();
    assert!(safety.worktree_missing);
    assert!(!safety.source_checkout_missing);
    assert!(safety.path_contained);
    assert!(safety.safe);

    let removed = remove_with_store(orphan_remove_options(&record.id, false), &store).unwrap();
    assert!(removed.removed);
    assert!(!removed.safety.source_checkout_missing);
    assert_ne!(
        removed.branch_cleanup.reason.as_deref().unwrap_or_default(),
        "orphan record: source checkout is missing, so no branch was inspected or deleted"
    );
    assert!(source.path().exists());
}

/// A primary checkout with an `origin` remote and an unrecorded linked
/// worktree on `task` holding one local commit (#16310).
#[test]
fn create_clears_an_unrecorded_checkout_at_its_path_and_preserves_its_work() {
    for dirty in [false, true] {
        crate::test_support::with_isolated_home(|home| {
            let (source, options) = registered_create_fixture(home.path(), "orphan-admit");
            let bare = home.path().join("origin.git");
            run_git(
                &source,
                &["clone", "--bare", "-q", ".", &bare.to_string_lossy()],
            );
            run_git(
                &source,
                &["remote", "add", "origin", &bare.to_string_lossy()],
            );
            run_git(&source, &["fetch", "-q", "origin"]);
            // A checkout left at the task path with no Homeboy record.
            let path = source
                .parent()
                .unwrap()
                .join(format!("orphan-admit@{}", branch_slug(&options.branch)));
            run_git(
                &source,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &options.branch,
                    &path.to_string_lossy(),
                ],
            );
            if dirty {
                fs::write(path.join("README.md"), "edited\n").unwrap();
                fs::write(path.join("wip.txt"), "unsaved\n").unwrap();
            }

            let created = create(options).expect("admission proceeds over an orphan");

            let orphan = created.orphan.expect("orphan disposition is reported");
            assert_eq!(
                PathBuf::from(&orphan.path),
                path.canonicalize().unwrap(),
                "{orphan:?}"
            );
            assert_eq!(PathBuf::from(&created.record.worktree_path), path);
            assert!(!path.join("wip.txt").exists(), "fresh checkout");
            if dirty {
                assert_eq!(orphan.action, WorktreeOrphanAction::Preserved);
                assert!(orphan
                    .reasons
                    .iter()
                    .any(|reason| reason == "dirty worktree"));
                let preserved = orphan.preserved_ref.expect("preserved ref");
                let show = |file: &str| {
                    crate::test_support::git_command_output(
                        &source,
                        &["show", &format!("{preserved}:{file}")],
                    )
                    .trim()
                    .to_string()
                };
                assert_eq!(show("wip.txt"), "unsaved");
                assert_eq!(show("README.md"), "edited");
            } else {
                assert_eq!(orphan.action, WorktreeOrphanAction::Reclaimed);
                assert!(orphan.preserved_ref.is_none() && orphan.reasons.is_empty());
            }
        });
    }
}

fn unrecorded_worktree_fixture() -> (tempfile::TempDir, tempfile::TempDir, PathBuf) {
    let source = git_repo();
    let remote = tempfile::tempdir().unwrap();
    let bare = remote.path().join("origin.git");
    run_git(
        source.path(),
        &["clone", "--bare", "-q", ".", &bare.to_string_lossy()],
    );
    run_git(
        source.path(),
        &["remote", "add", "origin", &bare.to_string_lossy()],
    );
    run_git(source.path(), &["fetch", "-q", "origin"]);
    run_git(source.path(), &["remote", "set-head", "origin", "-a"]);
    let worktree = sibling_worktree_path(source.path(), "unrecorded");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task",
            &worktree.to_string_lossy(),
        ],
    );
    fs::write(worktree.join("task.txt"), "task\n").unwrap();
    run_git(&worktree, &["add", "."]);
    run_git(&worktree, &["commit", "-q", "-m", "task"]);
    (source, remote, worktree)
}

/// Age the files that record a worktree's `HEAD` movement past the
/// unrecorded idle floor.
fn backdate_worktree_activity(worktree: &Path) {
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86_400);
    let git_dir = PathBuf::from(
        String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "--path-format=absolute", "--git-dir"])
                .current_dir(worktree)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim(),
    );
    for path in [git_dir.join("HEAD"), git_dir.join("logs/HEAD")] {
        if let Ok(file) = fs::File::open(&path) {
            let _ = file.set_modified(old);
        }
    }
}

fn unrecorded_store() -> (tempfile::TempDir, PathBuf) {
    let data_root = tempfile::tempdir().unwrap();
    let store = data_root.path().join("task-worktrees");
    (data_root, store)
}

#[test]
fn unrecorded_worktree_with_unpushed_work_is_an_orphan_that_removal_refuses() {
    let (_source, _remote, worktree) = unrecorded_worktree_fixture();
    let (_data_root, store) = unrecorded_store();
    let id = worktree.to_string_lossy().to_string();

    let status = status_with_store(&id, &store).expect("unrecorded worktree status");
    assert_eq!(
        status.record.terminal_disposition.as_deref(),
        Some(UNRECORDED_WORKTREE_LIVENESS)
    );
    let safety = status.safety.expect("unrecorded status reports safety");
    assert!(!safety.safe);
    assert_eq!(safety.unpushed_commits, 1);
    assert!(safety.path_contained && !safety.primary_checkout);
    assert!(safety.reasons[0].starts_with(UNRECORDED_WORKTREE_LIVENESS));

    let error = remove_with_store(orphan_remove_options(&id, true), &store)
        .expect_err("--force never discards unpushed work without a record");
    assert!(error.message.contains("not safe to remove"), "{error:?}");
    assert!(worktree.exists());
}

#[test]
fn unrecorded_worktree_reachable_from_a_remote_ref_is_removed() {
    let (source, _remote, worktree) = unrecorded_worktree_fixture();
    let (_data_root, store) = unrecorded_store();
    run_git(&worktree, &["push", "-q", "origin", "task"]);
    run_git(source.path(), &["fetch", "-q", "origin"]);
    let id = worktree.to_string_lossy().to_string();
    // Whole-worktree removal also reclaims ignored build output (#15926).
    run_git(&worktree, &["config", "core.excludesfile", "/dev/null"]);
    let exclude = source.path().join(".git/info/exclude");
    fs::write(exclude, "target/\n").unwrap();
    fs::create_dir_all(worktree.join("target/debug")).unwrap();
    fs::write(worktree.join("target/debug/build-output"), "rebuildable").unwrap();

    assert!(status_with_store(&id, &store).unwrap().safety.unwrap().safe);
    let removed = remove_with_store(orphan_remove_options(&id, false), &store).unwrap();
    assert!(removed.removed);
    assert_eq!(removed.record.state, TaskWorktreeState::Removed);
    assert_eq!(
        removed.branch_cleanup.status,
        BranchCleanupStatus::Preserved
    );
    assert!(!worktree.exists());
    // Removal never invents a record for the unrecorded worktree.
    assert!(!store
        .join(format!("{}.json", paths::sanitize_path_segment(&id)))
        .exists());
    run_git(source.path(), &["rev-parse", "--verify", "refs/heads/task"]);
}

#[test]
fn unrecorded_worktree_squash_merged_upstream_is_removed_but_dirt_and_stash_block() {
    let (source, _remote, worktree) = unrecorded_worktree_fixture();
    let (_data_root, store) = unrecorded_store();
    // Squash-merge `task` into the default branch and publish it; the task
    // branch never reaches the remote, as when a merged PR deletes its head.
    run_git(source.path(), &["merge", "--squash", "-q", "task"]);
    run_git(source.path(), &["commit", "-q", "-m", "squash task"]);
    run_git(source.path(), &["push", "-q", "origin", "HEAD"]);
    run_git(source.path(), &["fetch", "-q", "origin"]);
    let id = worktree.to_string_lossy().to_string();
    assert!(status_with_store(&id, &store).unwrap().safety.unwrap().safe);

    fs::write(worktree.join("scratch.txt"), "local\n").unwrap();
    let safety = status_with_store(&id, &store).unwrap().safety.unwrap();
    assert!(safety.dirty && !safety.safe);
    remove_with_store(orphan_remove_options(&id, false), &store)
        .expect_err("untracked work blocks removal");

    run_git(&worktree, &["stash", "push", "-q", "-u"]);
    let safety = status_with_store(&id, &store).unwrap().safety.unwrap();
    assert!(!safety.dirty && !safety.safe);
    assert!(safety
        .reasons
        .iter()
        .any(|reason| reason.contains("stash entry belongs to this worktree")));
    assert!(worktree.exists());

    run_git(&worktree, &["stash", "drop", "-q"]);
    let removed = remove_with_store(orphan_remove_options(&id, false), &store).unwrap();
    assert!(removed.removed);
    assert!(!worktree.exists());
}

#[test]
fn cleanup_offers_and_removes_unrecorded_worktrees_from_recorded_sources() {
    crate::test_support::with_isolated_home(|home| {
        let (source, _remote, worktree) = unrecorded_worktree_fixture();
        let (_data_root, store) = unrecorded_store();
        write_component_registration(home.path(), "fixture", source.path());
        run_git(&worktree, &["push", "-q", "origin", "task"]);
        let mut anchor = fixture_record(source.path(), &source.path().join("gone"));
        anchor.state = TaskWorktreeState::Removed;
        write_record(&store, &anchor).unwrap();
        let mut page = WorktreeCleanupPageOptions {
            cleanup: WorktreeCleanupOptions {
                force: false,
                dry_run: true,
                cleanup_branches: false,
                allow_unmerged_branches: false,
                reaper: None,
            },
            limit: usize::MAX,
            cursor: None,
            deadline: None,
        };
        let mut fresh = cleanup_with_store(page.cleanup.clone(), &store).unwrap();
        unrecorded::append_cleanup(&mut fresh, &page, &store).unwrap();
        assert!(
            fresh.candidates.is_empty(),
            "the idle floor protects new work"
        );
        backdate_worktree_activity(&worktree);
        let mut plan = cleanup_with_store(page.cleanup.clone(), &store).unwrap();
        unrecorded::append_cleanup(&mut plan, &page, &store).unwrap();
        assert_eq!(plan.candidates.len(), 1);
        assert!(plan.candidates[0].estimated_bytes > 0);
        assert_eq!(
            plan.counts.estimated_bytes,
            plan.candidates[0].estimated_bytes
        );
        assert!(worktree.exists());
        page.cleanup.dry_run = false;
        let mut applied = cleanup_with_store(page.cleanup.clone(), &store).unwrap();
        unrecorded::append_cleanup(&mut applied, &page, &store).unwrap();
        assert_eq!(applied.removed.len(), 1);
        assert_eq!(
            applied.counts.reclaimed_bytes,
            applied.counts.estimated_bytes
        );
        assert!(applied.counts.reclaimed_bytes > 0);
        assert!(!worktree.exists());
    });
}

#[test]
fn unrecorded_worktree_never_removes_primary_or_subdirectory_handles() {
    let (source, _remote, worktree) = unrecorded_worktree_fixture();
    let (_data_root, store) = unrecorded_store();
    for path in [source.path().to_path_buf(), worktree.join("subdir")] {
        fs::create_dir_all(&path).unwrap();
        assert!(
            remove_with_store(orphan_remove_options(&path.to_string_lossy(), true), &store)
                .is_err()
        );
        assert!(path.exists());
    }
    fs::remove_dir(worktree.join("subdir")).unwrap();
    run_git(
        source.path(),
        &["worktree", "remove", "--force", &worktree.to_string_lossy()],
    );
}

#[test]
fn recorded_worktree_path_resolves_to_its_record_handle() {
    let (_data_root, store) = unrecorded_store();
    let source = git_repo();
    let worktree = sibling_worktree_path(source.path(), "recorded");
    run_git(
        source.path(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task",
            &worktree.to_string_lossy(),
        ],
    );
    let record = fixture_record(source.path(), &worktree);
    write_record(&store, &record).unwrap();

    let status = status_with_store(&worktree.to_string_lossy(), &store).unwrap();
    assert_eq!(status.record.id, record.id);
    assert_eq!(status.record.terminal_disposition, None);
}
