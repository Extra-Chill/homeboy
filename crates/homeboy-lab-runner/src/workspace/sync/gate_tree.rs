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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    patch_from_head: bool,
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
        source_materialization::validate_sanitized_git_remote(&self.origin)?;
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
        .filter(|sha| super::origin::contains(Path::new(cache), sha, control))
        .map(str::to_owned)
        .collect()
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

pub(crate) struct GateCheckoutBase<'a> {
    pub(crate) revision: &'a str,
    pub(crate) required: bool,
}

/// Lint explicitly needs its comparison commit. Other gates carry the Cook
/// base when available, but can still run from a snapshot without it.
pub(crate) fn gate_checkout_base(request: &LabGateRequest) -> Option<GateCheckoutBase<'_>> {
    if let Some(revision) = homeboy_agents::agent_task_gate::component_lint_base(&request.label) {
        return Some(GateCheckoutBase {
            revision,
            required: true,
        });
    }
    request
        .environment
        .base_ref
        .as_ref()
        .map(|base| GateCheckoutBase {
            revision: &base.sha,
            required: false,
        })
}

impl GateCheckoutBase<'_> {
    pub(crate) fn resolve(&self, cwd: &Path, control: &WorkspaceControl) -> Result<Option<String>> {
        let revision = format!("{}^{{commit}}", self.revision);
        let args = ["rev-parse", "--verify", "--end-of-options", &revision];
        if self.required {
            return control.read_git_evidence(cwd, &args).map(Some);
        }
        let output = control.output_exact(
            homeboy_core::git::git_command(cwd, &args, &[]).env("GIT_NO_LAZY_FETCH", "1"),
            "check optional gate base",
        )?;
        Ok(output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned()))
    }
}

