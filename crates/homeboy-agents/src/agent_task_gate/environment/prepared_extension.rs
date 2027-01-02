use super::*;
use homeboy_core::engine::temp::SharedRuntimeCache;
use homeboy_core::extension::invoke::{resolve_setup_timeout, EXTENSION_SETUP_TIMEOUT_ENV};
use homeboy_engine_primitives::{content_hash::sha256_file, local_files::write_file_atomic};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub(super) struct PreparedExtension {
    pub(super) home: PathBuf,
    pub(super) extensions: PathBuf,
    pub(super) reused: bool,
    pub(super) _lease: SharedRuntimeCache,
}

pub(super) fn prepare_extension(
    environment: &SelectedGateEnvironment,
    staged: &Path,
    id: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<PreparedExtension> {
    let source = staged.join(id);
    let manifest = homeboy_core::extension::catalog::load_extension_from_dir(&source)?;
    let runtime = manifest
        .runtime()
        .filter(|runtime| runtime.setup_command.is_some());
    let mut command = runtime
        .map(|_| private_extension_setup_command(id))
        .transpose()?;
    let mut setup_env = setup_environment(environment);
    let timeout_override = setup_env.remove(OsStr::new(EXTENSION_SETUP_TIMEOUT_ENV));
    let timeout = if let Some(runtime) = runtime {
        resolve_setup_timeout(runtime, timeout_override.as_deref().and_then(OsStr::to_str))?
    } else {
        Duration::from_secs(300)
    };

    let mut key = Sha256::default();
    hash_field(&mut key, b"homeboy/gate-prepared-extension/v1");
    for value in [id, std::env::consts::OS, std::env::consts::ARCH] {
        hash_field(&mut key, value.as_bytes());
    }
    hash_field(&mut key, &source_identity(&source)?);
    let assets = declared_assets(&source)?;
    hash_field(&mut key, &(assets.len() as u64).to_be_bytes());
    for (name, asset) in &assets {
        hash_field(&mut key, name.as_bytes());
        hash_field(&mut key, &source_identity(asset)?);
    }
    if command.is_some() {
        let executable = std::env::current_exe()?;
        for (name, value) in &setup_env {
            hash_field(&mut key, name.as_encoded_bytes());
            if name == "PATH" {
                hash_field(&mut key, &tool_path_identity(value, &executable));
            } else {
                hash_field(&mut key, value.as_encoded_bytes());
            }
        }
    }
    let key = format!("gate-prepared-extension-{:x}", key.finalize());
    let lease =
        SharedRuntimeCache::acquire_in_root(&environment.prepared_extension_cache_root, &key)?;
    let entry = lease.path().canonicalize()?;
    let home = entry.join("home");
    let config =
        homeboy_core::paths::homeboy_root_env_default_under_home("HOMEBOY_CONFIG_ROOT", &home)
            .expect("config default");
    let extensions = config.join("extensions");
    let marker = entry.join("ready");
    let _builder = lock_builder(&entry, timeout, cancelled)?;
    let reused = fs::read(&marker).is_ok_and(|bytes| bytes == key.as_bytes())
        && home.is_dir()
        && extensions.join(id).is_dir()
        && assets.values().all(|asset| {
            asset
                .strip_prefix(staged)
                .is_ok_and(|relative| extensions.join(relative).is_dir())
        });
    if !reused {
        remove_if_present(&marker, |path| fs::remove_file(path))?;
        // Rebuild the extension and sibling assets, but preserve HOME so the
        // setup command can resume a partially downloaded tool there.
        remove_if_present(&extensions, |path| fs::remove_dir_all(path))?;
        fs::create_dir_all(&extensions)?;
        homeboy_core::io::copy_tree(
            staged,
            &extensions,
            "refresh prepared extension source",
            homeboy_core::io::EntryPolicy::PreserveSymlinks,
        )?;
        if let Some(command) = command.take() {
            run_setup(
                command,
                setup_env,
                timeout,
                &home,
                &extensions,
                id,
                cancelled,
            )?;
        }
        write_file_atomic(&marker, key.as_bytes(), "publish prepared gate extension")?;
    }
    Ok(PreparedExtension {
        home,
        extensions,
        reused,
        _lease: lease,
    })
}

fn remove_if_present(path: &Path, remove: impl FnOnce(&Path) -> io::Result<()>) -> Result<()> {
    match remove(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn lock_builder(entry: &Path, timeout: Duration, cancelled: &dyn Fn() -> bool) -> Result<File> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .open(entry.join("build.lock"))?;
    let started = Instant::now();
    loop {
        if cancelled() {
            return Err(private_setup_cancelled());
        }
        if FileExt::try_lock_exclusive(&lock)? {
            return Ok(lock);
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(setup_timeout_error(timeout));
        }
        std::thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

// Key the actual setup environment, not the gate's per-run HOME or scratch
// paths. Writable tool caches are private even when a gate shares downloads.
const PRIVATE_SETUP_PATHS: &[(&str, &str)] = &[
    ("XDG_CONFIG_HOME", ".config"),
    ("XDG_CACHE_HOME", ".cache"),
    ("XDG_DATA_HOME", ".local/share"),
    ("XDG_STATE_HOME", ".local/state"),
    ("XDG_RUNTIME_DIR", ".run"),
    ("CARGO_HOME", ".cargo"),
    ("CARGO_TARGET_DIR", ".cargo-target"),
    ("RUSTUP_HOME", ".rustup"),
    ("COMPOSER_HOME", ".composer"),
    ("COMPOSER_CACHE_DIR", ".composer-cache"),
    ("npm_config_cache", ".npm"),
    ("npm_config_logs_dir", ".npm/_logs"),
    ("npm_config_userconfig", ".npmrc"),
    ("PIP_CACHE_DIR", ".cache/pip"),
    ("UV_CACHE_DIR", ".cache/uv"),
    ("GOCACHE", ".cache/go-build"),
    ("GOMODCACHE", "go/pkg/mod"),
    ("PLAYWRIGHT_BROWSERS_PATH", ".cache/ms-playwright"),
];

/// PATH without the directories that hold Homeboy itself. Each release runs
/// from its own directory, and a new release must not discard the entry.
fn tool_path_identity(path: &OsStr, executable: &Path) -> Vec<u8> {
    let mut identity = Vec::new();
    for directory in std::env::split_paths(path) {
        let holds_homeboy = executable
            .file_name()
            .is_some_and(|name| directory.join(name).is_file());
        if !holds_homeboy {
            identity.extend_from_slice(directory.as_os_str().as_encoded_bytes());
            identity.push(0);
        }
    }
    identity
}

fn setup_environment(environment: &SelectedGateEnvironment) -> BTreeMap<OsString, OsString> {
    let hydration = environment.hydration_environment();
    let mut values: BTreeMap<OsString, OsString> = if hydration.clear {
        BTreeMap::new()
    } else {
        std::env::vars_os().collect()
    };
    for name in hydration.remove {
        values.remove(OsStr::new(&name));
    }
    values.extend(
        hydration
            .set
            .into_iter()
            .map(|(name, value)| (name.into(), value.into())),
    );
    values.retain(|name, _| {
        let Some(name) = name.to_str() else {
            return true;
        };
        !PRIVATE_SETUP_PATHS
            .iter()
            .any(|(key, _)| name.eq_ignore_ascii_case(key))
            && !TMPDIR_ENV_VARS.contains(&name)
            && !homeboy_core::paths::HOMEBOY_ROOT_ENV_VARS.contains(&name)
            && !homeboy_core::runner_job_environment::is_runner_job_identity_env(name)
            && !COOK_SUPERVISOR_PRIVATE_ENV_VARS.contains(&name)
            && !matches!(
                name,
                "HOME"
                    | "BASH_ENV"
                    | "PWD"
                    | "OLDPWD"
                    | "SHLVL"
                    | "_"
                    | "HOMEBOY_RUNTIME_TMPDIR"
                    | "HOMEBOY_EXTENSION_SETUP_RESULT_FILE"
                    | "HOMEBOY_INVOCATION_RUNTIME_DIR"
                    | "HOMEBOY_RUN_DIR"
                    | "HOMEBOY_INVOCATION_ARTIFACT_DIR"
                    | "HOMEBOY_GATE_VERDICT_DATA_ROOT"
                    | homeboy_core::paths::DAEMON_STATE_DIR_ENV
                    | homeboy_core::observation::ACTIVE_RUN_ID_ENV
                    | homeboy_core::observation::LAB_OFFLOAD_METADATA_ENV
                    | homeboy_core::deps::PREPARED_DEPENDENCY_ROOTS_ENV
                    | homeboy_core::engine::temp::HOST_RUNTIME_TMPDIR_ENV
                    | homeboy_core::deps::DEPENDENCY_DOWNLOAD_CACHE_ROOT_ENV
            )
    });
    values
}

fn run_setup(
    mut command: Command,
    setup_env: BTreeMap<OsString, OsString>,
    timeout: Duration,
    home: &Path,
    extensions: &Path,
    id: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    command
        .env_clear()
        .envs(setup_env)
        .env("HOME", home)
        .env(EXTENSION_SETUP_TIMEOUT_ENV, timeout.as_secs().to_string())
        .current_dir(extensions.join(id))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in homeboy_core::paths::HOMEBOY_ROOT_ENV_VARS {
        let path = homeboy_core::paths::homeboy_root_env_default_under_home(name, home)
            .expect("in-home root");
        fs::create_dir_all(&path)?;
        command.env(name, path);
    }
    for (name, relative) in PRIVATE_SETUP_PATHS {
        command.env(name, home.join(relative));
    }
    let tmp = home.join("tmp");
    fs::create_dir_all(&tmp)?;
    for name in TMPDIR_ENV_VARS {
        command.env(name, &tmp);
    }
    run_private_extension_setup(command, timeout, extensions, cancelled)
}

fn hash_field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

fn source_identity(root: &Path) -> Result<[u8; 32]> {
    fn visit(hash: &mut Sha256, directory: &Path) -> Result<()> {
        let mut entries = fs::read_dir(directory)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_unstable_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let name = entry.file_name();
            if install_metadata(&name) {
                continue;
            }
            let metadata = entry.metadata()?;
            let path = entry.path();
            hash_field(hash, name.as_encoded_bytes());
            if metadata.is_symlink() {
                hash.update(b"l");
                hash_field(hash, fs::read_link(path)?.as_os_str().as_encoded_bytes());
            } else if metadata.is_dir() {
                hash.update(b"d");
                visit(hash, &path)?;
            } else if metadata.is_file() {
                hash.update(b"f");
                hash.update((metadata.permissions().mode() & 0o111).to_be_bytes());
                hash_field(hash, sha256_file(&path)?.as_ref());
            } else {
                return Err(Error::invalid_argument(
                    "extension",
                    "unsupported pinned source entry",
                ));
            }
        }
        hash.update(0u64.to_be_bytes());
        Ok(())
    }
    let mut hash = Sha256::default();
    visit(&mut hash, root)?;
    Ok(hash.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_path_identity_ignores_the_release_directory() {
        let root = tempfile::tempdir().unwrap();
        let path = |names: &[&str]| {
            std::env::join_paths(names.iter().map(|name| root.path().join(name))).unwrap()
        };
        for directory in ["release-1", "release-2", "tools"] {
            fs::create_dir(root.path().join(directory)).unwrap();
        }
        for release in ["release-1", "release-2"] {
            fs::write(root.path().join(release).join("homeboy"), "").unwrap();
        }
        let identity = |names: &[&str], release: &str| {
            tool_path_identity(&path(names), &root.path().join(release).join("homeboy"))
        };
        let first = identity(&["release-1", "tools"], "release-1");
        assert_eq!(first, identity(&["release-2", "tools"], "release-2"));
        assert_ne!(
            first,
            identity(&["release-1", "other", "tools"], "release-1")
        );
    }
}
