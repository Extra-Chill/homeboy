//! Gate-only Git materialization, using the source protocol's runner object
//! cache and a clean, never-executed base checkout. Jobs own their private view.
use super::super::types::ControllerGitBundleProvenance;
use super::protocol::{
    child_output, io, write_json, CommitRequest, CommitRoot, GitInstall, PlanRequest, PlanResponse,
    RootSummary, CONTRACT,
};
use super::protocol_controller::invoke;
use super::*;
use homeboy_agents::agent_task_gate::placement::LabGateRequest;
use homeboy_agents::agent_task_promotion::AgentTaskPromotionCandidate;
use homeboy_engine_primitives::phase_timing::{PhaseTimer, ResourceUsage};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::process::Command;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct GateTree {
    head: String,
    base: String,
    tree: String,
    origin: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct GateCheckout {
    base_created: bool,
    checkout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    copied_bytes: Option<u64>,
}

impl GateCheckout {
    pub(super) fn phase_measurement(&self) -> (Duration, Option<ResourceUsage>) {
        let usage = self.copied_bytes.map(|bytes| ResourceUsage {
            wall_ms: self.checkout_ms,
            io_write_bytes: Some(bytes),
            source: "gate_checkout_logical_copy".into(),
            estimated: true,
            ..Default::default()
        });
        (Duration::from_millis(self.checkout_ms), usage)
    }
}

impl GateTree {
    fn validate(&self, root: &RootSummary) -> Result<()> {
        validate_absolute_path("remote_path", &root.remote_path)?;
        if root.content_hash != self.tree
            || [&self.head, &self.base, &self.tree]
                .iter()
                .any(|sha| sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(io("invalid gate tree declaration"));
        }
        if root.object_cache
            != super::super::git::git_object_cache_path(&root.remote_path, &self.origin)
        {
            return Err(io("invalid gate object cache"));
        }
        Ok(())
    }

    fn commits(&self) -> Vec<&str> {
        if self.head == self.base {
            vec![&self.head]
        } else {
            vec![&self.head, &self.base]
        }
    }
}

pub(super) fn available_commits(
    cache: &str,
    gate: &GateTree,
    control: &WorkspaceControl,
) -> Vec<String> {
    gate.commits()
        .into_iter()
        .filter(|sha| {
            control
                .output(
                    homeboy_core::git::git_command(
                        Path::new(cache),
                        &["rev-parse", "--verify", &format!("{sha}^{{commit}}")],
                        &[],
                    )
                    .env("GIT_NO_LAZY_FETCH", "1"),
                    "inventory runner gate Git cache",
                )
                .is_ok_and(|output| {
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout).trim() == *sha
                })
        })
        .map(str::to_owned)
        .collect()
}

fn can_seed(origin: &str, runner_id: &str) -> bool {
    use crate::source_materialization::{
        validate_lab_stack_repository, validate_runner_git_materialization,
    };
    !origin.chars().any(char::is_whitespace)
        && validate_lab_stack_repository(origin, runner_id).is_ok()
        && validate_runner_git_materialization(origin, runner_id).is_ok()
}

