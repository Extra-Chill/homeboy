use homeboy_core::error::posix_quote_arg;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use homeboy_core::component::{Component, VersionTarget};
use homeboy_core::engine::hooks::{self, HookFailureMode};
use homeboy_core::engine::shell;
use homeboy_core::engine::template::{render_map, TemplateVars};
use homeboy_core::paths as base_path;
use homeboy_core::project::Project;
use homeboy_core::server::SshClient;
use homeboy_extension_contract::manifest_toolchain_config::DeployOverride;
use homeboy_extension_contract::HookEvent;
use homeboy_extension_contract::{
    DeployArchiveInstallPolicy, DeployVerification, ExtensionManifest,
};
use homeboy_version::version;

use super::path_roots::resolve_effective_remote_path;

const REMOTE_VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct RemoteVersionProbeFailure {
    pub component_id: String,
    pub diagnostic: String,
}

#[derive(Debug, Default)]
pub struct RemoteVersionProbeResult {
    pub versions: HashMap<String, String>,
    pub failures: Vec<RemoteVersionProbeFailure>,
}

/// Detect if a component's artifact is a CLI binary matching the currently
/// running process name. Used to print a post-deploy hint for self-deploy.
pub(super) fn is_self_deploy(component: &Component) -> bool {
    let artifact_pattern = match component.build_artifact.as_ref() {
        Some(p) => p,
        None => return false,
    };

    let artifact_name = Path::new(artifact_pattern)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");

    let exe_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));

    match exe_name {
        Some(name) => name == artifact_name,
        None => false,
    }
}

/// For self-deploy components, check if the currently installed binary is newer
/// than the build artifact. Returns the installed binary path if it should be
/// preferred, or None to keep using the build artifact.
///
/// This handles the upgrade-then-deploy scenario: `homeboy upgrade` installs a
/// new binary to e.g. /usr/local/bin/homeboy, but the build artifact at
/// target/release/homeboy is still the old version. Without this check,
/// a shared release deployment would push the stale build artifact to every target.
pub(super) fn prefer_installed_binary(build_artifact: &Path) -> Option<std::path::PathBuf> {
    let exe_path = std::env::current_exe().ok()?;

    // Don't redirect if they're the same file
    if exe_path == build_artifact {
        return None;
    }

    let exe_mtime = exe_path.metadata().ok()?.modified().ok()?;
    let art_mtime = build_artifact.metadata().ok()?.modified().ok()?;

    if exe_mtime > art_mtime {
        homeboy_core::log_status!(
            "deploy",
            "Installed binary ({}) is newer than build artifact ({}) — deploying installed binary",
            exe_path.display(),
            build_artifact.display()
        );
        Some(exe_path)
    } else {
        None
    }
}

pub(crate) fn fetch_remote_versions_for_project(
    components: &[Component],
    project: Option<&Project>,
    base_path: &str,
    client: &SshClient,
) -> RemoteVersionProbeResult {
    fetch_remote_versions_for_project_bounded(
        components,
        project,
        base_path,
        client,
        crate::parallel::remote_probe_concurrency(),
    )
}

/// Probe every component's installed version with bounded concurrency.
///
/// Each component's probe is independent and read-only, so the per-component
/// SSH round trips overlap. Results are merged in component order, so the
/// returned versions and failure list are identical to a serial probe.
fn fetch_remote_versions_for_project_bounded(
    components: &[Component],
    project: Option<&Project>,
    base_path: &str,
    client: &SshClient,
    max_concurrency: usize,
) -> RemoteVersionProbeResult {
    let per_component =
        crate::parallel::map_bounded(components.iter().collect(), max_concurrency, |component| {
            let mut result = RemoteVersionProbeResult::default();
            // Try standard version-file approach first
            let version =
                fetch_version_from_file(component, project, base_path, client, &mut result)
                    // Fallback: for CLI binaries (has build_artifact, no remote_path),
                    // try running the binary with --version on the remote server.
                    .or_else(|| {
                        if component.deploy_config().is_command_deploy() {
                            return None;
                        }
                        fetch_version_from_binary(component, client, &mut result)
                    });
            (component, version, result)
        });

    let mut result = RemoteVersionProbeResult::default();
    for (component, version, partial) in per_component {
        result.failures.extend(partial.failures);
        if let Some(version) = version {
            result.versions.insert(component.id.clone(), version);
        }
    }
    result
}

pub(crate) fn fetch_remote_versions_for_project_with_deadline(
    components: &[Component],
    project: Option<&Project>,
    base_path: &str,
    client: &SshClient,
    deadline: std::time::Instant,
) -> RemoteVersionProbeResult {
    let mut result = RemoteVersionProbeResult::default();
    for component in components {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            result.failures.push(RemoteVersionProbeFailure {
                component_id: component.id.clone(),
                diagnostic: "project status deadline exhausted before remote version probe"
                    .to_string(),
            });
            continue;
        };
        let timeout = remaining.min(REMOTE_VERSION_PROBE_TIMEOUT);
        if let Some(version) = fetch_version_from_file_with_timeout(
            component,
            project,
            base_path,
            client,
            &mut result,
            timeout,
        ) {
            result.versions.insert(component.id.clone(), version);
            continue;
        }
        if component.deploy_config().is_command_deploy() {
            continue;
        }
        if let Some(version) =
            fetch_version_from_binary_with_timeout(component, client, &mut result, timeout)
        {
            result.versions.insert(component.id.clone(), version);
        }
    }
    result
}

/// Try to fetch version by reading a version file on the remote server.
fn fetch_version_from_file(
    component: &Component,
    project: Option<&Project>,
    base_path: &str,
    client: &SshClient,
    result: &mut RemoteVersionProbeResult,
) -> Option<String> {
    let version_targets = component.version_targets.as_ref()?;

    let remote_dir = match project {
        Some(project) => resolve_effective_remote_path(project, component, base_path).ok()?,
        None => base_path::join_remote_path(Some(base_path), &component.remote_path).ok()?,
    };

    for target in version_targets {
        for remote_file in remote_version_file_candidates(target) {
            let remote_path = base_path::join_remote_child(None, &remote_dir, &remote_file).ok()?;
            let pattern = target.pattern.as_deref();

            if client.is_local {
                if let Ok(content) = fs::read_to_string(&remote_path) {
                    if let Some(version) = parse_component_version(&content, pattern, &remote_file)
                    {
                        return Some(version);
                    }
                }

                continue;
            }

            let output = client.execute_with_timeout(
                &format!("cat -- {} 2>/dev/null", posix_quote_arg(&remote_path)),
                REMOTE_VERSION_PROBE_TIMEOUT,
            );
            if output.timed_out {
                result.failures.push(RemoteVersionProbeFailure {
                    component_id: component.id.clone(),
                    diagnostic: format!(
                        "remote version probe timed out after {}s while reading {}",
                        REMOTE_VERSION_PROBE_TIMEOUT.as_secs(),
                        remote_path
                    ),
                });
                return None;
            }
            if output.success {
                if let Some(version) =
                    parse_component_version(&output.stdout, pattern, &remote_file)
                {
                    return Some(version);
                }
            }
        }
    }

    None
}

fn fetch_version_from_file_with_timeout(
    component: &Component,
    project: Option<&Project>,
    base_path: &str,
    client: &SshClient,
    result: &mut RemoteVersionProbeResult,
    timeout: Duration,
) -> Option<String> {
    let version_targets = component.version_targets.as_ref()?;
    let remote_dir = match project {
        Some(project) => resolve_effective_remote_path(project, component, base_path).ok()?,
        None => base_path::join_remote_path(Some(base_path), &component.remote_path).ok()?,
    };
    for target in version_targets {
        for remote_file in remote_version_file_candidates(target) {
            let remote_path = base_path::join_remote_child(None, &remote_dir, &remote_file).ok()?;
            if client.is_local {
                if let Ok(content) = fs::read_to_string(&remote_path) {
                    if let Some(version) =
                        parse_component_version(&content, target.pattern.as_deref(), &remote_file)
                    {
                        return Some(version);
                    }
                }
                continue;
            }
            let output = client.execute_with_timeout(
                &format!("cat -- {} 2>/dev/null", posix_quote_arg(&remote_path)),
                timeout,
            );
            if output.timed_out {
                result.failures.push(RemoteVersionProbeFailure {
                    component_id: component.id.clone(),
                    diagnostic: format!(
                        "remote version probe timed out after {}ms while reading {}",
                        timeout.as_millis(),
                        remote_path
                    ),
                });
                return None;
            }
            if output.success {
                if let Some(version) =
                    parse_component_version(&output.stdout, target.pattern.as_deref(), &remote_file)
                {
                    return Some(version);
                }
            }
        }
    }
    None
}

fn remote_version_file_candidates(target: &VersionTarget) -> Vec<String> {
    let mut candidates = vec![target.file.clone()];
    if let Some(file_name) = Path::new(&target.file)
        .file_name()
        .and_then(|name| name.to_str())
    {
        if file_name != target.file {
            candidates.push(file_name.to_string());
        }
    }

    candidates
}

