use super::*;

#[cfg(unix)]
use homeboy_core::engine::temp::SharedRuntimeCache;
use homeboy_core::engine::temp::WorkloadScratch;

/// The gate environment for destination dependency setup. Setup uses the gate's
/// environment policy, with its own invocation temp dir and, when eligible, a
/// leased per-component XDG cache unavailable to the gate command.
pub(crate) struct GateHydrationEnvironment {
    pub(super) selected: SelectedGateEnvironment,
    pub(super) _invocation: homeboy_core::engine::invocation::InvocationGuard,
    pub(super) run_dir: homeboy_core::engine::run_dir::RunDir,
}

impl GateHydrationEnvironment {
    pub(crate) fn prepare(policy: &AgentTaskGateEnvironmentPolicy) -> Result<Self> {
        let run_dir = homeboy_core::engine::run_dir::RunDir::create()?;
        let invocation = homeboy_core::engine::invocation::InvocationGuard::acquire(
            &run_dir,
            &homeboy_core::engine::invocation::InvocationRequirements::default(),
        )?;
        let selected = select_gate_environment(
            policy,
            Some(&invocation.context().tmp_dir),
            GateEnvironmentUse::DependencySetup,
        )?;
        Ok(Self {
            selected,
            _invocation: invocation,
            run_dir,
        })
    }

    pub(crate) fn environment(&self) -> homeboy_core::deps::DependencyHydrationEnvironment {
        self.selected.hydration_environment()
    }

    pub(crate) fn finish(self, succeeded: bool) {
        self.run_dir.finish(succeeded);
    }
}

pub(super) fn resolve_gate_requirements(
    requirements: &AgentTaskGateRequirements,
    values: &mut BTreeMap<String, String>,
    report: &mut AgentTaskGateEnvironment,
) -> Result<()> {
    if !requirements.host_tools.is_empty() {
        let extensions = homeboy_core::extension::catalog::load_all_extensions()?;
        for tool in &requirements.host_tools {
            let mappings: Vec<_> = extensions
                .iter()
                .filter_map(|extension| extension.gate_host_tools.get(tool))
                .collect();
            if mappings.len() != 1 || mappings[0].is_empty() {
                return Err(Error::validation_invalid_argument(
                    "gate_requirements.host_tools",
                    format!("host tool '{tool}' needs exactly one extension declaration"),
                    None,
                    None,
                ));
            }
            for (name, source) in mappings[0] {
                let value = preserved_environment_value(source).map_err(|_| {
                    Error::validation_invalid_argument(
                        "gate_requirements.host_tools",
                        format!("missing host tool '{tool}' input '{name}'"),
                        None,
                        None,
                    )
                })?;
                if source.contains('/') && !Path::new(&value).exists() {
                    return Err(Error::validation_invalid_argument(
                        "gate_requirements.host_tools",
                        format!("missing host tool '{tool}' input '{name}'"),
                        None,
                        None,
                    ));
                }
                values.insert(name.clone(), value);
                report.preserved.insert(name.clone(), source.clone());
            }
        }
    }
    for name in &requirements.secrets {
        let value = std::env::var(name)
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "gate_requirements.secrets",
                    format!("missing secret '{name}'"),
                    None,
                    None,
                )
            })?;
        values.insert(name.clone(), value);
        report.declared_secret_env.push(name.clone());
    }
    Ok(())
}

pub(super) fn selected_gate_environment(
    policy: &AgentTaskGateEnvironmentPolicy,
    runtime_tmpdir: Option<&Path>,
) -> Result<SelectedGateEnvironment> {
    select_gate_environment(policy, runtime_tmpdir, GateEnvironmentUse::Command)
}

pub(super) enum GateEnvironmentUse {
    Command,
    DependencySetup,
    ResolveOnly,
}