pub(super) fn seed_cache(
    root: &RootSummary,
    gate: &GateTree,
    runner_id: &str,
    control: &WorkspaceControl,
) -> Result<Vec<String>> {
    gate.validate(root)?;
    let cached = available_commits(&root.object_cache, gate, control);
    if cached.len() == gate.commits().len() || !can_seed(&gate.origin, runner_id) {
        return Ok(cached);
    }
    let cache = Path::new(&root.object_cache);
    let _lock = lock_cache(cache, control)?;
    // Another gate may have seeded while this one was waiting for the lock.
    let mut cached = available_commits(&root.object_cache, gate, control);
    if cached.len() == gate.commits().len() {
        return Ok(cached);
    }
    init_cache(cache, control)?;
    // Check the destination after runner-local Git URL rewrites as well.
    if !control
        .read_git_evidence(cache, &["ls-remote", "--get-url", "--", &gate.origin])
        .is_ok_and(|origin| can_seed(&origin, runner_id))
    {
        return Ok(cached);
    }
    for (sha, name) in [(&gate.base, "gate-seed"), (&gate.head, "gate-seed-head")] {
        if cached.contains(sha) {
            continue;
        }
        let refspec = format!("+{sha}:refs/homeboy/{name}");
        let mut fetch = homeboy_core::git::git_command(
            cache,
            &[
                "-c",
                "gc.auto=0",
                "-c",
                "http.lowSpeedLimit=1",
                "-c",
                "http.lowSpeedTime=30",
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--",
                &gate.origin,
                &refspec,
            ],
            &[],
        );
        // Even after URL rewrites, do not let an origin select a local or
        // external protocol. Only runner-owned transport configuration applies.
        fetch
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("GIT_ALLOW_PROTOCOL", "https:ssh");
        // An unpushed commit or unavailable origin is normal here. Trust only
        // the subsequent inventory, not the fetch exit status.
        let _ = control.output(&mut fetch, "seed runner gate Git cache");
        control.checkpoint()?;
        cached = available_commits(&root.object_cache, gate, control);
        if gate.base == gate.head {
            break;
        }
    }
    Ok(cached)
}

fn lock_cache(cache: &Path, control: &WorkspaceControl) -> Result<fs::File> {
    let parent = cache
        .parent()
        .ok_or_else(|| io("gate cache has no parent"))?;
    fs::create_dir_all(parent).map_err(io)?;
    let lock = fs::File::create(cache.with_extension("gate-lock")).map_err(io)?;
    lock.lock().map_err(io)?;
    control.checkpoint()?;
    Ok(lock)
}

fn init_cache(cache: &Path, control: &WorkspaceControl) -> Result<()> {
    if !cache.is_dir() {
        let parent = cache
            .parent()
            .ok_or_else(|| io("gate cache has no parent"))?;
        let path = cache
            .to_str()
            .ok_or_else(|| io("invalid gate cache path"))?;
        control.read_git_evidence(parent, &["init", "--bare", path])?;
    }
    Ok(())
}

fn planned_tips(response: PlanResponse) -> Result<Vec<String>> {
    response
        .tips
        .into_iter()
        .next()
        .ok_or_else(|| io("missing gate plan root"))
}

/// Reuse the plan endpoint for the best-effort seed. Older gate runners
/// ignore the opt-in field and just return their unchanged inventory.
fn refresh_plan(
    runner: &Runner,
    directory: &Path,
    summary: &RootSummary,
    control: &WorkspaceControl,
) -> Result<Vec<String>> {
    write_json(
        &directory.join("plan.json"),
        &PlanRequest {
            lab_contract_version: CONTRACT,
            roots: vec![summary.clone()],
            gate_seed_runner_id: Some(runner.id.clone()),
            cook_probe: None,
        },
    )?;
    let response = serde_json::from_value(invoke(runner, directory, None, control)?).map_err(io)?;
    planned_tips(response)
}

