use super::*;
use homeboy_core::deps::{DependencyDiscovery, DependencyInstallPlanStep, DownloadCacheLease};

pub(super) type LeasedGateSetup = (Vec<AgentTaskGateSetupEvidence>, Vec<DownloadCacheLease>);
use std::collections::HashMap;

/// Hydrate the checkout, admitted package, and any other dependency roots
/// named by the gates, without changing their execution directory.
pub(crate) fn hydrate_gate_dependencies(
    checkout: &Path,
    enabled: bool,
    workspace: &str,
    policy: &homeboy_core::deps::DependencyHydrationPolicy,
    environment: &AgentTaskGateEnvironmentPolicy,
    gate_commands: &[String],
) -> Result<LeasedGateSetup> {
    if !enabled {
        return Ok((Vec::new(), Vec::new()));
    }
    let (checkout, component_root) = gate_dependency_roots(checkout, environment)?;
    hydrate_dependency_roots(
        &checkout,
        &component_root,
        workspace,
        policy,
        environment.admitted_component_id.as_deref(),
        Some(gate_commands),
    )
}

fn gate_dependency_roots(
    checkout: &Path,
    environment: &AgentTaskGateEnvironmentPolicy,
) -> Result<(PathBuf, PathBuf)> {
    let checkout = checkout.canonicalize().map_err(|error| {
        Error::internal_io(error.to_string(), Some(checkout.display().to_string()))
    })?;
    let component_root = homeboy_core::resolve_contained_local_path(
        &checkout,
        environment.component_cwd.as_deref().unwrap_or(""),
        "component_cwd",
    )?;
    // A package might not exist on the immutable base. But an existing
    // symlink must not redirect dependency discovery outside the checkout.
    if component_root
        .canonicalize()
        .is_ok_and(|resolved| !resolved.starts_with(&checkout))
    {
        return Err(Error::invalid_argument(
            "component_cwd",
            "dependency setup component path escapes the gate checkout",
        ));
    }
    Ok((checkout, component_root))
}

/// Inspect dependency commands using the same candidate walk as execution,
/// without invoking provider scripts.
pub(crate) fn plan_gate_dependency_setup(
    checkout: &Path,
    environment: &AgentTaskGateEnvironmentPolicy,
    gate_commands: Option<&[String]>,
    lab: bool,
) -> Result<Vec<homeboy_core::deps::DependencySetupCommand>> {
    let (checkout, component_root) = gate_dependency_roots(checkout, environment)?;
    let mut steps = Vec::new();
    walk_gate_dependency_roots(
        (&checkout, &component_root),
        "dependency_setup_preview",
        &homeboy_core::deps::DependencyHydrationPolicy::default(),
        environment.admitted_component_id.as_deref(),
        gate_commands,
        &mut GateDependencySelections::default(),
        |component, root, _, _| {
            let mut commands = homeboy_core::deps::plan_declared_dependency_setup(
                component, root, &checkout, lab,
            )?;
            let planned = !commands.is_empty();
            steps.append(&mut commands);
            Ok((planned, false))
        },
    )?;
    Ok(steps)
}

/// Successful root resolutions for one pinned candidate and environment.
/// The caller owns that scope; command-specific root ordering and ancestor
/// suppression are still evaluated on every walk.
#[derive(Default)]
pub struct LabGateDependencyPlans {
    selections: GateDependencySelections,
    steps: HashMap<PathBuf, Vec<DependencyInstallPlanStep>>,
}

pub(super) fn gate_dependency_install_plan(
    checkout: &Path,
    environment: &AgentTaskGateEnvironmentPolicy,
    gate_commands: &[String],
    cache: &mut LabGateDependencyPlans,
) -> Result<Vec<DependencyInstallPlanStep>> {
    let (checkout, component_root) = gate_dependency_roots(checkout, environment)?;
    let mut plan = Vec::new();
    walk_gate_dependency_roots(
        (&checkout, &component_root),
        "lab_gate_workspace",
        &homeboy_core::deps::DependencyHydrationPolicy::default(),
        environment.admitted_component_id.as_deref(),
        Some(gate_commands),
        &mut cache.selections,
        |component, root, _, discovery| {
            let steps = match cache.steps.entry(root.to_path_buf()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(discovery.install_plan_at(&checkout, root, component)?)
                }
            };
            let hydrated = !steps.is_empty();
            plan.extend(steps.iter().cloned());
            Ok((hydrated, false))
        },
    )?;
    Ok(plan)
}

pub(crate) fn preflight_gate_dependency_tools(
    checkout: &Path,
    environment: &AgentTaskGateEnvironmentPolicy,
    gate_commands: &[String],
    component_id: Option<&str>,
) -> Result<Vec<homeboy_core::deps::MissingDependencyTool>> {
    let (checkout, component_root) = gate_dependency_roots(checkout, environment)?;
    let mut findings = Vec::new();
    walk_gate_dependency_roots(
        (&checkout, &component_root),
        "dependency_tool_preflight",
        &homeboy_core::deps::DependencyHydrationPolicy::default(),
        component_id,
        Some(gate_commands),
        &mut GateDependencySelections::default(),
        |component, root, relative, _| {
            let (mut tools, planned) =
                homeboy_core::deps::missing_dependency_tools(component, root, relative);
            findings.append(&mut tools);
            Ok((planned, false))
        },
    )?;
    Ok(findings)
}

