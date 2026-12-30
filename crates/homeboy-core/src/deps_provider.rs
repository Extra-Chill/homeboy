use crate::component::Component;
use crate::cooperative_control::CooperativeControl;
use crate::deps::{
    DependencyCommandResult, DependencyInstallOutput, DependencyInstallOutputKind,
    DependencyPackage, DependencyUpdateResult,
};
use crate::extension::resolve::ExtensionExecutionContext;
use crate::{paths, Error, Result};
use homeboy_extension_contract::ExtensionCapability;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub(crate) struct ProviderDependencyStatus {
    pub package_manager: String,
    pub dependency_identities: Vec<String>,
    pub packages: Vec<DependencyPackage>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DependencyProviderSnapshot {
    pub identities: BTreeSet<String>,
    pub packages: Vec<DependencyPackage>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DependencyProviderContext<'a> {
    pub component: &'a Component,
    pub path: &'a Path,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DependencyProviderStatusRequest<'a> {
    pub context: DependencyProviderContext<'a>,
    pub package_filter: Option<&'a str>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DependencyProviderPackageRequest<'a> {
    pub package: &'a str,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DependencyProviderUpdateRequest<'a> {
    pub context: DependencyProviderContext<'a>,
    pub package: &'a str,
    pub constraint: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DependencyProviderCommand {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

#[derive(Debug, Clone)]
pub(crate) struct DependencyProviderReusableState {
    pub command: DependencyProviderCommand,
    pub reusable_exit_codes: Vec<i32>,
    pub reusable_reason: String,
    pub stale_reason: String,
}

#[derive(Debug, Clone)]
pub(crate) struct DependencyProviderHydrationPlan {
    pub provider_id: String,
    pub adapter_id: Option<String>,
    pub install: DependencyProviderCommand,
    pub install_success_exit_codes: Vec<i32>,
    pub reusable: Option<DependencyProviderReusableState>,
    pub outputs: Vec<DependencyInstallOutput>,
    pub after_restore: Option<DependencyProviderCommand>,
    /// Files whose contents fully determine the install (lockfiles and
    /// manifests). Empty means the outputs cannot be cached by content.
    pub cache_key_files: Vec<PathBuf>,
    pub download_cache: Option<DependencyDownloadCache>,
    pub download_auth: Option<DependencyDownloadAuth>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DependencyDownloadCache {
    pub env: String,
    #[serde(default)]
    pub additional_env: Vec<String>,
    #[serde(default)]
    pub fixed_env: BTreeMap<String, String>,
    berry_env: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DependencyDownloadAuth {
    pub env: String,
    pub file: String,
    #[serde(rename = "as")]
    pub mode: DependencyDownloadAuthMode,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DependencyDownloadAuthMode {
    Content,
    Path,
}

impl DependencyProviderCommand {
    pub fn new(program: impl Into<String>, args: Vec<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args,
            cwd: cwd.into(),
        }
    }

    pub(crate) fn argv(&self) -> Vec<String> {
        std::iter::once(self.program.clone())
            .chain(self.args.clone())
            .collect()
    }
}

pub(crate) enum DependencyProvider {
    Manifest(ManifestDependencyProvider),
    Adapter(AdapterDependencyProvider),
    // Boxed: `ExtensionDependencyProvider` carries a full execution context and
    // is far larger than the other (zero-sized) variants, so storing it inline
    // would bloat every `DependencyProvider` value (clippy::large_enum_variant).
    Extension(Box<ExtensionDependencyProvider>),
    ComponentScript(ComponentScriptDependencyProvider),
}

impl DependencyProvider {
    pub(crate) fn status(
        &self,
        component: &Component,
        path: &Path,
        package_filter: Option<&str>,
    ) -> Result<ProviderDependencyStatus> {
        let request = DependencyProviderStatusRequest {
            context: DependencyProviderContext { component, path },
            package_filter,
        };
        match self {
            DependencyProvider::Manifest(provider) => provider.status(request),
            DependencyProvider::Adapter(provider) => provider.status(request),
            DependencyProvider::Extension(provider) => provider.status(request),
            DependencyProvider::ComponentScript(provider) => provider.status(request),
        }
    }

    /// The package manager this provider installs with, for labelling results.
    ///
    /// Adapter and manifest providers declare their package manager statically,
    /// so reading it runs nothing. This matters because their `status` command
    /// is a readiness probe, not an identity lookup: for pnpm and yarn it is
    /// `install --frozen-lockfile --offline`, which can only succeed against a
    /// populated store and therefore fails on every fresh checkout — exactly
    /// the checkout an install is about to populate. Extension and script
    /// providers only report their package manager through `status`.
    pub(crate) fn package_manager_id(&self, component: &Component, path: &Path) -> Result<String> {
        match self {
            DependencyProvider::Manifest(provider) => Ok(provider.manifest.provider.clone()),
            DependencyProvider::Adapter(provider) => {
                Ok(provider.adapter.package_manager().id.clone())
            }
            DependencyProvider::Extension(_) | DependencyProvider::ComponentScript(_) => self
                .status(component, path, None)
                .map(|status| status.package_manager),
        }
    }

    pub(crate) fn handles_package(
        &self,
        component: &Component,
        path: &Path,
        package: &str,
    ) -> Result<bool> {
        let _ = (component, path);
        let request = DependencyProviderPackageRequest { package };
        match self {
            DependencyProvider::Manifest(provider) => provider.handles_package(request),
            DependencyProvider::Adapter(provider) => provider.handles_package(request),
            DependencyProvider::Extension(provider) => provider.handles_package(request),
            DependencyProvider::ComponentScript(provider) => provider.handles_package(request),
        }
    }

    pub(crate) fn update(
        &self,
        component: &Component,
        path: &Path,
        package: &str,
        constraint: Option<&str>,
    ) -> Result<DependencyUpdateResult> {
        let request = DependencyProviderUpdateRequest {
            context: DependencyProviderContext { component, path },
            package,
            constraint,
        };
        match self {
            DependencyProvider::Manifest(provider) => provider.update(request),
            DependencyProvider::Adapter(provider) => provider.update(request),
            DependencyProvider::Extension(provider) => provider.update(request),
            DependencyProvider::ComponentScript(provider) => provider.update(request),
        }
    }

    pub(crate) fn install(
        &self,
        component: &Component,
        path: &Path,
    ) -> Result<Option<DependencyCommandResult>> {
        let context = DependencyProviderContext { component, path };
        match self {
            DependencyProvider::Manifest(provider) => provider.install(context),
            DependencyProvider::Adapter(provider) => provider.install(context),
            DependencyProvider::ComponentScript(provider) => provider.install(context),
            DependencyProvider::Extension(provider) => provider.install(context),
        }
    }

    pub(crate) fn hydration_environment(
        &self,
        component: &Component,
        path: &Path,
    ) -> Result<Vec<(String, String)>> {
        let Self::Extension(provider) = self else {
            return Ok(Vec::new());
        };
        // Reuse build's capability preparation, including manifest defaults and
        // resolved component settings, rather than serializing a second settings view.
        let prepared = crate::extension::invoke::prepare_capability_run(
            &provider.context,
            Some(component),
            Some(&path.display().to_string()),
            &[],
            &[],
            true,
        )?;
        use homeboy_extension_contract::exec_context;
        Ok(vec![
            (
                exec_context::SETTINGS_JSON.to_string(),
                prepared.settings_json,
            ),
            (
                exec_context::COMPONENT_PATH.to_string(),
                prepared.execution.component.local_path,
            ),
        ])
    }

    pub(crate) fn hydration_plans(
        &self,
        component: &Component,
        path: &Path,
        control: &CooperativeControl,
    ) -> Result<Vec<DependencyProviderHydrationPlan>> {
        if control.is_cancelled() {
            return Ok(Vec::new());
        }
        let context = DependencyProviderContext { component, path };
        let plan = match self {
            Self::Manifest(provider) => provider.hydration_plan(context, control),
            Self::Adapter(provider) => provider.hydration_plan(context, control),
            Self::Extension(provider) => return provider.hydration_plans(context, control),
            // Do not invoke component scripts speculatively: they may not support planning.
            Self::ComponentScript(_) => Ok(None),
        }?;
        Ok(plan.into_iter().collect())
    }
}

pub(crate) fn resolve_dependency_providers(
    component: &Component,
    path: &Path,
) -> Result<Vec<DependencyProvider>> {
    let control = CooperativeControl::unbounded();
    let providers = resolve_dependency_providers_optional_with_control(component, path, &control)?;

    if providers.is_empty() {
        return Err(Error::validation_invalid_argument(
            "dependency_provider",
            format!("No dependency provider found for {}", path.display()),
            None,
            Some(vec![
                "Declare a dependency provider with a top-level \"deps\" manifest in homeboy.json, an installed dependency adapter, a component deps script, or an extension deps provider".to_string(),
                "Core detects no built-in dependency providers; package ecosystems must be declared outside core".to_string(),
            ]),
        ));
    }

    Ok(providers)
}

#[cfg(test)]
/// Resolve the dependency providers a component/workspace exposes, returning an
/// empty vector when none are detected instead of erroring.
///
/// Setup orchestration treats "no provider" as a no-op, so it needs the empty
/// case without the actionable error that command-facing resolution raises.
pub(crate) fn resolve_dependency_providers_optional(
    component: &Component,
    path: &Path,
) -> Result<Vec<DependencyProvider>> {
    let control = CooperativeControl::unbounded();
    resolve_dependency_providers_optional_with_control(component, path, &control)
}

/// Cooperative provider discovery used by deadline-bound callers.
pub(crate) fn resolve_dependency_providers_optional_with_control(
    component: &Component,
    path: &Path,
    control: &CooperativeControl,
) -> Result<Vec<DependencyProvider>> {
    DependencyDiscovery::default().providers(component, path, control)
}

/// Installed dependency declarations shared by the roots of one discovery walk.
#[derive(Default)]
pub struct DependencyDiscovery {
    adapters: Option<Vec<InstalledDependencyAdapter>>,
    pub(super) extension_roots: Option<Vec<(String, PathBuf)>>,
}

impl DependencyDiscovery {
    fn adapters_at(&mut self, path: &Path) -> Result<Vec<AdapterDependencyProvider>> {
        if self.adapters.is_none() {
            self.adapters = Some(AdapterDependencyProvider::load_catalog()?);
        }
        Ok(self
            .adapters
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|adapter| adapter.matches(path))
            .flat_map(|adapter| adapter.providers(path))
            .map(|adapter| AdapterDependencyProvider { adapter })
            .collect())
    }

    pub(super) fn providers(
        &mut self,
        component: &Component,
        path: &Path,
        control: &CooperativeControl,
    ) -> Result<Vec<DependencyProvider>> {
        if control.is_cancelled() {
            return Ok(Vec::new());
        }
        let mut providers = Vec::new();

        let local_adapter_providers = AdapterDependencyProvider::load_local(path)?;
        if !local_adapter_providers.is_empty() {
            return Ok(local_adapter_providers
                .into_iter()
                .map(DependencyProvider::Adapter)
                .collect());
        }

        if let Some(provider) = ManifestDependencyProvider::load(path)? {
            providers.push(DependencyProvider::Manifest(provider));
            return Ok(providers);
        }

        if component
            .extensions
            .as_ref()
            .map(|extensions| !extensions.is_empty())
            .unwrap_or(false)
        {
            if control.is_cancelled() {
                return Ok(Vec::new());
            }
            if let Some(context) =
                crate::extension::resolve::resolve_execution_context_if_available(
                    component,
                    ExtensionCapability::Deps,
                )?
            {
                // An extension's deps script describes the project roots its
                // discovery markers identify. Directories it does not describe
                // (a checkout's `src/` or `docs/`) have nothing for it to hydrate,
                // so its script is not run there.
                let applies = crate::extension::catalog::load_extension(&context.extension_id)
                    .map(|manifest| crate::context::extension_applies_to(&manifest, path))
                    .unwrap_or(true);
                if applies {
                    // Extension setup may include work beyond a generic package-manager
                    // install. Keep that setup extension-owned rather than bypassing it
                    // when an installed adapter also recognizes this project.
                    if component.has_script(ExtensionCapability::Deps) {
                        providers.push(DependencyProvider::ComponentScript(
                            ComponentScriptDependencyProvider,
                        ));
                    }
                    providers.push(DependencyProvider::Extension(Box::new(
                        ExtensionDependencyProvider { context },
                    )));
                    return Ok(providers);
                }
            }
        }

        let adapter_providers = self.adapters_at(path)?;
        if !adapter_providers.is_empty() {
            return Ok(adapter_providers
                .into_iter()
                .map(DependencyProvider::Adapter)
                .collect());
        }

        if component.has_script(ExtensionCapability::Deps) {
            providers.push(DependencyProvider::ComponentScript(
                ComponentScriptDependencyProvider,
            ));
        }

        Ok(providers)
    }

    /// The directories where the providers resolved at `path` would run their
    /// install commands. Dependency adapters whose selection searches upward
    /// report the matched selection root — an ancestor of `path` — so a workspace
    /// member resolves to the ancestor that carries its lockfile; adapters whose
    /// selection matches `path`, and manifest providers, report `path` itself.
    /// Provider kinds resolved only through an admitted component (component
    /// scripts, extensions) install at `path` and report no roots here.
    /// Also report whether any provider was selected explicitly (not solely by
    /// an installed adapter's default fallback).
    pub fn selection_roots(&mut self, path: &Path) -> Result<(Vec<PathBuf>, bool)> {
        let local_adapter_providers = AdapterDependencyProvider::load_local(path)?;
        if !local_adapter_providers.is_empty() {
            return Ok((
                local_adapter_providers
                    .into_iter()
                    .map(|provider| provider.adapter.install_path)
                    .collect(),
                true,
            ));
        }

        if ManifestDependencyProvider::load(path)?.is_some() {
            return Ok((vec![path.to_path_buf()], true));
        }

        let adapters = self.adapters_at(path)?;
        let explicit = adapters
            .iter()
            .any(|provider| provider.adapter.explicit_selection);
        Ok((
            adapters
                .into_iter()
                .map(|provider| provider.adapter.install_path)
                .collect(),
            explicit,
        ))
    }
}

pub(crate) fn dependency_provider_snapshot(
    component: &Component,
    path: &Path,
) -> Result<DependencyProviderSnapshot> {
    let mut snapshot = DependencyProviderSnapshot::default();
    snapshot.identities.insert(component.id.clone());
    snapshot
        .identities
        .extend(component.aliases.iter().cloned());

    let providers = match resolve_dependency_providers(component, path) {
        Ok(providers) => providers,
        Err(_) => return Ok(snapshot),
    };

    for provider in providers {
        let status = provider.status(component, path, None)?;
        snapshot.identities.extend(status.dependency_identities);
        snapshot.packages.extend(status.packages);
    }

    Ok(snapshot)
}

/// Dependency declarations safe to inspect without executing a provider probe.
pub(super) fn static_dependency_snapshot(
    component: &Component,
    path: &Path,
) -> Result<crate::deps::DependencyDeclarations> {
    use crate::deps::{DependencyDeclaration, DependencyDeclarations};

    let mut snapshot = DependencyDeclarations::default();
    snapshot.identities.insert(component.id.clone());
    snapshot
        .identities
        .extend(component.aliases.iter().cloned());
    if !path.is_dir() {
        return Ok(snapshot);
    }

    let mut adapters = AdapterDependencyProvider::load_local(path)?;
    if adapters.is_empty() {
        if let Some(provider) = ManifestDependencyProvider::load(path)? {
            let status = provider.status_with_filter(None);
            snapshot.identities.extend(status.dependency_identities);
            snapshot
                .packages
                .extend(
                    status
                        .packages
                        .into_iter()
                        .map(|package| DependencyDeclaration {
                            package,
                            manifest: None,
                            lockfile: None,
                        }),
                );
            return Ok(snapshot);
        }
        adapters = AdapterDependencyProvider::load(path)?;
    }
    for provider in adapters {
        let adapter = provider.adapter;
        let Some(identity) = &adapter.package_manager().package_identity else {
            continue;
        };
        snapshot.identities.extend(adapter.package_identity()?);
        snapshot
            .packages
            .extend(adapter.packages()?.into_iter().map(|package| {
                DependencyDeclaration {
                    package,
                    manifest: Some(adapter.project_path.join(&identity.manifest)),
                    lockfile: identity
                        .lockfile
                        .as_ref()
                        .map(|lock| adapter.project_path.join(&lock.path)),
                }
            }));
    }
    Ok(snapshot)
}

const DEPENDENCY_ADAPTER_INDEX: &str = "dependency-adapters/index.json";
const DEPENDENCY_ADAPTER_INDEX_SCHEMA: &str = "homeboy-extension/dependency-adapter-index/v1";
const DEPENDENCY_ADAPTER_MANIFEST_SCHEMA: &str = "homeboy-extension/dependency-adapter-manifest/v1";

#[derive(Debug, Clone)]
pub(crate) struct AdapterDependencyProvider {
    adapter: InstalledDependencyAdapter,
}

impl AdapterDependencyProvider {
    fn load_local(path: &Path) -> Result<Vec<Self>> {
        let Some(declaration) = read_component_deps_declaration(path)? else {
            return Ok(Vec::new());
        };
        if declaration
            .get("schema")
            .and_then(serde_json::Value::as_str)
            != Some(DEPENDENCY_ADAPTER_MANIFEST_SCHEMA)
        {
            return Ok(Vec::new());
        }
        let adapter =
            parse_installed_dependency_adapter(declaration, &path.join(COMPONENT_CONFIG_FILE))?;
        Ok((if adapter.matches(path) {
            adapter.providers(path)
        } else {
            Default::default()
        })
        .into_iter()
        .map(|adapter| Self { adapter })
        .collect())
    }

    fn load(path: &Path) -> Result<Vec<Self>> {
        DependencyDiscovery::default().adapters_at(path)
    }

    fn load_catalog() -> Result<Vec<InstalledDependencyAdapter>> {
        let extensions_dir = paths::extensions()?;
        let Ok(entries) = fs::read_dir(&extensions_dir) else {
            return Ok(Vec::new());
        };

        let mut index_paths = vec![extensions_dir.join(DEPENDENCY_ADAPTER_INDEX)];
        index_paths.extend(
            entries
                .flatten()
                .map(|entry| entry.path().join(DEPENDENCY_ADAPTER_INDEX)),
        );
        index_paths.sort();
        index_paths.dedup();

        let mut adapters = Vec::new();
        let mut seen_adapter_ids = HashSet::new();
        for index_path in index_paths {
            if !index_path.is_file() {
                continue;
            }
            for manifest in read_dependency_adapter_index(&index_path)? {
                if !seen_adapter_ids.insert(manifest.id.clone()) {
                    continue;
                }
                let manifest_path = index_path
                    .parent()
                    .expect("dependency adapter index has a parent")
                    .join(&manifest.path);
                let adapter = read_installed_dependency_adapter(&manifest_path)?;
                if adapter.id != manifest.id || adapter.ecosystem != manifest.ecosystem {
                    return Err(Error::validation_invalid_argument(
                        "dependency_adapter_index.manifests",
                        format!(
                            "Dependency adapter index entry '{}' does not match manifest '{}'",
                            manifest.id, adapter.id
                        ),
                        Some(manifest_path.display().to_string()),
                        None,
                    ));
                }
                adapters.push(adapter);
            }
        }
        Ok(adapters)
    }

    fn status_with_filter(&self, package_filter: Option<&str>) -> Result<ProviderDependencyStatus> {
        if let Some(command) = &self.adapter.package_manager().commands.status {
            self.run(command, "status")?;
        }
        Ok(ProviderDependencyStatus {
            package_manager: self.adapter.package_manager().id.clone(),
            dependency_identities: self.adapter.package_identity()?,
            packages: self
                .adapter
                .packages()?
                .into_iter()
                .filter(|package| package_filter.is_none_or(|filter| filter == package.name))
                .collect(),
        })
    }

    fn command(&self, command: &AdapterCommand) -> DependencyProviderCommand {
        // Adapter commands are declared as shell command strings by the v1 contract.
        DependencyProviderCommand::new(
            "sh",
            vec!["-c".to_string(), command.command.clone()],
            self.adapter.project_path.clone(),
        )
    }

    fn install_command(&self, command: &AdapterCommand) -> DependencyProviderCommand {
        let mut resolved = self.command(command);
        resolved.cwd = self.adapter.install_path.clone();
        if self.adapter.package_manager().id == "pnpm"
            && crate::deps::tool_preflight::pnpm_uses_package_manager_range(&resolved.cwd)
            && crate::deps::tool_preflight::required_program(&resolved.program, &resolved.args)
                .as_deref()
                == Some("pnpm")
        {
            resolved.args[1]
                .insert_str(0, crate::deps::tool_preflight::PNPM_RANGE_COREPACK_OVERRIDE);
        }
        if let Some(berry_command) = &command.berry_command {
            if yarn_berry(&resolved.cwd) {
                resolved.args[1] = berry_command.clone();
            }
        }
        resolved
    }

    fn install_outputs(&self) -> Result<Vec<DependencyInstallOutput>> {
        dependency_install_outputs(&self.adapter.package_manager().outputs)
    }

    fn after_restore(
        &self,
        install: &DependencyProviderCommand,
    ) -> Option<DependencyProviderCommand> {
        let manager = self.adapter.package_manager();
        if manager.after_restore_install {
            return self
                .adapter
                .has_declared_lockfile()
                .then(|| install.clone());
        }
        let root = &self.adapter.install_path;
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("package.json")).ok()?).ok()?;
        // A restore skips the root lifecycle scripts the install ran, so rerun
        // the declared ones the package defines, in install order (for example
        // a postinstall that downloads assets, or an npm `prepare` that builds
        // the workspace packages the gates import).
        let scripts = manager
            .after_restore_scripts
            .iter()
            .filter(|script| manifest["scripts"][script.as_str()].is_string())
            .collect::<Vec<_>>();
        let program = match manager.id.as_str() {
            "yarn" if yarn_berry(root) => "yarn",
            "npm" => "npm",
            _ => return None,
        };
        let run = |script: &String| vec![program.to_owned(), "run".to_owned(), script.clone()];
        match scripts.as_slice() {
            [] => None,
            [script] => Some(DependencyProviderCommand::new(
                program,
                vec!["run".to_owned(), (*script).clone()],
                root.clone(),
            )),
            scripts => Some(DependencyProviderCommand::new(
                "sh",
                vec![
                    "-c".to_owned(),
                    scripts
                        .iter()
                        .map(|script| homeboy_engine_primitives::shell::quote_args(&run(script)))
                        .collect::<Vec<_>>()
                        .join(" && "),
                ],
                root.clone(),
            )),
        }
    }

    fn cache_layout(&self) -> Result<(Vec<DependencyInstallOutput>, Vec<PathBuf>)> {
        let mut outputs = self.install_outputs()?;
        let mut key_files = self.adapter.cache_key_files();
        let manager = self.adapter.package_manager().id.as_str();
        let root = &self.adapter.install_path;
        if manager == "yarn" {
            // PnP may refer to an external archive store and cannot use the
            // node_modules layout.
            if yarn_berry(root) {
                if !yarn_node_modules_linker(root) {
                    return Ok((Vec::new(), Vec::new()));
                }
                // Yarn commands use this alongside node_modules/.yarn-state.yml.
                outputs.push(DependencyInstallOutput {
                    path: ".yarn/install-state.gz".to_owned(),
                    kind: DependencyInstallOutputKind::File,
                });
            }
        }
        if matches!(manager, "yarn" | "npm") && !key_files.is_empty() {
            let workspace = package_json_workspace_cache_inputs(root);
            let assets = if manager == "yarn" {
                yarn_cache_assets(root)
            } else {
                Some(Vec::new())
            };
            if let (Some(workspace), Some(assets)) = (workspace, assets) {
                key_files.extend(assets);
                key_files.extend(
                    workspace
                        .iter()
                        .map(|dir| root.join(dir).join("package.json")),
                );
                outputs.extend(workspace.iter().map(|dir| DependencyInstallOutput {
                    path: dir.join("node_modules").display().to_string(),
                    kind: DependencyInstallOutputKind::OptionalDirectory,
                }));
            } else {
                key_files.clear();
            }
        }
        Ok((outputs, key_files))
    }

    fn hydration_plan(
        &self,
        _context: DependencyProviderContext<'_>,
        control: &CooperativeControl,
    ) -> Result<Option<DependencyProviderHydrationPlan>> {
        if control.is_cancelled() {
            return Ok(None);
        }
        let manager = self.adapter.package_manager();
        if manager.package_identity.is_some() && self.adapter.packages()?.is_empty() {
            return Ok(None);
        }
        let Some(install) = manager.commands.install.as_ref() else {
            return Ok(None);
        };
        if install.requires_lockfile && !self.adapter.has_declared_lockfile() {
            return Ok(None);
        }
        let (outputs, cache_key_files) = self.cache_layout()?;
        let reusable =
            manager
                .commands
                .reusable
                .as_ref()
                .map(|command| DependencyProviderReusableState {
                    command: self.install_command(command),
                    reusable_exit_codes: command.success_codes(),
                    reusable_reason: command
                        .reusable_reason
                        .clone()
                        .unwrap_or_else(|| "provider_declared_state_reusable".to_string()),
                    stale_reason: command
                        .stale_reason
                        .clone()
                        .unwrap_or_else(|| "provider_declared_state_stale".to_string()),
                });
        let install_success_exit_codes = install.success_codes();
        let install = self.install_command(install);
        let after_restore = self.after_restore(&install);
        Ok(Some(DependencyProviderHydrationPlan {
            provider_id: manager.id.clone(),
            adapter_id: Some(self.adapter.id.clone()),
            download_cache: self.download_cache(),
            download_auth: manager.download_auth.clone(),
            install,
            install_success_exit_codes,
            reusable,
            outputs,
            cache_key_files,
            after_restore,
        }))
    }

    fn download_cache(&self) -> Option<DependencyDownloadCache> {
        let mut cache = self.adapter.package_manager().download_cache.clone()?;
        // Berry uses a global archive store rather than the Classic cache folder.
        if let Some(env) = cache.berry_env.take() {
            if yarn_berry(&self.adapter.install_path) {
                cache.env = env;
            }
        }
        Some(cache)
    }

    fn run(&self, command: &AdapterCommand, operation: &str) -> Result<DependencyCommandResult> {
        if command.requires_lockfile && !self.adapter.has_declared_lockfile() {
            return Err(Error::validation_invalid_argument(
                "dependency_provider",
                format!(
                    "Dependency adapter '{}' requires one of its declared lockfiles before {}",
                    self.adapter.package_manager().id,
                    operation
                ),
                None,
                None,
            ));
        }
        let resolved = if operation == "update" {
            self.command(command)
        } else {
            self.install_command(command)
        };
        run_adapter_command(&resolved, operation, &command.success_exit_codes)
    }

    fn status(
        &self,
        request: DependencyProviderStatusRequest<'_>,
    ) -> Result<ProviderDependencyStatus> {
        self.status_with_filter(request.package_filter)
    }

    fn handles_package(&self, request: DependencyProviderPackageRequest<'_>) -> Result<bool> {
        Ok(self
            .adapter
            .packages()?
            .iter()
            .any(|package| package.name == request.package)
            || self.adapter.package_manager().commands.update.is_some())
    }

    fn update(
        &self,
        request: DependencyProviderUpdateRequest<'_>,
    ) -> Result<DependencyUpdateResult> {
        let Some(command) = &self.adapter.package_manager().commands.update else {
            return Err(Error::validation_invalid_argument(
                "dependency_provider",
                format!(
                    "Dependency adapter '{}' does not define an update command",
                    self.adapter.package_manager().id
                ),
                Some(self.adapter.package_manager().id.clone()),
                None,
            ));
        };
        let before = self
            .status_with_filter(Some(request.package))?
            .packages
            .into_iter()
            .next();
        let result = self.run(command, "update")?;
        let after = self
            .status_with_filter(Some(request.package))?
            .packages
            .into_iter()
            .next();
        Ok(dependency_update_result(
            request,
            self.adapter.package_manager().id.clone(),
            result,
            before,
            after,
        ))
    }

    fn install(
        &self,
        _context: DependencyProviderContext<'_>,
    ) -> Result<Option<DependencyCommandResult>> {
        let Some(command) = &self.adapter.package_manager().commands.install else {
            return Ok(None);
        };
        Ok(Some(self.run(command, "install")?))
    }
}

/// Read the `deps` object a component declares in its repo-level
/// `homeboy.json`. `homeboy.json` is the only place a component declares how
/// its dependencies install, update, and report status.
fn read_component_deps_declaration(path: &Path) -> Result<Option<serde_json::Value>> {
    let config_path = path.join(COMPONENT_CONFIG_FILE);
    if !config_path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&config_path)
        .map_err(|e| Error::internal_io(e.to_string(), Some(config_path.display().to_string())))?;
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
        Error::validation_invalid_json(e, Some(config_path.display().to_string()), Some(raw))
    })?;
    Ok(value
        .get(COMPONENT_DEPS_KEY)
        .filter(|deps| !deps.is_null())
        .cloned())
}

#[derive(Debug, Deserialize)]
struct DependencyAdapterIndex {
    schema: String,
    manifests: Vec<DependencyAdapterIndexEntry>,
}

#[derive(Debug, Deserialize)]
struct DependencyAdapterIndexEntry {
    id: String,
    ecosystem: String,
    path: PathBuf,
}

fn read_dependency_adapter_index(path: &Path) -> Result<Vec<DependencyAdapterIndexEntry>> {
    let raw = fs::read_to_string(path)
        .map_err(|e| Error::internal_io(e.to_string(), Some(path.display().to_string())))?;
    let index: DependencyAdapterIndex = serde_json::from_str(&raw).map_err(|e| {
        Error::validation_invalid_json(e, Some(path.display().to_string()), Some(raw))
    })?;
    if index.schema != DEPENDENCY_ADAPTER_INDEX_SCHEMA {
        return Err(Error::validation_invalid_argument(
            "dependency_adapter_index.schema",
            format!(
                "Unsupported dependency adapter index schema '{}'",
                index.schema
            ),
            Some(index.schema),
            None,
        ));
    }
    for entry in &index.manifests {
        if entry.id.trim().is_empty()
            || entry.ecosystem.trim().is_empty()
            || entry.path.as_os_str().is_empty()
            || entry.path.is_absolute()
            || entry
                .path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(Error::validation_invalid_argument(
                "dependency_adapter_index.manifests",
                "Dependency adapter index entries require an id, ecosystem, and relative path"
                    .to_string(),
                None,
                None,
            ));
        }
    }
    Ok(index.manifests)
}

#[derive(Debug, Clone, Deserialize)]
struct InstalledDependencyAdapter {
    schema: String,
    id: String,
    version: u64,
    ecosystem: String,
    project_signals: AdapterProjectSignals,
    #[serde(default)]
    lockfile_priority: Vec<String>,
    #[serde(default)]
    package_managers: Vec<AdapterPackageManager>,
    #[serde(skip)]
    project_path: PathBuf,
    #[serde(skip)]
    install_path: PathBuf,
    #[serde(skip)]
    explicit_selection: bool,
}

impl InstalledDependencyAdapter {
    /// Whether one of the adapter's declared lockfiles exists in the install
    /// root. Lockfile-gated commands (for example `npm ci`) are only runnable
    /// and only plannable when this holds.
    /// The declared lockfiles and project manifests present in the install
    /// root. None without a lockfile (an unlocked install is not determined by
    /// file contents) or for a pnpm workspace, whose members get install
    /// outputs the adapter does not declare. npm and yarn `package.json`
    /// workspaces add their member manifests and outputs in `cache_layout`.
    fn cache_key_files(&self) -> Vec<PathBuf> {
        if !self.has_declared_lockfile()
            || (!matches!(self.package_manager().id.as_str(), "yarn" | "npm")
                && declares_workspace_members(&self.install_path))
        {
            return Vec::new();
        }
        self.lockfile_priority
            .iter()
            .chain(&self.project_signals.root_files)
            .map(String::as_str)
            .chain(
                match self.package_manager().id.as_str() {
                    "npm" | "pnpm" | "yarn" => {
                        [".npmrc", ".pnpmfile.cjs", ".yarnrc", ".yarnrc.yml"].as_slice()
                    }
                    _ => &[],
                }
                .iter()
                .copied(),
            )
            .map(|name| self.install_path.join(name))
            .filter(|path| path.is_file())
            .collect()
    }

    fn has_declared_lockfile(&self) -> bool {
        self.lockfile_priority
            .iter()
            .any(|lockfile| self.install_path.join(lockfile).is_file())
    }

    fn matches(&self, path: &Path) -> bool {
        let mut matched = self
            .project_signals
            .root_files
            .iter()
            .map(|file| path.join(file).exists());
        match self.project_signals.root_match.as_deref().unwrap_or("all") {
            "any" => matched.any(|matched| matched),
            _ => matched.all(|matched| matched),
        }
    }

    fn providers(&self, path: &Path) -> Vec<Self> {
        let mut package_managers = self.package_managers.clone();
        package_managers.sort_by_key(|manager| manager.selection.priority);
        let selected = package_managers
            .iter()
            .find_map(|manager| {
                manager
                    .selection_root(path)
                    .map(|root| (manager.clone(), root, true))
            })
            .or_else(|| {
                package_managers
                    .iter()
                    .find(|manager| manager.selection.default)
                    .map(|manager| (manager.clone(), path.to_path_buf(), false))
            });
        selected
            .map(|(package_manager, install_path, explicit_selection)| {
                let mut adapter = self.clone();
                adapter.project_path = path.to_path_buf();
                adapter.install_path = install_path;
                adapter.explicit_selection = explicit_selection;
                adapter.package_managers = vec![package_manager];
                adapter
            })
            .into_iter()
            .collect()
    }

    fn package_manager(&self) -> &AdapterPackageManager {
        &self.package_managers[0]
    }

    fn package_identity(&self) -> Result<Vec<String>> {
        let Some(identity) = &self.package_manager().package_identity else {
            return Ok(Vec::new());
        };
        let value = read_adapter_json(&self.project_path.join(&identity.manifest))?;
        Ok(value
            .get(&identity.name)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .into_iter()
            .collect())
    }

    fn packages(&self) -> Result<Vec<DependencyPackage>> {
        let Some(identity) = &self.package_manager().package_identity else {
            return Ok(Vec::new());
        };
        let value = read_adapter_json(&self.project_path.join(&identity.manifest))?;
        let locked = identity
            .lockfile
            .as_ref()
            .map(|lockfile| read_adapter_lockfile(&self.project_path, lockfile))
            .unwrap_or_default();
        let mut packages = Vec::new();
        for section in &identity.dependencies {
            let Some(dependencies) = value.get(section).and_then(serde_json::Value::as_object)
            else {
                continue;
            };
            packages.extend(dependencies.iter().filter_map(|(name, constraint)| {
                constraint.as_str().map(|constraint| {
                    let lock = locked.get(name);
                    DependencyPackage {
                        name: name.clone(),
                        manifest_section: Some(section.clone()),
                        constraint: Some(constraint.to_string()),
                        locked_version: lock.and_then(|lock| lock.version.clone()),
                        locked_reference: lock.and_then(|lock| lock.reference.clone()),
                    }
                })
            }));
        }
        Ok(packages)
    }
}

fn read_installed_dependency_adapter(path: &Path) -> Result<InstalledDependencyAdapter> {
    let raw = fs::read_to_string(path)
        .map_err(|e| Error::internal_io(e.to_string(), Some(path.display().to_string())))?;
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
        Error::validation_invalid_json(e, Some(path.display().to_string()), Some(raw))
    })?;
    parse_installed_dependency_adapter(value, path)
}