/// `None` means this runner predates gate-tree support; no commit was sent.
/// Repositories with validation sibling inputs also keep the snapshot path.
pub(crate) fn sync_gate_tree(
    request: &LabGateRequest,
    cwd: &Path,
    run_id: &str,
    phase: &str,
    control: &WorkspaceControl,
) -> Result<Option<RunnerWorkspaceSyncOutput>> {
    let AgentTaskPromotionCandidate::Git { fingerprint } = &request.candidate else {
        return Ok(None);
    };
    control.checkpoint()?;
    let runner = load(&request.runner_id)?;
    let workspace_root = runner
        .workspace_root
        .as_deref()
        .ok_or_else(|| io("runner has no workspace root"))?;
    validate_absolute_path("workspace_root", workspace_root)?;
    let cwd = homeboy_core::git::repo_root(cwd)
        .ok_or_else(|| io("gate repository root is unavailable"))?;
    let mut timer = PhaseTimer::current();
    let Some((scratch, summary, gate)) =
        timer.time_live(format!("{phase}.prepare"), || -> Result<_> {
            let git = |args: &[&str]| control.read_git_evidence(&cwd, args);
            let lint_base = homeboy_agents::agent_task_gate::component_lint_base(&request.label);
            let base = request
                .environment
                .base_ref
                .as_ref()
                .map(|base| base.sha.as_str())
                .or(lint_base)
                .unwrap_or(&fingerprint.head);
            if lint_base.is_some_and(|lint| {
                lint != base || lint.len() != 40 || !lint.bytes().all(|b| b.is_ascii_hexdigit())
            }) {
                return Ok(None);
            }
            let gate = GateTree {
                head: git(&[
                    "rev-parse",
                    "--verify",
                    &format!("{}^{{commit}}", fingerprint.head),
                ])?,
                base: git(&["rev-parse", "--verify", &format!("{base}^{{commit}}")])?,
                tree: git(&[
                    "rev-parse",
                    "--verify",
                    &format!("{}^{{tree}}", fingerprint.tree),
                ])?,
                origin: git(&["config", "--get", "remote.origin.url"])
                    .unwrap_or_else(|_| "homeboy-controller-bundle".into()),
            };
            if gate.head != fingerprint.head || gate.tree != fingerprint.tree {
                return Err(io("gate fingerprint is not a pinned Git identity"));
            }
            if !control
                .output(
                    &mut homeboy_core::git::git_command(
                        &cwd,
                        &["merge-base", "--is-ancestor", &gate.base, &gate.head],
                        &[],
                    ),
                    "check gate base ancestry",
                )?
                .status
                .success()
            {
                return Ok(None);
            }
            let integrity =
                homeboy_core::repository_integrity::collect_operator_policy_evidence(&cwd)?;
            homeboy_core::repository_integrity::verify_tracked_symlink_portability(
                &cwd,
                &gate.tree,
                integrity.as_ref(),
            )?;
            // Let snapshot sync continue owning validation sibling preparation.
            let manifest = git(&["show", &format!("{}:homeboy.json", gate.tree)]).ok();
            if let Some(manifest) = manifest {
                if !homeboy_core::hygiene::manifest_validation_dependency_entries(
                    &serde_json::from_str(&manifest).map_err(io)?,
                )
                .is_empty()
                {
                    return Ok(None);
                }
            }
            let remote_path = temp::unique_name(
                &deterministic_remote_path(workspace_root, &cwd, &gate.tree, Some(run_id)),
                "",
            );
            let object_cache = super::super::git::git_object_cache_path(&remote_path, &gate.origin);
            let scratch = tempfile::tempdir().map_err(io)?;
            let summary = RootSummary {
                remote_path,
                object_cache,
                manifest: super::super::snapshot::WorkspaceContentManifest {
                    entry_count: 0,
                    entries: Vec::new(),
                },
                content_hash: gate.tree.clone(),
                exact_snapshot: false,
                gate_tree: Some(gate.clone()),
            };
            write_json(
                &scratch.path().join("plan.json"),
                &PlanRequest {
                    lab_contract_version: CONTRACT,
                    roots: vec![summary.clone()],
                    gate_seed_runner_id: None,
                    cook_probe: None,
                },
            )?;
            Ok(Some((scratch, summary, gate)))
        })?
    else {
        return Ok(None);
    };
    let response: PlanResponse =
        timer.time_live(format!("{phase}.transfer.plan"), || -> Result<_> {
            serde_json::from_value(invoke(&runner, scratch.path(), None, control)?).map_err(io)
        })?;
    if response.lab_contract_version != CONTRACT || !response.gate_tree_supported {
        return Ok(None);
    }
    let index = scratch.path().join("0");
    fs::create_dir(&index).map_err(io)?;
    let mut cached = planned_tips(response)?;
    let mut seeded = false;
    if cached.len() < gate.commits().len() && can_seed(&gate.origin, &runner.id) {
        let step = format!("{phase}.runner_fetch");
        let started = Instant::now();
        let mut fetch = timer.start(step.clone());
        fetch.observe();
        let refreshed = refresh_plan(&runner, scratch.path(), &summary, control);
        let error = match refreshed {
            Ok(tips) => {
                seeded = tips.iter().any(|tip| !cached.contains(tip));
                cached = tips;
                (!seeded).then(|| io("origin did not supply additional pinned commits"))
            }
            Err(error) => Some(error),
        };
        fetch.complete(error.is_some());
        control.checkpoint()?;
        if let Some(error) = error {
            super::super::control::record_materialization_retry(
                &step,
                1,
                &error,
                started.elapsed(),
            );
        }
    }
    let bundle = timer.time_live(format!("{phase}.prepare.delta"), || -> Result<_> {
        let patch = fs::File::create(index.join("candidate.patch")).map_err(io)?;
        let output = control.output_to_file(
            &mut homeboy_core::git::git_command(
                &cwd,
                &[
                    "diff",
                    "--binary",
                    "--full-index",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    &gate.base,
                    &gate.tree,
                    "--",
                ],
                &[],
            ),
            patch,
            "build gate tree delta",
        )?;
        child_output(output, "build gate tree delta")?;
        if gate
            .commits()
            .iter()
            .all(|sha| cached.iter().any(|tip| tip == sha))
        {
            return Ok(None);
        }
        let pinned = request.pinned_candidate_repository_with(
            &cwd,
            Some(&|| control.checkpoint()),
            |path, args, action| control.run_git(path, args, action),
        )?;
        let root = pinned.root();
        let (refs, prerequisites) = if cached.contains(&gate.base) {
            (vec!["HEAD".to_owned()], vec![gate.base.clone()])
        } else {
            (
                super::super::git::controller_bundle_refs("HEAD", Some(&gate.base), &[]),
                Vec::new(),
            )
        };
        let bundle = index.join("workspace.bundle");
        super::super::git::validate_controller_git_bundle_source(root, control)?;
        // A candidate can exist only in this checkout. Export its exact objects
        // rather than requiring publication to origin (including for a thin
        // bundle when the runner already has the base).
        super::super::git::hydrate_controller_bundle_range(root, &refs, &prerequisites, control)?;
        let output = super::super::git::create_controller_bundle(
            root,
            &bundle,
            &refs,
            &prerequisites,
            "build gate Git bundle",
            control,
        )?;
        child_output(output, "build gate Git bundle")?;
        let sha256 = super::super::snapshot::snapshot_file_sha256(&bundle, control)?;
        Ok(Some((
            GitInstall {
                from_cache: false,
                head: gate.head.clone(),
                branch: None,
                remote_url: gate.origin.clone(),
                sha256: sha256.clone(),
                prerequisites: prerequisites.clone(),
                retain: Vec::new(),
            },
            ControllerGitBundleProvenance {
                provenance: "controller_git_bundle",
                source_sha: gate.head.clone(),
                source_refs: refs,
                prerequisites,
                sha256,
                cleanup_owner: "controller",
                cleanup_ttl: "PT0S",
            },
            fs::metadata(&bundle).map_err(io)?.len(),
        )))
    })?;
    let identity = format!("git-tree:{}", gate.tree);
    let options = RunnerWorkspaceSyncOptions {
        path: cwd.display().to_string(),
        mode: RunnerWorkspaceSyncMode::SnapshotGit,
        run_isolation_token: Some(run_id.to_owned()),
        ..Default::default()
    };
    let bundle_bytes = bundle.as_ref().map_or(0, |(_, _, bytes)| *bytes);
    let mode = if seeded && cached.contains(&gate.base) {
        "runner_fetch"
    } else if bundle.is_some() {
        "controller_bundle"
    } else {
        "gate_cached_base"
    };
    let mut metadata = workspace_metadata(WorkspaceMetadataRequest {
        runner_id: &runner.id,
        local_path: &cwd,
        remote_path: &summary.remote_path,
        sync_mode: options.mode,
        actual_materialization_mode: Some(mode),
        fallback_reason: None,
        source_transfer: None,
        snapshot_identity: &identity,
        snapshot_excludes: &[],
        content_manifest: None,
        run_id: Some(run_id),
        cleanup_policy: ResourceCleanupPolicy::DeleteOnSuccess,
    });
    metadata.source_commit = Some(gate.head.clone());
    metadata.source_ref = None;
    metadata.source_dirty = Some(
        control.read_git_evidence(&cwd, &["rev-parse", &format!("{}^{{tree}}", gate.head)])?
            != gate.tree,
    );
    let (install_git, bundle_provenance) = match bundle {
        Some((install, provenance, _)) => (Some(install), Some(provenance)),
        None => (None, None),
    };
    write_json(
        &scratch.path().join("commit.json"),
        &CommitRequest {
            lab_contract_version: CONTRACT,
            roots: vec![CommitRoot {
                summary: summary.clone(),
                metadata: metadata.clone(),
                install_git,
                prepared_git: false,
                source_evidence: None,
            }],
        },
    )?;
    let response = invoke(
        &runner,
        scratch.path(),
        Some((&Default::default(), &[])),
        &control
            .clone()
            .with_transfer_phase(phase)
            .with_gate_transfer_evidence(mode, bundle_bytes),
    )?;
    let checkout: GateCheckout =
        serde_json::from_value(response["gate_checkouts"][0].clone()).map_err(io)?;
    let mut plan = workspace_materialization_plan(
        workspace_root,
        &cwd,
        &summary.remote_path,
        &identity,
        &options,
        &[],
        mode,
    );
    plan.actual_materialization_mode = Some(mode.into());
    plan.bundle_bytes = Some(bundle_bytes);
    plan.controller_git_bundle = bundle_provenance;
    let current_workspace =
        current_workspace_summary(&cwd, &summary.remote_path, options.mode, true, None);
    Ok(Some(RunnerWorkspaceSyncOutput {
        variant: "workspace_sync",
        command: "runner.workspace.sync",
        runner_id: runner.id.clone(),
        local_path: options.path,
        remote_path: summary.remote_path,
        sync_mode: options.mode,
        snapshot_identity: identity,
        workspace_ref: metadata.workspace_lease.clone().expect("new lease"),
        prepared_workspace_lease: metadata.workspace_lease,
        workspace_lease: workspace_lease(&runner.id, &current_workspace),
        current_workspace,
        materialization_plan: plan,
        resource_lifecycle: metadata.resource_lifecycle.expect("new lifecycle"),
        counts: ByteFileCounts::default(),
        content: None,
        excludes: Vec::new(),
        includes: Vec::new(),
        workspace_cleanliness: if checkout.base_created {
            "gate_base_created"
        } else {
            "gate_base_reused"
        }
        .into(),
        validation_dependencies: Vec::new(),
    }))
}

