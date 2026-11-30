//! Guard against non-deterministic isolated builds caused by a missing
//! committed lockfile alongside git-pinned dependencies.
//!
//! ## The failure this prevents
//!
//! Homeboy's release/deploy builds run in an isolated tree that only contains
//! committed files. When a manifest pins a dependency to a git ref (e.g.
//! `github:org/pkg#v1.2.3`) but the corresponding lockfile is gitignored or
//! never committed, the isolated install re-resolves that ref from scratch.
//! Git refs are mutable and the package manager's git cache can hand back a
//! *stale* commit for the same tag, producing a different — and sometimes
//! broken — artifact than the one the developer built locally. The build still
//! "succeeds", so a partial/incorrect artifact ships with no hard signal.
//!
//! The durable fix is to commit the lockfile so the isolated build resolves the
//! exact same tree every time. This guard detects the dangerous shape — a
//! manifest with git-pinned deps but no committed lockfile — and fails the
//! release preflight loudly before any artifact is built or shipped.
//!
//! Ecosystem specifics (npm manifest/lockfile names, git-ref dependency syntax)
//! are intentionally contained in this module rather than leaking into deep
//! core; the release pipeline simply invokes the guard during preflight.

use std::path::{Component as PathComponent, Path, PathBuf};

use homeboy_core::component::Component;
use homeboy_core::error::{Error, Result};
use homeboy_core::extension::resolve::extract_component_extension_settings;
use homeboy_core::git;

/// Manifest / lockfile pairing for a single package ecosystem. The first
/// existing-and-committed lockfile in `lockfiles` satisfies the guard.
struct ManifestSpec {
    manifest: &'static str,
    lockfiles: &'static [&'static str],
}

/// Supported manifest ecosystems. Only npm-family manifests currently express
/// git-pinned dependencies in the shape this guard inspects; the list is a
/// table so additional ecosystems can be added without touching the walk.
const MANIFEST_SPECS: &[ManifestSpec] = &[ManifestSpec {
    manifest: "package.json",
    lockfiles: &[
        "package-lock.json",
        "npm-shrinkwrap.json",
        "pnpm-lock.yaml",
        "yarn.lock",
    ],
}];

/// Directories that never contain source-of-truth manifests for the component
/// being released, and would make the walk slow or noisy.
const SKIP_DIRS: &[&str] = &[".git", "node_modules", "vendor", "target", "dist", "build"];

/// A manifest that pins git dependencies but has no committed lockfile.
struct UnlockedManifest {
    /// Manifest path relative to the component root (display form).
    manifest_rel: String,
    /// Example git-pinned dependency specs (for the operator-facing message).
    pinned: Vec<String>,
    /// Lockfile names that would satisfy the guard for this manifest.
    expected_lockfiles: Vec<String>,
}

/// Inspect the component tree for manifests that pin git dependencies without a
/// committed lockfile, and fail loudly when any are found.
///
/// `component_root` must be the original component checkout (it has a `.git`
/// directory) so committed/tracked state can be determined. When the component
/// is not a git repository the guard cannot reason about committed state and is
/// skipped (the broader release flow handles non-git components elsewhere).
pub(crate) fn guard_committed_lockfiles(component_root: &Path) -> Result<()> {
    let root_str = component_root.to_string_lossy();
    if !git::is_git_repo(&root_str) {
        return Ok(());
    }

    let mut offenders = Vec::new();
    collect_unlocked_manifests(component_root, component_root, &mut offenders);

    if offenders.is_empty() {
        return Ok(());
    }

    Err(missing_lockfile_error(&offenders))
}

/// Extension setting naming checkout-external workspace packages the component
/// build/release package step resolves itself (build, pack, install) instead
/// of relying on a raw `file:` link.
const LOCAL_WORKSPACE_DEPENDENCIES_SETTING: &str = "local_workspace_dependencies";

/// A `local_workspace_dependencies` declaration resolved to the absolute path
/// the extension build helper packs (`path`, joined with `package_dir` when set).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeclaredLocalWorkspaceDependency {
    name: String,
    path: PathBuf,
}