pub(super) fn select_gate_environment(
    policy: &AgentTaskGateEnvironmentPolicy,
    runtime_tmpdir: Option<&Path>,
    environment_use: GateEnvironmentUse,
) -> Result<SelectedGateEnvironment> {
    let executes_workload = !matches!(environment_use, GateEnvironmentUse::ResolveOnly);
    let mut report = AgentTaskGateEnvironment {
        component_cwd: policy.component_cwd.clone(),
        mode: policy.mode,
        base_ref: policy.base_ref.clone(),
        ..AgentTaskGateEnvironment::default()
    };
    let mut values = policy.variables.clone();
    report.data_inputs = policy.data_inputs.clone();
    for (name, value) in &policy.variables {
        report.inherited.push(AgentTaskGateEnvironmentVariable {
            name: name.clone(),
            value: value.clone(),
        });
    }
    for (name, source) in &policy.preserve {
        let value = preserved_environment_value(source)?;
        values.insert(name.clone(), value);
        report.preserved.insert(name.clone(), source.clone());
    }
    resolve_gate_requirements(&policy.requirements, &mut values, &mut report)?;
    let host_home = std::env::var_os("HOME").map(PathBuf::from);
    let declared_playwright_cache = std::env::var_os("PLAYWRIGHT_BROWSERS_PATH").map(PathBuf::from);
    preserve_playwright_cache(
        policy,
        declared_playwright_cache.as_deref(),
        host_home.as_deref(),
        &mut values,
        &mut report,
    );

    let owner = [
        homeboy_core::runner_job_execution_context::RUNNER_JOB_ID_ENV,
        homeboy_core::observation::ACTIVE_RUN_ID_ENV,
        homeboy_core::daemon::step_job::STEP_JOB_ID_ENV,
    ]
    .into_iter()
    .find_map(|name| std::env::var(name).ok().filter(|id| !id.trim().is_empty()))
    .or_else(|| {
        runtime_tmpdir
            .and_then(Path::file_name)
            .map(|id| id.to_string_lossy().into_owned())
    })
    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    // Resolve-only preview must not create the runner's data root. It may
    // materialize an isolated HOME for lookup, but never launches a probe.
    let (scratch, lookup_root) = if executes_workload {
        (
            Some(WorkloadScratch::allocate(&owner, "deterministic gate")?),
            None,
        )
    } else {
        (
            None,
            Some(tempfile::tempdir().map_err(|error| {
                Error::from_io_error(&error, Some("create executable lookup environment".into()))
            })?),
        )
    };
    let root = scratch
        .as_ref()
        .map(WorkloadScratch::path)
        .or_else(|| lookup_root.as_ref().map(tempfile::TempDir::path))
        .expect("gate environment root");
    for name in TMPDIR_ENV_VARS {
        set_isolated_environment_variable(&mut report, &mut values, name, root.to_path_buf());
    }
    let mut isolated_home = None;
    if policy.isolate_home {
        let home = root.join("gate-home");
        fs::create_dir_all(&home).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("create {}", home.display())),
            )
        })?;
        materialize_extension_inputs(&mut report, &home, &policy.extension_inputs)?;
        isolated_home = Some(home.clone());
        // Explicit Homeboy root overrides outrank HOME. An inherited (or
        // step-injected) controller `HOMEBOY_CONFIG_ROOT` / `HOMEBOY_DATA_DIR`
        // would let a gate running Homeboy's own tests rewrite the operator's
        // real config (#16106), so pin every one inside the gate home.
        for name in homeboy_core::paths::HOMEBOY_ROOT_ENV_VARS {
            let path = homeboy_core::paths::homeboy_root_env_default_under_home(name, &home)
                .expect("every Homeboy root env var has an in-home default");
            fs::create_dir_all(&path).map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some(format!("create {}", path.display())),
                )
            })?;
            set_isolated_environment_variable(&mut report, &mut values, name, path);
        }
        set_isolated_environment_variable(&mut report, &mut values, "HOME", home);
    } else if !policy.extension_inputs.is_empty() {
        return Err(extension_inputs_require_isolated_home());
    }
    #[cfg(unix)]
    let share_caches = executes_workload && !matches!(verdict::injected_data_root(), Some(None));
    #[cfg(unix)]
    let mut download_caches = Vec::new();
    if policy.isolate_xdg {
        for &name in XDG_ENV_VARS {
            let path = root.join("gate-xdg").join(name.to_ascii_lowercase());
            if name == "XDG_CACHE_HOME"
                && (values.contains_key(name)
                    || policy.data_inputs.iter().any(|input| input.env == name))
            {
                continue;
            }
            #[cfg(unix)]
            let path = if let Some(component_id) = policy.component_id().filter(|_| {
                name == "XDG_CACHE_HOME"
                    && share_caches
                    && matches!(environment_use, GateEnvironmentUse::DependencySetup)
            }) {
                let cache = acquire_setup_xdg_cache(component_id)?;
                // Keep scripts' files separate from the store's ownership metadata.
                let path = cache.path().join("xdg");
                download_caches.push(cache);
                path
            } else {
                path
            };
            fs::create_dir_all(&path).map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some(format!("create {}", path.display())),
                )
            })?;
            set_isolated_environment_variable(&mut report, &mut values, name, path);
        }
    }
    if policy.isolate_home || policy.isolate_xdg {
        // Nested dependency hydration (such as a lint baseline) runs after
        // HOMEBOY_DATA_DIR has been redirected into the gate's scratch space.
        let cache_root = match verdict::injected_data_root() {
            Some(root) => root.map(|root| root.join("runtime/tmp")),
            None => Some(
                match std::env::var_os(homeboy_core::deps::DEPENDENCY_DOWNLOAD_CACHE_ROOT_ENV) {
                    Some(root) => PathBuf::from(root),
                    None => homeboy_core::engine::temp::runtime_tmp_root()?,
                },
            ),
        };
        if let Some(cache_root) = cache_root {
            values.insert(
                homeboy_core::deps::DEPENDENCY_DOWNLOAD_CACHE_ROOT_ENV.to_string(),
                cache_root.display().to_string(),
            );
        }
        // The redirected data root is too deep for a socket-safe temp owner.
        // Name the host's root so nested bulk temp stays on its data volume.
        if let Some(root) = homeboy_core::engine::temp::host_runtime_tmp_root() {
            values.insert(
                homeboy_core::engine::temp::HOST_RUNTIME_TMPDIR_ENV.to_string(),
                root.display().to_string(),
            );
        }
    }
    let input_store = if policy.data_inputs.is_empty() {
        None
    } else {
        Some(data_inputs::store_root()?)
    };
    let mut input_leases = Vec::new();
    for input in &policy.data_inputs {
        let (path, lease) = input.open(input_store.as_deref().expect("declared inputs"))?;
        values.insert(input.env.clone(), path.display().to_string());
        input_leases.push(lease);
    }
    #[cfg(unix)]
    if let Some(home) = isolated_home.as_deref() {
        if share_caches {
            configure_download_caches(home, &mut values, &mut report, &mut download_caches)?;
        }
    }
    Ok(SelectedGateEnvironment {
        #[cfg(unix)]
        _download_caches: download_caches,
        report,
        values,
        hydrate_rust_cache: policy.hydrate_rust_cache,
        isolate_download_cache: policy.isolate_home || policy.isolate_xdg,
        admitted_component_id: policy.admitted_component_id.clone(),
        component_cwd: policy.component_cwd.clone(),
        named_extensions: policy.named_extensions.clone(),
        isolated_home,
        extension_sources: policy.extension_sources.clone(),
        unprovisioned_extensions: Vec::new(),
        _rust_overlay: None,
        _pooled_rust_overlay: None,
        _cargo_target: None,
        _scratch: scratch,
        _lookup_root: lookup_root,
        _input_leases: input_leases,
    })
}