fn parse_installed_dependency_adapter(
    value: serde_json::Value,
    source: &Path,
) -> Result<InstalledDependencyAdapter> {
    let adapter: InstalledDependencyAdapter = serde_json::from_value(value)
        .map_err(|e| Error::validation_invalid_json(e, Some(source.display().to_string()), None))?;
    if adapter.schema != DEPENDENCY_ADAPTER_MANIFEST_SCHEMA
        || adapter.id.trim().is_empty()
        || adapter.ecosystem.trim().is_empty()
        || adapter.version == 0
        || adapter.project_signals.root_files.is_empty()
    {
        return Err(Error::validation_invalid_argument(
            "dependency_adapter_manifest",
            "Dependency adapter manifests require a supported schema, id, version, ecosystem, and project root signals".to_string(),
            None,
            None,
        ));
    }
    if !matches!(
        adapter.project_signals.root_match.as_deref(),
        None | Some("any") | Some("all")
    ) {
        return Err(Error::validation_invalid_argument(
            "dependency_adapter_manifest.project_signals.root_match",
            "Dependency adapter root_match must be 'any' or 'all'".to_string(),
            None,
            None,
        ));
    }
    for manager in &adapter.package_managers {
        if manager.id.trim().is_empty()
            || !matches!(
                manager.selection.search.as_deref(),
                None | Some("project-root") | Some("upward")
            )
            || [
                manager.commands.status.as_ref(),
                manager.commands.install.as_ref(),
                manager.commands.update.as_ref(),
                manager.commands.reusable.as_ref(),
            ]
            .into_iter()
            .flatten()
            .any(|command| command.command.trim().is_empty())
        {
            return Err(Error::validation_invalid_argument(
                "dependency_adapter_manifest.package_managers",
                "Dependency adapter package managers require an id, supported search mode, and non-empty commands".to_string(),
                None,
                None,
            ));
        }
    }
    Ok(adapter)
}

