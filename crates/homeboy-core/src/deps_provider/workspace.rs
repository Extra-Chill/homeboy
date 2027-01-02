//! Workspace membership and the checkout inputs needed to cache Node installs.
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

pub(super) struct CacheInputs {
    pub members: Vec<(PathBuf, Value)>,
    pub files: Vec<PathBuf>,
}

pub(super) fn cache_inputs(root: &Path, manager: &str) -> Option<CacheInputs> {
    let manifest = package_json(root)?;
    let pnpm = manager == "pnpm";
    let (config, files) = if pnpm {
        pnpm_inputs(root, &manifest)?
    } else {
        (None, Vec::new())
    };
    let patterns = match &config {
        // Without an explicit list, pnpm's default varies by version.
        Some(config) => config.get("packages")?.as_array()?.as_slice(),
        None if pnpm => &[],
        None => json_patterns(&manifest)?,
    };
    Some(CacheInputs {
        members: members(root, patterns, pnpm)?,
        files,
    })
}

fn package_json(root: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(root.join("package.json")).ok()?).ok()
}

fn json_patterns(manifest: &Value) -> Option<&[Value]> {
    let Some(workspaces) = manifest.get("workspaces") else {
        return Some(&[]);
    };
    workspaces
        .as_array()
        .or_else(|| workspaces.get("packages")?.as_array())
        .map(Vec::as_slice)
}

pub(super) fn declares_workspace(root: &Path) -> bool {
    package_json(root).is_some_and(|manifest| manifest.get("workspaces").is_some())
        || root.join("pnpm-workspace.yaml").exists()
}

fn normalize(pattern: &str) -> &str {
    pattern.trim_start_matches("./").trim_end_matches('/')
}

fn relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn match_options(require_literal_leading_dot: bool) -> glob::MatchOptions {
    glob::MatchOptions {
        require_literal_separator: true,
        require_literal_leading_dot,
        ..Default::default()
    }
}

/// Find the nearest npm workspace owning this member and its lockfile.
pub(super) fn npm_root(member: &Path, lockfiles: &[String]) -> Option<PathBuf> {
    let member = member.canonicalize().ok()?;
    member.ancestors().skip(1).find_map(|root| {
        if !lockfiles.iter().any(|file| root.join(file).is_file()) {
            return None;
        }
        let relative = member.strip_prefix(root).ok()?;
        json_patterns(&package_json(root)?)?
            .iter()
            .filter_map(Value::as_str)
            .any(|pattern| {
                glob::Pattern::new(normalize(pattern))
                    .is_ok_and(|pattern| pattern.matches_path_with(relative, match_options(false)))
            })
            .then(|| root.to_path_buf())
    })
}

/// Unrecognized patterns or unreadable member manifests opt out rather than
/// caching only part of an install. Exclusions apply regardless of order.
fn members(root: &Path, patterns: &[Value], pnpm: bool) -> Option<Vec<(PathBuf, Value)>> {
    let mut includes = Vec::new();
    let mut excludes = Vec::new();
    for pattern in patterns {
        let raw = pattern.as_str()?;
        let exclude = pnpm && raw.starts_with('!');
        let pattern = normalize(if exclude { &raw[1..] } else { raw });
        if pnpm && pattern == "." {
            continue; // Root is always included, even if a pattern excludes it.
        }
        if pattern.contains(['!', '{', '}', '(', ')', '\\'])
            || (pnpm
                && (pattern.contains(['[', ']'])
                    || pattern.split('/').any(|part| matches!(part, "" | "."))))
            || !relative_path(Path::new(pattern))
        {
            return None;
        }
        if exclude {
            // pnpm applies exclusions to manifest paths, not directories.
            excludes.push(glob::Pattern::new(&format!("{pattern}/package.json")).ok()?);
        } else {
            includes.push(pattern);
        }
    }
    // With only negative patterns pnpm's glob library can imply a wildcard.
    if !excludes.is_empty() && includes.is_empty() {
        return None;
    }
    let options = glob::MatchOptions {
        case_sensitive: pnpm,
        ..match_options(true)
    };
    let mut members = BTreeMap::new();
    for pattern in includes {
        let literal = !pattern.contains(['*', '?', '[']);
        let candidates = if pnpm {
            let parts = pattern
                .split('/')
                .map(glob::Pattern::new)
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            let mut dirs = Vec::new();
            pnpm_glob(root, &parts, options, &mut dirs)?;
            if literal && dirs.is_empty() {
                return None;
            }
            dirs
        } else {
            let absolute = format!("{}/{}", glob::Pattern::escape(root.to_str()?), pattern);
            glob::glob_with(&absolute, options)
                .ok()?
                .collect::<Result<Vec<_>, _>>()
                .ok()?
        };
        for member in candidates {
            let relative = member.strip_prefix(root).ok()?;
            if relative.as_os_str().is_empty()
                || relative.components().any(|part| {
                    part.as_os_str() == "node_modules"
                        || (pnpm && part.as_os_str() == "bower_components")
                })
                || excludes.iter().any(|pattern| {
                    pattern.matches_path_with(&relative.join("package.json"), options)
                })
            {
                continue;
            }
            if pnpm {
                // pnpm also discovers these formats, which this layout cannot describe.
                for name in ["package.yaml", "package.json5"] {
                    if optional_file(&member.join(name))? {
                        return None;
                    }
                }
                if !optional_file(&member.join("package.json"))? {
                    // A literal member must resolve; a glob may match non-packages.
                    if literal {
                        return None;
                    }
                    continue;
                }
            } else if !member.join("package.json").is_file() {
                continue;
            }
            if member
                .ancestors()
                .take_while(|path| *path != root)
                .any(|path| {
                    path.symlink_metadata()
                        .map_or(true, |meta| meta.is_symlink())
                })
            {
                return None;
            }
            let manifest = package_json(&member)?;
            if (!pnpm && manifest.get("workspaces").is_some())
                || (pnpm
                    && (!manifest.is_object()
                        || optional_file(&member.join("pnpm-workspace.yaml"))?))
            {
                return None;
            }
            members.insert(relative.to_path_buf(), manifest);
        }
    }
    Some(members.into_iter().collect())
}

