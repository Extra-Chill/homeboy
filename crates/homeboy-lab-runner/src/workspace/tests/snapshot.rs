use super::git;

use std::fs;

use crate::workspace::sync::workspace_metadata_file;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use crate::workspace::snapshot::{
    copy_snapshot_to_directory, immutable_replay_snapshot,
    register_after_snapshot_directory_discovery_hook, snapshot_install_command, stream_snapshot,
    workspace_content_hash, workspace_content_hash_algorithm, workspace_content_hash_for_policy,
    workspace_content_manifest_and_hash_for_policy, workspace_content_manifest_for_policy,
    WORKSPACE_CONTENT_PERMISSION_PORTABLE, WORKSPACE_CONTENT_PERMISSION_UNIX_EXECUTABLE,
    WORKSPACE_CONTENT_PERMISSION_UNIX_OWNER_EXECUTABLE,
};

/// Parse `command` without executing it, under every POSIX shell on the host.
///
/// `sh -n` alone is a weak portability check. Where `/bin/sh` is bash, its
/// parser accepts bash-only syntax that dash rejects outright -- process
/// substitution `<(...)`, the `function` keyword, and array assignments -- so a
/// developer machine reports green while the runner's dash refuses the same
/// program. Preferring `dash` when it is installed makes the check as strict as
/// the shell that actually executes these commands (#10399).
///
/// A parse check cannot catch every bashism: `[[ ... ]]` and `((...))` parse as
/// ordinary words under dash and only fail when run. It does reliably catch the
/// structural errors this boundary keeps producing, including the assignment
/// prefix on a `(...)` subshell that both shells reject.
fn assert_parses_under_posix_shells(command: &str, label: &str) {
    let mut parsed_by = Vec::new();
    for shell in ["dash", "sh"] {
        let output = match std::process::Command::new(shell)
            .arg("-n")
            .arg("-c")
            .arg(command)
            .output()
        {
            Ok(output) => output,
            // `dash` is not installed everywhere; `sh` always is.
            Err(_) if shell == "dash" => continue,
            Err(error) => panic!("failed to run `{shell} -n` for {label}: {error}"),
        };
        assert!(
            output.status.success(),
            "{label} must parse under `{shell}`: {}\ncommand: {command}",
            String::from_utf8_lossy(&output.stderr)
        );
        parsed_by.push(shell);
    }
    assert!(
        parsed_by.contains(&"sh"),
        "{label} was never parsed by a shell"
    );
}

/// Seed a local runner definition into an explicitly injected config root.
///
/// `crate::create` writes through `PathRoots::from_environment`, which forces
/// callers onto `with_isolated_home` and therefore onto the process-global env
/// lock. Seeding the injected root keeps these tests parallel (#14362).
fn rooted_local_runner(roots: &homeboy_core::paths::PathRoots, id: &str, workspace_root: &Path) {
    use homeboy_core::config::ConfigEntity;
    fs::create_dir_all(<crate::Runner as ConfigEntity>::config_dir_in_root(
        roots.config(),
    ))
    .expect("runner config dir");
    let runner: crate::Runner = serde_json::from_str(&format!(
        r#"{{"id":"{id}","kind":"local","workspace_root":"{}"}}"#,
        workspace_root.display()
    ))
    .expect("runner spec");
    fs::write(
        <crate::Runner as ConfigEntity>::config_path_in_root(roots.config(), id),
        serde_json::to_string_pretty(&runner).expect("serialize runner"),
    )
    .expect("write runner config");
}

#[test]
fn snapshot_git_readback_failure_rolls_back_remote_workspace_and_registration() {
    if crate::test_support::isolated_process() {
        return;
    }
    let _path_guard = PATH_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .expect("PATH lock");
    crate::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().expect("source tempdir");
        fs::write(source.path().join("file.txt"), "snapshot\n").expect("source file");
        let runner_root = tempfile::tempdir().expect("runner root");
        let shim_root = tempfile::tempdir().expect("git shim root");
        let shim = shim_root.path().join("git");
        homeboy_test_support::write_executable(&shim, "#!/bin/sh\nif { [ \"$1\" = \"-C\" ] && [ \"$3\" = \"rev-parse\" ] && [ \"$4\" = \"HEAD\" ] && [ -e \"$2/.git/refs/notes/homeboy-snapshot\" ]; } || { [ \"$1\" = \"rev-parse\" ] && [ \"$2\" = \"HEAD\" ] && [ -e .git/refs/notes/homeboy-snapshot ]; }; then exit 1; fi\nexec /usr/bin/git \"$@\"\n", 0o755)
        .expect("write git shim");

        crate::create(
            &format!(
                r#"{{"id":"lab-readback-failure","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");
        let original_path = std::env::var_os("PATH").expect("PATH");
        let mut path_entries = vec![shim_root.path().display().to_string()];
        path_entries
            .extend(std::env::split_paths(&original_path).map(|path| path.display().to_string()));
        std::env::set_var("PATH", path_entries.join(":"));
        let result = sync_workspace(
            "lab-readback-failure",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::SnapshotGit,
                controller_routed_git: false,
                changed_since_base: None,
                git_fetch_refs: Vec::new(),
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        );
        std::env::set_var("PATH", original_path);

        let error = result.expect_err("required snapshot-git readback must fail");
        assert!(format!("{error:?}").contains("rev-parse"), "{error:?}");
        let workspaces_root = runner_root.path().join("_lab_workspaces");
        assert!(
            !workspaces_root.exists()
                || fs::read_dir(&workspaces_root)
                    .expect("read workspaces root")
                    .next()
                    .is_none(),
            "readback failure must remove the materialized remote workspace"
        );
        let (listed, exit_code) =
            list_workspaces("lab-readback-failure", 10).expect("list workspaces");
        assert_eq!(exit_code, 0);
        assert!(
            listed.workspaces.is_empty(),
            "readback failure must not register a workspace"
        );
    });
}
use crate::workspace::sync::{list_workspaces, sync_workspace};
use crate::workspace::types::{RunnerWorkspaceSyncMode, RunnerWorkspaceSyncOptions};

static PATH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static SOURCE_SYNC_EXCLUDES_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[test]
fn snapshot_git_reports_checkout_provenance_for_committed_harvest() {
    crate::test_support::with_isolated_home(|_| {
        let roots = homeboy_core::paths::PathRoots::from_environment().expect("roots");
        let source = tempfile::tempdir().expect("source workspace");
        let runner_root = tempfile::tempdir().expect("runner root");
        fs::write(source.path().join("file.txt"), "committed source\n").expect("source file");
        fs::create_dir_all(source.path().join("src/vendor")).expect("tracked vendor source");
        fs::create_dir_all(source.path().join("vendor")).expect("ignored dependency directory");
        fs::write(source.path().join(".gitignore"), "/vendor/\n/cache.txt\n")
            .expect("root-relative ignore rules");
        fs::write(
            source.path().join("src/vendor/library.js"),
            "tracked library\n",
        )
        .expect("tracked nested vendor file");
        fs::write(
            source.path().join("src/cache.txt"),
            "tracked cache source\n",
        )
        .expect("tracked nested same-named file");
        fs::write(
            source.path().join("vendor/autoload.php"),
            "ignored dependency\n",
        )
        .expect("ignored root dependency");
        fs::write(source.path().join("cache.txt"), "ignored cache\n").expect("ignored root file");
        std::process::Command::new("git")
            .args(["init", "--quiet", "-b", "main"])
            .current_dir(source.path())
            .status()
            .expect("initialize source repository");
        std::process::Command::new("git")
            .args(["add", "file.txt", ".gitignore", "src"])
            .current_dir(source.path())
            .status()
            .expect("stage source");
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=test@homeboy.invalid",
                "commit",
                "--quiet",
                "-m",
                "source",
            ])
            .current_dir(source.path())
            .status()
            .expect("commit source");
        let source_revision =
            homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD"]);
        rooted_local_runner(&roots, "lab-snapshot-harvest", runner_root.path());

        let (synced, _) = crate::workspace::sync::sync_workspace(
            "lab-snapshot-harvest",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::SnapshotGit,
                controller_routed_git: false,
                changed_since_base: None,
                git_fetch_refs: Vec::new(),
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("materialize local-only committed source");

        assert_eq!(synced.sync_mode, RunnerWorkspaceSyncMode::SnapshotGit);
        let materialized = Path::new(&synced.remote_path);
        assert_eq!(
            fs::read_to_string(materialized.join("src/vendor/library.js"))
                .expect("materialized tracked nested vendor source"),
            "tracked library\n"
        );
        assert_eq!(
            fs::read_to_string(materialized.join("src/cache.txt"))
                .expect("materialized tracked same-named file"),
            "tracked cache source\n"
        );
        assert!(!materialized.join("vendor").exists());
        assert!(!materialized.join("cache.txt").exists());
        assert_eq!(
            synced
                .materialization_plan
                .actual_materialization_mode
                .as_deref(),
            Some(RunnerWorkspaceSyncMode::SnapshotGit.as_str())
        );
        assert_eq!(
            homeboy_test_support::git::output(
                Path::new(&synced.remote_path),
                &["rev-parse", "HEAD"]
            ),
            source_revision
        );
        let mut snapshot = homeboy_core::source_snapshot::collect_local(
            "lab-snapshot-harvest",
            source.path(),
            Some(&synced.remote_path),
            "lab_offload",
        );
        snapshot.sync_excludes = synced.excludes.clone();
        snapshot.workspace_snapshot_identity = Some(synced.snapshot_identity.clone());
        let content_hash = workspace_content_hash(source.path(), &snapshot.sync_excludes)
            .expect("source content hash");
        let snapshot_json = serde_json::to_value(&snapshot).expect("snapshot JSON");
        let lab = serde_json::json!({
            "runner_id": "lab-snapshot-harvest",
            "remote_workspace": synced.remote_path.clone(),
            "sync_mode": synced.materialization_plan.actual_materialization_mode,
            "status": "offloaded",
            "source_snapshot": snapshot_json,
            "workspace_cleanliness": { "allow_dirty_lab_workspace": false },
            "workspace_verification": {
                "schema": "homeboy/lab-workspace-verification/v2",
                "identity": synced.snapshot_identity.clone(),
                "content_hash_algorithm": workspace_content_hash_algorithm(
                    super::super::snapshot::WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY,
                ).expect("content hash algorithm"),
                "permission_policy": super::super::snapshot::WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY,
                "content_hash": content_hash,
                "sync_excludes": snapshot.sync_excludes,
                "source_snapshot": snapshot.clone(),
                "primary_workspace": {
                    "identity": synced.snapshot_identity.clone(),
                    "remote_path": synced.remote_path.clone(),
                },
            },
        });
        let provenance = super::super::provenance::verify_lab_workspace(
            &synced.remote_path,
            Path::new(&synced.remote_path),
            snapshot,
            lab.clone(),
        )
        .expect("committed-harvest provenance");
        super::super::provenance::verify_lab_workspace_git_root(
            Path::new(&synced.remote_path),
            &provenance,
        )
        .expect("committed-harvest Git root");

        fs::write(
            Path::new(&synced.remote_path).join("unexpected.txt"),
            "unexpected\n",
        )
        .expect("write unexpected source change");
        let error = super::super::provenance::verify_lab_workspace_git_root(
            Path::new(&synced.remote_path),
            &provenance,
        )
        .expect_err("unexpected source change remains dirty");
        assert!(
            error.contains("content hash") || error.contains("cleanliness does not match"),
            "unexpected source change must remain bound to provenance: {error}"
        );
    });
}