#[derive(Debug, Clone, Deserialize)]
struct AdapterProjectSignals {
    root_files: Vec<String>,
    root_match: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct AdapterPackageManager {
    id: String,
    /// Root lifecycle scripts to replay after an output-cache restore, in
    /// the order the install runs them.
    #[serde(default)]
    after_restore_scripts: Vec<String>,
    #[serde(default)]
    after_restore_install: bool,
    #[serde(default)]
    download_cache: Option<DependencyDownloadCache>,
    #[serde(default)]
    download_auth: Option<DependencyDownloadAuth>,
    selection: AdapterSelection,
    #[serde(default)]
    commands: AdapterCommands,
    #[serde(default)]
    package_identity: Option<AdapterPackageIdentity>,
    #[serde(default)]
    outputs: Vec<DependencyAdapterOutput>,
}

#[derive(Debug, Clone, Deserialize)]
struct DependencyAdapterOutput {
    path: PathBuf,
    #[serde(default)]
    kind: DependencyAdapterOutputKind,
}

#[derive(Debug, Clone, Copy, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum DependencyAdapterOutputKind {
    #[default]
    Path,
    File,
    Directory,
}

fn yarn_berry(root: &Path) -> bool {
    root.join(".yarnrc.yml").is_file()
        || fs::read_to_string(root.join("package.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|value| {
                value["packageManager"]
                    .as_str()?
                    .strip_prefix("yarn@")?
                    .split(|c: char| !c.is_ascii_digit())
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .is_some_and(|major| major >= 2)
}

fn yarn_node_modules_linker(root: &Path) -> bool {
    fs::read_to_string(root.join(".yarnrc.yml")).is_ok_and(|raw| {
        !raw.lines()
            .any(|line| line.starts_with("installStatePath:"))
            && raw.lines().any(|line| {
                line.strip_prefix("nodeLinker:").is_some_and(|value| {
                    value
                        .split('#')
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .trim_matches(['\'', '"'])
                        == "node-modules"
                })
            })
    })
}

/// Yarn patches, vendored releases and plugins can change the install without
/// changing its manifests. Include them in addition to the manager version.
fn yarn_cache_assets(root: &Path) -> Option<Vec<PathBuf>> {
    let mut assets = Vec::new();
    for relative in [".yarn/patches", ".yarn/releases", ".yarn/plugins"] {
        let dir = root.join(relative);
        if dir.is_symlink() || root.join(".yarn").is_symlink() {
            return None;
        }
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for entry in entries {
            let entry = entry.ok()?;
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            assets.push(entry.path());
        }
    }
    assets.sort();
    Some(assets)
}

/// Workspace members can have their own unhoisted node_modules. Include their
/// manifests in the identity and preserve any such trees, not just the root.
/// Unrecognized workspace patterns opt out rather than caching half an install.
fn package_json_workspace_cache_inputs(root: &Path) -> Option<Vec<PathBuf>> {
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join("package.json")).ok()?).ok()?;
    let Some(workspaces) = manifest.get("workspaces") else {
        return Some(Vec::new());
    };
    let patterns = workspaces
        .as_array()
        .or_else(|| workspaces.get("packages")?.as_array())?;
    let mut members = std::collections::BTreeSet::new();
    for pattern in patterns {
        let pattern = pattern
            .as_str()?
            .trim_start_matches("./")
            .trim_end_matches('/');
        if pattern.is_empty()
            || pattern.contains(['!', '{', '}', '(', ')', '\\'])
            || !Path::new(pattern)
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            return None;
        }
        let absolute = format!("{}/{}", glob::Pattern::escape(root.to_str()?), pattern);
        let options = glob::MatchOptions {
            require_literal_separator: true,
            require_literal_leading_dot: true,
            ..Default::default()
        };
        for member in glob::glob_with(&absolute, options).ok()? {
            let member = member.ok()?;
            let relative = member.strip_prefix(root).ok()?;
            if relative
                .components()
                .any(|part| part.as_os_str() == "node_modules")
            {
                continue;
            }
            if member.join("package.json").is_file() {
                let mut paths = member.ancestors().take_while(|path| *path != root);
                if paths.any(|path| {
                    path.symlink_metadata()
                        .map_or(true, |meta| meta.is_symlink())
                }) {
                    return None;
                }
                let raw = fs::read_to_string(member.join("package.json")).ok()?;
                let manifest: serde_json::Value = serde_json::from_str(&raw).ok()?;
                if manifest.get("workspaces").is_some() {
                    return None;
                }
                members.insert(relative.to_path_buf());
            }
        }
    }
    Some(members.into_iter().collect())
}

