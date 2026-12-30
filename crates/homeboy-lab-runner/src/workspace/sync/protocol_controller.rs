use super::protocol::*;
use super::*;
use homeboy_core::error::posix_quote_arg;
use homeboy_engine_primitives::phase_timing::{PhaseTimer, TransferProgress};
use std::io::{Read, Write};
use std::process::Command;
use std::time::{Duration, Instant};

/// Count payload bytes (not tar headers/padding) and sample the live ledger
/// at a bounded cadence, including within one large Git bundle or blob.
struct TransferMeter<'a> {
    phase: Option<homeboy_engine_primitives::phase_timing::PhaseGuard<'static>>,
    control: &'a WorkspaceControl,
    total: u64,
    sent: u64,
    started: Instant,
    sampled: Instant,
    sampled_bytes: u64,
}

impl TransferMeter<'_> {
    fn update_span(&mut self) {
        if let Some(phase) = &mut self.phase {
            phase.set_transfer_progress(TransferProgress {
                bytes_sent: self.sent,
                bytes_total: self.total,
                elapsed_ms: self.started.elapsed().as_millis() as u64,
            });
        }
    }

    fn sample(&mut self) {
        self.update_span();
        if let Some(phase) = &mut self.phase {
            phase.observe();
        }
        // Nothing sent yet keeps the opening stage's `0/` form, so a stalled
        // transfer still reads as `transferring 0/<total>`.
        let sent = if self.sent == 0 {
            "0".to_string()
        } else {
            format!("{:.2}", self.sent as f64 / 1_000_000.0)
        };
        self.control.stage(&format!(
            "transferring {sent}/{:.2} MB",
            self.total as f64 / 1_000_000.0
        ));
        self.sampled = Instant::now();
        self.sampled_bytes = self.sent;
    }

    fn advance(&mut self, bytes: u64) {
        self.sent += bytes;
        // Require at least 2% new payload per sample so long transfers do
        // not consume the run's bounded durable phase report budget.
        if self.sampled.elapsed() >= Duration::from_secs(5)
            && self.sent - self.sampled_bytes >= self.total.div_ceil(50)
        {
            self.sample();
        }
    }
}

fn staged_payloads(directory: &Path) -> Result<Vec<(PathBuf, PathBuf, fs::Metadata)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory).map_err(io)? {
        let entry = entry.map_err(io)?;
        if entry.file_type().map_err(io)?.is_dir() {
            for payload in fs::read_dir(entry.path()).map_err(io)? {
                let payload = payload.map_err(io)?;
                let metadata = payload.metadata().map_err(io)?;
                files.push((
                    PathBuf::from(entry.file_name()).join(payload.file_name()),
                    payload.path(),
                    metadata,
                ));
            }
        }
    }
    Ok(files)
}

struct MeteredFile<'a, 'b> {
    file: fs::File,
    meter: &'a mut TransferMeter<'b>,
}

impl Read for MeteredFile<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.meter
            .control
            .checkpoint()
            .map_err(std::io::Error::other)?;
        let n = self.file.read(buf)?;
        self.meter.advance(n as u64);
        Ok(n)
    }
}

fn append_staged_payload(
    archive: &mut tar::Builder<impl Write>,
    name: &Path,
    path: &Path,
    metadata: &fs::Metadata,
    meter: &mut TransferMeter<'_>,
) -> Result<()> {
    let file = fs::File::open(path).materialization("open", path, "controller")?;
    let mut header = tar::Header::new_gnu();
    header.set_metadata(metadata);
    archive
        .append_data(&mut header, name, MeteredFile { file, meter })
        .materialization("archive", path, "controller")
}

/// All roots belonging to one source-materialization stage are admitted and
/// installed together. Non-snapshot callers retain their checkout semantics.
pub(crate) fn sync_workspace_batch_controlled(
    runner_id: &str,
    requests: Vec<(RunnerWorkspaceSyncOptions, Vec<String>)>,
    control: &WorkspaceControl,
) -> Result<Vec<RunnerWorkspaceSyncOutput>> {
    control.checkpoint()?;
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    let runner = load(runner_id)?;
    sync_workspace_batch_in_roots(&roots, &runner, requests, control)
}

pub(super) fn sync_workspace_batch_in_roots(
    roots: &homeboy_core::paths::PathRoots,
    runner: &Runner,
    requests: Vec<(RunnerWorkspaceSyncOptions, Vec<String>)>,
    control: &WorkspaceControl,
) -> Result<Vec<RunnerWorkspaceSyncOutput>> {
    // Commit can detect a missing blob or Git cache entry before publish.
    // One fresh plan repairs blobs; the retry sends self-contained Git data.
    match sync_workspace_batch_once(roots, runner, requests.clone(), control, true) {
        Err(error) if refetchable(&error) && control.checkpoint().is_ok() => {
            super::super::control::record_materialization_retry(
                "stage.lab.source_materialization.transfer_apply_verify",
                1,
                &error,
                Duration::from_millis(error.details["transfer_duration_ms"].as_u64().unwrap_or(0)),
            );
            sync_workspace_batch_once(roots, runner, requests, control, false)
        }
        result => result,
    }
}