#[test]
fn snapshot_git_carries_a_pinned_base_absent_from_destination_history() {
    crate::test_support::with_isolated_home(|_| {
        let roots = homeboy_core::paths::PathRoots::from_environment().expect("roots");
        let source = tempfile::tempdir().expect("source workspace");
        let runner_root = tempfile::tempdir().expect("runner root");
        git(source.path(), &["init", "--quiet", "-b", "main"]);
        git(source.path(), &["config", "user.name", "Homeboy Test"]);
        git(
            source.path(),
            &["config", "user.email", "test@homeboy.invalid"],
        );
        fs::write(source.path().join("file.txt"), "destination\n").expect("destination file");
        git(source.path(), &["add", "file.txt"]);
        git(source.path(), &["commit", "--quiet", "-m", "destination"]);
        let destination = homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD"]);
        fs::write(source.path().join("file.txt"), "pinned base\n").expect("base file");
        git(source.path(), &["commit", "-am", "pinned base", "--quiet"]);
        let pinned_base = homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD"]);
        git(source.path(), &["checkout", "--quiet", &destination]);

        rooted_local_runner(&roots, "lab-pinned-cook-base", runner_root.path());

        let (synced, _) = crate::workspace::sync::sync_workspace(
            "lab-pinned-cook-base",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::SnapshotGit,
                controller_routed_git: false,
                changed_since_base: None,
                git_fetch_refs: vec![pinned_base.clone()],
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("materialize behind Cook destination with pinned base");

        let remote = Path::new(&synced.remote_path);
        assert_eq!(
            homeboy_test_support::git::output(remote, &["rev-parse", "HEAD"]),
            destination
        );
        assert_eq!(
            homeboy_test_support::git::output(
                remote,
                &[
                    "rev-parse",
                    "--verify",
                    &format!("{pinned_base}^{{commit}}")
                ]
            ),
            pinned_base
        );
    });
}

#[test]
fn snapshot_git_materializes_linked_worktree_with_valid_git_before_handoff() {
    crate::test_support::with_isolated_home(|_| {
        let roots = homeboy_core::paths::PathRoots::from_environment().expect("roots");
        let source = tempfile::tempdir().expect("source repository");
        let worktrees = tempfile::tempdir().expect("linked worktree root");
        let runner_root = tempfile::tempdir().expect("runner root");
        fs::write(source.path().join("file.txt"), "linked source\n").expect("source file");
        git(source.path(), &["init", "--quiet", "-b", "main"]);
        git(source.path(), &["config", "user.email", "test@example.com"]);
        git(source.path(), &["config", "user.name", "Test User"]);
        git(source.path(), &["add", "file.txt"]);
        git(source.path(), &["commit", "--quiet", "-m", "source"]);
        git(
            source.path(),
            &[
                "remote",
                "add",
                "origin",
                "file:///does-not-exist/linked-worktree.git",
            ],
        );
        let linked = worktrees.path().join("task-worktree");
        git(
            source.path(),
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().expect("linked path"),
                "HEAD",
            ],
        );
        assert!(
            linked.join(".git").is_file(),
            "provider-managed linked task worktree uses a gitdir pointer file"
        );
        let source_revision = homeboy_test_support::git::output(&linked, &["rev-parse", "HEAD"]);
        rooted_local_runner(&roots, "lab-linked-snapshot-git", runner_root.path());

        let (synced, exit_code) = crate::workspace::sync::sync_workspace(
            "lab-linked-snapshot-git",
            RunnerWorkspaceSyncOptions {
                path: linked.display().to_string(),
                mode: RunnerWorkspaceSyncMode::SnapshotGit,
                controller_routed_git: false,
                changed_since_base: None,
                git_fetch_refs: Vec::new(),
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("snapshot-git materializes a linked worktree");

        let remote = Path::new(&synced.remote_path);
        assert_eq!(exit_code, 0);
        assert_eq!(synced.sync_mode, RunnerWorkspaceSyncMode::SnapshotGit);
        assert!(
            remote.join(".git").is_dir(),
            "handoff workspace must own a Git directory rather than a copied gitdir pointer"
        );
        assert_eq!(
            homeboy_test_support::git::output(remote, &["rev-parse", "--is-inside-work-tree"]),
            "true"
        );
        assert_eq!(
            homeboy_test_support::git::output(remote, &["rev-parse", "--verify", "-q", "HEAD"]),
            source_revision
        );
        assert_eq!(
            fs::read_to_string(remote.join("file.txt")).expect("linked source content"),
            "linked source\n"
        );
        super::super::util::verify_valid_git_representation(remote)
            .expect("verified valid .git representation before handoff");
    });
}

#[test]
fn snapshot_git_fails_before_handoff_when_controller_closure_is_unavailable() {
    if crate::test_support::isolated_process() {
        return;
    }
    let _path_guard = PATH_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .expect("PATH lock");
    crate::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().expect("source workspace");
        let runner_root = tempfile::tempdir().expect("runner root");
        fs::create_dir_all(source.path().join("components/demo")).expect("component root");
        fs::write(
            source.path().join("components/demo/component.txt"),
            "component\n",
        )
        .expect("component file");
        fs::write(source.path().join("dirty.txt"), "committed\n").expect("source file");
        git(source.path(), &["init", "-b", "main"]);
        git(source.path(), &["config", "user.email", "test@example.com"]);
        git(source.path(), &["config", "user.name", "Test User"]);
        git(source.path(), &["add", "."]);
        git(source.path(), &["commit", "-m", "source"]);
        git(
            source.path(),
            &[
                "remote",
                "add",
                "origin",
                "file:///definitely-not-a-runner-accessible-repository",
            ],
        );
        fs::write(source.path().join("dirty.txt"), "dirty\n").expect("dirty change");

        crate::create(
            &format!(
                r#"{{"id":"lab-snapshot-git-fallback","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");
        let shim_root = tempfile::tempdir().expect("git shim root");
        let shim = shim_root.path().join("git");
        homeboy_test_support::write_executable(&shim, "#!/bin/sh\nfor arg in \"$@\"; do [ \"$arg\" = \"rev-list\" ] && { echo 'missing promisor object' >&2; exit 91; }; done\nexec /usr/bin/git \"$@\"\n", 0o755)
        .expect("write git shim");

        let original_path = std::env::var_os("PATH").expect("PATH");
        let mut paths = vec![shim_root.path().to_path_buf()];
        paths.extend(std::env::split_paths(&original_path));
        std::env::set_var("PATH", std::env::join_paths(paths).expect("PATH value"));
        let result = sync_workspace(
            "lab-snapshot-git-fallback",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::SnapshotGit,
                ..Default::default()
            },
            &crate::WorkspaceControl::default(),
        );
        std::env::set_var("PATH", original_path);

        let error = result.expect_err("closure failure must stop Lab handoff");
        assert!(
            error.message.contains("list git bundle objects"),
            "{error:?}"
        );
        let workspaces_root = runner_root.path().join("_lab_workspaces");
        assert!(
            !workspaces_root.exists()
                || fs::read_dir(workspaces_root)
                    .expect("read workspaces root")
                    .next()
                    .is_none(),
            "failed controller hydration must not hand off a fallback workspace"
        );
    });
}

/// A pipeline failure on either side must surface its own exit status, and
/// failure messages must carry bounded transport output.
///
/// The archive pipeline is `(cd src && prepare && tar -cf - .) | ssh runner
/// 'tar -xf -'`. Under a plain POSIX shell the status is the *consumer's*, and
/// `tar -xf -` exits 0 on a truncated or empty stream — so a local `tar` that
/// died on a full disk or an unreadable file shipped a partial workspace and
/// reported success (#11100). The consumer's failure must still win when it is
/// the one that fails, so `pipefail` does not mask SSH-side transport errors
/// (#8803).
#[test]
fn snapshot_command_failure_reports_pipeline_status_and_transport_output() {
    for (command, expected) in [
        (
            "sh -c 'printf partial; exit 19' | cat",
            &["exit status 19"][..],
        ),
        ("printf whole | sh -c 'exit 26'", &["exit status 26"][..]),
        (
            "exit 23",
            &["(exit status 23): the command exited without stdout or stderr"][..],
        ),
        (
            "printf stdout-evidence; printf stderr-evidence >&2; exit 24",
            &[
                "exit status 24",
                "stdout: stdout-evidence",
                "stderr: stderr-evidence",
            ][..],
        ),
    ] {
        let error =
            super::super::util::run_shell_command(command, "materialize SSH workspace snapshot")
                .expect_err("failing command must fail");
        for fragment in expected {
            assert!(
                error.message.contains(fragment),
                "`{command}` must report `{fragment}`: {}",
                error.message
            );
        }
    }
}

/// #8803: an SSH transport that drops mid-pipe kills `sh` with a signal, and
/// SSH exits 255 on a connection-level error. Both are retryable transport
/// failures; a genuine remote command failure stays a plain command error so
/// real bugs are not silently retried as transport flakes.
#[test]
fn snapshot_command_failure_classifies_transport_drops_as_retryable() {
    for (command, transport) in [
        ("kill -PIPE $$", true),
        (
            "echo 'ssh: connect to host lab port 22: Connection refused' >&2; exit 255",
            true,
        ),
        ("echo boom >&2; exit 2", false),
    ] {
        let error =
            super::super::util::run_shell_command(command, "materialize SSH workspace snapshot")
                .expect_err("failing command must fail");
        let is_transport = error.code == homeboy_core::error::ErrorCode::RunnerLabTransportFailure;
        assert_eq!(is_transport, transport, "`{command}`: {error:?}");
        if transport {
            assert_eq!(error.retryable, Some(true), "`{command}`");
        }
    }

    let signal = super::super::util::run_shell_command(
        "kill -PIPE $$",
        "materialize SSH workspace snapshot",
    )
    .expect_err("signal death must fail");
    let details = serde_json::to_string(&signal.details).expect("serialize details");
    assert!(details.contains("\"signal_death\":true"), "{details}");
    assert!(details.contains("transport_close_reason"), "{details}");
    assert!(!signal.message.contains("failed during command execution"));

    let refused = super::super::util::run_shell_command(
        "echo 'ssh: connect to host lab port 22: Connection refused' >&2; exit 255",
        "materialize SSH workspace snapshot",
    )
    .expect_err("ssh connection error must fail");
    assert!(
        refused
            .message
            .to_lowercase()
            .contains("connection refused"),
        "must surface the transport close reason: {}",
        refused.message
    );
}

#[test]
fn snapshot_command_failure_bounds_multibyte_output_at_a_character_boundary() {
    let error = super::super::util::run_shell_command(
        "head -c 4095 /dev/zero | tr '\\0' Z; printf '\\342\\202\\254'; head -c 5000 /dev/zero | tr '\\0' x; exit 26",
        "materialize SSH workspace snapshot",
    )
    .expect_err("multibyte transport output must not panic while truncating");

    assert!(error.message.contains("exit status 26"));
    assert_eq!(error.message.matches('Z').count(), 4095);
    assert!(!error.message.contains('\u{20ac}'));
    assert!(error.message.ends_with("... [truncated]"));
    assert!(error.message.len() < 4_300);
}

#[test]
fn runner_snapshot_includes_override_generated_output_excludes() {
    crate::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        fs::create_dir_all(source.path().join("packages/cli/dist")).expect("dist dir");
        fs::write(
            source.path().join("packages/cli/dist/homeboy.js"),
            "built\n",
        )
        .expect("built output");

        crate::create(
            &format!(
                r#"{{"id":"lab-local-includes","kind":"local","workspace_root":"{}","policy":{{"snapshot_includes":["packages/cli/dist","packages/cli/dist/**"]}}}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");
        let (output, exit_code) = sync_workspace(
            "lab-local-includes",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::Snapshot,
                controller_routed_git: false,
                changed_since_base: None,
                git_fetch_refs: Vec::new(),
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("sync workspace");
        assert_eq!(exit_code, 0);
        assert!(output
            .includes
            .contains(&"packages/cli/dist/**".to_string()));
        assert!(!output.excludes.contains(&"dist".to_string()));
        assert!(Path::new(&output.remote_path)
            .join("packages/cli/dist/homeboy.js")
            .exists());
    });
}

#[test]
fn runner_snapshot_excludes_extend_default_snapshot_policy() {
    crate::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        fs::create_dir_all(source.path().join("src")).expect("src dir");
        fs::create_dir_all(source.path().join("generated-state")).expect("state dir");
        fs::write(source.path().join("src/source.txt"), "source\n").expect("source file");
        fs::write(source.path().join("generated-state/cache.bin"), "cache\n")
            .expect("excluded state file");
        fs::write(source.path().join("local.state"), "state\n").expect("excluded marker");

        crate::create(
            &format!(
                r#"{{"id":"lab-local","kind":"local","workspace_root":"{}","policy":{{"snapshot_excludes":["generated-state","generated-state/**","*.state"]}}}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");

        let (output, exit_code) = sync_workspace(
            "lab-local",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::Snapshot,
                controller_routed_git: false,
                changed_since_base: None,
                git_fetch_refs: Vec::new(),
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("sync workspace");

        assert_eq!(exit_code, 0);
        assert_eq!(output.counts.files, 1);
        assert!(output.excludes.contains(&"generated-state/**".to_string()));
        assert!(Path::new(&output.remote_path)
            .join("src/source.txt")
            .exists());
        assert!(!Path::new(&output.remote_path)
            .join("generated-state/cache.bin")
            .exists());
        assert!(!Path::new(&output.remote_path).join("local.state").exists());
    });
}

#[test]
fn runner_snapshot_transports_source_owned_homeboy_paths_as_ordinary_content() {
    crate::test_support::with_isolated_home(|_| {
        // Runner metadata lives outside the workspace tree, so a source that owns
        // `.homeboy/runner-workspace.json` is ordinary content, not a collision.
        {
            let roots = homeboy_core::paths::PathRoots::from_environment().expect("roots");
            let source = tempfile::tempdir().expect("source tempdir");
            let runner_root = tempfile::tempdir().expect("runner root tempdir");
            fs::create_dir_all(source.path().join(".homeboy")).expect("metadata directory");
            fs::write(
                source.path().join(".homeboy/runner-workspace.json"),
                "user-owned content\n",
            )
            .expect("source-owned file");
            rooted_local_runner(&roots, "lab-local-collision", runner_root.path());

            let (output, exit_code) = crate::workspace::sync::sync_workspace(
                "lab-local-collision",
                RunnerWorkspaceSyncOptions {
                    path: source.path().display().to_string(),
                    mode: RunnerWorkspaceSyncMode::Snapshot,
                    controller_routed_git: false,
                    changed_since_base: None,
                    git_fetch_refs: Vec::new(),
                    snapshot_includes: Vec::new(),
                    exact_snapshot: false,
                    allow_dirty_lab_workspace: false,
                    validation_dependency_ids: None,
                    run_isolation_token: None,
                },
                &crate::WorkspaceControl::default(),
            )
            .expect("source-owned .homeboy content syncs");

            assert_eq!(exit_code, 0);
            let remote = Path::new(&output.remote_path);
            assert_eq!(
                fs::read_to_string(remote.join(".homeboy/runner-workspace.json"))
                    .expect("source-owned file transported"),
                "user-owned content\n"
            );
            let metadata: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(workspace_metadata_file(remote)).expect("runner metadata"),
            )
            .expect("parse runner metadata");
            assert_eq!(metadata["schema"], "homeboy/runner-workspace/v1");
        }
    });
}

#[test]
fn workspace_content_manifest_and_hash_share_one_traversal_instant() {
    let workspace = tempfile::tempdir().expect("workspace");
    let first = workspace.path().join("a-first.txt");
    let trigger = workspace.path().join("z-trigger.txt");
    fs::write(&first, "before\n").expect("first file");
    fs::write(&trigger, "trigger\n").expect("trigger file");

    let first_to_mutate = first.clone();
    let _hook = register_after_snapshot_directory_discovery_hook(trigger, move || {
        fs::write(first_to_mutate, "after\n").expect("mutate first file after its traversal");
    });
    let (manifest, identity) = workspace_content_manifest_and_hash_for_policy(
        workspace.path(),
        &[],
        WORKSPACE_CONTENT_PERMISSION_PORTABLE,
    )
    .expect("collect manifest and identity");

    let first_entry = manifest
        .entries
        .iter()
        .find(|entry| entry.path == "a-first.txt")
        .expect("first file manifest entry");
    assert_eq!(first_entry.bytes, Some(7));
    assert_ne!(
        identity,
        workspace_content_hash_for_policy(
            workspace.path(),
            &[],
            WORKSPACE_CONTENT_PERMISSION_PORTABLE,
        )
        .expect("identity after mutation"),
        "the source mutation happened after the shared traversal read the first file"
    );
}

/// Entries listed by `read_dir` that vanish before they are stat'd (a build
/// cleaning a temp file, a scratch dir being removed) are skipped instead of
/// failing the whole snapshot with ENOENT (#19405).
#[test]
fn workspace_content_walk_skips_entries_that_vanish_after_discovery() {
    let workspace = tempfile::tempdir().expect("workspace");
    let root = workspace
        .path()
        .canonicalize()
        .expect("canonical workspace");
    fs::write(root.join("kept.txt"), "kept\n").expect("kept file");
    let vanishing_file = root.join("vanishing.txt");
    fs::write(&vanishing_file, "gone\n").expect("vanishing file");
    let vanishing_dir = root.join("vanishing-dir");
    fs::create_dir(&vanishing_dir).expect("vanishing dir");
    fs::write(vanishing_dir.join("inner.txt"), "inner\n").expect("inner file");

    let file_to_remove = vanishing_file.clone();
    let _file_hook = register_after_snapshot_directory_discovery_hook(vanishing_file, move || {
        fs::remove_file(file_to_remove).expect("remove file after discovery");
    });
    let dir_to_remove = vanishing_dir.clone();
    let _dir_hook = register_after_snapshot_directory_discovery_hook(vanishing_dir, move || {
        fs::remove_dir_all(dir_to_remove).expect("remove dir after discovery");
    });

    let (manifest, identity) = workspace_content_manifest_and_hash_for_policy(
        &root,
        &[],
        WORKSPACE_CONTENT_PERMISSION_PORTABLE,
    )
    .expect("vanished entries must not fail the snapshot");

    let paths: Vec<_> = manifest.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, vec!["kept.txt"]);
    assert_eq!(manifest.entry_count, 1);
    assert_eq!(
        identity,
        workspace_content_hash_for_policy(&root, &[], WORKSPACE_CONTENT_PERMISSION_PORTABLE)
            .expect("identity of the settled tree"),
        "the walk must hash the tree as if the vanished entries were never listed"
    );
}

#[test]
fn local_snapshot_stats_skip_entries_that_vanish_after_discovery() {
    let workspace = tempfile::tempdir().expect("workspace");
    let root = workspace.path().to_path_buf();
    fs::write(root.join("kept.txt"), "kept\n").expect("kept file");
    let vanishing_file = root.join("vanishing.txt");
    fs::write(&vanishing_file, "gone\n").expect("vanishing file");

    let file_to_remove = vanishing_file.clone();
    let _hook = register_after_snapshot_directory_discovery_hook(vanishing_file, move || {
        fs::remove_file(file_to_remove).expect("remove file after discovery");
    });

    let stats = crate::workspace::local_snapshot_stats(&root, &[], &[])
        .expect("vanished entries must not fail snapshot stats");
    assert_eq!(stats.files, 1);
    assert_eq!(stats.bytes, 5);
}

#[test]
fn snapshot_sync_applies_default_excludes_and_keeps_build_outputs() {
    crate::test_support::with_isolated_home(|_| {
        let roots = homeboy_core::paths::PathRoots::from_environment().expect("roots");
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        fs::create_dir_all(source.path().join("src")).expect("src dir");
        fs::create_dir_all(source.path().join("build")).expect("root build dir");
        fs::create_dir_all(source.path().join("vendor")).expect("vendor dir");
        fs::create_dir_all(source.path().join("wordpress/scripts/build"))
            .expect("extension scripts build dir");
        fs::create_dir_all(source.path().join(".git")).expect("git dir");
        fs::create_dir_all(source.path().join("target/debug")).expect("target dir");
        fs::create_dir_all(source.path().join("packages/cli")).expect("package dir");
        fs::write(source.path().join("src/main.rs"), "fn main() {}\n").expect("source file");
        fs::write(source.path().join("build/bundle.js"), "artifact").expect("build file");
        fs::write(source.path().join("vendor/autoload.php"), "<?php\n").expect("vendor file");
        fs::write(
            source.path().join("wordpress/scripts/build/setup.sh"),
            "#!/bin/sh\n",
        )
        .expect("extension setup source file");
        fs::write(source.path().join(".git/HEAD"), "ref: refs/heads/main\n").expect("git metadata");
        fs::write(source.path().join("src/._main.rs"), "appledouble").expect("sidecar file");
        fs::write(source.path().join(".env.local"), "SECRET=1\n").expect("secret file");
        fs::write(source.path().join("target/debug/homeboy"), "binary").expect("build file");
        fs::write(
            source.path().join("packages/cli/tsconfig.tsbuildinfo"),
            "stale incremental state",
        )
        .expect("tsbuildinfo file");

        rooted_local_runner(&roots, "lab-local", runner_root.path());

        let (output, exit_code) = crate::workspace::sync::sync_workspace(
            "lab-local",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::Snapshot,
                controller_routed_git: false,
                changed_since_base: None,
                git_fetch_refs: Vec::new(),
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("sync workspace");

        assert_eq!(exit_code, 0);
        assert_eq!(output.sync_mode, RunnerWorkspaceSyncMode::Snapshot);
        assert_eq!(output.current_workspace.local_path, output.local_path);
        assert_eq!(output.current_workspace.remote_path, output.remote_path);
        assert_eq!(
            output.current_workspace.sync_mode,
            RunnerWorkspaceSyncMode::Snapshot
        );
        assert!(output.current_workspace.materialized);
        assert_eq!(output.current_workspace.source_commit, None);
        assert_eq!(output.current_workspace.source_ref, None);
        assert_eq!(output.current_workspace.source_dirty, None);
        assert_eq!(output.counts.files, 6);
        assert!(Path::new(&output.remote_path).join("src/main.rs").exists());
        assert!(Path::new(&output.remote_path)
            .join("vendor/autoload.php")
            .exists());
        assert!(Path::new(&output.remote_path)
            .join("wordpress/scripts/build/setup.sh")
            .exists());
        assert!(!Path::new(&output.remote_path).join(".git").exists());
        assert!(Path::new(&output.remote_path)
            .join("build/bundle.js")
            .exists());
        assert!(!Path::new(&output.remote_path)
            .join("src/._main.rs")
            .exists());
        assert!(!Path::new(&output.remote_path).join(".env.local").exists());
        assert!(Path::new(&output.remote_path)
            .join("target/debug/homeboy")
            .exists());
        assert!(Path::new(&output.remote_path)
            .join("packages/cli/tsconfig.tsbuildinfo")
            .exists());
    });
}

#[test]
fn snapshot_sync_uses_source_gitignore_discovered_excludes_as_fallback() {
    crate::test_support::with_isolated_home(|_| {
        let roots = homeboy_core::paths::PathRoots::from_environment().expect("roots");
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        git(source.path(), &["init"]);
        fs::write(
            source.path().join(".gitignore"),
            "target/\nnode_modules/\n*.tsbuildinfo\n",
        )
        .expect("gitignore");
        fs::create_dir_all(source.path().join("src")).expect("src dir");
        fs::create_dir_all(source.path().join("target/debug")).expect("target dir");
        fs::create_dir_all(source.path().join("node_modules/pkg")).expect("node_modules dir");
        fs::write(source.path().join("src/main.rs"), "fn main() {}\n").expect("source file");
        fs::write(source.path().join("target/debug/homeboy"), "binary").expect("build file");
        fs::write(source.path().join("node_modules/pkg/index.js"), "module").expect("module file");
        fs::write(source.path().join("build.tsbuildinfo"), "state").expect("state file");

        rooted_local_runner(&roots, "lab-local-gitignore", runner_root.path());

        let (output, exit_code) = crate::workspace::sync::sync_workspace(
            "lab-local-gitignore",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::Snapshot,
                controller_routed_git: false,
                changed_since_base: None,
                git_fetch_refs: Vec::new(),
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("sync workspace");

        assert_eq!(exit_code, 0);
        assert!(output.excludes.contains(&"./target".to_string()));
        assert!(output.excludes.contains(&"./node_modules/**".to_string()));
        assert!(output.excludes.contains(&"./build.tsbuildinfo".to_string()));
        assert!(Path::new(&output.remote_path).join("src/main.rs").exists());
        assert!(!Path::new(&output.remote_path)
            .join("target/debug/homeboy")
            .exists());
        assert!(!Path::new(&output.remote_path)
            .join("node_modules/pkg/index.js")
            .exists());
        assert!(!Path::new(&output.remote_path)
            .join("build.tsbuildinfo")
            .exists());
    });
}

#[test]
fn snapshot_sync_excludes_late_injected_dmc_context_from_every_manifest() {
    crate::test_support::with_isolated_home(|_| {
        if crate::test_support::isolated_process() {
            return;
        }
        let _source_sync_excludes_guard = SOURCE_SYNC_EXCLUDES_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .expect("source sync excludes lock");
        let previous = std::env::var_os("HOMEBOY_SOURCE_SYNC_EXCLUDES");
        std::env::set_var(
            "HOMEBOY_SOURCE_SYNC_EXCLUDES",
            "./docs/superpowers/plans/**",
        );
        {
            let roots = homeboy_core::paths::PathRoots::from_environment().expect("roots");
            let source = tempfile::tempdir().expect("clean DMC-managed worktree");
            let runner_root = tempfile::tempdir().expect("runner root");
            fs::create_dir_all(source.path().join("docs")).expect("docs directory");
            fs::write(source.path().join("docs/README.md"), "tracked docs\n")
                .expect("tracked docs");
            fs::write(source.path().join("Cargo.toml"), "[workspace]\n").expect("worktree marker");
            git(source.path(), &["init", "-b", "main"]);
            git(source.path(), &["config", "user.email", "test@example.com"]);
            git(source.path(), &["config", "user.name", "Test User"]);
            git(source.path(), &["add", "."]);
            git(source.path(), &["commit", "-m", "clean source"]);

            rooted_local_runner(&roots, "lab-late-dmc-context", runner_root.path());

            let injected_context = source
                .path()
                .join("docs/superpowers/plans/2026-06-25-ftp2-page-reconstruct-lift-map.md");
            let injected_context_for_hook = injected_context.clone();
            let _hook = register_after_snapshot_directory_discovery_hook(
                source.path().join("docs"),
                move || {
                    fs::create_dir_all(
                        injected_context_for_hook
                            .parent()
                            .expect("context parent directory"),
                    )
                    .expect("inject DMC context directory");
                    fs::write(&injected_context_for_hook, "late DMC context\n")
                        .expect("inject DMC context file");
                },
            );

            let (output, exit_code) = crate::workspace::sync::sync_workspace(
                "lab-late-dmc-context",
                RunnerWorkspaceSyncOptions {
                    path: source.path().display().to_string(),
                    mode: RunnerWorkspaceSyncMode::Snapshot,
                    ..Default::default()
                },
                &crate::WorkspaceControl::default(),
            )
            .expect("late configured context must remain outside the snapshot");

            assert_eq!(exit_code, 0);
            assert!(output
                .excludes
                .contains(&"./docs/superpowers/plans/**".to_string()));
            assert!(
                injected_context.is_file(),
                "fixture injected context after discovery"
            );
            assert!(Path::new(&output.remote_path)
                .join("docs/README.md")
                .is_file());
            assert!(
                !Path::new(&output.remote_path)
                    .join("docs/superpowers/plans/2026-06-25-ftp2-page-reconstruct-lift-map.md")
                    .exists(),
                "the injected context must be absent from the staged and materialized manifests"
            );
        }
        match previous {
            Some(value) => std::env::set_var("HOMEBOY_SOURCE_SYNC_EXCLUDES", value),
            None => std::env::remove_var("HOMEBOY_SOURCE_SYNC_EXCLUDES"),
        }
    });
}

#[test]
fn snapshot_sync_uses_unique_clean_workspace_for_same_snapshot() {
    crate::test_support::with_isolated_home(|_| {
        let roots = homeboy_core::paths::PathRoots::from_environment().expect("roots");
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        fs::write(source.path().join("Cargo.toml"), "[package]\nname='app'\n").expect("manifest");

        rooted_local_runner(&roots, "lab-local", runner_root.path());

        let options = RunnerWorkspaceSyncOptions {
            path: source.path().display().to_string(),
            mode: RunnerWorkspaceSyncMode::Snapshot,
            controller_routed_git: false,
            changed_since_base: None,
            git_fetch_refs: Vec::new(),
            snapshot_includes: Vec::new(),
            exact_snapshot: false,
            allow_dirty_lab_workspace: false,
            validation_dependency_ids: None,
            run_isolation_token: None,
        };
        let (first, _) = crate::workspace::sync::sync_workspace(
            "lab-local",
            options.clone(),
            &crate::WorkspaceControl::default(),
        )
        .expect("first sync");
        let remote_path = Path::new(&first.remote_path);
        assert!(remote_path.join("Cargo.toml").exists());

        fs::write(remote_path.join("sentinel.txt"), "kept\n").expect("sentinel");

        let (second, _) = crate::workspace::sync::sync_workspace(
            "lab-local",
            options,
            &crate::WorkspaceControl::default(),
        )
        .expect("second sync");
        let second_remote_path = Path::new(&second.remote_path);

        assert_ne!(second.remote_path, first.remote_path);
        assert!(second_remote_path.join("Cargo.toml").exists());
        assert!(!second_remote_path.join("sentinel.txt").exists());
        assert!(remote_path.join("sentinel.txt").exists());
    });
}

#[test]
fn workspace_sync_materialization_contract_records_inputs_provenance_policy_and_paths() {
    crate::test_support::with_isolated_home(|_| {
        let roots = homeboy_core::paths::PathRoots::from_environment().expect("roots");
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        fs::create_dir_all(source.path().join("src")).expect("src dir");
        fs::write(source.path().join("src/main.rs"), "fn main() {}\n").expect("source file");

        rooted_local_runner(&roots, "lab-local-contract", runner_root.path());

        let (output, _) = crate::workspace::sync::sync_workspace(
            "lab-local-contract",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::Snapshot,
                controller_routed_git: true,
                changed_since_base: Some("origin/trunk".to_string()),
                git_fetch_refs: vec!["refs/heads/trunk".to_string()],
                snapshot_includes: vec!["src/**".to_string()],
                exact_snapshot: false,
                allow_dirty_lab_workspace: true,
                validation_dependency_ids: None,
                run_isolation_token: Some("run-123".to_string()),
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("sync workspace");

        let contract = &output.materialization_plan;
        assert_eq!(
            contract.declared_inputs.path,
            source.path().display().to_string()
        );
        assert_eq!(
            contract.declared_inputs.mode,
            RunnerWorkspaceSyncMode::Snapshot
        );
        assert!(contract.declared_inputs.controller_routed_git);
        assert_eq!(
            contract.declared_inputs.changed_since_base.as_deref(),
            Some("origin/trunk")
        );
        assert_eq!(
            contract.declared_inputs.git_fetch_refs,
            vec!["refs/heads/trunk".to_string()]
        );
        assert_eq!(
            contract.declared_inputs.snapshot_includes,
            vec!["src/**".to_string()]
        );
        assert_eq!(contract.source_provenance.local_path, output.local_path);
        assert_eq!(
            contract.source_provenance.identity,
            output.snapshot_identity
        );
        assert_eq!(contract.run_isolation_token.as_deref(), Some("run-123"));
        assert!(contract.dirty_policy.allow_dirty_lab_workspace);
        assert_eq!(
            contract.dirty_policy.workspace_cleanliness,
            output.workspace_cleanliness
        );
        assert_eq!(
            contract.output_paths.workspace_root,
            runner_root.path().display().to_string()
        );
        assert_eq!(contract.output_paths.remote_path, output.remote_path);
        assert_eq!(
            contract.output_paths.lab_workspaces_root,
            format!("{}/_lab_workspaces", runner_root.path().display())
        );
        assert_eq!(
            contract.output_paths.artifact_dir,
            homeboy_lab_contract::lab_workspace_artifact_dir(&output.remote_path)
        );
    });
}

#[test]
fn workspace_list_reports_recent_lab_workspaces_with_exec_commands() {
    crate::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        fs::write(source.path().join("Cargo.toml"), "[package]\nname='app'\n").expect("manifest");

        crate::create(
            &format!(
                r#"{{"id":"lab-local-list","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");

        let (sync, _) = sync_workspace(
            "lab-local-list",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::Snapshot,
                controller_routed_git: false,
                changed_since_base: None,
                git_fetch_refs: Vec::new(),
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("sync workspace");

        let (list, exit_code) = list_workspaces("lab-local-list", 10).expect("list workspaces");

        assert_eq!(exit_code, 0);
        assert_eq!(list.command, "runner.workspace.list");
        assert_eq!(
            list.lab_workspaces_root,
            format!("{}/_lab_workspaces", runner_root.path().display())
        );
        // The checkout's `-homeboy-state` sibling is not a workspace.
        assert_eq!(list.workspaces.len(), 1, "{:?}", list.workspaces);
        assert_eq!(list.workspaces[0].remote_path, sync.remote_path);
        assert!(list.workspaces[0]
            .exec_command
            .contains("homeboy runner exec --cwd"));
        assert!(list.workspaces[0].exec_command.contains("-- <command>"));
    });
}

/// Regression for #8886: a cancelled/timed-out git materialization can leave a
/// checkout with no valid `HEAD`. `workspace list` must not advertise such a
/// partial checkout as reusable, because exec-ing against it fails with
/// "ambiguous argument 'HEAD'". Valid git checkouts and non-git snapshot
/// directories remain listed.
#[test]
fn workspace_list_omits_partial_git_checkouts_without_a_valid_head() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        crate::create(
            &format!(
                r#"{{"id":"lab-partial-list","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");

        let lab_root = runner_root.path().join("_lab_workspaces");
        fs::create_dir_all(&lab_root).expect("lab workspaces root");

        // (a) A valid git checkout with a resolvable HEAD — must be listed.
        let valid = lab_root.join("valid-checkout");
        fs::create_dir_all(&valid).expect("valid dir");
        git(&valid, &["init", "-q"]);
        git(&valid, &["config", "user.email", "t@t"]);
        git(&valid, &["config", "user.name", "t"]);
        fs::write(valid.join("file.txt"), "hi\n").expect("file");
        git(&valid, &["add", "-A"]);
        git(&valid, &["commit", "-qm", "init"]);
        assert!(
            homeboy_core::git::run_git_trimmed(&valid, &["rev-parse", "--verify", "HEAD"]).is_ok(),
            "valid checkout must have a resolvable HEAD",
        );

        // (b) A partial checkout: a `.git` with no commit, so HEAD does not
        // resolve (exactly what a cancelled clone leaves) — must be omitted.
        let partial = lab_root.join("partial-checkout");
        fs::create_dir_all(&partial).expect("partial dir");
        git(&partial, &["init", "-q"]);
        assert!(
            homeboy_core::git::run_git_trimmed(&partial, &["rev-parse", "--verify", "HEAD"])
                .is_err(),
            "partial checkout must have no resolvable HEAD",
        );

        // (c) A non-git snapshot directory — must be listed.
        let snapshot_dir = lab_root.join("snapshot-workspace");
        fs::create_dir_all(&snapshot_dir).expect("snapshot dir");
        fs::write(snapshot_dir.join("Cargo.toml"), "[package]\n").expect("snapshot file");

        let (list, exit_code) = list_workspaces("lab-partial-list", 10).expect("list workspaces");
        assert_eq!(exit_code, 0);

        let listed: Vec<&str> = list
            .workspaces
            .iter()
            .map(|workspace| workspace.remote_path.as_str())
            .collect();

        assert!(
            listed.iter().any(|path| path.ends_with("valid-checkout")),
            "valid git checkout must be listed as reusable: {listed:?}",
        );
        assert!(
            listed
                .iter()
                .any(|path| path.ends_with("snapshot-workspace")),
            "non-git snapshot workspace must be listed as reusable: {listed:?}",
        );
        assert!(
            !listed.iter().any(|path| path.ends_with("partial-checkout")),
            "partial git checkout without a valid HEAD must NOT be advertised as reusable: {listed:?}",
        );
    });
}

#[test]
fn snapshot_git_sync_falls_back_for_unpublished_commit_and_preserves_dirty_overlay() {
    crate::test_support::with_isolated_home(|_| {
        {
            let roots = homeboy_core::paths::PathRoots::from_environment().expect("roots");
            let source = super::dirty_git_repo();
            let runner_root = tempfile::tempdir().expect("runner root tempdir");
            let head = homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD"]);
            fs::write(source.path().join("untracked.txt"), "untracked\n").expect("untracked file");
            git(
                source.path(),
                &[
                    "remote",
                    "set-url",
                    "origin",
                    "file:///does-not-exist/unpublished-fixture.git",
                ],
            );

            rooted_local_runner(&roots, "lab-local-snapshot-git", runner_root.path());

            let (output, exit_code) = crate::workspace::sync::sync_workspace(
                "lab-local-snapshot-git",
                RunnerWorkspaceSyncOptions {
                    path: source.path().display().to_string(),
                    mode: RunnerWorkspaceSyncMode::SnapshotGit,
                    controller_routed_git: false,
                    changed_since_base: None,
                    git_fetch_refs: Vec::new(),
                    snapshot_includes: Vec::new(),
                    exact_snapshot: false,
                    allow_dirty_lab_workspace: false,
                    validation_dependency_ids: None,
                    run_isolation_token: None,
                },
                &crate::WorkspaceControl::default(),
            )
            .expect("sync workspace");

            let remote = Path::new(&output.remote_path);
            assert_eq!(exit_code, 0);
            assert_eq!(output.sync_mode, RunnerWorkspaceSyncMode::SnapshotGit);
            assert_eq!(
                output.current_workspace.sync_mode,
                RunnerWorkspaceSyncMode::SnapshotGit
            );
            assert_eq!(output.current_workspace.source_dirty, Some(true));
            assert_eq!(
                output.workspace_cleanliness,
                "snapshot_synthetic_git_unique_workspace"
            );
            assert_eq!(
                fs::read_to_string(remote.join("file.txt")).unwrap(),
                "dirty\n"
            );
            assert_eq!(
                homeboy_test_support::git::output(remote, &["rev-parse", "--is-inside-work-tree"]),
                "true"
            );
            assert_eq!(
                homeboy_test_support::git::output(remote, &["rev-parse", "HEAD"]),
                head
            );
            assert_eq!(
                homeboy_test_support::git::output(
                    remote,
                    &["config", "--get", "remote.origin.url"]
                ),
                "file:///does-not-exist/unpublished-fixture.git"
            );
            let status = homeboy_test_support::git::output(remote, &["status", "--porcelain=v1"]);
            assert!(status.contains("file.txt"));
            assert!(status.contains("?? untracked.txt"));
            assert!(
                !status.contains(".homeboy"),
                "runner metadata must never appear in the workspace: {status}"
            );
            assert!(!remote.join(".homeboy").exists());
            assert!(workspace_metadata_file(remote).is_file());
            assert_eq!(
                output.current_workspace.source_commit.as_deref(),
                Some(head.as_str())
            );
            assert_eq!(
                output
                    .materialization_plan
                    .controller_git_bundle
                    .as_ref()
                    .expect("git-backed snapshot records controller bundle provenance")
                    .source_sha,
                head
            );

            // Lifecycle scripts can clean the checkout before dependency install.
            git(remote, &["reset", "--hard", "HEAD"]);
            git(remote, &["clean", "-ffdqx"]);
            assert_eq!(
                homeboy_test_support::git::output(remote, &["rev-parse", "HEAD"]),
                head
            );
            assert_eq!(
                fs::read_to_string(remote.join("file.txt")).unwrap(),
                "base\n",
                "Git cleanup must restore the captured baseline"
            );
            assert!(!remote.join("untracked.txt").exists());
        }
    });
}

#[test]
fn snapshot_git_hydrates_partial_clone_on_controller_without_lab_remote_access() {
    if crate::test_support::isolated_process() {
        return;
    }
    let _path_guard = PATH_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .expect("PATH lock");
    crate::test_support::with_isolated_home(|_| {
        let origin = tempfile::tempdir().expect("origin tempdir");
        let author = tempfile::tempdir().expect("author tempdir");
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        // Initialize the bare origin on `main` so its HEAD symref matches the
        // branch the author pushes. Without an explicit `-b main`, git falls back
        // to the host `init.defaultBranch` (often `master`), leaving the partial
        // clone below with an unborn default branch and no HEAD to inspect.
        git(origin.path(), &["init", "--bare", "-b", "main"]);
        git(origin.path(), &["config", "uploadpack.allowFilter", "true"]);
        git(author.path(), &["init", "-b", "main"]);
        git(author.path(), &["config", "user.email", "test@example.com"]);
        git(author.path(), &["config", "user.name", "Test User"]);
        fs::write(author.path().join("removed.txt"), "base-only\n").expect("base file");
        git(author.path(), &["add", "."]);
        git(author.path(), &["commit", "-m", "base"]);
        let base_blob =
            homeboy_test_support::git::output(author.path(), &["rev-parse", "HEAD:removed.txt"]);
        fs::remove_file(author.path().join("removed.txt")).expect("remove base file");
        fs::write(author.path().join("file.txt"), "head\n").expect("head file");
        git(author.path(), &["add", "."]);
        git(author.path(), &["commit", "-m", "head"]);
        let head = homeboy_test_support::git::output(author.path(), &["rev-parse", "HEAD"]);
        git(
            author.path(),
            &[
                "remote",
                "add",
                "origin",
                &format!("file://{}", origin.path().display()),
            ],
        );
        git(author.path(), &["push", "origin", "main"]);
        git(author.path(), &["checkout", "-b", "unrelated"]);
        fs::write(author.path().join("unrelated.txt"), "unrelated\n").expect("unrelated file");
        git(author.path(), &["add", "."]);
        git(author.path(), &["commit", "-m", "unrelated"]);
        git(author.path(), &["push", "origin", "unrelated"]);
        git(author.path(), &["checkout", "main"]);
        git(
            source.path(),
            &[
                "clone",
                "--filter=blob:none",
                &format!("file://{}", origin.path().display()),
                ".",
            ],
        );
        assert!(
            homeboy_test_support::git::output(
                source.path(),
                &["rev-list", "--objects", "--missing=print", "HEAD"]
            )
            .contains(&format!("?{base_blob}")),
            "fixture must retain a missing historical promisor blob"
        );
        fs::write(source.path().join("file.txt"), "dirty\n").expect("tracked overlay");
        fs::write(source.path().join("untracked.txt"), "untracked\n").expect("untracked overlay");
        fs::write(source.path().join(".env"), "secret\n").expect("excluded secret");
        crate::create(
            &format!(
                r#"{{"id":"lab-local-partial-snapshot","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");

        let shim_root = tempfile::tempdir().expect("git shim root");
        let shim = shim_root.path().join("git");
        let lab_remote_access = shim_root.path().join("lab-remote-accessed");
        let origin_url = format!("file://{}", origin.path().display());
        homeboy_test_support::write_executable(&shim, format!(
                "#!/bin/sh\nif [ \"$1\" = clone ]; then for arg in \"$@\"; do [ \"$arg\" = {origin_url:?} ] && {{ : > {}; exit 91; }}; done; fi\nexec /usr/bin/git \"$@\"\n",
                lab_remote_access.display(),
            ), 0o755)
        .expect("write git shim");

        let original_path = std::env::var_os("PATH").expect("PATH");
        let mut paths = vec![shim_root.path().to_path_buf()];
        paths.extend(std::env::split_paths(&original_path));
        std::env::set_var("PATH", std::env::join_paths(paths).expect("PATH value"));

        let (output, exit_code) = sync_workspace(
            "lab-local-partial-snapshot",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::SnapshotGit,
                ..Default::default()
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("controller must hydrate and bundle the partial clone");
        std::env::set_var("PATH", original_path);

        let remote = Path::new(&output.remote_path);
        assert_eq!(exit_code, 0);
        assert!(
            output.materialization_plan.controller_git_bundle.is_some(),
            "snapshot-git handoff must retain controller bundle provenance"
        );
        assert_eq!(
            output
                .materialization_plan
                .actual_materialization_mode
                .as_deref(),
            Some("snapshot-git")
        );
        assert!(remote.join(".git").exists());
        assert_eq!(
            fs::read_to_string(remote.join("file.txt")).unwrap(),
            "dirty\n"
        );
        assert_eq!(
            fs::read_to_string(remote.join("untracked.txt")).unwrap(),
            "untracked\n"
        );
        assert!(!remote.join(".env").exists(), "default exclusions apply");
        assert_eq!(
            output.current_workspace.source_commit.as_deref(),
            Some(head.as_str())
        );
        let metadata: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(workspace_metadata_file(&remote)).expect("read workspace metadata"),
        )
        .expect("parse workspace metadata");
        assert_eq!(metadata["actual_materialization_mode"], "snapshot-git");
        assert_eq!(
            metadata["source_remote_url"],
            format!("file://{}", origin.path().display())
        );
        assert!(
            !homeboy_test_support::git::output(
                source.path(),
                &["rev-list", "--objects", "--missing=print", "HEAD"]
            )
            .contains(&format!("?{base_blob}")),
            "controller must hydrate every promised snapshot object before handoff"
        );
        assert!(
            !lab_remote_access.exists(),
            "Lab materializer must not contact the promisor remote"
        );
        assert!(
            homeboy_core::git::run_git_trimmed(
                remote,
                &["config", "--get-regexp", r"^remote\..*\.promisor$"]
            )
            .is_err(),
            "Lab checkout must not inherit promisor remote configuration"
        );
    });
}

/// The install commands cross the same `sh -c` boundary as the archive
/// pipeline, on both the local and the SSH runner path, so hold them to the
/// same portability contract (#10399). A root-run install must also hand the
/// workspace back to the owner of its parent directory.
#[test]
fn snapshot_install_commands_parse_under_posix_shells_and_restore_owner() {
    for remote_path in [
        "/var/lib/sampleplugin/workspace/_lab_workspaces/homeboy-abc",
        "/var/lib/homeboy/work spaces/homeboy-abc",
    ] {
        let command = snapshot_install_command(remote_path);
        assert_parses_under_posix_shells(&command, "snapshot install command");
        assert!(command.contains("owner_path=$parent"), "{command}");
        assert!(command.contains("chown -R \"$owner\""), "{command}");
    }
}

#[cfg(unix)]
#[test]
fn immutable_replay_snapshot_rejects_untracked_symlinks_before_staging() {
    use std::os::unix::fs::symlink;

    let external = tempfile::NamedTempFile::new().expect("external");
    for target in [external.path(), Path::new("tracked.txt")] {
        let source = tempfile::tempdir().expect("source");
        fs::write(source.path().join("tracked.txt"), "workspace bytes").expect("workspace file");
        symlink(target, source.path().join("link")).expect("link");

        let error = immutable_replay_snapshot(source.path(), &[])
            .expect_err("untracked symlink must not enter replay artifact");
        assert!(
            error.message.contains("refused a symlink"),
            "{target:?}: {}",
            error.message
        );
    }
}

#[test]
fn immutable_replay_snapshot_is_unchanged_when_source_is_mutated_and_restored() {
    let source = tempfile::tempdir().expect("source");
    let input = source.path().join("input.txt");
    fs::write(&input, "recorded").expect("write input");
    let snapshot = immutable_replay_snapshot(source.path(), &[]).expect("seal replay artifact");

    fs::write(&input, "transfer-time mutation").expect("mutate source");
    fs::write(&input, "recorded").expect("restore source");

    assert_eq!(
        fs::read_to_string(snapshot.path().join("input.txt")).expect("read sealed artifact"),
        "recorded"
    );
}

#[test]
fn immutable_replay_snapshot_identity_and_bytes_honor_exclusions() {
    let source = tempfile::tempdir().expect("source");
    fs::write(source.path().join("included.txt"), "included").expect("included input");
    fs::write(source.path().join("excluded.txt"), "first").expect("excluded input");
    let excludes = vec!["excluded.txt".to_string()];
    let first = immutable_replay_snapshot(source.path(), &excludes).expect("first artifact");
    fs::write(source.path().join("excluded.txt"), "second").expect("change excluded input");
    let second = immutable_replay_snapshot(source.path(), &excludes).expect("second artifact");

    assert_eq!(first.identity, second.identity);
    assert!(!second.path().join("excluded.txt").exists());
}

/// An entry swapped to a symlink after directory discovery must fail closed,
/// whether it was a regular file or a directory.
#[cfg(unix)]
#[test]
fn immutable_replay_snapshot_rejects_entries_swapped_to_symlinks_during_staging() {
    use std::os::unix::fs::symlink;

    let external = tempfile::tempdir().expect("external");
    for swap_directory in [false, true] {
        let source = tempfile::tempdir().expect("source");
        let entry = source.path().join("entry");
        if swap_directory {
            fs::create_dir(&entry).expect("create source directory");
            fs::write(entry.join("input.txt"), "recorded").expect("write source file");
        } else {
            fs::write(&entry, "recorded").expect("write regular input");
        }
        let target = external.path().to_path_buf();
        let swapped = entry.clone();
        let _hook = register_after_snapshot_directory_discovery_hook(entry, move || {
            if swapped.is_dir() {
                fs::remove_dir_all(&swapped).expect("remove source directory");
            } else {
                fs::remove_file(&swapped).expect("remove regular input");
            }
            symlink(&target, &swapped).expect("replace entry with symlink");
        });

        let error = immutable_replay_snapshot(source.path(), &[])
            .expect_err("symlink swap must fail closed");
        assert!(
            error.message.contains("refused a symlink"),
            "directory={swap_directory}: {}",
            error.message
        );
    }
}

#[cfg(unix)]
#[test]
fn immutable_replay_snapshot_preserves_executable_files() {
    use std::os::unix::fs::PermissionsExt;

    let source = tempfile::tempdir().expect("source");
    let script = source.path().join("script.sh");
    homeboy_test_support::write_executable(&script, "#!/bin/sh\nexit 0\n", 0o755)
        .expect("write script");

    let snapshot = immutable_replay_snapshot(source.path(), &[]).expect("seal replay artifact");
    assert_ne!(
        fs::metadata(snapshot.path().join("script.sh"))
            .expect("staged script metadata")
            .permissions()
            .mode()
            & 0o100,
        0
    );
}

#[test]
fn snapshot_construction_failure_does_not_start_transport_or_accept_source_drift() {
    let source = tempfile::tempdir().expect("source");
    let scratch = tempfile::tempdir().expect("admitted scratch");
    let marker = tempfile::NamedTempFile::new().expect("marker");
    fs::remove_file(marker.path()).expect("remove marker");
    let missing_source = source.path().join("missing-workspace");
    let error = stream_snapshot(
        &missing_source,
        &format!("touch {}", marker.path().display()),
        &[],
        "test SSH snapshot transport",
        Some(scratch.path()),
    )
    .expect_err("construction failure must reject transport");
    assert_eq!(error.details["classification"], "snapshot_construction");
    assert_eq!(error.details["recovery"]["owner"], "durable_lifecycle");
    assert_eq!(
        error.details["recovery"]["action"],
        "project_lifecycle_recovery"
    );
    assert!(error.details["recovery"]["command"].is_null());
    assert!(
        !marker.path().exists(),
        "transport must not start after staging failure"
    );
}

#[test]
fn snapshot_staging_is_stable_with_sibling_worktrees_and_ignored_outputs() {
    crate::test_support::with_isolated_home(|_| {
        let roots = homeboy_core::paths::PathRoots::from_environment().expect("roots");
        let workspace_root = tempfile::tempdir().expect("workspace root");
        let source = workspace_root.path().join("homeboy@task");
        let runner_root = tempfile::tempdir().expect("runner root");
        fs::create_dir_all(&source).expect("source directory");
        fs::write(source.join("tracked.txt"), "source\n").expect("tracked source");
        fs::write(source.join(".gitignore"), "generated/\ntarget/\n").expect("gitignore");
        git(&source, &["init", "-b", "main"]);
        git(&source, &["config", "user.email", "test@example.com"]);
        git(&source, &["config", "user.name", "Test User"]);
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", "baseline"]);
        for index in 0..16 {
            let sibling = workspace_root
                .path()
                .join(format!("homeboy@sibling-{index}"));
            let output = std::process::Command::new("git")
                .args(["worktree", "add", "--detach"])
                .arg(&sibling)
                .arg("HEAD")
                .current_dir(&source)
                .output()
                .expect("create sibling worktree");
            assert!(
                output.status.success(),
                "create sibling worktree: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        fs::create_dir_all(source.join("generated/runtime")).expect("generated directory");
        fs::create_dir_all(source.join("target/debug")).expect("target directory");
        fs::write(source.join("generated/runtime/output.js"), "generated\n")
            .expect("generated output");
        fs::write(source.join("target/debug/homeboy"), "binary\n").expect("target output");

        rooted_local_runner(&roots, "lab-stable-clean-worktree", runner_root.path());
        let options = RunnerWorkspaceSyncOptions {
            path: source.display().to_string(),
            mode: RunnerWorkspaceSyncMode::Snapshot,
            controller_routed_git: false,
            changed_since_base: None,
            git_fetch_refs: Vec::new(),
            snapshot_includes: Vec::new(),
            exact_snapshot: false,
            allow_dirty_lab_workspace: false,
            validation_dependency_ids: None,
            run_isolation_token: None,
        };

        for attempt in 0..3 {
            let (synced, exit_code) = crate::workspace::sync::sync_workspace(
                "lab-stable-clean-worktree",
                options.clone(),
                &crate::WorkspaceControl::default(),
            )
            .expect("clean worktree snapshot must remain stable");
            assert_eq!(exit_code, 0, "attempt {attempt}");
            let staged = Path::new(&synced.remote_path);
            assert!(staged.join("tracked.txt").is_file());
            assert!(!staged.join("generated/runtime/output.js").exists());
            assert!(!staged.join("target/debug/homeboy").exists());
        }
    });
}

#[cfg(unix)]
#[test]
fn content_hash_binds_tracked_unresolved_symlinks_deterministically() {
    use std::os::unix::fs::symlink;

    // A tracked symlink whose target is intentionally unavailable on the
    // controller (e.g. `blogs.dir -> /nfs`) is a valid Git workspace shape and
    // must not fail content hashing. (#8374)
    let dir = tempfile::tempdir().expect("workspace");
    symlink("/nfs", dir.path().join("blogs.dir")).expect("unresolved symlink");
    fs::write(dir.path().join("regular.txt"), "content\n").expect("regular file");

    let hash = workspace_content_hash(dir.path(), &[])
        .expect("an unresolved tracked symlink must not fail content hashing");
    assert!(!hash.is_empty());
    // Deterministic: re-hashing the same shape yields the same identity.
    let repeat = workspace_content_hash(dir.path(), &[]).expect("repeat hash");
    assert_eq!(hash, repeat, "content hash must be deterministic");

    // The symlink target text is part of the identity: changing it changes hash.
    let other = tempfile::tempdir().expect("other workspace");
    symlink("/different-target", other.path().join("blogs.dir")).expect("other symlink");
    fs::write(other.path().join("regular.txt"), "content\n").expect("regular file");
    let other_hash = workspace_content_hash(other.path(), &[]).expect("other hash");
    assert_ne!(
        hash, other_hash,
        "a different symlink target must change the content hash"
    );
}

#[test]
fn git_backed_snapshot_preserves_tracked_internal_file_and_directory_links() {
    crate::test_support::with_isolated_home(|_| {
        use std::os::unix::fs::symlink;

        {
            let roots = homeboy_core::paths::PathRoots::from_environment().expect("roots");
            let controller = tempfile::tempdir().expect("controller");
            let source = controller.path().join("source");
            let runner_root = tempfile::tempdir().expect("runner root");
            fs::create_dir_all(source.join("shared")).expect("shared directory");
            fs::create_dir_all(source.join("links")).expect("links directory");
            fs::write(source.join("shared/helper.mjs"), "export default 1;\n").expect("helper");
            fs::write(source.join("shared/tool.mjs"), "export default 2;\n").expect("tool");
            symlink("../shared/helper.mjs", source.join("links/helper.mjs"))
                .expect("internal file link");
            symlink("../shared", source.join("links/shared")).expect("internal directory link");
            git(&source, &["init", "-b", "main"]);
            git(&source, &["add", "."]);
            git(
                &source,
                &[
                    "-c",
                    "user.name=Homeboy Test",
                    "-c",
                    "user.email=test@homeboy.invalid",
                    "commit",
                    "-m",
                    "source",
                ],
            );

            rooted_local_runner(&roots, "lab-internal-links", runner_root.path());
            let (output, _) = crate::workspace::sync::sync_workspace(
                "lab-internal-links",
                RunnerWorkspaceSyncOptions {
                    path: source.display().to_string(),
                    mode: RunnerWorkspaceSyncMode::SnapshotGit,
                    ..Default::default()
                },
                &crate::WorkspaceControl::default(),
            )
            .expect("materialize Git-backed snapshot");
            let remote = Path::new(&output.remote_path);

            assert!(remote
                .join("links/helper.mjs")
                .symlink_metadata()
                .expect("file link metadata")
                .file_type()
                .is_symlink());
            assert!(remote
                .join("links/shared")
                .symlink_metadata()
                .expect("directory link metadata")
                .file_type()
                .is_symlink());
            assert_eq!(
                fs::read_link(remote.join("links/helper.mjs")).expect("file link target"),
                Path::new("../shared/helper.mjs")
            );
            assert_eq!(
                fs::read_link(remote.join("links/shared")).expect("directory link target"),
                Path::new("../shared")
            );
            assert!(
                homeboy_test_support::git::output(remote, &["status", "--porcelain=v1"]).is_empty(),
                "tracked internal links must not change the exact Git checkout"
            );
        }
    });
}

#[test]
fn snapshot_git_omits_absent_optional_root_context_paths() {
    crate::test_support::with_isolated_home(|_| {
        let optional_paths = ["/.datamachine", "/.claude", "/AGENTS.md", "/.git"];

        for (index, ignored_paths) in optional_paths
            .iter()
            .map(|path| vec![*path])
            .chain(std::iter::once(optional_paths.to_vec()))
            .enumerate()
        {
            let source = tempfile::tempdir().expect("source workspace");
            let runner_root = tempfile::tempdir().expect("runner root");
            fs::write(source.path().join("README.md"), "source\n").expect("source file");
            fs::write(source.path().join(".gitignore"), ignored_paths.join("\n"))
                .expect("optional context excludes");
            git(source.path(), &["init", "-b", "main"]);
            git(source.path(), &["config", "user.email", "test@example.com"]);
            git(source.path(), &["config", "user.name", "Test User"]);
            git(source.path(), &["add", "."]);
            git(source.path(), &["commit", "-m", "source"]);

            crate::create(
                &format!(
                    r#"{{"id":"lab-optional-context-{index}","kind":"local","workspace_root":"{}"}}"#,
                    runner_root.path().display()
                ),
                false,
            )
            .expect("create runner");

            let (output, exit_code) = sync_workspace(
                &format!("lab-optional-context-{index}"),
                RunnerWorkspaceSyncOptions {
                    path: source.path().display().to_string(),
                    mode: RunnerWorkspaceSyncMode::SnapshotGit,
                    ..Default::default()
                },
                &crate::WorkspaceControl::default(),
            )
            .expect("absent optional context paths must not block SnapshotGit materialization");

            assert_eq!(exit_code, 0);
            assert!(Path::new(&output.remote_path).join("README.md").exists());
        }
    });
}

#[cfg(unix)]
#[test]
fn snapshot_archive_fails_for_existing_unreadable_input() {
    use std::os::unix::fs::PermissionsExt;

    let source = tempfile::tempdir().expect("source workspace");
    let destination = tempfile::tempdir().expect("destination workspace");
    let unreadable = source.path().join("unreadable.txt");
    fs::write(&unreadable, "private\n").expect("unreadable source file");
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))
        .expect("remove source read permission");

    if fs::read(&unreadable).is_ok() {
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600))
            .expect("restore source permission");
        return;
    }

    let error = copy_snapshot_to_directory(source.path(), destination.path(), &[])
        .expect_err("an existing unreadable source input must fail materialization");
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600))
        .expect("restore source permission");

    assert!(error.message.contains("prepare local workspace snapshot"));
    assert!(error.message.contains("Permission denied"));
}

#[test]
fn snapshot_content_hash_matches_materialized_workspace_after_runner_metadata_injection() {
    // Materialization stages under the runtime tempdir; hold the isolated
    // home so a concurrent test cannot swap or reclaim that root mid-copy.
    crate::test_support::with_isolated_home(|_| {
        snapshot_content_hash_matches_materialized_workspace_after_runner_metadata_injection_body()
    });
}

fn snapshot_content_hash_matches_materialized_workspace_after_runner_metadata_injection_body() {
    // This mirrors a Lab snapshot of a repository such as homeboy-extensions:
    // the runner records its metadata beside (never inside) the extracted
    // source, which has no `.homeboy` directory of its own.
    let controller = tempfile::tempdir().expect("controller");
    let source = controller.path().join("homeboy-extensions@fixture");
    let dependency = controller.path().join("dependency");
    let destination = controller.path().join("materialized");
    let excludes = vec![
        ".git/".to_string(),
        "generated-state".to_string(),
        "generated-state/**".to_string(),
    ];

    fs::create_dir_all(source.join("packages/runtime")).expect("source package directory");
    fs::create_dir_all(source.join("generated-state")).expect("generated state directory");
    fs::write(
        source.join("packages/runtime/runner.sh"),
        "#!/bin/sh\nexit 0\n",
    )
    .expect("runner script");
    fs::write(source.join("generated-state/cache.bin"), "excluded\n").expect("generated state");

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let script = source.join("packages/runtime/runner.sh");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("executable mode");
        fs::create_dir_all(dependency.join("dist")).expect("dependency directory");
        fs::write(dependency.join("dist/index.js"), "export default {};\n")
            .expect("dependency file");
        symlink(&dependency, source.join("packages/runtime/dependency"))
            .expect("dependency symlink");
    }

    let expected = workspace_content_hash(&source, &excludes).expect("controller hash");
    copy_snapshot_to_directory(&source, &destination, &excludes).expect("materialize snapshot");
    let metadata = workspace_metadata_file(&destination);
    fs::create_dir_all(metadata.parent().expect("state dir")).expect("runner state directory");
    fs::write(&metadata, r#"{"schema":"homeboy/runner-workspace/v1"}"#).expect("runner metadata");

    assert!(!destination.join(".homeboy").exists());
    assert!(destination.join("packages/runtime/runner.sh").is_file());
    assert!(!destination.join("generated-state").exists());
    assert_eq!(
        workspace_content_hash(&destination, &excludes).expect("materialized hash"),
        expected,
        "the controller hash must describe the bytes and structure that the runner verifies"
    );
}

#[test]
#[cfg(unix)]
fn workspace_content_hash_normalizes_git_materialization_umask_modes() {
    use std::os::unix::fs::PermissionsExt;

    let controller = tempfile::tempdir().expect("controller");
    let runner = tempfile::tempdir().expect("runner");
    for root in [controller.path(), runner.path()] {
        fs::create_dir_all(root.join("src")).expect("source directory");
        fs::write(root.join("src/library.rs"), "pub fn fixture() {}\n").expect("source file");
        fs::write(root.join("src/run.sh"), "#!/bin/sh\n").expect("executable file");
    }
    fs::set_permissions(
        controller.path().join("src"),
        fs::Permissions::from_mode(0o755),
    )
    .expect("controller directory mode");
    fs::set_permissions(runner.path().join("src"), fs::Permissions::from_mode(0o775))
        .expect("runner directory mode");
    fs::set_permissions(
        controller.path().join("src/library.rs"),
        fs::Permissions::from_mode(0o644),
    )
    .expect("controller file mode");
    fs::set_permissions(
        runner.path().join("src/library.rs"),
        fs::Permissions::from_mode(0o664),
    )
    .expect("runner file mode");
    fs::set_permissions(
        controller.path().join("src/run.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .expect("controller executable mode");
    fs::set_permissions(
        runner.path().join("src/run.sh"),
        fs::Permissions::from_mode(0o775),
    )
    .expect("runner executable mode");

    assert_eq!(
        workspace_content_hash(controller.path(), &[]).expect("controller hash"),
        workspace_content_hash(runner.path(), &[]).expect("runner hash"),
        "Git checkout umask differences must not change materialized content identity"
    );
}

/// Each permission policy decides which mode bits are content identity.
/// Portable (the default) ignores modes so a transport that drops execute
/// bits still verifies; v2 unix-executable keeps its historical any-execute
/// semantics without umask bits; v3 owner-executable binds only the owner
/// execute bit, because tar extraction under a Linux runner umask can drop
/// non-owner execute bits.
#[test]
#[cfg(unix)]
fn workspace_content_hash_permission_policies_bind_only_their_mode_bits() {
    use std::os::unix::fs::PermissionsExt;

    for (policy, controller_mode, runner_mode, same_identity) in [
        (WORKSPACE_CONTENT_PERMISSION_PORTABLE, 0o755, 0o644, true),
        (
            WORKSPACE_CONTENT_PERMISSION_UNIX_EXECUTABLE,
            0o644,
            0o664,
            true,
        ),
        (
            WORKSPACE_CONTENT_PERMISSION_UNIX_EXECUTABLE,
            0o644,
            0o755,
            false,
        ),
        (
            WORKSPACE_CONTENT_PERMISSION_UNIX_EXECUTABLE,
            0o641,
            0o640,
            false,
        ),
        (
            WORKSPACE_CONTENT_PERMISSION_UNIX_OWNER_EXECUTABLE,
            0o641,
            0o640,
            true,
        ),
        (
            WORKSPACE_CONTENT_PERMISSION_UNIX_OWNER_EXECUTABLE,
            0o640,
            0o740,
            false,
        ),
        (
            WORKSPACE_CONTENT_PERMISSION_UNIX_OWNER_EXECUTABLE,
            0o755,
            0o644,
            false,
        ),
    ] {
        let controller = tempfile::tempdir().expect("controller workspace");
        let runner = tempfile::tempdir().expect("runner workspace");
        let hashes = [
            (controller.path(), controller_mode),
            (runner.path(), runner_mode),
        ]
        .map(|(workspace, mode)| {
            let tool = workspace.join("tool");
            fs::write(&tool, "#!/bin/sh\n").expect("tool");
            fs::set_permissions(&tool, fs::Permissions::from_mode(mode)).expect("mode");
            workspace_content_hash_for_policy(workspace, &[], policy).expect("hash")
        });
        assert_eq!(
            hashes[0] == hashes[1],
            same_identity,
            "{policy}: {controller_mode:o} vs {runner_mode:o}"
        );
    }
    assert_eq!(
        workspace_content_hash_algorithm(WORKSPACE_CONTENT_PERMISSION_UNIX_EXECUTABLE).as_deref(),
        Some("homeboy-workspace-content-v2+unix-executable")
    );
    assert_eq!(
        workspace_content_hash_algorithm(WORKSPACE_CONTENT_PERMISSION_UNIX_OWNER_EXECUTABLE)
            .as_deref(),
        Some("homeboy-workspace-content-v3+unix-owner-executable")
    );
}

#[test]
#[cfg(unix)]
fn workspace_content_hash_rejects_dereferenced_symlink_target_drift() {
    let controller = tempfile::tempdir().expect("controller workspace");
    let dependency = tempfile::tempdir().expect("dependency workspace");
    let target = dependency.path().join("tool");
    fs::write(&target, "first target\n").expect("first target contents");
    std::os::unix::fs::symlink(&target, controller.path().join("tool"))
        .expect("controller symlink");

    let expected = workspace_content_hash(controller.path(), &[]).expect("initial hash");
    fs::write(&target, "changed target\n").expect("changed target contents");
    assert_ne!(
        workspace_content_hash(controller.path(), &[]).expect("changed hash"),
        expected,
        "the dereferenced symlink target content remains provenance-bound"
    );
}

#[test]
fn workspace_content_manifest_contains_every_materialized_path() {
    let workspace = tempfile::tempdir().expect("workspace");
    fs::write(workspace.path().join("a".repeat(193)), "contents\n").expect("long path file");

    let manifest = workspace_content_manifest_for_policy(
        workspace.path(),
        &[],
        crate::WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY,
    )
    .expect("content manifest");
    assert_eq!(manifest.entry_count, 1);
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(manifest.entries[0].bytes, Some(9));
    assert!(manifest.entries[0].sha256.is_some());
}

#[test]
#[cfg(not(unix))]
fn workspace_content_hash_non_unix_rejects_unix_executable_policy() {
    let workspace = tempfile::tempdir().expect("workspace");
    fs::write(workspace.path().join("file.txt"), "portable bytes\n").expect("source file");
    let error = workspace_content_hash_for_policy(
        workspace.path(),
        &[],
        WORKSPACE_CONTENT_PERMISSION_UNIX_EXECUTABLE,
    )
    .expect_err("non-Unix cannot verify Unix executable policy");
    assert!(error.message.contains("unsupported on this platform"));
}

#[test]
fn snapshot_content_hash_binds_user_owned_homeboy_files_but_ignores_runner_state() {
    let controller = tempfile::tempdir().expect("controller");
    let source = controller.path().join("homeboy-extensions@fixture");
    let destination = controller.path().join("materialized");
    let excludes = vec![".git/".to_string()];
    fs::create_dir_all(source.join(".homeboy")).expect("user metadata directory");
    fs::create_dir_all(source.join("src")).expect("source directory");
    fs::write(
        source.join(".homeboy/user-settings.json"),
        "{\"enabled\":true}\n",
    )
    .expect("user metadata");
    fs::write(source.join("src/lib.rs"), "pub fn fixture() {}\n").expect("source file");

    let expected = workspace_content_hash(&source, &excludes).expect("controller hash");
    copy_snapshot_to_directory(&source, &destination, &excludes).expect("materialize snapshot");
    let metadata = workspace_metadata_file(&destination);
    let state_dir = metadata.parent().expect("state dir").to_path_buf();
    fs::create_dir_all(&state_dir).expect("runner state directory");
    fs::write(&metadata, r#"{"schema":"homeboy/runner-workspace/v1"}"#).expect("runner metadata");

    assert_eq!(
        workspace_content_hash(&destination, &excludes).expect("materialized hash"),
        expected,
        "runner metadata must not change the controller identity"
    );

    fs::create_dir_all(state_dir.join("lab-at-files")).expect("Lab input directory");
    fs::write(
        state_dir.join("lab-at-files/plan.json"),
        "{\"task\":\"fixture\"}\n",
    )
    .expect("materialized Lab input");
    assert_eq!(
        workspace_content_hash(&destination, &excludes).expect("Lab input-insensitive hash"),
        expected,
        "broker-owned Lab @files must not change the controller identity"
    );
    let manifest = workspace_content_manifest_for_policy(
        &destination,
        &excludes,
        crate::WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY,
    )
    .expect("materialized manifest");
    assert!(
        manifest
            .entries
            .iter()
            .all(|entry| !entry.path.starts_with(".homeboy/lab-at-files")),
        "broker-owned Lab @files must not enter the source manifest"
    );

    fs::write(
        &metadata,
        r#"{"schema":"homeboy/runner-workspace/v2","changed":true}"#,
    )
    .expect("changed runner metadata");
    assert_eq!(
        workspace_content_hash(&destination, &excludes).expect("metadata-insensitive hash"),
        expected,
        "runner metadata bytes and mode are transport state"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(&metadata, fs::Permissions::from_mode(0o600))
            .expect("changed runner metadata mode");
        assert_eq!(
            workspace_content_hash(&destination, &excludes).expect("mode-insensitive hash"),
            expected,
            "runner metadata mode is transport state"
        );
    }

    fs::write(
        destination.join(".homeboy/user-settings.json"),
        "{\"enabled\":false}\n",
    )
    .expect("changed user metadata");
    assert_ne!(
        workspace_content_hash(&destination, &excludes).expect("mutated hash"),
        expected,
        "user-owned `.homeboy` children must remain fail-closed"
    );

    fs::write(
        destination.join(".homeboy/user-settings.json"),
        "{\"enabled\":true}\n",
    )
    .expect("restore user metadata");
    assert_eq!(
        workspace_content_hash(&destination, &excludes).expect("restored hash"),
        expected,
        "restoring user metadata restores the materialized identity"
    );
    fs::write(destination.join("src/lib.rs"), "pub fn changed() {}\n")
        .expect("changed source file");
    assert_ne!(
        workspace_content_hash(&destination, &excludes).expect("changed source hash"),
        expected,
        "ordinary workspace files must remain bound by the identity"
    );
}

#[test]
fn snapshot_content_hash_matches_tar_when_a_directory_is_excluded() {
    for pattern in [".config-dir", ".config-dir/", ".config-dir/**"] {
        let controller = tempfile::tempdir().expect("controller");
        let source = controller.path().join("source");
        let destination = controller.path().join("materialized");
        let excludes = vec![pattern.to_string()];
        fs::create_dir_all(source.join(".config-dir")).expect("config directory");
        fs::create_dir_all(source.join("src")).expect("source directory");
        fs::write(
            source.join(".config-dir/user-settings.json"),
            "user-owned\n",
        )
        .expect("user config");
        fs::write(source.join("src/lib.rs"), "pub fn fixture() {}\n").expect("source file");

        let expected = workspace_content_hash(&source, &excludes).expect("controller hash");
        copy_snapshot_to_directory(&source, &destination, &excludes).expect("materialize snapshot");
        let metadata = workspace_metadata_file(&destination);
        fs::create_dir_all(metadata.parent().expect("state dir")).expect("runner state directory");
        fs::write(&metadata, "transport metadata\n").expect("runner metadata");

        assert_eq!(
            workspace_content_hash(&destination, &excludes).expect("materialized hash"),
            expected,
            "exclude pattern `{pattern}` must hash the same tree tar materializes"
        );
    }
}

#[test]
#[cfg(unix)]
fn copy_snapshot_materializes_symlinked_dependency_contents() {
    // End-to-end guard for #3913: a primary workspace that wires a
    // dependency in via a symlink (here `.ci/dep` -> a sibling checkout)
    // must land the real dependency file contents in the snapshot, not a
    // dangling link, so an offloaded plan path traversing the symlink
    // resolves on the runner.
    let controller = tempfile::tempdir().expect("controller");
    let source = controller.path().join("primary");
    let dependency = controller.path().join("dependency");
    let dependency_file = dependency.join("packages/cli/dist/index.js");
    let excluded_dependency_file = dependency.join("generated-state/secret.txt");
    std::fs::create_dir_all(dependency_file.parent().unwrap()).expect("dependency dir");
    std::fs::create_dir_all(excluded_dependency_file.parent().unwrap())
        .expect("excluded dependency dir");
    std::fs::write(&dependency_file, "#!/usr/bin/env node\n").expect("dependency file");
    std::fs::write(&excluded_dependency_file, "controller-only\n")
        .expect("excluded dependency file");
    std::fs::create_dir_all(source.join(".ci")).expect("ci dir");
    std::os::unix::fs::symlink(&dependency, source.join(".ci/dep")).expect("dep symlink");

    let destination = controller.path().join("snapshot");
    crate::workspace::snapshot::copy_snapshot_to_directory(
        &source,
        &destination,
        &[
            "generated-state".to_string(),
            "generated-state/**".to_string(),
        ],
    )
    .expect("copy snapshot");

    let materialized = destination.join(".ci/dep/packages/cli/dist/index.js");
    assert!(
        !materialized.symlink_metadata().expect("entry").is_symlink(),
        "symlinked dependency directory must be dereferenced, not copied as a link"
    );
    assert_eq!(
        std::fs::read_to_string(&materialized).expect("materialized dependency file"),
        "#!/usr/bin/env node\n"
    );
    assert!(
        !destination
            .join(".ci/dep/generated-state/secret.txt")
            .exists(),
        "snapshot exclusions must also apply inside dereferenced dependencies"
    );
}

/// #17235: a subdirectory component's gate candidate is fingerprinted at the
/// repository root. Materializing the subdirectory as its own Git root can
/// never verify; materializing the request's repository root does, the gate
/// runs from the component subpath, and changed component content still fails.
#[test]
fn snapshot_git_subdirectory_gate_candidate_verifies_at_repository_root() {
    use homeboy_agents::agent_task_gate::placement::{candidate_subpath, LabGateRequest};
    crate::test_support::with_isolated_home(|_| {
        let roots = homeboy_core::paths::PathRoots::from_environment().expect("roots");
        let source = tempfile::tempdir().expect("source repository");
        let runner_root = tempfile::tempdir().expect("runner root");
        let component = source.path().join("plugins/comp");
        fs::create_dir_all(source.path().join(".github/workflows")).expect("workflows");
        fs::create_dir_all(component.join("docs")).expect("component docs");
        fs::write(source.path().join(".github/workflows/ci.yml"), "on: push\n").expect("ci");
        fs::write(source.path().join("README.md"), "monorepo\n").expect("readme");
        fs::write(component.join("comp.php"), "<?php // component\n").expect("component");
        fs::write(component.join("docs/readme.md"), "docs\n").expect("docs");
        for args in [
            vec!["init", "--quiet", "-b", "main"],
            vec!["add", "."],
            vec![
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=test@homeboy.invalid",
                "commit",
                "--quiet",
                "-m",
                "monorepo",
            ],
        ] {
            assert!(std::process::Command::new("git")
                .args(&args)
                .current_dir(source.path())
                .status()
                .expect("git")
                .success());
        }
        rooted_local_runner(&roots, "lab-subdir-gate", runner_root.path());
        let sync = |path: &Path| {
            crate::workspace::sync::sync_workspace(
                "lab-subdir-gate",
                RunnerWorkspaceSyncOptions {
                    path: path.display().to_string(),
                    mode: RunnerWorkspaceSyncMode::SnapshotGit,
                    controller_routed_git: false,
                    changed_since_base: None,
                    git_fetch_refs: Vec::new(),
                    snapshot_includes: Vec::new(),
                    exact_snapshot: false,
                    allow_dirty_lab_workspace: false,
                    validation_dependency_ids: None,
                    run_isolation_token: None,
                },
                &crate::WorkspaceControl::default(),
            )
            .expect("materialize gate candidate")
            .0
        };

        let candidate = homeboy_agents::agent_task_promotion::candidate_fingerprint(
            &component.display().to_string(),
        )
        .expect("controller fingerprint");
        let subpath = candidate_subpath(&component, &candidate).expect("subpath");
        assert_eq!(subpath.as_deref(), Some("plugins/comp"));
        let request: LabGateRequest = serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-lab-gate-request/v2",
            "runner_id": "lab-subdir-gate",
            "candidate": candidate,
            "index": 0,
            "argv": ["true"],
            "label": "true",
            "visibility": "visible",
            "reveal_policy": "full_evidence",
            "environment": {},
            "package_artifacts": [],
            "declared_plan": null,
            "timeout_seconds": 30,
            "no_progress_timeout_seconds": 30,
            "candidate_subpath": subpath,
        }))
        .expect("Lab gate request");

        // The pre-#17235 shape: the component subdirectory as its own root.
        let subdirectory_root = sync(&component);
        let error = request
            .verify_materialized_candidate(Path::new(&subdirectory_root.remote_path))
            .expect_err("a subdirectory-rooted workspace is not the candidate");
        assert!(error
            .message
            .contains("differs from the controller candidate"));

        let checkout = request
            .pinned_candidate_checkout(&component)
            .expect("pinned candidate checkout");
        let synced = sync(checkout.root());
        let remote = Path::new(&synced.remote_path);
        request
            .verify_materialized_candidate(remote)
            .expect("repository-root workspace verifies");
        let gate_cwd = request.gate_cwd(remote).expect("gate cwd");
        assert_eq!(gate_cwd, remote.join("plugins/comp"));
        assert!(gate_cwd.join("comp.php").is_file());

        fs::write(gate_cwd.join("comp.php"), "<?php // altered\n").expect("alter component");
        let error = request
            .verify_materialized_candidate(remote)
            .expect_err("changed component content is rejected");
        assert_eq!(
            error.details["differing_paths"],
            serde_json::json!(["plugins/comp/comp.php"])
        );
    });
}

#[test]
#[cfg(unix)]
fn copy_snapshot_to_directory_preserves_relative_symlinks() {
    crate::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().expect("source workspace");
        let destination = tempfile::tempdir().expect("destination workspace");
        fs::create_dir_all(source.path().join("node_modules/tool/bin")).expect("tool dir");
        fs::create_dir_all(source.path().join("node_modules/.bin")).expect("bin dir");
        fs::write(source.path().join("node_modules/tool/bin/tool.js"), "x\n").expect("tool");
        let links = [
            ("node_modules/.bin/tool", "../tool/bin/tool.js"),
            ("node_modules/tool-link", "tool"),
        ];
        for (link, target) in links {
            std::os::unix::fs::symlink(target, source.path().join(link)).expect("symlink");
        }

        copy_snapshot_to_directory(source.path(), destination.path(), &[]).expect("snapshot");

        for (link, target) in links {
            let path = destination.path().join(link);
            assert!(
                fs::symlink_metadata(&path).expect(link).is_symlink(),
                "{link}"
            );
            assert_eq!(
                fs::read_link(&path).expect(link),
                Path::new(target),
                "{link}"
            );
        }
    });
}
