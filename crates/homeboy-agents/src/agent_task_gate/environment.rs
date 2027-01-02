use super::*;
use homeboy_core::component::Component;
use homeboy_core::extension::isolated_home::link_declared_home_paths;

mod pin_source;
mod pinned_extension;
#[cfg(unix)]
mod prepared_extension;
pub(super) use pinned_extension::missing_extension_diagnostic;
#[cfg(all(test, unix))]
pub(super) use pinned_extension::TEST_SETUP_BINARY;
use pinned_extension::*;

/// Prefix of the diagnostic naming unprovisioned extensions.
pub(super) const MISSING_GATE_EXTENSIONS: &str =
    "the gate environment is missing declared extension";

pub(super) struct SelectedGateEnvironment {
    pub(super) report: AgentTaskGateEnvironment,
    pub(super) values: BTreeMap<String, String>,
    pub(super) hydrate_rust_cache: bool,
    pub(super) isolate_download_cache: bool,
    pub(super) admitted_component_id: Option<String>,
    pub(super) component_cwd: Option<String>,
    pub(super) named_extensions: Vec<String>,
    /// Isolated HOME, when the policy isolates it.
    pub(super) isolated_home: Option<PathBuf>,
    pub(super) extension_sources: Vec<AgentTaskGateExtensionSource>,
    // Remove private tooling state before releasing the target lease, including
    // on an early return before the gate starts.
    pub(super) _pooled_rust_overlay: Option<PooledRustOverlay>,
    pub(super) _cargo_target: Option<homeboy_core::cleanup::ManagedCargoTarget>,
    pub(super) _scratch: Option<homeboy_core::engine::temp::WorkloadScratch>,
    pub(super) _lookup_root: Option<tempfile::TempDir>,
    pub(super) _input_leases: Vec<File>,
    #[cfg(unix)]
    pub(super) _download_caches: Vec<homeboy_core::engine::temp::SharedRuntimeCache>,
    pub(super) _rust_overlay: Option<tempfile::TempDir>,
    #[cfg(unix)]
    pub(super) prepared_extension_cache_root: PathBuf,
    #[cfg(unix)]
    pub(super) pin_source_cache_root: PathBuf,
    #[cfg(unix)]
    pub(super) _prepared_extensions: Vec<homeboy_core::engine::temp::SharedRuntimeCache>,
}

pub(super) struct PooledRustOverlay(PathBuf);

