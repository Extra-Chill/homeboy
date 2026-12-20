//! Infer the test gate for a component that is alone in its checkout (#19945).
//!
//! [`super::run::apply_component_test_gate_for_siblings`] owns registration;
//! this module only answers which `review test` commands apply. Cook never
//! parses CI workflows itself: a linked-extension gate runs `review test`,
//! which owns workflow-derived tests (#20136), and a package-marker gate names
//! its extension so `review test` runs that extension natively.

use super::{run::*, run_repository::cook_workspace_path};
use homeboy::core::component::Component;
use homeboy_core::{extension, git};
use homeboy_extension_contract::ExtensionCapability;
use std::collections::BTreeSet;

/// Whether Cook will infer a test gate for this request, so admission accepts
/// a finalizing Cook without a caller gate. Asks the same owner that later
/// registers the gate.
pub(super) fn cook_infers_test_gate(args: &AgentTaskCookArgs) -> bool {
    if !requests_inferred_test_gate(args) {
        return false;
    }
    let Ok(Some(repository)) = resolve_cook_repository(&mut args.clone()) else {
        return false;
    };
    let Ok(registered) = homeboy::core::component::inventory::registered_base() else {
        return false;
    };
    let siblings = lint_components_in_checkout(&repository.component, registered);
    let [component] = siblings.as_slice() else {
        return false;
    };
    !single_component_test_gates(args, component).is_empty()
}

/// Caller gates and component `default_verify_gates` own verification; a
/// read-only Cook needs none.
fn requests_inferred_test_gate(args: &AgentTaskCookArgs) -> bool {
    !args.gates.has_deterministic_gate() && !args.gates.no_component_test_gate && !args.no_finalize
}

/// The `review test` gates Cook infers for a single-component checkout: the
/// component's linked test extension, or else one gate per changed package
/// that matches exactly one test-capable extension's `test_package_markers`.
pub(super) fn single_component_test_gates(
    args: &AgentTaskCookArgs,
    component: &Component,
) -> Vec<String> {
    if !requests_inferred_test_gate(args) || !component.default_verify_gates.is_empty() {
        return Vec::new();
    }
    let Ok(component_path) = component_gate_cwd(component) else {
        return Vec::new();
    };
    if let Ok(Some(_)) = extension::resolve::resolve_execution_context_if_available(
        component,
        ExtensionCapability::Test,
    ) {
        return vec![component_test_gate(&component.id, &component_path)];
    }
    package_marker_gates(args, component, &component_path)
}

fn package_marker_gates(
    args: &AgentTaskCookArgs,
    component: &Component,
    component_path: &str,
) -> Vec<String> {
    let supplied = supplied_checkout(args);
    let Some(root) = supplied
        .as_deref()
        .or_else(|| Some(Path::new(&component.local_path)))
        .and_then(git::repo_root)
    else {
        return Vec::new();
    };
    let Ok(manifests) = extension::catalog::load_all_extensions() else {
        return Vec::new();
    };
    let detectors: Vec<_> = manifests
        .iter()
        .filter_map(|manifest| {
            let markers = &manifest.provides.as_ref()?.test_package_markers;
            (!markers.is_empty()).then_some((manifest.id.as_str(), markers.as_slice()))
        })
        .collect();
    if detectors.is_empty() {
        return Vec::new();
    }
    let detect = |package: &Path| {
        let mut matches = detectors.iter().filter(|(_, markers)| {
            markers
                .iter()
                .any(|marker| homeboy_core::context::discovery_marker_matches(package, marker))
        });
        let (id, _) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        // Test resolution, not merely a matching marker, authorizes a gate.
        let mut target = component.clone();
        target
            .extensions
            .get_or_insert_with(Default::default)
            .entry((*id).to_string())
            .or_default();
        extension::resolve::resolve_execution_context_for_extension(
            &target,
            ExtensionCapability::Test,
            id,
        )
        .ok()
        .map(|_| *id)
    };
    let gate = |path: &Path, id: &str| {
        let path = path.to_str().filter(|path| !path.is_empty()).unwrap_or(".");
        format!(
            "{} --extension {}",
            component_test_gate(&component.id, path),
            quote_args(&[id.to_string()])
        )
    };
    let changed = pull_request_paths(args, component)
        .or_else(|| checkout_paths(args, &root, supplied.is_some()));
    if let Some(paths) = changed.filter(|paths| !paths.is_empty()) {
        let mut packages = BTreeSet::new();
        for path in paths {
            let path = Path::new(&path);
            if !path
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
            {
                return Vec::new();
            }
            // Every changed path must belong to a detected package; otherwise
            // a package-scoped gate would leave part of the change untested.
            let Some((package, id)) = root
                .join(path)
                .ancestors()
                .skip(1)
                .take_while(|dir| dir.starts_with(&root))
                .filter(|dir| dir.canonicalize().is_ok_and(|real| real == *dir))
                .find_map(|dir| detect(dir).map(|id| (dir.to_path_buf(), id)))
            else {
                return Vec::new();
            };
            packages.insert((package, id));
        }
        return packages
            .into_iter()
            .map(|(package, id)| {
                gate(
                    package
                        .strip_prefix(&root)
                        .expect("package is inside checkout"),
                    id,
                )
            })
            .collect();
    }
    let component_root = root.join(component_path);
    if component_root
        .canonicalize()
        .is_ok_and(|real| real.starts_with(&root))
    {
        if let Some(id) = detect(&component_root) {
            return vec![gate(Path::new(component_path), id)];
        }
    }
    Vec::new()
}

