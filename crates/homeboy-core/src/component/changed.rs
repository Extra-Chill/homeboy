//! Registry-independent changed-component detection for a checked-out monorepo.
use super::scope::ScopeCommand;
use crate::{Error, Result};
use serde::Serialize;
use std::{collections::BTreeSet, path::Path};

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ChangeReason {
    Changed,
    Dependent,
    Shared,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ChangedComponent {
    pub component: String,
    pub path: String,
    pub reason: ChangeReason,
}

#[derive(Debug, Serialize)]
pub struct ChangedComponents {
    pub include: Vec<ChangedComponent>,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::validation_invalid_argument("changed", message.into(), None, None)
}

fn paths(bytes: &[u8]) -> Result<Vec<String>> {
    bytes
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8(p.to_vec()).map_err(|_| invalid("Non-UTF-8 repository path")))
        .collect()
}

fn matches(pattern: &str, path: &str) -> bool {
    let pattern = pattern.trim_start_matches("./").trim_end_matches('/');
    path == pattern
        || path.starts_with(&format!("{pattern}/"))
        || glob_match::glob_match(pattern, path)
}

/// Discover manifests in the checkout (tracked or unignored), then compare two
/// commits. Checkout `head` first: component topology/config comes from disk.
/// Shared patterns are repository-relative globs and override component scopes.
/// Direct-only selection skips dependency expansion. Reasons take precedence in
/// this order: shared, changed, dependent.
pub fn changed(
    repo: &Path,
    base: &str,
    head: &str,
    shared: &[String],
    direct_only: bool,
) -> Result<ChangedComponents> {
    let root = crate::git::run_git_bytes_with_env(
        repo,
        &["rev-parse", "--show-toplevel"],
        "inspect component changes",
        &[],
    )
    .map_err(|error| invalid(error.to_string()))?;
    let root = std::path::PathBuf::from(
        String::from_utf8(root)
            .map_err(|_| invalid("Non-UTF-8 repository root"))?
            .trim(),
    );
    // Resolve refs before passing them to diff so option-like input cannot be
    // interpreted as flags. Invalid/missing revisions are errors, never empty sets.
    let resolve = |reference: &str| -> Result<String> {
        let bytes = crate::git::run_git_bytes_with_env(
            &root,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ],
            "inspect component changes",
            &[],
        )
        .map_err(|error| invalid(error.to_string()))?;
        Ok(String::from_utf8_lossy(&bytes).trim().to_string())
    };
    let base = resolve(base)?;
    let head = resolve(head)?;
    let topology = RepositoryComponents::discover(&root)?;
    let mut components: Vec<_> = topology
        .components
        .iter()
        .map(|(entry, _)| entry.clone())
        .collect();
    let excludes: Vec<_> = topology
        .components
        .iter()
        .map(|(_, component)| {
            let mut excludes =
                super::resolve_component_scope(component, ScopeCommand::Release).exclude;
            excludes
                .extend(super::resolve_component_scope(component, ScopeCommand::Deploy).exclude);
            excludes
        })
        .collect();
    let dependencies = topology
        .components
        .iter()
        .map(|(entry, _)| crate::hygiene::validation_dependency_ids(&root.join(&entry.path)))
        .collect::<Result<Vec<_>>>()?;
    let changed_paths = paths(
        &crate::git::run_git_bytes_with_env(
            &root,
            &[
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                &base,
                &head,
                "--",
            ],
            "inspect component changes",
            &[],
        )
        .map_err(|error| invalid(error.to_string()))?,
    )?;
    let mut selected = BTreeSet::new();
    for path in changed_paths {
        if shared.iter().any(|p| matches(p, &path)) {
            for component in &mut components {
                component.reason = ChangeReason::Shared;
            }
            selected.extend(0..components.len());
            break;
        }
        // Ownership precedes exclusions, so an excluded nested path does not
        // fall through to the root component.
        if let Some((index, relative)) = topology.owner(&path) {
            if !excludes[index].iter().any(|p| matches(p, relative)) {
                selected.insert(index);
            }
        }
    }
    if !direct_only {
        loop {
            let added: Vec<_> = topology
                .components
                .iter()
                .enumerate()
                .filter(|(index, (entry, _))| {
                    !selected.contains(index)
                        && topology
                            .resolve_dependencies(&root.join(&entry.path), &dependencies[*index])
                            .any(|target| selected.contains(&target))
                })
                .map(|(index, _)| index)
                .collect();
            if added.is_empty() {
                break;
            }
            for &index in &added {
                components[index].reason = ChangeReason::Dependent;
            }
            selected.extend(added);
        }
    }
    Ok(ChangedComponents {
        include: selected
            .into_iter()
            .map(|i| components[i].clone())
            .collect(),
    })
}

struct RepositoryComponents<'a> {
    root: &'a Path,
    components: Vec<(ChangedComponent, super::Component)>,
}