impl Drop for PooledRustOverlay {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The component a gate prepares its environment for, as the registry and the
/// gate checkout describe it now. Resolution starts several Git processes, so
/// each gate resolves once and passes the result on; it is never kept for a
/// later gate, which may find the checkout moved or re-pointed. An
/// unresolvable component is `None` and the gate reports its own error.
pub fn resolve_gate_component(
    policy: &AgentTaskGateEnvironmentPolicy,
    cwd: &Path,
) -> Option<Component> {
    let component_path = match policy.component_cwd.as_deref() {
        Some(relative) => {
            let root = homeboy_core::git::repo_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
            if relative.is_empty() {
                root
            } else {
                homeboy_core::resolve_contained_local_path(&root, relative, "component_cwd").ok()?
            }
        }
        None => cwd.to_path_buf(),
    };
    homeboy_core::component::resolve_effective(
        policy.admitted_component_id.as_deref(),
        Some(&component_path.to_string_lossy()),
        None,
    )
    .ok()
}

impl SelectedGateEnvironment {
    /// Expose the admitted and checkout sibling components' linked extensions
    /// inside an isolated gate HOME (#15383, #17569).
    ///
    /// HOME isolation keeps host config and credentials out of gates, but it
    /// also hid every installed extension, so the canonical gate for an
    /// extension-backed component (`homeboy review test <component>`) could
    /// never run. Extensions are resolved on the host executing the gate (the
    /// Lab runner for Lab gates), so no controller path crosses the boundary.
    /// They are symlinked, not copied: installed extension trees carry
    /// `vendor/` and `node_modules/` (hundreds of MB) and the extension loader
    /// already follows linked extension directories. Sibling non-extension
    /// directories under `extensions/` are shared assets (e.g. `scripts/`,
    /// `dependency-adapters/`) referenced by extensions and are linked too.
    /// Explicit inputs take precedence. Only a failed pin required by the
    /// current gate prevents execution; sibling failures remain in the report.
    /// Preflight and execution both use this setup, including test secrets.
    pub(super) fn configure_component_inputs(
        &mut self,
        component: Option<&Component>,
        cwd: &Path,
        gate_argvs: &[Vec<String>],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Error>> {
        self.register_admitted_component(cwd)?;
        let required = required_extension_ids(component, &self.named_extensions, cwd, gate_argvs);
        self.configure_linked_extensions(cwd, &required, cancelled)?;
        self.carry_declared_secret_env(component, cwd, gate_argvs);
        Ok(self.pinned_extension_error(&required))
    }

    /// Register the admitted component inside an isolated gate HOME, at the
    /// checkout the gate runs in.
    ///
    /// HOME isolation hides the host's component registry, so the canonical
    /// gate `homeboy review test <component>` could only resolve a component
    /// whose repository ships a portable `homeboy.json`; a registry-only
    /// component failed with `component.not_found`. The host's registration
    /// (when it has one) is carried with `local_path` rebound to the gate
    /// checkout, so no host path crosses the boundary.
    pub(super) fn register_admitted_component(&mut self, cwd: &Path) -> Result<()> {
        let (Some(home), Some(id)) = (
            self.isolated_home.as_deref(),
            self.admitted_component_id.as_deref(),
        ) else {
            return Ok(());
        };
        let file = format!("{id}.json");
        let host_registration = homeboy_core::paths::components()
            .ok()
            .and_then(|host| fs::read(host.join(&file)).ok())
            .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
            .filter(serde_json::Value::is_object);
        let mut registration = host_registration.unwrap_or_else(|| json!({}));
        // Gates materialize the repository, not just the admitted package.
        // Retain its repo-relative path before the isolated XDG root hides
        // the host registration. If that path is unavailable on this host (as
        // with controller registrations on Lab), use the Cook's admitted
        // package path; root components keep the checkout-root fallback.
        let component_path = registration
            .get("local_path")
            .and_then(serde_json::Value::as_str)
            .map(|path| PathBuf::from(shellexpand::tilde(path).into_owned()))
            .and_then(|path| {
                let path = path.canonicalize().ok()?;
                let root = homeboy_core::git::repo_root(&path)?;
                let relative = path.strip_prefix(root).ok()?;
                let workspace_root =
                    homeboy_core::git::repo_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
                Some(workspace_root.join(relative))
            })
            .map(Ok)
            .unwrap_or_else(|| match self.component_cwd.as_deref() {
                Some(relative) if !relative.is_empty() => {
                    let root =
                        homeboy_core::git::repo_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
                    homeboy_core::resolve_contained_local_path(&root, relative, "component_cwd")
                }
                _ => Ok(cwd.to_path_buf()),
            })?;
        registration["local_path"] = json!(component_path.to_string_lossy());
        let components = homeboy_core::paths::components_in_root(&home.join(".config/homeboy"));
        let io_error = |error: std::io::Error| {
            Error::internal_io(
                error.to_string(),
                Some("register gate component".to_string()),
            )
        };
        fs::create_dir_all(&components).map_err(io_error)?;
        let bytes = serde_json::to_vec_pretty(&registration)
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
        fs::write(components.join(file), bytes).map_err(io_error)
    }

    /// Carry the declared test secrets of the admitted component and of every
    /// component the gate commands test into the gate (#19187).
    ///
    /// `replace` mode clears the child environment and HOME isolation hides
    /// Homeboy's secret mappings, so a nested `homeboy review test` could never
    /// see the secrets its test extension declares (for example a WordPress
    /// test database), even when the executing host (or the Lab runner, from
    /// its `secret_env` refs) supplied them to this process (#15824). Only the
    /// names the component's test capability declares are carried, only when
    /// present here, and the report records names, never values.
    pub(super) fn carry_declared_secret_env(
        &mut self,
        component: Option<&Component>,
        cwd: &Path,
        gate_argvs: &[Vec<String>],
    ) {
        let names =
            super::gate_test_secret_env_names(component, cwd, gate_argvs.iter().map(Vec::as_slice));
        self.carry_secret_env_names(&names, |name| std::env::var(name).ok());
    }

    pub(super) fn carry_secret_env_names(
        &mut self,
        names: &[String],
        lookup: impl Fn(&str) -> Option<String>,
    ) {
        for name in names {
            if self.values.contains_key(name) {
                continue;
            }
            if let Some(value) = lookup(name).filter(|value| !value.is_empty()) {
                self.values.insert(name.clone(), value);
                self.report.declared_secret_env.push(name.clone());
            }
        }
    }

    /// Materialize recorded revisions in the gate's own store, before linking
    /// any host fallback extensions or shared assets.
    fn provision_gate_extensions(
        &mut self,
        host_extensions: &Path,
        destination_root: &Path,
        ids: &std::collections::BTreeSet<String>,
        explicit: &mut std::collections::BTreeSet<String>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        let mut phase = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .into_guard("stage.extension_provisioning");
        let mut counts = pin_source::PinCounts::default();
        let result = self.provision_extensions(
            host_extensions,
            destination_root,
            ids,
            explicit,
            cancelled,
            &mut counts,
        );
        phase = phase
            .with_attribute("current", counts.current as u64)
            .with_attribute("cached", counts.cached as u64)
            .with_attribute("fetched", counts.fetched as u64);
        phase.complete(result.as_ref().map_or(true, |failed| *failed));
        result.map(|_| ())
    }

    fn provision_extensions(
        &mut self,
        host_extensions: &Path,
        destination_root: &Path,
        ids: &std::collections::BTreeSet<String>,
        explicit: &mut std::collections::BTreeSet<String>,
        cancelled: &dyn Fn() -> bool,
        counts: &mut pin_source::PinCounts,
    ) -> Result<bool> {
        let mut pending = Vec::new();
        for id in ids {
            if explicit.contains(id)
                || id.is_empty()
                || id.contains(['/', '\\'])
                || id == "."
                || id == ".."
            {
                continue;
            }
            let source = self
                .extension_sources
                .iter()
                .find(|source| &source.id == id)
                .cloned();
            let host = host_extensions.join(id);
            let revision = source
                .as_ref()
                .and_then(|source| source.revision.as_deref());
            if host.is_dir()
                && revision.is_none_or(|revision| {
                    homeboy_core::extension::lifecycle::read_recorded_source_revision(&host)
                        .as_deref()
                        == Some(revision)
                })
            {
                counts.current += usize::from(source.is_some());
                continue;
            }
            pending.push((id, host, source));
        }
        #[cfg(unix)]
        let mut staged = pin_source::stage_pins(
            &self.pin_source_cache_root,
            destination_root,
            pending.iter().filter_map(|(_, _, source)| source.as_ref()),
            counts,
            cancelled,
        )?;
        let mut failed = false;
        for (id, host, source) in pending {
            let failure = match source.as_ref() {
                Some(source) => {
                    #[cfg(unix)]
                    let cached = staged.remove(id);
                    #[cfg(not(unix))]
                    let cached: Option<Result<pin_source::StagedSource>> = None;
                    let provisioned = cached
                        .unwrap_or_else(|| pin_source::stage_private(destination_root, source))
                        .and_then(|staged| {
                            self.provision_recorded_extension(
                                destination_root,
                                &host,
                                source,
                                &staged.path(),
                                cancelled,
                            )
                        });
                    match provisioned {
                        Ok(true) => continue, // Link the matching runner install below.
                        Ok(false) => {
                            explicit.insert(id.clone());
                            continue;
                        }
                        Err(error) if error.details["gate_disposition"] == "cancelled" => {
                            return Err(error)
                        }
                        Err(error) => {
                            explicit.insert(id.clone()); // Never fall back for an unsatisfied pin.
                            failed = true;
                            Some(error.to_string())
                        }
                    }
                }
                None => None, // A sibling can declare an extension this gate never uses.
            };
            self.report
                .unprovisioned_extensions
                .push(AgentTaskGateUnprovisionedExtension::new(
                    id,
                    source.as_ref(),
                    failure,
                ));
        }
        Ok(failed)
    }

    fn provision_recorded_extension(
        &mut self,
        destination_root: &Path,
        host: &Path,
        source: &AgentTaskGateExtensionSource,
        staged: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<bool> {
        let id = &source.id;
        let pinned = staged.join(id);
        if host.is_dir() && same_installed_source(&pinned, host).unwrap_or(false) {
            return Ok(true);
        }
        fs::create_dir_all(destination_root)?;
        if self._lookup_root.is_some() {
            place_pinned_extension(&pinned, destination_root, id, |from, to| {
                homeboy_core::io::copy_tree(
                    from,
                    to,
                    "copy pin for gate lookup",
                    homeboy_core::io::EntryPolicy::PreserveSymlinks,
                )
            })?;
            return Ok(false);
        }
        #[cfg(unix)]
        self.link_prepared_extension(staged, destination_root, source, cancelled)?;
        #[cfg(not(unix))]
        {
            let _ = cancelled;
            return Err(Error::invalid_argument(
                "gate_environment.linked_extensions",
                "linking prepared extensions requires a Unix host",
            ));
        }
        #[cfg(unix)]
        Ok(false)
    }

    #[cfg(unix)]
    fn link_prepared_extension(
        &mut self,
        staged: &Path,
        destination_root: &Path,
        source: &AgentTaskGateExtensionSource,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        let id = &source.id;
        let prepared = prepared_extension::prepare_extension(self, staged, id, cancelled)?;
        let path = prepared.extensions.join(id);
        let manifest = homeboy_core::extension::catalog::load_extension_from_dir(&staged.join(id))?;
        let home = self.isolated_home.as_deref().expect("isolated gate HOME");
        let home_paths =
            link_declared_home_paths(&prepared.home, home, &manifest.isolated_home_paths)?;
        place_pinned_extension(&path, destination_root, id, link_gate_extension_path)?;
        self.report
            .linked_extensions
            .push(AgentTaskGateLinkedExtensionProvenance {
                id: id.clone(),
                source: path.display().to_string(),
                source_revision: homeboy_core::extension::lifecycle::read_source_revision_at(
                    &staged.join(id),
                ),
                destination: format!(".config/homeboy/extensions/{id}"),
                pinned: true,
                home_paths,
                preparation: Some(if prepared.reused {
                    AgentTaskGateExtensionPreparation::Reused
                } else {
                    AgentTaskGateExtensionPreparation::Prepared
                }),
            });
        self._prepared_extensions.push(prepared._lease);
        Ok(())
    }

    fn pinned_extension_error(
        &self,
        required: &std::collections::BTreeSet<String>,
    ) -> Option<Error> {
        let failures = self
            .report
            .unprovisioned_extensions
            .iter()
            .filter(|extension| extension.reason.is_some() && required.contains(&extension.id))
            .map(AgentTaskGateUnprovisionedExtension::diagnostic)
            .collect::<Vec<_>>();
        (!failures.is_empty()).then(|| {
            Error::new(
                homeboy_core::ErrorCode::InternalIoError,
                format!("{MISSING_GATE_EXTENSIONS}(s) {}", failures.join(", ")),
                json!({"gate_disposition": "unavailable", "stage": "extension_provisioning"}),
            )
            .with_retryable(true)
        })
    }

    fn configure_linked_extensions(
        &mut self,
        cwd: &Path,
        required: &std::collections::BTreeSet<String>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        let Some(home) = self.isolated_home.clone() else {
            return Ok(());
        };
        let mut ids = required.clone();
        include_checkout_extensions(&mut ids, cwd);
        let Ok(host_extensions) = homeboy_core::paths::extensions() else {
            return Ok(());
        };
        let mut explicit: std::collections::BTreeSet<String> = self
            .report
            .extension_inputs
            .iter()
            .map(|input| input.id.clone())
            .collect();
        let destination_root = home.join(".config/homeboy/extensions");
        self.provision_gate_extensions(
            &host_extensions,
            &destination_root,
            &ids,
            &mut explicit,
            cancelled,
        )?;
        let report = link_runner_extensions(&host_extensions, &destination_root, &ids, &explicit)?;
        let host_home = std::env::var_os("HOME").map(PathBuf::from);
        for linked in report {
            let declared = homeboy_core::extension::catalog::load_extension(&linked.id)
                .map(|manifest| manifest.isolated_home_paths)
                .unwrap_or_default();
            let home_paths = match host_home.as_deref() {
                Some(host_home) => link_declared_home_paths(host_home, &home, &declared)?,
                None => Vec::new(),
            };
            self.report
                .linked_extensions
                .push(AgentTaskGateLinkedExtensionProvenance {
                    destination: linked
                        .destination
                        .strip_prefix(&home)
                        .unwrap_or(&linked.destination)
                        .display()
                        .to_string(),
                    pinned: self
                        .extension_sources
                        .iter()
                        .any(|source| source.id == linked.id),
                    id: linked.id,
                    source: linked.source.display().to_string(),
                    source_revision: linked.source_revision,
                    home_paths,
                    preparation: None,
                });
        }
        Ok(())
    }

    pub(super) fn hydration_environment(
        &self,
    ) -> homeboy_core::deps::DependencyHydrationEnvironment {
        homeboy_core::deps::DependencyHydrationEnvironment {
            isolate_download_cache: self.isolate_download_cache,
            clear: self.report.mode == AgentTaskGateEnvironmentMode::Replace,
            remove: self
                .report
                .sanitized
                .iter()
                .map(|variable| variable.name.clone())
                .chain(
                    COOK_SUPERVISOR_PRIVATE_ENV_VARS
                        .iter()
                        .filter(|name| !self.values.contains_key(**name))
                        .map(|name| name.to_string()),
                )
                // It outranks the isolated home, so an inherited value would
                // connect the gate to the daemon supervising this Cook.
                .chain(
                    Some(homeboy_core::paths::DAEMON_STATE_DIR_ENV)
                        .filter(|name| {
                            self.isolated_home.is_some() && !self.values.contains_key(*name)
                        })
                        .map(str::to_string),
                )
                .chain(std::env::vars_os().filter_map(|(name, _)| {
                    let name = name.to_str()?;
                    (homeboy_core::runner_job_environment::is_runner_job_identity_env(name)
                        && !self.values.contains_key(name))
                    .then(|| name.to_string())
                }))
                .collect(),
            set: self.values.clone(),
        }
    }

    pub(super) fn apply(&self, process: &mut Command) {
        let environment = self.hydration_environment();
        if environment.clear {
            process.env_clear();
        }
        for name in environment.remove {
            process.env_remove(name);
        }
        process.envs(&environment.set);
    }

    pub(super) fn configure_rust_cache(&mut self, cwd: &Path) -> Result<()> {
        if !self.hydrate_rust_cache || !has_rust_cache_inputs(cwd) {
            return Ok(());
        }

        let identity = rust_cache_identity(cwd)?;
        let lockfile_hash = format!(
            "{:x}",
            Sha256::digest(fs::read(cwd.join("Cargo.lock")).map_err(
                |error| Error::internal_io(
                    error.to_string(),
                    Some("read Rust cache lockfile".to_string())
                ),
            )?)
        );
        let root = homeboy_core::paths::homeboy_data()
            .map_err(|error| error.with_hint(rust_cache_repair_command()))?
            .join("controller-state/gate-rust-cache");
        let cache = root.join(&identity);
        ensure_safe_rust_cache_root(&root)?;
        create_private_dir(&cache).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("create Rust gate cache {identity}")),
            )
            .with_hint(rust_cache_repair_command())
        })?;
        ensure_safe_rust_cache_root(&cache)?;

