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
    if !is_product_extension_source(source) {
        return false;
    }
    running_release_revision()
        .is_some_and(|release| revision_precedes(source, installed, &release).unwrap_or(false))
}

/// Unpinned installs and legacy product release SHA pins follow the binary.
/// Keep named operator refs, even if they happen to name a product release.
/// Legacy metadata cannot distinguish a manually entered release SHA from an
/// automatically recorded one.
pub(super) fn follows_product_release(source: &str, requested: Option<&str>) -> Result<bool> {
    let Some(requested) = requested else {
        return Ok(true);
    };
    if !matches!(requested.len(), 40 | 64) || !requested.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(false);
    }
    let tags = git::run_git_with_env_timeout(
        Path::new("."),
        &["ls-remote", "--tags", "--", source, "refs/tags/v*"],
        "identify product release pins",
        &[],
        EXTENSION_SOURCE_PREPARE_TIMEOUT,
    )?;
    Ok(tags.lines().any(|line| {
        let Some((sha, tag)) = line.split_once('\t') else {
            return false;
        };
        sha.eq_ignore_ascii_case(requested)
            && tag.strip_prefix("refs/tags/v").is_some_and(|tag| {
                semver::Version::parse(tag.strip_suffix("^{}").unwrap_or(tag)).is_ok()
            })
    }))
}

pub(super) fn guard_replacement(path: &Path, source: &str, candidate: Option<&str>) -> Result<()> {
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
            refuse_downgrade(source, candidate, &installed)?;
        }
    }
    Ok(())
}

pub(super) fn refuse_downgrade(source: &str, older: &str, installed: &str) -> Result<()> {
    if revision_precedes(source, older, installed)? {
        return Err(Error::invalid_argument("ref", format!(
            "Refusing to replace installed revision {installed} with older revision {older}; request that revision explicitly with --ref"
        )));
    }
    Ok(())
}

fn revision_precedes(source: &str, older: &str, newer: &str) -> Result<bool> {
    if older == newer {
        return Ok(false);
    }
    // Extracted installs don't have history, and sparse clones are shallow.
    // Fetch commit history only, without checking out either revision.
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
    if older.len() == 64 {
        run(&["init", "--object-format=sha256"])?;
    } else {
        run(&["init"])?;
    }
    run(&[
        "fetch",
        "--no-tags",
        "--filter=tree:0",
        "--",
        source,
        older,
        newer,
    ])?;
    git::is_ancestor(&scratch.path().to_string_lossy(), older, newer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_test_support::git::run;

    #[test]
    fn legacy_release_sha_follows_the_binary_but_named_and_unreleased_pins_do_not() {
        let repo = tempfile::tempdir().unwrap();
        let path = repo.path();
        run(path, &["init"]);
        run(
            path,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "release",
            ],
        );
        let release = git::head_sha(path).unwrap();
        run(path, &["tag", "v1.0.0"]);
        run(
            path,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "development",
            ],
        );
        let development = git::head_sha(path).unwrap();
        let source = format!("file://{}", path.display());
        assert!(follows_product_release(&source, None).unwrap());
        assert!(follows_product_release(&source, Some(&release)).unwrap());
        assert!(!follows_product_release(&source, Some(&development)).unwrap());
        assert!(!follows_product_release(&source, Some("v1.0.0")).unwrap());
    }
}
