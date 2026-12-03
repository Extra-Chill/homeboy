//! Shared content-addressed package artifacts. Failure to identify inputs disables reuse.
use super::*;
use sha2::Digest;
use std::{collections::BTreeMap, fs, process::Command};

fn output(path: &Path, program: &str, args: &[&str]) -> Option<Vec<u8>> {
    let result = Command::new(program)
        .args(args)
        .current_dir(path)
        .output()
        .ok()?;
    result.status.success().then_some(result.stdout)
}

pub fn validate_graph(component: &Component) -> Result<()> {
    fn visit(component: &Component, trail: &mut Vec<PathBuf>) -> Result<()> {
        let path = paths::canonical_or_normalized_local_path(&component.local_path);
        if trail.contains(&path) {
            return Err(Error::validation_invalid_argument(
                "build.dependencies",
                format!("Workspace dependency cycle at {}", path.display()),
                None,
                None,
            ));
        }
        trail.push(path);
        for dependency in dependencies(component)? {
            visit(&dependency, trail)?;
        }
        trail.pop();
        Ok(())
    }
    visit(component, &mut Vec::new())
}

/// The component configuration a build consumes: identity, settings, scripts
/// and artifact layout. Deploy-target bindings (remote paths, owners, hooks,
/// provenance) never reach the build, and callers carry different projections
/// of them, so including them would split one package across several keys.
/// Environment overrides are build inputs; source lifetime is execution
/// metadata and stays out of the key.
fn build_inputs(component: &Component) -> Result<serde_json::Value> {
    // Deploy planning can make an extension's artifact pattern explicit and
    // absolute, while an exact-ref checkout can discover it from the extension
    // again. Hash the effective layout relative to the component in both cases.
    let artifact = component::resolve_artifact(component)?;
    let artifact = artifact.map(|pattern| Path::new(&component.local_path).join(pattern));
    let layout = artifact
        .as_deref()
        .map(|path| path.strip_prefix(&component.local_path).unwrap_or(path));
    let env: BTreeMap<&String, &String> = component
        .env
        .iter()
        .filter(|(name, _)| name.as_str() != "HOMEBOY_BUILD_SOURCE_DISPOSABLE")
        .collect();
    Ok(serde_json::json!({
        "env": env,
        "id": component.id,
        "build_artifact": layout,
        "build_command": component.build_command,
        "extensions": component.extensions,
        "capability_extensions": component.capability_extensions,
        "scopes": component.scopes,
        "package_artifacts": component.package_artifacts,
        "scripts": component.scripts,
        "version_targets": component.version_targets,
    }))
}

pub fn content_key(component: &Component) -> Option<String> {
    key(component, &mut Vec::new())
}

fn key(component: &Component, trail: &mut Vec<PathBuf>) -> Option<String> {
    let root = fs::canonicalize(&component.local_path).ok()?;
    if trail.contains(&root) || !component.artifact_inputs.is_empty() {
        return None;
    }
    let dirty = output(
        &root,
        "git",
        &["status", "--porcelain", "--untracked-files=all", "--", "."],
    )?;
    if !dirty.is_empty() {
        return None;
    }
    let index = output(&root, "git", &["ls-files", "-s", "-z", "--", "."])?;
    if index.is_empty() {
        return None;
    }
    let mut hash = homeboy_engine_primitives::content_hash::Sha256::default();
    hash.update(b"homeboy-package-v2\0");
    hash.update(index);
    hash.update(serde_json::to_vec(&build_inputs(component).ok()?).ok()?);
    let resolved = resolve_build_command(component).ok()?;
    trail.push(root.clone());
    let mut ids: Vec<_> = component.extensions.as_ref()?.keys().collect();
    ids.sort();
    let mut declared = false;
    for id in ids {
        let extension = extension::catalog::load_extension(id).ok()?;
        let Some(build) = extension.build.as_ref() else {
            continue;
        };
        let inputs = build.cache.as_ref()?;
        declared = true;
        hash.update(id.as_bytes());
        hash.update(extension.version.as_bytes());
        hash.update(inputs.recipe.as_bytes());
        hash.update(serde_json::to_vec(build).ok()?);
        if let Some(script) = &build.extension_script {
            hash.update(fs::read(paths::extension(id).ok()?.join(script)).ok()?);
        }
        if let Some(script) = &build.pre_build_script {
            hash.update(fs::read(paths::extension(id).ok()?.join(script)).ok()?);
        }
        for command in &inputs.toolchains {
            hash.update(command.as_bytes());
            hash.update(output(&root, "sh", &["-c", command])?);
        }
    }
    for dependency in dependencies(component).ok()? {
        hash.update(key(&dependency, trail)?.as_bytes());
    }
    trail.pop();
    // Commands with absolute extension paths must not tie keys to checkout location.
    if let ResolvedBuildCommand::ComponentScript { command } = resolved {
        hash.update(command.as_bytes());
    }
    declared.then(|| format!("{:x}", hash.finalize()))
}