pub(crate) fn hydrate_gate_dependency_roots_for_component(
    checkout: &Path,
    enabled: bool,
    workspace: &str,
    policy: &homeboy_core::deps::DependencyHydrationPolicy,
    component_id: Option<&str>,
    gate_commands: Option<&[String]>,
) -> Result<Vec<AgentTaskGateSetupEvidence>> {
    if !enabled {
        return Ok(Vec::new());
    }
    hydrate_dependency_roots(
        checkout,
        checkout,
        workspace,
        policy,
        component_id,
        gate_commands,
    )
    .map(|(evidence, _leases)| evidence)
}

fn hydrate_dependency_roots(
    checkout: &Path,
    component_root: &Path,
    workspace: &str,
    policy: &homeboy_core::deps::DependencyHydrationPolicy,
    component_id: Option<&str>,
    gate_commands: Option<&[String]>,
) -> Result<LeasedGateSetup> {
    // One timing report covers the whole walk; per-root outcomes stay in the
    // returned setup evidence (#18027).
    homeboy_engine_primitives::phase_timing::PhaseTimer::current()
        .time_with_outcome::<_, homeboy_core::Error>(
            "stage.dependency_hydration",
            || {
                let mut evidence = Vec::new();
                let mut leases = Vec::new();
                let mut roots = homeboy_core::deps::DependencyHydrationRoots::default();
                if let Some(outcome) = walk_gate_dependency_roots(
                    (checkout, component_root),
                    workspace,
                    policy,
                    component_id,
                    gate_commands,
                    &mut GateDependencySelections::default(),
                    |component, root, relative, _| {
                        let (mut outcomes, caches) =
                            homeboy_core::deps::hydrate_declared_dependencies_with_component(
                                component, root, workspace, relative, policy, &mut roots,
                            )?;
                        leases.extend(caches);
                        let failed = outcomes.iter().any(|outcome| {
                            outcome.status == homeboy_core::deps::DependencyHydrationStatus::Failed
                        });
                        let hydrated = !outcomes.is_empty();
                        evidence.append(&mut outcomes);
                        Ok((hydrated, failed))
                    },
                )? {
                    evidence.push(outcome);
                }
                evidence.sort_by(|left, right| {
                    left.package_root
                        .cmp(&right.package_root)
                        .then_with(|| left.provider_id.cmp(&right.provider_id))
                });
                Ok((evidence, leases))
            },
            |(outcomes, _)| {
                outcomes.iter().any(|outcome| {
                    outcome.status == homeboy_core::deps::DependencyHydrationStatus::Failed
                })
            },
        )
}

type GateDependencySelections = HashMap<PathBuf, (Vec<PathBuf>, bool)>;