pub(super) const NPM_CACHE_ENV: &str = "npm_config_cache";
pub(super) const COMPOSER_CACHE_ENV: &str = "COMPOSER_CACHE_DIR";
pub(super) const PRIVATE_NPM_CACHE: &str = "~/.npm";
pub(super) const PRIVATE_COMPOSER_CACHE: &str = "~/.composer-cache";

#[cfg(unix)]
fn acquire_setup_xdg_cache(component_id: &str) -> Result<SharedRuntimeCache> {
    // Hash the full ID: slugging can merge distinct IDs, and encoding the raw
    // bytes can exceed the filesystem's filename limit.
    let key = homeboy_engine_primitives::content_hash::sha256_hex(component_id.as_bytes());
    SharedRuntimeCache::acquire(&format!("gate-setup-xdg-{key}"))
}

#[cfg(unix)]
fn configure_download_caches(
    home: &Path,
    values: &mut BTreeMap<String, String>,
    report: &mut AgentTaskGateEnvironment,
    leases: &mut Vec<SharedRuntimeCache>,
) -> Result<()> {
    // Use the resolved values so explicit mappings win regardless of source.
    for (name, setting, store, link) in [
        // Keep npm's executable installs and logs outside the shared store.
        (
            NPM_CACHE_ENV,
            PRIVATE_NPM_CACHE,
            "gate-npm",
            ".npm/_cacache",
        ),
        // Composer separates its download cache from its home and vendor dir.
        (
            COMPOSER_CACHE_ENV,
            PRIVATE_COMPOSER_CACHE,
            "gate-composer",
            ".composer-cache",
        ),
    ] {
        if values.contains_key(name)
            || (name == NPM_CACHE_ENV && values.keys().any(|key| key.eq_ignore_ascii_case(name)))
        {
            continue;
        }
        let link = home.join(link);
        let cache = SharedRuntimeCache::acquire(store)?;
        fs::create_dir_all(link.parent().expect("cache link has a parent"))
            .and_then(|()| std::os::unix::fs::symlink(cache.path().canonicalize()?, &link))
            .map_err(|error| {
                Error::from_io_error(&error, Some(format!("link {}", link.display())))
            })?;
        if name == NPM_CACHE_ENV {
            sanitize_npm_environment(home, values, report);
        }
        // Both tools expand ~/ against HOME (Composer via Platform::expandPath).
        // Keep the literal setting in the environment and evidence.
        set_isolated_environment_variable(report, values, name, setting.into());
        leases.push(cache);
    }
    Ok(())
}