/// The runner's refetch marker: in the message when relayed over SSH, in the
/// I/O detail when the runner is local.
fn refetchable(error: &Error) -> bool {
    error.message.contains(super::blobs::REFETCH)
        || error.details["error"]
            .as_str()
            .is_some_and(|detail| detail.contains(super::blobs::REFETCH))
}

fn sync_workspace_batch_once(
    roots: &homeboy_core::paths::PathRoots,
    runner: &Runner,
    requests: Vec<(RunnerWorkspaceSyncOptions, Vec<String>)>,
    control: &WorkspaceControl,
    reuse_cached_git: bool,
) -> Result<Vec<RunnerWorkspaceSyncOutput>> {
    control.stage("scanning");
    control.checkpoint()?;
    let runner_id = runner.id.as_str();
    let workspace_root = runner
        .workspace_root
        .as_deref()
        .ok_or_else(|| io("runner has no workspace root"))?;
    validate_absolute_path("workspace_root", workspace_root)?;
    let mut timer = PhaseTimer::current();
    let transfer =
        timer.time::<_, Error>("stage.lab.source_materialization.transfer_setup", || {
            let local_transport = runner.kind == RunnerKind::Local
                || super::super::util::ssh_client_for_runner(runner)
                    .is_ok_and(|(_, client)| client.is_local);
            Ok(if local_transport {
                fs::create_dir_all(workspace_root).materialization(
                    "create_dir_all",
                    Path::new(workspace_root),
                    "controller",
                )?;
                tempfile::tempdir_in(workspace_root).materialization(
                    "create tempdir",
                    Path::new(workspace_root),
                    "controller",
                )?
            } else {
                // A missing inherited temp parent is its own diagnosis, not a generic
                // IO error at the first allocation under it.
                let temp_parent = homeboy_core::engine::temp::process_temp_dir()?;
                tempfile::tempdir_in(&temp_parent).materialization(
                    "create tempdir",
                    &temp_parent,
                    "controller",
                )?
            })
        })?;
    let mut requests = requests;
    let original_count = requests.len();
    let mut dependencies = Vec::new();
    timer.time::<_, Error>(
        "stage.lab.source_materialization.validation_dependencies",
        || {
            for parent in 0..original_count {
                let options = &requests[parent].0;
                if options.exact_snapshot {
                    if options.mode != RunnerWorkspaceSyncMode::Snapshot {
                        return Err(Error::invalid_argument(
                            "exact_snapshot",
                            "requires snapshot mode",
                        ));
                    }
                    // Sealed roots contain the complete declared closure already.
                    continue;
                }
                let local = canonical_workspace_path(&options.path)?;
                let mut inherited = super::super::types::default_excludes_for(&local);
                inherited.extend(runner.policy.snapshot_excludes.clone());
                inherited.extend(requests[parent].1.clone());
                for dependency in crate::validation_dependencies::validation_dependency_workspaces(
                    &local,
                    &inherited,
                    requests[parent].0.validation_dependency_ids.as_deref(),
                )? {
                    let index = requests.len();
                    requests.push((
                        RunnerWorkspaceSyncOptions {
                            path: dependency.prepared_path.display().to_string(),
                            mode: RunnerWorkspaceSyncMode::Snapshot,
                            controller_routed_git: false,
                            changed_since_base: None,
                            git_fetch_refs: Vec::new(),
                            snapshot_includes: Vec::new(),
                            exact_snapshot: false,
                            allow_dirty_lab_workspace: false,
                            validation_dependency_ids: Some(Vec::new()),
                            run_isolation_token: None,
                        },
                        dependency.snapshot_excludes.clone(),
                    ));
                    dependencies.push((parent, index, dependency));
                }
            }
            Ok(())
        },
    )?;
    let mut outputs = Vec::new();
    let mut summaries = Vec::new();
    let mut commit_roots = Vec::new();
    let mut git_sources = Vec::new();
    let mut sources = std::collections::BTreeMap::new();
    for (index, (options, extra_excludes)) in requests.iter().enumerate() {
        let (local_path, excludes, includes) =
            timer.time::<_, Error>("stage.lab.source_materialization.snapshot_policy", || {
                let local_path = canonical_workspace_path(&options.path)?;
                let (mut excludes, mut includes) = (Vec::new(), Vec::new());
                if !options.exact_snapshot {
                    excludes = super::super::types::default_excludes_for(&local_path);
                    for pattern in runner
                        .policy
                        .snapshot_excludes
                        .iter()
                        .chain(
                            homeboy_core::source_snapshot::policy_for_path(&local_path)
                                .sync_excludes
                                .iter(),
                        )
                        .chain(extra_excludes)
                    {
                        if !excludes.contains(pattern) {
                            excludes.push(pattern.clone());
                        }
                    }
                    includes = runner.policy.snapshot_includes.clone();
                    for pattern in &options.snapshot_includes {
                        if !includes.contains(pattern) {
                            includes.push(pattern.clone());
                        }
                    }
                    excludes = effective_snapshot_excludes(excludes, &includes);
                }
                Ok((local_path, excludes, includes))
            })?;
        let (snapshot, stats, manifest, digest) = if options.exact_snapshot {
            let (stats, manifest, digest) =
                super::super::snapshot::exact_snapshot_content(&local_path, control)?;
            (digest.clone(), stats, manifest, digest)
        } else {
            snapshot_content_controlled(&local_path, &excludes, &includes, control)?
        };
        let remote_path = temp::unique_name(
            &deterministic_remote_path(
                workspace_root,
                &local_path,
                &snapshot,
                options.run_isolation_token.as_deref(),
            ),
            "",
        );
        let (head, remote_url) =
            timer.time::<_, Error>("stage.lab.source_materialization.snapshot_summary", || {
                for entry in &manifest.entries {
                    if entry.kind == "file" {
                        let digest = entry
                            .sha256
                            .clone()
                            .ok_or_else(|| io("file has no digest"))?;
                        sources
                            .entry(digest.clone())
                            .or_insert(super::blobs::Source::new(
                                local_path.join(&entry.path),
                                digest,
                            )?);
                    }
                }
                let directory = transfer.path().join(index.to_string());
                fs::create_dir(&directory).materialization(
                    "create_dir",
                    &directory,
                    "controller",
                )?;
                let head = if options.mode == RunnerWorkspaceSyncMode::SnapshotGit {
                    control
                        .read_git_evidence(&local_path, &["rev-parse", "HEAD"])
                        .ok()
                } else {
                    None
                };
                let remote_url = control
                    .read_git_evidence(&local_path, &["config", "--get", "remote.origin.url"])
                    .unwrap_or_else(|_| "homeboy-controller-bundle".into());
                Ok((head, remote_url))
            })?;
        let cache = super::super::git::git_object_cache_path(&remote_path, &remote_url);
        let summary = RootSummary {
            remote_path: remote_path.clone(),
            object_cache: cache,
            manifest: manifest.clone(),
            content_hash: digest.clone(),
            exact_snapshot: options.exact_snapshot,
            gate_tree: None,
        };
        summaries.push(summary.clone());
        let cleanliness = if head.is_some() {
            "snapshot_synthetic_git_unique_workspace"
        } else {
            "snapshot_unique_workspace"
        };
        let mut plan = workspace_materialization_plan(
            workspace_root,
            &local_path,
            &remote_path,
            &snapshot,
            options,
            &includes,
            cleanliness,
        );
        plan.actual_materialization_mode = Some(options.mode.as_str().into());
        if options.mode == RunnerWorkspaceSyncMode::Snapshot {
            plan.actual_materialization_mode = Some("filesystem_snapshot".into());
            plan.snapshot_transfer = Some(super::super::types::SnapshotTransferStats {
                missing_blobs: 0,
                missing_bytes: 0,
                total_blobs: 0,
                total_bytes: 0,
                reused: ByteFileCounts::default(),
                transferred: stats,
                final_size: stats,
            });
        }
        let metadata = timer.time_ok(
            "stage.lab.source_materialization.checkout_provenance",
            || {
                workspace_metadata(WorkspaceMetadataRequest {
                    runner_id,
                    local_path: &local_path,
                    remote_path: &remote_path,
                    sync_mode: options.mode,
                    actual_materialization_mode: plan.actual_materialization_mode.as_deref(),
                    fallback_reason: None,
                    source_transfer: None,
                    snapshot_identity: &snapshot,
                    snapshot_excludes: &excludes,
                    content_manifest: Some(manifest.clone()),
                    run_id: options.run_isolation_token.as_deref(),
                    cleanup_policy: ResourceCleanupPolicy::DeleteOnSuccess,
                })
            },
        );
        let prepared_git = options.mode == RunnerWorkspaceSyncMode::SnapshotGit && head.is_none();
        let current_workspace = RunnerWorkspaceCurrentSummary {
            local_path: metadata.local_path.clone(),
            remote_path: metadata.remote_path.clone(),
            sync_mode: options.mode,
            materialized: true,
            source_commit: metadata.source_commit.clone(),
            source_ref: metadata.source_ref.clone(),
            source_dirty: metadata.source_dirty,
            synthetic_checkout_commit: None,
            synthetic_checkout_ref: None,
            synthetic_checkout_tree: None,
        };
        let workspace_lease = workspace_lease(runner_id, &current_workspace);
        outputs.push(RunnerWorkspaceSyncOutput {
            variant: "workspace_sync",
            command: "runner.workspace.sync",
            runner_id: runner_id.into(),
            local_path: local_path.display().to_string(),
            remote_path,
            materialization_plan: plan,
            current_workspace,
            workspace_lease,
            resource_lifecycle: metadata
                .resource_lifecycle
                .clone()
                .expect("new workspace lifecycle"),
            sync_mode: options.mode,
            snapshot_identity: snapshot,
            content: Some((manifest, digest)),
            workspace_ref: metadata.workspace_lease.clone().expect("new workspace ref"),
            prepared_workspace_lease: metadata.workspace_lease.clone(),
            counts: stats,
            excludes,
            includes,
            workspace_cleanliness: cleanliness.into(),
            validation_dependencies: Vec::new(),
        });
        commit_roots.push(CommitRoot {
            summary,
            metadata,
            install_git: None,
            prepared_git,
            source_evidence: None,
        });
        git_sources.push((head, remote_url));
    }
    for (parent, index, dependency) in &dependencies {
        let remote_path = format!(
            "{}/{}",
            parent_remote_path(&outputs[*parent].remote_path),
            sanitize_path_segment(&dependency.remote_name)
        );
        outputs[*parent]
            .validation_dependencies
            .push(RunnerValidationDependencySyncOutput {
                id: dependency.remote_name.clone(),
                role: "validation_dependency".into(),
                local_path: dependency.local_path.display().to_string(),
                remote_path: remote_path.clone(),
                prepare_cache: Some(dependency.prepared.outcome.as_str().into()),
            });
        summaries[*index].remote_path = remote_path.clone();
        commit_roots[*index].summary.remote_path = remote_path.clone();
        commit_roots[*index].metadata.remote_path = remote_path;
        commit_roots[*index].source_evidence = Some(dependency.source_evidence.clone());
    }
    control.stage(&format!(
        "scanning ({} files)",
        outputs
            .iter()
            .map(|output| output.counts.files)
            .sum::<usize>()
    ));
    let plan = PlanRequest {
        lab_contract_version: CONTRACT,
        roots: summaries,
        cook_probe: None,
    };
    let response = timer.time("stage.lab.source_materialization.plan", || {
        write_json(&transfer.path().join("plan.json"), &plan)?;
        control.stage("planning on runner");
        control.checkpoint()?;
        invoke(runner, transfer.path(), None, control)
    })?;
    let response: PlanResponse = homeboy_core::transport_json::decode(
        "workspace_plan_response",
        &serde_json::to_vec(&response).map_err(io)?,
    )?;
    let version = response.lab_contract_version;
    if version != CONTRACT {
        return Err(io(format!(
            "Lab contract version mismatch: received {version}, expected {CONTRACT}; run homeboy runner refresh-homeboy {runner_id}"
        )));
    }
    let inventory = super::blobs::inventory(&plan.roots)?;
    let missing_bytes: u64 = response
        .missing
        .iter()
        .map(|d| {
            inventory
                .get(d)
                .copied()
                .ok_or_else(|| io("plan requested unknown digest"))
        })
        .collect::<Result<Vec<_>>>()?
        .iter()
        .sum();
    for output in &mut outputs {
        let stats = super::super::types::SnapshotTransferStats {
            missing_blobs: response.missing.len() as u64,
            missing_bytes,
            total_blobs: inventory.len() as u64,
            total_bytes: inventory.values().sum(),
            reused: ByteFileCounts {
                files: inventory.len().saturating_sub(response.missing.len()),
                bytes: inventory
                    .values()
                    .sum::<u64>()
                    .saturating_sub(missing_bytes),
            },
            transferred: ByteFileCounts {
                files: response.missing.len(),
                bytes: missing_bytes,
            },
            final_size: output.counts,
        };
        output.materialization_plan.snapshot_transfer = Some(stats);
    }
    let mut requirement = SnapshotFilesystemRequirement {
        bytes: 0,
        inodes: 0,
    };
    for root in &plan.roots {
        let root_requirement = super::blobs::assembled_size(root);
        requirement.bytes = requirement.bytes.saturating_add(root_requirement.bytes);
        requirement.inodes = requirement.inodes.saturating_add(root_requirement.inodes);
    }
    requirement.bytes = requirement.bytes.saturating_add(missing_bytes);
    requirement.inodes += response.missing.len() as u64;
    let probe = SnapshotFilesystemProbe {
        identity: format!("runner:{runner_id}:{workspace_root}"),
        path: workspace_root.into(),
        role: "runner snapshot destination",
        available_bytes: response.available_bytes,
        available_inodes: response.available_inodes,
    };
    if runner_workspace_disk_is_critical(RunnerWorkspaceDiskProbe {
        available_bytes: response.available_bytes,
        total_bytes: response.total_bytes,
        available_inodes: (response.available_inodes != u64::MAX)
            .then_some(response.available_inodes),
        total_inodes: None,
    }) || !snapshot_probe_has_capacity(&probe, requirement)
    {
        return Err(snapshot_capacity_error(&probe, requirement, runner, None));
    }
    control.stage("reserving sync storage");
    control.checkpoint()?;
    let admission = timer.time("stage.lab.source_materialization.storage_admission", || {
        SnapshotFilesystemAdmission::acquire(
            roots.data(),
            transfer.path().to_path_buf(),
            &[probe],
            requirement,
            runner,
        )
    })?;
    control.checkpoint()?;
    control.stage("preparing Git bundles");
    let mut bundle_bytes = 0u64;
    for (index, ((head, remote_url), root)) in git_sources
        .into_iter()
        .zip(commit_roots.iter_mut())
        .enumerate()
    {
        let Some(head) = head else { continue };
        let local_path = PathBuf::from(&outputs[index].local_path);
        let local_path = local_path.as_path();
        let options = &requests[index].0;
        let refs = super::super::git::controller_bundle_refs(
            "HEAD",
            options.changed_since_base.as_deref(),
            &options.git_fetch_refs,
        );
        source_materialization::validate_sanitized_git_remote(&remote_url)?;
        let mut cached = response
            .tips
            .get(index)
            .ok_or_else(|| io("plan root count mismatch"))?
            .clone();
        let mut fetched = false;
        let mut fallback_reason = None;
        let mut required = None;
        let mut verified = Vec::new();
        if reuse_cached_git
            && response.cached_git_install_supported
            && !options.controller_routed_git
            && !source_materialization::controller_routes_source(runner, &remote_url)
            && super::origin::allowed(&remote_url)
        {
            let (commits, pins) =
                timer.time::<_, Error>("stage.lab.source_materialization.source_pins", || {
                    let commits =
                        super::super::git::bundled_ref_commits(local_path, &refs, control)?;
                    let pins = super::cook_cost::source_pins(local_path, &head, &commits, control);
                    Ok((commits, pins))
                })?;
            required = Some(commits);
            match timer.time("stage.lab.source_materialization.runner_fetch", || {
                super::cook_cost::fetch_cook_source(
                    runner,
                    &root.summary.object_cache,
                    &remote_url,
                    pins,
                    control,
                )
            }) {
                Ok(inventory) => {
                    fetched = inventory.fetched;
                    fallback_reason = inventory.failure.map(|reason| reason.as_str());
                    verified = inventory.verified;
                    cached.extend(verified.iter().cloned());
                }
                Err(_) => fallback_reason = Some("runner_origin_fetch_unavailable"),
            }
            control.checkpoint()?;
        }
        outputs[index].materialization_plan.fallback_reason = fallback_reason.map(str::to_owned);
        root.metadata.fallback_reason = fallback_reason.map(str::to_owned);
        let (branch, from_cache) = timer.time::<_, Error>(
            "stage.lab.source_materialization.git_install_preflight",
            || {
                let branch = control
                    .read_git_evidence(local_path, &["symbolic-ref", "--short", "HEAD"])
                    .ok();
                let from_cache = reuse_cached_git
                    && response.cached_git_install_supported
                    && cached.contains(&head)
                    && ((verified.contains(&head)
                        && required
                            .as_deref()
                            .unwrap_or_default()
                            .iter()
                            .all(|sha| verified.contains(sha)))
                        || super::super::git::source_refs_covered_by_head(
                            local_path,
                            &head,
                            &refs[1..],
                            control,
                        ));
                if !from_cache {
                    super::super::git::validate_controller_git_bundle_source(local_path, control)?;
                }
                Ok((branch, from_cache))
            },
        )?;
        if from_cache {
            root.install_git = Some(GitInstall {
                head,
                branch,
                remote_url,
                sha256: String::new(),
                from_cache: true,
                prerequisites: Vec::new(),
                retain: required.unwrap_or_default(),
            });
            let mode = if fetched {
                GitMaterializationMode::RunnerOriginFetch
            } else {
                GitMaterializationMode::RunnerObjectCache
            }
            .as_str();
            outputs[index]
                .materialization_plan
                .actual_materialization_mode = Some(mode.into());
            root.metadata.actual_materialization_mode = Some(mode.into());
            outputs[index].materialization_plan.bundle_bytes = Some(0);
            continue;
        }
        let mut prerequisites = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .time::<_, homeboy_core::Error>(
            "stage.lab.source_materialization.delta_computation",
            || {
                let tips = if reuse_cached_git {
                    cached.as_slice()
                } else {
                    &[]
                };
                super::super::git::bundle_prerequisites(local_path, &head, tips, control)
            },
        )?;
        if verified.contains(&head) {
            prerequisites.push(head.clone());
        }
        PhaseTimer::current().time(
            "stage.lab.source_materialization.bundle_object_closure",
            || {
                super::super::git::hydrate_controller_bundle_range(
                    local_path,
                    &refs,
                    &prerequisites,
                    control,
                )
            },
        )?;
        let bundle = transfer
            .path()
            .join(index.to_string())
            .join("workspace.bundle");
        homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .time::<_, homeboy_core::Error>(
                if prerequisites.is_empty() {
                    "stage.lab.source_materialization.bundle_build"
                } else {
                    "stage.lab.source_materialization.delta_bundle_build"
                },
                || {
                    let output = super::super::git::create_controller_bundle(
                        local_path,
                        &bundle,
                        &refs,
                        &prerequisites,
                        "build batch Git bundle",
                        control,
                    )?;
                    child_output(output, "build batch Git bundle")
                },
            )?;
        let digest = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .time::<_, homeboy_core::Error>(
            "stage.lab.source_materialization.bundle_hash",
            || super::super::snapshot::snapshot_file_sha256(&bundle, control),
        )?;
        let (retain, bytes) =
            timer.time::<_, Error>("stage.lab.source_materialization.bundle_metadata", || {
                let retain = match required {
                    // Bundle preparation can fetch objects. Only carry forward
                    // resolutions of immutable object IDs, not movable refs.
                    Some(commits)
                        if refs[1..].iter().all(|reference| {
                            matches!(reference.len(), 40 | 64)
                                && reference.bytes().all(|byte| byte.is_ascii_hexdigit())
                                && commits.iter().any(|commit| commit == reference)
                        }) =>
                    {
                        commits
                    }
                    _ => super::super::git::bundled_ref_commits(local_path, &refs, control)?,
                };
                let bytes = fs::metadata(&bundle)
                    .materialization("metadata", &bundle, "controller")?
                    .len();
                Ok((retain, bytes))
            })?;
        bundle_bytes = bundle_bytes.saturating_add(bytes);
        let mode = if fetched && fallback_reason.is_none() {
            GitMaterializationMode::RunnerOriginFetch
        } else {
            GitMaterializationMode::ControllerBundle
        }
        .as_str();
        outputs[index]
            .materialization_plan
            .actual_materialization_mode = Some(mode.into());
        root.metadata.actual_materialization_mode = Some(mode.into());
        outputs[index].materialization_plan.bundle_bytes = Some(bytes);
        root.install_git = Some(GitInstall {
            from_cache: false,
            head: head.clone(),
            branch,
            remote_url,
            sha256: digest.clone(),
            prerequisites: prerequisites.clone(),
            retain,
        });
        let provenance = super::super::types::ControllerGitBundleProvenance {
            provenance: "controller_git_bundle",
            source_sha: head,
            source_refs: refs,
            prerequisites,
            sha256: digest,
            cleanup_owner: "runner",
            cleanup_ttl: "PT0S",
        };
        root.metadata.source_transfer = Some(serde_json::to_value(&provenance).map_err(io)?);
        outputs[index].materialization_plan.controller_git_bundle = Some(provenance);
    }
    timer.time("stage.lab.source_materialization.commit_manifest", || {
        write_json(
            &transfer.path().join("commit.json"),
            &CommitRequest {
                lab_contract_version: response.lab_contract_version,
                roots: commit_roots,
            },
        )
    })?;
    control.stage(&format!(
        "transferring 0/{:.2} MB",
        missing_bytes as f64 / 1_000_000.0
    ));
    let transfer_started = Instant::now();
    let committed = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
        .time::<_, homeboy_core::Error>("stage.lab.source_materialization.commit", || {
            super::super::control::materialization_step(
                "stage.lab.source_materialization.transfer_apply_verify",
                !reuse_cached_git,
                || {
                    invoke(
                        runner,
                        transfer.path(),
                        Some((&sources, &response.missing)),
                        control,
                    )
                },
            )
        })
        .map_err(|mut error| {
            error.details["transfer_duration_ms"] =
                serde_json::json!(transfer_started.elapsed().as_millis() as u64);
            error.details["workspace_effect"] = serde_json::json!({
                "runner_id": runner_id, "status": "commit_interrupted_or_unobserved",
                "roots": plan.roots.iter().map(|root| &root.remote_path).collect::<Vec<_>>(),
            });
            error
        })?;
    if bundle_bytes > 0 {
        timer.time_ok(
            "stage.lab.source_materialization.bundle_throughput_record",
            || {
                super::super::git::record_bundle_throughput(
                    runner,
                    bundle_bytes.saturating_add(missing_bytes),
                    transfer_started.elapsed(),
                )
            },
        );
    }
    timer.time_ok("stage.lab.source_materialization.transfer_cleanup", || {
        drop(admission);
        drop(transfer);
    });
    control.checkpoint()?;
    for (index, output) in outputs.iter_mut().enumerate() {
        if let Some(value) = committed
            .get("synthetic")
            .and_then(|v| v.get(index))
            .filter(|v| !v.is_null())
        {
            output.current_workspace.synthetic_checkout_commit =
                value["synthetic_commit"].as_str().map(str::to_string);
            output.current_workspace.synthetic_checkout_ref =
                value["synthetic_ref"].as_str().map(str::to_string);
            output.current_workspace.synthetic_checkout_tree =
                value["synthetic_tree"].as_str().map(str::to_string);
        }
    }
    outputs.truncate(original_count);
    Ok(outputs)
}

