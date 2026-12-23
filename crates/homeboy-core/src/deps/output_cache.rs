//! Lockfile-keyed cache of a provider's declared install outputs.
//!
//! A fresh workspace pays a full `composer install` / `npm ci` even when the
//! same lockfile was installed a minute earlier. After a successful install the
//! declared outputs (`vendor/`, `node_modules/`) are saved under a key made of
//! the provider, install argv, declared outputs, platform, tool version, and the
//! contents of the provider's key files (lockfiles and manifests). A later
//! workspace whose key matches restores private outputs instead of reinstalling.
//! Prefer reflinks; on filesystems such as ext4, compress the cache publication
//! rather than writing a second expanded dependency tree.
use super::provider::DependencyProviderHydrationPlan;
use super::DependencyInstallOutputKind;
use fs4::fs_std::FileExt;
use homeboy_engine_primitives::phase_timing::PhaseTimer;
use std::fs::{self, File, OpenOptions};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const CACHE_SCHEMA: &str = "homeboy/dependency-output-cache/v2";
/// Keep an idle tree for a week.
const IDLE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Entries kept when the volume has room. The cache is shared by every
/// component on the host, and one monorepo hydrates a dozen or more package
/// roots per run: a bound smaller than that evicts each entry before the next
/// run can restore it, so nothing ever hits (#19412).
const MAX_ENTRIES: usize = 256;
/// Entries kept once the volume runs low on free space.
const LOW_SPACE_ENTRIES: usize = 8;
const LAST_USED: &str = ".last-used";

pub(super) struct OutputCache {
    entry: PathBuf,
    root: PathBuf,
    outputs: Vec<PathBuf>,
    optional: Vec<PathBuf>,
}

impl OutputCache {
    /// The cache slot for `plan`, or `None` when the plan cannot be keyed:
    /// no key files, no outputs, or an output outside the install root.
    pub(super) fn for_plan(
        plan: &DependencyProviderHydrationPlan,
        environment: &[(String, String)],
    ) -> Option<Self> {
        let outputs = output_paths(plan)?;
        let key_files = key_file_digests(plan)?;
        let runtime = match plan.provider_id.as_str() {
            "npm" | "pnpm" | "yarn" => Some(version("node", &plan.install.cwd, environment)?),
            "composer" | "wordpress" => Some(version("php", &plan.install.cwd, environment)?),
            _ => None,
        };
        let identity = serde_json::to_vec(&(
            CACHE_SCHEMA,
            &plan.provider_id,
            &plan.adapter_id,
            plan.install.argv(),
            plan.outputs
                .iter()
                .map(|output| (&output.path, output_kind(output.kind)))
                .collect::<Vec<_>>(),
            std::env::consts::OS,
            std::env::consts::ARCH,
            tool_version(plan, environment)?,
            runtime,
            key_files,
        ))
        .ok()?;
        let root = crate::paths::homeboy_data()
            .ok()?
            .join("controller-state/dependency-output-cache");
        Some(Self {
            entry: root.join(homeboy_engine_primitives::content_hash::sha256_hex(
                &identity,
            )),
            root,
            outputs,
            optional: optional_paths(plan),
        })
    }

