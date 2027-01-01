//! Command-scoped release convergence for extensions sharing a source.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use homeboy_core::error::{Error, Result};
use homeboy_core::{git, paths};
use homeboy_extension_contract::update_output::ExtensionSourceUpdate;

use super::install_sources::{
    extension_parent_root, installed_shared_asset_target, shared_assets_for_root,
    INSTALLED_ROOT_MANIFEST, ROOT_MANIFEST,
};
use super::release_revision::{
    compare_to_target, follows_product_release_with, guard_replacement_with, is_object_id,
    release_pins,
};
use super::update::{
    dirty_path_detail, extension_update_dirty_paths, operator_pin, read_source_requested_ref,
    replace_from_checkout, write_requested_source_ref,
};
use super::{
    read_source_revision_at, source_metadata, UpdateResult, EXTENSION_SOURCE_PREPARE_TIMEOUT,
};

struct Member<'a> {
    id: &'a str,
    path: PathBuf,
    revision: Option<String>,
    pin: Option<String>,
    clean: bool,
}

impl<'a> Member<'a> {
    fn inspect(id: &'a str, force: bool) -> Result<Self> {
        let path = paths::extension(id)?;
        if path.is_symlink() && super::managed_snapshot_path(&path).is_none() {
            return Err(operator_pin("linked development checkout"));
        }
        let dirty = extension_update_dirty_paths(&path, &path);
        let clean = dirty.as_ref().is_some_and(Vec::is_empty);
        if !force && !clean {
            return Err(Error::validation_invalid_argument(
                "extension_id",
                format!("Extension has uncommitted changes ({}); update may overwrite them. Use --force to proceed, which applies the update over the listed changes.", dirty_path_detail(&dirty.unwrap_or_default())),
                Some(id.to_owned()), None,
            ));
        }
        Ok(Self {
            id,
            revision: read_source_revision_at(&path),
            pin: read_source_requested_ref(&path),
            path,
            clean,
        })
    }
}

pub(super) fn update_group(
    source: &str,
    target: &str,
    ids: &[String],
    force: bool,
) -> Vec<(String, Result<UpdateResult>)> {
    let mut entries = Vec::new();
    let members: Vec<_> = ids
        .iter()
        .filter_map(|id| match Member::inspect(id, force) {
            Ok(member) => Some(member),
            Err(error) => {
                entries.push((id.clone(), Err(error)));
                None
            }
        })
        .collect();
    let pins = members
        .iter()
        .any(|m| m.pin.as_deref().is_some_and(is_object_id))
        .then(|| release_pins(source));
    let eligible: Vec<_> = members
        .into_iter()
        .filter_map(|member| {
            let decision = follows_product_release_with(member.pin.as_deref(), |pin| {
                pins.as_ref()
                    .expect("SHA pins resolved")
                    .as_ref()
                    .map(|pins| pins.contains(pin))
                    .map_err(Clone::clone)
            })
            .and_then(|follows| {
                if follows {
                    Ok(())
                } else {
                    Err(operator_pin(member.pin.as_deref().unwrap_or_default()))
                }
            });
            match decision {
                Ok(()) => Some(member),
                Err(error) => {
                    entries.push((member.id.to_owned(), Err(error)));
                    None
                }
            }
        })
        .collect();
    let history = compare_to_target(
        source,
        target,
        eligible.iter().filter_map(|m| m.revision.as_deref()),
    );
    let mut pending = Vec::new();
    for member in &eligible {
        // Older releases accepted a short prefix of the selected target as
        // already current. Other short IDs cannot prove downgrade safety.
        if member
            .revision
            .as_deref()
            .is_some_and(|old| target.starts_with(old))
        {
            entries.push((member.id.to_owned(), finish_current(member)));
            continue;
        }
        let guard = guard_replacement_with(&member.path, source, Some(target), |_, installed| {
            let history = history.as_ref().map_err(Clone::clone)?;
            history
                .get(installed)
                .ok_or_else(|| {
                    Error::invalid_argument(
                        "revision",
                        format!("Installed revision changed during the sweep: {installed}"),
                    )
                })?
                .as_ref()
                .map(|(_, ahead)| *ahead)
                .map_err(Clone::clone)
        });
        match guard {
            Ok(()) => pending.push(member),
            Err(error) => entries.push((member.id.to_owned(), Err(error))),
        }
    }
    entries.extend(refresh_pending(source, target, &pending));
    entries
}

