use homeboy_core::error::posix_quote_arg;
use std::path::{Path, PathBuf};

use homeboy_core::observation::{LAB_OFFLOAD_METADATA_ENV, SOURCE_SNAPSHOT_METADATA_ENV};
use homeboy_core::source_snapshot::SourceSnapshot;

use super::snapshot::{
    workspace_content_hash_for_policy, workspace_content_manifest_for_policy,
    WorkspaceContentManifest, WorkspaceContentManifestEntry,
};
use super::types::GitMaterializationMode;
use super::workspace_content_hash_algorithm;

const LAB_SOURCE_SNAPSHOT_SYNC_MODE: &str = "lab_offload";
const SYNTHETIC_SNAPSHOT_BASELINE_REF: &str = "refs/heads/homeboy-snapshot-baseline";
const SYNTHETIC_SNAPSHOT_AUTHOR: &str = "Homeboy Snapshot <snapshot@homeboy.invalid> 0 +0000";
const CONTENT_MANIFEST_DIFFERENCE_LIMIT: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedLabWorkspaceProvenance {
    pub source_revision: String,
    pub source_dirty: bool,
    pub materialization_mode: String,
    pub runner_id: String,
    pub workspace_identity: String,
    pub snapshot_hash: String,
    content_hash: String,
    content_hash_algorithm: String,
    permission_policy: String,
    content_manifest: Option<WorkspaceContentManifest>,
    sync_excludes: Vec<String>,
    local_source_path: Option<String>,
    remote_workspace_path: String,
    synthetic_checkout_commit: Option<String>,
    synthetic_checkout_ref: Option<String>,
    synthetic_checkout_tree: Option<String>,
}

pub(crate) fn materialize_verified_lab_snapshot_git_baseline(
    expected_remote_component_path: &str,
    materialized_workspace_path: &Path,
    snapshot: SourceSnapshot,
    lab: serde_json::Value,
) -> std::result::Result<String, String> {
    let provenance = verify_lab_workspace(
        expected_remote_component_path,
        materialized_workspace_path,
        snapshot,
        lab,
    )?;
    if provenance.materialization_mode == "git" {
        return Err(
            "does not require a synthetic Git baseline for git materialization".to_string(),
        );
    }
    let git_path = materialized_workspace_path.join(".git");
    if git_path.exists() {
        match super::util::verify_valid_git_representation(materialized_workspace_path) {
            Ok(()) => {
                // A replay reaches the same accepted snapshot after a prior worker has
                // already materialized its deterministic baseline. Reuse it only after
                // validating every provenance and Git-root invariant.
                verify_lab_workspace_git_root(materialized_workspace_path, &provenance)?;
                return git_with_env(materialized_workspace_path, &["rev-parse", "HEAD"], &[]);
            }
            Err(_) if git_path.is_file() && provenance.materialization_mode != "snapshot-git" => {
                // A leftover linked-worktree gitfile whose gitdir was not
                // snapshotted is not a reusable baseline. Snapshot modes replace
                // it with a verified synthetic checkout before handoff.
                std::fs::remove_file(&git_path)
                    .map_err(|error| format!("could not replace invalid .git pointer: {error}"))?;
            }
            Err(error) => {
                return Err(format!(
                    "workspace .git representation is not a valid Git checkout: {}",
                    error.message
                ))
            }
        }
    }
    if let Some(path) = nested_git_metadata(materialized_workspace_path, &provenance.sync_excludes)?
    {
        return Err(format!(
            "snapshot workspace contains nested Git metadata at {}",
            path.display()
        ));
    }

    git_with_env(
        materialized_workspace_path,
        &[
            "init",
            "--quiet",
            "--initial-branch=homeboy-snapshot-baseline",
        ],
        &[],
    )?;
    stage_synthetic_baseline(materialized_workspace_path)?;
    let tree = git_with_env(materialized_workspace_path, &["write-tree"], &[])?;
    let message = synthetic_snapshot_baseline_message(&provenance);
    let commit = git_with_env(
        materialized_workspace_path,
        &["commit-tree", &tree, "-m", &message],
        &[
            ("GIT_AUTHOR_NAME", "Homeboy Snapshot"),
            ("GIT_AUTHOR_EMAIL", "snapshot@homeboy.invalid"),
            ("GIT_COMMITTER_NAME", "Homeboy Snapshot"),
            ("GIT_COMMITTER_EMAIL", "snapshot@homeboy.invalid"),
            ("GIT_AUTHOR_DATE", "1970-01-01T00:00:00Z"),
            ("GIT_COMMITTER_DATE", "1970-01-01T00:00:00Z"),
        ],
    )?;
    git_with_env(
        materialized_workspace_path,
        &["update-ref", SYNTHETIC_SNAPSHOT_BASELINE_REF, &commit],
        &[],
    )?;
    Ok(commit)
}

/// Verifies the Git state accepted for a Lab materialization. Snapshot modes
/// may only use Homeboy's deterministic synthetic baseline.
pub(crate) fn verify_lab_workspace_git_root(
    workspace: &Path,
    provenance: &VerifiedLabWorkspaceProvenance,
) -> std::result::Result<(), String> {
    match provenance.materialization_mode.as_str() {
        "git" => verify_git_materialization_root(workspace, provenance),
        "snapshot" | "filesystem_snapshot" => {
            verify_synthetic_snapshot_git_baseline(workspace, provenance)
        }
        "snapshot-git" => verify_materialized_snapshot_git_checkout(workspace, provenance),
        mode => Err(format!(
            "unsupported workspace materialization mode `{mode}`"
        )),
    }
}

fn verify_materialized_snapshot_git_checkout(
    workspace: &Path,
    provenance: &VerifiedLabWorkspaceProvenance,
) -> std::result::Result<(), String> {
    verify_snapshot_workspace_content(workspace, provenance)?;
    let root = workspace
        .canonicalize()
        .map_err(|error| format!("could not canonicalize workspace: {error}"))?;
    let git_root = PathBuf::from(git_with_env(
        workspace,
        &["rev-parse", "--show-toplevel"],
        &[],
    )?)
    .canonicalize()
    .map_err(|error| format!("could not canonicalize Git root: {error}"))?;
    if root != git_root {
        return Err("Git top-level does not exactly match the managed workspace root".to_string());
    }
    if let Some(path) = nested_git_metadata(workspace, &provenance.sync_excludes)? {
        return Err(format!(
            "snapshot workspace contains nested Git metadata at {}",
            path.display()
        ));
    }
    match (
        provenance.synthetic_checkout_commit.as_deref(),
        provenance.synthetic_checkout_ref.as_deref(),
        provenance.synthetic_checkout_tree.as_deref(),
    ) {
        (None, None, None) => return verify_exact_snapshot_git_checkout(workspace, provenance),
        (Some(_), Some(_), Some(_)) => {}
        _ => {
            return Err(
                "snapshot-git provenance must provide either a complete synthetic checkout identity or none"
                    .to_string(),
            )
        }
    }
    let expected_commit = provenance
        .synthetic_checkout_commit
        .as_deref()
        .filter(|value| is_git_revision(value))
        .ok_or("snapshot-git provenance is missing a valid synthetic checkout commit")?;
    let expected_ref = provenance
        .synthetic_checkout_ref
        .as_deref()
        .filter(|value| value.starts_with("refs/heads/"))
        .ok_or("snapshot-git provenance is missing a synthetic checkout branch ref")?;
    let expected_tree = provenance
        .synthetic_checkout_tree
        .as_deref()
        .filter(|value| is_git_revision(value))
        .ok_or("snapshot-git provenance is missing a valid synthetic checkout tree")?;
    if git_with_env(workspace, &["symbolic-ref", "--quiet", "HEAD"], &[])? != expected_ref {
        return Err("snapshot-git HEAD is not on the recorded synthetic checkout ref".to_string());
    }
    if git_with_env(workspace, &["rev-parse", "HEAD"], &[])? != expected_commit
        || git_with_env(workspace, &["rev-parse", expected_ref], &[])? != expected_commit
    {
        return Err(
            "snapshot-git HEAD/ref does not match the recorded synthetic checkout commit"
                .to_string(),
        );
    }
    if !git_with_env(
        workspace,
        &["status", "--porcelain", "--untracked-files=all", "--", "."],
        &[],
    )?
    .is_empty()
    {
        return Err("snapshot-git workspace is not clean".to_string());
    }
    if git_with_env(workspace, &["rev-parse", "HEAD^{tree}"], &[])? != expected_tree
        || git_with_env(workspace, &["write-tree"], &[])? != expected_tree
    {
        return Err("snapshot-git checkout tree does not match recorded provenance".to_string());
    }
    if git_with_env(
        workspace,
        &["rev-list", "--parents", "-n", "1", "HEAD"],
        &[],
    )?
    .split_whitespace()
    .count()
        != 1
    {
        return Err("snapshot-git synthetic checkout commit must not have parents".to_string());
    }
    let identity = provenance.workspace_identity.as_str();
    if git_with_env(workspace, &["log", "-1", "--format=%B"], &[])?
        != format!("Homeboy snapshot {identity}")
    {
        return Err("snapshot-git commit message does not match its snapshot identity".to_string());
    }
    if git_with_env(workspace, &["show", "-s", "--format=%an <%ae>|%cn <%ce>", "HEAD"], &[])? != "Homeboy Snapshot <homeboy-snapshot@localhost>|Homeboy Snapshot <homeboy-snapshot@localhost>"
    {
        return Err("snapshot-git commit author/committer does not match Homeboy identity".to_string());
    }
    let expected_note = format!(
        "snapshot_identity={identity}\nsource_head={}\nsource_dirty={}",
        provenance.source_revision, provenance.source_dirty
    );
    if git_with_env(
        workspace,
        &["notes", "--ref=homeboy-snapshot", "show", "HEAD"],
        &[],
    )? != expected_note
    {
        return Err("snapshot-git note does not match the verified source snapshot".to_string());
    }
    Ok(())
}

/// Git-backed snapshot transport checks out the recorded source revision before
/// applying the filtered working-tree overlay. Its content hash binds that
/// overlay, while Git binds the checkout identity.
fn verify_exact_snapshot_git_checkout(
    workspace: &Path,
    provenance: &VerifiedLabWorkspaceProvenance,
) -> std::result::Result<(), String> {
    if git_with_env(workspace, &["rev-parse", "HEAD"], &[])? != provenance.source_revision {
        return Err("snapshot-git HEAD does not match the verified source revision".to_string());
    }
    // The staged checkout is also the runner's execution container. Its
    // reserved bookkeeping and @file paths are excluded from the verified
    // content hash, so they must not be reclassified as source dirt here.
    // All non-reserved paths still have to match the captured source state.
    let dirty = !git_status_ignoring_snapshot_excludes(workspace, provenance)?.is_empty();
    if dirty != provenance.source_dirty {
        return Err(
            "snapshot-git Git cleanliness does not match the verified source snapshot".to_string(),
        );
    }
    Ok(())
}

fn git_status_ignoring_snapshot_excludes(
    workspace: &Path,
    provenance: &VerifiedLabWorkspaceProvenance,
) -> std::result::Result<String, String> {
    let mut args = vec![
        "status".to_string(),
        "--porcelain".to_string(),
        "--untracked-files=all".to_string(),
        "--".to_string(),
        ".".to_string(),
    ];
    args.extend(homeboy_core::source_snapshot::git_exclude_pathspecs(
        &provenance.sync_excludes,
    ));
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    git_with_env(workspace, &args, &[])
}

fn verify_git_materialization_root(
    workspace: &Path,
    provenance: &VerifiedLabWorkspaceProvenance,
) -> std::result::Result<(), String> {
    let root = workspace
        .canonicalize()
        .map_err(|error| format!("could not canonicalize workspace: {error}"))?;
    let git_root = git_with_env(workspace, &["rev-parse", "--show-toplevel"], &[])?;
    let git_root = PathBuf::from(git_root)
        .canonicalize()
        .map_err(|error| format!("could not canonicalize Git root: {error}"))?;
    if root != git_root {
        return Err("Git top-level does not exactly match the managed workspace root".to_string());
    }
    let head = git_with_env(workspace, &["rev-parse", "HEAD"], &[])?;
    if head != provenance.source_revision {
        return Err("Git HEAD does not match the verified source revision".to_string());
    }
    if !git_with_env(workspace, &["status", "--porcelain"], &[])?.is_empty() {
        return Err("Git workspace is not clean".to_string());
    }
    Ok(())
}