#[cfg(unix)]
fn sanitize_npm_environment(
    home: &Path,
    values: &BTreeMap<String, String>,
    report: &mut AgentTaskGateEnvironment,
) {
    // Let npm default logs and userconfig to private locations; dependency
    // hydration may still inject an explicitly declared userconfig for auth.
    for (name, fallback) in [
        (NPM_CACHE_ENV, PathBuf::from(PRIVATE_NPM_CACHE)),
        ("npm_config_logs_dir", home.join(".npm/_logs")),
        ("npm_config_userconfig", home.join(".npmrc")),
    ] {
        if !values.keys().any(|key| key.eq_ignore_ascii_case(name)) {
            for key in std::env::vars_os().filter_map(|(key, _)| key.into_string().ok()) {
                if key.eq_ignore_ascii_case(name)
                    && !(name == NPM_CACHE_ENV && key == NPM_CACHE_ENV)
                {
                    report.sanitized.push(AgentTaskGateEnvironmentVariable {
                        name: key,
                        value: fallback.display().to_string(),
                    });
                }
            }
        }
    }
}

/// Homeboy-managed browser cache under the runner HOME. Checked before the
/// Playwright default so a runner provisioned by Homeboy keeps its pinned set.
pub(super) const HOMEBOY_PLAYWRIGHT_CACHE_SUBPATH: &str = ".cache/homeboy/playwright-browsers";

/// Locate the runner's installed Playwright browser cache, in order: the
/// runner's configured `PLAYWRIGHT_BROWSERS_PATH`, the Homeboy-managed cache,
/// then the Playwright default cache. Returns the resolved directory and a
/// replayable preserve source (`PLAYWRIGHT_BROWSERS_PATH` or `HOME/<subpath>`).
/// Absent caches resolve to `None`; that is not an error.
pub(super) fn playwright_cache_path(
    declared: Option<&Path>,
    host_home: Option<&Path>,
) -> Option<(PathBuf, String)> {
    const NAME: &str = "PLAYWRIGHT_BROWSERS_PATH";
    if let Some(path) = declared.map(Path::to_path_buf) {
        if path.is_dir() {
            return Some((path, NAME.to_string()));
        }
    }
    let home = host_home?;
    [HOMEBOY_PLAYWRIGHT_CACHE_SUBPATH, PLAYWRIGHT_CACHE_SUBPATH]
        .into_iter()
        .map(|subpath| (home.join(subpath), format!("HOME/{subpath}")))
        .find(|(cache, _)| cache.is_dir())
}

pub(super) fn preserve_playwright_cache(
    policy: &AgentTaskGateEnvironmentPolicy,
    declared: Option<&Path>,
    host_home: Option<&Path>,
    values: &mut BTreeMap<String, String>,
    report: &mut AgentTaskGateEnvironment,
) {
    const NAME: &str = "PLAYWRIGHT_BROWSERS_PATH";
    if (!policy.isolate_home && !policy.isolate_xdg)
        || policy.variables.contains_key(NAME)
        || policy.preserve.contains_key(NAME)
    {
        return;
    }
    preserve_playwright_cache_mapping(declared, host_home, values, report);
}

pub(super) fn preserve_playwright_cache_mapping(
    declared: Option<&Path>,
    host_home: Option<&Path>,
    values: &mut BTreeMap<String, String>,
    report: &mut AgentTaskGateEnvironment,
) {
    const NAME: &str = "PLAYWRIGHT_BROWSERS_PATH";
    if let Some((cache, source)) = playwright_cache_path(declared, host_home) {
        values.insert(NAME.to_string(), cache.display().to_string());
        // Record a replayable source (an environment name, optionally with a
        // HOME-relative suffix), never an absolute path: replay resolves
        // `preserve` entries through `preserved_environment_value`.
        report.preserved.insert(NAME.to_string(), source);
    }
}

/// Link extension-declared HOME-relative runtime directories from the host
/// HOME into the isolated gate HOME (#15836). Invalid declarations and
/// directories absent on this host are skipped; an existing destination is
/// left untouched. Returns the linked relative paths.
pub(super) fn link_declared_home_paths(
    host_home: &Path,
    gate_home: &Path,
    declared: &[String],
) -> Result<Vec<String>> {
    let mut linked = Vec::new();
    for path in declared {
        if homeboy_extension_contract_validate_home_path(path).is_err() {
            continue;
        }
        let source = host_home.join(path);
        if !source.is_dir() {
            continue;
        }
        let destination = gate_home.join(path);
        if fs::symlink_metadata(&destination).is_ok() {
            continue;
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                Error::internal_io(error.to_string(), Some(parent.display().to_string()))
            })?;
        }
        let source = source.canonicalize().map_err(|error| {
            Error::internal_io(error.to_string(), Some(source.display().to_string()))
        })?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&source, &destination).map_err(|error| {
            Error::internal_io(error.to_string(), Some(destination.display().to_string()))
        })?;
        #[cfg(not(unix))]
        {
            let _ = (&source, &destination);
            continue;
        }
        linked.push(path.clone());
    }
    Ok(linked)
}