/// Try to fetch version by running `<binary> --version` on the remote server.
///
/// This handles CLI binary components (like homeboy itself) that are installed
/// as executables without a parseable version file on the remote server.
fn fetch_version_from_binary(
    component: &Component,
    client: &SshClient,
    result: &mut RemoteVersionProbeResult,
) -> Option<String> {
    let artifact = component.build_artifact.as_ref()?;

    // Extract binary name from build_artifact path (e.g., "target/release/homeboy" → "homeboy")
    let binary_name = Path::new(artifact).file_name()?.to_str()?;

    // Try common install locations
    let candidates = [
        format!("/usr/local/bin/{}", binary_name),
        format!("/usr/bin/{}", binary_name),
        binary_name.to_string(), // Relies on PATH
    ];

    for candidate in &candidates {
        let output = client.execute_with_timeout(
            &format!("{} --version 2>/dev/null", shell::quote_path(candidate)),
            REMOTE_VERSION_PROBE_TIMEOUT,
        );
        if output.timed_out {
            result.failures.push(RemoteVersionProbeFailure {
                component_id: component.id.clone(),
                diagnostic: format!(
                    "remote binary version probe timed out after {}s for {}",
                    REMOTE_VERSION_PROBE_TIMEOUT.as_secs(),
                    candidate
                ),
            });
            return None;
        }
        if output.success {
            let stdout = output.stdout.trim();
            // Parse "binary_name X.Y.Z" or just "X.Y.Z"
            if let Some(ver) = parse_cli_version_output(stdout) {
                return Some(ver);
            }
        }
    }

    None
}

fn fetch_version_from_binary_with_timeout(
    component: &Component,
    client: &SshClient,
    result: &mut RemoteVersionProbeResult,
    timeout: Duration,
) -> Option<String> {
    let artifact = component.build_artifact.as_ref()?;
    let binary = Path::new(artifact).file_name()?.to_str()?;
    for candidate in [
        format!("/usr/local/bin/{binary}"),
        format!("/usr/bin/{binary}"),
        binary.to_string(),
    ] {
        let output = client.execute_with_timeout(
            &format!("{} --version 2>/dev/null", shell::quote_path(&candidate)),
            timeout,
        );
        if output.timed_out {
            result.failures.push(RemoteVersionProbeFailure {
                component_id: component.id.clone(),
                diagnostic: format!(
                    "remote binary version probe timed out after {}ms for {}",
                    timeout.as_millis(),
                    candidate
                ),
            });
            return None;
        }
        if output.success {
            if let Some(version) = parse_cli_version_output(output.stdout.trim()) {
                return Some(version);
            }
        }
    }
    None
}

/// Parse version from CLI `--version` output.
///
/// Handles common formats:
/// - "homeboy 0.71.1"
/// - "v0.71.1"
/// - "0.71.1"
fn parse_cli_version_output(output: &str) -> Option<String> {
    // Try "name X.Y.Z" pattern (e.g., "homeboy 0.71.1")
    let re = regex::Regex::new(r"(\d+\.\d+\.\d+)").ok()?;
    re.find(output).map(|m| m.as_str().to_string())
}

/// Parse version from content using pattern or extension defaults.
fn parse_component_version(content: &str, pattern: Option<&str>, filename: &str) -> Option<String> {
    let pattern_str = match pattern {
        Some(p) => p.replace("\\\\", "\\"),
        None => version::default_pattern_for_file(filename)?,
    };

    version::parse_version(content, &pattern_str)
}

/// Find deploy verification config from extensions.
pub(super) fn find_deploy_verification(target_path: &str) -> Option<DeployVerification> {
    for extension in homeboy_core::extension::catalog::load_all_extensions().unwrap_or_default() {
        for verification in extension.deploy_verifications() {
            if target_path.contains(&verification.path_pattern) {
                return Some(verification.clone());
            }
        }
        for policy in extension.deploy_archive_installs() {
            if target_path.contains(&policy.path_pattern) {
                return archive_install_verification(policy);
            }
        }
    }
    None
}

pub(crate) struct InstallOverride {
    pub(crate) config: DeployOverride,
    pub(crate) extension: ExtensionManifest,
    pub(crate) archive: Option<DeployArchiveInstallPolicy>,
}

/// Find deploy override config from extensions without contacting the target.
pub(super) fn find_deploy_override(target_path: &str) -> Option<InstallOverride> {
    for extension in homeboy_core::extension::catalog::load_all_extensions().unwrap_or_default() {
        for override_config in extension.deploy_overrides() {
            if target_path.contains(&override_config.path_pattern) {
                return Some(InstallOverride {
                    config: override_config.clone(),
                    extension,
                    archive: None,
                });
            }
        }
        for policy in extension.deploy_archive_installs() {
            if target_path.contains(&policy.path_pattern) {
                let policy = policy.clone();
                return Some(InstallOverride {
                    config: archive_install_override(&policy),
                    extension,
                    archive: Some(policy),
                });
            }
        }
    }
    None
}

/// Resolve the target's install override once, before choosing batch or single apply.
pub(crate) fn resolve_install_override(
    component: &Component,
    project: &Project,
    target: &str,
    base_path: &str,
    client: &SshClient,
) -> Option<InstallOverride> {
    if matches!(
        component.deploy_strategy.as_deref(),
        Some("git" | "file" | "command")
    ) {
        return None;
    }
    let mut install = find_deploy_override(target)?;
    if let Some(policy) = install.archive.as_mut() {
        let required_setting = policy
            .release_layout
            .as_ref()
            .and_then(|layout| layout.requires_component_setting.as_deref());
        let explicitly_enabled = required_setting.is_some_and(|key| {
            component
                .extensions
                .as_ref()
                .and_then(|extensions| extensions.get(&install.extension.id))
                .and_then(|extension| extension.settings.get(key))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        });
        if required_setting.is_some() && !explicitly_enabled {
            policy.release_layout = None;
            install.config = archive_install_override(policy);
        }
        // An explicit opt-in must fail closed rather than select direct install.
        if let Some(probe) = policy
            .direct_install_probe_command
            .as_deref()
            .filter(|_| !explicitly_enabled)
        {
            let vars =
                install_runtime_vars(component, project, target, base_path, &install.extension);
            let command = format!(
                "target={}\n{}",
                posix_quote_arg(target),
                render_map(probe, &vars)
            );
            if client.execute(&command).success {
                policy.release_layout = None;
                policy.after_switch_command = None;
                install.config = archive_install_override(policy);
                homeboy_core::log_status!("deploy", "{}: direct directory install", component.id);
            }
        }
    }
    Some(install)
}

pub(crate) fn install_runtime_vars(
    component: &Component,
    project: &Project,
    target: &str,
    base_path: &str,
    extension: &ExtensionManifest,
) -> HashMap<String, String> {
    let cli = component
        .cli_path
        .as_deref()
        .or_else(|| {
            extension
                .cli
                .as_ref()
                .and_then(|cli| cli.default_cli_path.as_deref())
        })
        .unwrap_or("wp");
    deploy_override_template_vars(
        "",
        "",
        target,
        Some(base_path),
        cli,
        project.domain.as_deref(),
    )
}

/// `renameat2(AT_FDCWD, a, AT_FDCWD, b, RENAME_EXCHANGE)` via python3/ctypes.
///
/// Embedded in the generated archive-install command as the second
/// atomic-exchange mechanism (after `mv --exchange`, which only exists in GNU
/// coreutils >= 9.5). Kept to a single line with no single quotes and no
/// braces so it survives `posix_quote_arg` single-quote embedding and the
/// Rust `format!` template. It exits 0 only when the kernel swapped the two
/// paths in one syscall; every other outcome (python3 missing, pre-2.28 glibc
/// without the `renameat2` symbol, filesystem without RENAME_EXCHANGE support)
/// exits non-zero so the generated script falls back to the two-rename flow.
pub(crate) const RENAMEAT2_EXCHANGE_PY: &str = "import ctypes, sys; libc = ctypes.CDLL(None, use_errno=True); f = libc.renameat2; f.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint]; f.restype = ctypes.c_int; sys.exit(0 if f(-100, sys.argv[1].encode(), -100, sys.argv[2].encode(), 2) == 0 else 1)";

pub(crate) fn archive_install_override(policy: &DeployArchiveInstallPolicy) -> DeployOverride {
    archive_install(policy, None)
}

