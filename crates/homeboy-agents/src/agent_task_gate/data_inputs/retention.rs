//! Digest leases live beside the entries, never inside a path we detach.
use super::{fs, Path, PathBuf, Result};
use fs4::fs_std::FileExt;
use serde::Serialize;
use std::time::{Duration, SystemTime};

pub const PROVIDER_EVIDENCE_STORE: &str = "provider-evidence";

/// Serialize publication (including verification on reuse) with expiry.
pub fn lock_evidence(entry: &Path) -> std::io::Result<fs::File> {
    let bucket = entry.parent().unwrap();
    ensure_evidence_store(bucket.parent().unwrap())?;
    Ok(lock(entry, true, false)?.unwrap())
}

/// Hold a shared lease from before creating a staging copy until it is gone.
/// The sweep tries the exclusive side without waiting; publishers can stage in
/// parallel, and the single bucket lock needs no per-copy lock cleanup.
pub fn lock_evidence_staging(staging: &Path) -> std::io::Result<fs::File> {
    let bucket = staging.parent().unwrap();
    ensure_evidence_store(bucket.parent().unwrap())?;
    Ok(lock(bucket, false, false)?.unwrap())
}

fn ensure_evidence_store(store: &Path) -> std::io::Result<()> {
    fs::create_dir_all(store.parent().unwrap())?;
    create_real_directory(store)
}

fn evidence_stamp(path: &Path) -> PathBuf {
    path.parent()
        .unwrap()
        .join(".last-use")
        .join(path.file_name().unwrap())
}

/// Keep bookkeeping outside the directory the Cook reads.
pub fn stamp_evidence(entry: &Path) -> std::io::Result<()> {
    let stamp = evidence_stamp(entry);
    let dir = stamp.parent().unwrap();
    create_real_directory(dir)?;
    tempfile::NamedTempFile::new_in(dir)?.persist(stamp)?;
    Ok(())
}

pub(super) fn lock(
    parent: &Path,
    exclusive: bool,
    nonblocking: bool,
) -> std::io::Result<Option<fs::File>> {
    let bucket = parent.parent().unwrap();
    let locks = bucket.join(".locks");
    fs::create_dir_all(bucket.parent().unwrap())?;
    create_real_directory(bucket)?;
    create_real_directory(&locks)?;
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(locks.join(parent.file_name().unwrap()))?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other(
            "retention lock is not a regular file",
        ));
    }
    if nonblocking {
        if !FileExt::try_lock_exclusive(&file)? {
            return Ok(None);
        }
    } else if exclusive {
        FileExt::lock_exclusive(&file)?;
    } else {
        FileExt::lock_shared(&file)?;
    }
    Ok(Some(file))
}

pub(super) fn stamp(parent: &Path) -> std::io::Result<()> {
    // Reuse the runner's completion marker. Replace it atomically, including
    // when several readers stamp at once, rather than following a stale link.
    tempfile::Builder::new()
        .prefix(".staging-")
        .tempfile_in(parent)?
        .persist(parent.join("input.complete"))?;
    Ok(())
}

#[derive(Default, Serialize)]
pub struct SweepPage {
    pub candidate_count: usize,
    pub applied_count: usize,
    pub skipped_count: usize,
    pub failures: Vec<String>,
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_evidence_root: Option<PathBuf>,
    #[serde(skip)]
    paused: bool,
}