fn supplied_checkout(args: &AgentTaskCookArgs) -> Option<PathBuf> {
    [
        args.dispatch.workspace.as_deref(),
        args.dispatch.cwd.as_deref(),
        args.to_worktree.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find_map(|path| cook_workspace_path(path).ok().flatten())
}

fn checkout_paths(args: &AgentTaskCookArgs, root: &Path, supplied: bool) -> Option<Vec<String>> {
    if !supplied && args.head.is_none() {
        return None;
    }
    let base = args
        .base
        .clone()
        .or_else(|| git::default_remote_branch(root));
    let base = base.as_deref().unwrap_or("HEAD");
    let qualified_base = format!("{}/{base}", git::resolve_default_remote(root));
    let head = if supplied {
        "HEAD"
    } else {
        args.head.as_deref()?
    };
    // Read local refs only; preview must not fetch or deepen history to guess a gate.
    let output = [qualified_base.as_str(), base]
        .into_iter()
        .find_map(|base| {
            let range = format!("{base}...{head}");
            git::output_optional_bytes(
                root,
                &[
                    "diff",
                    "--name-only",
                    "-z",
                    "--no-renames",
                    "--end-of-options",
                    &range,
                    "--",
                ],
            )
        })?;
    let mut paths = nul_paths(&output)?;
    if supplied {
        for query in [
            &["diff", "--name-only", "-z", "--no-renames", "HEAD", "--"][..],
            &["ls-files", "--others", "--exclude-standard", "-z"][..],
        ] {
            paths.extend(nul_paths(&git::output_optional_bytes(root, query)?)?);
        }
    }
    Some(paths)
}

fn nul_paths(bytes: &[u8]) -> Option<Vec<String>> {
    Some(
        std::str::from_utf8(bytes)
            .ok()?
            .split_terminator('\0')
            .map(str::to_owned)
            .collect(),
    )
}

fn pull_request_paths(args: &AgentTaskCookArgs, component: &Component) -> Option<Vec<String>> {
    let url = normalize_cook_task_url(args.dispatch.task_url.as_deref()?);
    let (repository, kind, number) = {
        let mut parts = url.strip_prefix("https://github.com/")?.split('/');
        let owner = parts.next()?;
        let repo = parts.next()?;
        let kind = parts.next()?;
        let number = parts.next()?;
        if parts.next().is_some() || number.parse::<u64>().is_err() {
            return None;
        }
        (format!("{owner}/{repo}"), kind, number)
    };
    let remote = super::run_repository::cook_component_repository_remote(component)
        .and_then(|url| canonical_remote_identity(&url))?;
    if remote != format!("git://github.com/{}", repository.to_ascii_lowercase()) {
        return None;
    }
    let pr = match kind {
        "pull" => url,
        "issues" => {
            let (owner, repo) = repository.split_once('/')?;
            let prs = super::run_destination::issue_closing_pull_requests(
                owner,
                repo,
                number,
                &url,
                args.preview,
            )
            .ok()?;
            let [pr] = prs.as_slice() else { return None };
            pr.clone()
        }
        _ => return None,
    };
    let output = git::GhClient::for_host("github.com")
        .output(&["pr", "view", &pr, "--json", "files,changedFiles"])
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let response: Value = serde_json::from_slice(&output.stdout).ok()?;
    let files = response["files"].as_array()?;
    // Don't select a partial package set when GitHub truncates the file list.
    if response["changedFiles"].as_u64()? != files.len() as u64 {
        return None;
    }
    files
        .iter()
        .map(|file| file["path"].as_str().map(str::to_owned))
        .collect()
}
