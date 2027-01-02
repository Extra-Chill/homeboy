use super::*;
use homeboy_core::extension::lifecycle::shared_assets_for_extension_source;
use std::io;

impl AgentTaskGateUnprovisionedExtension {
    pub(super) fn new(
        id: &str,
        source: Option<&AgentTaskGateExtensionSource>,
        reason: Option<String>,
    ) -> Self {
        let policy = homeboy_core::redaction::RedactionPolicy::default();
        let redact = |text: &str| policy.redact_embedded_urls(&policy.redact_string(text));
        Self {
            id: id.into(),
            provision_command: redact(&AgentTaskGateExtensionSource::provision_command(id, source)),
            reason: reason.map(|reason| redact(&reason)),
        }
    }

    pub(in super::super) fn diagnostic(&self) -> String {
        let provision = format!(
            "`{}` (provision with `{}`)",
            self.id, self.provision_command
        );
        match &self.reason {
            Some(reason) => format!("{provision}: {reason}"),
            None => provision,
        }
    }
}

/// Attach provisioning details only when a capability error names an omitted
/// extension; unrelated command failures keep their original diagnosis.
pub(in super::super) fn missing_extension_diagnostic(
    diagnostic: &str,
    missing: &[AgentTaskGateUnprovisionedExtension],
) -> Option<String> {
    if !diagnostic.contains("manifest(s) could not be read:")
        && !diagnostic.contains("has no linked extensions that provide")
        && !diagnostic.contains("no linked extensions provide")
        && !diagnostic.contains("could not be read from the v1 catalog")
    {
        return None;
    }
    let failures = missing
        .iter()
        .filter(|extension| {
            diagnostic
                .split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '_')))
                .any(|word| word == extension.id)
        })
        .map(AgentTaskGateUnprovisionedExtension::diagnostic)
        .collect::<Vec<_>>();
    (!failures.is_empty()).then(|| format!("{MISSING_GATE_EXTENSIONS}(s) {}", failures.join(", ")))
}