/// Sweep locally hosted stores in stable (bucket, entry) order. Interrupted
/// gate staging lives inside a digest; provider evidence roots use a separate
/// staging bucket and keep last-use stamps outside their published entries.
pub fn sweep(
    gate_roots: &[PathBuf],
    evidence_root: Option<&Path>,
    days: i64,
    apply: bool,
    limit: usize,
    cursor: Option<&str>,
    deadline: Option<SystemTime>,
) -> Result<SweepPage> {
    let now = SystemTime::now();
    let cutoff = now.checked_sub(Duration::from_secs(
        (days.max(1) as u64).saturating_mul(86_400),
    ));
    let mut buckets = Vec::new();
    for root in gate_roots {
        if Some(root.as_path()) == evidence_root || !real_directory(root)? {
            continue;
        }
        add_buckets(&mut buckets, root, EntryKind::GateInput);
        let fixtures = root.join("provider-fixtures");
        if real_directory(&fixtures)? {
            add_buckets(&mut buckets, &fixtures, EntryKind::GateInput);
        }
    }
    if let Some(root) = evidence_root {
        if real_directory(root)? {
            add_buckets(&mut buckets, root, EntryKind::Evidence);
            buckets.push((root.join("staging"), EntryKind::EvidenceStaging));
        }
    }
    buckets.sort_by(|(a, _), (b, _)| a.cmp(b));
    buckets.dedup();
    let mut page = SweepPage {
        provider_evidence_root: evidence_root.map(Path::to_path_buf),
        ..SweepPage::default()
    };
    let mut after = cursor.map(str::to_owned);
    let mut inspected = 0;
    for (bucket, kind) in buckets {
        let bucket_key = bucket.to_string_lossy();
        if after
            .as_deref()
            .and_then(|key| key.rsplit_once('\n'))
            .is_some_and(|(previous, _)| bucket_key.as_ref() < previous)
        {
            continue;
        }
        let after_name = after.as_deref().and_then(|key| {
            let (previous, name) = key.rsplit_once('\n')?;
            (previous == bucket_key).then_some(name)
        });
        for name in homeboy_core::cleanup::entry_names_after(&bucket, after_name)? {
            if !(name.starts_with("~expired-")
                || match kind {
                    EntryKind::EvidenceStaging => name.starts_with("evidence-"),
                    _ => is_digest(&name),
                })
            {
                continue;
            }
            let key = format!("{bucket_key}\n{name}");
            if inspected >= limit || deadline.is_some_and(|end| SystemTime::now() >= end) {
                page.next_cursor = Some(after.unwrap_or_default());
                return Ok(page);
            }
            inspected += 1;
            let path = bucket.join(&name);
            if let Err(error) = sweep_entry(&path, kind, cutoff, apply, deadline, &mut page) {
                page.skipped_count += 1;
                page.failures.push(format!("{}: {error}", path.display()));
            }
            if page.paused {
                page.next_cursor = Some(after.unwrap_or_default());
                return Ok(page);
            }
            after = Some(key);
        }
    }
    Ok(page)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    GateInput,
    Evidence,
    EvidenceStaging,
}

fn add_buckets(buckets: &mut Vec<(PathBuf, EntryKind)>, store: &Path, kind: EntryKind) {
    buckets.extend([(store.join("files"), kind), (store.join("trees"), kind)]);
}

fn create_real_directory(path: &Path) -> std::io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error)
            if error.kind() == std::io::ErrorKind::AlreadyExists && real_directory(path)? =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn is_digest(name: &str) -> bool {
    homeboy_engine_primitives::content_hash::is_sha256_hex(name)
}