/// Generate the ordinary install or just its non-live staging phase.
pub(super) fn archive_install(
    policy: &DeployArchiveInstallPolicy,
    batch: Option<(&str, &str)>,
) -> DeployOverride {
    let root_check = if policy.root_must_match_target_basename {
        " && target_slug=$(basename \"$target\") && if [ \"$zip_root\" != \"$target_slug\" ]; then echo \"ERROR: archive root $zip_root does not match target basename $target_slug\" && exit 1; fi"
    } else {
        ""
    };
    let exchange_py = posix_quote_arg(RENAMEAT2_EXCHANGE_PY);
    // Newline-delimited subshell supports heredocs and scopes `exit`.
    // Cache refresh remains best-effort, like post:deploy.
    let after_switch = policy.after_switch_command.as_deref().unwrap_or(":");

    // Robust, filesystem-portable install/replace flow.
    //
    // Why not `mv` from the staging dir (e.g. /tmp) into the target? On some
    // sandboxed/managed filesystems (notably WP Cloud) `/tmp` lives on a
    // different filesystem than the deploy target. A cross-device `mv` falls
    // back to a recursive copy that tries to preserve permissions/metadata for
    // every file. For plugins containing deep nested Node package trees
    // (node_modules, vendor sub-packages with thousands of small files and
    // symlinks) that copy fails with "Operation not permitted" or even a
    // seccomp "Bad system call" abort. See issue #3027.
    //
    // Instead we stage extraction into a temp dir that sits *adjacent* to the
    // target (same parent directory => same filesystem). Every subsequent
    // `mv` / exchange (staged tree <-> target, existing target -> backup,
    // restore on failure) is then a single intra-filesystem rename(2): O(1),
    // no recursion, no per-file metadata copies, regardless of how deep the
    // directory tree is.
    //
    // When the target already exists, the swap itself is atomic where the
    // platform allows it (issue #13569): `renameat2(RENAME_EXCHANGE)` swaps
    // the staged tree and the live target in one syscall, so concurrent
    // each individual path lookup sees an installed tree, never an absent
    // target. Multiple lookups in one request can still straddle the exchange
    // and mix releases (#18365). Capability is probed at install
    // time, in the generated script, because the deploy host's toolchain —
    // not homeboy's build host — decides what is available:
    //   1. `mv -T --exchange` (GNU coreutils >= 9.5; `-T` keeps mv from
    //      treating the directory destination as a parent to move into)
    //   2. python3 ctypes call to `renameat2` (glibc >= 2.28 / musl)
    //   3. Fallback: the two-rename flow (target -> backup, staged -> target).
    //      The backup renames stay same-filesystem, O(1), and restorable, but
    //      the target path is briefly absent between them — this is the
    //      pre-#13569 behavior, kept only for hosts with neither mechanism.
    // After a successful exchange the extracted path holds the old tree,
    // so the staging EXIT trap also handles that backup.
    //
    // Flow:
    //   1. Resolve + validate the archive root directory name.
    //   2. Create an adjacent temp dir and extract the artifact into it.
    //   3. Locate the extracted root inside the temp dir.
    //   4. If the target exists: atomic exchange (with two-rename fallback).
    //      If it does not (first install): plain same-filesystem rename.
    //   5. On fallback-install failure, restore the backup.
    //   6. On success, refresh runtime caches inline, then attempt backup
    //      cleanup without changing the install exit status. This narrows
    //      stale-bytecode exposure but does not isolate in-flight requests
    //      from the new tree.
    //
    // With an opt-in `release_layout` (#18365), steps 4-6 are replaced when
    // the extension precondition passes: the staged tree becomes a new
    // versioned release directory and the target becomes a symlink flipped
    // by one rename(2) (first deploy over a real directory migrates it with
    // the same atomic exchange). See `release_layout.rs`. Any reason the
    // layout cannot be used fails the deploy; it never falls back in place.
    let prelude = format!(
        "target=\"{{{{targetDir}}}}\" \
&& parent=\"{{{{targetParentDir}}}}\" \
&& zip_root=$(unzip -Z1 \"{{{{stagingArtifact}}}}\" | awk -F/ 'NF && $1 != \"\" {{ print $1; exit }}') \
&& if [ -z \"$zip_root\" ]; then echo 'ERROR: Could not determine archive root directory' && exit 1; fi{root_check} \
&& mkdir -p \"$parent\" \
&& staged=$(mktemp -d \"{{{{targetAdjacentTempPattern}}}}\") || {{ echo 'ERROR: could not create adjacent staging dir' && exit 1; }} \
&& discard_release= \
&& backup=\"$target.homeboy-bak.$$\" \
&& remove_backup=0 \
&& trap cleanup_archive_install EXIT \
&& if ! unzip -oq \"{{{{stagingArtifact}}}}\" -d \"$staged\"; then echo 'ERROR: archive extraction failed' && exit 1; fi \
&& extracted=\"$staged/$zip_root\" \
&& if [ ! -d \"$extracted\" ]; then echo \"ERROR: expected directory $zip_root not found in archive\" && exit 1; fi"
    );
    // Preserve the publication status in the EXIT trap. Let the next steps
    // verify the live tree even if foreign permissions prevented removal.
    let cleanup_helper = format!(
        r#"remove_install_leftover() {{
    if ! rm -rf -- "${{1:?}}" 2>/dev/null; then
        printf '\n{warn}%s\n' "Could not remove archive install leftover $1; ask a server administrator to remove this exact path after checking the live target."
    fi
}}
cleanup_archive_install() {{
    if [ "$remove_backup" = 1 ]; then remove_install_leftover "$backup"; fi
    remove_install_leftover "$staged"
    if [ -n "$discard_release" ]; then
        remove_install_leftover "$discard_release"
        rmdir "$release_base" "$release_root" 2>/dev/null || true
    fi
}}
"#,
        warn = super::install_script::WARN_MARKER,
    );
    let in_place = format!(
        "if [ -e \"$target\" ]; then \
echo \"Target exists; installing replacement (atomic exchange with backup-rename fallback)\" \
&& if mv -T --exchange \"$extracted\" \"$target\" 2>/dev/null; then \
echo 'Installed via atomic mv --exchange'; \
elif python3 -c {exchange_py} \"$extracted\" \"$target\" 2>/dev/null; then \
echo 'Installed via atomic renameat2 RENAME_EXCHANGE'; \
else \
echo 'Atomic exchange unavailable; installing via backup rename' \
&& if [ -e \"$backup\" ] || [ -L \"$backup\" ]; then \
echo \"ERROR: backup path already exists: $backup\" && exit 1; \
fi \
&& if mv \"$target\" \"$backup\"; then \
if ! mv \"$extracted\" \"$target\"; then \
echo 'ERROR: archive install failed — restoring backup' >&2; \
if [ -e \"$target\" ] || [ -L \"$target\" ] || ! mv \"$backup\" \"$target\"; then \
echo \"ERROR: could not restore backup; previous tree retained at $backup\" >&2; \
fi; \
exit 1; \
fi; \
remove_backup=1; \
else \
echo 'ERROR: could not back up existing target' && exit 1; \
fi; \
fi; \
else \
if ! mv \"$extracted\" \"$target\"; then echo 'ERROR: archive install failed' && exit 1; fi; \
fi \
&& test -d \"$target\" || {{ echo 'ERROR: target missing after install' && exit 1; }}"
    );
    let after_switch_block = format!("( {after_switch}\n) || true\n");
    let install_command = match policy.release_layout.as_ref() {
        // In-place exchange only: the default for every policy that does
        // not opt in to the release layout.
        None => format!("{cleanup_helper}{prelude} && {in_place}\n{after_switch_block}"),
        // Release layout (#18365): publish a new release by symlink flip or
        // migration, or fail closed (#20290). Never the in-place flow above.
        // GC runs only after a successful flip.
        Some(layout) => {
            let stage = super::release_layout::stage(layout, batch.map(|(id, _)| id));
            let start = format!("{cleanup_helper}{prelude} || {{ echo 'ERROR: archive staging failed' && exit 1; }}\n");
            if let Some((_, verify_staged)) = batch {
                format!("{start}{stage}\n( {verify_staged}\n) || {{ rm -f -- \"$link_tmp\"; exit 1; }}\ndiscard_release=\n")
            } else {
                let activate = super::release_layout::activate(&exchange_py);
                let gc = super::release_layout::garbage_collect(layout);
                format!("{start}{stage}{activate}{after_switch_block}{gc}")
            }
        }
    };
    DeployOverride {
        path_pattern: policy.path_pattern.clone(),
        staging_path: policy.staging_path.clone(),
        install_command,
        cleanup_command: Some("rm -f -- \"{{stagingArtifact}}\"".to_string()),
        skip_permissions_fix: policy.skip_permissions_fix,
    }
}

pub(crate) fn archive_install_verification(
    policy: &DeployArchiveInstallPolicy,
) -> Option<DeployVerification> {
    let header = policy.required_header.as_ref()?;
    let selector = if let Some(file) = header.file.as_deref() {
        format!(
            "candidate=$(printf '%s\\n' \"$entries\" | awk -v required={} '{{ slash = index($0, \"/\"); rel = slash ? substr($0, slash + 1) : $0; if (rel == required) {{ print $0; exit }} }}')",
            posix_quote_arg(file)
        )
    } else if let Some(file_glob) = header.file_glob.as_deref() {
        let file_regex = glob_to_awk_regex(file_glob);
        format!(
            "candidate=$(printf '%s\\n' \"$entries\" | awk -v pattern={} '{{ slash = index($0, \"/\"); rel = slash ? substr($0, slash + 1) : $0; count = split(rel, parts, \"/\"); base = parts[count]; if (base ~ pattern) {{ print $0; exit }} }}')",
            posix_quote_arg(&file_regex)
        )
    } else {
        return None;
    };

    let root_check = if policy.root_must_match_target_basename {
        " && target_slug=$(basename \"{{targetDir}}\") && [ \"$zip_root\" = \"$target_slug\" ]"
    } else {
        ""
    };
    let contains = posix_quote_arg(&header.contains);

    Some(DeployVerification {
        path_pattern: policy.path_pattern.clone(),
        verify_command: Some(format!(
            "test -f \"{{{{stagingArtifact}}}}\" && entries=$(unzip -Z1 \"{{{{stagingArtifact}}}}\") && zip_root=$(printf '%s\\n' \"$entries\" | awk -F/ 'NF && $1 != \"\" {{ print $1; exit }}'){root_check} && {selector} && test -n \"$candidate\" && rel=\"$candidate\" && case \"$rel\" in */*) rel=\"${{rel#*/}}\" ;; esac && test -f \"{{{{targetDir}}}}/$rel\" && unzip -p \"{{{{stagingArtifact}}}}\" \"$candidate\" | cmp -s - \"{{{{targetDir}}}}/$rel\" && grep -F -l {contains} \"{{{{targetDir}}}}/$rel\" 2>/dev/null"
        )),
        verify_error_message: Some(
            "Archive install verification failed for {{targetDir}}: installed header file does not match {{stagingArtifact}} or required header was not found"
                .to_string(),
        ),
    })
}

fn glob_to_awk_regex(glob: &str) -> String {
    let mut regex = String::from("^");
    for ch in glob.chars() {
        match ch {
            '*' => regex.push_str(".*"),
            '?' => regex.push('.'),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '[' | ']' | '\\' => {
                regex.push('\\');
                regex.push(ch);
            }
            _ => regex.push(ch),
        }
    }
    regex.push('$');
    regex
}