fn verify_synthetic_snapshot_git_baseline(
    workspace: &Path,
    provenance: &VerifiedLabWorkspaceProvenance,
) -> std::result::Result<(), String> {
    verify_snapshot_workspace_content(workspace, provenance)?;
    let root = workspace
        .canonicalize()
        .map_err(|error| format!("could not canonicalize workspace: {error}"))?;
    let git_root = PathBuf::from(git_with_env(
        workspace,
        &["rev-parse", "--show-toplevel"],
        &[],
    )?)
    .canonicalize()
    .map_err(|error| format!("could not canonicalize Git root: {error}"))?;
    if root != git_root {
        return Err("Git top-level does not exactly match the managed workspace root".to_string());
    }
    if let Some(path) = nested_git_metadata(workspace, &provenance.sync_excludes)? {
        return Err(format!(
            "snapshot workspace contains nested Git metadata at {}",
            path.display()
        ));
    }
    if git_with_env(workspace, &["symbolic-ref", "--quiet", "HEAD"], &[])?
        != SYNTHETIC_SNAPSHOT_BASELINE_REF
    {
        return Err("synthetic snapshot baseline HEAD is not on its deterministic ref".to_string());
    }
    let head = git_with_env(workspace, &["rev-parse", "HEAD"], &[])?;
    if git_with_env(
        workspace,
        &["rev-parse", SYNTHETIC_SNAPSHOT_BASELINE_REF],
        &[],
    )? != head
    {
        return Err("synthetic snapshot baseline ref does not match HEAD".to_string());
    }
    // The synthetic baseline commits only the source content: reserved runner
    // bookkeeping and @file paths are deliberately excluded from the staged tree
    // (see `materialize_verified_lab_snapshot_git_baseline`). Scope the
    // cleanliness check to the same paths so those excluded, still-present files
    // are not reclassified as untracked dirt. This mirrors the exclusions used
    // by `verify_materialized_snapshot_git_checkout` and
    // `verify_exact_snapshot_git_checkout`.
    if !git_with_env(
        workspace,
        &["status", "--porcelain", "--untracked-files=all", "--", "."],
        &[],
    )?
    .is_empty()
    {
        return Err("synthetic snapshot Git workspace is not clean".to_string());
    }
    let tree = git_with_env(workspace, &["rev-parse", "HEAD^{tree}"], &[])?;
    if git_with_env(workspace, &["write-tree"], &[])? != tree {
        return Err(
            "synthetic snapshot baseline commit tree does not match the workspace".to_string(),
        );
    }
    let parents = git_with_env(
        workspace,
        &["rev-list", "--parents", "-n", "1", "HEAD"],
        &[],
    )?;
    if parents.split_whitespace().count() != 1 {
        return Err("synthetic snapshot baseline commit must not have parents".to_string());
    }
    let expected = synthetic_snapshot_baseline_commit(&tree, provenance);
    if git_with_env(workspace, &["cat-file", "commit", "HEAD"], &[])? != expected {
        return Err(
            "synthetic snapshot baseline commit does not match verified provenance".to_string(),
        );
    }
    Ok(())
}

fn synthetic_snapshot_baseline_message(provenance: &VerifiedLabWorkspaceProvenance) -> String {
    format!(
        "homeboy snapshot baseline\n\nsource-revision: {}\nworkspace-identity: {}\nsnapshot-hash: {}",
        provenance.source_revision, provenance.workspace_identity, provenance.snapshot_hash,
    )
}

fn synthetic_snapshot_baseline_commit(
    tree: &str,
    provenance: &VerifiedLabWorkspaceProvenance,
) -> String {
    format!(
        "tree {tree}\nauthor {SYNTHETIC_SNAPSHOT_AUTHOR}\ncommitter {SYNTHETIC_SNAPSHOT_AUTHOR}\n\n{}",
        synthetic_snapshot_baseline_message(provenance)
    )
}

/// Verifies a Lab-materialized workspace against its declared provenance.
/// Snapshot modes require byte-for-byte content parity; Git mode validates its
/// checkout identity separately because checkout normalization can change bytes.
pub(crate) fn verify_lab_workspace_from_env(
    expected_remote_component_path: &str,
    materialized_workspace_path: &Path,
) -> std::result::Result<VerifiedLabWorkspaceProvenance, String> {
    let snapshot: SourceSnapshot =
        homeboy_core::observation::env_json(SOURCE_SNAPSHOT_METADATA_ENV)
            .and_then(|value| serde_json::from_value(value).ok())
            .ok_or_else(|| "is missing source snapshot transport metadata".to_string())?;
    let lab: serde_json::Value = homeboy_core::observation::env_json(LAB_OFFLOAD_METADATA_ENV)
        .ok_or_else(|| "is missing Lab dispatch transport metadata".to_string())?;
    verify_lab_workspace(
        expected_remote_component_path,
        materialized_workspace_path,
        snapshot,
        lab,
    )
}

pub(crate) fn verify_lab_workspace(
    expected_remote_component_path: &str,
    materialized_workspace_path: &Path,
    snapshot: SourceSnapshot,
    lab: serde_json::Value,
) -> std::result::Result<VerifiedLabWorkspaceProvenance, String> {
    let recorded_remote_path = snapshot
        .remote_path
        .as_deref()
        .ok_or("is missing remote path")?;
    let source_revision = snapshot
        .git_sha
        .as_deref()
        .ok_or("is missing source revision")?;
    let workspace_identity = snapshot
        .workspace_snapshot_identity
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .ok_or("is missing workspace identity")?;
    let runner_id = lab
        .get("runner_id")
        .and_then(|value| value.as_str())
        .ok_or("is missing runner identity")?;
    let lab_remote_path = lab
        .get("remote_workspace")
        .and_then(|value| value.as_str())
        .ok_or("is missing remote workspace")?;
    let materialization_mode = lab
        .get("sync_mode")
        .and_then(|value| value.as_str())
        .ok_or("is missing materialization mode")?;
    let git_mode = GitMaterializationMode::from_label(materialization_mode);
    let lab_snapshot = lab
        .get("source_snapshot")
        .ok_or("is missing source snapshot evidence")?;

    if snapshot.sync_mode != LAB_SOURCE_SNAPSHOT_SYNC_MODE {
        return Err(format!(
            "has untrusted source mode `{}`",
            snapshot.sync_mode
        ));
    }
    if git_mode.is_none()
        && !matches!(
            materialization_mode,
            "snapshot" | "filesystem_snapshot" | "snapshot-git"
        )
    {
        return Err(format!(
            "has untrusted workspace materialization mode `{materialization_mode}`"
        ));
    }
    // The legacy cache label supplies Git objects independently of snapshot exclusions.
    if git_mode.is_some()
        && git_mode != Some(GitMaterializationMode::RunnerObjectCache)
        && snapshot
            .sync_excludes
            .iter()
            .any(|exclude| exclude == ".git" || exclude == ".git/")
    {
        return Err("claims git materialization while excluding .git metadata".to_string());
    }
    // A child process can re-observe the task checkout after a provider begins
    // writing it. Lab dispatch evidence remains the immutable source authority.
    let dispatch_snapshot = serde_json::from_value::<SourceSnapshot>(lab_snapshot.clone())
        .map_err(|_| "has invalid source snapshot evidence".to_string())?;
    if !source_snapshot_matches_dispatch_evidence(&snapshot, lab_snapshot) {
        return Err("source snapshot does not match Lab dispatch evidence".to_string());
    }
    if dispatch_snapshot.dirty
        && lab
            .pointer("/workspace_cleanliness/allow_dirty_lab_workspace")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
    {
        return Err(dirty_source_checkout_error(
            &dispatch_snapshot,
            materialized_workspace_path,
        ));
    }
    let snapshot = dispatch_snapshot;
    if !is_git_revision(source_revision) {
        return Err("has an invalid source revision".to_string());
    }
    if snapshot.runner_id.trim().is_empty() || snapshot.runner_id != runner_id {
        return Err("runner identity does not match the Lab dispatch".to_string());
    }
    if !paths_equal(
        expected_remote_component_path,
        &materialized_workspace_path.to_string_lossy(),
    ) || !paths_equal(
        recorded_remote_path,
        &materialized_workspace_path.to_string_lossy(),
    ) || !paths_equal(
        lab_remote_path,
        &materialized_workspace_path.to_string_lossy(),
    ) {
        return Err("remote workspace does not match materialized path".to_string());
    }
    if lab.get("status").and_then(|value| value.as_str()) != Some("offloaded") {
        return Err("dispatch status is not `offloaded`".to_string());
    }
    let verification = lab.get("workspace_verification");
    let (expected_content_hash, verification_identity, content_hash_algorithm, permission_policy) =
        match verification {
            Some(verification) => {
                let schema = verification.get("schema").and_then(|value| value.as_str());
                let (content_hash_algorithm, permission_policy) = match schema {
                    Some("homeboy/lab-workspace-verification/v2") => {
                        let policy = verification
                            .get("permission_policy")
                            .and_then(|value| value.as_str())
                            .ok_or("is missing v2 workspace content permission policy")?;
                        let algorithm = workspace_content_hash_algorithm(policy).ok_or_else(|| {
                        format!("has an unsupported v2 workspace content permission policy `{policy}` on this platform")
                    })?;
                        if verification
                            .get("content_hash_algorithm")
                            .and_then(|value| value.as_str())
                            != Some(algorithm.as_str())
                        {
                            return Err("v2 workspace content hash algorithm does not bind its permission policy".to_string());
                        }
                        (algorithm, policy)
                    }
                    Some(schema) => {
                        return Err(format!(
                            "has an unsupported workspace verification schema `{schema}`"
                        ))
                    }
                    None => return Err("is missing workspace verification schema".to_string()),
                };
                let identity = verification
                    .get("identity")
                    .and_then(|value| value.as_str())
                    .ok_or("is missing workspace verification identity")?;
                let content_hash = verification
                    .get("content_hash")
                    .and_then(|value| value.as_str())
                    .ok_or("is missing workspace verification content hash")?;
                let excludes = verification
                    .get("sync_excludes")
                    .ok_or("is missing workspace verification sync excludes")?;
                if excludes != &serde_json::json!(snapshot.sync_excludes) {
                    return Err("sync excludes do not match workspace verification".to_string());
                }
                if verification.get("source_snapshot") != Some(lab_snapshot) {
                    return Err("source snapshot does not match workspace verification".to_string());
                }
                let primary_workspace = verification
                    .get("primary_workspace")
                    .ok_or("is missing workspace verification primary workspace")?;
                if primary_workspace
                    .get("identity")
                    .and_then(|value| value.as_str())
                    != Some(identity)
                    || primary_workspace
                        .get("remote_path")
                        .and_then(|value| value.as_str())
                        != Some(recorded_remote_path)
                {
                    return Err(
                        "primary workspace does not match workspace verification".to_string()
                    );
                }
                (
                    content_hash,
                    identity,
                    content_hash_algorithm,
                    permission_policy,
                )
            }
            None => return Err("is missing workspace verification metadata".to_string()),
        };
    let content_manifest = verification
        .and_then(|verification| verification.get("content_manifest"))
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()
        .map_err(|error| format!("has invalid workspace content manifest: {error}"))?;
    if let Some(manifest) = &content_manifest {
        validate_content_manifest(manifest, permission_policy)?;
    }
    if workspace_identity != verification_identity {
        return Err("workspace identity does not match workspace verification".to_string());
    }
    let provenance = VerifiedLabWorkspaceProvenance {
        source_revision: source_revision.to_string(),
        source_dirty: snapshot.dirty,
        materialization_mode: if git_mode.is_some() {
            GitMaterializationMode::Git.as_str()
        } else {
            materialization_mode
        }
        .to_string(),
        runner_id: snapshot.runner_id,
        workspace_identity: workspace_identity.to_string(),
        snapshot_hash: snapshot.snapshot_hash,
        content_hash: expected_content_hash.to_string(),
        content_hash_algorithm,
        permission_policy: permission_policy.to_string(),
        content_manifest,
        sync_excludes: snapshot.sync_excludes,
        local_source_path: snapshot.local_path,
        remote_workspace_path: recorded_remote_path.to_string(),
        synthetic_checkout_commit: snapshot.synthetic_checkout_commit,
        synthetic_checkout_ref: snapshot.synthetic_checkout_ref,
        synthetic_checkout_tree: snapshot.synthetic_checkout_tree,
    };
    if provenance.materialization_mode != "git" {
        verify_snapshot_workspace_content(materialized_workspace_path, &provenance)?;
    }
    Ok(provenance)
}

/// Snapshot excludes plus every path the runner checkout itself reports as
/// gitignored (#15303).
///
/// The controller derives `sync_excludes` from ignored paths that exist on the
/// controller when the snapshot is taken (`git ls-files --others --ignored`),
/// so a snapshot never carries ignored files. Runner-side dependency hydration
/// (`composer install`, `npm ci`) then creates ignored paths such as
/// `node_modules/` or an ignored `composer.lock` that a fresh controller
/// worktree never had. Counting them made the harvest content hash diverge on
/// every cook for affected repositories. Ignored paths are by construction not
/// snapshot content, so excluding the runner's own ignored set restores the
/// equality without loosening tracked or untracked non-ignored drift.
///
/// Only applies when the workspace is its own Git root: a `snapshot`
/// materialization verified before its synthetic baseline exists has no
/// checkout, and a parent repository's ignore rules must never leak in.
fn runner_verification_excludes(workspace: &Path, sync_excludes: &[String]) -> Vec<String> {
    let mut excludes = sync_excludes.to_vec();
    if !workspace.join(".git").exists() {
        return excludes;
    }
    let toplevel = git_with_env(workspace, &["rev-parse", "--show-toplevel"], &[])
        .ok()
        .and_then(|toplevel| Path::new(&toplevel).canonicalize().ok());
    if toplevel.is_none() || toplevel != workspace.canonicalize().ok() {
        return excludes;
    }
    let Ok(ignored) = homeboy_core::git::run_git_bytes_with_env(
        workspace,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
        ],
        "inspect ignored workspace paths",
        &[],
    ) else {
        return excludes;
    };
    for entry in ignored
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let relative = String::from_utf8_lossy(entry);
        let relative = relative.trim_start_matches("./").trim_end_matches('/');
        if relative.is_empty() {
            continue;
        }
        for pattern in [format!("./{relative}"), format!("./{relative}/**")] {
            if !excludes.contains(&pattern) {
                excludes.push(pattern);
            }
        }
    }
    excludes
}