fn real_directory(path: &Path) -> std::io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn sweep_entry(
    path: &Path,
    kind: EntryKind,
    cutoff: Option<SystemTime>,
    apply: bool,
    deadline: Option<SystemTime>,
    page: &mut SweepPage,
) -> std::io::Result<()> {
    if path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("~expired-")
    {
        return reclaim(path, apply, deadline, page);
    }
    let leased_path = if kind == EntryKind::EvidenceStaging {
        path.parent().unwrap()
    } else {
        path
    };
    let locks = leased_path.parent().unwrap().join(".locks");
    let lock_path = locks.join(leased_path.file_name().unwrap());
    let lease = if apply
        || !matches!(fs::symlink_metadata(lock_path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        let Some(lease) = lock(leased_path, true, true)? else {
            page.skipped_count += 1;
            return Ok(());
        };
        Some(lease)
    } else {
        // Dry run can inventory a legacy entry without creating a lock file.
        None
    };
    if kind != EntryKind::EvidenceStaging && !real_directory(path)? {
        return Ok(());
    }
    let (last_use, missing) = match kind {
        EntryKind::GateInput => last_use(path),
        EntryKind::Evidence => (evidence_last_use(path)?, false),
        EntryKind::EvidenceStaging => (modified(path), false),
    };
    if missing
        || last_use
            .zip(cutoff)
            .is_some_and(|(used, cutoff)| used < cutoff)
    {
        if !apply {
            page.candidate_count += 1;
            return Ok(());
        }
        if kind == EntryKind::Evidence {
            let stamp = evidence_stamp(path);
            if real_directory(stamp.parent().unwrap())? {
                match fs::remove_file(stamp) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
        let detached = path.with_file_name(format!("~expired-{}", uuid::Uuid::new_v4()));
        fs::rename(path, &detached)?;
        drop(lease);
        return reclaim(&detached, true, deadline, page);
    }
    if kind != EntryKind::GateInput {
        return Ok(());
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        if is_staging(&name) {
            reclaim(&entry.path(), apply, deadline, page)?;
        }
        if deadline.is_some_and(|end| SystemTime::now() >= end) {
            page.paused = true;
            break;
        }
    }
    Ok(())
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::symlink_metadata(path).ok()?.modified().ok()
}

fn evidence_last_use(path: &Path) -> std::io::Result<Option<SystemTime>> {
    let stamp = evidence_stamp(path);
    if real_directory(stamp.parent().unwrap())? {
        match fs::symlink_metadata(stamp) {
            Ok(meta) if meta.is_file() => return Ok(meta.modified().ok()),
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(modified(path))
}

fn last_use(path: &Path) -> (Option<SystemTime>, bool) {
    let input = path.join("input");
    let last_use = match fs::symlink_metadata(path.join("input.complete")) {
        Ok(meta) if meta.is_file() => meta.modified().ok(),
        // Legacy snapshots had no stamp on the controller. Their sealed
        // input's mtime is the last use we can establish on those builds.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::symlink_metadata(&input)
            .ok()
            .filter(|meta| meta.is_dir() || meta.is_file())
            .and_then(|meta| meta.modified().ok()),
        _ => None,
    };
    let missing = matches!(fs::symlink_metadata(&input), Err(error) if error.kind() == std::io::ErrorKind::NotFound);
    (last_use, missing)
}

fn is_staging(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.starts_with(".staging-") || name.starts_with(".tmp"))
}

fn reclaim(
    path: &Path,
    apply: bool,
    deadline: Option<SystemTime>,
    page: &mut SweepPage,
) -> std::io::Result<()> {
    page.candidate_count += 1;
    if apply {
        if remove(path, deadline)? {
            page.applied_count += 1;
        } else {
            page.paused = true;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn remove(path: &Path, deadline: Option<SystemTime>) -> std::io::Result<bool> {
    use std::time::Instant;
    let deadline = match deadline {
        Some(end) => {
            let Ok(remaining) = end.duration_since(SystemTime::now()) else {
                return Ok(false);
            };
            Instant::now().checked_add(remaining)
        }
        None => None,
    };
    homeboy_core::cleanup::tree_removal::remove_detached_entry(path, deadline)
}

#[cfg(not(unix))]
fn remove(path: &Path, deadline: Option<SystemTime>) -> std::io::Result<bool> {
    if deadline.is_some_and(|end| SystemTime::now() >= end) {
        return Ok(false);
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    if meta.is_dir() {
        let mut perms = meta.permissions();
        perms.set_readonly(false);
        fs::set_permissions(path, perms)?;
        for child in fs::read_dir(path)? {
            if !remove(&child?.path(), deadline)? {
                return Ok(false);
            }
        }
        fs::remove_dir(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(true)
}
