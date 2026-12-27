use super::*;

#[derive(Debug, Clone, Copy)]
pub(super) struct StorageMeasure {
    pub(super) logical_bytes: u64,
    pub(super) allocated_bytes: u64,
}

pub(super) fn path_storage_measure(path: &Path) -> Result<Option<StorageMeasure>> {
    path_storage_measure_inner(path, &mut HashSet::new())
}

fn path_storage_measure_inner(
    path: &Path,
    seen: &mut HashSet<(u64, u64)>,
) -> Result<Option<StorageMeasure>> {
    let Some(metadata) = read_existing(fs::symlink_metadata(path), || {
        format!("stat {}", path.display())
    })?
    else {
        return Ok(None);
    };
    if file_identity(&metadata).is_some_and(|identity| !seen.insert(identity)) {
        return Ok(Some(StorageMeasure {
            logical_bytes: 0,
            allocated_bytes: 0,
        }));
    }
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Ok(Some(StorageMeasure {
            logical_bytes: metadata.len(),
            allocated_bytes: allocated_bytes(&metadata),
        }));
    }
    let mut total = StorageMeasure {
        logical_bytes: 0,
        allocated_bytes: allocated_bytes(&metadata),
    };
    let Some(entries) = read_existing(fs::read_dir(path), || format!("read {}", path.display()))?
    else {
        return Ok(None);
    };
    for entry in entries {
        let Some(entry) = read_existing(entry, || format!("read entry in {}", path.display()))?
        else {
            continue;
        };
        let Some(measure) = path_storage_measure_inner(&entry.path(), seen)? else {
            continue;
        };
        total.logical_bytes = total.logical_bytes.saturating_add(measure.logical_bytes);
        total.allocated_bytes = total
            .allocated_bytes
            .saturating_add(measure.allocated_bytes);
    }
    Ok(Some(total))
}

#[cfg(unix)]
fn file_identity(metadata: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn file_identity(_metadata: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
fn allocated_bytes(metadata: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    if metadata.is_dir() || metadata.nlink() == 1 {
        metadata.blocks().saturating_mul(512)
    } else {
        0
    }
}

#[cfg(not(unix))]
fn allocated_bytes(metadata: &fs::Metadata) -> u64 {
    metadata.len()
}

pub(super) fn filesystem_available_bytes(path: &Path) -> Option<u64> {
    crate::observation::disk_budget::disk_budget(
        path.parent().unwrap_or(path),
        "temporary storage",
        "filesystem capacity is unavailable",
    )
    .available_bytes
}

pub(super) fn verified_reclaimed_bytes(
    before: Option<u64>,
    after: Option<u64>,
    allocated: u64,
) -> u64 {
    match (before, after) {
        (Some(before), Some(after)) => after.saturating_sub(before).min(allocated),
        _ => 0,
    }
}