/// Let pnpm order the full graph, including edges through packages without
/// scripts. Each selected member finishes its whole lifecycle before a
/// dependent starts. A regex passed to recursive `run` would instead use
/// manifest key order for the scripts within each member.
pub(super) fn pnpm_member_replay(
    members: &[(PathBuf, Value)],
    stages: &[String],
) -> Option<String> {
    use homeboy_engine_primitives::shell::quote_args;
    let mut cases = Vec::new();
    for (path, manifest) in members {
        let relative = format!("./{}", path.display());
        let commands = declared_scripts(manifest, stages)
            .map(|stage| {
                quote_args(&[
                    "pnpm".into(),
                    "--dir".into(),
                    relative.clone(),
                    "run".into(),
                    stage.clone(),
                ])
            })
            .collect::<Vec<_>>();
        if !commands.is_empty() {
            // Launch from the workspace root so pnpm sets INIT_CWD as install does.
            cases.push(format!(
                "\"$1\"/{}) cd \"$1\" && {} ;;",
                quote_args(&[path.display().to_string()]),
                commands.join(" && ")
            ));
        }
    }
    if cases.is_empty() {
        return None;
    }
    let script = format!("case \"$(pwd -P)\" in\n{}\nesac", cases.join("\n"));
    Some(format!(
        "pnpm --recursive --include-workspace-root --sort --no-reverse --bail --workspace-concurrency=1 exec -- sh -c {} sh \"$(pwd -P)\"",
        quote_args(&[script])
    ))
}

pub(super) fn declared_scripts<'a>(
    manifest: &'a Value,
    stages: &'a [String],
) -> impl Iterator<Item = &'a String> {
    stages
        .iter()
        .filter(|stage| manifest["scripts"][stage.as_str()].is_string())
}

/// Expand pnpm's directory globs without walking linked directories or the
/// installed trees. `**` can stand for zero or more directory levels.
fn pnpm_glob(
    dir: &Path,
    patterns: &[glob::Pattern],
    options: glob::MatchOptions,
    dirs: &mut Vec<PathBuf>,
) -> Option<()> {
    let Some((pattern, rest)) = patterns.split_first() else {
        dirs.push(dir.to_path_buf());
        return Some(());
    };
    let recursive = pattern.as_str() == "**";
    if recursive {
        pnpm_glob(dir, rest, options, dirs)?;
    }
    for entry in fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let filename = entry.file_name();
        let name = filename.to_str()?;
        if matches!(name, "node_modules" | "bower_components")
            || !pattern.matches_with(name, options)
        {
            continue;
        }
        let kind = entry.file_type().ok()?;
        if kind.is_symlink() {
            // File symlinks cannot be package directories.
            if entry.path().metadata().map_or(true, |meta| meta.is_dir()) {
                return None;
            }
        } else if kind.is_dir() {
            pnpm_glob(
                &entry.path(),
                if recursive { patterns } else { rest },
                options,
                dirs,
            )?;
        }
    }
    Some(())
}