pub(super) fn deploy_override_template_vars(
    artifact_filename: &str,
    staging_artifact: &str,
    target_dir: &str,
    site_root: Option<&str>,
    cli_path: &str,
    domain: Option<&str>,
) -> HashMap<String, String> {
    let target_parent_dir = target_dir
        .trim_end_matches('/')
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .unwrap_or("");
    let target_basename = target_dir
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("");
    let target_adjacent_temp_pattern = if target_parent_dir.is_empty() {
        String::new()
    } else {
        format!("{}/.homeboy-install.XXXXXX", target_parent_dir)
    };

    HashMap::from([
        ("artifact".to_string(), artifact_filename.to_string()),
        ("stagingArtifact".to_string(), staging_artifact.to_string()),
        (TemplateVars::TARGET_DIR.to_string(), target_dir.to_string()),
        (
            TemplateVars::TARGET_BASENAME.to_string(),
            target_basename.to_string(),
        ),
        (
            TemplateVars::TARGET_PARENT_DIR.to_string(),
            target_parent_dir.to_string(),
        ),
        (
            TemplateVars::TARGET_ADJACENT_TEMP_PATTERN.to_string(),
            target_adjacent_temp_pattern,
        ),
        ("siteRoot".to_string(), site_root.unwrap_or("").to_string()),
        ("cliPath".to_string(), cli_path.to_string()),
        ("domain".to_string(), domain.unwrap_or("").to_string()),
        ("allowRootFlag".to_string(), "--allow-root".to_string()),
    ])
}

