use homeboy_core::error::posix_quote_arg;
use std::path::Path;
use std::process::Command;

use homeboy_core::error::{Error, Result};

use super::super::{Runner, RunnerKind};
use super::control::WorkspaceControl;
use super::materializer::{WorkspaceMaterializationOperation, WorkspaceMaterializer};
use super::types::ControllerGitBundleProvenance;
use super::types::GitSnapshot;
use super::util::{ssh_args, ssh_client_for_runner};

#[cfg(test)]
pub(super) fn git_snapshot(
    local_path: &Path,
    changed_since_base: Option<&str>,
    git_fetch_refs: Vec<String>,
    controller_routed_git: bool,
) -> Result<GitSnapshot> {
    git_snapshot_controlled(
        local_path,
        changed_since_base,
        git_fetch_refs,
        controller_routed_git,
        &WorkspaceControl::default(),
    )
}

pub(super) fn git_snapshot_controlled(
    local_path: &Path,
    changed_since_base: Option<&str>,
    git_fetch_refs: Vec<String>,
    controller_routed_git: bool,
    control: &WorkspaceControl,
) -> Result<GitSnapshot> {
    control.checkpoint()?;
    let head = control.read_git_evidence(local_path, &["rev-parse", "HEAD"])?;
    let branch = control
        .read_git_evidence(local_path, &["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|branch| branch != "HEAD");
    let remote_url =
        control.read_git_evidence(local_path, &["config", "--get", "remote.origin.url"])?;
    if remote_url.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "remote.origin.url",
            "git workspace sync requires remote.origin.url",
            None,
            None,
        ));
    }
    super::super::source_materialization::validate_sanitized_git_remote(&remote_url)?;
    if controller_routed_git
        || (branch.is_none() && !git_fetch_refs.contains(&head))
        || super::super::source_materialization::requires_controller_routed_workspace_sync(
            &remote_url,
        )
        // A partial controller checkout may need its selected HEAD hydrated
        // before Git can even evaluate cleanliness.
        || promisor_remote(local_path, control)?.is_some()
    {
        let refs = controller_bundle_refs(&head, changed_since_base, &git_fetch_refs);
        repair_controller_bundle_commit_closure(local_path, &refs, control)?;
    }
    ensure_clean_git_working_tree(local_path, changed_since_base, control)?;

    Ok(GitSnapshot {
        remote_url,
        head,
        branch,
        changed_since_base: changed_since_base.map(str::to_string),
        git_fetch_refs,
    })
}

fn ensure_clean_git_working_tree(
    local_path: &Path,
    changed_since_base: Option<&str>,
    control: &WorkspaceControl,
) -> Result<()> {
    let status = control.read_git_evidence(local_path, &["status", "--porcelain=v1"])?;
    if !status.trim().is_empty() {
        if changed_since_base.is_some() {
            return Err(Error::validation_invalid_argument(
                "mode",
                "git workspace sync requires a clean working tree for changed-since remote execution; snapshot sync cannot honor --changed-since because it excludes .git metadata",
                Some("git".to_string()),
                Some(vec![
                    "Commit or stash local changes before remote execution of a --changed-since command."
                        .to_string(),
                    "Run with --placement local to execute the changed-since command locally."
                        .to_string(),
                    "Omit --changed-since to use snapshot remote execution for dirty local changes."
                        .to_string(),
                ]),
            ));
        }

        return Err(Error::validation_invalid_argument(
            "mode",
            "git workspace sync requires a clean working tree before remote execution",
            Some("git".to_string()),
            Some(vec![
                "Commit or stash local changes before git-backed Lab execution.".to_string(),
                "Run with --placement local to execute the command locally while the worktree is dirty."
                    .to_string(),
                "Use `homeboy runner workspace sync <runner-id> --path <local-worktree> --mode snapshot` when materializing a standalone snapshot workspace."
                    .to_string(),
            ]),
        ));
    }
    Ok(())
}

pub(super) struct ControllerGitBundleMaterializationRequest<'a> {
    pub metadata_only: bool,
    pub local_path: &'a Path,
    pub remote_path: &'a str,
    pub head: &'a str,
    pub branch: Option<&'a str>,
    pub remote_url: &'a str,
    pub changed_since_base: Option<&'a str>,
    pub git_fetch_refs: &'a [String],
    pub allow_dirty_lab_workspace: bool,
}

#[cfg(test)]
pub(super) fn materialize_git_bundle_controlled(
    runner: &Runner,
    request: ControllerGitBundleMaterializationRequest<'_>,
    control: &WorkspaceControl,
) -> Result<ControllerGitBundleProvenance> {
    materialize_git_bundle_with_origin(runner, request, &[], control)
        .map(|(provenance, _)| provenance)
}

pub(super) fn materialize_git_bundle_with_origin(
    runner: &Runner,
    request: ControllerGitBundleMaterializationRequest<'_>,
    verified: &[String],
    control: &WorkspaceControl,
) -> Result<(ControllerGitBundleProvenance, u64)> {
    control.checkpoint()?;
    validate_controller_git_bundle_source(request.local_path, control)?;

    let bundle_dir = tempfile::tempdir().map_err(|err| {
        Error::internal_io(
            err.to_string(),
            Some("create controller git bundle directory".to_string()),
        )
    })?;
    let bundle_path = bundle_dir.path().join("workspace.bundle");

    // `HEAD` preserves the complete selected ancestry in a bundle. The exact
    // resolved SHA is recorded separately in provenance and verified on Lab.
    let refs = controller_bundle_refs("HEAD", request.changed_since_base, request.git_fetch_refs);
    let object_cache = git_object_cache_path(request.remote_path, request.remote_url);
    let inventory = retry_cached_commits(runner, &object_cache, control)?;
    // A failed inventory retry uses the complete closure, independent of cache state.
    let (mut cached, verified) = match inventory {
        Some(cached) => (cached, verified),
        None => (Vec::new(), &[][..]),
    };
    cached.extend_from_slice(verified);

    // The runner already holds this exact commit (a sibling of the same batch,
    // or the batch's prepared bundle, transferred it): install from the cache
    // and transfer nothing. A cache that cannot serve it falls through to a
    // transfer, which never depends on runner state.
    let mut apply_retried = false;
    if cached.iter().any(|commit| commit == request.head)
        && source_refs_covered_by_head(request.local_path, request.head, &refs[1..], control)
    {
        let started = std::time::Instant::now();
        match install_from_object_cache(runner, &request, &object_cache, &[], control) {
            Ok(()) => return Ok((object_cache_provenance(&request, refs), 0)),
            Err(error) if control.checkpoint().is_err() => return Err(error),
            Err(error) => super::control::record_materialization_retry(
                "stage.lab.source_materialization.runner_apply_verify",
                1,
                &error,
                started.elapsed(),
            ),
        }
    }
    // Commits the runner's object cache already holds need not cross the wire.
    // A thin transfer that cannot be installed (the cache lost objects between
    // the query and the install) falls back to the complete closure, which
    // never depends on runner state.
    let mut prerequisites = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
        .time::<_, homeboy_core::Error>(
        "stage.lab.source_materialization.delta_computation",
        || bundle_prerequisites(request.local_path, request.head, &cached, control),
    )?;
    if verified.iter().any(|sha| sha == request.head) {
        prerequisites.push(request.head.to_owned());
    }
    if !prerequisites.is_empty() {
        let started = std::time::Instant::now();
        match transfer_git_bundle(
            runner,
            &request,
            &bundle_path,
            &refs,
            &prerequisites,
            &object_cache,
            control,
        ) {
            Ok((sha256, bytes)) => {
                return Ok((
                    controller_bundle_provenance(&request, refs, prerequisites, sha256),
                    bytes,
                ));
            }
            Err(error) if control.checkpoint().is_err() => return Err(error),
            Err(error) => {
                super::control::record_materialization_retry(
                    error.details["materialization_step"]
                        .as_str()
                        .unwrap_or(BUNDLE_BUILD),
                    1,
                    &error,
                    error.details["materialization_duration_ms"]
                        .as_u64()
                        .map(std::time::Duration::from_millis)
                        .unwrap_or_else(|| started.elapsed()),
                );
                apply_retried = error.details["materialization_step"] == APPLY_BUNDLE;
            }
        }
    }
    let (sha256, bytes) = transfer_git_bundle(
        runner,
        &request,
        &bundle_path,
        &refs,
        &[],
        &object_cache,
        &control.clone().with_materialization_retry(apply_retried),
    )?;
    Ok((
        controller_bundle_provenance(&request, refs, Vec::new(), sha256),
        bytes,
    ))
}

