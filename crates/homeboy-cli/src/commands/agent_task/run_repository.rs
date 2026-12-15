//! Repository identity and workspace adapters.

use super::run::*;

#[derive(Debug, Clone)]
pub(super) struct CookRepositoryIdentity {
    repository_name: String,
    slug: String,
    aliases: Vec<String>,
    remote_identity: String,
    workspace_path: PathBuf,
    provenance: String,
    component: Option<homeboy::core::component::Component>,
}

/// The forms `--repo` accepts, quoted verbatim by every `--repo` error.
pub(crate) const COOK_REPO_ACCEPTED_FORMS: &str =
    "--repo accepts a registered component slug (blocks-engine), a local checkout path (~/Developer/blocks-engine), or a GitHub owner/repo (Extra-Chill/blocks-engine)";

/// Reduce any accepted `--repo` form to the selector the rest of Cook
/// resolves: a component slug when one owns the input, otherwise the input.
///
/// - A registered component slug is returned unchanged.
/// - A local checkout path resolves to the component registered at it, or to
///   the single component whose remote matches the checkout's remote. A path
///   that names no registered repository is kept (tilde-expanded) so an
///   unregistered checkout can still be provisioned by path.
/// - `owner/repo` resolves to the single component whose remote is that
///   GitHub repository.
pub(crate) fn resolve_cook_repo_selector(raw: &str) -> homeboy::core::Result<String> {
    use homeboy::core::component::RegisteredPrimaryPathResolution as Resolution;
    let value = raw.trim();
    if value.is_empty() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "repo",
            format!("--repo received an empty value; {COOK_REPO_ACCEPTED_FORMS}"),
            Some(raw.to_string()),
            None,
        ));
    }
    // A bare slug needs no translation, and resolving it here would hydrate
    // registered checkouts before Cook selects one.
    if !value.starts_with(['.', '~']) && !value.contains(['/', '\\']) {
        return Ok(value.to_string());
    }
    // A remote URL names its repository; name matching already handles it.
    if !value.starts_with(['/', '.', '~']) && canonical_remote_identity(value).is_some() {
        return Ok(value.to_string());
    }
    let owner_repo = cook_owner_repo_selector(value);
    if let Some((owner, repo)) = owner_repo {
        if let Some(id) = cook_component_for_owner_repo(owner, repo)? {
            return Ok(id);
        }
    }
    let path_like = value.starts_with(['/', '~', '.', '\\'])
        || (value.contains(['/', '\\']) && owner_repo.is_none());
    let expanded = homeboy::core::expand_tilde_path(value);
    if !(path_like || (owner_repo.is_some() && expanded.is_dir())) {
        return Ok(value.to_string());
    }
    let expanded_text = expanded.display().to_string();
    let path_error = |problem: String, candidates: &[String]| {
        cook_repo_selector_error(value, problem, candidates)
    };
    match homeboy::core::component::resolve_registered_primary_path(&expanded_text)? {
        Resolution::Primary(id) => Ok(id),
        Resolution::UnregisteredRepository(candidates)
        | Resolution::StaleRegistry(candidates) => match candidates.components.as_slice() {
            [] => Ok(expanded_text),
            [id] => Ok(id.clone()),
            ids => Err(path_error(
                format!("--repo `{value}` is a checkout whose remote matches several registered components"),
                ids,
            )),
        },
        Resolution::AmbiguousNestedComponent(candidates) => Err(path_error(
            format!("--repo `{value}` is a checkout that contains several registered components"),
            &candidates.components,
        )),
        // `owner/repo` that is not a directory falls back to name matching.
        Resolution::MissingPath if owner_repo.is_some() => Ok(value.to_string()),
        Resolution::MissingPath => Err(path_error(
            format!("--repo `{value}` looks like a local checkout path, but no directory exists at `{expanded_text}`"),
            &cook_closest_component_ids(value)?,
        )),
        Resolution::NonGitPath => Err(path_error(
            format!("--repo `{value}` is a directory but not a Git checkout"),
            &cook_closest_component_ids(value)?,
        )),
    }
}

/// The remote an unregistered, unmaterialized `--repo` names: a remote URL as
/// given, or the GitHub repository an `owner/repo` selector names (#20440).
fn unregistered_repository_remote_url(repo: &str) -> Option<String> {
    if let Some((owner, name)) = cook_owner_repo_selector(repo) {
        return Some(format!("https://github.com/{owner}/{name}.git"));
    }
    canonical_remote_identity(repo).map(|_| repo.to_string())
}

/// The `--repo` selector a replayed Cook resolves to this same repository. A
/// registered repository replays its resolved name; an unregistered one
/// replays the checkout path or remote it was requested by, because its
/// normalized name alone resolves to no checkout (#20440).
pub(crate) fn cook_replay_repository(args: &AgentTaskCookArgs) -> Option<String> {
    let identity = args.repository_identity.as_ref();
    identity
        .filter(|identity| identity["component_registered"] == false)
        .and_then(|identity| {
            identity["repository_path"]
                .as_str()
                .or_else(|| identity["remote_url"].as_str())
        })
        .or(args.dispatch.repo.primary())
        .map(str::to_string)
}

/// `owner/repo` with two non-empty GitHub name segments.
fn cook_owner_repo_selector(value: &str) -> Option<(&str, &str)> {
    let (owner, repo) = value.split_once('/')?;
    let valid = |segment: &str| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    (valid(owner) && valid(repo)).then_some((owner, repo.trim_end_matches(".git")))
}