fn verify_snapshot_workspace_content(
    workspace: &Path,
    provenance: &VerifiedLabWorkspaceProvenance,
) -> std::result::Result<(), String> {
    let excludes = runner_verification_excludes(workspace, &provenance.sync_excludes);
    let actual_content_hash =
        workspace_content_hash_for_policy(workspace, &excludes, &provenance.permission_policy)
            .map_err(|error| format!("could not hash materialized workspace: {}", error.message))?;
    if actual_content_hash != provenance.content_hash {
        let diagnostic = match provenance.materialization_mode.as_str() {
            "snapshot-git" => format!(
                "homeboy runner exec --cwd {} {} -- git status --short",
                posix_quote_arg(&provenance.remote_workspace_path),
                posix_quote_arg(&provenance.runner_id),
            ),
            "snapshot" | "filesystem_snapshot" => format!(
                "homeboy runner workspace sync --mode snapshot --path {} {}",
                posix_quote_arg(
                    provenance
                        .local_source_path
                        .as_deref()
                        .unwrap_or("<unknown-source-path>")
                ),
                posix_quote_arg(&provenance.runner_id),
            ),
            _ => unreachable!("workspace verification mode was validated above"),
        };
        let entry_diagnostic = provenance
            .content_manifest
            .as_ref()
            .and_then(|expected| {
                workspace_content_manifest_for_policy(
                    workspace,
                    &excludes,
                    &provenance.permission_policy,
                )
                .ok()
                .map(|actual| content_manifest_difference(expected, &actual))
            })
            .unwrap_or_default();
        return Err(format!(
            "workspace content hash does not match the controller materialization using {} (expected {}, got {});{} operator diagnostic: `{diagnostic}`",
            provenance.content_hash_algorithm, provenance.content_hash, actual_content_hash, entry_diagnostic,
        ));
    }
    Ok(())
}

fn content_manifest_difference(
    expected: &WorkspaceContentManifest,
    actual: &WorkspaceContentManifest,
) -> String {
    let mut differing = Vec::with_capacity(CONTENT_MANIFEST_DIFFERENCE_LIMIT);
    for entry in &expected.entries {
        if differing.len() == CONTENT_MANIFEST_DIFFERENCE_LIMIT {
            break;
        }
        match actual
            .entries
            .iter()
            .find(|candidate| candidate.path == entry.path)
        {
            Some(candidate) if candidate == entry => {}
            Some(candidate) => differing.push(format!(
                "{} ({})",
                entry.path,
                content_manifest_entry_difference(entry, candidate)
            )),
            None => differing.push(format!("{} (missing)", entry.path)),
        }
    }
    for entry in &actual.entries {
        if differing.len() == CONTENT_MANIFEST_DIFFERENCE_LIMIT {
            break;
        }
        if !expected
            .entries
            .iter()
            .any(|candidate| candidate.path == entry.path)
        {
            differing.push(format!("{} (unexpected)", entry.path));
        }
    }
    format!(
        " entry diagnostics: {} differing logical entries in a bounded {}-entry difference sample (controller total {}, runner total {}): {};",
        differing.len(),
        CONTENT_MANIFEST_DIFFERENCE_LIMIT,
        expected.entry_count,
        actual.entry_count,
        if differing.is_empty() { "sample metadata matched; content differs outside bounded metadata".to_string() } else { differing.join(", ") },
    )
}

fn content_manifest_entry_difference(
    expected: &WorkspaceContentManifestEntry,
    actual: &WorkspaceContentManifestEntry,
) -> String {
    let mut differences = Vec::new();
    if expected.kind != actual.kind {
        differences.push("kind changed");
    }
    if expected.sha256 != actual.sha256 {
        differences.push("content digest changed");
    }
    if expected.bytes != actual.bytes {
        differences.push("byte count changed");
    }
    if expected.owner_executable != actual.owner_executable {
        differences.push("owner-executable capability changed");
    }
    if differences.is_empty() {
        differences.push("metadata changed");
    }
    differences.join(", ")
}

fn validate_content_manifest(
    manifest: &WorkspaceContentManifest,
    permission_policy: &str,
) -> std::result::Result<(), String> {
    if manifest.entry_count != manifest.entries.len() {
        return Err("has incomplete workspace content manifest".to_string());
    }
    for entry in &manifest.entries {
        if entry.path.is_empty()
            || entry.path.contains('\0')
            || !matches!(entry.kind.as_str(), "file" | "directory")
        {
            return Err("has invalid workspace content manifest entry".to_string());
        }
        if entry.kind == "directory" && entry.owner_executable.is_some() {
            return Err("has invalid directory workspace content manifest entry".to_string());
        }
        if entry.kind == "file"
            && (entry
                .sha256
                .as_deref()
                .filter(|hash| hash.starts_with("sha256:"))
                .is_none()
                || entry.bytes.is_none())
        {
            return Err("has incomplete file workspace content manifest entry".to_string());
        }
        if entry.kind == "file"
            && permission_policy
                == super::snapshot::WORKSPACE_CONTENT_PERMISSION_UNIX_OWNER_EXECUTABLE
            && entry.owner_executable.is_none()
        {
            return Err("has incomplete v3 workspace content manifest entry".to_string());
        }
    }
    Ok(())
}

/// Stage the synthetic snapshot baseline. Runner metadata lives outside the
/// workspace tree, so the baseline is exactly the workspace content and a bare
/// `git add --all` (which respects repository ignore rules) is sufficient.
fn stage_synthetic_baseline(workspace: &Path) -> std::result::Result<(), String> {
    git_with_env(workspace, &["add", "--all"], &[])?;
    Ok(())
}