pub(super) fn invoke(
    runner: &Runner,
    directory: &Path,
    blobs: Option<(
        &std::collections::BTreeMap<String, super::blobs::Source>,
        &[String],
    )>,
    control: &WorkspaceControl,
) -> Result<serde_json::Value> {
    control.checkpoint()?;
    #[cfg(test)]
    INVOCATIONS.with(|counter| counter.set(counter.get() + 1));
    let local = runner.kind == RunnerKind::Local
        || super::super::util::ssh_client_for_runner(runner)
            .is_ok_and(|(_, client)| client.is_local);
    let root = runner
        .workspace_root
        .as_deref()
        .ok_or_else(|| io("runner has no workspace root"))?;
    let _scratch = local.then(|| crate::staging_temp::Scope::new(Path::new(root)));
    if local && blobs.is_none() {
        let response = materialization_plan_controlled(&directory.join("plan.json"), control)?;
        control.checkpoint()?;
        return Ok(response);
    }
    let incoming = if local {
        Some(crate::staging_temp::dir().materialization(
            "create tempdir",
            Path::new(root),
            "runner",
        )?)
    } else {
        None
    };
    let phase = control.transfer_phase().filter(|_| blobs.is_some());
    let transfer = phase.map(|phase| {
        let guard = PhaseTimer::current().into_wall_guard(format!("{phase}.transfer"));
        if let Some((mode, bundle_bytes)) = control.gate_transfer_evidence() {
            guard
                .with_attribute("materialization_path", mode)
                .with_attribute("bundle_bytes", bundle_bytes)
        } else {
            guard
        }
    });
    let timer = PhaseTimer::current();
    let checkout = std::sync::Mutex::new(None);
    let checkout_slot = &checkout;
    let response = super::blobs::pipe(
        move |writer| {
            let mut archive = tar::Builder::new(writer);
            archive.follow_symlinks(false);
            if let Some((sources, missing)) = blobs {
                let payloads = staged_payloads(directory)?;
                let total = missing
                    .iter()
                    .filter_map(|digest| sources.get(digest))
                    .map(|source| source.metadata.len())
                    .chain(payloads.iter().map(|(_, _, metadata)| metadata.len()))
                    .sum();
                let mut meter = TransferMeter {
                    phase: transfer,
                    control,
                    total,
                    sent: 0,
                    started: Instant::now(),
                    sampled: Instant::now(),
                    sampled_bytes: 0,
                };
                meter.sample();
                let streamed = (|| -> Result<()> {
                    for digest in missing {
                        control.checkpoint()?;
                        sources
                            .get(digest)
                            .ok_or_else(|| io("missing source blob"))?
                            .append_with_progress(
                                &mut archive,
                                &PathBuf::from("blobs").join(super::blobs::key(digest)?),
                                control,
                                |bytes| meter.advance(bytes),
                            )?;
                    }
                    for (name, path, metadata) in payloads {
                        append_staged_payload(&mut archive, &name, &path, &metadata, &mut meter)?;
                    }
                    Ok(())
                })();
                meter.update_span();
                if let Some(phase) = &mut meter.phase {
                    phase.complete(streamed.is_err());
                }
                streamed?;
                control.stage("applying on runner (transfer complete)");
                if let Some(phase) = phase {
                    let mut guard = timer.into_wall_guard(format!("{phase}.checkout"));
                    guard.observe();
                    *checkout_slot.lock().unwrap() = Some(guard);
                }
            }
            // The declaration is the seal: never send it after a failed stability
            // check, even when an extractor accepts an otherwise partial archive.
            let name = if blobs.is_some() {
                "commit.json"
            } else {
                "plan.json"
            };
            archive
                .append_path_with_name(directory.join(name), name)
                .materialization("archive", &directory.join(name), "controller")?;
            archive
                .finish()
                .materialization("finish archive", directory, "controller")
        },
        |reader| {
            if let Some(incoming) = &incoming {
                tar::Archive::new(reader)
                    .unpack(incoming.path())
                    .materialization("unpack", incoming.path(), "runner")?;
                #[cfg(test)]
                BEFORE_COMMIT.with(|hook| hook.take().map(|hook| hook()));
                materialization_commit_controlled(incoming.path(), control)
            } else {
                let binary = crate::remote_runner_homeboy_path(runner, "materialize Lab sources")?;
                let remote = materialization_script(root, binary, blobs.is_some());
                let command = super::super::util::shell_command_for_runner(runner, &remote)?;
                let mut output = control
                    .output_with_stdin(
                        Command::new("bash").args(["-o", "pipefail", "-c", &command]),
                        reader,
                        "runner materialization call",
                    )
                    .map_err(|mut error| {
                        if blobs.is_some()
                            && error.details["workspace_sync"]["command_started"] == true
                        {
                            error.details["workspace_sync"]["remote_effect_uncertain"] =
                                serde_json::json!(true);
                        }
                        error
                    })?;
                if !output.status.success() {
                    if output.stdout.is_empty() && output.stderr.is_empty() {
                        output.stderr = format!(
                            "materialization transport exited {} without a remote failure marker; runner={}; operation={}; remote script was not observed (check SSH wrapper and blob_stream_producer evidence)",
                            output.status, runner.id, if blobs.is_some() { "commit" } else { "plan" },
                        ).into_bytes();
                    }
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    if homeboy_core::error::message_reports_storage_exhaustion(&stderr) {
                        return Err(remote_materialization_enospc(root, &stderr));
                    }
                    return super::super::util::shell_output_failure(output, "runner materialization call").map(|()| serde_json::Value::Null).map_err(|mut error| {
                    if error.message.contains("contract version mismatch") {
                        error.message.push_str(&format!("; run homeboy runner refresh-homeboy {}", runner.id));
                    }
                    if blobs.is_some() && error.code == ErrorCode::RunnerLabTransportFailure { error.details["workspace_sync"] = serde_json::json!({"command_started": true, "remote_effect_uncertain": true}); }
                    error
                });
                }
                json(&output.stdout)
            }
        },
    );
    if let Some(mut guard) = checkout.into_inner().unwrap() {
        if control.gate_transfer_evidence().is_some() {
            let measured = response.as_ref().ok().and_then(|response| {
                serde_json::from_value::<super::gate_tree::GateCheckout>(
                    response["gate_checkouts"][0].clone(),
                )
                .ok()
            });
            if let Some(measured) = measured {
                // Use runner elapsed time, not its potentially skewed clock.
                let (duration, usage) = measured.phase_measurement();
                guard.complete_measured(false, duration, usage);
            } else {
                guard.complete(true);
            }
        } else {
            guard.complete(response.is_err());
        }
    }
    let response = response?;
    control.checkpoint()?;
    Ok(response)
}