fn walk_gate_dependency_roots(
    (checkout, component_root): (&Path, &Path),
    workspace: &str,
    policy: &homeboy_core::deps::DependencyHydrationPolicy,
    component_id: Option<&str>,
    gate_commands: Option<&[String]>,
    selections_by_root: &mut GateDependencySelections,
    mut visit: impl FnMut(
        &homeboy_core::component::Component,
        &Path,
        &str,
        &mut DependencyDiscovery,
    ) -> Result<(bool, bool)>,
) -> Result<Option<AgentTaskGateSetupEvidence>> {
    let component = match homeboy_core::deps::resolve_dependency_hydration_component(
        component_root,
        workspace,
        ".",
        policy,
        component_id,
    )? {
        homeboy_core::deps::DependencyHydrationComponent::Resolved(component) => component,
        homeboy_core::deps::DependencyHydrationComponent::Unavailable => return Ok(None),
        homeboy_core::deps::DependencyHydrationComponent::DeadlineExceeded(outcome) => {
            return Ok(Some(outcome));
        }
    };
    let expired = |relative: &str| {
        policy
            .deadline
            .filter(|deadline| Instant::now() >= *deadline)
            .map(|_| homeboy_core::deps::deadline_hydration_outcome(policy, workspace, relative))
    };
    let mut candidates = vec![checkout.to_path_buf()];
    let mut pending = vec![checkout.to_path_buf()];
    while let Some(directory) = pending.pop() {
        if let Some(outcome) = expired(".") {
            return Ok(Some(outcome));
        }
        let mut children = Vec::new();
        for entry in fs::read_dir(&directory).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("read candidate dependency roots".to_string()),
            )
        })? {
            let entry = entry.map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some("read candidate dependency root".to_string()),
                )
            })?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some("read candidate dependency root type".to_string()),
                )
            })?;
            // A linked directory can escape the detached candidate checkout. Setup
            // is allowed only in real directories beneath the checkout.
            if file_type.is_dir()
                && path.file_name().is_none_or(|name| name != ".git")
                && (component_root.starts_with(&path)
                    || gate_commands.is_none_or(|commands| {
                        let relative = checkout_relative_path(checkout, &path);
                        commands.iter().any(|command| command.contains(&relative))
                    }))
                && !homeboy_core::deps::is_nested_repository(&path)
            {
                children.push(path);
            }
        }
        // Prune ignored output before descending: generated manifests are not
        // dependency roots, and dependency trees can contain thousands of dirs.
        let ignored = git_ignored_children(checkout, &children);
        for child in children {
            if !ignored.contains(&child) {
                pending.push(child.clone());
                candidates.push(child);
            }
        }
    }
    candidates.sort();
    // Candidates sort before their descendants, so an ancestor selection root
    // hydrates before any directory that resolves to it. A descendant whose
    // selections all name an already-hydrated root is that root's own install
    // seen from below — an upward adapter search matched the ancestor's
    // lockfile — and hydrating it again would rerun the ancestor's install
    // from inside a workspace member. A selection root that produced no
    // hydration (its providers matched nothing) leaves its descendants to
    // hydrate themselves.
    let mut hydrated_roots: HashSet<PathBuf> = HashSet::new();
    // Outside the admitted package, only use providers discovered at the
    // candidate path. A component-owned setup script must not run at the
    // repository root or in a sibling merely because a gate names that path.
    let unscoped_component = homeboy_core::component::Component::default();
    let mut discovery = DependencyDiscovery::default();
    for candidate in candidates {
        let relative = checkout_relative_path(checkout, &candidate);
        // Gate setup hydrates a descendant root only when a gate names it, as
        // in `cd php-transformer && composer run lint` (#16109). Any other
        // tracked lockfile is an install the gates do not need and one more
        // way for setup to fail (#16857).
        // The admitted package needs setup even for gates that name it by ID
        // rather than by path. That does not change the command's cwd.
        if candidate != checkout
            && candidate != component_root
            && gate_commands
                .is_some_and(|commands| !commands.iter().any(|command| command.contains(&relative)))
        {
            continue;
        }
        let relative = if relative.is_empty() { "." } else { &relative };
        if let Some(outcome) = expired(relative) {
            return Ok(Some(outcome));
        }
        let (selections, explicit) = match selections_by_root.entry(candidate.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(discovery.selection_roots(&candidate)?)
            }
        };
        // An installed adapter's default fallback declares the walk's own root
        // only. A descendant that only a default selects (a fixture's bare
        // package.json, a workspace member) is not a dependency root (#16670);
        // descendants no adapter selects still reach their other providers.
        if candidate != checkout
            && candidate != component_root
            && !selections.is_empty()
            && !*explicit
        {
            continue;
        }
        if !selections.is_empty()
            && selections
                .iter()
                .all(|selection_root| hydrated_roots.contains(selection_root))
        {
            continue;
        }
        let setup_component = if candidate.starts_with(component_root) {
            &component
        } else {
            &unscoped_component
        };
        let (hydrated, stop) = visit(setup_component, &candidate, relative, &mut discovery)?;
        if hydrated {
            hydrated_roots.insert(candidate);
        }
        if stop {
            break;
        }
    }
    Ok(None)
}

/// `candidate`'s path from `checkout` as a `/`-separated string; empty for the
/// checkout itself.
pub(super) fn checkout_relative_path(checkout: &Path, candidate: &Path) -> String {
    candidate
        .strip_prefix(checkout)
        .unwrap_or(candidate)
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// The `children` git ignores in `checkout`. Outside a git checkout, or when
/// git cannot answer, nothing counts as ignored.
pub(super) fn git_ignored_children(checkout: &Path, children: &[PathBuf]) -> Vec<PathBuf> {
    use std::io::Write;
    if children.is_empty() {
        return Vec::new();
    }
    let Ok(mut child) =
        homeboy_core::git::git_command(checkout, &["check-ignore", "--stdin", "-z"], &[])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
    else {
        return Vec::new();
    };
    // Ask about each child by its path from the checkout root, not its bare
    // name: a nested `.gitignore` (`extensions/.gitignore: **/node_modules/`)
    // only applies to paths beneath it, and a root-anchored pattern (`/build/`)
    // must not prune a same-named directory deeper in the tree (#16857).
    let mut input = Vec::new();
    for path in children {
        if let Ok(relative) = path.strip_prefix(checkout) {
            input.extend_from_slice(relative.as_os_str().as_encoded_bytes());
            // A trailing slash makes directory-only patterns (`dist/`) match.
            input.extend_from_slice(b"/\0");
        }
    }
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(&input).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return Vec::new();
        }
    }
    let Ok(output) = child.wait_with_output() else {
        return Vec::new();
    };
    // 0: some paths ignored, 1: none, anything else: not a checkout or an error.
    if output.status.code() != Some(0) {
        return Vec::new();
    }
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| {
            let name = String::from_utf8_lossy(name);
            checkout.join(name.trim_end_matches('/'))
        })
        .collect()
}