/// Build template variables and run `post:deploy` hooks remotely via SSH.
///
/// This is a convenience wrapper around `hooks::run_hooks_remote_with_project` that builds
/// the standard deploy template variables and runs hooks non-fatally (failures
/// are logged but do not abort the deploy).
pub(super) fn run_post_deploy_hooks(
    ssh_client: &SshClient,
    component: &Component,
    project: &Project,
    install_dir: &str,
    base_path: &str,
) -> Vec<crate::types::PostDeployHookEvidence> {
    let mut vars = HashMap::new();
    vars.insert(TemplateVars::COMPONENT_ID.to_string(), component.id.clone());
    vars.insert(
        TemplateVars::INSTALL_DIR.to_string(),
        install_dir.to_string(),
    );
    vars.insert(TemplateVars::BASE_PATH.to_string(), base_path.to_string());

    match hooks::run_hooks_remote_with_project(
        ssh_client,
        component,
        Some(&project.hooks),
        HookEvent::PostDeploy,
        HookFailureMode::NonFatal,
        &vars,
    ) {
        Ok(result) => {
            for cmd_result in &result.commands {
                if cmd_result.success {
                    homeboy_core::log_status!("deploy", "post:deploy> {}", cmd_result.command);
                } else {
                    homeboy_core::log_status!(
                        "deploy",
                        "post:deploy failed (exit {})> {}",
                        cmd_result.exit_code,
                        cmd_result.command
                    );
                }
            }
            result
                .commands
                .iter()
                .map(crate::types::PostDeployHookEvidence::from_result)
                .collect()
        }
        Err(e) => {
            homeboy_core::log_status!("deploy", "post:deploy hook error: {}", e);
            vec![crate::types::PostDeployHookEvidence {
                command: "post:deploy".to_string(),
                success: false,
                exit_code: -1,
                output: e.to_string(),
            }]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::local_client;
    use homeboy_core::component::VersionTarget;
    use homeboy_core::engine::template::render_map;
    use homeboy_extension_contract::manifest_toolchain_config::DeployOverride;
    use homeboy_extension_contract::{
        DeployArchiveInstallPolicy, DeployRequiredHeader, DeployVerification, ExtensionManifest,
    };
    use std::fs;
    use std::io::Write;

    fn deploy_with_override(
        ssh_client: &SshClient,
        local_path: &Path,
        remote_path: &str,
        config: &DeployOverride,
        verification: Option<&DeployVerification>,
        site_root: Option<&str>,
    ) -> homeboy_core::error::Result<crate::types::DeployResult> {
        let install = crate::safety_and_artifact::OverrideInstall {
            config,
            extension: &extension(),
            site_root,
            domain: None,
            cli_path: None,
        };
        crate::safety_and_artifact::deploy_artifact(
            ssh_client,
            local_path,
            remote_path,
            &crate::safety_and_artifact::ArtifactInstall::Override(install),
            verification,
            None,
            None,
        )
    }

    fn extension() -> ExtensionManifest {
        serde_json::from_value(serde_json::json!({
            "id": "fixture",
            "name": "Fixture",
            "version": "1.0.0"
        }))
        .expect("extension manifest")
    }

    fn versioned_component(remote_path: &str) -> Component {
        Component {
            id: "fixture".to_string(),
            remote_path: remote_path.to_string(),
            version_targets: Some(vec![VersionTarget {
                file: "fixture.php".to_string(),
                pattern: Some(r"Version:\s*(\d+\.\d+\.\d+)".to_string()),
                artifact_path: None,
            }]),
            ..Default::default()
        }
    }

    fn write_zip(path: &Path, files: &[(&str, &str)]) {
        let file = fs::File::create(path).expect("zip file");
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::FileOptions::default();

        for (name, contents) in files {
            zip.start_file(*name, options).expect("zip entry");
            zip.write_all(contents.as_bytes()).expect("zip contents");
        }

        zip.finish().expect("finish zip");
    }

    fn package_archive_policy(staging_path: String) -> DeployArchiveInstallPolicy {
        DeployArchiveInstallPolicy {
            path_pattern: "/packages/".to_string(),
            staging_path,
            root_must_match_target_basename: true,
            required_header: Some(DeployRequiredHeader {
                file: Some("{{targetBasename}}.manifest".to_string()),
                contains: "Package Name:".to_string(),
                file_glob: None,
            }),
            after_switch_command: None,
            direct_install_probe_command: None,
            release_layout: None,
            skip_permissions_fix: true,
        }
    }

    fn bundle_archive_policy(staging_path: String) -> DeployArchiveInstallPolicy {
        DeployArchiveInstallPolicy {
            path_pattern: "/bundles/".to_string(),
            staging_path,
            root_must_match_target_basename: true,
            required_header: Some(DeployRequiredHeader {
                file: Some("bundle.manifest".to_string()),
                file_glob: None,
                contains: "Bundle Name:".to_string(),
            }),
            after_switch_command: None,
            direct_install_probe_command: None,
            release_layout: None,
            skip_permissions_fix: true,
        }
    }

    #[test]
    fn test_fetch_remote_versions_without_project() {
        let temp = tempfile::tempdir().expect("temp dir");
        fs::write(temp.path().join("fixture.php"), "Version: 1.2.3").expect("version file");

        let versions = fetch_remote_versions_for_project(
            &[versioned_component(".")],
            None,
            temp.path().to_str().expect("base path"),
            &local_client(),
        );

        assert_eq!(
            versions.versions.get("fixture").map(String::as_str),
            Some("1.2.3")
        );
    }

    #[test]
    fn test_fetch_remote_versions_for_project() {
        let temp = tempfile::tempdir().expect("temp dir");
        let remote_dir = temp.path().join("plugin");
        fs::create_dir_all(&remote_dir).expect("remote dir");
        fs::write(remote_dir.join("fixture.php"), "Version: 2.3.4").expect("version file");

        let versions = fetch_remote_versions_for_project(
            &[versioned_component("plugin")],
            None,
            temp.path().to_str().expect("base path"),
            &local_client(),
        );

        assert_eq!(
            versions.versions.get("fixture").map(String::as_str),
            Some("2.3.4")
        );
    }

    #[test]
    fn bounded_remote_version_probe_matches_serial_probe() {
        let temp = tempfile::tempdir().expect("temp dir");
        let mut components = Vec::new();
        for index in 0..16 {
            let remote_dir = temp.path().join(format!("plugin-{index}"));
            fs::create_dir_all(&remote_dir).expect("remote dir");
            // Leave every fourth component without a version file.
            if index % 4 != 3 {
                fs::write(
                    remote_dir.join("fixture.php"),
                    format!("Version: 1.{index}.0"),
                )
                .expect("version file");
            }
            components.push(Component {
                id: format!("fixture-{index}"),
                ..versioned_component(&format!("plugin-{index}"))
            });
        }
        let base_path = temp.path().to_str().expect("base path");

        let serial = fetch_remote_versions_for_project_bounded(
            &components,
            None,
            base_path,
            &local_client(),
            1,
        );
        let concurrent = fetch_remote_versions_for_project_bounded(
            &components,
            None,
            base_path,
            &local_client(),
            6,
        );

        assert_eq!(serial.versions.len(), 12);
        assert_eq!(concurrent.versions, serial.versions);
        assert_eq!(
            concurrent.versions.get("fixture-5").map(String::as_str),
            Some("1.5.0")
        );
        assert!(!concurrent.versions.contains_key("fixture-7"));
    }

    #[test]
    fn test_fetch_remote_versions_tries_later_target_basename() {
        let temp = tempfile::tempdir().expect("temp dir");
        let remote_dir = temp.path().join("plugin");
        fs::create_dir_all(&remote_dir).expect("remote dir");
        fs::write(remote_dir.join("fixture.php"), "Version: 3.4.5").expect("version file");

        let component = Component {
            id: "fixture".to_string(),
            remote_path: "plugin".to_string(),
            version_targets: Some(vec![
                VersionTarget {
                    file: "package.json".to_string(),
                    pattern: Some(r#""version":\s*"([0-9.]+)""#.to_string()),
                    artifact_path: None,
                },
                VersionTarget {
                    file: "packages/component/fixture.php".to_string(),
                    pattern: Some(r"Version:\s*([0-9.]+)".to_string()),
                    artifact_path: None,
                },
            ]),
            ..Default::default()
        };

        let versions = fetch_remote_versions_for_project(
            &[component],
            None,
            temp.path().to_str().expect("base path"),
            &local_client(),
        );

        assert_eq!(
            versions.versions.get("fixture").map(String::as_str),
            Some("3.4.5")
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_version_probe_timeout_is_bounded_and_cleans_up() {
        let started = std::time::Instant::now();
        let output = local_client().execute_with_timeout("sleep 30", Duration::from_millis(100));

        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(output.timed_out);
        assert!(!output.success);
        assert!(output.stderr.contains("terminated child process group"));
    }

    #[test]
    fn test_find_deploy_override() {
        assert!(find_deploy_override("/not-a-real-homeboy-extension-target/").is_none());
    }

    #[test]
    fn test_find_deploy_verification() {
        assert!(find_deploy_verification("/not-a-real-homeboy-extension-target/").is_none());
    }

    #[test]
    fn test_prefer_installed_binary() {
        let current_exe = std::env::current_exe().expect("current exe");

        assert!(prefer_installed_binary(&current_exe).is_none());
    }

    #[test]
    fn test_run_post_deploy_hooks() {
        let component = Component {
            id: "fixture".to_string(),
            ..Default::default()
        };
        let project = Project::default();

        run_post_deploy_hooks(
            &local_client(),
            &component,
            &project,
            "/tmp/fixture",
            "/tmp",
        );
    }

    #[test]
    fn test_run_post_deploy_hooks_merges_project_hooks() {
        let component = Component {
            id: "fixture".to_string(),
            ..Default::default()
        };
        let project = Project {
            hooks: HashMap::from([(HookEvent::PostDeploy, vec!["echo project-hook".to_string()])]),
            ..Default::default()
        };

        // Non-fatal by design: this asserts the call does not panic even
        // though it exercises a real (local) SSH command. The command
        // content and ordering are covered by
        // `resolve_hooks_with_project_merges_project_hooks_between_extension_and_component`
        // in `homeboy_core::engine::hooks`.
        run_post_deploy_hooks(
            &local_client(),
            &component,
            &project,
            "/tmp/fixture",
            "/tmp",
        );
    }

    #[test]
    fn post_deploy_hooks_return_bounded_evidence_for_each_command() {
        let component = Component {
            id: "fixture".to_string(),
            ..Default::default()
        };
        let long_output = "x".repeat(5000);
        let project = Project {
            hooks: HashMap::from([(
                HookEvent::PostDeploy,
                vec![
                    "echo 'invalidated 3 file(s)'".to_string(),
                    format!("printf '%s\\nboom' '{long_output}' >&2; exit 7\n# second line"),
                ],
            )]),
            ..Default::default()
        };

        let hooks = run_post_deploy_hooks(
            &local_client(),
            &component,
            &project,
            "/tmp/fixture",
            "/tmp",
        );

        assert_eq!(hooks.len(), 2, "one evidence entry per hook command");
        assert!(hooks[0].success);
        assert_eq!(hooks[0].exit_code, 0);
        assert_eq!(hooks[0].output, "invalidated 3 file(s)");

        assert!(
            !hooks[1].success,
            "a failing hook is recorded, not swallowed"
        );
        assert_eq!(hooks[1].exit_code, 7);
        assert!(
            !hooks[1].command.contains("second line"),
            "only the first line"
        );
        assert!(
            hooks[1].command.chars().count() <= 162,
            "command is truncated"
        );
        assert!(hooks[1].command.ends_with(" …"));
        assert!(hooks[1].output.ends_with("boom"), "output keeps its tail");
        assert!(hooks[1].output.chars().count() <= 2001, "output is bounded");
    }

    #[test]
    fn failed_post_deploy_hook_becomes_a_deploy_warning() {
        let component = Component {
            id: "fixture".to_string(),
            ..Default::default()
        };
        let hooks = vec![
            crate::types::PostDeployHookEvidence {
                command: "ok".to_string(),
                success: true,
                exit_code: 0,
                output: String::new(),
            },
            crate::types::PostDeployHookEvidence {
                command: "purge-cache".to_string(),
                success: false,
                exit_code: 2,
                output: "denied".to_string(),
            },
        ];
        let result = crate::types::ComponentDeployResult::new(&component, "/tmp")
            .with_post_deploy_hooks(hooks);
        let json = serde_json::to_value(&result).expect("serialize");

        assert_eq!(json["post_deploy_hooks"].as_array().map(Vec::len), Some(2));
        assert_eq!(json["post_deploy_hooks"][1]["exit_code"], 2);
        assert_eq!(
            json["warnings"],
            serde_json::json!(["post:deploy hook failed (exit 2): purge-cache"])
        );
    }

    #[test]
    fn test_deploy_with_override_keeps_staging_artifact_until_verification() {
        let temp = tempfile::tempdir().expect("temp dir");
        let artifact = temp.path().join("artifact.zip");
        let staging = temp.path().join("staging");
        let target = temp.path().join("target");
        fs::write(&artifact, "artifact bytes").expect("artifact");

        let override_config = DeployOverride {
            path_pattern: "/target/".to_string(),
            staging_path: staging.to_string_lossy().to_string(),
            install_command:
                "mkdir -p {{targetDir}} && cp {{stagingArtifact}} {{targetDir}}/installed.zip"
                    .to_string(),
            cleanup_command: Some("rm -f {{stagingArtifact}}".to_string()),
            skip_permissions_fix: true,
        };
        let verification = DeployVerification {
            path_pattern: "/target/".to_string(),
            verify_command: Some(
                "test -f {{stagingArtifact}} && cmp -s {{stagingArtifact}} {{targetDir}}/installed.zip && echo verified"
                    .to_string(),
            ),
            verify_error_message: Some("artifact mismatch".to_string()),
        };

        let result = deploy_with_override(
            &local_client(),
            &artifact,
            target.to_str().expect("target path"),
            &override_config,
            Some(&verification),
            Some(temp.path().to_str().expect("site root")),
        )
        .expect("deploy result");

        assert!(result.success, "deploy failed: {:?}", result.error);
        assert!(!staging.join("artifact.zip").exists());
        assert_eq!(
            fs::read_to_string(target.join("installed.zip")).expect("installed artifact"),
            "artifact bytes"
        );
    }

    #[test]
    fn test_archive_install_policy_replaces_target_and_verifies_header() {
        let temp = tempfile::tempdir().expect("temp dir");
        let artifact = temp.path().join("fixture.zip");
        let staging = temp.path().join("staging");
        let target = temp.path().join("packages/fixture");
        let remote_commands = temp.path().join("remote-commands");

        fs::create_dir_all(&target).expect("target dir");
        fs::write(target.join("stale.php"), "stale").expect("stale file");
        write_zip(
            &artifact,
            &[("fixture/fixture.manifest", "Package Name: Fixture\n")],
        );

        let mut policy = package_archive_policy(staging.to_string_lossy().to_string());
        policy.skip_permissions_fix = false;
        let override_config = archive_install_override(&policy);
        let verification = archive_install_verification(&policy).expect("verification");
        // The client's PATH export is double-quoted, so this substitution runs
        // once per remote command and counts round trips.
        let client = SshClient {
            env: HashMap::from([(
                "PATH".to_string(),
                format!("$(printf x >> {})$PATH", remote_commands.display()),
            )]),
            ..local_client()
        };

        let result = deploy_with_override(
            &client,
            &artifact,
            target.to_str().expect("target path"),
            &override_config,
            Some(&verification),
            Some(temp.path().to_str().expect("site root")),
        )
        .expect("deploy result");

        assert!(result.success, "deploy failed: {:?}", result.error);
        assert!(result.effect.expect("effect").verified);
        assert!(target.join("fixture.manifest").exists());
        assert!(!target.join("stale.php").exists());
        assert!(!staging.join("fixture.zip").exists());
        assert_eq!(
            fs::read_to_string(&remote_commands).expect("remote command count"),
            "xx",
            "staging mkdir, then install + permissions + verify + cleanup in one script"
        );
    }

    #[test]
    fn test_archive_install_policy_finds_target_basename_manifest_after_nested_file() {
        let temp = tempfile::tempdir().expect("temp dir");
        let artifact = temp.path().join("fixture.zip");
        let staging = temp.path().join("staging");
        let target = temp.path().join("packages/fixture");

        write_zip(
            &artifact,
            &[
                ("fixture/inc/helpers.manifest", "Helper Name: Fixture\n"),
                ("fixture/fixture.manifest", "Package Name: Fixture\n"),
            ],
        );

        let policy = package_archive_policy(staging.to_string_lossy().to_string());
        let override_config = archive_install_override(&policy);
        let verification = archive_install_verification(&policy).expect("verification");

        let result = deploy_with_override(
            &local_client(),
            &artifact,
            target.to_str().expect("target path"),
            &override_config,
            Some(&verification),
            Some(temp.path().to_str().expect("site root")),
        )
        .expect("deploy result");

        assert!(result.success, "deploy failed: {:?}", result.error);
        assert!(target.join("fixture.manifest").exists());
        assert!(target.join("inc/helpers.manifest").exists());
    }

    #[test]
    fn test_archive_install_policy_verifies_required_file_header() {
        let temp = tempfile::tempdir().expect("temp dir");
        let artifact = temp.path().join("fixture-bundle.zip");
        let staging = temp.path().join("staging");
        let target = temp.path().join("bundles/fixture-bundle");

        write_zip(
            &artifact,
            &[(
                "fixture-bundle/bundle.manifest",
                "Bundle Name: Fixture Bundle\n",
            )],
        );

        let policy = bundle_archive_policy(staging.to_string_lossy().to_string());
        let override_config = archive_install_override(&policy);
        let verification = archive_install_verification(&policy).expect("verification");

        let result = deploy_with_override(
            &local_client(),
            &artifact,
            target.to_str().expect("target path"),
            &override_config,
            Some(&verification),
            Some(temp.path().to_str().expect("site root")),
        )
        .expect("deploy result");

        assert!(result.success, "deploy failed: {:?}", result.error);
        assert!(target.join("bundle.manifest").exists());
    }

    #[test]
    fn test_archive_install_policy_rejects_wrong_root() {
        let temp = tempfile::tempdir().expect("temp dir");
        let artifact = temp.path().join("fixture.zip");
        let staging = temp.path().join("staging");
        let target = temp.path().join("packages/fixture");

        write_zip(
            &artifact,
            &[("other/fixture.manifest", "Package Name: Fixture\n")],
        );

        let policy = package_archive_policy(staging.to_string_lossy().to_string());
        let override_config = archive_install_override(&policy);
        let verification = archive_install_verification(&policy).expect("verification");

        let result = deploy_with_override(
            &local_client(),
            &artifact,
            target.to_str().expect("target path"),
            &override_config,
            Some(&verification),
            Some(temp.path().to_str().expect("site root")),
        )
        .expect("deploy result");

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("does not match target basename"),
            "unexpected error: {:?}",
            result.error
        );
    }

    fn nested_tree_archive_policy(staging_path: String) -> DeployArchiveInstallPolicy {
        DeployArchiveInstallPolicy {
            path_pattern: "/components/".to_string(),
            staging_path,
            root_must_match_target_basename: false,
            required_header: None,
            after_switch_command: None,
            direct_install_probe_command: None,
            release_layout: None,
            skip_permissions_fix: true,
        }
    }

    fn list_adjacent_install_temp_dirs(parent: &Path, basename: &str) -> Vec<std::path::PathBuf> {
        let mut leaked = Vec::new();
        let entries = match fs::read_dir(parent) {
            Ok(entries) => entries,
            Err(_) => return leaked,
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            // Adjacent extraction temp dirs (.homeboy-install.*) and any
            // leftover backup dirs (<basename>.homeboy-bak.*) must not survive
            // a deploy. Both would indicate the same-filesystem swap leaked.
            if name.starts_with(".homeboy-install.")
                || name.starts_with(&format!("{basename}.homeboy-bak."))
            {
                leaked.push(entry.path());
            }
        }
        leaked
    }

    // Issue #3027: replacing an existing target directory that contains a deep
    // nested package tree (node_modules-style) must succeed without relying on
    // a cross-device `mv` that preserves permissions per file. This is a
    // generic, runtime-agnostic directory-tree replace — no domain semantics.
    #[test]
    fn test_archive_install_replaces_target_with_deep_nested_tree() {
        let temp = tempfile::tempdir().expect("temp dir");
        let artifact = temp.path().join("component.zip");
        let staging = temp.path().join("staging");
        let parent = temp.path().join("components");
        let target = parent.join("component");

        // Existing install with a deep nested package tree, mirroring the
        // vendor/<pkg>/packages/<sub>/node_modules layout from the bug report.
        let deep = target.join("vendor/inner-cli/packages/runtime-core/node_modules/dep/lib");
        fs::create_dir_all(&deep).expect("deep nested tree");
        fs::write(deep.join("index.js"), "module.exports = {};").expect("nested file");
        fs::write(target.join("stale.txt"), "stale").expect("stale file");

        write_zip(
            &artifact,
            &[
                ("component/manifest.txt", "fresh\n"),
                ("component/vendor/pkg/node_modules/x/y.js", "ok"),
            ],
        );

        let policy = nested_tree_archive_policy(staging.to_string_lossy().to_string());
        let override_config = archive_install_override(&policy);

        let result = deploy_with_override(
            &local_client(),
            &artifact,
            target.to_str().expect("target path"),
            &override_config,
            None,
            Some(temp.path().to_str().expect("site root")),
        )
        .expect("deploy result");

        assert!(result.success, "deploy failed: {:?}", result.error);
        assert!(target.join("manifest.txt").exists());
        assert!(target.join("vendor/pkg/node_modules/x/y.js").exists());
        // The old nested tree and stale files must be gone after replace.
        assert!(!target.join("stale.txt").exists());
        assert!(!deep.join("index.js").exists());
        // No adjacent extraction temp dir or backup dir may leak.
        assert!(
            list_adjacent_install_temp_dirs(&parent, "component").is_empty(),
            "adjacent install/backup dirs leaked: {:?}",
            list_adjacent_install_temp_dirs(&parent, "component")
        );
    }

    // A symlink inside the existing tree must not break the same-filesystem
    // backup rename — rename(2) moves the link itself, never dereferences it.
    #[cfg(unix)]
    #[test]
    fn test_archive_install_replaces_target_containing_symlink() {
        let temp = tempfile::tempdir().expect("temp dir");
        let artifact = temp.path().join("component.zip");
        let staging = temp.path().join("staging");
        let parent = temp.path().join("components");
        let target = parent.join("component");

        let nested = target.join("node_modules/.bin");
        fs::create_dir_all(&nested).expect("nested dir");
        fs::write(target.join("node_modules/real.js"), "real").expect("real file");
        std::os::unix::fs::symlink("../real.js", nested.join("link.js")).expect("symlink");

        write_zip(&artifact, &[("component/manifest.txt", "fresh\n")]);

        let policy = nested_tree_archive_policy(staging.to_string_lossy().to_string());
        let override_config = archive_install_override(&policy);

        let result = deploy_with_override(
            &local_client(),
            &artifact,
            target.to_str().expect("target path"),
            &override_config,
            None,
            Some(temp.path().to_str().expect("site root")),
        )
        .expect("deploy result");

        assert!(result.success, "deploy failed: {:?}", result.error);
        assert!(target.join("manifest.txt").exists());
        assert!(!target.join("node_modules").exists());
        assert!(list_adjacent_install_temp_dirs(&parent, "component").is_empty());
    }

    // If the install step aborts before the new tree is in place, the original
    // directory (including its nested tree) must remain intact so a failed
    // deploy never leaves the target without its contents.
    #[test]
    fn test_archive_install_restores_backup_on_failure() {
        let temp = tempfile::tempdir().expect("temp dir");
        let artifact = temp.path().join("component.zip");
        let staging = temp.path().join("staging");
        let parent = temp.path().join("components");
        let target = parent.join("component");

        let nested = target.join("vendor/pkg/node_modules/dep");
        fs::create_dir_all(&nested).expect("nested dir");
        fs::write(nested.join("keep.js"), "keep").expect("keep file");
        fs::write(target.join("manifest.txt"), "v1\n").expect("existing marker");

        // Ship a malformed archive whose only top-level entry is a *file*, not
        // a directory. `zip_root` resolves to that file name, so the extracted
        // path "$staged/$zip_root" is not a directory and the install aborts at
        // the "expected directory ... not found in archive" guard. This guard
        // intentionally fires *before* the existing target is touched, so the
        // original install (including its deep nested tree) must remain fully
        // intact and no staging/backup dirs may leak.
        write_zip(&artifact, &[("manifest.txt", "v2\n")]);

        let policy = nested_tree_archive_policy(staging.to_string_lossy().to_string());
        let override_config = archive_install_override(&policy);

        let result = deploy_with_override(
            &local_client(),
            &artifact,
            target.to_str().expect("target path"),
            &override_config,
            None,
            Some(temp.path().to_str().expect("site root")),
        )
        .expect("deploy result");

        assert!(!result.success, "expected install to fail and roll back");
        // Original install fully preserved, nested tree intact.
        assert_eq!(
            fs::read_to_string(target.join("manifest.txt")).expect("preserved marker"),
            "v1\n"
        );
        assert!(nested.join("keep.js").exists(), "nested tree not preserved");
        // No backup or extraction temp dir may survive the failed install.
        assert!(
            list_adjacent_install_temp_dirs(&parent, "component").is_empty(),
            "backup/temp dirs leaked after failure: {:?}",
            list_adjacent_install_temp_dirs(&parent, "component")
        );
    }

    #[test]
    fn test_deploy_override_template_vars_include_target_adjacent_temp_pattern() {
        let vars = deploy_override_template_vars(
            "artifact.zip",
            "/tmp/homeboy-staging/artifact.zip",
            "/srv/htdocs/wp-content/plugins/sample-plugin",
            Some("/srv/htdocs"),
            "wp",
            Some("example.com"),
        );

        assert_eq!(
            vars.get(TemplateVars::TARGET_PARENT_DIR)
                .map(String::as_str),
            Some("/srv/htdocs/wp-content/plugins")
        );
        assert_eq!(
            vars.get(TemplateVars::TARGET_ADJACENT_TEMP_PATTERN)
                .map(String::as_str),
            Some("/srv/htdocs/wp-content/plugins/.homeboy-install.XXXXXX")
        );
        assert_eq!(
            vars.get(TemplateVars::TARGET_BASENAME).map(String::as_str),
            Some("sample-plugin")
        );
        assert_eq!(
            render_map(
                "mktemp -d {{targetAdjacentTempPattern}} && cp {{stagingArtifact}} {{targetDir}}/installed.zip",
                &vars,
            ),
            "mktemp -d /srv/htdocs/wp-content/plugins/.homeboy-install.XXXXXX && cp /tmp/homeboy-staging/artifact.zip /srv/htdocs/wp-content/plugins/sample-plugin/installed.zip"
        );
    }

    // The generated archive-install command must stage extraction into an
    // adjacent temp dir and swap the target into place without ever exposing
    // a missing target to concurrent readers where the platform allows an
    // atomic exchange (issue #13569). It must never `rm -rf` the live target
    // before the new tree is staged, the exchange must only be attempted when
    // the target exists, and a two-rename fallback must remain for hosts
    // without exchange support.
    #[test]
    fn archive_install_command_stages_adjacent_and_swaps_atomically() {
        let policy = package_archive_policy("/tmp/staging".to_string());
        let cmd = archive_install_override(&policy).install_command;

        assert!(
            cmd.contains("mktemp -d \"{{targetAdjacentTempPattern}}\""),
            "install must extract into an adjacent temp dir: {cmd}"
        );
        assert!(
            cmd.contains("unzip -oq \"{{stagingArtifact}}\" -d \"$staged\""),
            "install must unpack into the adjacent temp dir, not over the target: {cmd}"
        );
        assert!(
            cmd.contains("mv -T --exchange \"$extracted\" \"$target\""),
            "install must attempt an atomic exchange when the target exists: {cmd}"
        );
        assert!(
            cmd.contains("python3 -c"),
            "install must offer the renameat2 exchange when mv --exchange is unavailable: {cmd}"
        );
        assert!(
            cmd.contains(RENAMEAT2_EXCHANGE_PY),
            "the renameat2 exchange snippet must be embedded verbatim: {cmd}"
        );
        assert!(
            cmd.contains("mv \"$target\" \"$backup\""),
            "install must keep the two-rename fallback for hosts without exchange support: {cmd}"
        );
        assert!(
            cmd.contains("restoring backup"),
            "fallback install failure must restore the backup: {cmd}"
        );
        assert!(
            cmd.contains("else if ! mv \"$extracted\" \"$target\""),
            "first install (no existing target) must rename the staged tree into place: {cmd}"
        );

        // The exchange may only run when the target already exists; a first
        // install has nothing to exchange with.
        assert!(
            cmd.contains("if [ -e \"$target\" ]; then"),
            "target-existence guard must gate the swap: {cmd}"
        );
        let exists_guard = cmd
            .find("if [ -e \"$target\" ]; then")
            .expect("target-existence guard");
        let exchange = cmd.find("mv -T --exchange").expect("exchange branch");
        let fallback_backup = cmd
            .find("mv \"$target\" \"$backup\"")
            .expect("fallback backup rename");
        assert!(
            exists_guard < exchange && exists_guard < fallback_backup,
            "exchange and backup-rename swaps must be gated on an existing target: {cmd}"
        );

        assert!(
            !cmd.contains("rm -rf \"{{targetDir}}\""),
            "install must not rm -rf the live target before staging the new tree: {cmd}"
        );
    }

    // Mirror of the generated script's ordered exchange attempts, used to
    // decide whether the never-missing regression can run on this host.
    #[cfg(unix)]
    fn host_supports_atomic_exchange() -> bool {
        let temp = match tempfile::tempdir() {
            Ok(temp) => temp,
            Err(_) => return false,
        };
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        if fs::create_dir(&a).is_err() || fs::create_dir(&b).is_err() {
            return false;
        }
        if fs::write(a.join("marker"), "a").is_err() || fs::write(b.join("marker"), "b").is_err() {
            return false;
        }

        let attempt = format!(
            "mv --exchange {a} {b} 2>/dev/null || python3 -c {py} {a} {b} 2>/dev/null",
            a = shell::quote_path(a.to_str().expect("probe path a")),
            b = shell::quote_path(b.to_str().expect("probe path b")),
            py = posix_quote_arg(RENAMEAT2_EXCHANGE_PY),
        );
        let swapped = std::process::Command::new("sh")
            .arg("-c")
            .arg(&attempt)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);

        // A successful exchange puts b's contents at a.
        swapped && fs::read_to_string(a.join("marker")).is_ok_and(|content| content == "b")
    }

    // Issue #13569 concurrency regression: while the install runs, a reader
    // polling the target path must never observe it missing — it must only
    // ever see the complete old tree or the complete new tree. Only meaningful
    // on hosts where an atomic exchange mechanism exists; fallback-only hosts
    // are covered by the deterministic restricted-PATH tests below.
    #[cfg(unix)]
    #[test]
    fn archive_install_exchange_never_exposes_missing_target() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        if !host_supports_atomic_exchange() {
            return;
        }

        let temp = tempfile::tempdir().expect("temp dir");
        let artifact = temp.path().join("component.zip");
        let staging = temp.path().join("staging");
        let parent = temp.path().join("components");
        let target = parent.join("component");

        fs::create_dir_all(&target).expect("existing install");
        fs::write(target.join("old.txt"), "old").expect("old marker");
        write_zip(&artifact, &[("component/manifest.txt", "fresh\n")]);

        let policy = nested_tree_archive_policy(staging.to_string_lossy().to_string());
        let override_config = archive_install_override(&policy);

        let stop = Arc::new(AtomicBool::new(false));
        let missing = Arc::new(AtomicUsize::new(0));
        let reader = {
            let stop = Arc::clone(&stop);
            let missing = Arc::clone(&missing);
            let polled = target.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if !polled.exists() {
                        missing.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
        };

        let result = deploy_with_override(
            &local_client(),
            &artifact,
            target.to_str().expect("target path"),
            &override_config,
            None,
            Some(temp.path().to_str().expect("site root")),
        )
        .expect("deploy result");

        stop.store(true, Ordering::Relaxed);
        reader.join().expect("reader thread");

        assert!(result.success, "deploy failed: {:?}", result.error);
        assert_eq!(
            missing.load(Ordering::Relaxed),
            0,
            "reader observed the target path missing during install"
        );
        assert!(target.join("manifest.txt").exists());
        assert!(!target.join("old.txt").exists());
        assert!(list_adjacent_install_temp_dirs(&parent, "component").is_empty());
    }

    // Build a restricted bin dir that forces the generated install command
    // down the two-rename fallback branch regardless of host capabilities:
    // the `mv` stub rejects `--exchange` (simulating coreutils < 9.5),
    // `python3` is absent from PATH (disabling the renameat2 branch), and,
    // when `fail_install_rename` is set, the install rename-into-place fails
    // (source path inside the adjacent `.homeboy-install.*` staging dir) to
    // exercise the restore-on-failure path.
    #[cfg(unix)]
    fn build_fallback_stub_bin(dir: &Path, fail_install_rename: bool) -> std::path::PathBuf {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).expect("stub bin dir");
        for tool in ["unzip", "awk", "mktemp", "rm", "mkdir", "basename"] {
            let resolved = ["/usr/bin", "/bin", "/usr/local/bin"]
                .iter()
                .map(|prefix| std::path::PathBuf::from(prefix).join(tool))
                .find(|candidate| candidate.exists());
            let Some(resolved) = resolved else {
                panic!("cannot resolve {tool} for the restricted PATH stub");
            };
            std::os::unix::fs::symlink(resolved, bin.join(tool)).expect("symlink tool");
        }

        let mv_stub = if fail_install_rename {
            "#!/bin/sh\ncase \"$*\" in *--exchange*) exit 64;; esac\ncase $1 in *.homeboy-install.*) exit 1;; esac\nexec /bin/mv \"$@\"\n"
        } else {
            "#!/bin/sh\ncase \"$*\" in *--exchange*) exit 64;; esac\nexec /bin/mv \"$@\"\n"
        };
        homeboy_test_support::write_executable(bin.join("mv"), mv_stub, 0o755).expect("mv stub");

        bin
    }

    #[cfg(unix)]
    fn run_install_with_restricted_path(cmd: &str, bin: &Path) -> std::process::ExitStatus {
        // Absolute shell path: the overridden PATH must not affect how the
        // shell itself is resolved.
        std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(cmd)
            .env("PATH", bin)
            .status()
            .expect("run install command")
    }

    #[cfg(unix)]
    fn render_install_for(target: &Path, staging: &Path, artifact_name: &str) -> String {
        let policy = nested_tree_archive_policy(staging.to_string_lossy().to_string());
        let vars = deploy_override_template_vars(
            artifact_name,
            &staging.join(artifact_name).to_string_lossy(),
            target.to_str().expect("target path"),
            None,
            "wp",
            None,
        );
        render_map(&archive_install_override(&policy).install_command, &vars)
    }

    #[cfg(unix)]
    #[test]
    fn archive_refresh_runs_after_publication_before_cleanup_and_is_best_effort() {
        for existing in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let target = temp.path().join("component");
            let staging = temp.path().join("staging");
            fs::create_dir_all(&staging).unwrap();
            if existing {
                fs::create_dir_all(&target).unwrap();
                fs::write(target.join("old.txt"), "old").unwrap();
            }
            write_zip(
                &staging.join("component.zip"),
                &[("component/manifest.txt", "fresh\n")],
            );
            let mut policy = nested_tree_archive_policy(staging.to_string_lossy().into_owned());
            policy.after_switch_command = Some(format!(
                "test -f \"$target/manifest.txt\" || exit 90\n\
                 if [ {existing} = true ]; then test -f \"$extracted/old.txt\" || test -f \"$backup/old.txt\" || exit 91; fi\n\
                 cat <<'REFRESH' > \"$target/refreshed\"\ninline refresh\nREFRESH\nexit 7"
            ));
            let vars = deploy_override_template_vars(
                "component.zip",
                &staging.join("component.zip").to_string_lossy(),
                target.to_str().unwrap(),
                None,
                "wp",
                None,
            );
            let command = render_map(&archive_install_override(&policy).install_command, &vars);
            let output = std::process::Command::new("sh")
                .args(["-c", &command])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                fs::read_to_string(target.join("refreshed")).unwrap(),
                "inline refresh\n"
            );
            assert!(list_adjacent_install_temp_dirs(temp.path(), "component").is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn wordpress_inline_refresh_renders_as_valid_install_script() {
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../../../extensions/wordpress/wordpress.json"))
                .unwrap();
        for value in manifest["deploy"]["archive_install"].as_array().unwrap() {
            let policy: DeployArchiveInstallPolicy = serde_json::from_value(value.clone()).unwrap();
            let vars = deploy_override_template_vars(
                "plugin.zip",
                "/tmp/plugin.zip",
                "/var/www/wp-content/plugins/plugin",
                None,
                "wp",
                None,
            );
            let script = render_map(&archive_install_override(&policy).install_command, &vars);
            assert!(!script.contains("{{targetDir}}"));
            let output = std::process::Command::new("sh")
                .args(["-n", "-c", &script])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
    }

    // Hosts with neither `mv --exchange` nor python3 must still install
    // correctly through the two-rename fallback branch.
    #[cfg(unix)]
    #[test]
    fn archive_install_fallback_two_rename_path_installs_without_exchange() {
        let temp = tempfile::tempdir().expect("temp dir");
        let staging = temp.path().join("staging");
        let parent = temp.path().join("components");
        let target = parent.join("component");

        fs::create_dir_all(&target).expect("existing install");
        fs::create_dir_all(&staging).expect("staging dir");
        fs::write(target.join("old.txt"), "old").expect("old marker");
        // This test bypasses deploy_with_override, so the artifact must be
        // placed at the rendered staging path directly.
        write_zip(
            &staging.join("component.zip"),
            &[("component/manifest.txt", "fresh\n")],
        );

        let bin = build_fallback_stub_bin(temp.path(), false);
        let cmd = render_install_for(&target, &staging, "component.zip");

        let status = run_install_with_restricted_path(&cmd, &bin);
        assert!(status.success(), "fallback install failed: {status}");

        assert!(target.join("manifest.txt").exists());
        assert!(!target.join("old.txt").exists());
        assert!(list_adjacent_install_temp_dirs(&parent, "component").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn archive_backup_cleanup_failure_does_not_block_verification() {
        for valid_header in [true, false] {
            let temp = tempfile::tempdir().expect("temp dir");
            let staging = temp.path().join("staging");
            let target = temp.path().join("packages/fixture");
            let artifact = temp.path().join("fixture.zip");
            fs::create_dir_all(&target).expect("existing install");
            fs::write(target.join("old.txt"), "old").expect("old marker");
            let legacy = target.with_file_name("fixture.homeboy-bak.1");
            fs::create_dir(&legacy).expect("unrelated backup");
            let header = if valid_header {
                "Package Name: Fixture\nVersion: 2.0.0\n"
            } else {
                "Missing header"
            };
            write_zip(&artifact, &[("fixture/fixture.manifest", header)]);

            let bin = build_fallback_stub_bin(temp.path(), false);
            fs::remove_file(bin.join("rm")).expect("remove rm symlink");
            homeboy_test_support::write_executable(
                bin.join("rm"),
                "#!/bin/sh\nfor arg do\n  if [ -f \"$arg/old.txt\" ]; then echo 'Permission denied' >&2; exit 1; fi\ndone\nexec /bin/rm \"$@\"\n",
                0o755,
            ).expect("rm stub");
            let policy = package_archive_policy(staging.to_string_lossy().into_owned());
            let mut config = archive_install_override(&policy);
            config.install_command = format!(
                "export PATH={}\n{}",
                posix_quote_arg(bin.to_str().unwrap()),
                config.install_command
            );
            let verification = archive_install_verification(&policy).expect("verification");
            let client = local_client();
            let result = deploy_with_override(
                &client,
                &artifact,
                target.to_str().unwrap(),
                &config,
                Some(&verification),
                None,
            )
            .expect("deploy result");
            assert_eq!(result.success, valid_header, "{:?}", result.error);
            assert_eq!(
                fs::read_to_string(target.join("fixture.manifest")).unwrap(),
                header
            );
            assert!(
                legacy.is_dir(),
                "the deploy must not sweep unrelated backups"
            );
            assert_eq!(result.warnings.len(), 1, "{:?}", result.warnings);
            let backup = list_adjacent_install_temp_dirs(target.parent().unwrap(), "fixture")
                .into_iter()
                .find(|path| path.join("old.txt").is_file())
                .expect("retained backup");
            assert!(result.warnings[0].contains(backup.to_str().unwrap()));
            assert!(!result.warnings[0].contains("Permission denied"));
            if valid_header {
                let mut component = versioned_component("packages/fixture");
                component.version_targets.as_mut().unwrap()[0].file =
                    "fixture.manifest".to_string();
                let version = crate::effect::remote_version_after_deploy_effect(
                    &component,
                    &Project::default(),
                    temp.path().to_str().unwrap(),
                    &client,
                    result.effect.as_ref(),
                    Some(&"2.0.0".to_string()),
                )
                .expect("post-deploy version check");
                assert!(
                    matches!(version, crate::effect::PostDeployVerification::Verified(Some(version)) if version == "2.0.0")
                );
                assert_eq!(result.exit_code, 0);
            } else {
                assert!(result
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("Archive install verification failed"));
            }
        }
    }

    // When the fallback's install rename fails after the backup rename
    // succeeded, the original tree must be restored and nothing may leak.
    #[cfg(unix)]
    #[test]
    fn archive_install_fallback_restores_backup_when_install_rename_fails() {
        let temp = tempfile::tempdir().expect("temp dir");
        let staging = temp.path().join("staging");
        let parent = temp.path().join("components");
        let target = parent.join("component");

        fs::create_dir_all(target.join("vendor/dep")).expect("existing install");
        fs::create_dir_all(&staging).expect("staging dir");
        fs::write(target.join("old.txt"), "old").expect("old marker");
        fs::write(target.join("vendor/dep/keep.js"), "keep").expect("nested file");
        write_zip(
            &staging.join("component.zip"),
            &[("component/manifest.txt", "fresh\n")],
        );

        let bin = build_fallback_stub_bin(temp.path(), true);
        let cmd = render_install_for(&target, &staging, "component.zip");

        let status = run_install_with_restricted_path(&cmd, &bin);
        assert!(
            !status.success(),
            "install must fail after the forced rename failure: {status}"
        );

        // Original install fully restored, nested tree intact.
        assert!(
            target.join("old.txt").exists(),
            "original tree not restored"
        );
        assert!(
            target.join("vendor/dep/keep.js").exists(),
            "nested tree not restored"
        );
        assert!(!target.join("manifest.txt").exists());
        assert!(list_adjacent_install_temp_dirs(&parent, "component").is_empty());
    }

    // A dev symlink at the deploy target must be replaced by a real directory
    // atomically, without writing *through* the symlink into the external
    // checkout it points at. This is the exact footgun from issue #6867.
    #[cfg(unix)]
    #[test]
    fn test_archive_install_replaces_symlink_target_with_real_dir() {
        let temp = tempfile::tempdir().expect("temp dir");
        let artifact = temp.path().join("fixture.zip");
        let staging = temp.path().join("staging");
        let parent = temp.path().join("packages");
        fs::create_dir_all(&parent).expect("parent dir");
        let target = parent.join("fixture");

        // A dev workflow symlinked an external checkout into the deploy location.
        let workspace = temp.path().join("workspace-fixture");
        fs::create_dir_all(&workspace).expect("workspace dir");
        fs::write(workspace.join("workspace-only.php"), "workspace").expect("workspace file");
        std::os::unix::fs::symlink(&workspace, &target).expect("symlink target");

        write_zip(
            &artifact,
            &[("fixture/fixture.manifest", "Package Name: Fixture\n")],
        );

        let policy = package_archive_policy(staging.to_string_lossy().to_string());
        let override_config = archive_install_override(&policy);
        let verification = archive_install_verification(&policy).expect("verification");

        let result = deploy_with_override(
            &local_client(),
            &artifact,
            target.to_str().expect("target path"),
            &override_config,
            Some(&verification),
            Some(temp.path().to_str().expect("site root")),
        )
        .expect("deploy result");

        assert!(result.success, "deploy failed: {:?}", result.error);
        // Target is now a real directory, not a symlink.
        assert!(
            !fs::symlink_metadata(&target)
                .expect("target metadata")
                .file_type()
                .is_symlink(),
            "target should be a real directory after install"
        );
        assert!(target.join("fixture.manifest").exists());
        // The install must not have written through the old symlink into the
        // external checkout it pointed at.
        assert!(
            workspace.join("workspace-only.php").exists(),
            "external checkout must be preserved"
        );
        assert!(
            !workspace.join("fixture.manifest").exists(),
            "install must not write through the symlink into the external checkout"
        );
        // No adjacent extraction temp dir or backup dir may leak.
        assert!(
            list_adjacent_install_temp_dirs(&parent, "fixture").is_empty(),
            "adjacent install/backup dirs leaked: {:?}",
            list_adjacent_install_temp_dirs(&parent, "fixture")
        );
    }
}