/// Materialize the exact commit from the runner's object cache, with no
/// transfer from the controller.
pub(super) fn install_from_object_cache(
    runner: &Runner,
    request: &ControllerGitBundleMaterializationRequest<'_>,
    object_cache: &str,
    retain: &[String],
    control: &WorkspaceControl,
) -> Result<()> {
    let command = git_object_cache_install_command(
        request.remote_path,
        request.head,
        request.branch,
        request.remote_url,
        request.changed_since_base,
        request.allow_dirty_lab_workspace,
        object_cache,
        request.metadata_only,
        retain,
    );
    homeboy_engine_primitives::phase_timing::PhaseTimer::current().time::<_, homeboy_core::Error>(
        "stage.lab.source_materialization.runner_apply_verify",
        || {
            control.shell(
                &super::util::shell_command_for_runner(runner, &command)?,
                "materialize git workspace from the runner object cache",
            )
        },
    )
}

fn object_cache_provenance(
    request: &ControllerGitBundleMaterializationRequest<'_>,
    refs: Vec<String>,
) -> ControllerGitBundleProvenance {
    ControllerGitBundleProvenance {
        provenance: "runner_object_cache",
        source_sha: request.head.to_string(),
        source_refs: refs,
        prerequisites: Vec::new(),
        // Nothing crossed the wire, so there is no transferred bundle digest.
        sha256: String::new(),
        cleanup_owner: "runner",
        cleanup_ttl: "PT0S",
    }
}

fn controller_bundle_provenance(
    request: &ControllerGitBundleMaterializationRequest<'_>,
    refs: Vec<String>,
    prerequisites: Vec<String>,
    sha256: String,
) -> ControllerGitBundleProvenance {
    ControllerGitBundleProvenance {
        provenance: "controller_git_bundle",
        source_sha: request.head.to_string(),
        source_refs: refs,
        prerequisites,
        sha256,
        cleanup_owner: "controller",
        // The controller tempdir is removed as soon as the transfer finishes.
        cleanup_ttl: "PT0S",
    }
}

/// Runner-side bare repository that accumulates every transferred closure for
/// one source remote. It lives beside the workspaces it seeds, so a later
/// transfer of the same repository only carries commits the runner lacks.
pub(crate) fn git_object_cache_path(remote_path: &str, remote_url: &str) -> String {
    // GitHub's SSH and HTTPS spellings identify the same case-insensitive
    // repository. Keep the URL used for transport and provenance unchanged.
    let canonical = homeboy_core::git::release_download::parse_github_url(remote_url)
        .filter(|repo| repo.host == "github.com")
        .map(|repo| {
            format!(
                "https://github.com/{}/{}.git",
                repo.owner.to_ascii_lowercase(),
                repo.repo.to_ascii_lowercase()
            )
        });
    let key = homeboy_engine_primitives::content_hash::sha256_hex(
        canonical.as_deref().unwrap_or(remote_url).as_bytes(),
    );
    format!(
        "{}/{GIT_OBJECT_CACHE_DIR}/{}.git",
        super::util::parent_remote_path(remote_path),
        &key[..16]
    )
}

const GIT_OBJECT_CACHE_DIR: &str = ".homeboy-git-cache";
/// Bounds both the controller query and the runner-side cache refs.
pub(super) const GIT_OBJECT_CACHE_REF_LIMIT: usize = 64;

fn exact_commit_id(pin: &str) -> bool {
    matches!(pin.len(), 40 | 64) && pin.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn source_refs_covered_by_head(
    source: &Path,
    head: &str,
    refs: &[String],
    control: &WorkspaceControl,
) -> bool {
    refs.iter().all(|pin| {
        // Exact ancestor pins travel with HEAD. Named refs and other commits
        // still need the regular bundle path.
        exact_commit_id(pin)
            && control
                .output(
                    homeboy_core::git::git_command(
                        source,
                        &["merge-base", "--is-ancestor", pin, head],
                        &[],
                    )
                    .env("GIT_NO_LAZY_FETCH", "1"),
                    "check cached workspace source pin",
                )
                .is_ok_and(|output| output.status.success())
    })
}

/// Commits in the runner cache that the controller can exclude from a bundle.
///
/// An exclusion must exist locally, and must not already contain `HEAD`:
/// excluding a descendant would leave nothing to bundle. Every other cached
/// commit is safe to exclude, ancestor or not, because Git bundles only the
/// objects unreachable from the exclusions and records the boundary commits as
/// prerequisites the cache is known to hold. An unreachable or empty cache
/// yields no exclusions and a complete transfer.
///
/// Two processes answer this for the whole cache: one lists the cached commits
/// known locally, one lists the commits descending from `HEAD` on their
/// ancestry paths. A failed query yields a complete transfer.
pub(crate) fn bundle_prerequisites(
    local_path: &Path,
    head: &str,
    cached: &[String],
    control: &WorkspaceControl,
) -> Result<Vec<String>> {
    if cached.is_empty() {
        return Ok(Vec::new());
    }
    let commits = |leading: &[&str], action: &str| -> Result<Option<Vec<String>>> {
        let output = control.output_exact(
            &mut homeboy_core::git::git_command(
                local_path.as_ref(),
                &[
                    &["rev-list"][..],
                    leading,
                    &["--ignore-missing"][..],
                    &cached.iter().map(String::as_str).collect::<Vec<_>>(),
                ]
                .concat(),
                &[],
            )
            .env("GIT_NO_LAZY_FETCH", "1"),
            action,
        )?;
        Ok(output.status.success().then(|| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::to_string)
                .collect()
        }))
    };
    let Some(present) = commits(
        &["--no-walk=unsorted"],
        "list cached git commits known locally",
    )?
    else {
        return Ok(Vec::new());
    };
    let exclude_head = format!("^{head}");
    let Some(contain_head) = commits(
        &["--ancestry-path", &exclude_head],
        "list cached git commits containing HEAD",
    )?
    else {
        return Ok(Vec::new());
    };
    let mut prerequisites: Vec<String> = Vec::new();
    for commit in present {
        if commit != head && !contain_head.contains(&commit) && !prerequisites.contains(&commit) {
            prerequisites.push(commit);
        }
    }
    Ok(prerequisites)
}