    /// Serialize restore, install and publish across gate processes. Use a
    /// bounded set of stable lock inodes, independent of entry eviction.
    pub(super) fn lock(&self, should_stop: impl Fn() -> bool) -> Option<File> {
        let file = self.open_lock(&self.entry).ok()?;
        while !should_stop() {
            if file.try_lock_exclusive().ok()? {
                return Some(file);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        None
    }

    fn open_lock(&self, entry: &Path) -> std::io::Result<File> {
        let name = entry
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        // Interrupted publishers use the same lease as their destination.
        let digest = name.rsplit('-').next().unwrap_or_default();
        let bucket = digest
            .get(..2)
            .filter(|part| part.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or(std::io::ErrorKind::InvalidData)?;
        let locks = self.root.join(".locks");
        super::ensure_safe_download_cache_root(&self.root).map_err(std::io::Error::other)?;
        super::ensure_safe_download_cache_root(&locks).map_err(std::io::Error::other)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(locks.join(bucket))
    }

    /// Copy a saved install into `install_root`. Only a workspace that has
    /// none of the outputs yet is restored, so a partial install is never
    /// merged with a cached one.
    pub(super) fn restore(&self, install_root: &Path) -> bool {
        if is_expired(last_used(&self.entry)) {
            let _ = remove_path(&self.entry);
        }
        if !self.entry.is_dir() {
            return false;
        }
        let mut phase = PhaseTimer::current().into_guard(super::HYDRATION_CACHE_RESTORE_PHASE);
        let restored = restore_outputs(
            &self.entry.join("tree"),
            install_root,
            &self.outputs,
            &self.optional,
            Some(&self.entry),
        );
        phase.complete(!restored);
        if !restored {
            return false;
        }
        let _ = std::fs::write(self.entry.join(LAST_USED), b"");
        true
    }

    /// Save the outputs of a successful install. Best effort: a failure only
    /// means the next workspace installs normally.
    pub(super) fn publish(&self, install_root: &Path) {
        if self.entry.is_dir() || super::ensure_safe_download_cache_root(&self.root).is_err() {
            return;
        }
        let mut phase = PhaseTimer::current().into_guard(super::HYDRATION_CACHE_PUBLISH_PHASE);
        let staging = self.root.join(format!(
            ".staging-{}-{}",
            std::process::id(),
            self.entry
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        ));
        let _ = remove_path(&staging);
        let saved = std::fs::create_dir_all(&staging).is_ok()
            && self.outputs.iter().enumerate().all(|(index, output)| {
                if output
                    .ancestors()
                    .any(|part| install_root.join(part).is_symlink())
                {
                    return false;
                }
                let source = install_root.join(output);
                if self.optional.contains(output) && !source.is_dir() {
                    return !source.exists() && !source.is_symlink();
                }
                let target = staging.join("tree").join(output);
                target
                    .parent()
                    .is_some_and(|parent| std::fs::create_dir_all(parent).is_ok())
                    && save_output(&source, &target, &staging, index)
            })
            && std::fs::write(staging.join(LAST_USED), b"").is_ok()
            && std::fs::rename(&staging, &self.entry).is_ok();
        phase.complete(!saved);
        if !saved {
            let _ = remove_path(&staging);
        }
    }

    /// Opportunistic sweep, after dropping the current install's lease.
    pub(super) fn evict(&self) {
        let limit = match (
            fs4::available_space(&self.root),
            fs4::total_space(&self.root),
        ) {
            (Ok(available), Ok(total)) => entry_limit(available, total),
            _ => LOW_SPACE_ENTRIES,
        };
        self.evict_beyond(limit);
    }

    fn evict_beyond(&self, limit: usize) {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return;
        };
        let mut entries = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry.file_type().is_ok_and(|kind| kind.is_dir()) && entry.file_name() != ".locks"
            })
            .map(|entry| (last_used(&entry.path()), entry.path()))
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        for (index, (used, path)) in entries.into_iter().enumerate() {
            if index < limit && !is_expired(used) {
                continue;
            }
            if let Ok(lock) = self.open_lock(&path) {
                if matches!(lock.try_lock_exclusive(), Ok(true)) && used == last_used(&path) {
                    let _ = remove_path(&path);
                }
            }
        }
    }
}

pub(super) fn output_paths(plan: &DependencyProviderHydrationPlan) -> Option<Vec<PathBuf>> {
    if plan.outputs.is_empty() {
        return None;
    }
    plan.outputs
        .iter()
        .map(|output| {
            let path = PathBuf::from(&output.path);
            path.components()
                .all(|component| matches!(component, Component::Normal(_)))
                .then_some(path)
        })
        .collect()
}

pub(super) fn key_file_digests(
    plan: &DependencyProviderHydrationPlan,
) -> Option<Vec<(String, String)>> {
    if plan.cache_key_files.is_empty() {
        return None;
    }
    plan.cache_key_files
        .iter()
        .map(|path| {
            let name = path
                .strip_prefix(&plan.install.cwd)
                .ok()?
                .to_string_lossy()
                .into_owned();
            let digest = homeboy_engine_primitives::content_hash::sha256_file(path).ok()?;
            Some((name, digest))
        })
        .collect()
}

/// Do not merge with existing outputs or write through a symlinked parent.
pub(super) fn copy_outputs(
    source: &Path,
    target: &Path,
    outputs: &[PathBuf],
    optional: &[PathBuf],
) -> bool {
    restore_outputs(source, target, outputs, optional, None)
}

fn restore_outputs(
    source: &Path,
    target: &Path,
    outputs: &[PathBuf],
    optional: &[PathBuf],
    archive_entry: Option<&Path>,
) -> bool {
    if outputs.iter().any(|output| {
        target.join(output).symlink_metadata().is_ok()
            || output.ancestors().skip(1).any(|parent| {
                target
                    .join(parent)
                    .symlink_metadata()
                    .is_ok_and(|meta| meta.is_symlink())
            })
    }) {
        return false;
    }
    for (index, output) in outputs.iter().enumerate() {
        let tree = source.join(output);
        let archive = archive_entry
            .map(|entry| archive_path(entry, index))
            .filter(|archive| archive.is_file());
        if archive.is_none() && optional.contains(output) && !tree.exists() {
            continue;
        }
        let destination = target.join(output);
        let copied = destination
            .parent()
            .is_some_and(|parent| fs::create_dir_all(parent).is_ok())
            && if let Some(archive) = archive {
                unpack_output(&archive, &destination)
            } else {
                copy_preserving(&tree, &destination, false)
            };
        if !copied {
            for output in outputs {
                let _ = remove_path(&target.join(output));
            }
            return false;
        }
    }
    true
}