fn remote_materialization_enospc(root: &str, stderr: &str) -> Error {
    let number = |prefix| {
        stderr
            .lines()
            .find_map(|line| line.strip_prefix(prefix)?.parse::<u64>().ok())
    };
    homeboy_core::capacity::storage_exhaustion_at(
        &Path::new(root).join(".homeboy-tmp"),
        number("homeboy capacity bytes_kib=").map(|blocks| blocks.saturating_mul(1024)),
        number("homeboy capacity inodes="),
        super::super::util::bounded_command_output(stderr.as_bytes()),
    )
    .with_retryable(true)
}

#[test]
fn materialization_enospc_reports_the_remote_filesystem_and_dimension() {
    for (bytes, inodes, dimension) in [(100, 0, "inodes exhausted"), (0, 100, "bytes exhausted")] {
        let error = remote_materialization_enospc("/lab", &format!(
            "mktemp: No space left on device\nhomeboy capacity bytes_kib={bytes}\nhomeboy capacity inodes={inodes}"
        ));
        assert!(error.is_storage_exhausted());
        assert!(error.message.contains("/lab/.homeboy-tmp"));
        assert!(error.message.contains(dimension));
    }
}

/// The EXIT trap covers setup, extraction, binary execution and response read.
/// Preserve the original status even if evidence collection or cleanup fails.
pub(super) fn materialization_script(root: &str, binary: &str, commit: bool) -> String {
    format!(
        "set -eu; stage=''; phase=setup; trap 'rc=$?; trap - EXIT; if [ \"$rc\" -ne 0 ]; then printf \"materialization failed rc=%s phase=%s stage=%s\\n\" \"$rc\" \"$phase\" \"$stage\" >&2; if [ -n \"$stage\" ]; then ls -la \"$stage\" >&2 || :; if [ -f \"$stage/response.json\" ]; then cat \"$stage/response.json\" >&2 || :; fi; fi; fi; if [ -n \"$stage\" ]; then rm -rf \"$stage\" || :; fi; exit \"$rc\"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM; {setup}; phase=extract; tar -p -C \"$stage\" -xf -; phase=execute; {binary} runner workspace materialization --input \"$stage{input}\" --response \"$stage/response.json\" {commit} >&2; phase=response; cat \"$stage/response.json\"",
        setup = super::materialization_stages::setup_command(root),
        binary = posix_quote_arg(binary),
        input = if commit { "" } else { "/plan.json" },
        commit = if commit { "--commit" } else { "" },
    )
}

#[cfg(test)]
thread_local! { pub(crate) static BEFORE_COMMIT: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) }; }
#[cfg(test)]
thread_local! { pub(crate) static INVOCATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
