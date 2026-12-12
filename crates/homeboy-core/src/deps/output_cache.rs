//! Lockfile-keyed cache of a provider's declared install outputs.
//!
//! A fresh workspace pays a full `composer install` / `npm ci` even when the
//! same lockfile was installed a minute earlier. After a successful install the
//! declared outputs (`vendor/`, `node_modules/`) are saved under a key made of
//! the provider, install argv, declared outputs, platform, tool version, and the
//! contents of the provider's key files (lockfiles and manifests). A later
//! workspace whose key matches restores that copy instead of reinstalling.
use super::provider::DependencyProviderHydrationPlan;
use super::DependencyInstallOutputKind;
use fs4::fs_std::FileExt;
use std::fs::{self, File, OpenOptions};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const CACHE_SCHEMA: &str = "homeboy/dependency-output-cache/v1";
/// Keep an idle tree for a week. Retain the existing count bound as well,
/// since each entry contains a full dependency tree.
const IDLE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_ENTRIES: usize = 8;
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
        if !self.entry.is_dir()
            || !copy_outputs(&self.entry, install_root, &self.outputs, &self.optional)
        {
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
            && self.outputs.iter().all(|output| {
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
                let target = staging.join(output);
                target
                    .parent()
                    .is_some_and(|parent| std::fs::create_dir_all(parent).is_ok())
                    && copy_preserving(&source, &target)
            })
            && std::fs::write(staging.join(LAST_USED), b"").is_ok()
            && std::fs::rename(&staging, &self.entry).is_ok();
        if !saved {
            let _ = remove_path(&staging);
        }
    }

    /// Opportunistic sweep, after dropping the current install's lease.
    pub(super) fn evict(&self) {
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
            if index < MAX_ENTRIES && !is_expired(used) {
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
    for output in outputs {
        if optional.contains(output) && !source.join(output).exists() {
            continue;
        }
        let destination = target.join(output);
        let copied = destination
            .parent()
            .is_some_and(|parent| fs::create_dir_all(parent).is_ok())
            && copy_preserving(&source.join(output), &destination);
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

/// Copy a tree keeping symlinks, modes, and timestamps (`node_modules/.bin`
/// and pnpm's layout are symlinks).
fn copy_preserving(source: &Path, target: &Path) -> bool {
    let mut command = Command::new("cp");
    #[cfg(target_os = "linux")]
    command.arg("--reflink=auto");
    command
        .arg("-a")
        .arg(source)
        .arg(target)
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
