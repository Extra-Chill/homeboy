use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::{git, product_identity};
use homeboy_core::error::{Error, Result};

use super::{install_sources::same_extension_source, EXTENSION_SOURCE_PREPARE_TIMEOUT};

pub fn is_product_extension_source(source: &str) -> bool {
    same_extension_source(source, "https://github.com/Extra-Chill/homeboy")
}

pub(super) fn running_release_revision() -> Option<String> {
    product_identity::is_release_build()
        .then(|| product_identity::build_identity().git_commit)
        .flatten()
}

pub fn installed_precedes_running_release(source: &str, installed: &str) -> bool {
    installed_revisions_preceding_release([(source, installed)]).contains(installed)
}

/// Resolve installed status for a single report, grouping equivalent product
/// sources before fetching their shared history.
pub fn installed_revisions_preceding_release<'a>(
    installed: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> HashSet<&'a str> {
    let Some(target) = running_release_revision() else {
        return HashSet::new();
    };
    let mut installed = installed
        .into_iter()
        .filter(|(source, _)| is_product_extension_source(source));
    let Some((source, first)) = installed.next() else {
        return HashSet::new();
    };
    compare_to_target(
        source,
        &target,
        std::iter::once(first).chain(installed.map(|(_, revision)| revision)),
    )
    .unwrap_or_default()
    .into_iter()
    .filter_map(|(revision, relation)| matches!(relation, Ok((true, _))).then_some(revision))
    .collect()
}

/// Unpinned installs and legacy product release SHA pins follow the binary.
/// Keep named operator refs, even if they happen to name a product release.
/// Legacy metadata cannot distinguish a manually entered release SHA from an
/// automatically recorded one.
pub(super) fn follows_product_release_with(
    requested: Option<&str>,
    pins: impl FnOnce(&str) -> Result<bool>,
) -> Result<bool> {
    match requested {
        None => Ok(true),
        Some(requested) if is_object_id(requested) => pins(&requested.to_ascii_lowercase()),
        Some(_) => Ok(false),
    }
}