/// Whether `root` is an npm/yarn (`package.json` `workspaces`) or pnpm
/// (`pnpm-workspace.yaml` `packages`) workspace with member packages.
fn declares_workspace_members(root: &Path) -> bool {
    let npm = fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|manifest| serde_json::from_str::<serde_json::Value>(&manifest).ok())
        .is_some_and(|manifest| manifest.get("workspaces").is_some());
    let pnpm = fs::read_to_string(root.join("pnpm-workspace.yaml"))
        .is_ok_and(|manifest| manifest.lines().any(|line| line.starts_with("packages:")));
    npm || pnpm
}

/// Find the nearest npm workspace that owns this member and has a lockfile.
fn npm_workspace_root(member: &Path, lockfiles: &[String]) -> Option<PathBuf> {
    let member = fs::canonicalize(member).ok()?;
    member.ancestors().skip(1).find_map(|root| {
        if !lockfiles.iter().any(|file| root.join(file).is_file()) {
            return None;
        }
        let manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join("package.json")).ok()?).ok()?;
        let workspaces = manifest.get("workspaces")?;
        let patterns = workspaces
            .as_array()
            .or_else(|| workspaces.get("packages")?.as_array())?;
        let relative = member.strip_prefix(root).ok()?.to_str()?;
        patterns
            .iter()
            .filter_map(|pattern| pattern.as_str())
            .any(|pattern| {
                glob::Pattern::new(pattern.trim_start_matches("./").trim_end_matches('/'))
                    .is_ok_and(|pattern| {
                        pattern.matches_with(
                            relative,
                            glob::MatchOptions {
                                require_literal_separator: true,
                                ..Default::default()
                            },
                        )
                    })
            })
            .then(|| root.to_path_buf())
    })
}

// A path repository declares packages consumed from the parent project, not
// standalone installs. Keep package identity at the member; only the install
// (and its cache inputs and outputs) moves to the owner.
fn composer_path_repository_root(member: &Path) -> Option<PathBuf> {
    if !member.join("composer.json").is_file() || member.join("composer.lock").is_file() {
        return None;
    }
    member
        .ancestors()
        .take_while(|root| !root.as_os_str().is_empty())
        .skip(1)
        .zip(member.ancestors())
        .take_while(|(_, child)| !child.join(".git").exists())
        .find_map(|(root, _)| {
            let manifest: Value =
                serde_json::from_slice(&fs::read(root.join("composer.json")).ok()?).ok()?;
            let relative = member.strip_prefix(root).ok()?;
            let repositories = &manifest["repositories"];
            let mut entries: Box<dyn Iterator<Item = &Value>> = match repositories {
                Value::Array(entries) => Box::new(entries.iter()),
                Value::Object(entries) => Box::new(entries.values()),
                _ => return None,
            };
            entries
                .any(|entry| {
                    entry["type"] == "path"
                        && entry["url"].as_str().is_some_and(|pattern| {
                            glob::Pattern::new(
                                pattern.trim_start_matches("./").trim_end_matches('/'),
                            )
                            .is_ok_and(|pattern| {
                                pattern.matches_path_with(
                                    relative,
                                    glob::MatchOptions {
                                        require_literal_separator: true,
                                        ..Default::default()
                                    },
                                )
                            })
                        })
                })
                .then(|| root.to_path_buf())
        })
}