pub(super) fn homeboy_extension_contract_validate_home_path(path: &str) -> Result<()> {
    homeboy_extension_contract::manifest::validate_isolated_home_paths(std::slice::from_ref(
        &path.to_string(),
    ))
}

pub(super) struct LinkedRunnerExtension {
    pub(super) id: String,
    pub(super) source: PathBuf,
    pub(super) source_revision: Option<String>,
    pub(super) destination: PathBuf,
}

/// Symlink the requested installed extensions, plus the sibling shared-asset
/// directories they reference, from `host_extensions` into
/// `destination_root`. Ids in `skip` (explicit gate inputs) and ids not
/// installed on this host are left alone; a missing extension surfaces later
/// as the command's own "extension not installed" error.
pub(super) fn link_runner_extensions(
    host_extensions: &Path,
    destination_root: &Path,
    ids: &std::collections::BTreeSet<String>,
    skip: &std::collections::BTreeSet<String>,
) -> Result<Vec<LinkedRunnerExtension>> {
    let wanted: Vec<&String> = ids
        .iter()
        .filter(|id| !skip.contains(*id))
        .filter(|id| !id.is_empty() && !id.contains(['/', '\\']) && *id != "." && *id != "..")
        .filter(|id| host_extensions.join(id).is_dir())
        .collect();
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(destination_root).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(destination_root.display().to_string()),
        )
    })?;
    let link = |source: &Path, destination: &Path| -> Result<()> {
        if fs::symlink_metadata(destination).is_ok() {
            return Ok(());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(source, destination).map_err(|error| {
                Error::internal_io(error.to_string(), Some(destination.display().to_string()))
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (source, destination);
            Err(Error::invalid_argument(
                "gate_environment.linked_extensions",
                "linking runner extensions requires a Unix host",
            ))
        }
    };
    let mut linked = Vec::new();
    for id in wanted {
        let source = host_extensions.join(id).canonicalize().map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(host_extensions.join(id).display().to_string()),
            )
        })?;
        let destination = destination_root.join(id);
        link(&source, &destination)?;
        linked.push(LinkedRunnerExtension {
            id: id.clone(),
            source_revision: homeboy_core::extension::lifecycle::read_source_revision_at(&source),
            source,
            destination,
        });
    }
    // Shared assets are sibling directories that are not themselves
    // extensions (no `<name>/<name>.json` manifest). Link them so extension
    // scripts resolving `../scripts` or `../dependency-adapters` still work.
    if let Ok(entries) = fs::read_dir(host_extensions) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') || ids.contains(name) || skip.contains(name) {
                continue;
            }
            let path = entry.path();
            if !path.is_dir() || path.join(format!("{name}.json")).is_file() {
                continue;
            }
            if let Ok(source) = path.canonicalize() {
                link(&source, &destination_root.join(name))?;
            }
        }
    }
    Ok(linked)
}

pub(super) fn materialize_extension_inputs(
    report: &mut AgentTaskGateEnvironment,
    home: &Path,
    inputs: &[AgentTaskGateExtensionInput],
) -> Result<bool> {
    let (report_inputs, has_relative_symlinks) = inspect_extension_inputs(home, inputs)?;
    // Reused invocation roots must not retain files or links written by an earlier gate.
    let config = home.join(".config/homeboy");
    if !inputs.is_empty() {
        if fs::symlink_metadata(home.join(".config"))
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            return Err(Error::invalid_argument(
                "gate_environment.extension_inputs",
                "isolated gate config parent cannot be a symlink",
            ));
        }
        if let Ok(metadata) = fs::symlink_metadata(&config) {
            let result = if metadata.is_dir() && !metadata.file_type().is_symlink() {
                fs::remove_dir_all(&config)
            } else {
                fs::remove_file(&config)
            };
            result.map_err(|error| {
                Error::internal_io(error.to_string(), Some(config.display().to_string()))
            })?;
        }
    }
    let mut copied_assets = std::collections::BTreeSet::new();
    for (input, source, extension_identity) in report_inputs {
        let destination = home.join(&input.destination);
        copy_extension_input(&source, &destination)?;
        if extension_tree_identity(&destination)? != extension_identity {
            return Err(Error::invalid_argument(
                "gate_environment.extension_inputs",
                "extension input changed during materialization",
            ));
        }
        for asset in &input.shared_assets {
            let target = home.join(&asset.destination);
            if copied_assets.insert(target.clone()) {
                copy_extension_input(Path::new(&asset.source), &target)?;
            }
            if extension_tree_identity(&target)? != asset.identity {
                return Err(Error::invalid_argument(
                    "gate_environment.extension_inputs",
                    "shared asset changed during materialization",
                ));
            }
        }
        report.extension_inputs.push(input);
    }
    Ok(has_relative_symlinks)
}