/// The single registered component whose remote is `owner/repo`.
fn cook_component_for_owner_repo(owner: &str, repo: &str) -> homeboy::core::Result<Option<String>> {
    let suffix = format!(
        "/{}/{}",
        owner.to_ascii_lowercase(),
        repo.to_ascii_lowercase()
    );
    let mut ids = homeboy::core::component::inventory::registered_primary()?
        .into_iter()
        .filter(|component| {
            cook_component_repository_remote(component)
                .as_deref()
                .and_then(canonical_remote_identity)
                .is_some_and(|identity| identity.ends_with(&suffix))
        })
        .map(|component| component.id)
        .collect::<Vec<_>>();
    ids.sort();
    ids.dedup();
    Ok((ids.len() == 1).then(|| ids.remove(0)))
}

/// Registered component IDs closest to an unmatched `--repo` value.
pub(crate) fn cook_closest_component_ids(value: &str) -> homeboy::core::Result<Vec<String>> {
    let components = homeboy::core::component::inventory::registered_base()?;
    Ok(closest_component_ids(
        value,
        components.iter().map(|component| component.id.as_str()),
    ))
}

fn closest_component_ids<'a>(value: &str, ids: impl Iterator<Item = &'a str>) -> Vec<String> {
    let wanted = normalize_repository_name(value);
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut scored = ids
        .filter_map(|id| {
            let candidate = id.to_ascii_lowercase();
            let distance = homeboy_engine_primitives::text::levenshtein(&wanted, &candidate);
            let threshold = (wanted.chars().count().max(candidate.chars().count()) / 3).max(2);
            let related = candidate.contains(&wanted) || wanted.contains(&candidate);
            (distance <= threshold || related).then(|| (distance, id.to_string()))
        })
        .collect::<Vec<_>>();
    scored.sort();
    scored.dedup();
    scored.into_iter().take(5).map(|(_, id)| id).collect()
}

fn cook_repo_selector_error(
    value: &str,
    problem: String,
    candidates: &[String],
) -> homeboy::core::Error {
    let mut message = format!("{problem}. {COOK_REPO_ACCEPTED_FORMS}.");
    if !candidates.is_empty() {
        message.push_str(&format!(" Closest components: {}.", candidates.join(", ")));
    }
    homeboy::core::Error::validation_invalid_argument(
        "repo",
        message,
        Some(value.to_string()),
        (!candidates.is_empty()).then(|| {
            candidates
                .iter()
                .map(|id| format!("homeboy agent-task cook --repo {id} ..."))
                .collect()
        }),
    )
}

pub(crate) fn resolve_cook_repository(
    args: &mut AgentTaskCookArgs,
) -> homeboy::core::Result<Option<ResolvedCookRepository>> {
    if let Some(repo) = args.dispatch.repo.primary() {
        args.dispatch
            .repo
            .set_primary(resolve_cook_repo_selector(repo)?);
    }
    let selected = 'selection: {
        let configured = match args.component.as_deref().or(args.dispatch.repo.primary()) {
            Some(name) => cook_components_for_repository_name(name)?,
            None => Vec::new(),
        };
        if let (Some(repo), Some(id)) = (args.dispatch.repo.primary(), args.component.as_deref()) {
            if let Some(component) = homeboy::core::component::inventory::registered_base()?
                .iter()
                .find(|c| c.id == id)
            {
                validate_cook_repository_component_selection(repo, component)?;
            }
        }
        if args.dispatch.workspace.is_none()
            && args.dispatch.cwd.is_none()
            && args.to_worktree.is_none()
        {
            break 'selection bind_cook_repository_identity_from_config(args, configured)?;
        }
        let configured = if configured.is_empty() {
            homeboy::core::component::inventory::registered_base()?
        } else {
            configured
        };
        let mut candidates = BTreeMap::new();
        let mut source_identities = Vec::new();
        // A handle that has not been materialized locally is a provisioning
        // request, not repository evidence. An existing path or native handle can
        // attest its Git remote just like --cwd. This distinction governs both the
        // identity evidence below and whether --to-worktree counts as a supplied
        // workspace when no identity is found.
        let materialized_to_worktree = match args.to_worktree.as_deref() {
            Some(to_worktree) => cook_workspace_path(to_worktree)?
                .is_some()
                .then(|| to_worktree.to_string()),
            None => None,
        };
        for (flag, value) in [
            ("--workspace", args.dispatch.workspace.as_deref()),
            ("--cwd", args.dispatch.cwd.as_deref()),
            ("--to-worktree", materialized_to_worktree.as_deref()),
        ] {
            let Some(value) = value else {
                continue;
            };
            let resolved = cook_repository_identities_for_workspace(
                flag,
                value,
                args.component.as_deref().or(args.dispatch.repo.primary()),
                &configured,
            )?;
            source_identities.push((flag, resolved.clone()));
            for identity in resolved {
                candidates.entry(identity.slug.clone()).or_insert(identity);
            }
        }
        if candidates.is_empty() {
            if args.dispatch.workspace.is_some()
                || args.dispatch.cwd.is_some()
                || materialized_to_worktree.is_some()
            {
                let supplied_workspaces = [
                    args.dispatch.workspace.as_deref(),
                    args.dispatch.cwd.as_deref(),
                    materialized_to_worktree.as_deref(),
                ]
                .into_iter()
                .flatten()
                .map(cook_workspace_path)
                .collect::<homeboy::core::Result<Vec<_>>>()?;
                let supplied_git_checkout = supplied_workspaces
                    .into_iter()
                    .flatten()
                    .any(|path| homeboy::core::git::repo_root(&path).is_some());
                if args.dispatch.repo.primary().is_some() {
                    break 'selection bind_cook_repository_identity_from_config(args, configured)?;
                }
                let reason = if supplied_git_checkout {
                    "the supplied Git checkout has no configured repository remote mapping"
                } else {
                    "the supplied workspace is not a Git checkout"
                };
                return Err(homeboy::core::Error::validation_missing_argument(vec![
                    format!(
                        "--repo <repo> is required because {reason}; provide --repo <repository-or-configured-component>"
                    ),
                ]));
            }
            break 'selection bind_cook_repository_identity_from_config(args, configured)?;
        }

        let source_remotes = source_identities
            .iter()
            .flat_map(|(_, identities)| {
                identities
                    .iter()
                    .map(|identity| identity.remote_identity.clone())
            })
            .collect::<std::collections::BTreeSet<_>>();
        if source_remotes.len() != 1
            || source_identities
                .iter()
                .any(|(_, identities)| identities.is_empty())
        {
            return Err(repository_identity_conflict_error(&source_identities));
        }

        let selected = match args.component.as_deref().or(args.dispatch.repo.primary()) {
            Some(repo) => select_cook_repository_identity(repo, &candidates)?.ok_or_else(|| {
                repository_identity_error(
                    format!("--repo `{repo}` does not match the supplied workspace repository"),
                    &candidates,
                )
            })?,
            None if candidates.len() == 1 => {
                candidates.values().next().cloned().expect("one candidate")
            }
            None => {
                return Err(repository_identity_error(
                    "the supplied workspace maps to multiple configured repositories".to_string(),
                    &candidates,
                ));
            }
        };
        args.dispatch
            .repo
            .set_primary(selected.repository_name.clone());
        let component = selected.component;
        let component_id = component.as_ref().map(|component| component.id.clone());
        args.component = component_id.clone();
        let root = component
            .as_ref()
            .and_then(|component| homeboy::core::git::repo_root(Path::new(&component.local_path)));
        let component_cwd = component
            .as_ref()
            .map(|component| {
                durable_component_cwd(component, &selected.repository_name, root.as_deref())
            })
            .transpose()?;
        args.repository_identity = Some(serde_json::json!({
            "slug": selected.slug,
            "repository_name": selected.repository_name,
            "component_id": component_id,
            "component_registered": component.is_some(),
            "component_cwd": component_cwd,
            "remote_identity": selected.remote_identity,
            "workspace_path": selected.workspace_path,
            "provenance": selected.provenance,
        }));
        component.map(|component| (component, root))
    };
    let Some((component, root)) = selected else {
        return Ok(None);
    };
    if args.gates.gate_timeout_seconds.is_none() {
        // Read the portable value straight from homeboy.json: full portable
        // discovery resolves remotes and would add git spawns to every Cook.
        args.gates.component_gate_timeout_seconds =
            portable_gate_timeout_seconds(Path::new(&component.local_path))
                .or(component.agent_task.gate_timeout_seconds);
    }
    Ok(root.map(|root| {
        let remote = homeboy::core::git::resolve_default_remote(&root);
        let origin_url = if remote == "origin" {
            cook_component_repository_remote(&component)
        } else {
            homeboy::core::git::remote_origin_url(&root)
        };
        let source_checkout = homeboy::core::component::resolution::worktree_source_from_repository(
            &component,
            &root,
            origin_url.as_deref(),
        );
        ResolvedCookRepository {
            component,
            root,
            remote,
            source_checkout,
        }
    }))
}