/// Whether the revision is a full Git object ID, not a branch or tag.
pub fn is_object_id(revision: &str) -> bool {
    matches!(revision.len(), 40 | 64) && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn release_pins(source: &str) -> Result<HashSet<String>> {
    let tags = git::run_git_with_env_timeout(
        Path::new("."),
        &["ls-remote", "--tags", "--", source, "refs/tags/v*"],
        "identify product release pins",
        &[],
        EXTENSION_SOURCE_PREPARE_TIMEOUT,
    )?;
    Ok(tags
        .lines()
        .filter_map(|line| {
            let (sha, tag) = line.split_once('\t')?;
            let version = tag.strip_prefix("refs/tags/v")?;
            semver::Version::parse(version.strip_suffix("^{}").unwrap_or(version)).ok()?;
            Some(sha.to_ascii_lowercase())
        })
        .collect())
}

pub(super) fn guard_replacement(path: &Path, source: &str, candidate: Option<&str>) -> Result<()> {
    guard_replacement_with(path, source, candidate, |candidate, installed| {
        compare_to_target(source, candidate, [installed])?[installed]
            .as_ref()
            .map(|relation| relation.1)
            .map_err(Clone::clone)
    })
}

pub(super) fn guard_replacement_with(
    path: &Path,
    source: &str,
    candidate: Option<&str>,
    compare: impl FnOnce(&str, &str) -> Result<bool>,
) -> Result<()> {
    let recorded = super::read_source_url(path)
        .or_else(|| git::remote_origin_url(path))
        .or_else(|| {
            let id = path.file_name()?.to_str()?;
            let manifest = crate::extension::catalog::read_manifest_json(id, path).ok()?;
            manifest["source_url"].as_str().map(str::to_owned)
        });
    if let (Some(candidate), Some(installed), Some(recorded)) =
        (candidate, super::read_source_revision_at(path), recorded)
    {
        if same_extension_source(source, &recorded) {
            if compare(candidate, &installed)? {
                return Err(Error::invalid_argument("ref", format!(
                    "Refusing to replace installed revision {installed} with older revision {candidate}; request that revision explicitly with --ref"
                )));
            }
        }
    }
    Ok(())
}

type RevisionComparisons<'a> = HashMap<&'a str, Result<(bool, bool)>>;

// Cover routine upgrades between recent releases without fetching years of history.
const RECENT_HISTORY: &str = "--shallow-since=3.weeks";

/// (Installed precedes target, target precedes installed). Both directions
/// share a scratch history; no trees or checkout are needed for the guard.
pub(super) fn compare_to_target<'a>(
    source: &str,
    target: &str,
    revisions: impl IntoIterator<Item = &'a str>,
) -> Result<RevisionComparisons<'a>> {
    if !is_object_id(target) {
        return Err(Error::invalid_argument(
            "revision",
            format!("Expected a full target object ID: {target}"),
        ));
    }
    let mut history = HashMap::new();
    let mut valid = std::collections::BTreeSet::new();
    for revision in revisions {
        if revision == target {
            history.insert(revision, Ok((false, false)));
        } else if is_object_id(revision) && revision.len() == target.len() {
            valid.insert(revision);
        } else {
            history.insert(
                revision,
                Err(Error::invalid_argument(
                    "revision",
                    format!(
                        "Cannot compare installed revision {revision}: expected a full object ID"
                    ),
                )),
            );
        }
    }
    if valid.is_empty() {
        return Ok(history);
    }
    let scratch =
        tempfile::tempdir().map_err(|error| Error::internal_io(error.to_string(), None))?;
    let run = |args: &[&str]| {
        git::run_git_with_env_timeout(
            scratch.path(),
            args,
            "compare extension revisions",
            &[],
            EXTENSION_SOURCE_PREPARE_TIMEOUT,
        )
    };
    if target.len() == 64 {
        run(&["init", "--object-format=sha256"])?;
    } else {
        run(&["init"])?;
    }
    let fetch = |revisions: &[&str], limit: Option<&str>| {
        let mut args = vec!["fetch", "--no-tags", "--filter=tree:0"];
        args.extend(limit);
        args.extend(["--", source]);
        // Keep the tips as negotiation refs so a follow-up fetch can reuse
        // the objects we already have rather than relying on FETCH_HEAD.
        let refs: Vec<_> = revisions
            .iter()
            .map(|sha| format!("{sha}:refs/compare/{sha}"))
            .collect();
        args.extend(refs.iter().map(String::as_str));
        run(&args)
    };
    let repo = scratch.path().to_string_lossy();
    let compare = |revision: &str| -> Result<(bool, bool)> {
        let behind = git::is_ancestor(&repo, revision, target)?;
        let ahead = !behind && git::is_ancestor(&repo, target, revision)?;
        Ok((behind, ahead))
    };
    let mut batch = vec![target];
    batch.extend(valid.iter().copied());
    if fetch(&batch, Some(RECENT_HISTORY)).is_ok() {
        valid.retain(|revision| match compare(revision) {
            // Shallow boundaries can hide ancestry, but cannot invent it.
            Ok(relation) if relation != (false, false) => {
                history.insert(*revision, Ok(relation));
                false
            }
            _ => true,
        });
        if valid.is_empty() {
            return Ok(history);
        }
        batch.truncate(1);
        batch.extend(valid.iter().copied());
    }

    // A date-limited fetch can fail for old or missing revisions, or on a
    // transport without shallow support. Fall back in the same repository.
    let fetch_full = |revisions: &[&str]| {
        let shallow = git::is_shallow_repository(scratch.path())?;
        fetch(revisions, shallow.then_some("--unshallow"))?;
        if shallow && git::is_shallow_repository(scratch.path())? {
            return Err(Error::invalid_argument(
                "revision",
                "Cannot compare extension revisions: source history remains shallow",
            ));
        }
        Ok(())
    };
    let retry_individually = fetch_full(&batch).is_err();
    if retry_individually {
        fetch_full(&[target])?;
    }
    for revision in valid {
        let comparison = (|| {
            if retry_individually {
                // A fetch of the target already supplies its ancestors. Only
                // retry objects not present after the failed batch.
                if run(&["cat-file", "-e", &format!("{revision}^{{commit}}")]).is_err() {
                    fetch_full(&[revision])?;
                }
            }
            compare(revision)
        })()
        .map_err(|error: Error| {
            Error::invalid_argument(
                "revision",
                format!(
                    "Cannot compare installed revision {revision} against {target}: {}",
                    error.attributed_message()
                ),
            )
        });
        history.insert(revision, comparison);
    }
    Ok(history)
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_test_support::git::run;

    fn follows_product_release(source: &str, requested: Option<&str>) -> Result<bool> {
        follows_product_release_with(requested, |pin| Ok(release_pins(source)?.contains(pin)))
    }

    #[test]
    fn legacy_release_sha_follows_the_binary_but_named_and_unreleased_pins_do_not() {
        let repo = homeboy_test_support::git::repo();
        let path = repo.path();
        run(path, &["commit", "--allow-empty", "-m", "release"]);
        let release = git::head_sha(path).unwrap();
        run(path, &["tag", "v1.0.0"]);
        run(path, &["commit", "--allow-empty", "-m", "development"]);
        let development = git::head_sha(path).unwrap();
        let source = format!("file://{}", path.display());
        assert!(follows_product_release(&source, None).unwrap());
        assert!(follows_product_release(&source, Some(&release)).unwrap());
        assert!(!follows_product_release(&source, Some(&development)).unwrap());
        assert!(!follows_product_release(&source, Some("v1.0.0")).unwrap());
    }
}