pub(super) fn optional_paths(plan: &DependencyProviderHydrationPlan) -> Vec<PathBuf> {
    plan.outputs
        .iter()
        .filter(|output| output.kind == DependencyInstallOutputKind::OptionalDirectory)
        .map(|output| PathBuf::from(&output.path))
        .collect()
}

/// Each entry holds a full dependency tree, so keep many only while at least a
/// quarter of the volume is free.
fn entry_limit(available: u64, total: u64) -> usize {
    if available >= total / 4 {
        MAX_ENTRIES
    } else {
        LOW_SPACE_ENTRIES
    }
}

fn last_used(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path.join(LAST_USED))
        .or_else(|_| fs::metadata(path))
        .and_then(|meta| meta.modified())
        .ok()
}

fn is_expired(used: Option<std::time::SystemTime>) -> bool {
    used.and_then(|time| time.elapsed().ok())
        .is_some_and(|age| age >= IDLE_TTL)
}

fn output_kind(kind: DependencyInstallOutputKind) -> &'static str {
    match kind {
        DependencyInstallOutputKind::Path => "path",
        DependencyInstallOutputKind::File => "file",
        DependencyInstallOutputKind::Directory => "directory",
        DependencyInstallOutputKind::OptionalDirectory => "optional_directory",
    }
}

/// The installing tool's `--version`, so a toolchain upgrade misses the cache.
/// A shell-wrapped install (`sh -c 'composer install'`) is keyed on the tool
/// it runs, not on the shell.
fn tool_version(
    plan: &DependencyProviderHydrationPlan,
    environment: &[(String, String)],
) -> Option<String> {
    let install = &plan.install;
    let tool = match install.args.as_slice() {
        [flag, script, ..] if flag == "-c" => script.split_whitespace().next()?.to_string(),
        _ => install.program.clone(),
    };
    let tool = match plan.provider_id.as_str() {
        "npm" | "pnpm" | "yarn" | "composer" => plan.provider_id.as_str(),
        "wordpress" => "composer",
        _ => &tool,
    };
    version(tool, &install.cwd, environment)
}