pub(super) fn extension_inputs_require_isolated_home() -> Error {
    Error::invalid_argument(
        "gate_environment.extension_inputs",
        "extension inputs require HOME isolation",
    )
}

pub(super) fn validate_extension_input_id(id: &str) -> Result<()> {
    if id.trim().is_empty() || id.contains(['/', '\\', ':']) || id == "." || id == ".." {
        return Err(Error::invalid_argument(
            "gate_environment.extension_inputs",
            format!("extension input id '{id}' must be a non-empty path-free name"),
        ));
    }
    Ok(())
}

type InspectedExtensionInput = (AgentTaskGateExtensionInputProvenance, PathBuf, String);

pub(super) fn inspect_extension_inputs(
    home: &Path,
    inputs: &[AgentTaskGateExtensionInput],
) -> Result<(Vec<InspectedExtensionInput>, bool)> {
    let extensions = home.join(".config/homeboy/extensions");
    let mut inspected = Vec::new();
    let mut has_relative_symlinks = false;
    let mut ids = std::collections::BTreeSet::new();
    let mut shared_targets: BTreeMap<PathBuf, String> = BTreeMap::new();
    for input in inputs {
        validate_extension_input_id(&input.id)?;
        if !ids.insert(&input.id) {
            return Err(Error::validation_invalid_argument(
                "gate_environment.extension_inputs",
                "extension input ids must be unique",
                Some(input.id.clone()),
                None,
            ));
        }
        let source = Path::new(&input.source);
        if let Some(expected) = &input.sealed_manifest {
            verify_sealed_extension_package(source, &input.id, expected)?;
        }
        if !source.is_absolute() || !source.is_dir() {
            return Err(Error::validation_invalid_argument(
                "gate_environment.extension_inputs",
                "extension input sources must be existing absolute directories",
                Some(input.source.clone()),
                None,
            ));
        }
        let resolved_source = source
            .canonicalize()
            .map_err(|error| Error::internal_io(error.to_string(), Some(input.source.clone())))?;
        let (extension_identity, has_links) = inspect_extension_tree(&resolved_source)?;
        has_relative_symlinks |= has_links;
        let mut shared_assets = Vec::new();
        for (path, asset_source) in
            homeboy_core::extension::lifecycle::shared_assets_for_extension_source(source)
        {
            let target = homeboy_core::extension::lifecycle::isolated_shared_asset_target(
                &home.join(".config/homeboy"),
                &path,
            )?;
            if inputs.iter().any(|selected| {
                let extension = extensions.join(&selected.id);
                target.starts_with(&extension) || extension.starts_with(&target)
            }) {
                return Err(Error::invalid_argument(
                    "gate_environment.extension_inputs",
                    "shared asset destinations cannot overlap selected extensions",
                ));
            }
            let asset_source = asset_source.canonicalize().map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some(format!("resolve declared shared asset {path}")),
                )
            })?;
            let (identity, has_links) = inspect_extension_tree(&asset_source)?;
            has_relative_symlinks |= has_links;
            if shared_targets.iter().any(|(existing, expected)| {
                (target.starts_with(existing) || existing.starts_with(&target))
                    && (existing != &target || expected != &identity)
            }) {
                return Err(Error::invalid_argument(
                    "gate_environment.extension_inputs",
                    "declared shared asset destinations have conflicting identities or overlap",
                ));
            }
            shared_targets.insert(target.clone(), identity.clone());
            shared_assets.push(AgentTaskGateSharedAssetProvenance {
                path,
                source: asset_source.display().to_string(),
                identity,
                destination: target
                    .strip_prefix(home)
                    .expect("isolated shared asset")
                    .display()
                    .to_string(),
            });
        }
        shared_assets.sort_by(|left, right| left.path.cmp(&right.path));
        let identity = if shared_assets.is_empty() {
            extension_identity.clone()
        } else {
            let mut hasher = homeboy_engine_primitives::content_hash::Sha256::default();
            hasher.update(b"homeboy/gate-extension-closure/v1\0");
            hasher.update(extension_identity.as_bytes());
            for asset in &shared_assets {
                hasher.update([0]);
                hasher.update(asset.path.as_bytes());
                hasher.update([0]);
                hasher.update(asset.identity.as_bytes());
            }
            format!("sha256:{:x}", hasher.finalize())
        };
        let source_revision = homeboy_core::extension::lifecycle::read_source_revision_at(source);
        if input
            .identity
            .as_deref()
            .is_some_and(|expected| expected != identity)
        {
            return Err(Error::validation_invalid_argument(
                "gate_environment.extension_inputs",
                "extension input no longer matches the candidate gate identity",
                Some(input.id.clone()),
                None,
            ));
        }
        let destination = extensions.join(&input.id);
        inspected.push((
            AgentTaskGateExtensionInputProvenance {
                id: input.id.clone(),
                source: input.source.clone(),
                source_revision,
                identity,
                shared_assets,
                destination: destination
                    .strip_prefix(home)
                    .expect("isolated extension destination")
                    .display()
                    .to_string(),
            },
            resolved_source,
            extension_identity,
        ));
    }
    Ok((inspected, has_relative_symlinks))
}