/// A repo-only Cook has no local checkout to attest before a deferred provider
/// lookup. Prefer configured remote identity; otherwise retain a normalized
/// repository name that the resolved checkout must prove through its remote.
/// `agent_task.gate_timeout_seconds` from a checkout's portable `homeboy.json`.
fn portable_gate_timeout_seconds(root: &Path) -> Option<u64> {
    let bytes = std::fs::read(root.join("homeboy.json")).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value
        .get("agent_task")?
        .get("gate_timeout_seconds")?
        .as_u64()
}

pub(super) fn bind_cook_repository_identity_from_config(
    args: &mut AgentTaskCookArgs,
    configured: Vec<homeboy::core::component::Component>,
) -> homeboy::core::Result<Option<(homeboy::core::component::Component, Option<PathBuf>)>> {
    let Some(repo) = args.dispatch.repo.primary().map(str::to_string) else {
        return Ok(None);
    };
    let requested = args.component.as_deref().unwrap_or(&repo);
    let component =
        cook_components_matching_repository_name(configured, &normalize_repository_name(requested))
            .into_iter()
            .next();
    if let Some(id) = args.component.as_deref() {
        let selected = component.as_ref().ok_or_else(|| {
            homeboy::core::Error::validation_invalid_argument(
                "component",
                format!("--component `{id}` is not a registered component"),
                Some(id.to_string()),
                None,
            )
        })?;
        validate_cook_repository_component_selection(&repo, selected)?;
    }
    let root = component
        .as_ref()
        .and_then(|component| homeboy::core::git::repo_root(Path::new(&component.local_path)));
    let repository_name = component
        .as_ref()
        .and_then(cook_component_repository_remote)
        .as_deref()
        .map(normalize_repository_name)
        .unwrap_or_else(|| normalize_repository_name(&repo));
    let component_id = component.as_ref().map(|c| c.id.clone());
    let remote_identity = component
        .as_ref()
        .and_then(cook_component_repository_remote)
        .as_deref()
        .and_then(canonical_remote_identity);
    let component_cwd = component
        .as_ref()
        .map(|c| durable_component_cwd(c, &repository_name, root.as_deref()))
        .transpose()?;
    let mut identity = serde_json::json!({
        "slug": component_id.as_deref().unwrap_or(&repository_name),
        "repository_name": repository_name,
        "component_id": component_id.as_deref().unwrap_or(&repository_name),
        "component_registered": component.is_some(),
        "component_cwd": component_cwd,
        "provenance": match remote_identity {
            Some(_) if component_id.as_deref() == Some(&repo) => "--repo:configured-component",
            Some(_) => "--repo:configured-component-alias",
            None => "--repo:requested-repository",
        },
    });
    if let Some(remote) = remote_identity {
        identity["remote_identity"] = Value::String(remote);
    }
    if component.is_none() {
        if Path::new(&repo).is_dir() {
            identity["repository_path"] = Value::String(repo);
        } else if let Some(remote_url) = unregistered_repository_remote_url(&repo) {
            identity["remote_url"] = Value::String(remote_url);
        }
    }
    args.dispatch.repo.set_primary(repository_name);
    args.component = component_id;
    args.repository_identity = Some(identity);
    Ok(component.map(|component| (component, root)))
}