fn refresh_pending(
    source: &str,
    target: &str,
    pending: &[&Member<'_>],
) -> Vec<(String, Result<UpdateResult>)> {
    if pending.is_empty() {
        return Vec::new();
    }
    let scratch = tempfile::tempdir().map_err(|error| Error::internal_io(error.to_string(), None));
    let checkout = scratch.as_ref().map_err(Clone::clone).and_then(|scratch| {
        let checkout = scratch.path().join("source");
        let ids: Vec<_> = pending.iter().map(|m| m.id).collect();
        let old: Vec<_> = pending
            .iter()
            .filter(|m| m.clean && !m.path.is_symlink())
            .filter_map(|m| m.revision.as_deref())
            .collect();
        super::sparse_clone::clone_with_history(source, &checkout, Some(target), &ids, &old)?;
        Ok(checkout)
    });
    let checkout = match checkout {
        Ok(path) => path,
        Err(error) => {
            return pending
                .iter()
                .map(|m| (m.id.to_owned(), Err(error.clone())))
                .collect()
        }
    };
    let target_tree = tree_entries(&checkout, target);
    let old_trees: HashMap<_, _> = pending
        .iter()
        .filter_map(|m| m.revision.as_deref())
        .filter(|rev| is_object_id(rev))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .map(|rev| (rev, tree_entries(&checkout, rev)))
        .collect();
    // Check every member before replacing any shared assets: an earlier
    // member's repair must not hide a change from another consumer.
    let unchanged: Vec<_> = pending
        .iter()
        .map(|member| {
            member.clean
                && !member.path.is_symlink()
                && member
                    .revision
                    .as_deref()
                    .and_then(|rev| old_trees.get(rev)?.as_ref())
                    .zip(target_tree.as_ref())
                    .is_some_and(|(old, new)| content_unchanged(member, &checkout, old, new))
        })
        .collect();
    pending
        .iter()
        .zip(unchanged)
        .map(|(member, unchanged)| {
            let result = (|| {
                let resolved = source_metadata::resolve_source_url(member.id)?;
                if unchanged {
                    // A no-op must durably advance the revision, or the next
                    // sweep will have to compare the same content again.
                    std::fs::write(member.path.join(".source-revision"), target).map_err(
                        |error| {
                            Error::internal_io(
                                error.to_string(),
                                Some("record converged extension revision".into()),
                            )
                        },
                    )?;
                    write_requested_source_ref(&member.path, None);
                } else {
                    replace_from_checkout(
                        member.id,
                        &member.path,
                        &resolved.url,
                        None,
                        Some(target.to_owned()),
                        &checkout,
                        true,
                    )?;
                }
                Ok(update_result(member, resolved, unchanged))
            })();
            (member.id.to_owned(), result)
        })
        .collect()
}

fn finish_current(member: &Member<'_>) -> Result<UpdateResult> {
    let resolved = source_metadata::resolve_source_url(member.id)?;
    Ok(update_result(member, resolved, true))
}

fn update_result(
    member: &Member<'_>,
    resolved: source_metadata::SourceMetadataResolution,
    unchanged: bool,
) -> UpdateResult {
    UpdateResult {
        extension_id: member.id.to_owned(),
        url: resolved.url,
        path: member.path.clone(),
        linked: false,
        source_path: None,
        git_root: None,
        source_update: ExtensionSourceUpdate {
            old_source_revision: member.revision.clone(),
            new_source_revision: read_source_revision_at(&member.path),
            update_note: unchanged
                .then(|| "Extension source is up to date (no content changes).".to_owned()),
            ..Default::default()
        },
        repaired_source_metadata: resolved.repair,
    }
}

type Tree = HashMap<String, String>;

fn tree_entries(checkout: &Path, revision: &str) -> Option<Tree> {
    // Keep the comparison local; missing old objects make the member changed.
    let output = git::run_git_complete_output_timeout(
        checkout,
        &["--no-lazy-fetch", "ls-tree", "-r", "-t", "-z", revision],
        "compare extension trees",
        EXTENSION_SOURCE_PREPARE_TIMEOUT,
        16 * 1024 * 1024,
    )
    .ok()?;
    let entries = std::str::from_utf8(&output.stdout).ok()?;
    entries
        .split_terminator('\0')
        .map(|entry| {
            let (object, path) = entry.split_once('\t')?;
            Some((path.to_owned(), object.to_owned()))
        })
        .collect()
}

fn content_unchanged(member: &Member<'_>, checkout: &Path, old: &Tree, new: &Tree) -> bool {
    // Standalone installs retain .git, so updating metadata alone cannot
    // advance the installed HEAD.
    if checkout.join(format!("{}.json", member.id)).is_file() {
        return false;
    }
    let Some(root) = extension_parent_root(checkout, member.id) else {
        return false;
    };
    let matches_tree = |path: &Path| {
        path.strip_prefix(checkout)
            .ok()
            .and_then(Path::to_str)
            .is_some_and(|key| old.get(key) == new.get(key))
    };
    let extension = root.join(member.id);
    let declaration = root.join(ROOT_MANIFEST);
    if !matches_tree(&extension)
        || !matches_tree(&declaration)
        || !matches_files(&extension, &member.path)
        || !matches_files(&declaration, &member.path.join(INSTALLED_ROOT_MANIFEST))
    {
        return false;
    }
    shared_assets_for_root(&root).into_iter().all(|asset| {
        let source = root.join(&asset);
        matches_tree(&source)
            && (!source.is_dir()
                || installed_shared_asset_target(&member.path, &asset)
                    .is_ok_and(|installed| matches_files(&source, &installed)))
    })
}

/// Compare source-owned files against the installed copy without treating
/// generated setup output or provenance as source files.
fn matches_files(source: &Path, installed: &Path) -> bool {
    let src = std::fs::symlink_metadata(source);
    let dst = std::fs::symlink_metadata(installed);
    match (src, dst) {
        (Err(a), Err(b)) => a.kind() == std::io::ErrorKind::NotFound && a.kind() == b.kind(),
        (Ok(a), Ok(b)) if a.file_type() == b.file_type() => {
            if a.is_symlink() {
                std::fs::read_link(source).ok().is_some_and(|target| {
                    std::fs::read_link(installed).is_ok_and(|other| target == other)
                })
            } else if a.is_dir() {
                std::fs::read_dir(source).is_ok_and(|mut entries| {
                    entries.all(|entry| {
                        entry
                            .is_ok_and(|e| matches_files(&e.path(), &installed.join(e.file_name())))
                    })
                })
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if a.permissions().mode() & 0o111 != b.permissions().mode() & 0o111 {
                        return false;
                    }
                }
                a.is_file()
                    && a.len() == b.len()
                    && std::fs::read(source).ok().is_some_and(|contents| {
                        std::fs::read(installed).is_ok_and(|other| contents == other)
                    })
            }
        }
        _ => false,
    }
}
