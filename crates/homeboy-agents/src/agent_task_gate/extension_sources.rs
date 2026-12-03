use super::*;

pub(super) fn select_command_extension_inputs(gates: &mut VerifyGateOptions) -> Result<()> {
    let policy = &mut gates.gate_environment;
    if !policy.isolate_home {
        return Ok(());
    }
    let mut ids = std::collections::BTreeSet::new();
    for command in gates
        .verify
        .iter()
        .chain(&gates.private_verify)
        .chain(&gates.repro)
    {
        gate_runtime::for_each_command_argv(command, |argv| {
            if Path::new(&argv[0]).file_name() != Some("homeboy".as_ref()) {
                return;
            }
            let mut args = argv[1..]
                .iter()
                .map(String::as_str)
                .take_while(|arg| *arg != "--");
            while let Some(arg) = args.next() {
                let id = match arg {
                    "--extension" => args.next(),
                    _ => arg.strip_prefix("--extension="),
                };
                if let Some(id) = id {
                    ids.insert(id.to_owned());
                }
            }
        });
    }
    for id in ids {
        if policy.extension_inputs.iter().any(|input| input.id == id) {
            continue;
        }
        validate_extension_input_id(&id)?;
        let source = homeboy_core::paths::extension(&id)?;
        if !source.is_dir() {
            return Err(Error::invalid_argument(
                "extension",
                format!("gate extension '{id}' is not installed on the controller (searched {}); install it or pass --gate-extension-input", source.display()),
            ));
        }
        homeboy_core::extension::catalog::load_extension(&id)?;
        policy.extension_inputs.push(AgentTaskGateExtensionInput {
            id,
            source: source.display().to_string(),
            identity: None,
            sealed_manifest: None,
        });
    }
    Ok(())
}

/// Extensions declared by the admitted component and by every portable
/// `homeboy.json` in the executing checkout (#15383, #17569), plus the
/// extensions the gate names by id.
pub(super) fn declared_component_extension_ids(
    admitted_component_id: Option<&str>,
    named_extensions: &[String],
    cwd: &Path,
) -> std::collections::BTreeSet<String> {
    let mut components = Vec::new();
    if let Ok(component) = homeboy_core::component::resolve_effective(
        admitted_component_id,
        Some(&cwd.to_string_lossy()),
        None,
    ) {
        components.push(component);
    }
    // Resolve portable sibling contracts from the executing checkout, not
    // controller registry paths. Git excludes ignored dependency trees.
    if let Some((root, files)) = homeboy_core::git::repo_root(cwd).and_then(|root| {
        homeboy_core::git::output_optional(
            &root,
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ],
        )
        .map(|files| (root, files))
    }) {
        for file in files.split('\0') {
            let path = Path::new(file);
            if path.file_name() != Some("homeboy.json".as_ref()) {
                continue;
            }
            let manifest = root.join(path);
            if let Some(component) =
                homeboy_core::component::discover_from_portable(manifest.parent().unwrap_or(&root))
            {
                components.push(component);
            }
        }
    }
    components
        .into_iter()
        .filter_map(|component| component.extensions)
        .flat_map(|linked| linked.into_keys())
        .chain(named_extensions.iter().cloned())
        .collect()
}

/// Record the controller's install source and revision for each declared
/// extension it has installed, so a Lab gate host can provision the same
/// extension (#17769). Explicit inputs and recorded sources are kept.
pub(super) fn with_controller_extension_sources(
    policy: &AgentTaskGateEnvironmentPolicy,
    cwd: &Path,
) -> AgentTaskGateEnvironmentPolicy {
    let mut policy = policy.clone();
    if !policy.isolate_home {
        return policy;
    }
    for id in declared_component_extension_ids(
        policy.admitted_component_id.as_deref(),
        &policy.named_extensions,
        cwd,
    ) {
        if policy.extension_inputs.iter().any(|input| input.id == id)
            || policy
                .extension_sources
                .iter()
                .any(|source| source.id == id)
        {
            continue;
        }
        let Ok(dir) = homeboy_core::paths::extension(&id) else {
            continue;
        };
        if let Some(source) = homeboy_core::extension::lifecycle::read_source_url(&dir) {
            let revision = homeboy_core::extension::lifecycle::read_source_revision_at(&dir);
            policy.extension_sources.push(AgentTaskGateExtensionSource {
                id,
                source,
                revision,
            });
        }
    }
    policy
}
