//! Immutable source snapshots, separate from prepared extension installs.
use super::*;
use homeboy_core::extension::lifecycle::materialize_extension_input;

#[derive(Default)]
pub(super) struct PinCounts {
    pub(super) current: usize,
    pub(super) cached: usize,
    pub(super) fetched: usize,
}

pub(super) enum StagedSource {
    Private(tempfile::TempDir),
    #[cfg(unix)]
    Cached(homeboy_core::engine::temp::SharedRuntimeCache),
}

impl StagedSource {
    pub(super) fn path(&self) -> PathBuf {
        match self {
            Self::Private(stage) => stage.path().to_owned(),
            #[cfg(unix)]
            Self::Cached(lease) => lease.path().join("source"),
        }
    }
}

pub(super) fn stage_private(
    destination: &Path,
    source: &AgentTaskGateExtensionSource,
) -> Result<StagedSource> {
    fs::create_dir_all(destination)?;
    let staged = tempfile::tempdir_in(destination)?;
    materialize_extension_input(
        staged.path(),
        &source.id,
        &source.source,
        source.revision.as_deref(),
    )?;
    Ok(StagedSource::Private(staged))
}

#[cfg(unix)]
pub(super) fn stage_pins<'a>(
    root: &Path,
    destination: &Path,
    sources: impl Iterator<Item = &'a AgentTaskGateExtensionSource>,
    counts: &mut PinCounts,
    cancelled: &dyn Fn() -> bool,
) -> Result<BTreeMap<String, Result<StagedSource>>> {
    use homeboy_core::extension::lifecycle::is_object_id;
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for source in sources {
        if let Some(commit) = source.revision.as_deref().filter(|rev| is_object_id(rev)) {
            groups
                .entry((source.source.as_str(), commit.to_ascii_lowercase()))
                .or_default()
                .push(source);
        }
    }
    let mut staged = BTreeMap::new();
    for ((url, commit), sources) in groups {
        stage_group(
            root,
            destination,
            (url, &commit),
            sources,
            &mut staged,
            counts,
            cancelled,
        )?;
    }
    Ok(staged)
}

#[cfg(unix)]
fn stage_group(
    root: &Path,
    destination: &Path,
    (url, commit): (&str, &str),
    sources: Vec<&AgentTaskGateExtensionSource>,
    staged: &mut BTreeMap<String, Result<StagedSource>>,
    counts: &mut PinCounts,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    use homeboy_core::engine::temp::SharedRuntimeCache;
    use homeboy_core::extension::lifecycle::{
        checkout_pinned_extension_source, materialize_checked_out_extension, slugify_id,
    };

    let check_cancelled = || {
        if cancelled() {
            Err(private_setup_cancelled())
        } else {
            Ok(())
        }
    };
    let mut missing = Vec::new();
    // The caller supplies pins in ID order. Every overlapping batch takes
    // locks in that order, and only holds them until source publication.
    for source in sources {
        let entry = (|| {
            slugify_id(&source.id)?;
            let key = serde_json::to_vec(&(url, commit, &source.id))
                .expect("serialize pinned source identity");
            let lease = SharedRuntimeCache::acquire_in_root(
                root,
                &format!("gate-pin-source-v1-{:x}", Sha256::digest(key)),
            )?;
            let builder = lock_builder(lease.path(), &check_cancelled)?;
            Ok((lease, builder))
        })();
        match entry {
            Ok((lease, _)) if lease.path().join("source").is_dir() => {
                counts.cached += 1;
                staged.insert(source.id.clone(), Ok(StagedSource::Cached(lease)));
            }
            Ok((lease, builder)) => missing.push((source, lease, builder)),
            Err(error) => {
                check_cancelled()?;
                staged.insert(source.id.clone(), Err(error));
            }
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let ids: Vec<_> = missing
        .iter()
        .map(|(source, _, _)| source.id.as_str())
        .collect();
    counts.fetched += ids.len();
    let checkout = (|| {
        fs::create_dir_all(destination)?;
        let scratch = tempfile::tempdir_in(destination)?;
        let tree = scratch.path().join("checkout");
        checkout_pinned_extension_source(&tree, url, commit, &ids, &check_cancelled)?;
        // Source entries contain files, not Git history or a promisor remote.
        fs::remove_dir_all(tree.join(".git"))?;
        Ok::<_, Error>(scratch)
    })();
    check_cancelled()?;
    for (source, lease, _builder) in missing {
        let published = match &checkout {
            Ok(scratch) => (|| {
                let stage = tempfile::tempdir_in(lease.path())?;
                materialize_checked_out_extension(
                    &scratch.path().join("checkout"),
                    stage.path(),
                    &source.id,
                    url,
                    commit,
                )?;
                check_cancelled()?;
                // The directory itself is the ready entry; no partial tree
                // or separate marker is ever visible under this name.
                fs::rename(stage.path(), lease.path().join("source"))?;
                Ok(StagedSource::Cached(lease))
            })(),
            Err(error) => Err(error.clone()),
        };
        check_cancelled()?;
        staged.insert(source.id.clone(), published);
    }
    Ok(())
}

#[cfg(unix)]
fn lock_builder(entry: &Path, check_cancelled: &dyn Fn() -> Result<()>) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .open(entry.join("build.lock"))?;
    loop {
        check_cancelled()?;
        if FileExt::try_lock_exclusive(&lock)? {
            return Ok(lock);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