/// Copy without sharing writable inodes. GNU cp can cheaply clone extents;
/// other hosts use the same private-copy contract with their native cp.
fn copy_tree(from: &Path, to: &Path, control: &WorkspaceControl) -> Result<()> {
    let mut cp = Command::new("cp");
    cp.arg("-a");
    #[cfg(target_os = "linux")]
    cp.arg("--reflink=auto");
    child_output(
        control.output(cp.arg(from).arg(to), "copy private gate source")?,
        "copy private gate source",
    )
}

/// Compact an accumulated cache (including caches from older runners) without
/// rewriting its large history pack on every small candidate fetch.
fn compact_object_cache(cache: &Path, control: &WorkspaceControl) -> Result<()> {
    const PACK_THRESHOLD: usize = 4;
    let mut packs = 0;
    let (mut largest, mut second_largest) = (0, 0);
    for entry in fs::read_dir(cache.join("objects/pack")).map_err(io)? {
        let entry = entry.map_err(io)?;
        if entry.path().extension().is_some_and(|ext| ext == "pack") {
            packs += 1;
            let bytes = entry.metadata().map_err(io)?.len();
            second_largest = second_largest.max(bytes.min(largest));
            largest = largest.max(bytes);
        }
    }
    // Two similarly sized packs can be repeated full closures even below
    // the fragmentation threshold. Leave small incremental packs alone.
    if packs >= PACK_THRESHOLD || (packs >= 2 && second_largest >= largest.div_ceil(2)) {
        // A controller can already be preparing a thin bundle against a
        // commit advertised before this lock was acquired. Deduplicate
        // without pruning such objects when the gate tip has moved.
        control.read_git_evidence(
            cache,
            &[
                "repack",
                "-a",
                "-d",
                "-q",
                "--keep-unreachable",
                "--window=0",
            ],
        )?;
    }
    Ok(())
}

