use super::*;
use homeboy_core::component::Component;
use std::collections::BTreeSet;

pub(super) fn select_command_extension_inputs(gates: &mut VerifyGateOptions) -> Result<()> {
    let policy = &mut gates.gate_environment;
    if !policy.isolate_home {
        return Ok(());
    }
    let ids: BTreeSet<_> = gates
        .verify
        .iter()
        .chain(&gates.private_verify)
        .chain(&gates.repro)
        .flat_map(|command| gate_secret_env::command_extension_ids(&legacy_gate_argv(command)))
        .collect();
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

fn component_extension_ids(component: &Component) -> impl Iterator<Item = String> + '_ {
    component
        .extensions
        .iter()
        .flat_map(|linked| linked.keys().cloned())
}

/// Extensions whose recorded pins must be satisfied before this gate starts.
pub(super) fn required_extension_ids(
    component: Option<&Component>,
    named_extensions: &[String],
    cwd: &Path,
    gate_argvs: &[Vec<String>],
) -> BTreeSet<String> {
    component
        .into_iter()
        .flat_map(component_extension_ids)
        .chain(named_extensions.iter().cloned())
        .chain(
            gate_argvs
                .iter()
                .flat_map(|argv| gate_secret_env::command_extension_ids(argv)),
        )
        .chain(
            gate_argvs
                .iter()
                .flat_map(|argv| gate_secret_env::gate_review_targets(cwd, argv, true))
                .filter_map(|target| target.resolve(cwd))
                .flat_map(|component| component.extensions.into_iter().flatten().map(|(id, _)| id)),
        )
        .collect()
}

/// Siblings may be used by commands that static inspection can't see.
pub(super) fn include_checkout_extensions(ids: &mut BTreeSet<String>, cwd: &Path) {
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
                ids.extend(component_extension_ids(&component));
            }
        }
    }
}

/// Record the controller's install source and revision for each declared
/// extension it has installed, so a Lab gate host can provision the same
/// extension (#17769). Host-local install sources aren't pins on Lab;
/// explicit inputs are transported separately as sealed artifacts.
pub(super) fn runner_extension_policy(
    policy: &AgentTaskGateEnvironmentPolicy,
    cwd: &Path,
    gate_argvs: &[Vec<String>],
) -> AgentTaskGateEnvironmentPolicy {
    let portable = |source: &str| {
        homeboy_core::extension::lifecycle::is_git_url(source)
            && !source.starts_with("file://")
            && (source.contains("://") || source.starts_with("git@"))
    };
    let mut policy = policy.clone();
    policy
        .extension_sources
        .retain(|source| portable(&source.source));
    if !policy.isolate_home {
        return policy;
    }
    let component = resolve_gate_component(&policy, cwd);
    let mut ids = required_extension_ids(
        component.as_ref(),
        &policy.named_extensions,
        cwd,
        gate_argvs,
    );
    include_checkout_extensions(&mut ids, cwd);
    for id in ids {
        if validate_extension_input_id(&id).is_err()
            || policy.extension_inputs.iter().any(|input| input.id == id)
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
        if let Some(source) = homeboy_core::extension::lifecycle::read_source_url(&dir)
            .filter(|source| portable(source))
        {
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