/// Collect `extensions.<ext>.settings.local_workspace_dependencies` entries for
/// the component. Paths are relative to the component root, matching how the
/// shared `local-workspace-deps.sh` helper resolves them for the consumer.
/// Malformed entries are ignored here; the extension helper reports them when
/// packaging runs, and an ignored entry simply does not allow anything.
pub(crate) fn declared_local_workspace_dependencies(
    component: &Component,
) -> Vec<DeclaredLocalWorkspaceDependency> {
    let component_root = Path::new(&component.local_path);
    let mut extension_ids: Vec<&String> = component
        .extensions
        .as_ref()
        .map(|extensions| extensions.keys().collect())
        .unwrap_or_default();
    extension_ids.sort();

    let mut declared = Vec::new();
    for extension_id in extension_ids {
        let settings = extract_component_extension_settings(component, extension_id);
        let Some(entries) = settings
            .iter()
            .find(|(key, _)| key == LOCAL_WORKSPACE_DEPENDENCIES_SETTING)
            .and_then(|(_, value)| value.as_array())
        else {
            continue;
        };
        for entry in entries {
            let field = |key: &str| {
                entry
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            };
            let (Some(name), Some(path)) = (field("name"), field("path")) else {
                continue;
            };
            let mut resolved = resolve_file_dependency_path(component_root, path);
            if let Some(package_dir) = field("package_dir") {
                resolved = normalize_path(&resolved.join(package_dir));
            }
            declared.push(DeclaredLocalWorkspaceDependency {
                name: name.to_string(),
                path: resolved,
            });
        }
    }
    declared
}

/// Inspect npm-family manifests for `file:` dependencies that cannot be
/// reproduced from the component checkout used by release packaging.
///
/// A checkout-external `file:` dependency is allowed only when `declared`
/// contains an entry with the same package name whose path resolves to the same
/// target: release packaging resolves those through the extension's
/// `local_workspace_dependencies` build/pack/install step, like build does.
pub(crate) fn guard_local_file_dependencies(
    component_root: &Path,
    declared: &[DeclaredLocalWorkspaceDependency],
) -> Result<()> {
    let mut offenders = Vec::new();
    collect_local_file_dependency_offenders(
        component_root,
        component_root,
        declared,
        &mut offenders,
    );

    if offenders.is_empty() {
        return Ok(());
    }

    Err(local_file_dependency_error(&offenders))
}

fn collect_unlocked_manifests(
    component_root: &Path,
    dir: &Path,
    offenders: &mut Vec<UnlockedManifest>,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };

        if file_type.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if SKIP_DIRS.contains(&name.as_ref()) {
                continue;
            }
            collect_unlocked_manifests(component_root, &path, offenders);
            continue;
        }

        if !file_type.is_file() {
            continue;
        }

        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        let Some(spec) = MANIFEST_SPECS
            .iter()
            .find(|spec| spec.manifest == file_name.as_ref())
        else {
            continue;
        };

        if let Some(offender) = inspect_manifest(component_root, &path, spec) {
            offenders.push(offender);
        }
    }
}

fn collect_local_file_dependency_offenders(
    component_root: &Path,
    dir: &Path,
    declared: &[DeclaredLocalWorkspaceDependency],
    offenders: &mut Vec<LocalFileDependency>,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };

        if file_type.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if SKIP_DIRS.contains(&name.as_ref()) {
                continue;
            }
            collect_local_file_dependency_offenders(component_root, &path, declared, offenders);
            continue;
        }

        if !file_type.is_file() || entry.file_name() != std::ffi::OsStr::new("package.json") {
            continue;
        }

        offenders.extend(local_file_dependency_offenders(
            component_root,
            &path,
            declared,
        ));
    }
}

#[derive(Debug, PartialEq, Eq)]
struct LocalFileDependency {
    manifest_rel: String,
    package: String,
    spec: String,
    resolved_path: String,
    problem: LocalFileDependencyProblem,
}