pub(super) fn same_installed_source(pinned: &Path, host: &Path) -> Result<bool> {
    if !same_source_tree(pinned, host)? {
        return Ok(false);
    }
    let pinned_assets = shared_assets_for_extension_source(pinned)?;
    let host_assets: BTreeMap<_, _> = shared_assets_for_extension_source(host)?
        .into_iter()
        .collect();
    if pinned_assets.len() != host_assets.len() {
        return Ok(false);
    }
    for (name, asset) in pinned_assets {
        let Some(host_asset) = host_assets.get(&name) else {
            return Ok(false);
        };
        if !same_source_tree(&asset, host_asset)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn install_metadata(name: &std::ffi::OsStr) -> bool {
    name == ".git"
        || name == ".homeboy-extension-root.json"
        || name == ".homeboy-shared-asset-manifest.json"
        || name.as_encoded_bytes().starts_with(b".source-")
}

// The roots themselves may be installed links. Inside each tree compare links
// as links, without following them. Setup directories are ignored only if
// absent from the pin: any tracked content there still has to match.
fn same_source_tree(pinned: &Path, host: &Path) -> Result<bool> {
    use homeboy_engine_primitives::content_hash::sha256_file;

    for entry in fs::read_dir(pinned)? {
        let entry = entry?;
        let name = entry.file_name();
        if install_metadata(&name) {
            continue;
        }
        let expected = entry.path();
        let actual = host.join(name);
        let expected_meta = entry.metadata()?;
        let actual_meta = match fs::symlink_metadata(&actual) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        if expected_meta.file_type() != actual_meta.file_type() {
            return Ok(false);
        }
        let same = if expected_meta.is_dir() {
            same_source_tree(&expected, &actual)?
        } else if expected_meta.is_symlink() {
            fs::read_link(expected)? == fs::read_link(actual)?
        } else if expected_meta.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if expected_meta.permissions().mode() & 0o111
                    != actual_meta.permissions().mode() & 0o111
                {
                    return Ok(false);
                }
            }
            expected_meta.len() == actual_meta.len()
                && sha256_file(&expected)? == sha256_file(&actual)?
        } else {
            false
        };
        if !same {
            return Ok(false);
        }
    }
    for entry in fs::read_dir(host)? {
        let entry = entry?;
        let name = entry.file_name();
        // The Composer installer leaves its synchronization lock in the
        // extension root. Like dependency directories, it isn't source.
        if install_metadata(&name)
            || (name == ".composer-install.lock" && entry.file_type()?.is_file())
            || ((name == "vendor" || name == "node_modules") && entry.file_type()?.is_dir())
        {
            continue;
        }
        match fs::symlink_metadata(pinned.join(name)) {
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

pub(super) fn declared_assets(source: &Path) -> Result<BTreeMap<String, PathBuf>> {
    Ok(shared_assets_for_extension_source(source)?
        .into_iter()
        .collect())
}

pub(super) fn place_pinned_extension(
    source: &Path,
    destination: &Path,
    id: &str,
    place: impl Fn(&Path, &Path) -> Result<()>,
) -> Result<()> {
    let mut placements = Vec::new();
    for (name, asset) in declared_assets(source)? {
        // A root extension carries its own internal assets with it.
        if asset.starts_with(source) {
            continue;
        }
        let target = destination.join(&name);
        // Do not write through a link or overwrite a shared asset already
        // selected by a different private or explicit input.
        if target
            .ancestors()
            .skip(1)
            .take_while(|parent| *parent != destination)
            .any(Path::is_symlink)
        {
            return Err(Error::invalid_argument(
                "shared_assets",
                format!("shared asset '{name}' has a linked parent"),
            ));
        }
        if fs::symlink_metadata(&target).is_ok() {
            if !same_source_tree(&asset, &target)? {
                return Err(Error::invalid_argument(
                    "shared_assets",
                    format!("shared asset '{name}' conflicts with another gate extension input"),
                ));
            }
        } else {
            placements.push((asset, target));
        }
    }
    let extension_target = destination.join(id);
    if fs::symlink_metadata(&extension_target).is_ok() {
        return Err(Error::invalid_argument(
            "shared_assets",
            "pinned extension overlaps another gate extension input",
        ));
    }
    for (asset, target) in placements {
        fs::create_dir_all(target.parent().expect("shared asset parent"))?;
        place(&asset, &target)?;
    }
    place(source, &extension_target)
}

#[cfg(unix)]
pub(super) fn private_extension_setup_command(id: &str) -> Result<Command> {
    #[cfg(test)]
    if let Some(path) = TEST_SETUP_BINARY.with_borrow(Clone::clone) {
        let mut command = Command::new(path);
        command.args(["extension", "setup", id, "--placement", "local"]);
        return Ok(command);
    }
    let mut command = Command::new(std::env::current_exe()?);
    command.args(["extension", "setup", id, "--placement", "local"]);
    Ok(command)
}

#[cfg(test)]
thread_local! {
    pub(in super::super) static TEST_SETUP_BINARY: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(unix)]
pub(super) fn setup_timeout_error(timeout: Duration) -> Error {
    Error::new(
        homeboy_core::ErrorCode::ExtensionSetupTimeout,
        format!("setup timed out after {} s", timeout.as_secs()),
        json!({}),
    )
}

#[cfg(unix)]
pub(super) fn private_setup_cancelled() -> Error {
    Error::new(
        homeboy_core::ErrorCode::InternalIoError,
        "gate cancelled during extension provisioning",
        json!({"gate_disposition": "cancelled", "stage": "extension_provisioning"}),
    )
}

#[cfg(unix)]
pub(super) fn run_private_extension_setup(
    mut process: Command,
    timeout: Duration,
    extensions: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    use homeboy_core::engine::command;
    use homeboy_core::transport_json::bounded_redacted;

    // The CLI supervises the setup shell and records its actual exit code and
    // stderr in a sidecar (the CLI exit itself need not be the shell's exit).
    let result_dir = tempfile::tempdir_in(extensions)?;
    let result_path = result_dir.path().join("setup.json");
    process.env("HOMEBOY_EXTENSION_SETUP_RESULT_FILE", &result_path);
    let mut owner = command::ExecutionOwner::spawn(&mut process)?;
    let result = command::wait_with_bounded_output_supervised_owned(
        &mut owner,
        16 * 1024,
        timeout,
        timeout,
        cancelled,
        |_, _| Ok(()),
    )?;
    let diagnostic: serde_json::Value = fs::read(result_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    if result.termination == command::SupervisedCommandTermination::TimedOut
        || diagnostic["status"] == "timeout"
    {
        return Err(setup_timeout_error(timeout));
    }
    if result.termination == command::SupervisedCommandTermination::Cancelled {
        return Err(private_setup_cancelled());
    }
    if result.output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&result.output.stderr);
    let stdout = String::from_utf8_lossy(&result.output.stdout);
    let tail = diagnostic["stderr_tail"]
        .as_str()
        .filter(|tail| !tail.trim().is_empty())
        .map(|tail| text_tail(tail, 5))
        .unwrap_or_else(|| probe_failure_text(&stderr, &stdout));
    let status = diagnostic["exit_code"]
        .as_i64()
        .map(|code| format!("exit code {code}"))
        .or_else(|| {
            result
                .output
                .status
                .code()
                .map(|code| format!("exit code {code}"))
        })
        .unwrap_or_else(|| result.output.status.to_string());
    Err(Error::new(
        homeboy_core::ErrorCode::InternalIoError,
        format!(
            "setup failed with {status}: {}",
            bounded_redacted(&tail, 4096)
        ),
        json!({}),
    ))
}