/// Write the full closure of the pinned head (including its base ancestry),
/// but not other cached histories. Reuse compression without sharing files or
/// teaching the job about the cache. Writing the indexed pack directly also
/// avoids transferring it through upload-pack and indexing it a second time.
fn write_private_objects(
    cache: &Path,
    source: &Path,
    head: &str,
    control: &WorkspaceControl,
) -> Result<u64> {
    let mut revisions = crate::staging_temp::file().map_err(io)?;
    writeln!(revisions, "{head}").map_err(io)?;
    let packs = fs::canonicalize(source.join(".git/objects/pack")).map_err(io)?;
    let prefix = packs.join("pack");
    let action = "pack private gate objects";
    child_output(
        control.output_with_stdin(
            &mut homeboy_core::git::git_command(
                cache,
                &[
                    "pack-objects",
                    "--quiet",
                    "--revs",
                    "--window=0",
                    "--delta-base-offset",
                    prefix
                        .to_str()
                        .ok_or_else(|| io("invalid gate pack path"))?,
                ],
                &[],
            ),
            revisions.reopen().map_err(io)?,
            action,
        )?,
        action,
    )?;
    logical_file_bytes(&packs, control)
}

// Count apparent file lengths, not physical writes: cp may reflink the base.
fn logical_file_bytes(path: &Path, control: &WorkspaceControl) -> Result<u64> {
    let mut bytes = 0;
    for entry in fs::read_dir(path).map_err(io)? {
        control.checkpoint()?;
        let entry = entry.map_err(io)?;
        let metadata = entry.metadata().map_err(io)?;
        if metadata.is_dir() {
            bytes += logical_file_bytes(&entry.path(), control)?;
        } else if metadata.is_file() {
            bytes += metadata.len();
        }
    }
    Ok(bytes)
}