#[derive(Debug, PartialEq, Eq)]
enum LocalFileDependencyProblem {
    Missing,
    OutsideCheckout,
}

fn local_file_dependency_offenders(
    component_root: &Path,
    manifest_path: &Path,
    declared: &[DeclaredLocalWorkspaceDependency],
) -> Vec<LocalFileDependency> {
    let contents = match std::fs::read_to_string(manifest_path) {
        Ok(contents) => contents,
        Err(_) => return Vec::new(),
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&contents) else {
        return Vec::new();
    };

    let manifest_dir = manifest_path.parent().unwrap_or(component_root);
    let manifest_rel = manifest_path
        .strip_prefix(component_root)
        .map(|rel| rel.to_string_lossy().to_string())
        .unwrap_or_else(|_| manifest_path.to_string_lossy().to_string());
    let sections = [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ];

    let mut offenders = Vec::new();
    for section in sections {
        let Some(map) = value.get(section).and_then(serde_json::Value::as_object) else {
            continue;
        };
        for (package, spec) in map {
            let Some(spec) = spec.as_str() else { continue };
            let Some(local_path) = spec.strip_prefix("file:") else {
                continue;
            };
            let resolved = resolve_file_dependency_path(manifest_dir, local_path);
            let problem = if !resolved.exists() {
                Some(LocalFileDependencyProblem::Missing)
            } else if !path_is_inside(component_root, &resolved)
                && !is_declared_local_workspace_dependency(declared, package, &resolved)
            {
                Some(LocalFileDependencyProblem::OutsideCheckout)
            } else {
                None
            };

            if let Some(problem) = problem {
                offenders.push(LocalFileDependency {
                    manifest_rel: manifest_rel.clone(),
                    package: package.clone(),
                    spec: spec.to_string(),
                    resolved_path: resolved.display().to_string(),
                    problem,
                });
            }
        }
    }

    offenders.sort_by(|a, b| {
        (&a.manifest_rel, &a.package, &a.spec).cmp(&(&b.manifest_rel, &b.package, &b.spec))
    });
    offenders
}

fn resolve_file_dependency_path(manifest_dir: &Path, local_path: &str) -> PathBuf {
    let path = Path::new(local_path);
    if path.is_absolute() {
        normalize_path(path)
    } else {
        normalize_path(&manifest_dir.join(path))
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            PathComponent::CurDir => {}
            PathComponent::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn is_declared_local_workspace_dependency(
    declared: &[DeclaredLocalWorkspaceDependency],
    package: &str,
    resolved: &Path,
) -> bool {
    declared
        .iter()
        .any(|entry| entry.name == package && same_path(&entry.path, resolved))
}

fn same_path(a: &Path, b: &Path) -> bool {
    let a = std::fs::canonicalize(a).unwrap_or_else(|_| normalize_path(a));
    let b = std::fs::canonicalize(b).unwrap_or_else(|_| normalize_path(b));
    a == b
}

fn path_is_inside(root: &Path, path: &Path) -> bool {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| normalize_path(root));
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| normalize_path(path));
    path == root || path.starts_with(root)
}

/// Returns `Some` when `manifest_path` pins git dependencies but has no
/// committed lockfile sibling.
fn inspect_manifest(
    component_root: &Path,
    manifest_path: &Path,
    spec: &ManifestSpec,
) -> Option<UnlockedManifest> {
    let contents = std::fs::read_to_string(manifest_path).ok()?;
    let pinned = git_pinned_dependencies(&contents);
    if pinned.is_empty() {
        return None;
    }

    let dir = manifest_path.parent().unwrap_or(component_root);
    let has_committed_lockfile = spec.lockfiles.iter().any(|lockfile| {
        let lockfile_path = dir.join(lockfile);
        if !lockfile_path.exists() {
            return false;
        }
        match lockfile_path.strip_prefix(component_root) {
            Ok(rel) => git::is_tracked_path(component_root, &rel.to_string_lossy()),
            Err(_) => false,
        }
    });

    if has_committed_lockfile {
        return None;
    }

    let manifest_rel = manifest_path
        .strip_prefix(component_root)
        .map(|rel| rel.to_string_lossy().to_string())
        .unwrap_or_else(|_| manifest_path.to_string_lossy().to_string());

    Some(UnlockedManifest {
        manifest_rel,
        pinned,
        expected_lockfiles: spec.lockfiles.iter().map(|l| l.to_string()).collect(),
    })
}