impl<'a> RepositoryComponents<'a> {
    fn discover(root: &'a Path) -> Result<Self> {
        let files = paths(
            &crate::git::run_git_bytes_with_env(
                root,
                &[
                    "ls-files",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                    "-z",
                ],
                "inspect component changes",
                &[],
            )
            .map_err(|error| invalid(error.to_string()))?,
        )?;
        let mut components = Vec::new();
        let mut ids = BTreeSet::new();
        let mut manifests = BTreeSet::new();
        for file in files {
            let path = Path::new(&file);
            if path.file_name().and_then(|s| s.to_str()) != Some("homeboy.json")
                || !root.join(path).is_file()
            {
                continue;
            }
            manifests.insert(path.parent().unwrap_or(Path::new("")).to_path_buf());
        }
        for dir in manifests {
            let source = root.join(&dir);
            let bytes =
                std::fs::read(source.join("homeboy.json")).map_err(|e| invalid(e.to_string()))?;
            let component = super::portable::component_from_portable_bytes(&bytes, &source)?;
            if !ids.insert(component.id.clone()) {
                return Err(invalid(format!("Duplicate component id: {}", component.id)));
            }
            components.push((
                ChangedComponent {
                    component: component.id.clone(),
                    reason: ChangeReason::Changed,
                    path: if dir.as_os_str().is_empty() {
                        ".".into()
                    } else {
                        dir.to_string_lossy().replace('\\', "/")
                    },
                },
                component,
            ));
        }
        components.sort_by(|a, b| a.0.component.cmp(&b.0.component));
        Ok(Self { root, components })
    }

    fn owner<'p>(&self, path: &'p str) -> Option<(usize, &'p str)> {
        self.components
            .iter()
            .enumerate()
            .filter_map(|(index, (entry, _))| {
                let relative = if entry.path == "." {
                    path
                } else {
                    path.strip_prefix(&entry.path)?.strip_prefix('/')?
                };
                Some((index, relative))
            })
            .min_by_key(|(_, relative)| relative.len())
    }

    fn resolve_dependencies<'s>(
        &'s self,
        source: &Path,
        dependencies: &'s [String],
    ) -> impl Iterator<Item = usize> + 's {
        // Paths are relative to the declaring component and can only match
        // discovered roots, never registry entries or external checkouts.
        let paths: BTreeSet<_> = dependencies
            .iter()
            .filter_map(|dep| source.join(dep).canonicalize().ok())
            .collect();
        let ids: BTreeSet<_> = dependencies.iter().collect();
        self.components
            .iter()
            .enumerate()
            .filter_map(move |(index, (entry, _))| {
                (ids.contains(&entry.component)
                    || (!paths.is_empty()
                        && self
                            .root
                            .join(&entry.path)
                            .canonicalize()
                            .is_ok_and(|path| paths.contains(&path))))
                .then_some(index)
            })
    }
}

pub(crate) struct ValidationDependencyChange<'a> {
    pub id: String,
    pub path: &'a str,
    pub relative: &'a str,
}