pub(super) fn durable_component_cwd(
    component: &homeboy::core::component::Component,
    repository_name: &str,
    root: Option<&Path>,
) -> homeboy::core::Result<String> {
    let component_path = PathBuf::from(&component.local_path);
    let component_path = component_path.canonicalize().map_err(|error| {
        homeboy::core::Error::validation_invalid_argument(
            "component",
            format!(
                "canonicalize configured component `{}`: {error}",
                component.id
            ),
            Some(component.local_path.clone()),
            None,
        )
    })?;
    let Some(repository_root) = root else {
        if normalize_repository_name(&component.id) == repository_name {
            return Ok(".".to_string());
        }
        return Err(homeboy::core::Error::validation_invalid_argument(
            "component",
            format!(
                "configured component `{}` is not inside a Git repository",
                component.id
            ),
            Some(component.local_path.clone()),
            None,
        ));
    };
    let relative = component_path.strip_prefix(repository_root).map_err(|_| {
        homeboy::core::Error::validation_invalid_argument(
            "component",
            format!(
                "configured component `{}` escapes its Git repository",
                component.id
            ),
            Some(component.local_path.clone()),
            None,
        )
    })?;
    Ok(if relative.as_os_str().is_empty() {
        ".".to_string()
    } else {
        relative.display().to_string()
    })
}

pub(crate) fn cook_repository_names_for_selection(
    repo: &str,
) -> homeboy::core::Result<(String, String)> {
    let repo = resolve_cook_repo_selector(repo)?;
    let repo = repo.as_str();
    let Some(component) = cook_components_for_repository_name(repo)?
        .into_iter()
        .next()
    else {
        return Err(cook_repository_not_registered_error(repo)?);
    };
    let component_id = component.id.clone();
    let repository_name = cook_component_repository_remote(&component)
        .as_deref()
        .map(normalize_repository_name)
        .unwrap_or_else(|| normalize_repository_name(repo));
    Ok((repository_name, component_id))
}

/// A nested component is owned by its enclosing checkout, not by a historical
/// standalone remote (or its component ID). Keep root-component configured
/// mappings intact: they may intentionally select a non-default remote.
pub(super) fn cook_component_repository_remote(
    component: &homeboy::core::component::Component,
) -> Option<String> {
    let path = Path::new(&component.local_path);
    // Both ordinary checkouts and linked worktrees have a .git entry. Avoid
    // probing Git for root components, especially unrelated inventory entries.
    if path.join(".git").exists()
        || !path
            .ancestors()
            .skip(1)
            .any(|parent| parent.join(".git").exists())
    {
        return component.remote_url.clone();
    }
    if let (Ok(path), Some(root)) = (path.canonicalize(), homeboy::core::git::repo_root(path)) {
        if path != root && path.starts_with(&root) {
            let remote = homeboy::core::git::resolve_default_remote(&root);
            if let Some(url) = homeboy::core::git::remote_url(&root, &remote) {
                return Some(url);
            }
        }
    }
    component.remote_url.clone()
}

pub(crate) fn validate_cook_repository_component_selection(
    repo: &str,
    component: &homeboy::core::component::Component,
) -> homeboy::core::Result<()> {
    let component_id = &component.id;
    let repository = cook_component_repository_remote(component)
        .as_deref()
        .map(normalize_repository_name)
        .unwrap_or_else(|| normalize_repository_name(&component.id));
    let requested = normalize_repository_name(repo);
    let matches = requested == repository
        || requested == normalize_repository_name(&component.id)
        || component
            .aliases
            .iter()
            .any(|alias| requested == normalize_repository_name(alias));
    if !matches {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "component",
            format!(
                "--component `{component_id}` belongs to repository `{repository}`, not `{repo}`"
            ),
            Some(component_id.to_string()),
            None,
        ));
    }
    Ok(())
}

pub(super) fn cook_component_path_for_repository_name(
    repo: &str,
) -> homeboy::core::Result<Option<PathBuf>> {
    Ok(cook_components_for_repository_name(repo)?
        .into_iter()
        .next()
        .map(|component| PathBuf::from(component.local_path)))
}

pub(super) fn cook_component_id(args: &AgentTaskCookArgs) -> Option<&str> {
    args.component
        .as_deref()
        .or_else(|| {
            args.repository_identity
                .as_ref()
                .and_then(|identity| identity.get("component_id"))
                .and_then(Value::as_str)
        })
        .or(args.dispatch.repo.primary())
}

