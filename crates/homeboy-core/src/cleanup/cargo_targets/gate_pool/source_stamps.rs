use super::*;
use std::collections::BTreeSet;

pub(in super::super) const SOURCE_STAMP: &str = ".homeboy-gate-source-stamp.json";
pub(in super::super) const PENDING_STAMP: &str = ".homeboy-gate-source-stamp.pending";

#[derive(Serialize, Deserialize)]
struct SourceStamp {
    digest: String,
    modified: SystemTime,
}

type SourceStamps = BTreeMap<PathBuf, SourceStamp>;

#[derive(Serialize, Deserialize)]
struct StampManifest {
    workspace: PathBuf,
    inputs: SourceStamps,
}

/// Only reuse a timestamp when the same path had the same bytes at the last
/// confirmed gate on this slot. A revert is a change too: the new timestamp
/// must be newer than Cargo artifacts built from the intervening version.
pub(super) fn prepare(workspace: &Path, slot: &Path) -> Result<bool> {
    let marker = slot.join(SOURCE_STAMP);
    let previous: Option<StampManifest> = fs::read(&marker)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    // Cargo can record absolute paths for inputs outside a package directory.
    // If the old checkout is still live, Cargo could silently check its copy
    // instead of ours. Use an isolated target rather than read that slot.
    // Keep the pending manifest on failure too: partial builds can write
    // fingerprints before the gate exits or is interrupted.
    let owner = previous
        .as_ref()
        .map(|stamp| stamp.workspace.clone())
        .or_else(|| {
            fs::read(slot.join(PENDING_STAMP)).ok().and_then(|bytes| {
                serde_json::from_slice::<StampManifest>(&bytes)
                    .ok()
                    .map(|stamp| stamp.workspace)
            })
        });
    if owner.is_some_and(|old| old != workspace && old.try_exists().unwrap_or(true)) {
        return Ok(false);
    }
    let Some(inputs) = source_inputs(workspace)? else {
        return Ok(false);
    };
    let previous = previous.map(|stamp| stamp.inputs).unwrap_or_default();
    // Invalidate the confirmed timestamps atomically, without dropping the
    // checkout identity even if we stop before writing the new manifest.
    match fs::rename(&marker, slot.join(PENDING_STAMP)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error, "invalidate gate source stamps")),
    }

    let now = SystemTime::now();
    let mut stamps = SourceStamps::new();
    for (path, digest) in inputs {
        let modified = previous
            .get(&path)
            .filter(|stamp| stamp.digest == digest)
            .map_or(now, |stamp| stamp.modified);
        let input = workspace.join(&path);
        let file = File::open(&input).map_err(|error| io_error(error, "open gate source input"))?;
        if file.metadata().and_then(|meta| meta.modified()).ok() != Some(modified) {
            file.set_modified(modified)
                .map_err(|error| io_error(error, "stamp gate source input"))?;
        }
        // Filesystems can round the requested time. Confirm against what
        // Cargo actually saw, including for a gate that edited then restored
        // the original bytes without restoring its timestamp.
        let modified = file
            .metadata()
            .and_then(|meta| meta.modified())
            .map_err(|error| io_error(error, "read gate source timestamp"))?;
        stamps.insert(path, SourceStamp { digest, modified });
    }
    let bytes = serde_json::to_vec(&StampManifest {
        workspace: workspace.to_path_buf(),
        inputs: stamps,
    })
    .map_err(|error| Error::internal_json(error.to_string(), None))?;
    let mut pending = tempfile::NamedTempFile::new_in(slot)
        .map_err(|error| io_error(error, "stage pending gate source stamps"))?;
    std::io::Write::write_all(&mut pending, &bytes)
        .map_err(|error| io_error(error, "write pending gate source stamps"))?;
    pending
        .persist(slot.join(PENDING_STAMP))
        .map_err(|error| io_error(error.error, "record pending gate source stamps"))?;
    Ok(true)
}

pub(in super::super) fn confirm(workspace: &Path, slot: &Path) -> Result<()> {
    let pending = slot.join(PENDING_STAMP);
    let bytes = fs::read(&pending).map_err(|error| io_error(error, "read pending gate stamps"))?;
    let manifest: StampManifest = serde_json::from_slice(&bytes)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    let stamps = manifest.inputs;
    if source_inputs(workspace)?.is_some_and(|inputs| {
        inputs.len() == stamps.len()
            && inputs.iter().all(|(path, digest)| {
                stamps.get(path).is_some_and(|stamp| {
                    stamp.digest == *digest
                        && fs::metadata(workspace.join(path))
                            .and_then(|meta| meta.modified())
                            .is_ok_and(|modified| modified == stamp.modified)
                })
            })
    }) {
        fs::rename(pending, slot.join(SOURCE_STAMP))
            .map_err(|error| io_error(error, "confirm gate source stamps"))?;
    }
    Ok(())
}

fn source_inputs(workspace: &Path) -> Result<Option<BTreeMap<PathBuf, String>>> {
    let paths = crate::git::run_git_bytes_with_env(
        workspace,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
        "list gate source inputs",
        &[],
    )?;
    let mut files = BTreeMap::new();
    let mut directories = BTreeMap::<PathBuf, BTreeSet<String>>::new();
    directories.entry(PathBuf::new()).or_default();
    for path in paths
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        // The manifest's paths must round-trip through JSON.
        let Ok(path) = std::str::from_utf8(path) else {
            return Ok(None);
        };
        let relative = Path::new(path);
        if files.contains_key(relative) {
            continue;
        }
        let input = workspace.join(relative);
        let meta = match fs::symlink_metadata(&input) {
            Ok(meta) => meta,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                continue
            }
            Err(error) => return Err(io_error(error, "inspect gate source input")),
        };
        // Do not stamp symlinks, submodules, or files shared with another
        // checkout. Cargo can follow them, but this slot cannot own their mtimes.
        if !meta.is_file() || input.canonicalize().ok().as_ref() != Some(&input) {
            return Ok(None);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() != 1 {
                return Ok(None);
            }
        }
        // Hash the bytes Cargo sees, not the blob Git might normalize through
        // attributes or a clean filter. Include the mode for build-script inputs.
        let digest = content_hash::sha256_file(&input)?;
        #[cfg(unix)]
        let digest = {
            use std::os::unix::fs::MetadataExt;
            format!("{}:{digest}", meta.mode())
        };
        files.insert(relative.to_path_buf(), digest);
        for child in relative.ancestors() {
            let Some(parent) = child.parent() else { break };
            directories
                .entry(parent.to_path_buf())
                .or_default()
                .insert(child.file_name().unwrap().to_string_lossy().into_owned());
        }
    }
    // Cargo build scripts may watch whole directories. Their recursive mtime
    // check notices a deletion only if the parent directory gets a new stamp.
    for (path, children) in directories {
        // Preserve Cargo's native directory mtime check wherever there are
        // ignored inputs (including Git metadata) outside this manifest.
        let entries = fs::read_dir(workspace.join(&path))
            .and_then(|entries| {
                entries
                    .map(|entry| entry.map(|entry| entry.file_name()))
                    .collect::<std::io::Result<BTreeSet<_>>>()
            })
            .map_err(|error| io_error(error, "list gate source directory"))?;
        if entries
            .iter()
            .any(|entry| !entry.to_str().is_some_and(|entry| children.contains(entry)))
        {
            continue;
        }
        let bytes = serde_json::to_vec(&children).expect("directory entries serialize");
        files.insert(path, format!("dir:{}", content_hash::sha256_hex(&bytes)));
    }
    Ok(Some(files))
}