/// Extract dependency specs that resolve from a mutable git ref. Parses the
/// manifest's `dependencies`, `devDependencies`, and `optionalDependencies`
/// maps and returns the `name@spec` pairs whose value points at a git source.
fn git_pinned_dependencies(manifest_contents: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(manifest_contents) else {
        return Vec::new();
    };

    let sections = ["dependencies", "devDependencies", "optionalDependencies"];

    let mut pinned = Vec::new();
    for section in sections {
        let Some(map) = value.get(section).and_then(serde_json::Value::as_object) else {
            continue;
        };
        for (name, spec) in map {
            let Some(spec) = spec.as_str() else { continue };
            if is_git_pinned_spec(spec) {
                pinned.push(format!("{name}@{spec}"));
            }
        }
    }

    pinned.sort();
    pinned.dedup();
    pinned
}

/// Detect dependency specs that resolve from a git source rather than a content
/// -addressed registry tarball. These are the specs that re-resolve (and can go
/// stale) without a committed lockfile.
fn is_git_pinned_spec(spec: &str) -> bool {
    let spec = spec.trim();

    // Explicit git protocols / hosting shorthands understood by npm-family
    // package managers.
    const GIT_PREFIXES: &[&str] = &[
        "git+",
        "git://",
        "github:",
        "gitlab:",
        "bitbucket:",
        "gist:",
    ];
    if GIT_PREFIXES.iter().any(|prefix| spec.starts_with(prefix)) {
        return true;
    }

    // `user/repo` or `user/repo#ref` shorthand resolves to GitHub. Exclude
    // registry ranges and file/link/workspace specs, which never contain a
    // bare `owner/repo` slug.
    if spec.contains("://") || spec.starts_with("file:") || spec.starts_with("link:") {
        return false;
    }
    if spec.starts_with("npm:")
        || spec.starts_with("workspace:")
        || spec.starts_with('^')
        || spec.starts_with('~')
        || spec.starts_with('>')
        || spec.starts_with('<')
        || spec.starts_with('=')
        || spec.starts_with('*')
    {
        return false;
    }

    // `owner/repo` shorthand: exactly one slash, both halves non-empty, and the
    // value is not a semver-looking string.
    let slug = spec.split('#').next().unwrap_or(spec);
    let parts: Vec<&str> = slug.split('/').collect();
    parts.len() == 2
        && !parts[0].is_empty()
        && !parts[1].is_empty()
        && !parts[0].chars().next().is_some_and(|c| c.is_ascii_digit())
}

fn missing_lockfile_error(offenders: &[UnlockedManifest]) -> Error {
    let mut lines = vec![
        "Release blocked: git-pinned dependencies without a committed lockfile.".to_string(),
        String::new(),
        "The isolated release/deploy build only sees committed files. A manifest \
         that pins a git ref (e.g. github:org/pkg#tag) with no committed lockfile \
         re-resolves that ref every build and can silently pull a stale cached \
         commit — shipping a different (possibly broken) artifact than you built \
         locally."
            .to_string(),
        String::new(),
    ];

    for offender in offenders {
        lines.push(format!("  {}", offender.manifest_rel));
        for dep in &offender.pinned {
            lines.push(format!("    pinned: {dep}"));
        }
        lines.push(format!(
            "    missing committed lockfile (one of: {})",
            offender.expected_lockfiles.join(", ")
        ));
    }

    let hints = vec![
        "Generate and commit the lockfile (e.g. `npm install` then commit \
         package-lock.json) so the isolated build resolves the exact same tree."
            .to_string(),
        "Ensure the lockfile is not gitignored — `git check-ignore <lockfile>` \
         should report nothing."
            .to_string(),
    ];

    Error::validation_invalid_argument(
        "release.preflight.lockfile",
        lines.join("\n"),
        None,
        Some(hints),
    )
}