/// `None` keeps materialization on the snapshot path; no gate tree was sent.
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
    let Some((scratch, mut summary, mut gate)) =
        timer.time_live(format!("{phase}.prepare"), || -> Result<_> {
            let git = |args: &[&str]| control.read_git_evidence(&cwd, args);
            let base = if let Some(base) = gate_checkout_base(request) {
                if base.required
                    && (base.revision.len() != 40
                        || !base.revision.bytes().all(|b| b.is_ascii_hexdigit())
                        || request
                            .environment
                            .base_ref
                            .as_ref()
                            .is_some_and(|cook| cook.sha != base.revision))
                {
                    return Ok(None);
                }
                let Some(commit) = base.resolve(&cwd, control)? else {
                    return Ok(None);
                };
                commit
            } else {
                fingerprint.head.clone()
            };
            let gate = GateTree {
                head: git(&[
                    "rev-parse",
                    "--verify",
                    &format!("{}^{{commit}}", fingerprint.head),
                ])?,
                base,
                tree: git(&[
                    "rev-parse",
                    "--verify",
                    &format!("{}^{{tree}}", fingerprint.tree),
                ])?,
                origin: git(&["config", "--get", "remote.origin.url"])
                    .unwrap_or_else(|_| "homeboy-controller-bundle".into()),
                patch_from_head: false,
            };
            source_materialization::validate_sanitized_git_remote(&gate.origin)?;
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
    gate.patch_from_head = response.gate_head_patch_supported;
    summary.gate_tree = Some(gate.clone());
    let mut cached = planned_tips(response)?;
    let mut seeded = false;
    let mut fallback_reason = None;
    if cached.len() < gate.commits().len()
        && !source_materialization::controller_routes_source(&runner, &gate.origin)
        && super::origin::allowed(&gate.origin)
    {
        let mut span = timer.start(format!("{phase}.runner_fetch"));
        span.observe();
        let pins = [&gate.base, &gate.head].into_iter().cloned().collect();
        match super::cook_cost::fetch_cook_source(
            &runner,
            &summary.object_cache,
            &gate.origin,
            pins,
            control,
        ) {
            Ok(inventory) => {
                seeded = inventory.fetched;
                fallback_reason = inventory.failure.map(|reason| reason.as_str());
                for sha in inventory.verified {
                    if gate.commits().contains(&sha.as_str()) && !cached.contains(&sha) {
                        cached.push(sha);
                    }
                }
            }
            Err(_) => fallback_reason = Some("runner_origin_fetch_unavailable"),
        }
        span.complete(fallback_reason.is_some());
        control.checkpoint()?;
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
                    if gate.patch_from_head {
                        &gate.head
                    } else {
                        &gate.base
                    },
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
        } else if cached.contains(&gate.head) {
            (vec![gate.base.clone()], vec![gate.head.clone()])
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
    let mode = if seeded && fallback_reason.is_none() {
        GitMaterializationMode::RunnerOriginFetch
    } else if bundle.is_some() {
        GitMaterializationMode::ControllerBundle
    } else {
        GitMaterializationMode::RunnerObjectCache
    }
    .as_str();
    let mut metadata = workspace_metadata(WorkspaceMetadataRequest {
        runner_id: &runner.id,
        local_path: &cwd,
        remote_path: &summary.remote_path,
        sync_mode: options.mode,
        actual_materialization_mode: Some(mode),
        fallback_reason,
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
    plan.fallback_reason = fallback_reason.map(str::to_owned);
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

const PACK_DIR: &str = "objects/pack";
const BASE_PACK_LIMIT: usize = 4;

/// Pack just the requested closure or range, without external delta bases.
/// Git writes an indexed, read-only pack directly into the destination.
fn pack_objects(
    cache: &Path,
    git_dir: &Path,
    tip: &str,
    incremental: Option<(&str, &[std::ffi::OsString])>,
    control: &WorkspaceControl,
) -> Result<()> {
    let mut revisions = crate::staging_temp::file().map_err(io)?;
    writeln!(revisions, "{tip}").map_err(io)?;
    let objects = fs::canonicalize(git_dir.join("objects")).map_err(io)?;
    let mut command = homeboy_core::git::git_command(
        cache,
        &[
            "pack-objects",
            "--quiet",
            "--revs",
            "--window=0",
            "--delta-base-offset",
        ],
        &[],
    );
    if let Some((base, base_packs)) = incremental {
        writeln!(revisions, "^{base}").map_err(io)?;
        command.arg("--non-empty");
        // A revert can reuse objects from older ancestors that revision
        // exclusion alone still selects. Skip those already in the base packs.
        // Only this packing process sees the cache as an alternate.
        let cache_objects = cache.join("objects");
        let path = cache_objects
            .to_str()
            .ok_or_else(|| io("invalid gate cache path"))?;
        command.env("GIT_OBJECT_DIRECTORY", &objects);
        command.env(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\"")),
        );
        command.args(base_packs.iter().map(|name| {
            let mut arg = std::ffi::OsString::from("--keep-pack=");
            arg.push(name);
            arg
        }));
    }
    command.arg(objects.join("pack/pack"));
    let action = "pack gate objects";
    child_output(
        control.output_with_stdin(&mut command, revisions.reopen().map_err(io)?, action)?,
        action,
    )
}

fn install_base_history(
    base_git: &Path,
    source_git: &Path,
    control: &WorkspaceControl,
) -> Result<(u64, Vec<std::ffi::OsString>)> {
    let packs = source_git.join(PACK_DIR);
    fs::create_dir(source_git).map_err(io)?;
    fs::create_dir_all(&packs).map_err(io)?;
    let mut linked = 0;
    let mut base_packs = Vec::new();
    for entry in fs::read_dir(base_git.join(PACK_DIR)).map_err(io)? {
        control.checkpoint()?;
        let entry = entry.map_err(io)?;
        // Share only Git's immutable pack files, never refs, config or the worktree index.
        let metadata = entry.path().symlink_metadata().map_err(io)?;
        if !metadata.is_file() || !metadata.permissions().readonly() {
            return Err(io(
                "cached gate history must contain only read-only pack files",
            ));
        }
        let name = entry.file_name();
        if entry.path().extension().is_some_and(|ext| ext == "pack") {
            base_packs.push(name.clone());
        }
        let target = packs.join(name);
        if fs::hard_link(entry.path(), &target).is_ok() {
            linked += metadata.len();
        } else {
            fs::copy(entry.path(), target).map_err(io)?;
        }
    }
    Ok((linked, base_packs))
}

/// Under the cache lock, move an updatable base out of the published name
/// before changing either its files or its packs. An interrupted update leaves
/// no published base; the next checkout uses the ordinary cold path.
fn update_base(cache: &Path, base: &Path, tip: &str, control: &WorkspaceControl) -> Result<bool> {
    let present = match base.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => true,
        Ok(_) => return Err(io("cached gate base is not a directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(io(error)),
    };
    let old_head = fs::read_to_string(base.join("history.git/HEAD")).ok();
    let old_tip = old_head.as_deref().map(str::trim);
    if old_tip == Some(tip) {
        return Ok(false);
    }
    let incremental = if let Some(old_tip) = old_tip.filter(|sha| super::origin::valid_sha(sha)) {
        let mut packs = Vec::new();
        for entry in fs::read_dir(base.join("history.git").join(PACK_DIR)).map_err(io)? {
            let entry = entry.map_err(io)?;
            if entry.path().extension().is_some_and(|ext| ext == "pack") {
                packs.push(entry.file_name());
            }
        }
        if packs.len() < BASE_PACK_LIMIT {
            let action = "check shared gate base history";
            let result = control.output(
                &mut homeboy_core::git::git_command(cache, &["merge-base", old_tip, tip], &[]),
                action,
            )?;
            match result.status.code() {
                Some(0) => Some((old_tip, packs)),
                Some(1) => None,
                _ => return child_output(result, action).map(|()| unreachable!()),
            }
        } else {
            None
        }
    } else {
        None
    };

    let stage = tempfile::tempdir_in(
        base.parent()
            .ok_or_else(|| io("gate cache has no parent"))?,
    )
    .map_err(io)?;
    let staged = stage.path().join("base");
    let history = staged.join("history.git");
    if let Some((old_tip, packs)) = incremental {
        fs::rename(base, &staged).map_err(io)?;
        pack_objects(cache, &history, tip, Some((old_tip, &packs)), control)?;
        control.read_git_evidence(
            &history,
            &["--work-tree=../tree", "read-tree", "-m", "-u", old_tip, tip],
        )?;
    } else {
        fs::create_dir_all(&history).map_err(io)?;
        control.read_git_evidence(&history, &["init", "--bare", "-q"])?;
        pack_objects(cache, &history, tip, None, control)?;
        fs::create_dir(staged.join("tree")).map_err(io)?;
        control.read_git_evidence(
            &history,
            &["--work-tree=../tree", "read-tree", "--reset", "-u", tip],
        )?;
        if present {
            fs::rename(base, stage.path().join("retired")).map_err(io)?;
        }
    }
    control.checkpoint()?;
    fs::write(history.join("HEAD"), format!("{tip}\n")).map_err(io)?;
    fs::rename(&staged, base).map_err(io)?;
    Ok(true)
}

// Count apparent file lengths; the filesystem may reflink the working tree.
fn logical_file_bytes(path: &Path, control: &WorkspaceControl) -> Result<u64> {
    let mut bytes = 0;
    for entry in fs::read_dir(path).map_err(io)? {
        control.checkpoint()?;
        let entry = entry.map_err(io)?;
        if entry.file_name() == ".git" {
            continue;
        }
        let metadata = entry.path().symlink_metadata().map_err(io)?;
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
    let bundle = directory.join("workspace.bundle");
    if let Some(install) = &root.install_git {
        if super::super::snapshot::snapshot_file_sha256(&bundle, control)? != install.sha256 {
            return Err(io("gate bundle digest mismatch"));
        }
    }
    let lock = lock_cache(cache, control)?;
    if root.install_git.is_some() {
        init_cache(cache, control)?;
        control.read_git_evidence(
            cache,
            &[
                "bundle",
                "unbundle",
                bundle.to_str().ok_or_else(|| io("invalid bundle path"))?,
            ],
        )?;
        control.read_git_evidence(cache, &["update-ref", "refs/homeboy/gate-tip", &gate.head])?;
        control.read_git_evidence(cache, &["update-ref", "refs/homeboy/gate-base", &gate.base])?;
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
    // candidate passes; HEAD identifies its history and the copied files are
    // hashed before running the gate.
    let base = cache.with_extension("gate-base");
    let git = |path: &Path, args: &[&str]| control.read_git_evidence(path, args);
    let base_tree = git(cache, &["rev-parse", &format!("{}^{{tree}}", gate.base)])?;
    let base_created = update_base(cache, &base, &gate.base, control)?;
    // The lock keeps the replaceable base stable while copying its working
    // tree and acquiring links to its history. Nothing below needs that base
    // directory once both are installed.
    copy_tree(&base.join("tree"), &source, control)?;
    let source_git = source.join(".git");
    let (linked_bytes, base_packs) =
        install_base_history(&base.join("history.git"), &source_git, control)?;
    drop(lock);

    let base_bytes = logical_file_bytes(&source, control)?;
    // Initialize fresh metadata around the installed pack files. Concurrent
    // cache compaction retains objects even after their refs have moved.
    git(&source, &["init", "-q"])?;
    if gate.head != gate.base {
        pack_objects(
            cache,
            &source_git,
            &gate.head,
            Some((&gate.base, &base_packs)),
            control,
        )?;
    }
    let object_bytes = logical_file_bytes(&source_git.join(PACK_DIR), control)? - linked_bytes;
    // Force fresh hashing, including ignored/untracked entries. This also
    // detects same-size edits whose mtime was restored.
    git(&source, &["add", "-f", "-A"])?;
    if git(&source, &["write-tree"])? != base_tree
        || !git(&source, &["clean", "-ndffx"])?.is_empty()
    {
        return Err(io("dirty or mutated cached gate base; refusing reuse"));
    }
    // The verified Git closure supplies all committed changes; only the
    // overlay from HEAD to the candidate tree needs a controller patch.
    if gate.patch_from_head {
        git(&source, &["read-tree", "--reset", "-u", &gate.head])?;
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