fn git_with_env(
    cwd: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> std::result::Result<String, String> {
    let env = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect::<Vec<_>>();
    let output =
        homeboy_core::git::run_git_output_with_env(cwd, args, "read workspace provenance", &env)
            .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Find nested `.git` metadata under `workspace`, skipping any path the snapshot
/// contract excludes (e.g. `vendor`, `vendor/**`) or the runner Git checkout
/// ignores after dependency hydration.
///
/// A reused Lab workspace can retain previously materialized excluded content
/// (Composer `vendor/` with its own nested `.git`) even though the current
/// snapshot excludes it. Traversing into those excluded directories treated the
/// stale nested `.git` as current snapshot content and failed committed-change
/// harvest closed (#9395). The synthetic baseline never stages excluded paths,
/// so nested Git metadata under them is irrelevant to baseline integrity — only
/// nested `.git` under *non-excluded* source paths is a real violation.
fn nested_git_metadata(
    workspace: &Path,
    excludes: &[String],
) -> std::result::Result<Option<PathBuf>, String> {
    // Content excludes drive the descent-skip decision, but the ubiquitous
    // `.git`/`.git/**` patterns must NOT: those exist to exempt the workspace's
    // own top-level `.git` from content hashing, and matching them by basename
    // would skip the very nested-`.git` detection this function performs (so a
    // nested `.git` under a non-excluded source path would be missed, #9395
    // criterion 4). Detect `.git` unconditionally; only skip descending into a
    // directory the snapshot excludes as *content* (e.g. `vendor`, `vendor/**`).
    let verification_excludes = runner_verification_excludes(workspace, excludes);
    let content_excludes: Vec<String> = verification_excludes
        .iter()
        .filter(|pattern| {
            let normalized = pattern
                .trim_start_matches("./")
                .trim_end_matches("/**")
                .trim_end_matches('/');
            normalized != ".git"
        })
        .cloned()
        .collect();
    fn visit(
        root: &Path,
        path: &Path,
        content_excludes: &[String],
    ) -> std::result::Result<Option<PathBuf>, String> {
        for entry in std::fs::read_dir(path)
            .map_err(|error| format!("could not inspect snapshot workspace: {error}"))?
        {
            let entry =
                entry.map_err(|error| format!("could not inspect snapshot entry: {error}"))?;
            let path = entry.path();
            if path.file_name().is_some_and(|name| name == ".git") && path != root.join(".git") {
                return Ok(Some(path));
            }
            if entry
                .file_type()
                .map_err(|error| format!("could not inspect snapshot entry type: {error}"))?
                .is_dir()
            {
                // A directory the snapshot contract excludes as content is not
                // part of the baseline, so nested Git metadata beneath it is
                // irrelevant — never descend into it.
                if super::snapshot::is_excluded(root, &path, content_excludes, &[]) {
                    continue;
                }
                if let Some(found) = visit(root, &path, content_excludes)? {
                    return Ok(Some(found));
                }
            }
        }
        Ok(None)
    }
    visit(workspace, workspace, &content_excludes)
}

/// Runner process preparation may enrich a staged snapshot with the original
/// prepared-workspace identity and its update lineage. Those runner-local
/// fields are not part of the controller's dispatched snapshot bytes. A child
/// may also re-observe mutable cleanliness/hash/timestamp fields after provider
/// execution; all path, revision, and materialization identity remains exact.
fn source_snapshot_matches_dispatch_evidence(
    snapshot: &SourceSnapshot,
    dispatch_evidence: &serde_json::Value,
) -> bool {
    let Ok(mut dispatched_snapshot) =
        serde_json::from_value::<SourceSnapshot>(dispatch_evidence.clone())
    else {
        return false;
    };
    if dispatched_snapshot == *snapshot {
        return true;
    }
    if dispatched_snapshot
        .prepared_workspace_original_snapshot_identity
        .is_some()
        || !dispatched_snapshot
            .prepared_workspace_update_lineage
            .is_empty()
    {
        return false;
    }
    dispatched_snapshot.prepared_workspace_original_snapshot_identity = snapshot
        .prepared_workspace_original_snapshot_identity
        .clone();
    dispatched_snapshot.prepared_workspace_update_lineage =
        snapshot.prepared_workspace_update_lineage.clone();
    // A child runner can only re-observe these mutable fields after dispatch.
    // The dispatch copy remains the authority used for source-state policy.
    dispatched_snapshot.dirty = snapshot.dirty;
    dispatched_snapshot.snapshot_hash = snapshot.snapshot_hash.clone();
    dispatched_snapshot.synced_at = snapshot.synced_at.clone();
    dispatched_snapshot == *snapshot
}

fn dirty_source_checkout_error(snapshot: &SourceSnapshot, workspace: &Path) -> String {
    let paths = git_status_ignoring_snapshot_excludes_raw(workspace, &snapshot.sync_excludes)
        .ok()
        .filter(|status| !status.is_empty())
        .map(|status| status.lines().take(20).collect::<Vec<_>>().join(", "))
        .unwrap_or_else(|| "unavailable".to_string());
    format!(
        "records a dirty source checkout at dispatch (source workspace `{}`; materialized workspace `{}`; changed paths: {paths})",
        snapshot.local_path.as_deref().unwrap_or("<unknown-source-path>"),
        workspace.display(),
    )
}

fn git_status_ignoring_snapshot_excludes_raw(
    workspace: &Path,
    excludes: &[String],
) -> std::result::Result<String, String> {
    let mut args = vec![
        "status".to_string(),
        "--porcelain=v1".to_string(),
        "--untracked-files=all".to_string(),
        "--".to_string(),
        ".".to_string(),
    ];
    args.extend(homeboy_core::source_snapshot::git_exclude_pathspecs(
        excludes,
    ));
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    git_with_env(workspace, &args, &[])
}

fn paths_equal(left: &str, right: &str) -> bool {
    matches!((Path::new(left).canonicalize(), Path::new(right).canonicalize()), (Ok(left), Ok(right)) if left == right)
}

fn is_git_revision(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::super::snapshot::{
        WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY, WORKSPACE_CONTENT_PERMISSION_PORTABLE,
    };
    use super::*;
    use homeboy_agents::agent_task::{
        AgentTaskExecutor, AgentTaskLimits, AgentTaskOutcome, AgentTaskOutcomeStatus,
        AgentTaskPolicy, AgentTaskRequest, AgentTaskWorkspace, AGENT_TASK_REQUEST_SCHEMA,
    };
    use homeboy_agents::agent_task_scheduler::{
        AgentTaskExecutionContext, AgentTaskExecutorAdapter, AgentTaskPlan, AgentTaskScheduler,
        HarvestExecutionContext,
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    fn snapshot(path: &Path) -> SourceSnapshot {
        SourceSnapshot {
            runner_id: "lab".to_string(),
            local_path: Some("/controller/source".to_string()),
            remote_path: Some(path.display().to_string()),
            workspace_root: None,
            git_branch: Some("main".to_string()),
            git_sha: Some("a".repeat(40)),
            dirty: false,
            sync_mode: LAB_SOURCE_SNAPSHOT_SYNC_MODE.to_string(),
            workspace_snapshot_identity: Some("snapshot:verified-content".to_string()),
            prepared_workspace_original_snapshot_identity: None,
            prepared_workspace_update_lineage: Vec::new(),
            synthetic_checkout_commit: None,
            synthetic_checkout_ref: None,
            synthetic_checkout_tree: None,
            snapshot_hash: "sha256:verified-source".to_string(),
            synced_at: "2026-01-01T00:00:00Z".to_string(),
            sync_excludes: vec![".git".to_string(), ".git/**".to_string()],
            repository_integrity_evidence: None,
        }
    }

    fn lab(path: &Path, snapshot: &SourceSnapshot) -> serde_json::Value {
        let content_hash = workspace_content_hash_for_policy(
            path,
            &snapshot.sync_excludes,
            WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY,
        )
        .expect("snapshot content hash");
        serde_json::json!({
            "runner_id": "lab",
            "remote_workspace": path.display().to_string(),
            "sync_mode": "snapshot",
            "status": "offloaded",
            "source_snapshot": snapshot,
            "workspace_verification": {
                "schema": "homeboy/lab-workspace-verification/v2",
                "permission_policy": WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY,
                "content_hash_algorithm": workspace_content_hash_algorithm(WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY)
                    .expect("default content hash algorithm"),
                "identity": "snapshot:verified-content",
                "content_hash": content_hash,
                "sync_excludes": snapshot.sync_excludes,
                "source_snapshot": snapshot,
                "primary_workspace": {
                    "identity": "snapshot:verified-content",
                    "remote_path": path.display().to_string(),
                }
            }
        })
    }

    fn git_workspace() -> tempfile::TempDir {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["init", "--quiet"])
            .expect("initialize repository");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["add", "--all"])
            .expect("stage source");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=test@homeboy.invalid",
                "commit",
                "--quiet",
                "-m",
                "baseline",
            ])
            .expect("commit source");
        workspace
    }

    fn git_snapshot(path: &Path) -> SourceSnapshot {
        let mut snapshot = snapshot(path);
        snapshot.git_sha = Some(
            homeboy_test_support::git::GitFixture::new(path)
                .optional_output(&["rev-parse", "HEAD"])
                .expect("source revision"),
        );
        snapshot.sync_excludes = Vec::new();
        snapshot
    }

    #[test]
    fn dispatch_snapshot_match_allows_only_runner_prepared_workspace_enrichment() {
        let workspace = tempfile::tempdir().expect("workspace");
        let dispatched = snapshot(workspace.path());
        let evidence = serde_json::to_value(&dispatched).expect("dispatch evidence");
        let mut runtime = dispatched.clone();
        runtime.prepared_workspace_original_snapshot_identity =
            Some("snapshot:prepared-parent".to_string());
        runtime.prepared_workspace_update_lineage = vec!["snapshot:prepared-update".to_string()];

        assert!(source_snapshot_matches_dispatch_evidence(
            &runtime, &evidence
        ));

        let mut untrusted_evidence = dispatched;
        untrusted_evidence.prepared_workspace_original_snapshot_identity =
            Some("snapshot:untrusted-parent".to_string());
        assert!(
            !source_snapshot_matches_dispatch_evidence(
                &runtime,
                &serde_json::to_value(untrusted_evidence).expect("untrusted dispatch evidence")
            ),
            "caller-supplied prepared-workspace identity must not be normalized away"
        );

        runtime.local_path = Some("/runner/remapped-workspace".to_string());
        assert!(
            !source_snapshot_matches_dispatch_evidence(&runtime, &evidence),
            "a runner-local prepared-workspace enrichment must not authorize a remapped source path"
        );
    }

    fn git_lab(path: &Path, snapshot: &SourceSnapshot) -> serde_json::Value {
        let mut lab = lab(path, snapshot);
        lab["sync_mode"] = serde_json::json!("git");
        lab["workspace_verification"]["content_hash"] = serde_json::json!("controller-byte-hash");
        lab
    }

    fn materialized_snapshot_workspace() -> (tempfile::TempDir, VerifiedLabWorkspaceProvenance) {
        materialized_snapshot_workspace_for_mode("snapshot", &[".git", ".git/**"])
            .expect("verified snapshot provenance")
    }

    fn materialized_snapshot_workspace_for_mode(
        mode: &str,
        sync_excludes: &[&str],
    ) -> Result<(tempfile::TempDir, VerifiedLabWorkspaceProvenance), String> {
        let is_git = GitMaterializationMode::from_label(mode).is_some();
        let (workspace, mut snapshot) = if is_git {
            let workspace = git_workspace();
            let snapshot = git_snapshot(workspace.path());
            (workspace, snapshot)
        } else {
            let workspace = tempfile::tempdir().expect("workspace");
            std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
            let snapshot = snapshot(workspace.path());
            (workspace, snapshot)
        };
        snapshot.sync_excludes = sync_excludes
            .iter()
            .map(|exclude| exclude.to_string())
            .collect();
        let mut lab = if is_git {
            git_lab(workspace.path(), &snapshot)
        } else {
            lab(workspace.path(), &snapshot)
        };
        lab["sync_mode"] = serde_json::json!(mode);
        let remote_path = workspace.path().display().to_string();
        let provenance = verify_lab_workspace(
            &remote_path,
            workspace.path(),
            snapshot.clone(),
            lab.clone(),
        )?;
        let baseline = materialize_verified_lab_snapshot_git_baseline(
            &remote_path,
            workspace.path(),
            snapshot,
            lab,
        );
        if is_git {
            assert_eq!(
                baseline.expect_err("existing Git checkout needs no synthetic baseline"),
                "does not require a synthetic Git baseline for git materialization",
            );
        } else {
            baseline.expect("synthetic baseline");
        }
        Ok((workspace, provenance))
    }

    fn materialized_production_snapshot_git_workspace(
    ) -> (tempfile::TempDir, VerifiedLabWorkspaceProvenance) {
        materialized_production_snapshot_git_workspace_from(git_workspace())
    }

    fn materialized_production_snapshot_git_workspace_from(
        source: tempfile::TempDir,
    ) -> (tempfile::TempDir, VerifiedLabWorkspaceProvenance) {
        let remote_root = tempfile::tempdir().expect("runner root");
        let remote = remote_root.path().join("workspace");
        let excludes = vec![".git".to_string(), ".git/**".to_string()];
        let identity = super::super::snapshot::snapshot_identity(source.path(), &excludes, &[])
            .expect("snapshot identity");
        let runner: crate::Runner = serde_json::from_value(serde_json::json!({
            "id": "lab", "kind": "local"
        }))
        .expect("local runner");
        let synthetic = super::super::snapshot::materialize_snapshot_git(
            &runner,
            source.path(),
            &remote.display().to_string(),
            &excludes,
            &identity,
        )
        .expect("production snapshot-git materialization");
        let mut snapshot = homeboy_core::source_snapshot::collect_local(
            "lab",
            source.path(),
            Some(&remote.display().to_string()),
            LAB_SOURCE_SNAPSHOT_SYNC_MODE,
        );
        snapshot.sync_excludes = excludes;
        snapshot.workspace_snapshot_identity = Some(identity);
        snapshot.synthetic_checkout_commit = Some(synthetic.synthetic_commit);
        snapshot.synthetic_checkout_ref = Some(synthetic.synthetic_ref);
        snapshot.synthetic_checkout_tree = Some(synthetic.synthetic_tree);
        let mut lab = lab(&remote, &snapshot);
        lab["sync_mode"] = serde_json::json!("snapshot-git");
        lab["workspace_verification"]["identity"] =
            serde_json::json!(snapshot.workspace_snapshot_identity);
        lab["workspace_verification"]["primary_workspace"]["identity"] =
            serde_json::json!(snapshot.workspace_snapshot_identity);
        let provenance =
            verify_lab_workspace(&remote.display().to_string(), &remote, snapshot, lab)
                .expect("verified production snapshot-git provenance");
        (remote_root, provenance)
    }

    #[test]
    fn git_materialization_accepts_checkout_normalization_hash_difference() {
        for (mode, sync_excludes, expected_error) in [
            ("git", [].as_slice(), None),
            ("runner_object_cache", [".git"].as_slice(), None),
            (
                "git",
                [".git"].as_slice(),
                Some("claims git materialization while excluding .git metadata"),
            ),
            (
                "controller_bundle",
                [".git"].as_slice(),
                Some("claims git materialization while excluding .git metadata"),
            ),
            (
                "runner_origin_fetch",
                [".git/"].as_slice(),
                Some("claims git materialization while excluding .git metadata"),
            ),
        ] {
            let result = materialized_snapshot_workspace_for_mode(mode, sync_excludes);
            if let Some(error) = expected_error {
                assert_eq!(result.expect_err("Git bundle must include .git"), error);
                continue;
            }
            let (workspace, provenance) = result
                .unwrap_or_else(|error| panic!("{mode} provenance verification failed: {error}"));
            assert_eq!(provenance.materialization_mode, "git", "{mode}");
            verify_lab_workspace_git_root(workspace.path(), &provenance)
                .expect("clean checkout at expected revision");
        }
    }

    #[test]
    fn git_materialization_rejects_wrong_head_root_identity_and_dirty_workspace() {
        let workspace = git_workspace();
        let snapshot = git_snapshot(workspace.path());
        let lab = git_lab(workspace.path(), &snapshot);
        let provenance = verify_lab_workspace(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot.clone(),
            lab.clone(),
        )
        .expect("initial Git provenance");

        std::fs::write(workspace.path().join("file.txt"), "changed\n").expect("change source");
        assert!(verify_lab_workspace_git_root(workspace.path(), &provenance)
            .expect_err("dirty Git workspace must fail closed")
            .contains("not clean"));
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["checkout", "--", "file.txt"])
            .expect("restore source");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=test@homeboy.invalid",
                "commit",
                "--allow-empty",
                "--quiet",
                "-m",
                "wrong head",
            ])
            .expect("advance head");
        assert!(verify_lab_workspace_git_root(workspace.path(), &provenance)
            .expect_err("wrong Git HEAD must fail closed")
            .contains("HEAD does not match"));

        let nested_root = workspace.path().join("nested");
        std::fs::create_dir(&nested_root).expect("nested path");
        assert!(verify_lab_workspace_git_root(&nested_root, &provenance)
            .expect_err("wrong managed root must fail closed")
            .contains("top-level does not exactly match"));

        let mut wrong_identity = lab;
        wrong_identity["workspace_verification"]["identity"] = serde_json::json!("other");
        wrong_identity["workspace_verification"]["primary_workspace"]["identity"] =
            serde_json::json!("other");
        assert!(verify_lab_workspace(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot,
            wrong_identity,
        )
        .expect_err("wrong declared identity must fail closed")
        .contains("workspace identity"));
    }

    #[test]
    fn exact_snapshot_git_checkout_preserves_verified_dirty_overlay() {
        let workspace = git_workspace();
        std::fs::write(workspace.path().join("file.txt"), "overlay\n").expect("overlay");
        let mut snapshot = git_snapshot(workspace.path());
        snapshot.dirty = true;
        let mut lab = lab(workspace.path(), &snapshot);
        lab["sync_mode"] = serde_json::json!("snapshot-git");
        lab["workspace_cleanliness"] = serde_json::json!({
            "allow_dirty_lab_workspace": true,
        });

        let provenance = verify_lab_workspace(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot,
            lab,
        )
        .expect("verified dirty snapshot-git provenance");
        verify_lab_workspace_git_root(workspace.path(), &provenance)
            .expect("exact checkout and verified overlay are accepted");
    }

    #[test]
    fn clean_dispatch_snapshot_remains_authoritative_after_task_workspace_observation() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
        let dispatched = snapshot(workspace.path());
        let lab = lab(workspace.path(), &dispatched);
        let mut observed = dispatched.clone();
        observed.dirty = true;
        observed.snapshot_hash = "sha256:provider-authored-task-change".to_string();
        observed.synced_at = "2026-01-01T00:01:00Z".to_string();

        let provenance = verify_lab_workspace(
            &workspace.path().display().to_string(),
            workspace.path(),
            observed,
            lab,
        )
        .expect("a clean pre-dispatch source remains eligible for harvest");

        assert!(!provenance.source_dirty);
    }

    #[test]
    fn dirty_dispatch_snapshot_reports_workspace_and_changed_paths() {
        let workspace = git_workspace();
        std::fs::write(workspace.path().join("file.txt"), "pre-existing change\n")
            .expect("dirty source");
        let mut snapshot = git_snapshot(workspace.path());
        snapshot.dirty = true;
        let error = verify_lab_workspace(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot.clone(),
            git_lab(workspace.path(), &snapshot),
        )
        .expect_err("a dirty dispatch snapshot must fail closed");

        assert!(error.contains("source workspace"));
        assert!(error.contains(&workspace.path().display().to_string()));
        assert!(error.contains("file.txt"));
    }

    #[test]
    fn snapshot_materializations_reject_content_hash_mismatch() {
        for mode in ["snapshot", "filesystem_snapshot", "snapshot-git"] {
            let workspace = tempfile::tempdir().expect("workspace");
            std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
            let snapshot = snapshot(workspace.path());
            let mut lab = lab(workspace.path(), &snapshot);
            lab["sync_mode"] = serde_json::json!(mode);
            lab["workspace_verification"]["content_hash"] = serde_json::json!("wrong-hash");

            assert!(verify_lab_workspace(
                &workspace.path().display().to_string(),
                workspace.path(),
                snapshot,
                lab,
            )
            .expect_err("snapshot hash mismatch must fail closed")
            .contains("content hash"));
        }
    }

    #[test]
    fn content_hash_mismatch_reports_bounded_logical_entry_diagnostics() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("file-00.txt"), "controller secret\n")
            .expect("source file");
        for index in 1..20 {
            std::fs::write(
                workspace.path().join(format!("file-{index:02}.txt")),
                "baseline\n",
            )
            .expect("source file");
        }
        let snapshot = snapshot(workspace.path());
        let content_hash =
            super::super::workspace_content_hash(workspace.path(), &snapshot.sync_excludes)
                .expect("content hash");
        let content_manifest = workspace_content_manifest_for_policy(
            workspace.path(),
            &snapshot.sync_excludes,
            WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY,
        )
        .expect("content manifest");
        let mut v2 = lab(workspace.path(), &snapshot);
        v2["workspace_verification"]["schema"] =
            serde_json::json!("homeboy/lab-workspace-verification/v2");
        v2["workspace_verification"]["permission_policy"] =
            serde_json::json!(WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY);
        v2["workspace_verification"]["content_hash_algorithm"] = serde_json::json!(
            workspace_content_hash_algorithm(WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY)
                .expect("content hash algorithm")
        );
        v2["workspace_verification"]["content_hash"] = serde_json::json!(content_hash);
        v2["workspace_verification"]["content_manifest"] =
            serde_json::to_value(content_manifest).expect("manifest JSON");

        std::fs::write(workspace.path().join("file-00.txt"), "runner mutation\n")
            .expect("mutate materialization");
        let error = verify_lab_workspace(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot,
            v2,
        )
        .expect_err("changed materialization must fail");

        assert!(error.contains("entry diagnostics: 1 differing logical entries"));
        assert!(error.contains("content digest changed"));
        assert!(error.contains("bounded 8-entry difference sample"));
        assert!(!error.contains("controller secret"));
        assert!(!error.contains("runner mutation"));
    }

    #[test]
    fn verified_snapshot_baseline_supports_committed_and_uncommitted_candidate_harvesting() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
        let snapshot = snapshot(workspace.path());
        let baseline = materialize_verified_lab_snapshot_git_baseline(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot.clone(),
            lab(workspace.path(), &snapshot),
        )
        .expect("verified snapshot baseline");

        assert_eq!(
            homeboy_test_support::git::output(workspace.path(), &["rev-parse", "HEAD"]),
            baseline
        );
        let message =
            homeboy_test_support::git::output(workspace.path(), &["log", "-1", "--format=%B"]);
        assert!(message.contains("source-revision: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(message.contains("workspace-identity: snapshot:verified-content"));
        assert!(message.contains("snapshot-hash: sha256:verified-source"));
        std::fs::write(workspace.path().join("file.txt"), "candidate\n").expect("candidate");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["add", "--all"])
            .expect("stage candidate");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=test@homeboy.invalid",
                "commit",
                "-m",
                "provider candidate",
            ])
            .expect("commit candidate");
        let committed_patch = homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["diff", "--binary", &baseline, "HEAD"])
            .expect("committed candidate patch");
        assert!(committed_patch.contains("-baseline"));
        assert!(committed_patch.contains("+candidate"));

        std::fs::write(workspace.path().join("file.txt"), "uncommitted candidate\n")
            .expect("uncommitted candidate");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["add", "--all"])
            .expect("stage uncommitted candidate");
        let uncommitted_patch = homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["diff", "--cached", "--binary", "HEAD"])
            .expect("candidate patch");
        assert!(uncommitted_patch.contains("-candidate"));
        assert!(uncommitted_patch.contains("+uncommitted candidate"));
    }

    #[test]
    fn synthetic_baseline_captures_only_provider_delta_for_clean_and_dirty_snapshots() {
        for dirty in [false, true] {
            let workspace = tempfile::tempdir().expect("runner workspace");
            let authoritative = tempfile::tempdir().expect("authoritative workspace");
            let source_contents = if dirty {
                "source dirty\n"
            } else {
                "baseline\n"
            };
            std::fs::write(workspace.path().join("file.txt"), source_contents)
                .expect("snapshot source");
            let mut snapshot = snapshot(workspace.path());
            snapshot.dirty = dirty;
            let mut lab = lab(workspace.path(), &snapshot);
            lab["workspace_cleanliness"] = serde_json::json!({
                "allow_dirty_lab_workspace": dirty,
            });
            let baseline = materialize_verified_lab_snapshot_git_baseline(
                &workspace.path().display().to_string(),
                workspace.path(),
                snapshot.clone(),
                lab,
            )
            .expect("synthetic baseline");

            assert!(
                !homeboy_test_support::git::GitFixture::new(workspace.path())
                    .optional_output(&["ls-tree", "-r", "--name-only", "HEAD"])
                    .expect("list baseline tree")
                    .contains(".homeboy"),
                "runner metadata is never part of the synthetic baseline"
            );
            std::fs::write(
                workspace.path().join("provider-edit.txt"),
                "provider edit\n",
            )
            .expect("provider edit");
            homeboy_test_support::git::GitFixture::new(workspace.path())
                .optional_output(&["add", "--all", "--", "."])
                .expect("stage provider delta");
            let patch = homeboy_test_support::git::GitFixture::new(workspace.path())
                .optional_output(&[
                    "diff",
                    "--cached",
                    "--binary",
                    "--full-index",
                    &baseline,
                    "--",
                    ".",
                ])
                .expect("provider delta");
            assert!(patch.contains("provider-edit.txt"));
            assert!(!patch.contains("runner-workspace.json"));
            assert!(!patch.contains("source dirty"));

            std::fs::write(authoritative.path().join("file.txt"), "baseline\n")
                .expect("authoritative baseline");
            homeboy_test_support::git::GitFixture::new(authoritative.path())
                .optional_output(&["init", "--quiet", "-b", "main"])
                .expect("initialize authoritative source");
            homeboy_test_support::git::GitFixture::new(authoritative.path())
                .optional_output(&["add", "file.txt"])
                .expect("stage authoritative baseline");
            homeboy_test_support::git::GitFixture::new(authoritative.path())
                .optional_output(&[
                    "-c",
                    "user.name=Homeboy Test",
                    "-c",
                    "user.email=test@homeboy.invalid",
                    "commit",
                    "--quiet",
                    "-m",
                    "baseline",
                ])
                .expect("commit authoritative baseline");
            std::fs::write(authoritative.path().join("file.txt"), source_contents)
                .expect("authoritative source state");
            let patch_path = authoritative.path().join("provider.patch");
            std::fs::write(&patch_path, format!("{patch}\n")).expect("candidate patch");
            homeboy_test_support::git::GitFixture::new(authoritative.path())
                .optional_output(&[
                    "apply",
                    "--whitespace=nowarn",
                    patch_path.to_str().expect("patch path"),
                ])
                .expect("apply provider delta");
            assert_eq!(
                std::fs::read_to_string(authoritative.path().join("provider-edit.txt"))
                    .expect("applied provider edit"),
                "provider edit\n"
            );
        }
    }

    #[derive(Clone)]
    struct FilesystemSnapshotProvider {
        change_workspace: bool,
        dispatched: Arc<AtomicBool>,
    }

    impl AgentTaskExecutorAdapter for FilesystemSnapshotProvider {
        fn execute(
            &self,
            request: AgentTaskRequest,
            _context: AgentTaskExecutionContext,
        ) -> AgentTaskOutcome {
            let workspace = PathBuf::from(request.workspace.root.expect("attempt workspace"));
            assert!(
                workspace.join(".git").exists(),
                "provider receives an isolated Git-backed baseline"
            );
            if self.change_workspace {
                std::fs::write(workspace.join("provider-change.txt"), "candidate\n")
                    .expect("write provider candidate");
            }
            self.dispatched.store(true, Ordering::SeqCst);
            AgentTaskOutcome {
                task_id: request.task_id,
                status: AgentTaskOutcomeStatus::Succeeded,
                summary: Some("provider completed".to_string()),
                ..Default::default()
            }
        }
    }

    fn filesystem_snapshot_request(workspace: &Path) -> AgentTaskRequest {
        AgentTaskRequest {
            schema: AGENT_TASK_REQUEST_SCHEMA.to_string(),
            task_id: "filesystem-snapshot-task".to_string(),
            group_key: None,
            parent_plan_id: None,
            executor: AgentTaskExecutor {
                backend: "fake".to_string(),
                selector: None,
                runtime_selection: None,
                required_capabilities: Vec::new(),
                secret_env: Vec::new(),
                model: None,
                config: serde_json::Value::Null,
            },
            instructions: "write a candidate".to_string(),
            inputs: serde_json::Value::Null,
            source_refs: Vec::new(),
            workspace: AgentTaskWorkspace {
                root: Some(workspace.display().to_string()),
                ..Default::default()
            },
            component_contracts: Vec::new(),
            policy: AgentTaskPolicy::default(),
            limits: AgentTaskLimits::default(),
            expected_artifacts: Vec::new(),
            artifact_declarations: Vec::new(),
            output_declarations: Vec::new(),
            runtime_tools: Vec::new(),
            metadata: serde_json::Value::Null,
            provider_readiness_routing: None,
            cook_baseline: None,
        }
    }
    /// #18243: a Lab gate-feedback retry runs in the synced Cook-derived
    /// checkout. That checkout's HEAD is the controller's baseline commit, so
    /// the recorded candidate commit never reaches the runner. Admission must
    /// use the baseline evidence the handoff projects to the runner child.
    #[test]
    fn lab_gate_feedback_retry_admits_the_synced_derived_baseline() {
        if crate::test_support::isolated_process() {
            return;
        }
        let _home = homeboy_core::test_support::HomeGuard::new();
        crate::register_lab_workspace_provenance_provider();
        let workspace = git_workspace();
        let base = homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["rev-parse", "HEAD"])
            .expect("base");
        std::fs::write(workspace.path().join("candidate.txt"), "candidate\n").expect("candidate");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["add", "--all"])
            .expect("stage baseline");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&[
                "-c",
                "user.name=Homeboy",
                "-c",
                "user.email=homeboy@localhost",
                "commit",
                "--quiet",
                "-m",
                "homeboy: current Cook baseline",
            ])
            .expect("commit baseline");
        let baseline = homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["rev-parse", "HEAD"])
            .expect("baseline");
        let tree = homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["rev-parse", "HEAD^{tree}"])
            .expect("tree");
        let snapshot = git_snapshot(workspace.path());
        let mut lab = git_lab(workspace.path(), &snapshot);
        let mut request = filesystem_snapshot_request(workspace.path());
        request.metadata =
            serde_json::json!({"cook_loop": {"kind": "deterministic-gate-feedback"}});
        // The controller-side candidate commit, absent from the runner.
        request.inputs = serde_json::json!({"cook_loop": {"candidate_commit": {
            "base_sha": base, "candidate_sha": "c".repeat(40), "tree_sha": tree,
        }}});
        crate::lab::offload::attach_verified_cook_baseline(
            &mut lab,
            Some(&serde_json::json!({
                "source_run_id": "cook-run",
                "source_task_id": "cook-task",
                "bound_task_id": request.task_id,
                "baseline_commit": baseline,
                "baseline_tree": tree,
                "preexisting_candidate": false,
            })),
        );
        // The runner child receives the subprocess projection, not the dossier.
        let lab = homeboy_core::observation::resolve_json_value(
            &crate::lab_env::build_lab_offload_env(&lab)[LAB_OFFLOAD_METADATA_ENV],
        )
        .expect("projected Lab offload metadata");

        let dispatched = Arc::new(AtomicBool::new(false));
        let aggregate = AgentTaskScheduler::new(Arc::new(FilesystemSnapshotProvider {
            change_workspace: true,
            dispatched: Arc::clone(&dispatched),
        }))
        .with_harvest_context(
            HarvestExecutionContext::from_lab_transport(snapshot, lab).expect("Lab transport"),
        )
        .run(AgentTaskPlan::new("lab-gate-feedback", vec![request]));

        assert!(dispatched.load(Ordering::SeqCst), "{aggregate:#?}");
        let candidate = aggregate.outcomes[0].candidate.as_ref().expect("candidate");
        assert_eq!(
            homeboy_test_support::git::GitFixture::new(workspace.path())
                .optional_output(&["diff", "--name-only", &base, &candidate.candidate_sha])
                .expect("candidate diff"),
            "candidate.txt\nprovider-change.txt"
        );
    }

    #[test]
    fn gate_feedback_public_dispatch_resolves_controller_only_candidate_on_runner() {
        if crate::test_support::isolated_process() {
            return;
        }
        let _home = homeboy_core::test_support::HomeGuard::new();
        crate::register_lab_workspace_provenance_provider();
        let controller = git_workspace();
        let base = homeboy_test_support::git::output(controller.path(), &["rev-parse", "HEAD"]);
        std::fs::write(controller.path().join("candidate.txt"), "candidate\n").unwrap();
        homeboy_test_support::git::output(controller.path(), &["add", "."]);
        homeboy_test_support::git::output(
            controller.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@localhost",
                "commit",
                "-m",
                "candidate",
            ],
        );
        let sha = homeboy_test_support::git::output(controller.path(), &["rev-parse", "HEAD"]);
        let tree =
            homeboy_test_support::git::output(controller.path(), &["rev-parse", "HEAD^{tree}"]);
        homeboy_test_support::git::output(
            controller.path(),
            &["update-ref", "refs/homeboy/candidates/retry", &sha],
        );
        homeboy_test_support::git::output(controller.path(), &["reset", "--hard", &base]);
        let runner_root = tempfile::tempdir().unwrap();
        crate::create(&serde_json::json!({"id":"candidate-runner", "kind":"local", "workspace_root":runner_root.path()}).to_string(), false).unwrap();
        homeboy_test_support::git::output(
            controller.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://invalid.example/controller-only.git",
            ],
        );
        let mut task = filesystem_snapshot_request(controller.path());
        task.metadata = serde_json::json!({"cook_loop":{"kind":"deterministic-gate-feedback"}});
        task.inputs = serde_json::json!({"cook_loop":{
            "source_run_id":"retry", "candidate_commit":{
                "base_sha":base,"candidate_sha":sha,"tree_sha":tree
            }
        }});
        let mut plan = AgentTaskPlan::new("candidate-retry", vec![task]);
        let args = vec![
            "homeboy".into(),
            "agent-task".into(),
            "run-plan".into(),
            "--plan".into(),
            serde_json::to_string(&plan).unwrap(),
        ];
        let mut missing = plan.clone();
        missing.tasks[0].inputs["cook_loop"]["candidate_commit"]["candidate_sha"] =
            serde_json::json!("a".repeat(40));
        let mut missing_args = args.clone();
        missing_args[4] = serde_json::to_string(&missing).unwrap();
        let error = crate::lab_workspaces::agent_task_plan_workspace_inputs(
            &missing_args,
            controller.path(),
        )
        .unwrap_err();
        assert!(format!("{error:?}").contains("agent_task.gate_feedback_candidate_unshippable"));
        let pins =
            crate::lab_workspaces::agent_task_plan_workspace_inputs(&args, controller.path())
                .unwrap()
                .primary_pins;
        let mut feedback = plan.clone();
        feedback.tasks[0].metadata["cook_loop"]["kind"] = serde_json::json!("operator-feedback");
        let mut feedback_args = args.clone();
        feedback_args[4] = serde_json::to_string(&feedback).unwrap();
        assert_eq!(
            crate::lab_workspaces::agent_task_plan_workspace_inputs(
                &feedback_args,
                controller.path()
            )
            .unwrap()
            .primary_pins,
            pins,
        );
        feedback.tasks[0].inputs["cook_loop"]
            .as_object_mut()
            .unwrap()
            .remove("candidate_commit");
        feedback_args[4] = serde_json::to_string(&feedback).unwrap();
        assert!(crate::lab_workspaces::agent_task_plan_workspace_inputs(
            &feedback_args,
            controller.path()
        )
        .unwrap()
        .primary_pins
        .is_empty());

        let synced = crate::sync_workspace(
            "candidate-runner",
            crate::RunnerWorkspaceSyncOptions {
                path: controller.path().display().to_string(),
                mode: crate::RunnerWorkspaceSyncMode::Git,
                controller_routed_git: true,
                git_fetch_refs: pins,
                run_isolation_token: Some("candidate-retry".into()),
                ..Default::default()
            },
            &crate::WorkspaceControl::default(),
        )
        .unwrap();
        let runner = Path::new(&synced.0.remote_path);
        assert_ne!(runner, controller.path());
        assert_eq!(
            homeboy_test_support::git::output(runner, &["rev-parse", "HEAD"]),
            base
        );
        assert_eq!(
            homeboy_test_support::git::output(runner, &["rev-parse", &format!("{sha}^{{tree}}")]),
            tree
        );
        // Remove access to the controller object store before public dispatch.
        let hidden = controller.path().with_extension("hidden");
        std::fs::rename(controller.path(), &hidden).unwrap();
        plan.tasks[0].workspace.root = Some(runner.display().to_string());
        let dispatched = Arc::new(AtomicBool::new(false));
        use homeboy_agents::agent_task_submission_service::{
            prepared_submission_request, submit_prepared_plan, PreparedAgentTaskSubmission,
        };
        let outcome = submit_prepared_plan(
            &prepared_submission_request(Some("candidate-retry"), false, "regression").unwrap(),
            PreparedAgentTaskSubmission::new(plan),
            Arc::new(FilesystemSnapshotProvider {
                change_workspace: true,
                dispatched: Arc::clone(&dispatched),
            }),
        )
        .unwrap();
        std::fs::rename(&hidden, controller.path()).unwrap();
        assert!(dispatched.load(Ordering::SeqCst), "{outcome:#?}");
        let aggregate = outcome.aggregate.unwrap();
        let candidate = aggregate.outcomes[0]
            .candidate
            .as_ref()
            .expect("remediated candidate");
        assert_eq!(
            homeboy_test_support::git::output(
                runner,
                &[
                    "show",
                    &format!("{}:candidate.txt", candidate.candidate_sha)
                ]
            ),
            "candidate"
        );
    }

    #[test]
    fn filesystem_snapshot_dispatches_providers_and_harvests_only_changed_candidates() {
        if crate::test_support::isolated_process() {
            return;
        }
        let _home = homeboy_core::test_support::HomeGuard::new();
        crate::register_lab_workspace_provenance_provider();

        for (change_workspace, expect_patch) in [(true, true), (false, false)] {
            let workspace = tempfile::tempdir().expect("workspace");
            std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
            let snapshot = snapshot(workspace.path());
            let mut lab = lab(workspace.path(), &snapshot);
            lab["sync_mode"] = serde_json::json!("filesystem_snapshot");
            // Runner process preparation enriches the current snapshot after
            // dispatch metadata has been projected for a nested Lab child.
            // The snapshot's controller path and materialization identity stay
            // bound to the dispatch; only prepared-workspace lineage is local.
            let mut runtime_snapshot = snapshot;
            runtime_snapshot.prepared_workspace_original_snapshot_identity =
                Some("snapshot:outer-prepared-workspace".to_string());
            runtime_snapshot.prepared_workspace_update_lineage = vec![
                "snapshot:outer-update-1".to_string(),
                "snapshot:outer-update-2".to_string(),
            ];
            let dispatched = Arc::new(AtomicBool::new(false));
            let scheduler = AgentTaskScheduler::new(Arc::new(FilesystemSnapshotProvider {
                change_workspace,
                dispatched: Arc::clone(&dispatched),
            }))
            .with_harvest_context(
                HarvestExecutionContext::from_lab_transport(runtime_snapshot, lab)
                    .expect("paired Lab transport"),
            );

            let aggregate = scheduler.run(AgentTaskPlan::new(
                "filesystem-snapshot-plan",
                vec![filesystem_snapshot_request(workspace.path())],
            ));

            assert!(dispatched.load(Ordering::SeqCst), "provider was dispatched");
            assert_eq!(aggregate.outcomes.len(), 1);
            let candidate = aggregate.outcomes[0].candidate.as_ref();
            assert_eq!(
                candidate.is_some(),
                expect_patch,
                "only changed attempts harvest a candidate"
            );
            assert_eq!(
                aggregate.outcomes[0]
                    .artifacts
                    .iter()
                    .any(|artifact| artifact.kind == "patch"),
                expect_patch,
                "immutable candidates retain inspectable patch evidence"
            );
            if candidate.is_some() {
                assert_eq!(
                    aggregate.outcomes[0].metadata["source_provenance"]["materialization_mode"],
                    "filesystem_snapshot"
                );
            }
        }
    }

    #[test]
    fn multi_workspace_cook_uses_the_remapped_workspace_provenance() {
        if crate::test_support::isolated_process() {
            return;
        }
        let _home = homeboy_core::test_support::HomeGuard::new();
        crate::register_lab_workspace_provenance_provider();
        let primary = tempfile::tempdir().expect("primary workspace");
        let task = tempfile::tempdir().expect("issue worktree");
        let unmatched = tempfile::tempdir().expect("unmatched workspace");
        std::fs::write(primary.path().join("file.txt"), "primary\n").expect("primary source");
        std::fs::write(task.path().join("file.txt"), "task\n").expect("task source");
        std::fs::write(unmatched.path().join("file.txt"), "unmatched\n").expect("unmatched source");

        let primary_snapshot = snapshot(primary.path());
        let task_snapshot = snapshot(task.path());
        let primary_lab = lab(primary.path(), &primary_snapshot);
        let task_lab = lab(task.path(), &task_snapshot);
        let mut transport = primary_lab.clone();
        transport["workspace_provenance"] = serde_json::json!({
            "schema": "homeboy/lab-workspace-provenance/v1",
            "entries": [
                {
                    "remote_path": primary.path().display().to_string(),
                    "materialization_mode": "snapshot",
                    "source_snapshot": primary_snapshot,
                    "workspace_verification": primary_lab["workspace_verification"],
                },
                {
                    "remote_path": task.path().display().to_string(),
                    "materialization_mode": "snapshot",
                    "source_snapshot": task_snapshot.clone(),
                    "workspace_verification": task_lab["workspace_verification"],
                },
            ],
        });

        let dispatched = Arc::new(AtomicBool::new(false));
        let aggregate = AgentTaskScheduler::new(Arc::new(FilesystemSnapshotProvider {
            change_workspace: true,
            dispatched: Arc::clone(&dispatched),
        }))
        .with_harvest_context(
            HarvestExecutionContext::from_lab_transport(primary_snapshot, transport.clone())
                .expect("paired Lab transport"),
        )
        .run(AgentTaskPlan::new(
            "multi-workspace-cook",
            vec![filesystem_snapshot_request(task.path())],
        ));
        assert!(
            dispatched.load(Ordering::SeqCst),
            "task worktree reaches provider"
        );
        assert!(aggregate.outcomes[0].candidate.is_some());
        assert_eq!(
            aggregate.outcomes[0].metadata["source_provenance"]["workspace_snapshot_identity"],
            task_snapshot
                .workspace_snapshot_identity
                .expect("task identity")
        );

        let rejected = Arc::new(AtomicBool::new(false));
        let failed = AgentTaskScheduler::new(Arc::new(FilesystemSnapshotProvider {
            change_workspace: true,
            dispatched: Arc::clone(&rejected),
        }))
        .with_harvest_context(
            HarvestExecutionContext::from_lab_transport(snapshot(primary.path()), transport)
                .expect("paired Lab transport"),
        )
        .run(AgentTaskPlan::new(
            "unmatched-workspace-cook",
            vec![filesystem_snapshot_request(unmatched.path())],
        ));
        assert!(
            !rejected.load(Ordering::SeqCst),
            "unmatched path fails before provider"
        );
        assert!(
            failed.outcomes[0]
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("observed")),
            "{:?}",
            failed.outcomes[0]
        );
    }

    #[test]
    fn snapshot_baseline_replaces_dangling_linked_worktree_gitfile_before_handoff() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
        std::fs::write(
            workspace.path().join(".git"),
            "gitdir: /does-not-exist/gitdir\n",
        )
        .expect("dangling linked-worktree gitfile");
        let snapshot = snapshot(workspace.path());
        let lab = lab(workspace.path(), &snapshot);

        let baseline = materialize_verified_lab_snapshot_git_baseline(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot,
            lab,
        )
        .expect("dangling gitfile is replaced with a synthetic baseline");

        assert!(!baseline.is_empty());
        assert!(workspace.path().join(".git").is_dir());
        super::super::util::verify_valid_git_representation(workspace.path())
            .expect("handoff workspace has a verified valid .git representation");
    }

    #[test]
    fn snapshot_git_baseline_rejects_dangling_linked_worktree_gitfile() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
        std::fs::write(
            workspace.path().join(".git"),
            "gitdir: /does-not-exist/gitdir\n",
        )
        .expect("dangling linked-worktree gitfile");
        let snapshot = snapshot(workspace.path());
        let mut lab = lab(workspace.path(), &snapshot);
        lab["sync_mode"] = serde_json::json!("snapshot-git");

        let error = materialize_verified_lab_snapshot_git_baseline(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot,
            lab,
        )
        .expect_err("snapshot-git must fail closed on an invalid gitfile");
        assert!(
            error.contains("not a valid Git checkout"),
            "unexpected error: {error}"
        );
        assert!(workspace.path().join(".git").is_file());
    }

    #[test]
    fn snapshot_git_cook_harvest_materializes_tracked_context_but_fails_closed_on_drift() {
        crate::test_support::with_isolated_home(|_| {
            crate::register_lab_workspace_provenance_provider();
            let source = tempfile::tempdir().expect("source");
            let runner_root = tempfile::tempdir().expect("runner root");
            std::fs::write(source.path().join("file.txt"), "baseline\n").expect("source file");
            std::fs::write(source.path().join("AGENTS.md"), "injected context\n")
                .expect("tracked context file");
            std::fs::create_dir_all(source.path().join(".claude")).expect("claude dir");
            std::fs::write(source.path().join(".claude/settings.json"), "{}\n")
                .expect("claude context");
            std::fs::create_dir_all(source.path().join(".datamachine")).expect("datamachine dir");
            std::fs::write(source.path().join(".datamachine/context.json"), "{}\n")
                .expect("datamachine context");
            homeboy_test_support::git::GitFixture::new(source.path())
                .optional_output(&["init", "--quiet", "-b", "main"])
                .expect("init");
            homeboy_test_support::git::GitFixture::new(source.path())
                .optional_output(&["config", "user.email", "test@homeboy.invalid"])
                .expect("email");
            homeboy_test_support::git::GitFixture::new(source.path())
                .optional_output(&["config", "user.name", "Homeboy Test"])
                .expect("name");
            homeboy_test_support::git::GitFixture::new(source.path())
                .optional_output(&["add", "."])
                .expect("stage");
            homeboy_test_support::git::GitFixture::new(source.path())
                .optional_output(&["commit", "--quiet", "-m", "baseline"])
                .expect("commit");
            assert!(
                homeboy_test_support::git::GitFixture::new(source.path())
                    .optional_output(&["status", "--porcelain"])
                    .expect("source status")
                    .is_empty(),
                "controller source must be clean"
            );

            crate::create(
                &format!(
                    r#"{{"id":"lab-excluded-context","kind":"local","workspace_root":"{}","policy":{{"snapshot_excludes":["AGENTS.md",".claude",".claude/**",".datamachine",".datamachine/**"]}}}}"#,
                    runner_root.path().display()
                ),
                false,
            )
            .expect("create runner");
            let (synced, _) = crate::workspace::sync_workspace(
                "lab-excluded-context",
                crate::workspace::RunnerWorkspaceSyncOptions {
                    path: source.path().display().to_string(),
                    mode: crate::workspace::RunnerWorkspaceSyncMode::SnapshotGit,
                    ..Default::default()
                },
                &crate::WorkspaceControl::default(),
            )
            .expect("materialize exclusion-aware snapshot-git");
            let remote = PathBuf::from(&synced.remote_path);
            assert!(remote.join("file.txt").is_file());
            assert_eq!(
                std::fs::read(remote.join("AGENTS.md")).unwrap(),
                b"injected context\n"
            );
            assert_eq!(
                std::fs::read(remote.join(".claude/settings.json")).unwrap(),
                b"{}\n"
            );
            assert_eq!(
                std::fs::read(remote.join(".datamachine/context.json")).unwrap(),
                b"{}\n"
            );

            let mut snapshot = homeboy_core::source_snapshot::collect_local(
                "lab-excluded-context",
                source.path(),
                Some(&synced.remote_path),
                LAB_SOURCE_SNAPSHOT_SYNC_MODE,
            );
            assert!(!snapshot.dirty, "controller records the source as clean");
            snapshot.sync_excludes = synced.excludes.clone();
            snapshot.workspace_snapshot_identity = Some(synced.snapshot_identity.clone());
            let content_hash = super::super::snapshot::workspace_content_hash(
                source.path(),
                &snapshot.sync_excludes,
            )
            .expect("source content hash");
            let lab = serde_json::json!({
                "runner_id": "lab-excluded-context",
                "remote_workspace": synced.remote_path.clone(),
                "sync_mode": synced.sync_mode.as_str(),
                "status": "offloaded",
                "source_snapshot": snapshot,
                "workspace_cleanliness": { "allow_dirty_lab_workspace": false },
                "workspace_verification": {
                    "schema": "homeboy/lab-workspace-verification/v2",
                    "identity": synced.snapshot_identity.clone(),
                    "content_hash_algorithm": super::super::snapshot::workspace_content_hash_algorithm(
                        WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY,
                    ).expect("content hash algorithm"),
                    "permission_policy": WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY,
                    "content_hash": content_hash,
                    "sync_excludes": snapshot.sync_excludes,
                    "source_snapshot": snapshot.clone(),
                    "primary_workspace": {
                        "identity": synced.snapshot_identity.clone(),
                        "remote_path": synced.remote_path.clone(),
                    },
                },
            });
            assert_eq!(
                snapshot.workspace_snapshot_identity.as_deref(),
                Some(synced.snapshot_identity.as_str()),
                "controller and runner must report one snapshot identity"
            );

            let dispatched = Arc::new(AtomicBool::new(false));
            let scheduler = AgentTaskScheduler::new(Arc::new(FilesystemSnapshotProvider {
                change_workspace: true,
                dispatched: Arc::clone(&dispatched),
            }))
            .with_harvest_context(
                HarvestExecutionContext::from_lab_transport(snapshot.clone(), lab.clone())
                    .expect("paired Lab transport"),
            );
            let aggregate = scheduler.run(AgentTaskPlan::new(
                "excluded-context-cook",
                vec![filesystem_snapshot_request(&remote)],
            ));
            assert!(
                dispatched.load(Ordering::SeqCst),
                "clean exclusion-aware Lab snapshot must reach the provider: {aggregate:?}"
            );
            assert_eq!(aggregate.totals.succeeded, 1, "{aggregate:?}");
            assert!(aggregate.outcomes[0].candidate.is_some());
            assert_eq!(
                aggregate.outcomes[0].metadata["source_provenance"]["workspace_snapshot_identity"],
                synced.snapshot_identity
            );

            std::fs::write(remote.join("file.txt"), "drift\n").expect("tracked drift");
            let drifted = Arc::new(AtomicBool::new(false));
            let failed = AgentTaskScheduler::new(Arc::new(FilesystemSnapshotProvider {
                change_workspace: true,
                dispatched: Arc::clone(&drifted),
            }))
            .with_harvest_context(
                HarvestExecutionContext::from_lab_transport(snapshot, lab)
                    .expect("paired Lab transport"),
            )
            .run(AgentTaskPlan::new(
                "excluded-context-drift",
                vec![filesystem_snapshot_request(&remote)],
            ));
            assert!(
                !drifted.load(Ordering::SeqCst),
                "real tracked drift must fail before provider execution"
            );
            assert_eq!(failed.totals.failed, 1, "{failed:?}");
            assert!(
                failed.outcomes[0].diagnostics.iter().any(|diagnostic| {
                    diagnostic.class == "agent_task.committed_harvest_git_failed"
                        || diagnostic.class == "agent_task.committed_harvest_dirty_workspace"
                        || diagnostic.class == "agent_task.workspace_snapshot_invalidated"
                }),
                "real drift must fail closed: {:?}",
                failed.outcomes[0].diagnostics
            );
        });
    }

    #[test]
    fn verified_snapshot_baseline_replay_reuses_only_the_matching_baseline() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
        let snapshot = snapshot(workspace.path());
        let lab = lab(workspace.path(), &snapshot);
        let baseline = materialize_verified_lab_snapshot_git_baseline(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot.clone(),
            lab.clone(),
        )
        .expect("initial snapshot baseline");

        assert_eq!(
            materialize_verified_lab_snapshot_git_baseline(
                &workspace.path().display().to_string(),
                workspace.path(),
                snapshot.clone(),
                lab.clone(),
            )
            .expect("replayed snapshot baseline"),
            baseline,
        );

        let mut mismatched_snapshot = snapshot;
        mismatched_snapshot.git_sha = Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string());
        let error = materialize_verified_lab_snapshot_git_baseline(
            &workspace.path().display().to_string(),
            workspace.path(),
            mismatched_snapshot,
            lab,
        )
        .expect_err("mismatched accepted source provenance must fail");
        assert!(!error.is_empty());
    }

    #[test]
    fn synthetic_snapshot_baseline_rejects_foreign_and_tampered_git_state() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
        let snapshot = snapshot(workspace.path());
        let provenance = verify_lab_workspace(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot.clone(),
            lab(workspace.path(), &snapshot),
        )
        .expect("verified snapshot provenance");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["init", "--quiet"])
            .expect("foreign Git root");
        assert!(verify_lab_workspace_git_root(workspace.path(), &provenance).is_err());

        let (workspace, provenance) = materialized_snapshot_workspace();
        verify_lab_workspace_git_root(workspace.path(), &provenance)
            .expect("deterministic synthetic baseline");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["checkout", "--quiet", "--detach"])
            .expect("detach synthetic baseline");
        verify_lab_workspace_git_root(workspace.path(), &provenance)
            .expect_err("changed baseline HEAD must fail");

        let (workspace, provenance) = materialized_snapshot_workspace();
        let tree = homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["rev-parse", "HEAD^{tree}"])
            .expect("baseline tree");
        let changed = git_with_env(
            workspace.path(),
            &["commit-tree", &tree, "-m", "changed baseline message"],
            &[
                ("GIT_AUTHOR_NAME", "Homeboy Snapshot"),
                ("GIT_AUTHOR_EMAIL", "snapshot@homeboy.invalid"),
                ("GIT_COMMITTER_NAME", "Homeboy Snapshot"),
                ("GIT_COMMITTER_EMAIL", "snapshot@homeboy.invalid"),
                ("GIT_AUTHOR_DATE", "1970-01-01T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "1970-01-01T00:00:00Z"),
            ],
        )
        .expect("changed message commit");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["update-ref", SYNTHETIC_SNAPSHOT_BASELINE_REF, &changed])
            .expect("move baseline ref");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["reset", "--hard", "--quiet"])
            .expect("checkout changed baseline tree");
        assert!(verify_lab_workspace_git_root(workspace.path(), &provenance)
            .expect_err("changed baseline message must fail")
            .contains("does not match verified provenance"));

        let (workspace, provenance) = materialized_snapshot_workspace();
        std::fs::write(workspace.path().join("file.txt"), "other baseline\n")
            .expect("change source tree");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["add", "--all"])
            .expect("stage changed tree");
        let tree = homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["write-tree"])
            .expect("changed tree");
        let changed = git_with_env(
            workspace.path(),
            &[
                "commit-tree",
                &tree,
                "-m",
                &synthetic_snapshot_baseline_message(&provenance),
            ],
            &[
                ("GIT_AUTHOR_NAME", "Homeboy Snapshot"),
                ("GIT_AUTHOR_EMAIL", "snapshot@homeboy.invalid"),
                ("GIT_COMMITTER_NAME", "Homeboy Snapshot"),
                ("GIT_COMMITTER_EMAIL", "snapshot@homeboy.invalid"),
                ("GIT_AUTHOR_DATE", "1970-01-01T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "1970-01-01T00:00:00Z"),
            ],
        )
        .expect("changed tree commit");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["update-ref", SYNTHETIC_SNAPSHOT_BASELINE_REF, &changed])
            .expect("move baseline ref");
        assert!(verify_lab_workspace_git_root(workspace.path(), &provenance)
            .expect_err("changed baseline tree must fail")
            .contains("content hash"));

        let (workspace, provenance) = materialized_snapshot_workspace();
        std::fs::write(workspace.path().join("file.txt"), "changed\n").expect("change file");
        assert!(verify_lab_workspace_git_root(workspace.path(), &provenance)
            .expect_err("dirty synthetic workspace must fail")
            .contains("content hash"));

        let (workspace, mut provenance) = materialized_snapshot_workspace();
        provenance.snapshot_hash = "sha256:other-source".to_string();
        assert!(verify_lab_workspace_git_root(workspace.path(), &provenance)
            .expect_err("mismatched snapshot metadata must fail")
            .contains("does not match verified provenance"));
    }

    /// Regression for #15303: runner-side dependency hydration (composer
    /// install, npm ci) creates gitignored paths such as `node_modules/` and an
    /// ignored `composer.lock` after the snapshot lands. The controller derives
    /// snapshot excludes from ignored paths that *exist* on the controller, so a
    /// fresh worktree records none of them, and the harvest content hash then
    /// counted the hydrated files and never matched. Ignored paths are not part
    /// of any snapshot, so they must not count; tracked and untracked
    /// non-ignored drift still must.
    #[test]
    fn snapshot_git_verification_ignores_runner_hydrated_gitignored_paths() {
        let source = tempfile::tempdir().expect("source");
        std::fs::write(source.path().join("file.txt"), "baseline\n").expect("source file");
        std::fs::write(
            source.path().join(".gitignore"),
            "node_modules/\ncomposer.lock\n",
        )
        .expect("gitignore");
        homeboy_test_support::git::GitFixture::new(source.path())
            .optional_output(&["init", "--quiet"])
            .expect("initialize repository");
        homeboy_test_support::git::GitFixture::new(source.path())
            .optional_output(&["add", "--all"])
            .expect("stage source");
        homeboy_test_support::git::GitFixture::new(source.path())
            .optional_output(&[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=test@homeboy.invalid",
                "commit",
                "--quiet",
                "-m",
                "baseline",
            ])
            .expect("commit source");

        let (root, provenance) = materialized_production_snapshot_git_workspace_from(source);
        let workspace = root.path().join("workspace");
        verify_lab_workspace_git_root(&workspace, &provenance).expect("fresh materialization");

        std::fs::create_dir_all(workspace.join("node_modules/pkg")).expect("hydrated dir");
        std::fs::write(
            workspace.join("node_modules/pkg/index.js"),
            "module.exports = 1;\n",
        )
        .expect("hydrated file");
        std::fs::write(workspace.join("composer.lock"), "{}\n").expect("hydrated lockfile");
        verify_lab_workspace_git_root(&workspace, &provenance)
            .expect("runner-hydrated gitignored paths are not snapshot content");

        std::fs::write(workspace.join("stray.txt"), "untracked\n").expect("untracked file");
        verify_lab_workspace_git_root(&workspace, &provenance)
            .expect_err("untracked non-ignored files still count");
    }

    #[test]
    fn production_snapshot_git_checkout_verifier_rejects_tampering() {
        let (workspace, provenance) = materialized_production_snapshot_git_workspace();
        verify_lab_workspace_git_root(workspace.path().join("workspace").as_path(), &provenance)
            .expect("production snapshot-git checkout");

        let workspace_path = workspace.path().join("workspace");
        homeboy_test_support::git::GitFixture::new(&workspace_path)
            .optional_output(&["checkout", "--quiet", "--detach"])
            .expect("detach snapshot-git checkout");
        verify_lab_workspace_git_root(&workspace_path, &provenance)
            .expect_err("snapshot-git ref/HEAD tampering must fail");

        let (workspace, provenance) = materialized_production_snapshot_git_workspace();
        let workspace_path = workspace.path().join("workspace");
        let tree = homeboy_test_support::git::GitFixture::new(&workspace_path)
            .optional_output(&["rev-parse", "HEAD^{tree}"])
            .expect("baseline tree");
        let changed = homeboy_test_support::git::GitFixture::new(&workspace_path)
            .optional_output(&["commit-tree", &tree, "-m", "changed message"])
            .expect("changed message commit");
        let reference = provenance.synthetic_checkout_ref.as_deref().unwrap();
        homeboy_test_support::git::GitFixture::new(&workspace_path)
            .optional_output(&["update-ref", reference, &changed])
            .expect("move ref");
        verify_lab_workspace_git_root(&workspace_path, &provenance)
            .expect_err("snapshot-git message/commit tampering must fail");

        let (workspace, provenance) = materialized_production_snapshot_git_workspace();
        let workspace_path = workspace.path().join("workspace");
        std::fs::write(workspace_path.join("file.txt"), "changed tree\n").expect("change tree");
        homeboy_test_support::git::GitFixture::new(&workspace_path)
            .optional_output(&["add", "--all"])
            .expect("stage changed tree");
        let tree = homeboy_test_support::git::GitFixture::new(&workspace_path)
            .optional_output(&["write-tree"])
            .expect("changed tree");
        let changed = homeboy_test_support::git::GitFixture::new(&workspace_path)
            .optional_output(&["commit-tree", &tree, "-m", "changed tree"])
            .expect("changed tree commit");
        let reference = provenance.synthetic_checkout_ref.as_deref().unwrap();
        homeboy_test_support::git::GitFixture::new(&workspace_path)
            .optional_output(&["update-ref", reference, &changed])
            .expect("move ref");
        homeboy_test_support::git::GitFixture::new(&workspace_path)
            .optional_output(&["reset", "--hard", "--quiet"])
            .expect("checkout changed tree");
        verify_lab_workspace_git_root(&workspace_path, &provenance)
            .expect_err("snapshot-git tree tampering must fail");
    }

    #[test]
    fn exact_snapshot_git_checkout_ignores_declared_context_excludes_but_not_real_drift() {
        let workspace = git_workspace();
        std::fs::write(workspace.path().join("AGENTS.md"), "injected context\n")
            .expect("context file");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["add", "AGENTS.md"])
            .expect("stage context file");
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=test@homeboy.invalid",
                "commit",
                "--quiet",
                "-m",
                "context baseline",
            ])
            .expect("commit context file");
        let provenance = VerifiedLabWorkspaceProvenance {
            source_revision: homeboy_test_support::git::GitFixture::new(workspace.path())
                .optional_output(&["rev-parse", "HEAD"])
                .expect("source revision"),
            source_dirty: false,
            materialization_mode: "snapshot-git".to_string(),
            runner_id: "lab".to_string(),
            workspace_identity: "snapshot:verified-content".to_string(),
            snapshot_hash: "sha256:verified-source".to_string(),
            content_hash: String::new(),
            content_hash_algorithm: workspace_content_hash_algorithm(
                WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY,
            )
            .expect("default content hash algorithm"),
            permission_policy: WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY.to_string(),
            content_manifest: None,
            sync_excludes: vec!["AGENTS.md".to_string()],
            local_source_path: None,
            remote_workspace_path: workspace.path().display().to_string(),
            synthetic_checkout_commit: None,
            synthetic_checkout_ref: None,
            synthetic_checkout_tree: None,
        };

        std::fs::remove_file(workspace.path().join("AGENTS.md")).expect("omit context file");
        verify_exact_snapshot_git_checkout(workspace.path(), &provenance)
            .expect("declared context omission is not source dirt");

        std::fs::write(workspace.path().join("file.txt"), "changed\n").expect("tracked drift");
        assert!(
            verify_exact_snapshot_git_checkout(workspace.path(), &provenance)
                .expect_err("tracked source drift must fail closed")
                .contains("cleanliness does not match")
        );
        homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["checkout", "--", "file.txt"])
            .expect("restore tracked file");

        std::fs::write(workspace.path().join("provider-output.txt"), "unexpected\n")
            .expect("untracked drift");
        assert!(
            verify_exact_snapshot_git_checkout(workspace.path(), &provenance)
                .expect_err("untracked source drift must fail closed")
                .contains("cleanliness does not match")
        );
    }

    #[test]
    fn snapshot_baseline_rejects_invalid_provenance_before_creating_git_metadata() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
        let mut snapshot = snapshot(workspace.path());
        snapshot.git_sha = Some("invalid".to_string());

        let error = materialize_verified_lab_snapshot_git_baseline(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot.clone(),
            lab(workspace.path(), &snapshot),
        )
        .expect_err("invalid provenance must fail closed");

        assert!(error.contains("invalid source revision"));
        assert!(!workspace.path().join(".git").exists());
    }

    #[test]
    fn verifier_accepts_every_supported_permission_policy() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
        let snapshot = snapshot(workspace.path());

        #[cfg(unix)]
        let policies = [
            WORKSPACE_CONTENT_PERMISSION_PORTABLE,
            super::super::snapshot::WORKSPACE_CONTENT_PERMISSION_UNIX_EXECUTABLE,
            super::super::snapshot::WORKSPACE_CONTENT_PERMISSION_UNIX_OWNER_EXECUTABLE,
        ];
        #[cfg(not(unix))]
        let policies = [WORKSPACE_CONTENT_PERMISSION_PORTABLE];

        for policy in policies {
            let mut metadata = lab(workspace.path(), &snapshot);
            metadata["workspace_verification"]["permission_policy"] = serde_json::json!(policy);
            metadata["workspace_verification"]["content_hash_algorithm"] = serde_json::json!(
                workspace_content_hash_algorithm(policy).expect("content hash algorithm")
            );
            metadata["workspace_verification"]["content_hash"] =
                serde_json::json!(workspace_content_hash_for_policy(
                    workspace.path(),
                    &snapshot.sync_excludes,
                    policy
                )
                .expect("content hash"));
            verify_lab_workspace(
                &workspace.path().display().to_string(),
                workspace.path(),
                snapshot.clone(),
                metadata,
            )
            .unwrap_or_else(|error| panic!("policy {policy} must verify: {error}"));
        }
    }

    #[test]
    fn verifier_rejects_unknown_or_incomplete_verification_versions_clearly() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
        let snapshot = snapshot(workspace.path());
        for schema in [
            "homeboy/lab-workspace-verification/v1",
            "homeboy/lab-workspace-verification/v3",
        ] {
            let mut unsupported = lab(workspace.path(), &snapshot);
            unsupported["workspace_verification"]["schema"] = serde_json::json!(schema);
            let error = verify_lab_workspace(
                &workspace.path().display().to_string(),
                workspace.path(),
                snapshot.clone(),
                unsupported,
            )
            .expect_err("retired and unknown schemas must be refused");
            assert!(error.contains(&format!(
                "unsupported workspace verification schema `{schema}`"
            )));
        }

        let mut incomplete = lab(workspace.path(), &snapshot);
        incomplete["workspace_verification"]
            .as_object_mut()
            .expect("verification record")
            .remove("permission_policy");
        let error = verify_lab_workspace(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot.clone(),
            incomplete,
        )
        .expect_err("v2 requires explicit algorithm");
        assert!(error.contains("missing v2 workspace content permission policy"));

        let mut policy_mismatch = lab(workspace.path(), &snapshot);
        policy_mismatch["workspace_verification"]["schema"] =
            serde_json::json!("homeboy/lab-workspace-verification/v2");
        policy_mismatch["workspace_verification"]["permission_policy"] =
            serde_json::json!(WORKSPACE_CONTENT_PERMISSION_PORTABLE);
        policy_mismatch["workspace_verification"]["content_hash_algorithm"] =
            serde_json::json!("homeboy-workspace-content-v2+unix-executable");
        let error = verify_lab_workspace(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot,
            policy_mismatch,
        )
        .expect_err("v2 algorithm must bind the declared policy");
        assert!(error.contains("does not bind its permission policy"));
    }

    #[test]
    fn verifier_requires_verification_metadata_for_git_materialization() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut snapshot = snapshot(workspace.path());
        snapshot.sync_excludes.clear();
        let mut metadata = lab(workspace.path(), &snapshot);
        let verification = metadata
            .as_object_mut()
            .expect("Lab metadata")
            .remove("workspace_verification")
            .expect("verification record");
        metadata["sync_mode"] = serde_json::json!("git");
        metadata["workspace_content_hash"] = verification["content_hash"].clone();
        metadata["workspace_materialization_plan"] =
            serde_json::json!({"identity": snapshot.workspace_snapshot_identity});
        let error = verify_lab_workspace(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot,
            metadata,
        )
        .expect_err("old path metadata cannot substitute for verification");
        assert!(error.contains("missing workspace verification metadata"));
    }

    #[test]
    fn mismatch_diagnostic_uses_git_status_only_for_git_materializations() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("source file");
        let snapshot = snapshot(workspace.path());
        let mut git_materialized = lab(workspace.path(), &snapshot);
        let snapshot_materialized = lab(workspace.path(), &snapshot);
        git_materialized["sync_mode"] = serde_json::json!("snapshot-git");
        std::fs::write(workspace.path().join("file.txt"), "changed\n").expect("change file");
        let error = verify_lab_workspace(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot.clone(),
            git_materialized,
        )
        .expect_err("changed snapshot-git workspace must fail");
        assert!(
            error.contains("homeboy runner exec --cwd") && error.contains(" lab -- git status"),
            "unexpected error: {error}"
        );
        assert!(
            error.contains("git status --short"),
            "unexpected error: {error}"
        );

        let error = verify_lab_workspace(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot,
            snapshot_materialized,
        )
        .expect_err("changed snapshot workspace must fail");
        assert!(error.contains("runner workspace sync --mode snapshot"));
        assert!(!error.contains("git status --short"));
    }

    #[test]
    fn synthetic_baseline_ignores_nested_git_under_excluded_vendor_content() {
        // A reused Lab workspace can retain previously materialized excluded
        // content (Composer `vendor/` with its own nested `.git`) even though the
        // current snapshot excludes `vendor`/`vendor/**`. Committed-change harvest
        // must not treat that stale nested `.git` as current snapshot content and
        // fail closed during baseline materialization (#9395).
        let workspace = tempfile::tempdir().expect("runner workspace");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("snapshot source");
        // Stale excluded dependency content with its own nested Git metadata.
        std::fs::create_dir_all(workspace.path().join("vendor/pkg/.git"))
            .expect("nested vendor git metadata");
        std::fs::write(
            workspace.path().join("vendor/pkg/.git/HEAD"),
            "ref: refs/heads/main\n",
        )
        .expect("nested vendor git HEAD");
        std::fs::write(workspace.path().join("vendor/pkg/lib.php"), "<?php\n")
            .expect("vendor content");

        let mut snapshot = snapshot(workspace.path());
        snapshot.sync_excludes = vec![
            ".git".to_string(),
            ".git/**".to_string(),
            "vendor".to_string(),
            "vendor/**".to_string(),
        ];
        let lab = lab(workspace.path(), &snapshot);
        let baseline = materialize_verified_lab_snapshot_git_baseline(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot,
            lab,
        )
        .expect("baseline succeeds despite nested git under excluded vendor");
        assert!(!baseline.is_empty());
    }

    #[test]
    fn harvest_ignores_gitignored_dependencies_at_any_depth() {
        let workspace = tempfile::tempdir().expect("runner workspace");
        std::fs::write(
            workspace.path().join(".gitignore"),
            "vendor/\nnode_modules/\n",
        )
        .expect("dependency ignore rules");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").unwrap();
        let snapshot = snapshot(workspace.path());
        let lab = lab(workspace.path(), &snapshot);
        materialize_verified_lab_snapshot_git_baseline(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot.clone(),
            lab.clone(),
        )
        .expect("materialize clean baseline before hydration");

        // Composer source-only packages are real clones, not dist archives.
        for dependency in [
            "plugins/data-machine/vendor/automattic/blocks-engine-php-transformer",
            "a/node_modules/pkg",
            "vendor/root-package",
        ] {
            let dependency = workspace.path().join(dependency);
            std::fs::create_dir_all(&dependency).unwrap();
            homeboy_test_support::git::GitFixture::new(&dependency)
                .optional_output(&["init", "--quiet"])
                .expect("source-installed dependency");
        }
        assert!(
            nested_git_metadata(workspace.path(), &snapshot.sync_excludes)
                .expect("inspect hydrated checkout")
                .is_none()
        );
        verify_lab_workspace(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot.clone(),
            lab.clone(),
        )
        .expect("hydrated dependencies must not invalidate harvest provenance");

        // Ignoring dependencies must not mask a real embedded source checkout,
        // even when the snapshot excludes metadata from its content hash.
        let source = workspace.path().join("packages/embedded");
        std::fs::create_dir_all(&source).unwrap();
        homeboy_test_support::git::output(&source, &["init", "--quiet"]);
        assert_eq!(
            nested_git_metadata(workspace.path(), &snapshot.sync_excludes)
                .expect("inspect source checkout"),
            Some(source.join(".git")),
            "non-ignored source metadata must still be detected after hydration"
        );
    }

    #[test]
    fn synthetic_baseline_still_fails_on_nested_git_in_non_excluded_source() {
        // A nested `.git` under a non-excluded source path is a real snapshot
        // integrity violation and must still fail closed (#9395 criterion 4).
        let workspace = tempfile::tempdir().expect("runner workspace");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("snapshot source");
        std::fs::create_dir_all(workspace.path().join("packages/embedded/.git"))
            .expect("nested source git metadata");
        std::fs::write(
            workspace.path().join("packages/embedded/.git/HEAD"),
            "ref: refs/heads/main\n",
        )
        .expect("nested source git HEAD");

        let mut snapshot = snapshot(workspace.path());
        snapshot.sync_excludes = vec![
            ".git".to_string(),
            ".git/**".to_string(),
            "vendor".to_string(),
            "vendor/**".to_string(),
        ];
        let lab = lab(workspace.path(), &snapshot);
        let error = materialize_verified_lab_snapshot_git_baseline(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot,
            lab,
        )
        .expect_err("nested git in non-excluded source must fail closed");
        assert!(
            error.contains("nested Git metadata"),
            "unexpected error: {error}"
        );
        assert!(
            error.contains("packages/embedded"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn synthetic_baseline_succeeds_when_the_repository_gitignores_local_state() {
        // A repository with gitignored local state must remain Cook-able on
        // Lab (#9399): staging respects repository ignore rules.
        let workspace = tempfile::tempdir().expect("runner workspace");
        std::fs::write(workspace.path().join(".gitignore"), ".local-state/\n")
            .expect("repository ignores .local-state");
        std::fs::write(workspace.path().join("file.txt"), "baseline\n").expect("snapshot source");
        std::fs::create_dir_all(workspace.path().join(".local-state/cache"))
            .expect("repository-ignored directory");
        std::fs::write(
            workspace.path().join(".local-state/cache/local.json"),
            "repository-ignored content\n",
        )
        .expect("repository-ignored file");

        let snapshot = snapshot(workspace.path());
        let lab = lab(workspace.path(), &snapshot);
        let baseline = materialize_verified_lab_snapshot_git_baseline(
            &workspace.path().display().to_string(),
            workspace.path(),
            snapshot,
            lab,
        )
        .expect("synthetic baseline succeeds despite gitignored local state");

        let tree = homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["ls-tree", "-r", "--name-only", "HEAD"])
            .expect("list baseline tree");
        // Real, non-ignored source is present; ignored local state is not, and
        // Homeboy wrote nothing into the workspace.
        assert!(
            tree.contains("file.txt"),
            "real source is committed: {tree}"
        );
        assert!(
            !tree.contains(".local-state"),
            "ignored local state is absent from the baseline tree: {tree}"
        );
        assert!(!workspace.path().join(".homeboy").exists());

        // A real, non-ignored provider change is still detectable against the
        // baseline.
        std::fs::write(
            workspace.path().join("provider-edit.txt"),
            "provider edit\n",
        )
        .expect("provider edit");
        stage_synthetic_baseline(workspace.path()).expect("stage provider delta");
        let patch = homeboy_test_support::git::GitFixture::new(workspace.path())
            .optional_output(&["diff", "--cached", "--binary", "--full-index", &baseline])
            .expect("provider delta");
        assert!(patch.contains("provider-edit.txt"));
        assert!(!patch.contains("runner-workspace.json"));
        assert!(!patch.contains("handoff.json"));
    }
}