fn version(tool: &str, cwd: &Path, environment: &[(String, String)]) -> Option<String> {
    let output = Command::new(tool)
        .arg("--version")
        .current_dir(cwd)
        .envs(environment.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The name predates zstd archives. Keep it: a Homeboy that only knows gzip then
/// fails to unpack a zstd entry and reinstalls, instead of finding no archive
/// and treating an optional output as absent.
fn archive_path(entry: &Path, index: usize) -> PathBuf {
    entry.join(".archives").join(format!("{index}.tar.gz"))
}

fn save_output(source: &Path, target: &Path, entry: &Path, index: usize) -> bool {
    #[cfg(target_os = "linux")]
    if source.is_dir() && !source.is_symlink() {
        if copy_preserving(source, target, true) {
            return true;
        }
        if remove_path(target).is_err() {
            return false;
        }
        let archive = archive_path(entry, index);
        if archive
            .parent()
            .is_some_and(|parent| fs::create_dir_all(parent).is_ok())
            && pack_output(source, &archive)
        {
            return true;
        }
        if remove_path(&archive).is_err() {
            return false;
        }
    }
    let _ = (entry, index);
    copy_preserving(source, target, false)
}

/// Other workspaces wait on the lease while this runs, and single-threaded gzip
/// takes about 20 seconds on a large `node_modules`. zstd takes one or two at
/// the same size, so gzip is only for hosts without it.
#[cfg(target_os = "linux")]
fn pack_output(source: &Path, archive: &Path) -> bool {
    ["zstd -1 -T0", "gzip"]
        .iter()
        .any(|compressor| pack_with(compressor, source, archive))
}

#[cfg(target_os = "linux")]
fn pack_with(compressor: &str, source: &Path, archive: &Path) -> bool {
    quiet(
        Command::new("tar")
            .env_remove("TAR_OPTIONS")
            .arg("--use-compress-program")
            .arg(compressor)
            .arg("-cf")
            .arg(archive)
            .arg("-C")
            .arg(source)
            .arg("."),
    )
}

/// `tar` detects the archive's compression itself.
fn unpack_output(archive: &Path, destination: &Path) -> bool {
    let Some(parent) = destination.parent() else {
        return false;
    };
    let Ok(stage) = tempfile::tempdir_in(parent) else {
        return false;
    };
    quiet(
        Command::new("tar")
            .env_remove("TAR_OPTIONS")
            .arg("-xf")
            .arg(archive)
            .arg("-p")
            .arg("--no-same-owner")
            .arg("-C")
            .arg(stage.path()),
    ) && fs::rename(stage.path(), destination).is_ok()
}

/// Preserve symlinks, modes, and timestamps, but never link a gate's files to
/// the cache's inodes. A hardlink would allow mutations through either path.
fn copy_preserving(source: &Path, target: &Path, reflink_only: bool) -> bool {
    let mut command = Command::new("cp");
    if cfg!(target_os = "linux") {
        command.arg(if reflink_only {
            "--reflink=always"
        } else {
            "--reflink=auto"
        });
    }
    quiet(command.arg("-a").arg(source).arg(target))
}

fn quiet(command: &mut Command) -> bool {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[cfg(target_os = "linux")]
    #[test]
    fn compressed_cache_restore_keeps_private_outputs_and_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let entry = temp.path().join("cache");
        let archive = archive_path(&entry, 0);
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&workspace).unwrap();
        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        let payload = vec![b'a'; 1024 * 1024];
        fs::write(source.join("tool"), &payload).unwrap();
        fs::set_permissions(source.join("tool"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("tool", source.join("link")).unwrap();
        // A missing compressor must fail, so that packing falls back to gzip.
        assert!(!pack_with("homeboy-no-such-compressor", &source, &archive));
        assert!(pack_with("gzip", &source, &archive));
        assert!(unpack_output(&archive, &temp.path().join("from-gzip")));
        assert_eq!(
            fs::read(temp.path().join("from-gzip/tool")).unwrap(),
            payload
        );
        assert!(pack_output(&source, &archive));
        assert!(fs::metadata(&archive).unwrap().len() < 10 * 1024);

        let cache = OutputCache {
            root: temp.path().to_path_buf(),
            entry,
            outputs: vec!["vendor".into(), "optional".into()],
            optional: vec!["vendor".into(), "optional".into()],
        };
        fs::write(source.join("tool"), b"edited after publication").unwrap();
        assert!(cache.restore(&workspace));
        let tool = workspace.join("vendor/tool");
        assert_eq!(fs::read(&tool).unwrap(), payload);
        assert_eq!(
            fs::metadata(&tool).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::read_link(workspace.join("vendor/link")).unwrap(),
            Path::new("tool")
        );
        assert!(!workspace.join("optional").exists());
        fs::write(&tool, b"gate-local mutation").unwrap();
        assert!(
            !cache.restore(&workspace),
            "never overwrite existing outputs"
        );
        fs::remove_dir_all(workspace.join("vendor")).unwrap();
        assert!(cache.restore(&workspace));
        assert_eq!(fs::read(&tool).unwrap(), payload);
        fs::remove_dir_all(workspace.join("vendor")).unwrap();
        fs::write(&archive, b"corrupt").unwrap();
        assert!(!cache.restore(&workspace));
        assert_eq!(fs::read_dir(&workspace).unwrap().count(), 0);
    }

    #[test]
    fn eviction_keeps_a_monorepo_of_installs_until_the_volume_runs_low() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("dependency-output-cache");
        fs::create_dir(&root).unwrap();
        let now = std::time::SystemTime::now();
        let entries = (0..20_u64)
            .map(|age| {
                let entry = root.join(format!("{age:02x}").repeat(32));
                fs::create_dir(&entry).unwrap();
                File::create(entry.join(LAST_USED))
                    .unwrap()
                    .set_modified(now - Duration::from_secs(age * 60))
                    .unwrap();
                entry
            })
            .collect::<Vec<_>>();
        let cache = OutputCache {
            entry: entries[0].clone(),
            root,
            outputs: Vec::new(),
            optional: Vec::new(),
        };
        let kept = || entries.iter().filter(|entry| entry.is_dir()).count();

        cache.evict_beyond(entry_limit(25, 100));
        assert_eq!(kept(), entries.len());

        cache.evict_beyond(entry_limit(24, 100));
        assert_eq!(kept(), LOW_SPACE_ENTRIES);
        assert!(entries[..LOW_SPACE_ENTRIES]
            .iter()
            .all(|entry| entry.is_dir()));
    }

    #[test]
    fn lock_tightens_a_runner_owned_root_created_with_the_default_umask() {
        // Lab's root was created 0775 before the lock existed; refusing it
        // bypassed the cache on every install (#20431).
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("dependency-output-cache");
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o775)).unwrap();
        let cache = OutputCache {
            entry: root.join("ab".repeat(32)),
            root: root.clone(),
            outputs: Vec::new(),
            optional: Vec::new(),
        };
        assert!(cache.lock(|| false).is_some());
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}