fn retry_cached_commits(
    runner: &Runner,
    object_cache: &str,
    control: &WorkspaceControl,
) -> Result<Option<Vec<String>>> {
    const STEP: &str = "stage.lab.source_materialization.runner_inventory";
    for attempt in 1..=2 {
        let started = std::time::Instant::now();
        match super::control::materialization_step(STEP, attempt > 1, || {
            cached_commits(Some(runner), object_cache, control)
        }) {
            Ok(commits) => return Ok(Some(commits)),
            Err(error) if control.checkpoint().is_err() => return Err(error),
            Err(error) => super::control::record_materialization_retry(
                STEP,
                attempt,
                &error,
                started.elapsed(),
            ),
        }
    }
    Ok(None)
}

/// The commits the runner's object cache records, newest first. Only a
/// missing cache or a successful empty listing supplies an empty inventory.
pub(super) fn cached_commits(
    runner: Option<&Runner>,
    object_cache: &str,
    control: &WorkspaceControl,
) -> Result<Vec<String>> {
    let list = format!(
        r#"cache={cache}
if [ ! -e "$cache" ] && [ ! -L "$cache" ]; then
    # Check the nearest existing ancestor before treating the path as absent.
    parent=${{cache%/*}}
    while [ -n "$parent" ] && [ ! -e "$parent" ] && [ ! -L "$parent" ]; do
        parent=${{parent%/*}}
    done
    if [ ! -d "${{parent:-/}}" ] || [ ! -x "${{parent:-/}}" ]; then
        printf 'Cannot inspect git object cache: %s\n' "$cache" >&2
        exit 1
    fi
    exit 0
fi
GIT_NO_LAZY_FETCH=1 git --git-dir="$cache" for-each-ref --sort=-committerdate --count={GIT_OBJECT_CACHE_REF_LIMIT} --format='%(objectname)' refs/homeboy/"#,
        cache = posix_quote_arg(object_cache),
    );
    let command = match runner {
        Some(runner) => super::util::shell_command_for_runner(runner, &list)?,
        None => list,
    };
    let action = "list runner git object cache";
    let output = control.output(Command::new("sh").args(["-c", &command]), action)?;
    let tips = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|commit| exact_commit_id(commit))
        .map(str::to_owned)
        .collect();
    super::util::shell_output_failure(output, action)?;
    Ok(tips)
}

/// Commits named by the bundle's non-`HEAD` refs, which the runner workspace
/// must still contain once it stops borrowing from the object cache.
pub(super) fn bundled_ref_commits(
    local_path: &Path,
    refs: &[String],
    control: &WorkspaceControl,
) -> Result<Vec<String>> {
    let mut commits = Vec::new();
    for git_ref in refs.iter().filter(|git_ref| git_ref.as_str() != "HEAD") {
        let commit = control.read_git_evidence(
            local_path,
            &[
                "rev-parse",
                "--verify",
                "-q",
                &format!("{git_ref}^{{commit}}"),
            ],
        )?;
        if !commits.contains(&commit) {
            commits.push(commit);
        }
    }
    Ok(commits)
}

/// Run `git bundle create` for `refs`, excluding `prerequisites`, and return
/// the finished child for the caller to judge with its own action context.
///
/// A bundle with prerequisites is a thin pack: `pack-objects --thin` reads the
/// prerequisite boundary trees' blobs at every path it sends, as delta bases.
/// In a partial clone those old blobs are usually promised, not present, and
/// with lazy fetching disabled `git bundle create` dies on the first one. The
/// bases are hydrated first in one batched promisor fetch.
pub(super) fn create_controller_bundle(
    cwd: &Path,
    bundle: &Path,
    refs: &[String],
    prerequisites: &[String],
    action: &str,
    control: &WorkspaceControl,
) -> Result<std::process::Output> {
    hydrate_thin_bundle_bases(cwd, refs, prerequisites, control)?;
    // A raw SHA has no advertised name in a bundle. Give it one so a
    // missing side pin can travel even when HEAD is already on the runner.
    let mut pins = TemporaryBundlePins {
        cwd,
        refs: Vec::new(),
    };
    let mut named_refs = Vec::with_capacity(refs.len());
    for reference in refs {
        if exact_commit_id(reference) {
            let pin = format!("refs/homeboy/bundle-pins/{}", uuid::Uuid::new_v4());
            control.read_git_evidence(cwd, &["update-ref", &pin, reference])?;
            pins.refs.push(pin.clone());
            named_refs.push(pin);
        } else {
            named_refs.push(reference.clone());
        }
    }
    control.output(
        &mut bundle_create_command(cwd, bundle, &named_refs, prerequisites),
        action,
    )
}

struct TemporaryBundlePins<'a> {
    cwd: &'a Path,
    refs: Vec<String>,
}

impl Drop for TemporaryBundlePins<'_> {
    fn drop(&mut self) {
        for pin in &self.refs {
            let _ = Command::new("git")
                .current_dir(self.cwd)
                .args(["update-ref", "-d", pin])
                .output();
        }
    }
}

/// Fetch the promised blobs `pack-objects --thin` will read as delta bases:
/// the blobs in each prerequisite boundary tree at a path the bundle sends.
/// Any failed probe leaves hydration to `git bundle create`, whose failure the
/// caller reports with full command evidence.
fn hydrate_thin_bundle_bases(
    local_path: &Path,
    refs: &[String],
    prerequisites: &[String],
    control: &WorkspaceControl,
) -> Result<()> {
    if prerequisites.is_empty() {
        return Ok(());
    }
    let Some(remote) = promisor_remote(local_path, control)? else {
        return Ok(());
    };
    let range: Vec<String> = refs
        .iter()
        .cloned()
        .chain(prerequisites.iter().map(|commit| format!("^{commit}")))
        .collect();
    let git_lines = |args: &[&str], action: &str| -> Result<Option<Vec<String>>> {
        let output = control.output_exact(
            &mut homeboy_core::git::git_command(local_path, args, &[])
                .env("GIT_NO_LAZY_FETCH", "1"),
            action,
        )?;
        Ok(output.status.success().then(|| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::to_string)
                .collect()
        }))
    };
    let range_args = range.iter().map(String::as_str).collect::<Vec<_>>();
    let Some(boundary) = git_lines(
        &[&["rev-list", "--boundary"][..], &range_args].concat(),
        "list git bundle prerequisite boundary",
    )?
    else {
        return Ok(());
    };
    let boundary: Vec<String> = boundary
        .iter()
        .filter_map(|line| line.strip_prefix('-'))
        .map(str::to_string)
        .collect();
    if boundary.is_empty() {
        return Ok(());
    }
    let Some(sent) = git_lines(
        &[
            &["rev-list", "--objects", "--missing=allow-promisor"][..],
            &range_args,
        ]
        .concat(),
        "list git bundle object paths",
    )?
    else {
        return Ok(());
    };
    let sent_paths: std::collections::HashSet<&str> = sent
        .iter()
        .filter_map(|line| line.split_once(' ').map(|(_, path)| path))
        .filter(|path| !path.is_empty())
        .collect();
    let mut candidates = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for commit in &boundary {
        control.checkpoint()?;
        let Some(entries) = git_lines(
            &["ls-tree", "-r", commit.as_str()],
            "list git bundle prerequisite tree",
        )?
        else {
            return Ok(());
        };
        for entry in &entries {
            let Some((meta, path)) = entry.split_once('\t') else {
                continue;
            };
            let mut fields = meta.split_whitespace();
            let (Some(_mode), Some("blob"), Some(oid)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if sent_paths.contains(path) && seen.insert(oid.to_string()) {
                candidates.push(oid.to_string());
            }
        }
    }
    if candidates.is_empty() {
        return Ok(());
    }
    let mut input = tempfile::NamedTempFile::new()
        .map_err(|error| Error::internal_io(error.to_string(), None))?;
    {
        use std::io::Write as _;
        input
            .write_all(format!("{}\n", candidates.join("\n")).as_bytes())
            .map_err(|error| Error::internal_io(error.to_string(), None))?;
    }
    let output = control.output_with_stdin(
        &mut homeboy_core::git::git_command(
            local_path,
            &["cat-file", "--batch-check=%(objectname)"],
            &[],
        )
        .env("GIT_NO_LAZY_FETCH", "1"),
        input
            .reopen()
            .map_err(|error| Error::internal_io(error.to_string(), None))?,
        "probe git bundle delta bases",
    )?;
    if !output.status.success() {
        return Ok(());
    }
    let missing: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_suffix(" missing"))
        .map(str::to_string)
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    // A refused batched fetch is not fatal here: `git bundle create` reports
    // any base it still cannot read. Cancellation and deadlines still stop.
    match fetch_promisor_objects(local_path, &remote, &missing, control) {
        Err(error) if error.details["workspace_sync"].is_object() => Err(error),
        _ => Ok(()),
    }
}

fn bundle_create_command(
    cwd: &Path,
    bundle: &Path,
    refs: &[String],
    prerequisites: &[String],
) -> Command {
    use std::ffi::OsString;
    let mut args = homeboy_core::git::bounded_pack_args([
        OsString::from("bundle"),
        OsString::from("create"),
        bundle.into(),
    ]);
    args.extend(refs.iter().map(OsString::from));
    args.extend(
        prerequisites
            .iter()
            .map(|commit| OsString::from(format!("^{commit}"))),
    );
    homeboy_core::git::git_command(cwd, &args, &[("GIT_NO_LAZY_FETCH".into(), "1".into())])
}

const BUNDLE_BUILD: &str = "stage.lab.source_materialization.bundle_build";
const BUNDLE_CLOSURE: &str = "stage.lab.source_materialization.bundle_object_closure";
const APPLY_BUNDLE: &str = "stage.lab.source_materialization.transfer_apply_verify";

fn transfer_git_bundle(
    runner: &Runner,
    request: &ControllerGitBundleMaterializationRequest<'_>,
    bundle_path: &Path,
    refs: &[String],
    prerequisites: &[String],
    object_cache: &str,
    control: &WorkspaceControl,
) -> Result<(String, u64)> {
    super::control::materialization_step(BUNDLE_CLOSURE, false, || {
        hydrate_controller_bundle_range(request.local_path, refs, prerequisites, control)
    })?;
    let build_step = if prerequisites.is_empty() {
        BUNDLE_BUILD
    } else {
        "stage.lab.source_materialization.delta_bundle_build"
    };
    super::control::materialization_step(build_step, false, || {
        let output = create_controller_bundle(
            request.local_path,
            bundle_path,
            refs,
            prerequisites,
            "create git bundle",
            control,
        )?;
        super::util::shell_output_failure(output, "create git bundle")
    })?;
    let sha256 = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
        .time::<_, homeboy_core::Error>(
        "stage.lab.source_materialization.bundle_hash",
        || super::snapshot::snapshot_file_sha256(bundle_path, control),
    )?;
    let retain = bundled_ref_commits(request.local_path, refs, control)?;

    let install_command = git_bundle_install_command(
        request.remote_path,
        request.head,
        request.branch,
        request.remote_url,
        request.changed_since_base,
        request.allow_dirty_lab_workspace,
        BundleTransfer {
            sha256: &sha256,
            object_cache,
            prerequisites,
            retain: &retain,
            metadata_only: request.metadata_only,
        },
    );
    let transfer_started = std::time::Instant::now();
    // Installation consumes the stream and verifies its digest on the runner;
    // these overlap and cannot honestly be reported as separate wall times.
    super::control::materialization_step(APPLY_BUNDLE, control.materialization_retried(), || {
        match runner.kind {
            RunnerKind::Local => materialize_git_bundle_piped_controlled(
                bundle_path,
                &format!("sh -c {}", posix_quote_arg(&install_command)),
                "materialize local git bundle workspace",
                control,
            ),
            RunnerKind::Ssh => {
                let (_server, client) = ssh_client_for_runner(runner)?;
                if client.is_local {
                    materialize_git_bundle_piped_controlled(
                        bundle_path,
                        &format!("sh -c {}", posix_quote_arg(&install_command)),
                        "materialize local git bundle workspace",
                        control,
                    )
                } else {
                    let remote = format!("{}@{}", client.user, client.host);
                    let target = format!(
                        "ssh {ssh_args} {remote} {remote_command}",
                        ssh_args = ssh_args(&client),
                        remote = posix_quote_arg(&remote),
                        remote_command = posix_quote_arg(&install_command),
                    );
                    materialize_git_bundle_piped_controlled(
                        bundle_path,
                        &target,
                        "materialize SSH git bundle workspace",
                        control,
                    )
                }
            }
        }
    })?;
    let bytes = std::fs::metadata(bundle_path).map_or(0, |metadata| metadata.len());
    if bytes > 0 {
        record_bundle_throughput(runner, bytes, transfer_started.elapsed());
    }
    Ok((sha256, bytes))
}

pub(super) fn record_bundle_throughput(runner: &Runner, bytes: u64, elapsed: std::time::Duration) {
    // Small transfers mostly measure setup and checkout latency, not the link.
    if bytes < 8_000_000 || runner.kind != RunnerKind::Ssh || elapsed.is_zero() {
        return;
    }
    if let Some(path) = bundle_throughput_path(&runner.id) {
        let rate = (bytes as f64 / elapsed.as_secs_f64()) as u64;
        let _ = homeboy_engine_primitives::local_files::write_file_atomic(
            &path,
            rate.max(1).to_string(),
            "record Lab bundle throughput",
        );
    }
}

fn bundle_throughput_path(runner: &str) -> Option<std::path::PathBuf> {
    let roots = homeboy_core::paths::PathRoots::from_environment().ok()?;
    let key = homeboy_engine_primitives::content_hash::sha256_hex(runner.as_bytes());
    Some(roots.data().join(format!("lab-bundle-throughput-{key}")))
}

pub(super) fn observed_bundle_throughput(runner: &str) -> Option<u64> {
    std::fs::read_to_string(bundle_throughput_path(runner)?)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|rate| *rate > 0)
}

/// Resolve the exact object closure locally before `git bundle` can invoke a
/// promisor remote itself. The controller is the only participant allowed to
/// use the source checkout's authenticated transport.
#[cfg(test)]
pub(super) fn hydrate_controller_bundle_objects(local_path: &Path, refs: &[String]) -> Result<()> {
    hydrate_controller_bundle_range(local_path, refs, &[], &WorkspaceControl::default())
}

pub(super) fn hydrate_controller_bundle_range(
    local_path: &Path,
    refs: &[String],
    prerequisites: &[String],
    control: &WorkspaceControl,
) -> Result<()> {
    control.checkpoint()?;
    if prerequisites.is_empty() {
        repair_controller_bundle_commit_closure(local_path, refs, control)?;
    }
    let range: Vec<String> = refs
        .iter()
        .cloned()
        .chain(prerequisites.iter().map(|sha| format!("^{sha}")))
        .collect();
    if let Some(remote) = promisor_remote(local_path, control)? {
        return hydrate_promisor_bundle_objects(local_path, &remote, &range, control);
    }
    if !prerequisites.is_empty() {
        // Bundle creation itself verifies the outgoing closure for full clones.
        return Ok(());
    }
    // Spool the complete closure in owned scratch, retaining the producer's
    // precise failure identity without an uncancellable pipe-copy or an
    // object-list-sized in-memory allocation.
    let objects = tempfile::NamedTempFile::new().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("list git bundle objects".to_string()),
        )
    })?;
    let output = control.output_to_file(
        &mut homeboy_core::git::git_command(
            local_path.as_ref(),
            &[
                &[
                    "-c",
                    "core.commitGraph=false",
                    "rev-list",
                    "--objects",
                    "--no-object-names",
                ][..],
                &refs.iter().map(String::as_str).collect::<Vec<_>>(),
            ]
            .concat(),
            &[],
        ),
        objects
            .reopen()
            .map_err(|error| Error::internal_io(error.to_string(), None))?,
        "list git bundle objects",
    )?;
    if !output.status.success() {
        return controller_bundle_failure(
            local_path,
            refs,
            "list git bundle objects",
            output.status.code(),
            control,
        );
    }
    let script = format!(
        "git -C {} cat-file --batch-check < {} >/dev/null",
        posix_quote_arg(&local_path.display().to_string()),
        posix_quote_arg(&objects.path().display().to_string())
    );
    let output = control.output(
        Command::new("bash").args(["-o", "pipefail", "-c", &script]),
        "hydrate git bundle objects",
    )?;
    if output.status.success() {
        Ok(())
    } else {
        controller_bundle_failure(
            local_path,
            refs,
            "hydrate git bundle objects",
            output.status.code(),
            control,
        )
    }
}

/// Hydrate a partial clone's bundle closure with one batched fetch.
///
/// Piping the closure into `git cat-file --batch-check` made Git lazy-fetch
/// each missing blob separately: one network round trip and one tiny promisor
/// pack per object. Repeated stagings of a blob:none checkout grew the
/// controller's store past 20,000 packs, which then made every later object
/// walk crawl. Instead, list the missing objects without lazy fetching and
/// fetch exactly those ids in one request, the same shape as Git's own
/// promisor fetch. One staging adds at most one pack, and the porcelain fetch
/// runs Git's automatic maintenance, which consolidates packs over time.
fn hydrate_promisor_bundle_objects(
    local_path: &Path,
    remote: &str,
    refs: &[String],
    control: &WorkspaceControl,
) -> Result<()> {
    let missing = all_missing_promisor_objects(local_path, refs, control)?;
    if missing.is_empty() {
        return Ok(());
    }
    let batched_failure = match fetch_promisor_objects(local_path, remote, &missing, control) {
        Ok(()) => None,
        Err(error) if error.details["workspace_sync"].is_object() => return Err(error),
        Err(error) => Some(
            error.details["git_exit_status"]
                .as_i64()
                .map(|value| value as i32),
        ),
    };

    // Recheck the same range. Walking each ref alone would drop the
    // prerequisite exclusions and report history the runner already caches.
    if batched_failure.is_none()
        && all_missing_promisor_objects(local_path, refs, control)?.is_empty()
    {
        return Ok(());
    }

    // The batched fetch failed or left required objects unavailable (a
    // server that refuses bare object-id wants, a transient transport loss).
    // Repair once with a full, unfiltered transfer of the requested refs'
    // closure before failing the gate it would otherwise abandon (#18121).
    let repair = repair_promisor_closure_unfiltered(local_path, remote, refs, control)?;
    // A probe that cannot walk the closure (its commits are absent) is no
    // evidence of completeness; report the originally missing objects.
    let mut still_missing = match all_missing_promisor_objects(local_path, refs, control) {
        Ok(still_missing) if still_missing.is_empty() => return Ok(()),
        Ok(still_missing) => still_missing,
        Err(error) if error.details["workspace_sync"].is_object() => return Err(error),
        Err(_) => missing,
    };
    still_missing.truncate(MISSING_PROMISOR_OBJECT_DIAGNOSTIC_LIMIT);
    let (operation, exit_status) = match batched_failure {
        Some(exit_status) => (
            "batched fetch of required promisor objects failed",
            exit_status,
        ),
        None => (
            "hydrate git bundle objects completed with required promisor objects still unavailable",
            None,
        ),
    };
    let mut error = controller_object_closure_error(
        format!(
            "{operation}, and the unfiltered repair fetch ({}) did not complete the closure",
            if repair.fetched_refs.is_empty() {
                "no requested ref was fetchable".to_string()
            } else {
                format!("fetched {}", repair.fetched_refs.join(", "))
            }
        ),
        exit_status,
        local_path,
        remote,
        refs,
        &still_missing,
    );
    error.details["repair_attempt"] = serde_json::json!({
        "operation": "unfiltered refetch of requested refs",
        "fetched_refs": repair.fetched_refs,
        "failed_refs": repair.failed_refs,
    });
    Err(error)
}

/// The outcome of [`repair_promisor_closure_unfiltered`].
struct PromisorRepair {
    fetched_refs: Vec<String>,
    failed_refs: Vec<serde_json::Value>,
}

/// Refetch each requested ref without the partial-clone filter, so the remote
/// sends the ref's whole closure even when it refuses explicit object-id
/// wants. `--refetch` ignores local haves (the commits are present; their
/// blobs are not). Refs the remote cannot serve, such as an unpushed local
/// commit whose closure is already local, are skipped and recorded.
fn repair_promisor_closure_unfiltered(
    local_path: &Path,
    remote: &str,
    refs: &[String],
    control: &WorkspaceControl,
) -> Result<PromisorRepair> {
    let mut repair = PromisorRepair {
        fetched_refs: Vec::new(),
        failed_refs: Vec::new(),
    };
    for git_ref in refs {
        control.checkpoint()?;
        // Skip only a ref whose closure is known complete; an unwalkable one
        // is exactly what the repair is for.
        if missing_promisor_objects(local_path, std::slice::from_ref(git_ref), control)
            .is_ok_and(|missing| missing.is_empty())
        {
            continue;
        }
        let args = [
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--recurse-submodules=no",
            "--no-filter",
            "--refetch",
            remote,
            git_ref.as_str(),
        ];
        let mut process = homeboy_core::git::git_command(local_path, &args, &[]);
        let output = control.output(
            &mut process,
            "repair promisor objects with unfiltered fetch",
        )?;
        if output.status.success() {
            repair.fetched_refs.push(git_ref.clone());
        } else {
            repair.failed_refs.push(serde_json::json!({
                "ref": git_ref,
                "git_exit_status": output.status.code(),
            }));
        }
    }
    Ok(repair)
}

/// Every object id in `refs`' closure that is absent locally, listed without
/// triggering lazy fetches. Unbounded, unlike the diagnostic probe.
fn all_missing_promisor_objects(
    local_path: &Path,
    refs: &[String],
    control: &WorkspaceControl,
) -> Result<Vec<String>> {
    let output = control.output_exact(
        &mut homeboy_core::git::git_command(
            local_path.as_ref(),
            &[
                &[
                    "-c",
                    "core.commitGraph=false",
                    "rev-list",
                    "--objects",
                    "--no-object-names",
                    "--missing=print",
                ][..],
                &refs.iter().map(String::as_str).collect::<Vec<_>>(),
            ]
            .concat(),
            &[],
        )
        .env("GIT_NO_LAZY_FETCH", "1"),
        "list missing git bundle objects",
    )?;
    if !output.status.success() {
        return Err(git_command_failure(
            "list missing git bundle objects",
            output.status.code(),
        ));
    }

    let mut seen = std::collections::HashSet::new();
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix('?'))
        .filter(|object_id| seen.insert((*object_id).to_string()))
        .map(str::to_string)
        .collect())
}

/// Fetch explicit object ids from the promisor remote in one request.
/// Mirrors Git's own lazy-fetch invocation (noop negotiation, no tags, no
/// FETCH_HEAD) for the whole set at once. The transport's output stays out of
/// errors because it can carry credentials or remote details.
fn fetch_promisor_objects(
    local_path: &Path,
    remote: &str,
    object_ids: &[String],
    control: &WorkspaceControl,
) -> Result<()> {
    use std::io::Write as _;

    control.checkpoint()?;
    let mut input = tempfile::NamedTempFile::new()
        .map_err(|error| Error::internal_io(error.to_string(), None))?;
    for object in object_ids {
        control.checkpoint()?;
        writeln!(input, "{object}").map_err(|error| Error::internal_io(error.to_string(), None))?;
    }
    let args = [
        "-c",
        "fetch.negotiationAlgorithm=noop",
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "--recurse-submodules=no",
        "--filter=blob:none",
        "--stdin",
        remote,
    ];
    let mut process = homeboy_core::git::git_command(local_path, &args, &[]);
    let output = control.output_with_stdin(
        &mut process,
        input
            .reopen()
            .map_err(|error| Error::internal_io(error.to_string(), None))?,
        "fetch promisor objects",
    )?;
    if output.status.success() {
        Ok(())
    } else {
        Err(git_command_failure(
            "fetch promisor objects",
            output.status.code(),
        ))
    }
}

fn repair_controller_bundle_commit_closure(
    local_path: &Path,
    refs: &[String],
    control: &WorkspaceControl,
) -> Result<()> {
    if let Some(remote) = promisor_remote(local_path, control)? {
        refetch_controller_bundle_commits(local_path, &remote, refs, control)?;
    }
    Ok(())
}

/// Rebuild the selected commit and tree closure before asking Git to walk it.
/// A commit graph can retain entries for promisor objects that are no longer in
/// the local object database, in which case `rev-list` cannot trigger its own
/// lazy fetch.
fn refetch_controller_bundle_commits(
    local_path: &Path,
    remote: &str,
    refs: &[String],
    control: &WorkspaceControl,
) -> Result<()> {
    // Only fetch refs whose local object closure is actually incomplete. A
    // changed-scope run selects the clean worktree HEAD alongside the resolved
    // base, but that HEAD can be a new *local-only* commit that was never pushed
    // (#8309). The promisor remote cannot serve it — `git fetch <remote> <sha>`
    // fails with "upload-pack: not our ref <sha>" — and it does not need to,
    // because a locally-authored commit is already fully present. Fetching only
    // the refs with missing objects hydrates the promised base/ancestry closure
    // through the promisor transport while leaving fully-local commits alone.
    let mut incomplete_refs = Vec::new();
    for git_ref in refs {
        control.checkpoint()?;
        if !missing_promisor_objects(local_path, &[git_ref.clone()], control)?.is_empty() {
            incomplete_refs.push(git_ref.clone());
        }
    }

    if incomplete_refs.is_empty() {
        return Ok(());
    }

    // Fetch only the closure of the requested refs. `--refetch` was used here to
    // reapply the partial-clone filter, but it "fetches all objects as a fresh
    // clone would" (git-fetch(1)), re-pulling objects reachable from unrelated
    // refs the server happens to pack alongside the requested ones. That
    // over-fetch is non-deterministic and violated the changed-scope contract
    // that the controller must hydrate only the promised base/head closure.
    // Naming the exact refs completes their closure through the promisor
    // transport without re-fetching unrelated history.
    let mut args = vec!["fetch", "--no-tags", "--filter=blob:none", remote];
    args.extend(incomplete_refs.iter().map(String::as_str));
    let mut process = homeboy_core::git::git_command(local_path, &args, &[]);
    let output = control.output(&mut process, "refetch controller git bundle commits")?;
    if output.status.success() {
        return Ok(());
    }

    // `incomplete_refs` was derived from explicit missing-object probe output
    // in a promisor-configured checkout. The transport result itself stays out
    // of provenance: it may contain credentials or remote implementation data.
    let missing = missing_promisor_objects(local_path, refs, control).unwrap_or_default();
    control.checkpoint()?;
    Err(controller_object_closure_error(
        "refetch controller git bundle commits failed while required promisor objects remained unavailable",
        output.status.code(),
        local_path,
        remote,
        refs,
        &missing,
    ))
}

fn controller_bundle_failure(
    local_path: &Path,
    refs: &[String],
    action: &str,
    exit_status: Option<i32>,
    control: &WorkspaceControl,
) -> Result<()> {
    match missing_promisor_objects(local_path, refs, control).map(|missing| !missing.is_empty()) {
        Ok(true) => {
            let remote = promisor_remote(local_path, control)?.unwrap_or_default();
            let missing = missing_promisor_objects(local_path, refs, control)?;
            Err(controller_object_closure_error(
                format!("{action} failed while required promisor objects remained unavailable"),
                exit_status,
                local_path,
                &remote,
                refs,
                &missing,
            ))
        }
        // Preserve the operation that actually failed. A probe failure is not
        // evidence that this checkout has a missing promisor-object closure.
        Ok(false) | Err(_) => Err(git_command_failure(action, exit_status)),
    }
}

fn controller_object_closure_error(
    message: impl Into<String>,
    exit_status: Option<i32>,
    local_path: &Path,
    remote: &str,
    refs: &[String],
    missing: &[String],
) -> Error {
    let repair_command = format!(
        "git -C {} fetch --no-tags --filter=blob:none {} {}",
        posix_quote_arg(&local_path.display().to_string()),
        posix_quote_arg(remote),
        refs.iter()
            .map(|git_ref| posix_quote_arg(git_ref))
            .collect::<Vec<_>>()
            .join(" "),
    );
    let mut error = Error::internal_unexpected(format!(
        "{} in controller checkout `{}`; repair the controller checkout with `{repair_command}`",
        message.into(),
        local_path.display()
    ));
    error.details = serde_json::json!({
        "reason": "controller_git_object_closure_unavailable",
        "local_path": local_path.display().to_string(),
        "promisor_remote": remote,
        "git_exit_status": exit_status,
        "missing_object_ids": missing,
        "repair_command": repair_command,
    });
    error
}

fn git_command_failure(action: &str, exit_status: Option<i32>) -> Error {
    let mut error = Error::internal_unexpected(format!(
        "{action} failed while resolving the controller object closure"
    ));
    error.details = serde_json::json!({ "git_exit_status": exit_status });
    error
}

/// Report whether `git_ref`'s local object closure is missing any objects.
///
/// Walks the ref with lazy fetching disabled so a partial clone *reports* absent
/// promisor objects instead of silently fetching them. A ref that is fully
/// present locally (e.g. a new local-only commit that was never pushed) reports
/// no missing objects and must not be requested from the promisor remote, which
/// cannot serve an unpushed commit. A ref that cannot be resolved at all (its
/// tip commit is itself absent) is treated as incomplete so the promisor fetch
/// can attempt to hydrate it.
#[cfg(test)]
pub(super) fn ref_has_missing_objects(local_path: &Path, git_ref: &str) -> Result<bool> {
    Ok(!missing_promisor_objects(
        local_path,
        &[git_ref.to_string()],
        &WorkspaceControl::default(),
    )?
    .is_empty())
}

const MISSING_PROMISOR_OBJECT_DIAGNOSTIC_LIMIT: usize = 8;

/// Return a bounded list of missing promised objects without allowing Git to
/// hydrate them. The list is diagnostic only; closure hydration remains the
/// controller's responsibility.
fn missing_promisor_objects(
    local_path: &Path,
    refs: &[String],
    control: &WorkspaceControl,
) -> Result<Vec<String>> {
    if promisor_remote(local_path, control)?.is_none() {
        return Ok(Vec::new());
    }

    let mut missing = Vec::new();
    for git_ref in refs {
        let output = control.output_exact(
            &mut homeboy_core::git::git_command(
                local_path.as_ref(),
                &[
                    &[
                        "-c",
                        "core.commitGraph=false",
                        "rev-list",
                        "--objects",
                        "--no-object-names",
                        "--missing=print",
                    ][..],
                    &[git_ref.as_str()][..],
                ]
                .concat(),
                &[],
            )
            .env("GIT_NO_LAZY_FETCH", "1"),
            "probe controller bundle ref objects",
        )?;

        if !output.status.success() {
            return Err(git_command_failure(
                "probe controller bundle ref objects",
                output.status.code(),
            ));
        }

        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Some(object_id) = line.strip_prefix('?') else {
                continue;
            };
            if missing.len() == MISSING_PROMISOR_OBJECT_DIAGNOSTIC_LIMIT {
                return Ok(missing);
            }
            missing.push(object_id.to_string());
        }
    }

    Ok(missing)
}

fn promisor_remote(local_path: &Path, control: &WorkspaceControl) -> Result<Option<String>> {
    let output = control.output_exact(
        &mut homeboy_core::git::git_command(
            local_path.as_ref(),
            &["config", "--get-regexp", r"^remote\..*\.promisor$"],
            &[],
        ),
        "read git promisor remote",
    )?;
    if !output.status.success() {
        return Ok(None);
    }

    let remote = String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(char::is_whitespace)?;
            if value.trim() != "true" {
                return None;
            }
            key.strip_prefix("remote.")?.strip_suffix(".promisor")
        })
        .map(str::to_string);
    Ok(remote)
}

pub(super) fn controller_bundle_refs(
    head: &str,
    changed_since_base: Option<&str>,
    git_fetch_refs: &[String],
) -> Vec<String> {
    let mut refs = vec![head.to_string()];
    if let Some(base) = changed_since_base {
        push_unique_bundle_ref(&mut refs, base);
    }
    for git_ref in git_fetch_refs {
        // A fetch refspec may name a destination for runner-side fetches. A
        // bundle only needs its controller-local source ref.
        let source_ref = git_ref
            .trim_start_matches('+')
            .split_once(':')
            .map_or(git_ref.as_str(), |(source, _)| source);
        push_unique_bundle_ref(&mut refs, source_ref);
    }
    refs
}

fn push_unique_bundle_ref(refs: &mut Vec<String>, git_ref: &str) {
    if !git_ref.trim().is_empty() && !refs.iter().any(|existing| existing == git_ref) {
        refs.push(git_ref.to_string());
    }
}

pub(super) fn validate_controller_git_bundle_source(
    local_path: &Path,
    control: &WorkspaceControl,
) -> Result<()> {
    control.checkpoint()?;
    if !homeboy_core::git::is_shallow_repository(local_path)? {
        return Ok(());
    }

    Err(Error::validation_invalid_argument(
        "path",
        "controller-routed git workspace sync requires a full source checkout before creating a runner git bundle; the selected source checkout is shallow",
        Some(local_path.display().to_string()),
        Some(vec![
            format!(
                "Deepen the source checkout with `git -C {} fetch --unshallow` before retrying.",
                posix_quote_arg(&local_path.display().to_string())
            ),
            "Use a full clone for --source-path when upgrading runners with --method source."
                .to_string(),
            "Use snapshot workspace sync only when the remote command does not need Git history."
                .to_string(),
        ]),
    ))
}

fn materialize_git_bundle_piped_controlled(
    bundle_path: &Path,
    target_command: &str,
    action: &str,
    control: &WorkspaceControl,
) -> Result<()> {
    let command = format!(
        "cat {bundle} | {target_command}",
        bundle = posix_quote_arg(&bundle_path.display().to_string()),
        target_command = target_command,
    );
    control.shell(&command, action)
}

/// How one bundle relates to the runner's object cache.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BundleTransfer<'a> {
    pub metadata_only: bool,
    /// Digest the runner verifies before Git reads the transfer.
    pub sha256: &'a str,
    pub object_cache: &'a str,
    /// Cached commits excluded from the bundle; empty for a complete closure.
    pub prerequisites: &'a [String],
    /// Bundled non-`HEAD` commits the workspace must keep after it stops
    /// borrowing from the cache.
    pub retain: &'a [String],
}

pub(crate) fn git_bundle_install_command(
    remote_path: &str,
    head: &str,
    branch: Option<&str>,
    remote_url: &str,
    changed_since_base: Option<&str>,
    allow_dirty_lab_workspace: bool,
    transfer: BundleTransfer<'_>,
) -> String {
    WorkspaceMaterializer::new(remote_path)
        .metadata_only(transfer.metadata_only)
        .with_bundle_file(transfer.object_cache)
        .capture_owner()
        .op(WorkspaceMaterializationOperation::EnsureParent)
        .op(WorkspaceMaterializationOperation::CleanupOnExit(vec![
            "\"$tmp\"".to_string(),
            "\"$bundle\"".to_string(),
        ]))
        .op(WorkspaceMaterializationOperation::WriteStdinToBundle)
        .op(WorkspaceMaterializationOperation::VerifyBundleDigest(
            transfer.sha256.to_string(),
        ))
        .op(
            WorkspaceMaterializationOperation::RecordBundleInObjectCache {
                head: head.to_string(),
                ref_limit: GIT_OBJECT_CACHE_REF_LIMIT,
                required: !transfer.prerequisites.is_empty(),
            },
        )
        .op(if transfer.prerequisites.is_empty() {
            WorkspaceMaterializationOperation::CloneCompleteBundleToTemp
        } else {
            WorkspaceMaterializationOperation::CloneObjectCacheToTemp {
                commits: std::iter::once(head.to_string())
                    .chain(transfer.retain.iter().cloned())
                    .collect(),
            }
        })
        .finish_git_install(
            remote_url,
            head,
            branch,
            changed_since_base,
            allow_dirty_lab_workspace,
        )
}

/// Install `head` into a fresh workspace straight from the runner's object
/// cache. The workspace copies the closure, so it never depends on the cache.
pub(crate) fn git_object_cache_install_command(
    remote_path: &str,
    head: &str,
    branch: Option<&str>,
    remote_url: &str,
    changed_since_base: Option<&str>,
    allow_dirty_lab_workspace: bool,
    object_cache: &str,
    metadata_only: bool,
    retain: &[String],
) -> String {
    WorkspaceMaterializer::new(remote_path)
        .metadata_only(metadata_only)
        .with_bundle_file(object_cache)
        .capture_owner()
        .op(WorkspaceMaterializationOperation::EnsureParent)
        .op(WorkspaceMaterializationOperation::CleanupOnExit(vec![
            "\"$tmp\"".to_string(),
        ]))
        .op(WorkspaceMaterializationOperation::CloneObjectCacheToTemp {
            commits: std::iter::once(head.to_string())
                .chain(retain.iter().cloned())
                .collect(),
        })
        .finish_git_install(
            remote_url,
            head,
            branch,
            changed_since_base,
            allow_dirty_lab_workspace,
        )
}

impl WorkspaceMaterializer {
    fn finish_git_install(
        self,
        remote_url: &str,
        head: &str,
        branch: Option<&str>,
        changed_since_base: Option<&str>,
        allow_dirty_lab_workspace: bool,
    ) -> String {
        self.op(WorkspaceMaterializationOperation::SetGitOrigin(
            remote_url.to_string(),
        ))
        .op(WorkspaceMaterializationOperation::CheckoutGitRef {
            head: head.to_string(),
            branch: branch.map(str::to_string),
        })
        .op(WorkspaceMaterializationOperation::ResetAndCleanGit {
            head: head.to_string(),
        })
        .op(WorkspaceMaterializationOperation::GuardCleanGitWorkspace {
            allow_dirty: allow_dirty_lab_workspace,
        })
        .op(WorkspaceMaterializationOperation::AtomicReplaceTemp)
        .op(WorkspaceMaterializationOperation::VerifyGitBaseline {
            remote_url: remote_url.to_string(),
            head: head.to_string(),
            changed_since_base: changed_since_base.map(str::to_string),
        })
        .restore_owner()
        .command()
    }
}

#[cfg(test)]
pub(super) fn materialize_git_command(
    remote_path: &str,
    remote_url: &str,
    head: &str,
    branch: Option<&str>,
    changed_since_base: Option<&str>,
    git_fetch_refs: &[String],
    allow_dirty_lab_workspace: bool,
) -> String {
    WorkspaceMaterializer::new(remote_path)
        .capture_owner()
        .op(WorkspaceMaterializationOperation::EnsureParent)
        .op(WorkspaceMaterializationOperation::SyncGitCheckout {
            remote_url: remote_url.to_string(),
            head: head.to_string(),
            branch: branch.map(str::to_string),
            changed_since_base: changed_since_base.map(str::to_string),
            fetch_refs: git_fetch_refs.to_vec(),
            allow_dirty: allow_dirty_lab_workspace,
        })
        .op(WorkspaceMaterializationOperation::VerifyGitBaseline {
            remote_url: remote_url.to_string(),
            head: head.to_string(),
            changed_since_base: changed_since_base.map(str::to_string),
        })
        .restore_owner()
        .command()
}