pub(super) fn cook_components_for_repository_name(
    repository_name: &str,
) -> homeboy::core::Result<Vec<homeboy::core::component::Component>> {
    let path_id;
    let repository_name = if Path::new(repository_name).is_absolute() {
        match homeboy::core::component::resolve_registered_primary_identity(repository_name)? {
            homeboy::core::component::RegisteredPrimaryPathResolution::Primary(id) => {
                path_id = id;
                path_id.as_str()
            }
            _ => return Ok(Vec::new()),
        }
    } else {
        repository_name
    };
    let repository_name = normalize_repository_name(repository_name);
    // An exact component ID is the common Cook path. Do not hydrate every
    // registered primary checkout before selecting it: portable enrichment of
    // one stale checkout can otherwise block destination resolution.
    if let Some(component) =
        homeboy::core::component::inventory::registered_primary_by_id(&repository_name)?
    {
        // The ID names this repository slug, but the component's own remote
        // can name a different repository (a renamed repository whose old
        // name is still a component ID, #16787). When another registered
        // component's remote is the requested repository, the slug is
        // ambiguous: report both rather than silently choosing the ID.
        let id_repository = component
            .remote_url
            .as_deref()
            .map(normalize_repository_name);
        if id_repository
            .as_deref()
            .is_some_and(|repository| repository != repository_name)
        {
            let remote_matches = homeboy::core::component::inventory::registered_primary()?
                .into_iter()
                .filter(|candidate| candidate.id != component.id)
                .filter(|candidate| {
                    candidate
                        .remote_url
                        .as_deref()
                        .is_some_and(|remote| normalize_repository_name(remote) == repository_name)
                })
                .collect::<Vec<_>>();
            if !remote_matches.is_empty() {
                let mut candidates = vec![component];
                candidates.extend(remote_matches);
                return Err(repository_component_identity_ambiguity_error(
                    repository_name,
                    &candidates,
                ));
            }
        }
        return Ok(vec![component]);
    }
    let primary_matches = cook_components_matching_repository_name(
        homeboy::core::component::inventory::registered_primary()?,
        &repository_name,
    );
    if !primary_matches.is_empty() {
        let selected = select_single_repository_component(repository_name, primary_matches)?;
        return Ok(cook_registered_component_by_id(&selected.id)?
            .into_iter()
            .collect());
    }
    let components = homeboy::core::component::inventory::registered_base()?;
    let matches = cook_components_matching_repository_name(components, &repository_name);
    if matches.is_empty() {
        return Ok(matches);
    }
    Ok(vec![select_single_repository_component(
        repository_name,
        matches,
    )?])
}

/// Choose the one component a repository-level name selects. Several matches
/// are ambiguous unless they all live in one checkout and exactly one of them
/// is that checkout's Git toplevel: packages inside a monorepo are not
/// competing repository identities, so the root component owns the name.
fn select_single_repository_component(
    repository_name: String,
    mut matches: Vec<homeboy::core::component::Component>,
) -> homeboy::core::Result<homeboy::core::component::Component> {
    if matches.len() == 1 {
        return Ok(matches.remove(0));
    }
    match repository_root_component_index(&matches) {
        Some(index) => Ok(matches.swap_remove(index)),
        None => Err(repository_component_identity_ambiguity_error(
            repository_name,
            &matches,
        )),
    }
}

fn repository_root_component_index(
    components: &[homeboy::core::component::Component],
) -> Option<usize> {
    let mut shared_root: Option<PathBuf> = None;
    let mut root_index = None;
    for (index, component) in components.iter().enumerate() {
        let path = Path::new(&component.local_path).canonicalize().ok()?;
        let root = homeboy::core::git::repo_root(&path)?.canonicalize().ok()?;
        match &shared_root {
            Some(shared) if *shared != root => return None,
            Some(_) => {}
            None => shared_root = Some(root.clone()),
        }
        if path == root {
            if root_index.is_some() {
                return None;
            }
            root_index = Some(index);
        }
    }
    root_index
}