/// Record path, kind and content without following links. The manifest is
/// diagnostic evidence; the existing closure identity remains authoritative.
pub(super) fn sealed_extension_manifest(
    root: &Path,
) -> Result<BTreeMap<PathBuf, GateExtensionPackageEntry>> {
    use homeboy_engine_primitives::content_hash::{sha256_file, sha256_hex};
    use GateExtensionPackageEntry::{Directory, File, Symlink};

    let mut manifest = BTreeMap::new();
    let mut directories = vec![root.to_owned()];
    while let Some(directory) = directories.pop() {
        let io = |error: std::io::Error| {
            Error::internal_io(error.to_string(), Some(directory.display().to_string()))
        };
        for entry in fs::read_dir(&directory).map_err(io)? {
            let entry = entry.map_err(io)?;
            let path = entry.path();
            let kind = entry.file_type().map_err(io)?;
            let value = if kind.is_dir() {
                directories.push(path.clone());
                Directory
            } else if kind.is_file() {
                File(sha256_file(&path).map_err(|error| {
                    Error::internal_io(error.to_string(), Some(path.display().to_string()))
                })?)
            } else if kind.is_symlink() {
                let target = fs::read_link(&path).map_err(io)?;
                Symlink(sha256_hex(target.as_os_str().as_encoded_bytes()))
            } else {
                continue;
            };
            manifest.insert(
                path.strip_prefix(root).expect("package entry").to_owned(),
                value,
            );
        }
    }
    Ok(manifest)
}

fn verify_sealed_extension_package(
    source: &Path,
    id: &str,
    expected: &BTreeMap<PathBuf, GateExtensionPackageEntry>,
) -> Result<()> {
    let package = source
        .parent()
        .filter(|parent| parent.is_absolute())
        .ok_or_else(|| {
            Error::invalid_argument(
                "gate_environment.extension_inputs",
                "sealed extension source requires an absolute package directory",
            )
        })?;
    let actual = if package.exists() {
        sealed_extension_manifest(package)?
    } else {
        BTreeMap::new()
    };
    if let Some(path) = expected
        .keys()
        .chain(actual.keys())
        .filter(|path| expected.get(*path) != actual.get(*path))
        .min()
    {
        let change = match (expected.get(path), actual.get(path)) {
            (_, None) => "missing",
            (None, _) => "extra",
            _ => "changed",
        };
        let mut error = Error::validation_invalid_argument(
            "gate_environment.extension_inputs",
            format!("extension input no longer matches the candidate gate identity: {change} package path '{}'", path.display()),
            Some(id.to_owned()),
            None,
        );
        error.details["entry_path"] = serde_json::json!(path);
        return Err(error);
    }
    Ok(())
}

pub(super) fn extension_tree_identity(source: &Path) -> Result<String> {
    inspect_extension_tree(source).map(|(identity, _)| identity)
}