/// Resolve extension-declared workspace input paths, without technology-specific policy.
pub fn dependencies(component: &Component) -> Result<Vec<Component>> {
    let mut result = Vec::new();
    let config = serde_json::to_value(component).unwrap_or_default();
    if let Some(extensions) = &component.extensions {
        let mut ids: Vec<_> = extensions.keys().collect();
        ids.sort();
        for id in ids {
            let extension = extension::catalog::load_extension(id)?;
            let setting = extension
                .build
                .as_ref()
                .and_then(|b| b.cache.as_ref())
                .and_then(|c| c.dependencies_setting.as_ref());
            let Some(setting) = setting else { continue };
            if let Some(entries) = config["extensions"][id][setting].as_array() {
                for entry in entries {
                    let Some(path) = entry["path"].as_str() else {
                        continue;
                    };
                    let root = Path::new(&component.local_path)
                        .join(path)
                        .join(entry["package_dir"].as_str().unwrap_or(""));
                    let dependency =
                        component::try_discover_from_portable(&root)?.ok_or_else(|| {
                            Error::validation_invalid_argument(
                                "build.dependencies",
                                format!("Missing homeboy.json in {}", root.display()),
                                None,
                                None,
                            )
                        })?;
                    if !result
                        .iter()
                        .any(|c: &Component| c.local_path == dependency.local_path)
                    {
                        result.push(dependency);
                    }
                }
            }
        }
    }
    Ok(result)
}

/// A process-wide and cross-process lease prevents duplicate builds for a key.
/// The file handle releases its OS lock even when a build fails or is interrupted.
pub fn lock(key: &str) -> Option<fs::File> {
    let root = directory()?;
    fs::create_dir_all(&root).ok()?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(format!("{key}.lock")))
        .ok()?;
    file.lock().ok()?;
    Some(file)
}

/// Root shared by build cache entries and exported deploy packages.
pub fn directory() -> Option<PathBuf> {
    std::env::var_os("HOMEBOY_BUILD_CACHE_DIR")
        .map(PathBuf::from)
        .or_else(|| paths::artifact_root().ok().map(|p| p.join("build-cache")))
}

fn artifact(component: &Component) -> Option<PathBuf> {
    let pattern = component::resolve_artifact(component).ok()??;
    resolve_artifact_path_from_root(&pattern, Some(Path::new(&component.local_path))).ok()
}

/// Restore exact package bytes, not dependency install state.
pub fn restore(component: &Component, key: &str) -> bool {
    let Some(dir) = directory().map(|p| p.join(key)) else {
        return false;
    };
    if component::resolve_artifact(component).ok() == Some(None) {
        return dir.join("completed").is_file();
    }
    let Ok(name) = fs::read_to_string(dir.join("path")) else {
        return false;
    };
    let relative = Path::new(&name);
    if relative.is_absolute()
        || relative
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    let target = Path::new(&component.local_path).join(relative);
    let Some(parent) = target.parent() else {
        return false;
    };
    let package = dir.join("package");
    let Ok(expected_digest) = fs::read_to_string(dir.join("sha256")) else {
        return false;
    };
    if !homeboy_engine_primitives::content_hash::sha256_file(&package)
        .is_ok_and(|digest| digest == expected_digest)
    {
        return false;
    }
    fs::create_dir_all(parent).is_ok() && fs::copy(package, target).is_ok()
}

pub fn store(component: &Component, key: &str) {
    let Some(root) = directory() else { return };
    if fs::create_dir_all(&root).is_err() {
        return;
    }
    let Ok(temp) = tempfile::tempdir_in(&root) else {
        return;
    };
    let stored = if component::resolve_artifact(component).ok() == Some(None) {
        fs::write(temp.path().join("completed"), b"").is_ok()
    } else if let Some(artifact) = artifact(component) {
        let Ok(relative) = artifact.strip_prefix(&component.local_path) else {
            return;
        };
        let package = temp.path().join("package");
        fs::copy(&artifact, &package).is_ok()
            && homeboy_engine_primitives::content_hash::sha256_file(&package)
                .is_ok_and(|digest| fs::write(temp.path().join("sha256"), digest).is_ok())
            && fs::write(
                temp.path().join("path"),
                relative.to_string_lossy().as_bytes(),
            )
            .is_ok()
    } else {
        false
    };
    if stored {
        let _ = fs::rename(temp.path(), root.join(key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_inputs_hash_artifact_layout_not_checkout_path() {
        let root = tempfile::tempdir().unwrap();
        let mut component = Component {
            local_path: root.path().join("component").to_string_lossy().into_owned(),
            build_artifact: Some("build/package.zip".into()),
            ..Component::default()
        };
        let original = build_inputs(&component).unwrap();
        let relocated = root.path().join("snapshot");
        component.local_path = relocated.to_string_lossy().into_owned();
        component.build_artifact = Some(
            relocated
                .join("build/package.zip")
                .to_string_lossy()
                .into_owned(),
        );
        assert_eq!(original, build_inputs(&component).unwrap());

        for other in [
            root.path().join("build/package.zip"),
            "dist/package.zip".into(),
        ] {
            component.build_artifact = Some(other.to_string_lossy().into_owned());
            assert_ne!(original, build_inputs(&component).unwrap());
        }
    }
}