        let marker = cache.join("ready.json");
        let mut state = "hit";
        let mut wait_ms = None;
        let mut hydrate_ms = None;
        let toolchain_cargo_relative;
        let ready = valid_marker_toolchain_cargo(&marker, &identity, &cache)?;
        if let Some((relative, _)) =
            ready.filter(|(_, hash)| hash.as_deref() == Some(&lockfile_hash))
        {
            toolchain_cargo_relative = relative;
        } else {
            let lock_path = cache.join("hydrate.lock");
            let lock = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(&lock_path)
                .map_err(|error| {
                    Error::internal_io(
                        error.to_string(),
                        Some("open Rust gate cache lock".to_string()),
                    )
                })?;
            let started = Instant::now();
            loop {
                let acquired = match lock.try_lock_exclusive() {
                    Ok(acquired) => acquired,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
                    Err(error) => {
                        return Err(Error::internal_io(
                            error.to_string(),
                            Some("lock Rust gate cache".to_string()),
                        )
                        .with_hint(rust_cache_repair_command()));
                    }
                };
                if acquired {
                    break;
                }
                if started.elapsed() >= RUST_CACHE_LOCK_TIMEOUT {
                    return Err(Error::internal_io(
                        format!("timed out waiting for Rust gate cache {identity}"),
                        Some("hydrate Rust gate cache".to_string()),
                    )
                    .with_hint(rust_cache_repair_command()));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let waited = started.elapsed().as_millis();
            let ready = valid_marker_toolchain_cargo(&marker, &identity, &cache)?;
            if let Some((relative, _)) = ready
                .as_ref()
                .filter(|(_, hash)| hash.as_deref() == Some(&lockfile_hash))
            {
                state = if waited > 0 { "wait" } else { "hit" };
                wait_ms = (waited > 0).then_some(waited);
                toolchain_cargo_relative = relative.clone();
            } else {
                let started = Instant::now();
                let relative = hydrate_rust_cache_with_timeout(
                    cwd,
                    &cache,
                    RUST_CACHE_HYDRATION_TIMEOUT,
                    ready.as_ref().map(|(relative, _)| relative.as_path()),
                )?;
                hydrate_ms = Some(started.elapsed().as_millis());
                fs::write(
                    &marker,
                    serde_json::to_vec(&json!({
                        "schema": RUST_CACHE_SCHEMA,
                        "identity": identity,
                        "lockfile_hash": lockfile_hash,
                        "toolchain_cargo_relative": relative,
                    }))
                    .expect("serialize Rust cache marker"),
                )
                .map_err(|error| {
                    Error::internal_io(
                        error.to_string(),
                        Some("write Rust gate cache marker".to_string()),
                    )
                    .with_hint(rust_cache_repair_command())
                })?;
                state = if ready.is_some() {
                    "fetched"
                } else {
                    "hydrated"
                };
                wait_ms = (waited > 0).then_some(waited);
                toolchain_cargo_relative = relative;
                // A new identity just landed; bound the cache to the most
                // recent ones (Extra-Chill/homeboy#15447). Best effort: an
                // eviction failure never fails the gate.
                if let Err(error) = evict_stale_rust_cache_identities(
                    &root,
                    &identity,
                    RUST_CACHE_RETAINED_IDENTITIES,
                ) {
                    homeboy_core::log_status!(
                        "gate",
                        "Rust gate cache eviction skipped: {}",
                        error.message
                    );
                }
            }
        }
        let home = self.values.get("HOME").map(PathBuf::from).ok_or_else(|| {
            Error::validation_invalid_argument(
                "gate_environment.isolate_home",
                "Rust gate caching requires HOME isolation",
                None,
                None,
            )
        })?;
        let overlay = self.rust_overlay(&home)?;
        hydrate_gate_cargo(&cache.join("cargo"), &overlay.join("cargo"))?;
        hydrate_gate_rustup(&cache.join("rustup"), &overlay.join("rustup"))?;
        self.values.insert(
            "CARGO_HOME".to_string(),
            overlay.join("cargo").display().to_string(),
        );
        self.values.insert(
            "RUSTUP_HOME".to_string(),
            overlay.join("rustup").display().to_string(),
        );
        // The overlay carries only `toolchains/<name>`, no rustup default. Pin
        // the toolchain so every rustup proxy in the gate (nested `cargo fmt`,
        // checkouts without `rust-toolchain`) selects the one on PATH.
        if let Some(toolchain) = toolchain_cargo_relative.iter().nth(1) {
            self.values.insert(
                "RUSTUP_TOOLCHAIN".to_string(),
                toolchain.to_string_lossy().to_string(),
            );
        }
        let toolchain_bin = overlay
            .join("rustup")
            .join(&toolchain_cargo_relative)
            .parent()
            .expect("validated toolchain Cargo path has a parent")
            .to_path_buf();
        let inherited_path = self
            .values
            .get("PATH")
            .map(std::ffi::OsString::from)
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(toolchain_bin).chain(std::env::split_paths(&inherited_path)),
        )
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("configure Rust gate toolchain PATH".to_string()),
            )
        })?;
        self.values
            .insert("PATH".to_string(), path.to_string_lossy().to_string());
        self.report.rust_cache = Some(AgentTaskGateRustCacheEvidence {
            identity,
            state: state.to_string(),
            wait_ms,
            hydrate_ms,
        });
        Ok(())
    }

    fn rust_overlay(&mut self, home: &Path) -> Result<PathBuf> {
        let io = |error: std::io::Error| {
            Error::internal_io(error.to_string(), Some("prepare gate Rust overlay".into()))
        };
        if let Some(path) = self
            ._cargo_target
            .as_ref()
            .and_then(|target| target.gate_tooling_dir())
        {
            // Cargo fingerprints absolute registry source paths. Reset this
            // private overlay at the same path under the exclusive target lease;
            // never trust writable Cargo state left by a previous command.
            match fs::remove_dir_all(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(io(error)),
            }
            fs::create_dir(&path).map_err(io)?;
            self._pooled_rust_overlay = Some(PooledRustOverlay(path.clone()));
            return Ok(path);
        }
        let root = home.join(".homeboy-rust-cache");
        fs::create_dir_all(&root).map_err(io)?;
        let overlay = tempfile::tempdir_in(&root).map_err(io)?;
        let path = overlay.path().to_path_buf();
        self._rust_overlay = Some(overlay);
        Ok(path)
    }

    pub(super) fn configure_cargo_target(
        &mut self,
        component: Option<&Component>,
        cwd: &Path,
        override_enabled: Option<bool>,
        argv: &[String],
        materialized_workspace: Option<&Path>,
    ) -> Result<()> {
        if format_only_cargo_gate(argv) {
            return Ok(());
        }
        let enabled = override_enabled.unwrap_or_else(|| {
            component.is_some_and(|component| component.managed_execution.shared_cargo_target)
        });
        if !enabled {
            return Ok(());
        }
        // A declared or inherited `CARGO_TARGET_DIR` describes the environment
        // this gate runs in, not a target an operator chose for it. Forwarding
        // it as a caller-owned explicit target would put two concurrent gates
        // in one Cargo directory, which is the contention this lease removes.
        let acquire_started = Instant::now();
        let seed_started_at = chrono::Utc::now();
        let seed_started = Instant::now();
        let target = homeboy_core::cleanup::acquire_gate_cargo_target(
            "agent-task-gate",
            cwd,
            &self.values,
            materialized_workspace,
        )
        .map_err(placement::with_local_reserve_recovery)?;
        let seed_ms = seed_started.elapsed().as_millis();
        let acquire_ms = acquire_started.elapsed().as_millis();
        let bytes_before = target.size_bytes().ok();
        // An empty pooled output directory can still occupy filesystem blocks.
        let empty = bytes_before == Some(0)
            || (target.resolution() == "pooled"
                && fs::read_dir(target.target_dir())
                    .is_ok_and(|mut entries| entries.next().is_none()));
        let identity = target.store_identity();
        self.values.insert(
            "CARGO_TARGET_DIR".to_string(),
            target.target_dir().to_string_lossy().to_string(),
        );
        self.report.cargo_target = Some(AgentTaskGateCargoTargetEvidence {
            acquire_ms: Some(acquire_ms),
            seed_started_at: Some(seed_started_at),
            seed_ms: Some(seed_ms),
            seed_bytes: Some(0),
            growth_bytes: None,
            path: target.target_dir().to_string_lossy().to_string(),
            resolution: target.resolution().to_string(),
            owner: target.evidence().owner,
            identity,
            state: bytes_before.map(|_| if empty { "empty" } else { "reused" }.to_string()),
            bytes_before,
            bytes_after: None,
        });
        self._cargo_target = Some(target);
        Ok(())
    }

    pub(super) fn finish_cargo_target(
        &mut self,
        completed: bool,
        child_tree_reaped: bool,
    ) -> Result<Option<super::phases::AgentTaskGatePhase>> {
        let (Some(target), Some(evidence)) =
            (&mut self._cargo_target, &mut self.report.cargo_target)
        else {
            return Ok(None);
        };
        let started = Instant::now();
        evidence.bytes_after = target.measure_finished_gate(child_tree_reaped);
        let phase = (target.resolution() == "pooled" && child_tree_reaped).then(|| {
            super::phases::AgentTaskGatePhase {
                name: "cargo_target.measure_and_trim".into(),
                elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                read_at: Some(chrono::Utc::now()),
            }
        });
        evidence.growth_bytes = evidence
            .bytes_after
            .zip(evidence.bytes_before)
            .map(|(after, before)| after.saturating_sub(before));
        target.finish_gate_sources(completed)?;
        Ok(phase)
    }
}

// Only skip for commands we recognize in their entirety. Shell operators,
// substitutions, wrappers, aliases and mixed gates retain the managed target.
fn format_only_cargo_gate(argv: &[String]) -> bool {
    fn cargo_fmt(words: &[&str]) -> bool {
        matches!(words, ["cargo", "fmt", ..])
            && words.iter().all(|word| {
                word.bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || b"_-.=/".contains(&ch))
            })
    }
    match argv {
        [shell, flag, script] if shell == "sh" && flag == "-c" => {
            let mut lines = script
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty());
            let Some(mut line) = lines.next() else {
                return false;
            };
            if matches!(line, "set -e" | "set -eu") {
                let Some(command) = lines.next() else {
                    return false;
                };
                line = command;
            }
            lines.next().is_none() && cargo_fmt(&line.split_ascii_whitespace().collect::<Vec<_>>())
        }
        _ => cargo_fmt(&argv.iter().map(String::as_str).collect::<Vec<_>>()),
    }
}