pub(super) fn assemble(
    input: &Path,
    index: usize,
    root: &CommitRoot,
    gate: &GateTree,
    control: &WorkspaceControl,
) -> Result<GateCheckout> {
    let started = Instant::now();
    gate.validate(&root.summary)?;
    if root.metadata.source_commit.as_deref() != Some(&gate.head) {
        return Err(io("invalid gate tree declaration"));
    }
    let cache = Path::new(&root.summary.object_cache);
    let directory = input.join(index.to_string());
    let lock = lock_cache(cache, control)?;
    if let Some(install) = &root.install_git {
        let bundle = directory.join("workspace.bundle");
        if super::super::snapshot::snapshot_file_sha256(&bundle, control)? != install.sha256 {
            return Err(io("gate bundle digest mismatch"));
        }
        init_cache(cache, control)?;
        control.read_git_evidence(
            cache,
            &[
                "fetch",
                "--no-auto-maintenance",
                "--no-tags",
                "--no-write-fetch-head",
                bundle.to_str().ok_or_else(|| io("invalid bundle path"))?,
                "+HEAD:refs/homeboy/gate-tip",
            ],
        )?;
    }
    if available_commits(&root.summary.object_cache, gate, control).len() != gate.commits().len() {
        return Err(io("gate Git cache lost required commits"));
    }
    if cache.join("objects/info/alternates").exists() {
        return Err(io("gate object cache must not have alternates"));
    }
    compact_object_cache(cache, control)?;
    let source = directory.join("source");
    // Keep one base per repository. Its name is stable across baseline and
    // candidate passes; the index and HEAD prove which base it actually holds.
    let base = cache.with_extension("gate-base");
    let git = |path: &Path, args: &[&str]| control.read_git_evidence(path, args);
    let base_tree = git(cache, &["rev-parse", &format!("{}^{{tree}}", gate.base)])?;
    let mut base_created = false;
    if base
        .symlink_metadata()
        .is_ok_and(|metadata| !metadata.is_dir())
    {
        return Err(io("cached gate base is not a directory"));
    }
    if !base.is_dir()
        || fs::read_to_string(base.join(".git/HEAD"))
            .ok()
            .as_deref()
            .map(str::trim)
            != Some(&gate.base)
    {
        let cache_parent = cache
            .parent()
            .ok_or_else(|| io("gate cache has no parent"))?;
        let stage = tempfile::tempdir_in(cache_parent).map_err(io)?;
        let staged_base = stage.path().join("base");
        fs::create_dir(&staged_base).map_err(io)?;
        git(&staged_base, &["init", "-q"])?;
        fs::write(staged_base.join(".git/HEAD"), format!("{}\n", gate.base)).map_err(io)?;
        fs::write(
            staged_base.join(".git/objects/info/alternates"),
            format!("{}\n", cache.join("objects").display()),
        )
        .map_err(io)?;
        git(&staged_base, &["read-tree", "--reset", "-u", &gate.base])?;
        if base.exists() {
            fs::remove_dir_all(&base).map_err(io)?;
        }
        fs::rename(&staged_base, &base).map_err(io)?;
        base_created = true;
    }
    copy_tree(&base, &source, control)?;
    // Never run Git using metadata from a reused checkout (hooks, excludes,
    // config, alternates, refs, or stat cache).
    fs::remove_dir_all(source.join(".git")).map_err(io)?;
    let base_bytes = logical_file_bytes(&source, control)?;
    git(&source, &["init", "-q"])?;
    let object_bytes = write_private_objects(cache, &source, &gate.head, control)?;
    drop(lock);
    // Force fresh hashing, including ignored/untracked entries. This also
    // detects same-size edits whose mtime was restored.
    git(&source, &["add", "-f", "-A"])?;
    if git(&source, &["write-tree"])? != base_tree
        || !git(&source, &["clean", "-ndffx"])?.is_empty()
    {
        return Err(io("dirty or mutated cached gate base; refusing reuse"));
    }
    fs::write(source.join(".git/HEAD"), format!("{}\n", gate.head)).map_err(io)?;
    git(&source, &["remote", "add", "origin", &gate.origin])?;
    let patch = directory.join("candidate.patch");
    if fs::metadata(&patch).map_err(io)?.len() > 0 {
        git(
            &source,
            &[
                "apply",
                "--index",
                "--whitespace=nowarn",
                patch.to_str().ok_or_else(|| io("invalid patch path"))?,
            ],
        )?;
    }
    if git(&source, &["write-tree"])? != gate.tree {
        return Err(io("materialized gate candidate tree mismatch"));
    }
    Ok(GateCheckout {
        base_created,
        checkout_ms: started.elapsed().as_millis() as u64,
        copied_bytes: Some(base_bytes + object_bytes),
    })
}