fn local_file_dependency_error(offenders: &[LocalFileDependency]) -> Error {
    let mut lines = vec![
        "Release blocked: package.json file: dependencies must be reproducible from the component checkout.".to_string(),
        String::new(),
        "Release packaging runs from an isolated component copy. Local file dependencies that point outside the component checkout are non-reproducible, and missing file dependencies fail later at install/build time.".to_string(),
        String::new(),
    ];

    for offender in offenders {
        let problem = match offender.problem {
            LocalFileDependencyProblem::Missing => "missing target",
            LocalFileDependencyProblem::OutsideCheckout => "outside component checkout",
        };
        lines.push(format!(
            "  {}: {}@{} -> {} ({})",
            offender.manifest_rel, offender.package, offender.spec, offender.resolved_path, problem
        ));
    }

    let hints = vec![
        "Use a published package version for releaseable dependencies.".to_string(),
        "If this is an intentional workspace dependency, declare it in extensions.<extension>.settings.local_workspace_dependencies as {\"name\", \"path\"} with the same package name and a path (relative to the component root) that resolves to the same target.".to_string(),
    ];

    // Surface the remediation guidance in the message body too (not just hints)
    // so callers that only inspect the error message still see how to resolve a
    // checkout-external file: dependency.
    lines.push(String::new());
    for hint in &hints {
        lines.push(format!("  - {hint}"));
    }

    Error::validation_invalid_argument(
        "release.preflight.local_file_dependencies",
        lines.join("\n"),
        None,
        Some(hints),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    use homeboy_core::test_support::run_git_command as run_git;

    fn init_repo(dir: &Path) {
        run_git(dir, &["init", "--quiet"]);
        run_git(dir, &["config", "user.email", "test@example.com"]);
        run_git(dir, &["config", "user.name", "Test"]);
    }

    fn write(dir: &Path, rel: &str, contents: &str) {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, contents).expect("write file");
    }

    const GIT_PINNED_MANIFEST: &str = r#"{
        "name": "theme",
        "dependencies": {
            "@org/tokens": "github:org/tokens#v0.8.1",
            "lodash": "^4.17.0"
        }
    }"#;

    #[test]
    fn classifies_git_pinned_specs_against_registry_and_local_specs() {
        for spec in [
            "github:org/tokens#v0.8.1",
            "git+https://github.com/org/pkg.git",
            "git://github.com/org/pkg.git",
            "gitlab:org/pkg",
            "org/tokens#v0.8.1",
            "org/tokens",
        ] {
            assert!(is_git_pinned_spec(spec), "{spec} is git-pinned");
        }
        for spec in [
            "^4.17.0",
            "~1.2.3",
            "1.2.3",
            "*",
            ">=2.0.0",
            "npm:@scope/pkg@1.0.0",
            "file:../local",
            "link:../local",
            "workspace:*",
            "https://example.com/pkg.tgz",
        ] {
            assert!(!is_git_pinned_spec(spec), "{spec} is not git-pinned");
        }
    }

    #[test]
    fn parses_pinned_deps_from_all_sections() {
        let manifest = r#"{
            "dependencies": { "a": "github:org/a#v1" },
            "devDependencies": { "b": "org/b#v2", "c": "^1.0.0" },
            "optionalDependencies": { "d": "git+https://x/d.git" }
        }"#;
        let pinned = git_pinned_dependencies(manifest);
        assert_eq!(
            pinned,
            vec![
                "a@github:org/a#v1".to_string(),
                "b@org/b#v2".to_string(),
                "d@git+https://x/d.git".to_string(),
            ]
        );
    }

    #[test]
    fn committed_lockfile_guard_requires_tracked_lockfile_for_git_pinned_deps() {
        // (manifest, extra files written, files committed, expected to pass)
        let cases: [(&str, &[(&str, &str)], &[&str], bool); 4] = [
            (GIT_PINNED_MANIFEST, &[], &["package.json"], false),
            (
                GIT_PINNED_MANIFEST,
                &[
                    ("package-lock.json", "{}"),
                    (".gitignore", "package-lock.json\n"),
                ],
                &["package.json", ".gitignore"],
                false,
            ),
            (
                GIT_PINNED_MANIFEST,
                &[("package-lock.json", "{}")],
                &["package.json", "package-lock.json"],
                true,
            ),
            (
                r#"{ "dependencies": { "lodash": "^4.17.0" } }"#,
                &[],
                &["package.json"],
                true,
            ),
        ];
        for (index, (manifest, extra, committed, passes)) in cases.into_iter().enumerate() {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path();
            init_repo(root);
            write(root, "package.json", manifest);
            for (rel, contents) in extra {
                write(root, rel, contents);
            }
            let mut add = vec!["add"];
            add.extend_from_slice(committed);
            run_git(root, &add);
            run_git(root, &["commit", "--quiet", "-m", "init"]);

            match guard_committed_lockfiles(root) {
                Ok(()) => assert!(passes, "case {index} should block release"),
                Err(err) => {
                    assert!(!passes, "case {index} should pass: {}", err.message);
                    assert!(err.message.contains("git-pinned dependencies"));
                    assert!(err.message.contains("package.json"));
                    assert!(err.message.contains("github:org/tokens#v0.8.1"));
                }
            }
        }
    }

    #[test]
    fn local_file_dependency_guard_blocks_missing_and_checkout_external_targets() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("component");
        std::fs::create_dir_all(root.join("packages/ui")).expect("local package dir");
        std::fs::create_dir_all(temp.path().join("agenttic/packages/agenttic-ui"))
            .expect("sibling dir");

        write(
            &root,
            "package.json",
            r#"{ "dependencies": { "@org/ui": "file:./packages/ui" } }"#,
        );
        guard_local_file_dependencies(&root, &[]).expect("in-checkout file dep is reproducible");

        write(
            &root,
            "package.json",
            r#"{ "dependencies": { "@org/ui": "file:../missing-ui" } }"#,
        );
        let err =
            guard_local_file_dependencies(&root, &[]).expect_err("missing file dep blocks release");
        assert!(err.message.contains("@org/ui@file:../missing-ui"));
        assert!(err.message.contains("missing target"));

        write(
            &root,
            "package.json",
            r#"{ "dependencies": { "@automattic/agenttic-ui": "file:../agenttic/packages/agenttic-ui" } }"#,
        );
        let err = guard_local_file_dependencies(&root, &[])
            .expect_err("checkout-external file dep blocks release");
        assert!(err
            .message
            .contains("@automattic/agenttic-ui@file:../agenttic/packages/agenttic-ui"));
        assert!(err.message.contains("outside component checkout"));
        assert!(err.message.contains("published package version"));
    }

    fn component_declaring(root: &Path, entries: serde_json::Value) -> Component {
        use homeboy_core::component::ScopedExtensionConfig;
        Component {
            id: "events".to_string(),
            local_path: root.to_string_lossy().to_string(),
            extensions: Some(std::collections::HashMap::from([(
                "wordpress".to_string(),
                ScopedExtensionConfig {
                    version: None,
                    settings: std::collections::HashMap::from([(
                        LOCAL_WORKSPACE_DEPENDENCIES_SETTING.to_string(),
                        entries,
                    )]),
                },
            )])),
            ..Component::default()
        }
    }

    fn guard_declared(root: &Path, entries: serde_json::Value) -> Result<()> {
        let declared = declared_local_workspace_dependencies(&component_declaring(root, entries));
        guard_local_file_dependencies(root, &declared)
    }

    /// Monorepo shape from homeboy#19582: `plugins/events` depends on
    /// `file:../../packages/{tokens,components}` outside the component checkout.
    fn monorepo_component(temp: &Path) -> PathBuf {
        let root = temp.join("plugins/events");
        std::fs::create_dir_all(&root).expect("component dir");
        std::fs::create_dir_all(temp.join("packages/tokens")).expect("tokens dir");
        std::fs::create_dir_all(temp.join("packages/components")).expect("components dir");
        write(
            &root,
            "package.json",
            r#"{ "dependencies": {
                "@extrachill/tokens": "file:../../packages/tokens",
                "@extrachill/components": "file:../../packages/components"
            } }"#,
        );
        root
    }

    #[test]
    fn local_file_dependency_guard_allows_declared_local_workspace_dependencies() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = monorepo_component(temp.path());

        guard_declared(
            &root,
            serde_json::json!([
                { "name": "@extrachill/tokens", "path": "../../packages/tokens" },
                { "name": "@extrachill/components", "path": "../../packages/components/" }
            ]),
        )
        .expect("declared name + matching path is resolved by release packaging");

        // `path` + `package_dir` resolves to the same packed target.
        guard_declared(
            &root,
            serde_json::json!([
                { "name": "@extrachill/tokens", "path": "../..", "package_dir": "packages/tokens" },
                { "name": "@extrachill/components", "path": "../../packages/components" }
            ]),
        )
        .expect("path joined with package_dir matches the file: target");
    }

    #[test]
    fn local_file_dependency_guard_blocks_undeclared_local_workspace_dependencies() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = monorepo_component(temp.path());

        let err = guard_declared(
            &root,
            serde_json::json!([
                { "name": "@extrachill/tokens", "path": "../../packages/tokens" }
            ]),
        )
        .expect_err("undeclared checkout-external file dep blocks release");
        assert!(err
            .message
            .contains("@extrachill/components@file:../../packages/components"));
        assert!(err.message.contains("outside component checkout"));
        assert!(!err.message.contains("@extrachill/tokens@"));
        assert!(err.message.contains("local_workspace_dependencies"));
    }

    #[test]
    fn local_file_dependency_guard_blocks_declared_name_with_mismatched_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = monorepo_component(temp.path());

        let err = guard_declared(
            &root,
            serde_json::json!([
                { "name": "@extrachill/tokens", "path": "../../packages/components" },
                { "name": "@extrachill/components", "path": "../../packages/components" }
            ]),
        )
        .expect_err("declared name with a different target blocks release");
        assert!(err
            .message
            .contains("@extrachill/tokens@file:../../packages/tokens"));
        assert!(err.message.contains("outside component checkout"));
        assert!(!err.message.contains("@extrachill/components@"));
    }

    #[test]
    fn local_file_dependency_guard_blocks_declared_missing_target() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = monorepo_component(temp.path());
        std::fs::remove_dir_all(temp.path().join("packages/tokens")).expect("remove tokens");

        let err = guard_declared(
            &root,
            serde_json::json!([
                { "name": "@extrachill/tokens", "path": "../../packages/tokens" },
                { "name": "@extrachill/components", "path": "../../packages/components" }
            ]),
        )
        .expect_err("declared but missing target still blocks release");
        assert!(err
            .message
            .contains("@extrachill/tokens@file:../../packages/tokens"));
        assert!(err.message.contains("missing target"));
    }

    #[test]
    fn skips_node_modules_and_non_git_trees() {
        // Non-git tree: guard is a no-op.
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        write(root, "package.json", GIT_PINNED_MANIFEST);
        guard_committed_lockfiles(root).expect("non-git tree is skipped");

        // node_modules manifests are not inspected.
        let temp2 = tempfile::tempdir().expect("tempdir");
        let root2 = temp2.path();
        init_repo(root2);
        write(root2, "node_modules/dep/package.json", GIT_PINNED_MANIFEST);
        write(root2, "package.json", r#"{ "name": "root" }"#);
        run_git(root2, &["add", "."]);
        run_git(root2, &["commit", "--quiet", "-m", "init"]);
        guard_committed_lockfiles(root2).expect("node_modules is skipped");
    }
}