/// Match repository-relative changed paths to the component's direct or
/// transitive in-repository validation dependencies. Unlike release/deploy
/// selection, this applies no scope exclusions.
pub(crate) fn changed_validation_dependencies<'p>(
    root: &Path,
    source: &Path,
    paths: impl IntoIterator<Item = &'p str>,
) -> Result<Vec<ValidationDependencyChange<'p>>> {
    let declarations = crate::hygiene::validation_dependency_ids(source)?;
    if declarations.is_empty() {
        return Ok(Vec::new());
    }
    let topology = RepositoryComponents::discover(root)?;
    let mut pending: Vec<_> = topology
        .resolve_dependencies(source, &declarations)
        .collect();
    let source = source.canonicalize().map_err(|e| invalid(e.to_string()))?;
    let mut dependencies = BTreeSet::new();
    while let Some(index) = pending.pop() {
        let path = root.join(&topology.components[index].0.path);
        if path.canonicalize().ok().as_deref() != Some(source.as_path())
            && dependencies.insert(index)
        {
            let declarations = crate::hygiene::validation_dependency_ids(&path)?;
            pending.extend(topology.resolve_dependencies(&path, &declarations));
        }
    }
    Ok(paths
        .into_iter()
        .filter_map(|path| {
            let (index, relative) = topology.owner(path)?;
            dependencies
                .contains(&index)
                .then(|| ValidationDependencyChange {
                    id: topology.components[index].0.component.clone(),
                    path,
                    relative,
                })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn commit(root: &Path) -> String {
        homeboy_test_support::git::output(root, &["add", "."]);
        homeboy_test_support::git::output(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "test",
            ],
        );
        homeboy_test_support::git::head(root)
    }

    #[test]
    fn changed_short_nested_root_and_unclaimed_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        homeboy_test_support::git::output(root, &["init", "-q"]);
        fs::write(root.join("homeboy.json"), r#"{"id":"root"}"#).unwrap();
        fs::create_dir(root.join("a")).unwrap();
        fs::write(root.join("a/homeboy.json"), r#"{"id":"child"}"#).unwrap();
        let base = commit(root);
        fs::write(root.join("a/file"), "child").unwrap();
        let head = commit(root);
        assert_eq!(
            changed(root, &base, &head, &[], false).unwrap().include,
            vec![ChangedComponent {
                component: "child".into(),
                path: "a".into(),
                reason: ChangeReason::Changed,
            }]
        );
        fs::remove_file(root.join("homeboy.json")).unwrap();
        let base = commit(root);
        fs::write(root.join("unclaimed"), "no owner").unwrap();
        let head = commit(root);
        assert!(changed(root, &base, &head, &[], false)
            .unwrap()
            .include
            .is_empty());
        assert_eq!(
            changed(root, &base, &head, &["unclaimed".into()], false)
                .unwrap()
                .include
                .len(),
            1
        );
    }

    #[test]
    fn changed_monorepo_ownership_dependencies_shared_and_matrix() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        homeboy_test_support::git::output(root, &["init", "-q"]);
        for (dir, config) in [
            (
                ".",
                serde_json::json!({"id":"network", "scopes":{"release":{"exclude":["docs/**"]}}}),
            ),
            (
                "plugins/a",
                serde_json::json!({"id":"a", "scopes":{"release":{"exclude":["ignored/**"]}}}),
            ),
            ("plugins/a/nested", serde_json::json!({"id":"nested"})),
            (
                "themes/theme",
                serde_json::json!({"id":"theme", "validation_dependencies":["a"]}),
            ),
            (
                "packages/ui",
                serde_json::json!({"id":"ui", "validation_dependencies":["../../themes/theme", "external"]}),
            ),
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("homeboy.json"), config.to_string()).unwrap();
        }
        let mut base = commit(root);
        for (file, expected) in [
            ("plugins/a/nested/code.php", vec!["nested"]),
            ("plugins/a/code.php", vec!["a", "theme", "ui"]),
            ("plugins/a/ignored/test.txt", vec![]),
            ("docs/readme.md", vec![]),
            ("network.php", vec!["network"]),
        ] {
            fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            fs::write(root.join(file), "change").unwrap();
            let head = commit(root);
            let output = changed(root, &base, &head, &[], false).unwrap();
            assert_eq!(
                output
                    .include
                    .iter()
                    .map(|c| c.component.as_str())
                    .collect::<Vec<_>>(),
                expected,
                "{file}"
            );
            if file == "plugins/a/code.php" {
                // Default selection includes transitive same-repo dependents,
                // while deploy selection only includes the direct owner.
                assert_eq!(
                    serde_json::to_value(&output.include).unwrap(),
                    serde_json::json!([
                        {"component":"a","path":"plugins/a","reason":"changed"},
                        {"component":"theme","path":"themes/theme","reason":"dependent"},
                        {"component":"ui","path":"packages/ui","reason":"dependent"}
                    ])
                );
                let direct = changed(root, &base, &head, &[], true).unwrap();
                assert_eq!(direct.include, output.include[..1]);
            }
            base = head;
        }
        fs::create_dir_all(root.join(".github/workflows")).unwrap();
        fs::write(root.join(".github/workflows/deploy.yml"), "shared").unwrap();
        let head = commit(root);
        let output = changed(root, &base, &head, &[".github/**".into()], false).unwrap();
        let direct = changed(root, &base, &head, &[".github/**".into()], true).unwrap();
        assert_eq!(direct.include, output.include);
        assert_eq!(
            serde_json::to_value(output).unwrap(),
            serde_json::json!({"include":[
                {"component":"a","path":"plugins/a","reason":"shared"},
                {"component":"nested","path":"plugins/a/nested","reason":"shared"},
                {"component":"network","path":".","reason":"shared"},
                {"component":"theme","path":"themes/theme","reason":"shared"},
                {"component":"ui","path":"packages/ui","reason":"shared"}
            ]})
        );
        // Renames must select both the old and new owner; deletions retain
        // ownership even though the changed file no longer exists.
        fs::rename(
            root.join("plugins/a/nested/code.php"),
            root.join("network-moved.php"),
        )
        .unwrap();
        let renamed = commit(root);
        let output = changed(root, &head, &renamed, &[], false).unwrap();
        assert_eq!(
            output
                .include
                .iter()
                .map(|c| c.component.as_str())
                .collect::<Vec<_>>(),
            vec!["nested", "network"]
        );
        fs::remove_file(root.join("network-moved.php")).unwrap();
        let deleted = commit(root);
        assert_eq!(
            changed(root, &renamed, &deleted, &[], false)
                .unwrap()
                .include[0]
                .component,
            "network"
        );
        assert!(changed(root, "missing-ref", &head, &[], false).is_err());
        assert!(changed(root, &head, &head, &[], false)
            .unwrap()
            .include
            .is_empty());
    }
}