/// Missing is distinct from an unreadable or symlinked input.
fn optional_file(path: &Path) -> Option<bool> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => Some(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Some(false),
        _ => None,
    }
}

fn pnpm_inputs(root: &Path, manifest: &Value) -> Option<(Option<Value>, Vec<PathBuf>)> {
    let lock = root.join("pnpm-lock.yaml");
    if !manifest.is_object()
        || !optional_file(&root.join("package.json"))?
        || !optional_file(&lock)?
        || root.join("node_modules").is_symlink()
        || root.join("node_modules/.pnpm").is_symlink()
    {
        return None;
    }
    let mut files = vec![root.join("package.json"), lock.clone()];
    let config_path = root.join("pnpm-workspace.yaml");
    let config = if optional_file(&config_path)? {
        let config: Value = serde_yaml_ng::from_slice(&fs::read(&config_path).ok()?).ok()?;
        for (key, value) in config.as_object()? {
            check_setting(root, key, value)?;
        }
        files.push(config_path);
        Some(config)
    } else {
        None
    };
    let npmrc = root.join(".npmrc");
    if optional_file(&npmrc)? {
        for line in fs::read_to_string(&npmrc).ok()?.lines().map(str::trim) {
            if line.is_empty() || line.starts_with(['#', ';']) {
                continue;
            }
            let (key, value) = line.split_once('=')?;
            let value = value.trim().trim_matches(['\'', '"']);
            check_setting(root, key.trim(), &Value::String(value.to_owned()))?;
        }
        files.push(npmrc);
    }
    // TypeScript hooks are supported by newer pnpm but aren't a declared input.
    if optional_file(&root.join(".pnpmfile.mjs"))? || optional_file(&root.join(".pnpmfile.ts"))? {
        return None;
    }
    let hook = root.join(".pnpmfile.cjs");
    if optional_file(&hook)? {
        files.push(hook);
    }
    // pnpm moved patch configuration from package.json to the workspace YAML.
    // The lockfile can also name patch paths (not just their hashes).
    let lock: Value = serde_yaml_ng::from_slice(&fs::read(lock).ok()?).ok()?;
    if !lock.is_null() && !lock.is_object() {
        return None;
    }
    let mut patches = BTreeSet::new();
    let legacy = &manifest["pnpm"];
    if !legacy.is_null() && !legacy.is_object() {
        return None;
    }
    for (key, value) in legacy.as_object().into_iter().flatten() {
        check_setting(root, key, value)?;
    }
    for (source, from_lock) in [(legacy, false), (&lock, true)]
        .into_iter()
        .chain(config.as_ref().map(|config| (config, false)))
    {
        if let Some(dependencies) = source.get("patchedDependencies") {
            for value in dependencies.as_object()?.values() {
                let path = if from_lock {
                    value.get("path")?.as_str()?
                } else {
                    value.as_str()?
                };
                let relative = Path::new(path.trim_start_matches("./"));
                if !relative_path(relative)
                    || !optional_file(&root.join(relative))?
                    || relative
                        .ancestors()
                        .skip(1)
                        .any(|path| root.join(path).is_symlink())
                {
                    return None;
                }
                patches.insert(root.join(relative));
            }
        }
    }
    files.extend(patches);
    Some((config, files))
}

/// Only layouts contained in the declared node_modules trees can be restored.
/// An external download store is fine; an external virtual store is not.
fn check_setting(root: &Path, key: &str, value: &Value) -> Option<()> {
    let key = key.to_ascii_lowercase().replace(['-', '_'], "");
    let text = value.as_str();
    let is = |expected: &str| text == Some(expected);
    let off = || value.as_bool() == Some(false) || is("false");
    let on = || value.as_bool() == Some(true) || is("true");
    let valid = match key.as_str() {
        "virtualstoredir" => text.is_some_and(|value| {
            let path = Path::new(value.strip_prefix("./").unwrap_or(value));
            relative_path(path)
                && path.starts_with("node_modules")
                && path != Path::new("node_modules")
                && path.ancestors().all(|part| !root.join(part).is_symlink())
        }),
        "enableglobalvirtualstore" | "virtualstoreonly" | "ignoreworkspace" | "ignorescripts" => {
            off()
        }
        "enablemodulesdir" | "sharedworkspacelockfile" | "recursiveinstall" => on(),
        "modulesdir" => is("node_modules"),
        "nodelinker" => is("isolated") || is("hoisted"),
        "pnpmfile" => is(".pnpmfile.cjs") || is("./.pnpmfile.cjs"),
        "globalpnpmfile" | "lockfiledir" | "workspacepackages" | "filter" | "filterprod" => false,
        _ => true,
    };
    valid.then_some(())
}