impl AdapterPackageManager {
    fn selection_root(&self, path: &Path) -> Option<PathBuf> {
        let matches = |directory: &Path| {
            self.selection
                .files
                .iter()
                .any(|file| directory.join(file).exists())
        };
        match self.selection.search.as_deref() {
            Some("upward") => path
                .ancestors()
                .find(|directory| matches(directory))
                .map(Path::to_path_buf),
            _ => (self.id == "composer")
                .then(|| composer_path_repository_root(path))
                .flatten()
                .or_else(|| matches(path).then(|| path.to_path_buf()))
                .or_else(|| {
                    // npm workspaces share the root lockfile, but package identity
                    // and update commands must continue to address the member.
                    (self.id == "npm")
                        .then(|| npm_workspace_root(path, &self.selection.files))
                        .flatten()
                }),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct AdapterSelection {
    priority: u64,
    #[serde(default)]
    files: Vec<String>,
    search: Option<String>,
    #[serde(default)]
    default: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct AdapterCommands {
    status: Option<AdapterCommand>,
    install: Option<AdapterCommand>,
    update: Option<AdapterCommand>,
    reusable: Option<AdapterCommand>,
}

#[derive(Debug, Clone, Deserialize)]
struct AdapterCommand {
    command: String,
    #[serde(default)]
    berry_command: Option<String>,
    #[serde(default)]
    success_exit_codes: Vec<i32>,
    #[serde(default)]
    requires_lockfile: bool,
    #[serde(default)]
    reusable_reason: Option<String>,
    #[serde(default)]
    stale_reason: Option<String>,
}

impl AdapterCommand {
    fn success_codes(&self) -> Vec<i32> {
        if self.success_exit_codes.is_empty() {
            vec![0]
        } else {
            self.success_exit_codes.clone()
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct AdapterPackageIdentity {
    manifest: PathBuf,
    name: String,
    dependencies: Vec<String>,
    /// Where the package manager records resolved versions, so status can
    /// report what is locked without installing anything.
    #[serde(default)]
    lockfile: Option<AdapterLockfile>,
}

/// A JSON lockfile described declaratively, so core reads any package
/// manager's lock without knowing its format.
///
/// `packages` lists JSON keys whose values are arrays of package entries; each
/// entry carries its name, version, and optionally a resolved reference at the
/// given field paths. A dotted path (`source.reference`) descends into objects,
/// and `reference` lists fallbacks tried in order.
#[derive(Debug, Clone, Deserialize)]
struct AdapterLockfile {
    path: PathBuf,
    packages: Vec<String>,
    #[serde(default = "default_lock_name_field")]
    name: String,
    #[serde(default = "default_lock_version_field")]
    version: String,
    #[serde(default)]
    reference: Vec<String>,
}

fn default_lock_name_field() -> String {
    "name".to_string()
}

fn default_lock_version_field() -> String {
    "version".to_string()
}

/// A resolved package read from an adapter lockfile.
struct AdapterLockedPackage {
    version: Option<String>,
    reference: Option<String>,
}

fn json_field<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    path.split('.')
        .try_fold(value, |current, key| current.get(key))
}

fn json_string_field(value: &serde_json::Value, path: &str) -> Option<String> {
    json_field(value, path)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Read resolved versions from a declared lockfile. A missing or unreadable
/// lock yields no entries rather than an error: status still reports declared
/// constraints, and a caller comparing versions sees the package as unlocked
/// instead of the whole status failing.
fn read_adapter_lockfile(
    project_path: &Path,
    lockfile: &AdapterLockfile,
) -> std::collections::HashMap<String, AdapterLockedPackage> {
    let mut locked = std::collections::HashMap::new();
    let Ok(raw) = fs::read_to_string(project_path.join(&lockfile.path)) else {
        return locked;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return locked;
    };
    for key in &lockfile.packages {
        let Some(entries) = value.get(key).and_then(serde_json::Value::as_array) else {
            continue;
        };
        for entry in entries {
            let Some(name) = json_string_field(entry, &lockfile.name) else {
                continue;
            };
            let version = json_string_field(entry, &lockfile.version);
            let reference = lockfile
                .reference
                .iter()
                .find_map(|path| json_string_field(entry, path));
            locked
                .entry(name)
                .or_insert(AdapterLockedPackage { version, reference });
        }
    }
    locked
}

fn read_adapter_json(path: &Path) -> Result<serde_json::Value> {
    let raw = fs::read_to_string(path)
        .map_err(|e| Error::internal_io(e.to_string(), Some(path.display().to_string())))?;
    serde_json::from_str(&raw)
        .map_err(|e| Error::validation_invalid_json(e, Some(path.display().to_string()), Some(raw)))
}

/// The repo-level config file that carries the component's `deps` manifest.
const COMPONENT_CONFIG_FILE: &str = "homeboy.json";
/// The `homeboy.json` key the dependency manifest lives under.
const COMPONENT_DEPS_KEY: &str = "deps";

#[derive(Debug, Clone)]
pub(crate) struct ManifestDependencyProvider {
    manifest: DependencyAdapterManifest,
}

impl ManifestDependencyProvider {
    fn load(path: &Path) -> Result<Option<Self>> {
        let Some(declaration) = read_component_deps_declaration(path)? else {
            return Ok(None);
        };
        // Declarations carrying the adapter manifest schema resolve through
        // `AdapterDependencyProvider::load_local` instead.
        if declaration.get("schema").is_some() {
            return Ok(None);
        }

        let manifest =
            parse_dependency_adapter_manifest(declaration, &path.join(COMPONENT_CONFIG_FILE))?;
        Ok(Some(Self { manifest }))
    }

    fn command(
        &self,
        command: &DependencyAdapterCommand,
        context: DependencyProviderContext<'_>,
        package: Option<&str>,
        constraint: Option<&str>,
    ) -> DependencyProviderCommand {
        let mut argv = command.argv.clone();
        for arg in &mut argv {
            *arg = expand_manifest_command_arg(arg, package, constraint);
        }
        argv.retain(|arg| !arg.is_empty());
        let program = argv.first().cloned().unwrap_or_default();
        let args = argv.into_iter().skip(1).collect();
        let cwd = command
            .cwd
            .as_ref()
            .map(|cwd| context.path.join(cwd))
            .unwrap_or_else(|| context.path.to_path_buf());
        DependencyProviderCommand::new(program, args, cwd)
    }

    fn install_outputs(&self) -> Result<Vec<DependencyInstallOutput>> {
        dependency_install_outputs(&self.manifest.outputs)
    }

    fn hydration_plan(
        &self,
        context: DependencyProviderContext<'_>,
        control: &CooperativeControl,
    ) -> Result<Option<DependencyProviderHydrationPlan>> {
        if control.is_cancelled() {
            return Ok(None);
        }
        let Some(install) = self.manifest.commands.install.as_ref() else {
            return Ok(None);
        };
        let reusable = self.manifest.commands.reusable.as_ref().map(|command| {
            DependencyProviderReusableState {
                command: self.command(command, context, None, None),
                reusable_exit_codes: command.success_codes(),
                reusable_reason: command
                    .reusable_reason
                    .clone()
                    .unwrap_or_else(|| "provider_declared_state_reusable".to_string()),
                stale_reason: command
                    .stale_reason
                    .clone()
                    .unwrap_or_else(|| "provider_declared_state_stale".to_string()),
            }
        });
        Ok(Some(DependencyProviderHydrationPlan {
            provider_id: self.manifest.provider.clone(),
            adapter_id: None,
            download_cache: None,
            download_auth: None,
            install: self.command(install, context, None, None),
            install_success_exit_codes: install.success_codes(),
            reusable,
            outputs: self.install_outputs()?,
            cache_key_files: Vec::new(),
            after_restore: None,
        }))
    }

    fn status_with_filter(&self, package_filter: Option<&str>) -> ProviderDependencyStatus {
        ProviderDependencyStatus {
            package_manager: self.manifest.provider.clone(),
            dependency_identities: self.manifest.dependency_identities.clone(),
            packages: self
                .manifest
                .packages
                .iter()
                .filter(|package| {
                    package_filter
                        .map(|filter| filter == package.name)
                        .unwrap_or(true)
                })
                .cloned()
                .collect(),
        }
    }
}

impl ManifestDependencyProvider {
    fn status(
        &self,
        request: DependencyProviderStatusRequest<'_>,
    ) -> Result<ProviderDependencyStatus> {
        Ok(self.status_with_filter(request.package_filter))
    }

    fn handles_package(&self, request: DependencyProviderPackageRequest<'_>) -> Result<bool> {
        Ok(self
            .manifest
            .packages
            .iter()
            .any(|package| package.name == request.package)
            || self.manifest.commands.update.is_some())
    }

    fn update(
        &self,
        request: DependencyProviderUpdateRequest<'_>,
    ) -> Result<DependencyUpdateResult> {
        let Some(command) = &self.manifest.commands.update else {
            return Err(Error::validation_invalid_argument(
                "dependency_provider",
                format!(
                    "Dependency adapter '{}' does not define an update command",
                    self.manifest.provider
                ),
                Some(self.manifest.provider.clone()),
                None,
            ));
        };
        let before = self
            .status_with_filter(Some(request.package))
            .packages
            .into_iter()
            .next();
        let command = self.command(
            command,
            request.context,
            Some(request.package),
            request.constraint,
        );
        let result = run_dependency_provider_command(&command, "command")?;
        let after = self
            .status_with_filter(Some(request.package))
            .packages
            .into_iter()
            .next();

        Ok(dependency_update_result(
            request,
            self.manifest.provider.clone(),
            result,
            before,
            after,
        ))
    }

    fn install(
        &self,
        context: DependencyProviderContext<'_>,
    ) -> Result<Option<DependencyCommandResult>> {
        let Some(command) = &self.manifest.commands.install else {
            return Ok(None);
        };
        let command = self.command(command, context, None, None);
        Ok(Some(run_dependency_provider_command(&command, "install")?))
    }
}

#[derive(Debug, Clone, Deserialize)]
struct DependencyAdapterManifest {
    provider: String,
    #[serde(default)]
    dependency_identities: Vec<String>,
    #[serde(default)]
    packages: Vec<DependencyPackage>,
    #[serde(default)]
    commands: DependencyAdapterCommands,
    #[serde(default)]
    outputs: Vec<DependencyAdapterOutput>,
}

fn dependency_install_outputs(
    outputs: &[DependencyAdapterOutput],
) -> Result<Vec<DependencyInstallOutput>> {
    outputs
        .iter()
        .map(|output| {
            if output.path.as_os_str().is_empty()
                || output.path.is_absolute()
                || output
                    .path
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir))
            {
                return Err(Error::validation_invalid_argument(
                    "dependency_provider.outputs",
                    "dependency output paths must be non-empty and relative to the workspace",
                    Some(output.path.display().to_string()),
                    None,
                ));
            }
            Ok(DependencyInstallOutput {
                path: output.path.display().to_string(),
                kind: match output.kind {
                    DependencyAdapterOutputKind::Path => DependencyInstallOutputKind::Path,
                    DependencyAdapterOutputKind::File => DependencyInstallOutputKind::File,
                    DependencyAdapterOutputKind::Directory => {
                        DependencyInstallOutputKind::Directory
                    }
                },
            })
        })
        .collect()
}

#[derive(Debug, Clone, Default, Deserialize)]
struct DependencyAdapterCommands {
    install: Option<DependencyAdapterCommand>,
    update: Option<DependencyAdapterCommand>,
    reusable: Option<DependencyAdapterCommand>,
}

#[derive(Debug, Clone, Deserialize)]
struct DependencyAdapterCommand {
    argv: Vec<String>,
    cwd: Option<PathBuf>,
    #[serde(default)]
    success_exit_codes: Vec<i32>,
    #[serde(default)]
    reusable_reason: Option<String>,
    #[serde(default)]
    stale_reason: Option<String>,
}

impl DependencyAdapterCommand {
    fn success_codes(&self) -> Vec<i32> {
        if self.success_exit_codes.is_empty() {
            vec![0]
        } else {
            self.success_exit_codes.clone()
        }
    }
}

fn parse_dependency_adapter_manifest(
    value: serde_json::Value,
    source: &Path,
) -> Result<DependencyAdapterManifest> {
    let manifest: DependencyAdapterManifest = serde_json::from_value(value)
        .map_err(|e| Error::validation_invalid_json(e, Some(source.display().to_string()), None))?;
    if manifest.provider.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "deps.provider",
            "Dependency manifest provider must not be empty".to_string(),
            None,
            None,
        ));
    }
    for command in [
        manifest.commands.install.as_ref(),
        manifest.commands.update.as_ref(),
        manifest.commands.reusable.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if command.argv.is_empty() {
            return Err(Error::validation_invalid_argument(
                "commands.argv",
                "Dependency adapter command argv must not be empty".to_string(),
                None,
                None,
            ));
        }
    }
    Ok(manifest)
}

fn expand_manifest_command_arg(
    arg: &str,
    package: Option<&str>,
    constraint: Option<&str>,
) -> String {
    arg.replace("{package}", package.unwrap_or_default())
        .replace("{constraint}", constraint.unwrap_or_default())
}

pub(crate) struct ComponentScriptDependencyProvider;

impl ComponentScriptDependencyProvider {
    fn status(
        &self,
        request: DependencyProviderStatusRequest<'_>,
    ) -> Result<ProviderDependencyStatus> {
        let mut args = vec!["status".to_string()];
        if let Some(package_filter) = request.package_filter {
            args.push(package_filter.to_string());
        }
        let output =
            run_component_deps_script(request.context.component, request.context.path, &args)?;
        let status: ExtensionStatusOutput = parse_extension_output(&output.stdout, "deps status")?;

        Ok(ProviderDependencyStatus {
            package_manager: status.package_manager,
            dependency_identities: status.dependency_identities,
            packages: status.packages,
        })
    }

    fn handles_package(&self, _request: DependencyProviderPackageRequest<'_>) -> Result<bool> {
        Ok(true)
    }

    fn update(
        &self,
        request: DependencyProviderUpdateRequest<'_>,
    ) -> Result<DependencyUpdateResult> {
        let component = request.context.component;
        let path = request.context.path;
        let package = request.package;
        let mut args = vec!["update".to_string(), package.to_string()];
        if let Some(constraint) = request.constraint {
            args.push(constraint.to_string());
        }
        let output = run_component_deps_script(component, path, &args)?;
        let mut result: DependencyUpdateResult =
            parse_extension_output(&output.stdout, "deps update")?;
        result.component_id = component.id.clone();
        result.component_path = path.display().to_string();
        result.package = package.to_string();
        result.requested_constraint = request.constraint.map(str::to_string);
        result.stdout = output.stdout;
        result.stderr = output.stderr;
        result.install = None;
        result.rebuild = None;
        Ok(result)
    }

    fn install(
        &self,
        context: DependencyProviderContext<'_>,
    ) -> Result<Option<DependencyCommandResult>> {
        let args = vec!["install".to_string()];
        let output = run_component_deps_script(context.component, context.path, &args)?;
        Ok(Some(DependencyCommandResult {
            command: component_deps_script_command(context.component, &args),
            skipped: false,
            status: Some(output.exit_code),
            stdout: output.stdout,
            stderr: output.stderr,
        }))
    }
}

pub(crate) struct ExtensionDependencyProvider {
    context: ExtensionExecutionContext,
}

impl ExtensionDependencyProvider {
    pub(crate) fn preview_installs(
        &self,
        path: &Path,
        checkout: &Path,
        lab: bool,
    ) -> Result<Vec<super::DependencySetupCommand>> {
        let manifest = crate::extension::catalog::load_extension(&self.context.extension_id)?;
        let Some(deps) = manifest.deps else {
            return Ok(Vec::new());
        };
        let script = if lab {
            format!(
                "~/.config/homeboy/extensions/{}/{}",
                self.context.extension_id, self.context.script_path
            )
        } else {
            self.context
                .extension_path
                .join(&self.context.script_path)
                .display()
                .to_string()
        };
        Ok(deps
            .preview_installs
            .into_iter()
            .filter(|step| path.join(&step.manifest).is_file())
            .map(|step| {
                let argv = ["bash".to_string(), script.clone()]
                    .into_iter()
                    .chain(step.args)
                    .collect::<Vec<_>>();
                super::DependencySetupCommand::new(
                    &step.package_manager,
                    "install",
                    &argv,
                    path,
                    checkout,
                )
            })
            .collect())
    }

    fn status(
        &self,
        request: DependencyProviderStatusRequest<'_>,
    ) -> Result<ProviderDependencyStatus> {
        let mut args = vec!["status".to_string()];
        if let Some(package_filter) = request.package_filter {
            args.push(package_filter.to_string());
        }
        let output = self.run(request.context.component, request.context.path, &args)?;
        let status: ExtensionStatusOutput = parse_extension_output(&output.stdout, "deps status")?;

        Ok(ProviderDependencyStatus {
            package_manager: status.package_manager,
            dependency_identities: status.dependency_identities,
            packages: status.packages,
        })
    }

    fn handles_package(&self, _request: DependencyProviderPackageRequest<'_>) -> Result<bool> {
        Ok(true)
    }

    fn update(
        &self,
        request: DependencyProviderUpdateRequest<'_>,
    ) -> Result<DependencyUpdateResult> {
        let component = request.context.component;
        let path = request.context.path;
        let package = request.package;
        let mut args = vec!["update".to_string(), package.to_string()];
        if let Some(constraint) = request.constraint {
            args.push(constraint.to_string());
        }
        let output = self.run(component, path, &args)?;
        let mut result: DependencyUpdateResult =
            parse_extension_output(&output.stdout, "deps update")?;
        result.component_id = component.id.clone();
        result.component_path = path.display().to_string();
        result.package = package.to_string();
        result.requested_constraint = request.constraint.map(str::to_string);
        result.stdout = output.stdout;
        result.stderr = output.stderr;
        result.install = None;
        result.rebuild = None;
        Ok(result)
    }

    fn install(
        &self,
        context: DependencyProviderContext<'_>,
    ) -> Result<Option<DependencyCommandResult>> {
        let args = vec!["install".to_string()];
        let output = self.run(context.component, context.path, &args)?;
        Ok(Some(DependencyCommandResult {
            command: extension_deps_command(&args),
            skipped: false,
            status: Some(output.exit_code),
            stdout: output.stdout,
            stderr: output.stderr,
        }))
    }

    fn hydration_plans(
        &self,
        context: DependencyProviderContext<'_>,
        control: &CooperativeControl,
    ) -> Result<Vec<DependencyProviderHydrationPlan>> {
        if control.is_cancelled() {
            return Ok(Vec::new());
        }
        let status = self.status_controlled(
            DependencyProviderStatusRequest {
                context,
                package_filter: None,
            },
            control,
        )?;
        let args = vec!["install-command".to_string()];
        if control.is_cancelled() {
            return Ok(Vec::new());
        }
        let output = self.run_controlled(context.component, context.path, &args, control)?;
        let declaration: ExtensionInstallPlanOutput =
            parse_extension_output(&output.stdout, "deps install-command")?;
        let declarations = match declaration {
            ExtensionInstallPlanOutput::Steps { steps } => steps,
            ExtensionInstallPlanOutput::Single(step) => vec![step],
        };
        declarations
            .into_iter()
            .filter_map(|declaration| {
                self.resolve_install_step(context.path, &status.package_manager, declaration)
                    .transpose()
            })
            .collect()
    }

    fn resolve_install_step(
        &self,
        path: &Path,
        provider: &str,
        mut declaration: ExtensionInstallCommandOutput,
    ) -> Result<Option<DependencyProviderHydrationPlan>> {
        let use_adapter_layout = declaration.use_adapter_layout;
        let provider = declaration
            .package_manager
            .take()
            .unwrap_or_else(|| provider.to_string());
        let Some(mut plan) = hydration_plan_from_extension_output(provider, path, declaration)?
        else {
            return Ok(None);
        };
        if use_adapter_layout {
            if let Some(adapter) =
                AdapterDependencyProvider::load(path)?
                    .into_iter()
                    .find(|adapter| {
                        adapter.adapter.package_manager().id == plan.provider_id
                            && adapter.adapter.install_path == plan.install.cwd
                    })
            {
                (plan.outputs, plan.cache_key_files) = adapter.cache_layout()?;
                plan.adapter_id = Some(adapter.adapter.id.clone());
                plan.after_restore = adapter.after_restore(&plan.install);
                if plan.download_cache.is_none() {
                    plan.download_cache = adapter.download_cache();
                }
            }
        }
        Ok(Some(plan))
    }

    fn status_controlled(
        &self,
        request: DependencyProviderStatusRequest<'_>,
        control: &CooperativeControl,
    ) -> Result<ProviderDependencyStatus> {
        if control.is_cancelled() {
            return Err(Error::internal_unexpected(
                "extension dependency provider cancelled before status discovery",
            ));
        }
        let mut args = vec!["status".to_string()];
        if let Some(package_filter) = request.package_filter {
            args.push(package_filter.to_string());
        }
        let output = self.run_controlled(
            request.context.component,
            request.context.path,
            &args,
            control,
        )?;
        let status: ExtensionStatusOutput = parse_extension_output(&output.stdout, "deps status")?;
        Ok(ProviderDependencyStatus {
            package_manager: status.package_manager,
            dependency_identities: status.dependency_identities,
            packages: status.packages,
        })
    }
}

impl ExtensionDependencyProvider {
    fn run(
        &self,
        component: &Component,
        path: &Path,
        args: &[String],
    ) -> Result<crate::component_script_provider::ComponentScriptOutput> {
        crate::component_script_provider::run_with_context(
            &self.context,
            component,
            Some(path.display().to_string()),
            args,
        )
    }

    fn run_controlled(
        &self,
        component: &Component,
        path: &Path,
        args: &[String],
        control: &CooperativeControl,
    ) -> Result<crate::component_script_provider::ComponentScriptOutput> {
        crate::component_script_provider::run_with_context_controlled(
            &self.context,
            component,
            Some(path.display().to_string()),
            args,
            control,
        )
    }
}

fn run_component_deps_script(
    component: &Component,
    path: &Path,
    args: &[String],
) -> Result<crate::component_script_provider::ComponentScriptOutput> {
    let output = crate::component_script_provider::run_component_scripts_with_env(
        component,
        ExtensionCapability::Deps,
        path,
        false,
        &[],
        args,
    )?;
    if !output.success {
        return Err(Error::validation_invalid_argument(
            "dependency_provider",
            format!(
                "Dependency provider command failed with status {}: {}",
                output.exit_code,
                failure_output_tail(&output.stderr, &output.stdout)
            ),
            None,
            Some(vec![format!(
                "Run the component deps script manually in {}",
                path.display()
            )]),
        ));
    }
    Ok(output)
}

fn component_deps_script_command(component: &Component, args: &[String]) -> Vec<String> {
    let mut command = vec!["scripts.deps".to_string()];
    command.extend(
        component
            .script_commands(ExtensionCapability::Deps)
            .iter()
            .cloned(),
    );
    command.extend(args.iter().cloned());
    command
}

fn extension_deps_command(args: &[String]) -> Vec<String> {
    let mut command = vec!["extension.deps".to_string()];
    command.extend(args.iter().cloned());
    command
}

fn dependency_update_result(
    request: DependencyProviderUpdateRequest<'_>,
    provider: String,
    result: DependencyCommandResult,
    before: Option<DependencyPackage>,
    after: Option<DependencyPackage>,
) -> DependencyUpdateResult {
    DependencyUpdateResult {
        component_id: request.context.component.id.clone(),
        component_path: request.context.path.display().to_string(),
        package_manager: provider,
        package: request.package.to_string(),
        requested_constraint: request.constraint.map(str::to_string),
        command: result.command,
        before,
        after,
        stdout: result.stdout,
        stderr: result.stderr,
        install: None,
        rebuild: None,
    }
}

pub(crate) fn run_dependency_provider_command(
    command: &DependencyProviderCommand,
    operation: &str,
) -> Result<DependencyCommandResult> {
    let output = Command::new(&command.program)
        .args(&command.args)
        .current_dir(&command.cwd)
        .output()
        .map_err(|e| {
            Error::internal_io(e.to_string(), Some("run dependency provider".to_string()))
        })?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let status = output.status.code();
    if !output.status.success() {
        return Err(Error::validation_invalid_argument(
            "dependency_provider",
            format!(
                "Dependency provider {} failed with status {}: {}",
                operation,
                output.status,
                failure_output_tail(&stderr, &stdout)
            ),
            None,
            Some(vec![format!(
                "Run manually in {}: {}",
                command.cwd.display(),
                command.argv().join(" ")
            )]),
        ));
    }

    Ok(DependencyCommandResult {
        command: command.argv(),
        skipped: false,
        status,
        stdout,
        stderr,
    })
}

fn run_adapter_command(
    command: &DependencyProviderCommand,
    operation: &str,
    success_exit_codes: &[i32],
) -> Result<DependencyCommandResult> {
    let output = Command::new(&command.program)
        .args(&command.args)
        .current_dir(&command.cwd)
        .output()
        .map_err(|e| {
            Error::internal_io(e.to_string(), Some("run dependency adapter".to_string()))
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let status = output.status.code();
    let allowed = if success_exit_codes.is_empty() {
        output.status.success()
    } else {
        status.is_some_and(|code| success_exit_codes.contains(&code))
    };
    if !allowed {
        return Err(Error::validation_invalid_argument(
            "dependency_provider",
            format!(
                "Dependency adapter {} failed with status {}: {}",
                operation,
                output.status,
                failure_output_tail(&stderr, &stdout)
            ),
            None,
            Some(vec![format!(
                "Run manually in {}: {}",
                command.cwd.display(),
                command.argv().join(" ")
            )]),
        ));
    }
    Ok(DependencyCommandResult {
        command: command.argv(),
        skipped: false,
        status,
        stdout,
        stderr,
    })
}

#[derive(Debug, Deserialize)]
struct ExtensionStatusOutput {
    package_manager: String,
    #[serde(default)]
    dependency_identities: Vec<String>,
    #[serde(default)]
    packages: Vec<DependencyPackage>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ExtensionInstallPlanOutput {
    Steps {
        steps: Vec<ExtensionInstallCommandOutput>,
    },
    Single(ExtensionInstallCommandOutput),
}

#[derive(Debug, Deserialize)]
struct ExtensionInstallCommandOutput {
    command: Vec<String>,
    #[serde(default)]
    package_manager: Option<String>,
    #[serde(default)]
    use_adapter_layout: bool,
    #[serde(default)]
    success_exit_codes: Vec<i32>,
    #[serde(default)]
    reusable: Option<ExtensionReusableStateOutput>,
    #[serde(default)]
    outputs: Vec<DependencyAdapterOutput>,
    #[serde(default)]
    cache_key_files: Vec<PathBuf>,
    #[serde(default)]
    download_cache: Option<DependencyDownloadCache>,
}

#[derive(Debug, Deserialize)]
struct ExtensionReusableStateOutput {
    command: Vec<String>,
    #[serde(default)]
    reusable_exit_codes: Vec<i32>,
    #[serde(default)]
    reusable_reason: Option<String>,
    #[serde(default)]
    stale_reason: Option<String>,
}

fn success_codes(codes: Vec<i32>) -> Vec<i32> {
    if codes.is_empty() {
        vec![0]
    } else {
        codes
    }
}

fn hydration_plan_from_extension_output(
    provider_id: String,
    path: &Path,
    plan: ExtensionInstallCommandOutput,
) -> Result<Option<DependencyProviderHydrationPlan>> {
    if plan.command.is_empty() {
        return Ok(None);
    }
    if plan
        .reusable
        .as_ref()
        .is_some_and(|reusable| reusable.command.is_empty())
    {
        return Err(Error::validation_invalid_argument(
            "dependency_provider",
            "Dependency provider reusable-state declaration returned an empty command".to_string(),
            None,
            None,
        ));
    }
    let reusable = plan.reusable.map(|reusable| {
        let command = DependencyProviderCommand::new(
            reusable.command.first().cloned().unwrap_or_default(),
            reusable.command.into_iter().skip(1).collect(),
            path,
        );
        DependencyProviderReusableState {
            command,
            reusable_exit_codes: success_codes(reusable.reusable_exit_codes),
            reusable_reason: reusable
                .reusable_reason
                .unwrap_or_else(|| "provider_declared_state_reusable".to_string()),
            stale_reason: reusable
                .stale_reason
                .unwrap_or_else(|| "provider_declared_state_stale".to_string()),
        }
    });
    let cache_key_files = plan
        .cache_key_files
        .iter()
        .map(|file| {
            if file.as_os_str().is_empty()
                || !file
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
            {
                return Err(Error::validation_invalid_argument(
                    "dependency_provider.cache_key_files",
                    "dependency cache key files must be non-empty paths relative to the workspace",
                    Some(file.display().to_string()),
                    None,
                ));
            }
            Ok(path.join(file))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(DependencyProviderHydrationPlan {
        provider_id,
        adapter_id: None,
        download_cache: plan.download_cache,
        download_auth: None,
        install: DependencyProviderCommand::new(
            plan.command.first().cloned().unwrap_or_default(),
            plan.command.into_iter().skip(1).collect(),
            path,
        ),
        install_success_exit_codes: success_codes(plan.success_exit_codes),
        reusable,
        outputs: dependency_install_outputs(&plan.outputs)?,
        cache_key_files,
        after_restore: None,
    }))
}

fn parse_extension_output<T: for<'de> Deserialize<'de>>(stdout: &str, action: &str) -> Result<T> {
    serde_json::from_str(stdout).map_err(|e| {
        Error::validation_invalid_json(e, Some(action.to_string()), Some(stdout.to_string()))
    })
}

/// Maximum number of trailing output lines kept in a dependency failure message.
const FAILURE_OUTPUT_TAIL_LINES: usize = 20;

/// Failure detail for a dependency command: the last non-empty lines of
/// stderr, falling back to stdout.
///
/// Tools such as Composer print warnings first and the actual error last
/// (e.g. "Composer could not detect the root package version" precedes
/// the real install failure), so the first line is usually the least
/// useful one. Keep the tail instead (homeboy#15802).
fn failure_output_tail(stderr: &str, stdout: &str) -> String {
    tail_non_empty_lines(stderr, FAILURE_OUTPUT_TAIL_LINES)
        .or_else(|| tail_non_empty_lines(stdout, FAILURE_OUTPUT_TAIL_LINES))
        .unwrap_or_else(|| "no output".to_string())
}

fn tail_non_empty_lines(output: &str, max_lines: usize) -> Option<String> {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(max_lines);
    let mut tail = lines[start..].join("\n");
    if start > 0 {
        tail = format!("[... {start} earlier line(s) omitted]\n{tail}");
    }
    Some(tail)
}

#[cfg(test)]
mod failure_output_tests {
    use super::*;

    #[test]
    fn keeps_the_real_error_after_a_leading_warning() {
        let stderr = "Composer could not detect the root package (chubes/datamachine) version, defaulting to '1.0.0'.\n\nIn GitDownloader.php line 82:\n  Failed to execute git clone --no-checkout -- 'https://github.com/Automattic/blocks-engine.git'\n";
        let detail = failure_output_tail(stderr, "");
        assert!(detail.contains("Failed to execute git clone"), "{detail}");
        assert!(
            detail.contains("could not detect the root package"),
            "{detail}"
        );
    }

    #[test]
    fn falls_back_to_stdout_then_no_output() {
        assert_eq!(failure_output_tail("", "only stdout\n"), "only stdout");
        assert_eq!(failure_output_tail("  \n", "\n"), "no output");
    }

    #[test]
    fn bounds_long_output_to_the_tail() {
        let stderr: String = (1..=50).map(|n| format!("line {n}\n")).collect();
        let detail = failure_output_tail(&stderr, "");
        assert!(
            detail.starts_with("[... 30 earlier line(s) omitted]"),
            "{detail}"
        );
        assert!(detail.ends_with("line 50"), "{detail}");
        assert!(!detail.contains("line 30\n"), "{detail}");
        assert_eq!(detail.lines().count(), FAILURE_OUTPUT_TAIL_LINES + 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::Component;
    use crate::paths;
    use homeboy_extension_contract::ExtensionCapability;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn extension_provider_reports_runner_safe_install_command() {
        // The registry is process-global, so register the production runner
        // (idempotent for every other test) and let it execute `deps.sh`
        // rather than installing a stub that concurrent tests would inherit.
        crate::extension::component_script::register_component_script_runner();
        let dir = tempdir().unwrap();
        let extension_path = dir.path().join("fixture-deps");
        let component_path = dir.path().join("component");
        fs::create_dir_all(&extension_path).unwrap();
        fs::create_dir_all(&component_path).unwrap();
        fs::write(
            extension_path.join("fixture-deps.json"),
            r#"{
                "name": "Fixture Deps",
                "version": "0.0.0",
                "deps": { "extension_script": "deps.sh" }
            }"#,
        )
        .unwrap();
        homeboy_test_support::write_executable(extension_path.join("deps.sh"), r#"#!/bin/sh
case "$1" in
  status) printf '{"package_manager":"fixture","packages":[]}\n' ;;
  install-command) printf '{"command":["fixture-pm","install","--locked"],"outputs":[{"path":"deps","kind":"directory"}]}\n' ;;
  *) exit 64 ;;
esac
"#, 0o755)
        .unwrap();

        let component = Component::new(
            "fixture".to_string(),
            component_path.display().to_string(),
            String::new(),
            None,
        );
        let provider = ExtensionDependencyProvider {
            context: crate::extension::resolve::ExtensionExecutionContext {
                component: component.clone(),
                capability: ExtensionCapability::Deps,
                extension_id: "fixture-deps".to_string(),
                extension_path,
                script_path: "deps.sh".to_string(),
                settings: Vec::new(),
            },
        };

        let status = provider
            .status(DependencyProviderStatusRequest {
                context: DependencyProviderContext {
                    component: &component,
                    path: &component_path,
                },
                package_filter: None,
            })
            .unwrap();
        assert_eq!(status.package_manager, "fixture");

        let control = CooperativeControl::unbounded();
        let plan = provider
            .hydration_plans(
                DependencyProviderContext {
                    component: &component,
                    path: &component_path,
                },
                &control,
            )
            .unwrap()
            .remove(0);
        assert_eq!(
            plan.install.argv(),
            vec!["fixture-pm", "install", "--locked"]
        );
        assert_eq!(plan.install.cwd, component_path);
        assert_eq!(
            plan.outputs,
            vec![DependencyInstallOutput {
                path: "deps".to_string(),
                kind: DependencyInstallOutputKind::Directory,
            }]
        );
    }

    #[test]
    fn extension_deps_provider_applies_only_where_its_discovery_markers_match() {
        crate::test_support::with_isolated_home(|home| {
            let extension_dir = home.path().join(".config/homeboy/extensions/marked-deps");
            fs::create_dir_all(&extension_dir).unwrap();
            fs::write(
                extension_dir.join("marked-deps.json"),
                r#"{
                    "name": "Marked Deps",
                    "version": "1.0.0",
                    "deps": { "extension_script": "deps.sh" },
                    "provides": { "discovery_markers": [{ "all": ["package.json"] }] }
                }"#,
            )
            .unwrap();
            let checkout = tempdir().unwrap();
            fs::write(checkout.path().join("package.json"), "{}").unwrap();
            let docs = checkout.path().join("docs");
            fs::create_dir_all(&docs).unwrap();
            let component = Component {
                id: "consumer".to_string(),
                local_path: checkout.path().display().to_string(),
                extensions: Some(
                    [(
                        "marked-deps".to_string(),
                        crate::component::ScopedExtensionConfig::default(),
                    )]
                    .into_iter()
                    .collect(),
                ),
                ..Default::default()
            };
            let control = CooperativeControl::unbounded();
            let is_extension = |providers: &[DependencyProvider]| {
                providers
                    .iter()
                    .any(|provider| matches!(provider, DependencyProvider::Extension(_)))
            };

            let root = resolve_dependency_providers_optional_with_control(
                &component,
                checkout.path(),
                &control,
            )
            .unwrap();
            assert!(is_extension(&root), "the marked project root is hydrated");

            let child =
                resolve_dependency_providers_optional_with_control(&component, &docs, &control)
                    .unwrap();
            assert!(
                !is_extension(&child),
                "a directory the extension does not describe never runs its deps script"
            );
        });
    }

    #[test]
    fn malformed_dependency_adapter_index_is_rejected() {
        let dir = tempdir().unwrap();
        let malformed = dir.path().join("malformed.json");
        fs::write(&malformed, "{ not json }").unwrap();
        assert!(read_dependency_adapter_index(&malformed).is_err());
    }

    #[test]
    fn registry_adapter_precedes_scripts_but_scripts_resolve_without_a_registry() {
        crate::test_support::with_isolated_home(|_| {
            let dir = tempdir().unwrap();
            let project = dir.path().join("project");
            fs::create_dir_all(&project).unwrap();
            fs::write(
                project.join("fixture.json"),
                r#"{"name":"fixture/project"}"#,
            )
            .unwrap();
            let mut component = Component::new(
                "fixture".to_string(),
                project.display().to_string(),
                String::new(),
                None,
            );
            component.scripts = Some(crate::component::ComponentScriptsConfig {
                deps: vec!["true".to_string()],
                ..Default::default()
            });

            let providers = resolve_dependency_providers_optional(&component, &project).unwrap();
            assert!(matches!(
                providers.as_slice(),
                [DependencyProvider::ComponentScript(_)]
            ));

            fs::write(
                project.join(COMPONENT_CONFIG_FILE),
                r#"{"id": "fixture", "deps": {
                    "schema": "homeboy-extension/dependency-adapter-manifest/v1",
                    "id": "fixture",
                    "version": 1,
                    "ecosystem": "fixture",
                    "project_signals": { "root_files": ["fixture.json"] },
                    "capabilities": {},
                    "package_managers": [{
                        "id": "fixture-pm",
                        "selection": { "priority": 1, "default": true },
                        "install": { "intent": "install" },
                        "commands": {},
                        "outputs": [{ "kind": "directory", "path": "deps" }]
                    }]
                }}"#,
            )
            .unwrap();
            let providers = resolve_dependency_providers_optional(&component, &project).unwrap();
            assert!(matches!(
                providers.as_slice(),
                [DependencyProvider::Adapter(_)]
            ));
            fs::remove_file(project.join(COMPONENT_CONFIG_FILE)).unwrap();

            let adapter_dir = paths::extensions()
                .unwrap()
                .join("fixture-extension/dependency-adapters");
            fs::create_dir_all(&adapter_dir).unwrap();
            fs::write(
                adapter_dir.join("index.json"),
                r#"{
                    "schema": "homeboy-extension/dependency-adapter-index/v1",
                    "manifests": [{ "id": "fixture", "ecosystem": "fixture", "path": "fixture.json" }]
                }"#,
            )
            .unwrap();
            fs::write(
                adapter_dir.join("fixture.json"),
                r#"{
                    "schema": "homeboy-extension/dependency-adapter-manifest/v1",
                    "id": "fixture",
                    "version": 1,
                    "ecosystem": "fixture",
                    "project_signals": { "root_files": ["fixture.json"] },
                    "capabilities": {},
                    "package_managers": [{
                        "id": "fixture-pm",
                        "selection": { "priority": 1, "default": true },
                        "install": { "intent": "install" },
                        "commands": {},
                        "outputs": [{ "kind": "directory", "path": "deps" }]
                    }]
                }"#,
            )
            .unwrap();

            let providers = resolve_dependency_providers_optional(&component, &project).unwrap();
            assert!(matches!(
                providers.as_slice(),
                [DependencyProvider::Adapter(_)]
            ));

            fs::write(
                project.join(COMPONENT_CONFIG_FILE),
                r#"{"id": "fixture", "deps": {
                    "provider": "manifest-fixture",
                    "commands": { "install": { "argv": ["true"] } }
                }}"#,
            )
            .unwrap();
            let providers = resolve_dependency_providers_optional(&component, &project).unwrap();
            assert!(matches!(
                providers.as_slice(),
                [DependencyProvider::Manifest(_)]
            ));
        });
    }

    #[test]
    fn global_and_extension_indexes_do_not_duplicate_adapter_ids() {
        crate::test_support::with_isolated_home(|_| {
            let project = tempdir().unwrap();
            fs::write(project.path().join("fixture.json"), "{}").unwrap();
            let extensions = paths::extensions().unwrap();
            for root in [
                extensions.join("dependency-adapters"),
                extensions.join("fixture-extension/dependency-adapters"),
            ] {
                fs::create_dir_all(&root).unwrap();
                fs::write(
                    root.join("index.json"),
                    r#"{
                        "schema": "homeboy-extension/dependency-adapter-index/v1",
                        "manifests": [{ "id": "fixture", "ecosystem": "fixture", "path": "fixture.json" }]
                    }"#,
                )
                .unwrap();
                fs::write(
                    root.join("fixture.json"),
                    r#"{
                        "schema": "homeboy-extension/dependency-adapter-manifest/v1",
                        "id": "fixture",
                        "version": 1,
                        "ecosystem": "fixture",
                        "project_signals": { "root_files": ["fixture.json"] },
                        "package_managers": [{
                            "id": "fixture-pm",
                            "selection": { "priority": 1, "default": true },
                            "commands": { "install": { "command": "true" } },
                            "outputs": [{ "kind": "directory", "path": "deps" }]
                        }]
                    }"#,
                )
                .unwrap();
            }

            let providers = AdapterDependencyProvider::load(project.path()).unwrap();

            assert_eq!(providers.len(), 1);
            assert_eq!(providers[0].adapter.id, "fixture");
        });
    }

    #[test]
    fn adapter_deps_provider_hydration_plan_skips_lockfile_required_install_without_a_lockfile() {
        crate::test_support::with_isolated_home(|_| {
            let project = tempdir().unwrap();
            fs::write(
                project.path().join("package.json"),
                r#"{"name":"fixture/project","dependencies":{"fixture/package":"^1.0"}}"#,
            )
            .unwrap();
            let adapter_dir = paths::extensions()
                .unwrap()
                .join("fixture-extension/dependency-adapters");
            fs::create_dir_all(&adapter_dir).unwrap();
            fs::write(
                adapter_dir.join("index.json"),
                r#"{
                    "schema": "homeboy-extension/dependency-adapter-index/v1",
                    "manifests": [{ "id": "fixture", "ecosystem": "fixture", "path": "fixture.json" }]
                }"#,
            )
            .unwrap();
            fs::write(
                adapter_dir.join("fixture.json"),
                r#"{
                    "schema": "homeboy-extension/dependency-adapter-manifest/v1",
                    "id": "fixture",
                    "version": 1,
                    "ecosystem": "fixture",
                    "project_signals": { "root_files": ["package.json"] },
                    "lockfile_priority": ["package-lock.json"],
                    "package_managers": [{
                        "id": "fixture-npm",
                        "selection": { "priority": 1, "default": true },
                        "commands": {
                            "install": { "command": "npm ci", "requires_lockfile": true }
                        },
                        "package_identity": {
                            "manifest": "package.json",
                            "name": "name",
                            "dependencies": ["dependencies"]
                        },
                        "outputs": [{ "kind": "directory", "path": "node_modules" }]
                    }]
                }"#,
            )
            .unwrap();

            let component = Component::new(
                "fixture".to_string(),
                project.path().display().to_string(),
                String::new(),
                None,
            );
            let providers = AdapterDependencyProvider::load(project.path()).unwrap();
            let [provider] = providers.as_slice() else {
                panic!("expected exactly one adapter provider");
            };
            let control = CooperativeControl::unbounded();
            let context = DependencyProviderContext {
                component: &component,
                path: project.path(),
            };

            assert!(
                provider
                    .hydration_plan(context, &control)
                    .unwrap()
                    .is_none(),
                "a lockfile-required install must not be planned without a declared lockfile"
            );

            fs::write(project.path().join("package-lock.json"), "{}").unwrap();
            let plan = provider
                .hydration_plan(context, &control)
                .unwrap()
                .expect("the declared lockfile makes the lockfile-required install plannable");
            assert_eq!(plan.provider_id, "fixture-npm");
            assert_eq!(plan.install.argv(), vec!["sh", "-c", "npm ci"]);
            assert_eq!(plan.install.cwd, project.path());
        });
    }

    #[test]
    fn npm_workspace_install_keeps_member_identity_and_prefers_member_lockfile() {
        let workspace = tempdir().unwrap();
        let member = workspace.path().join("packages/client");
        fs::create_dir_all(&member).unwrap();
        fs::write(
            member.join("package.json"),
            r#"{"name":"client","dependencies":{"example":"1"}}"#,
        )
        .unwrap();
        fs::write(workspace.path().join("package-lock.json"), "{}").unwrap();
        let adapter = read_installed_dependency_adapter(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../extensions/nodejs/dependency-adapters/examples/nodejs.json"
        )))
        .unwrap();
        for workspaces in [r#"["packages/*"]"#, r#"{"packages":["packages/*"]}"#] {
            fs::write(
                workspace.path().join("package.json"),
                format!(r#"{{"workspaces":{workspaces}}}"#),
            )
            .unwrap();
            let selected = adapter.providers(&member).remove(0);
            assert_eq!(selected.install_path, workspace.path());
            assert_eq!(selected.project_path, member);
            assert_eq!(selected.package_identity().unwrap(), vec!["client"]);
            assert!(selected.has_declared_lockfile());
            // Exercise the same lockfile gate as release preflight without npm/network.
            let provider = AdapterDependencyProvider { adapter: selected };
            let command = AdapterCommand {
                command: "test -f package-lock.json".into(),
                berry_command: None,
                requires_lockfile: true,
                ..serde_json::from_str("{\"command\":\"true\"}").unwrap()
            };
            provider.run(&command, "install").unwrap();
        }
        fs::write(member.join("package-lock.json"), "{}").unwrap();
        assert_eq!(adapter.providers(&member)[0].install_path, member);
        fs::remove_file(member.join("package-lock.json")).unwrap();
        fs::write(
            workspace.path().join("package.json"),
            r#"{"workspaces":["other/*"]}"#,
        )
        .unwrap();
        let selected = adapter.providers(&member).remove(0);
        assert_eq!(selected.install_path, member);
        assert!(!selected.has_declared_lockfile());
    }

    #[test]
    fn composer_path_repository_member_installs_from_the_owning_root() {
        let workspace = tempdir().unwrap();
        let member = workspace.path().join("components/Blueprints");
        fs::create_dir_all(&member).unwrap();
        fs::write(
            member.join("composer.json"),
            r#"{"name":"wp-php-toolkit/blueprints","require":{"wp-php-toolkit/zip":"^0.11"}}"#,
        )
        .unwrap();
        let adapter = read_installed_dependency_adapter(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../extensions/dependency-adapters/examples/composer.json"
        )))
        .unwrap();
        fs::write(
            workspace.path().join("composer.json"),
            r#"{"repositories":[{"type":"path","url":"components/*"}]}"#,
        )
        .unwrap();
        let selected = adapter.providers(&member).remove(0);
        assert_eq!(selected.install_path, workspace.path());
        assert_eq!(selected.project_path, member);

        // A member that is not a declared path repository keeps its own install.
        fs::write(
            workspace.path().join("composer.json"),
            r#"{"repositories":[{"type":"path","url":"other/*"}]}"#,
        )
        .unwrap();
        assert_eq!(adapter.providers(&member)[0].install_path, member);
    }

    #[test]
    fn registry_adapter_dispatches_declared_commands() {
        crate::test_support::with_isolated_home(|_| {
            let dir = tempdir().unwrap();
            let project = dir.path().join("project");
            fs::create_dir_all(&project).unwrap();
            fs::write(
                project.join("fixture.json"),
                r#"{"name":"fixture/project","dependencies":{"fixture/package":"^1.0"}}"#,
            )
            .unwrap();
            homeboy_test_support::write_executable(
                project.join("adapter.sh"),
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> adapter.log\n",
                0o755,
            )
            .unwrap();

            let adapter_dir = paths::extensions()
                .unwrap()
                .join("fixture-extension/dependency-adapters");
            fs::create_dir_all(&adapter_dir).unwrap();
            fs::write(
                adapter_dir.join("index.json"),
                r#"{
                    "schema": "homeboy-extension/dependency-adapter-index/v1",
                    "manifests": [{ "id": "fixture", "ecosystem": "fixture", "path": "fixture.json" }]
                }"#,
            )
            .unwrap();
            fs::write(
                adapter_dir.join("fixture.json"),
                r#"{
                    "schema": "homeboy-extension/dependency-adapter-manifest/v1",
                    "id": "fixture",
                    "version": 1,
                    "ecosystem": "fixture",
                    "project_signals": { "root_files": ["fixture.json"] },
                    "capabilities": {},
                    "package_managers": [{
                        "id": "fixture-pm",
                        "selection": { "priority": 1, "default": true },
                        "install": { "intent": "install" },
                        "commands": {
                            "status": { "command": "sh adapter.sh status" },
                            "install": { "command": "sh adapter.sh install" },
                            "update": { "command": "sh adapter.sh update" }
                        },
                        "package_identity": {
                            "manifest": "fixture.json",
                            "name": "name",
                            "version": "version",
                            "dependencies": ["dependencies"]
                        },
                        "outputs": [{ "kind": "directory", "path": "deps" }]
                    }]
                }"#,
            )
            .unwrap();

            let component = Component::new(
                "fixture".to_string(),
                project.display().to_string(),
                String::new(),
                None,
            );
            let providers = resolve_dependency_providers_optional(&component, &project).unwrap();
            let DependencyProvider::Adapter(provider) = &providers[0] else {
                panic!("expected registry adapter");
            };
            let status = provider
                .status(DependencyProviderStatusRequest {
                    context: DependencyProviderContext {
                        component: &component,
                        path: &project,
                    },
                    package_filter: None,
                })
                .unwrap();
            assert_eq!(status.package_manager, "fixture-pm");
            assert_eq!(status.dependency_identities, vec!["fixture/project"]);
            assert_eq!(status.packages[0].name, "fixture/package");
            provider
                .install(DependencyProviderContext {
                    component: &component,
                    path: &project,
                })
                .unwrap();
            provider
                .update(DependencyProviderUpdateRequest {
                    context: DependencyProviderContext {
                        component: &component,
                        path: &project,
                    },
                    package: "fixture/package",
                    constraint: None,
                })
                .unwrap();
            assert_eq!(
                fs::read_to_string(project.join("adapter.log")).unwrap(),
                "status\ninstall\nstatus\nupdate\nstatus\n"
            );
        });
    }
}