fn inspect_extension_tree(source: &Path) -> Result<(String, bool)> {
    fn visit(root: &Path, path: &Path, entries: &mut Vec<(PathBuf, bool, Vec<u8>)>) -> Result<()> {
        for entry in fs::read_dir(path).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("read extension input {}", path.display())),
            )
        })? {
            let entry = entry.map_err(|error| Error::internal_io(error.to_string(), None))?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                Error::internal_io(error.to_string(), Some(path.display().to_string()))
            })?;
            let relative = path.strip_prefix(root).expect("extension tree entry");
            if metadata.file_type().is_symlink() {
                let target = extension_symlink_target(root, &path)?;
                entries.push((
                    relative.to_owned(),
                    true,
                    target.as_os_str().as_encoded_bytes().to_vec(),
                ));
            } else if metadata.is_dir() {
                visit(root, &path, entries)?;
            } else if metadata.is_file() {
                entries.push((
                    relative.to_owned(),
                    false,
                    fs::read(&path).map_err(|error| {
                        Error::internal_io(error.to_string(), Some(path.display().to_string()))
                    })?,
                ));
            }
        }
        Ok(())
    }

    let root = source.canonicalize().map_err(|error| {
        Error::internal_io(error.to_string(), Some(source.display().to_string()))
    })?;
    let mut entries = Vec::new();
    visit(&root, &root, &mut entries)?;
    let has_links = entries.iter().any(|(_, is_link, _)| *is_link);
    // Keep the historical digest and ordering for trees without symlinks.
    let mut hasher = homeboy_engine_primitives::content_hash::Sha256::default();
    if has_links {
        entries.sort_by(|left, right| left.0.as_os_str().cmp(right.0.as_os_str()));
        hasher.update(b"homeboy/gate-extension-tree/v2\0");
    } else {
        entries.sort_by(|left, right| left.0.to_string_lossy().cmp(&right.0.to_string_lossy()));
    }
    for (path, is_link, bytes) in entries {
        if has_links {
            let path = path.as_os_str().as_encoded_bytes();
            hasher.update([u8::from(is_link)]);
            hasher.update((path.len() as u64).to_be_bytes());
            hasher.update(path);
            hasher.update((bytes.len() as u64).to_be_bytes());
        } else {
            hasher.update(path.to_string_lossy().as_bytes());
            hasher.update([0]);
        }
        hasher.update(bytes);
    }
    Ok((format!("sha256:{:x}", hasher.finalize()), has_links))
}

fn extension_symlink_target(root: &Path, path: &Path) -> Result<PathBuf> {
    use std::path::Component;

    let invalid = |problem: &str| {
        Error::invalid_argument(
            "gate_environment.extension_inputs",
            format!("extension input symlink '{}': {problem}", path.display()),
        )
    };
    let target = fs::read_link(path)
        .map_err(|error| Error::internal_io(error.to_string(), Some(path.display().to_string())))?;
    let mut resolved = path.parent().expect("extension link parent").to_owned();
    for part in target.components() {
        match part {
            Component::Prefix(_) | Component::RootDir => {
                return Err(invalid("target must be relative"));
            }
            Component::ParentDir => {
                // Resolve the prefix before applying `..`, which acts on the
                // referent of a directory symlink, not its containing directory.
                resolved = resolved
                    .canonicalize()
                    .map_err(|_| invalid("target does not resolve"))?;
                if !resolved.starts_with(root) || resolved == root {
                    return Err(invalid("target escapes the input root"));
                }
                resolved.pop();
            }
            Component::Normal(name) => resolved.push(name),
            Component::CurDir => {}
        }
    }
    let resolved = path
        .canonicalize()
        .map_err(|_| invalid("target does not resolve"))?;
    if !resolved.starts_with(root) {
        return Err(invalid("target escapes the input root"));
    }
    Ok(target)
}

pub(super) fn copy_extension_input(source: &Path, destination: &Path) -> Result<()> {
    // A private copy is the security boundary: the controller source is never
    // exposed to the gate. The copy is gate-owned because file permissions do
    // not provide a portable immutable boundary (and privileged processes can
    // always change them).
    fn copy(root: &Path, source: &Path, destination: &Path) -> Result<()> {
        let io_error = |error: std::io::Error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("copy extension input {}", source.display())),
            )
        };
        fs::create_dir_all(destination).map_err(io_error)?;
        for entry in fs::read_dir(source).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let source = entry.path();
            let destination = destination.join(entry.file_name());
            let kind = entry.file_type().map_err(io_error)?;
            if kind.is_symlink() {
                let target = extension_symlink_target(root, &source)?;
                create_rust_cache_symlink(&target, &destination, source.is_dir())
                    .map_err(io_error)?;
            } else if kind.is_dir() {
                copy(root, &source, &destination)?;
            } else if kind.is_file() {
                fs::copy(&source, &destination).map_err(io_error)?;
            }
        }
        Ok(())
    }
    let root = source.canonicalize().map_err(|error| {
        Error::internal_io(error.to_string(), Some(source.display().to_string()))
    })?;
    copy(&root, &root, destination)
}

pub(super) fn preserved_environment_value(source: &str) -> Result<String> {
    let (source_name, suffix) = source.split_once('/').unwrap_or((source, ""));
    let value = std::env::var(source_name).map_err(|_| {
        Error::validation_invalid_argument(
            "gate_environment.preserve",
            format!("declared gate environment source {source_name} is unavailable"),
            Some(source.to_string()),
            Some(vec![format!(
                "Set {source_name} before Cook or replace this mapping with an available toolchain home."
            )]),
        )
    })?;
    Ok(if suffix.is_empty() {
        value
    } else {
        PathBuf::from(value).join(suffix).display().to_string()
    })
}