pub(super) fn cook_repository_not_registered_error(
    repository: &str,
) -> homeboy::core::Result<homeboy::core::Error> {
    let components = homeboy::core::component::inventory::registered_primary()?;
    let listing = if components.is_empty() {
        "  (none)".to_string()
    } else {
        components
            .iter()
            .map(|component| {
                format!(
                    "  {} — remote: {}; primary path: {}",
                    component.id,
                    component.remote_url.as_deref().unwrap_or("(none)"),
                    component.local_path,
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let closest = closest_component_ids(
        repository,
        components.iter().map(|component| component.id.as_str()),
    );
    let closest_line = if closest.is_empty() {
        String::new()
    } else {
        format!(" Closest components: {}.", closest.join(", "))
    };
    Ok(homeboy::core::Error::validation_invalid_argument(
        "repo",
        format!("--repo `{repository}` does not match a registered component. {COOK_REPO_ACCEPTED_FORMS}.{closest_line} Registered components:\n{listing}"),
        Some(repository.to_string()),
        (!closest.is_empty()).then(|| {
            closest
                .iter()
                .map(|id| format!("homeboy agent-task cook --repo {id} ..."))
                .collect()
        }),
    ))
}

pub(super) fn cook_components_matching_repository_name(
    components: Vec<homeboy::core::component::Component>,
    repository_name: &str,
) -> Vec<homeboy::core::component::Component> {
    components
        .into_iter()
        .filter(|component| {
            normalize_repository_name(&component.id) == repository_name
                || component
                    .aliases
                    .iter()
                    .any(|alias| normalize_repository_name(alias) == repository_name)
                || cook_component_repository_remote(component)
                    .as_deref()
                    .is_some_and(|remote| normalize_repository_name(remote) == repository_name)
        })
        .collect()
}

pub(super) fn select_cook_repository_identity(
    repository_name: &str,
    candidates: &BTreeMap<String, CookRepositoryIdentity>,
) -> homeboy::core::Result<Option<CookRepositoryIdentity>> {
    let repository_name = normalize_repository_name(repository_name);
    if let Some(candidate) = candidates
        .values()
        .find(|candidate| candidate.slug.eq_ignore_ascii_case(&repository_name))
    {
        return Ok(Some(candidate.clone()));
    }
    let matches = candidates
        .values()
        .filter(|candidate| {
            candidate.repository_name == repository_name
                || candidate
                    .aliases
                    .iter()
                    .any(|alias| normalize_repository_name(alias) == repository_name)
        })
        .cloned()
        .collect::<Vec<_>>();
    if matches.len() > 1 {
        let matches = matches
            .into_iter()
            .map(|candidate| (candidate.slug.clone(), candidate))
            .collect();
        return Err(repository_identity_error(
            format!("--repo `{repository_name}` is ambiguous for the supplied workspace"),
            &matches,
        ));
    }
    Ok(matches.into_iter().next())
}

pub(super) fn repository_component_identity_ambiguity_error(
    repository_name: String,
    components: &[homeboy::core::component::Component],
) -> homeboy::core::Error {
    let candidates = components
        .iter()
        .map(|component| {
            let repository = component
                .remote_url
                .as_deref()
                .map(normalize_repository_name)
                .unwrap_or_else(|| "no configured remote".to_string());
            format!("{} ({repository})", component.id)
        })
        .collect::<Vec<_>>();
    let recovery = components
        .iter()
        .map(|component| format!("homeboy agent-task cook --repo {} ...", component.id))
        .collect();
    homeboy::core::Error::validation_invalid_argument(
        "repo",
        format!(
            "--repo `{repository_name}` matches multiple configured component identities; candidates: {}",
            candidates.join(", ")
        ),
        None,
        Some(recovery),
    )
}

pub(crate) fn normalize_repository_name(repository: &str) -> String {
    homeboy::core::engine::identifier::repository_id(repository).unwrap_or_default()
}

pub(super) fn cook_repository_identities_for_workspace(
    flag: &str,
    value: &str,
    requested_repository: Option<&str>,
    configured: &[homeboy::core::component::Component],
) -> homeboy::core::Result<Vec<CookRepositoryIdentity>> {
    let Some(workspace_path) = cook_workspace_path(value)? else {
        return Ok(Vec::new());
    };
    let Some(git_root) = homeboy::core::git::repo_root(&workspace_path) else {
        return Ok(Vec::new());
    };
    let remotes = homeboy::core::git::output_optional(&git_root, &["remote"])
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|remote| !remote.is_empty())
        .filter_map(|remote| {
            homeboy::core::git::remote_url(&git_root, remote).map(|url| (remote.to_string(), url))
        })
        .collect::<Vec<_>>();
    // A checkout's configured remotes are its identity evidence. Extra remotes
    // that name no configured repository (a fork clone's `upstream`) are not a
    // second identity; only a checkout with no configured remote falls back to
    // its default remote, the same remote destination validation reads.
    let mut identities = Vec::new();
    for (remote_name, remote_url) in &remotes {
        let Some(remote_identity) = canonical_remote_identity(remote_url) else {
            continue;
        };
        for component in configured {
            let Some(component_identity) = cook_component_repository_remote(component)
                .as_deref()
                .and_then(canonical_remote_identity)
            else {
                continue;
            };
            if component_identity == remote_identity {
                identities.push(CookRepositoryIdentity {
                    repository_name: normalize_repository_name(remote_url),
                    slug: component.id.clone(),
                    aliases: component.aliases.clone(),
                    remote_identity: remote_identity.clone(),
                    workspace_path: git_root.clone(),
                    provenance: format!("{flag}:git-remote:{remote_name}"),
                    component: Some(component.clone()),
                });
            }
        }
    }
    if !identities.is_empty() || requested_repository.is_none() {
        return Ok(identities);
    }
    let default_remote = homeboy::core::git::resolve_default_remote(&git_root);
    let Some((remote_name, remote_url)) = remotes.iter().find(|(name, _)| *name == default_remote)
    else {
        return Ok(identities);
    };
    let Some(remote_identity) = canonical_remote_identity(remote_url) else {
        return Ok(identities);
    };
    let repository_name = normalize_repository_name(remote_url);
    identities.push(CookRepositoryIdentity {
        repository_name: repository_name.clone(),
        slug: repository_name,
        aliases: Vec::new(),
        remote_identity,
        workspace_path: git_root.clone(),
        provenance: format!("{flag}:git-remote:{remote_name}"),
        component: None,
    });
    Ok(identities)
}

pub(super) fn cook_workspace_path(value: &str) -> homeboy::core::Result<Option<PathBuf>> {
    let path = Path::new(value);
    if path.is_dir() {
        return std::fs::canonicalize(path).map(Some).map_err(|error| {
            homeboy::core::Error::internal_io(error.to_string(), Some(path.display().to_string()))
        });
    }
    Ok(
        homeboy::core::worktree_provider::resolve_native_worktree_mutation_target(value)?
            .map(|target| target.path),
    )
}

/// Project an already materialized destination before runtime sealing. Callers
/// run `validate_cook_admission` first, which owns the destination identity
/// verdict; unresolved destinations remain pending until the normal
/// provisioning owner materializes them.
pub(crate) fn existing_cook_caller_workspace(
    args: &AgentTaskCookArgs,
) -> homeboy::core::Result<Option<Value>> {
    let Some(destination) = args.dispatch.cwd.as_deref().or(args.to_worktree.as_deref()) else {
        return Ok(None);
    };
    let Some(path) = cook_workspace_path(destination)? else {
        return Ok(None);
    };
    let mut resolved = args.clone();
    resolve_cook_repository(&mut resolved)?;
    Ok(Some(serde_json::json!({
        "repository": resolved.dispatch.repo.primary(),
        "working_directory": path,
    })))
}

pub(crate) fn canonical_remote_identity(remote_url: &str) -> Option<String> {
    let remote_url = remote_url.trim();
    let (host, path) = if let Some((_, rest)) = remote_url.split_once("://") {
        let (authority, path) = rest.split_once('/')?;
        (authority.rsplit('@').next()?, path)
    } else {
        let (authority, path) = remote_url.split_once(':')?;
        (authority.rsplit('@').next()?, path)
    };
    let path = path.trim_matches('/').trim_end_matches(".git");
    (!host.is_empty()
        && path
            .split('/')
            .filter(|segment| !segment.is_empty())
            .count()
            >= 2)
        .then(|| {
            format!(
                "git://{}/{}",
                host.to_ascii_lowercase(),
                path.to_ascii_lowercase()
            )
        })
}

pub(super) fn repository_identity_conflict_error(
    sources: &[(&str, Vec<CookRepositoryIdentity>)],
) -> homeboy::core::Error {
    let candidates = sources
        .iter()
        .map(|(flag, identities)| {
            let identities = identities
                .iter()
                .map(|identity| identity.remote_identity.as_str())
                .collect::<Vec<_>>();
            format!(
                "{flag}: {}",
                if identities.is_empty() {
                    "unresolved".to_string()
                } else {
                    identities.join(", ")
                }
            )
        })
        .collect::<Vec<_>>();
    homeboy::core::Error::validation_invalid_argument(
        "workspace",
        format!(
            "--workspace, --cwd, and --to-worktree must resolve to the same configured repository identity; --repo cannot select one conflicting checkout: {}",
            candidates.join("; ")
        ),
        None,
        None,
    )
}

pub(super) fn validate_cook_destination_identity(
    args: &AgentTaskCookArgs,
    destination: &Path,
) -> homeboy::core::Result<()> {
    let identity = args.repository_identity.as_ref();
    homeboy::core::worktree_provider::require_linked_worktree_mutation_path(
        destination,
        &destination.display().to_string(),
    )?;
    let Some(expected) = identity
        .and_then(|identity| identity.get("remote_identity"))
        .and_then(Value::as_str)
    else {
        return Ok(());
    };
    let remote = homeboy::core::git::resolve_default_remote(destination);
    let actual = homeboy::core::git::remote_url(destination, &remote)
        .as_deref()
        .and_then(canonical_remote_identity);
    if actual.as_deref() == Some(expected) {
        Ok(())
    } else {
        Err(homeboy::core::Error::validation_invalid_argument(
            "to_worktree",
            "Cook destination does not match the selected repository identity",
            Some(destination.display().to_string()),
            None,
        ))
    }
}

pub(super) fn repository_identity_error(
    message: String,
    candidates: &BTreeMap<String, CookRepositoryIdentity>,
) -> homeboy::core::Error {
    let candidates = candidates
        .values()
        .map(|candidate| {
            format!(
                "{} ({}, {})",
                candidate.slug,
                candidate.remote_identity,
                candidate.workspace_path.display()
            )
        })
        .collect::<Vec<_>>();
    let recovery = candidates
        .iter()
        .map(|candidate| {
            let slug = candidate
                .split_whitespace()
                .next()
                .expect("candidate has slug");
            format!("homeboy agent-task cook --repo {slug} ...")
        })
        .collect::<Vec<_>>();
    homeboy::core::Error::validation_invalid_argument(
        "repo",
        format!("{message}; candidates: {}", candidates.join(", ")),
        None,
        Some(recovery),
    )
}

/// Upper bound on generations probed past the highest one already in use.
pub(super) const MAX_DERIVED_COOK_GENERATIONS: u32 = 50;

/// A new issue attempt never adopts an earlier branch or workspace.
pub(super) fn fresh_derived_cook_branch(
    repository: &str,
    base: &str,
    source_checkout: Option<&Path>,
) -> homeboy::core::Result<String> {
    use homeboy::core::worktree::convergence::PrHistory;
    // Replayed admissions can carry only the component id, not a source
    // checkout. PR history still retires a generation in that case.
    let registered_source = if source_checkout.is_none() {
        homeboy::core::component::inventory::registered_primary_by_id(repository)?
            .map(|component| PathBuf::from(component.local_path))
    } else {
        None
    };
    let source_checkout = source_checkout.or(registered_source.as_deref());
    // Start past every generation a branch or PR already used, so an issue
    // that has shipped many generations keeps deriving fresh destinations.
    // No higher generation has a branch ref; PR search can lag, so each one
    // still checks its exact PR history.
    let generations = source_checkout
        .map(|path| {
            homeboy::core::worktree::convergence::branch_generations(path, base)
                .map(|generations| (path, generations))
        })
        .transpose()?;
    let first = generations
        .as_ref()
        .map_or(1, |(_, generations)| generations.highest_used + 1);
    let last = first + MAX_DERIVED_COOK_GENERATIONS - 1;
    for generation in first..=last {
        let branch = if generation == 1 {
            base.to_string()
        } else {
            format!("{base}-{generation}")
        };
        let handle =
            homeboy::core::worktree_provider::native_handle_for_branch(repository, &branch)?;
        let record = homeboy::core::worktree::resolve_workspace_ref_if_present(&handle)?;
        if record.is_some() {
            continue;
        }
        if let Some((path, Some(github_repository))) = generations
            .as_ref()
            .map(|(path, generations)| (path, generations.github_repository.as_deref()))
        {
            // Remote PR history can outlive a deleted branch.
            if !matches!(
                homeboy::core::worktree::convergence::pr_history(
                    path,
                    &branch,
                    Some(github_repository)
                )?,
                PrHistory::None
            ) {
                continue;
            }
        }
        return Ok(branch);
    }
    Err(homeboy::core::Error::validation_invalid_argument(
        "to_worktree",
        format!(
            "every derived destination for `{base}` from generation {first} to {last} is retired; to rework an existing branch pass its PR as --task-url https://github.com/<owner>/<repo>/pull/<n>, or pass --to-worktree and --head explicitly"
        ),
        Some(base.to_string()),
        None,
    ))
}

pub(super) enum CookTracker<'a> {
    GitHubIssue {
        owner: &'a str,
        repo: &'a str,
        number: &'a str,
    },
    GitHubPullRequest,
    LinearIssue {
        key: &'a str,
        slug: Option<&'a str>,
    },
}

/// Parse a tracker for Cook routing, without rewriting the URL used as provenance.
pub(super) fn parse_cook_tracker(task_url: &str) -> Option<CookTracker<'_>> {
    let url = normalize_cook_task_url(task_url);
    let (scheme, rest) = url.split_once("://")?;
    let (host, path) = rest.split_once('/')?;
    let parts: Vec<_> = path.split('/').collect();
    let numeric = |value: &str| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    let name = |value: &str| {
        !value.is_empty()
            && value != "."
            && value != ".."
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    match parts.as_slice() {
        [owner, repo, "issues", number]
            if scheme == "https"
                && host == "github.com"
                && name(owner)
                && name(repo)
                && numeric(number) =>
        {
            Some(CookTracker::GitHubIssue {
                owner,
                repo,
                number,
            })
        }
        [owner, repo, "pull", number]
            if name(owner)
                && name(repo)
                && numeric(number)
                && homeboy::core::git::release_download::parse_github_url(url).is_some() =>
        {
            Some(CookTracker::GitHubPullRequest)
        }
        [workspace, kind, key, tail @ ..]
            if scheme == "https"
                && host.eq_ignore_ascii_case("linear.app")
                && name(workspace)
                && kind.eq_ignore_ascii_case("issue")
                && tail.len() <= 1 =>
        {
            let (team, number) = key.split_once('-')?;
            if !team.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                || !team.bytes().all(|b| b.is_ascii_alphanumeric())
                || !numeric(number)
            {
                return None;
            }
            let slug = tail.first().copied();
            if slug.is_some_and(|slug| {
                slug.chars()
                    .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
            }) {
                return None;
            }
            Some(CookTracker::LinearIssue { key, slug })
        }
        _ => None,
    }
}

pub(super) fn derived_cook_branch(task_url: &str) -> homeboy::core::Result<String> {
    use homeboy_engine_primitives::identifier::{slugify, SlugStyle};

    let message = match parse_cook_tracker(task_url) {
        Some(CookTracker::GitHubIssue { repo, number, .. }) => {
            return Ok(format!("fix/issue-{number}-{}", slugify(repo, SlugStyle::Branch)));
        }
        Some(CookTracker::LinearIssue { key, slug }) => {
            let mut head = format!("fix/{}", key.to_ascii_lowercase());
            if let Some(slug) = slug.map(|slug| slugify(slug, SlugStyle::Branch)).filter(|slug| !slug.is_empty()) {
                head.push('-');
                head.push_str(&slug);
            }
            return Ok(head);
        }
        Some(CookTracker::GitHubPullRequest) => {
            "Cook could not resolve the GitHub PR head for this destination; pass --to-worktree and --head explicitly"
        }
        None => "To derive a Cook destination, --task-url must be a GitHub issue (https://github.com/<owner>/<repo>/issues/<n>), GitHub PR (https://github.com/<owner>/<repo>/pull/<n>), or Linear issue (https://linear.app/<workspace>/issue/<KEY-N>[/<slug>]); otherwise pass --to-worktree and --head",
    };
    Err(homeboy::core::Error::validation_invalid_argument(
        "task_url",
        message,
        Some(task_url.to_string()),
        None,
    ))
}

/// Drop link decorations that are not part of the tracker path.
pub(super) fn normalize_cook_task_url(task_url: &str) -> &str {
    task_url
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('/')
}

#[cfg(test)]
mod cook_tracker_tests {
    use super::*;

    #[test]
    fn linear_cook_derives_branch_from_key_and_optional_slug() {
        for (url, head) in [
            ("https://linear.app/a8c/issue/BET-135", "fix/bet-135"),
            ("https://linear.app/a8c/issue/bet-135/", "fix/bet-135"),
            (
                "https://LINEAR.APP/A8C/ISSUE/BeT-135?source=cook#details",
                "fix/bet-135",
            ),
            (
                "https://linear.app/a8c/issue/BET-135/Fix_checkout/?source=cook#details",
                "fix/bet-135-fix-checkout",
            ),
        ] {
            assert_eq!(derived_cook_branch(url).unwrap(), head, "{url}");
        }
    }

    #[test]
    fn linear_cook_rejects_malformed_and_unsupported_tracker_urls() {
        for url in [
            "https://example.test/owner/repo/issues/135",
            "https://linear.app.example.test/a8c/issue/BET-135",
            "https://linear.app/a8c/issue/BET-abc",
            "https://linear.app/a8c/issue/BET-135/slug/extra",
        ] {
            let error = derived_cook_branch(url).expect_err(url);
            assert_eq!(error.details["field"], "task_url");
            for shape in [
                "https://github.com/<owner>/<repo>/issues/<n>",
                "https://github.com/<owner>/<repo>/pull/<n>",
                "https://linear.app/<workspace>/issue/<KEY-N>[/<slug>]",
            ] {
                assert!(error.message.contains(shape), "{error}");
            }
        }
    }
}

#[cfg(test)]
mod repo_selector_tests {
    use super::{closest_component_ids, cook_owner_repo_selector};

    #[test]
    fn owner_repo_selector_requires_two_github_name_segments() {
        assert_eq!(
            cook_owner_repo_selector("Extra-Chill/blocks-engine"),
            Some(("Extra-Chill", "blocks-engine"))
        );
        assert_eq!(cook_owner_repo_selector("blocks-engine"), None);
        assert_eq!(cook_owner_repo_selector("./blocks-engine"), None);
        assert_eq!(cook_owner_repo_selector("/abs/blocks-engine"), None);
        assert_eq!(cook_owner_repo_selector("a/b/c"), None);
    }

    #[test]
    fn closest_components_rank_near_misses_first() {
        let ids = ["blocks-engine", "data-machine", "homeboy"];
        assert_eq!(
            closest_component_ids("blocks-engin", ids.into_iter()),
            vec!["blocks-engine".to_string()]
        );
        assert_eq!(
            closest_component_ids("Extra-Chill/blocks", ids.into_iter()),
            vec!["blocks-engine".to_string()]
        );
        assert!(closest_component_ids("unrelated", ids.into_iter()).is_empty());
    }
}
