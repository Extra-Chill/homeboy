//! Dependency tool preflight (#15364).
//!
//! Gate setup runs each dependency provider's install command (for example
//! `pnpm install --frozen-lockfile` when `pnpm-lock.yaml` is present). When the
//! provider's program is not installed on the host that runs gates, setup
//! fails only after a provider attempt has already been paid for. This module
//! resolves the same hydration plans without running any install and reports
//! which programs are missing, so admission and preview can reject early.
//! It also reports a package manager whose version does not satisfy the
//! version the package root declares in `package.json` (#19826).

use super::provider;
use crate::component;
use crate::cooperative_control::CooperativeControl;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// A dependency provider whose install program is missing or incompatible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingDependencyTool {
    pub provider_id: String,
    pub program: String,
    pub package_root: String,
    pub install_command: Vec<String>,
    /// Set when the program is installed but its version does not satisfy
    /// the package root's declared version; `None` means it is not installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_mismatch: Option<DependencyToolVersionMismatch>,
}

/// A declared package-manager version the host's program does not satisfy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyToolVersionMismatch {
    /// The declared version spec, e.g. `^12.22.0`.
    pub declared: String,
    /// Where it was declared, e.g. `package.json devEngines.packageManager`.
    pub declared_in: String,
    /// The version reported by the host, if the probe succeeded.
    pub found: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
}

impl DependencyToolVersionMismatch {
    pub fn message(&self, program: &str) -> String {
        let found = self.found.as_ref().map_or_else(
            || format!("could not determine {program} version; it"),
            |version| format!("{program} {version}"),
        );
        let mut message = format!(
            "{found} does not satisfy {} {program} {}",
            self.declared_in, self.declared
        );
        if let Some(stderr) = &self.stderr {
            message.push_str(": ");
            message.push_str(stderr);
        }
        message
    }
}

/// Inspect the tools for one root selected by local hydration, without installing.
/// Discovery or planning failures remain the responsibility of gate setup.
/// The second return value records whether this root planned any installs.
pub fn missing_dependency_tools(
    component: &component::Component,
    root: &Path,
    relative: &str,
) -> (Vec<MissingDependencyTool>, bool) {
    let mut missing = Vec::new();
    let mut planned = false;
    let mut component = component.clone();
    component.local_path = root.display().to_string();
    let control = CooperativeControl::unbounded();
    if let Ok(providers) =
        provider::resolve_dependency_providers_optional_with_control(&component, root, &control)
    {
        for dependency_provider in providers {
            let Ok(Some(plan)) = dependency_provider.hydration_plan(&component, root, &control)
            else {
                continue;
            };
            planned = true;
            let program = required_program(&plan.install.program, &plan.install.args);
            let finding = std::iter::once(&plan.install.program)
                .chain(program.iter().filter(|tool| *tool != &plan.install.program))
                .find(|program| !program_is_available(program, &plan.install.cwd))
                .map(|program| (program.clone(), None))
                .or_else(|| {
                    let check = PackageManagerVersionCheck::for_install(
                        &plan.install.argv(),
                        &plan.install.cwd,
                    )?;
                    let mismatch = check.probe_local()?;
                    Some((check.program, Some(mismatch)))
                });
            let Some((program, version_mismatch)) = finding else {
                continue;
            };
            let entry = MissingDependencyTool {
                provider_id: plan.provider_id.clone(),
                program,
                package_root: relative.to_string(),
                install_command: crate::redaction::redact_argv(&plan.install.argv()),
                version_mismatch,
            };
            if !missing.contains(&entry) {
                missing.push(entry);
            }
        }
    }
    (missing, planned)
}

/// A repository declaration and its parsed range. Probe the executable on
/// the host that will install, outside the package (Corepack may reject the
/// declaration before reporting its version inside the package).
pub struct PackageManagerVersionCheck {
    pub program: String,
    declared: String,
    declared_in: String,
    requirement: Vec<semver::VersionReq>,
}

impl PackageManagerVersionCheck {
    pub fn for_install(argv: &[String], package_root: &Path) -> Option<Self> {
        let (program, args) = argv.split_first()?;
        let program = required_program(program, args)?;
        if !matches!(program.as_str(), "npm" | "pnpm" | "yarn") {
            return None;
        }
        let manifest = std::fs::read_to_string(package_root.join("package.json")).ok()?;
        let manifest = serde_json::from_str(&manifest).ok()?;
        let (declared, declared_in) = declared_package_manager_version(&manifest, &program)?;
        let requirement = parse_version_range(&declared)?;
        Some(Self {
            program,
            declared,
            declared_in: format!("package.json {declared_in}"),
            requirement,
        })
    }

    fn probe_local(&self) -> Option<DependencyToolVersionMismatch> {
        let neutral = tempfile::tempdir().ok()?;
        let output = std::process::Command::new(&self.program)
            .arg("--version")
            .current_dir(neutral.path())
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        self.mismatch(
            output.status.success(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    pub fn mismatch(
        &self,
        success: bool,
        stdout: &str,
        stderr: &str,
    ) -> Option<DependencyToolVersionMismatch> {
        let (found, stderr) = if success {
            let found = stdout.trim();
            let version = semver::Version::parse(found.trim_start_matches('v')).ok()?;
            if self.requirement.iter().any(|range| range.matches(&version)) {
                return None;
            }
            (Some(found.to_string()), None)
        } else if stderr.match_indices(&self.declared).any(|(start, spec)| {
            let version_char = |ch: char| ch.is_ascii_alphanumeric() || ".+-".contains(ch);
            !stderr[..start].ends_with(version_char)
                && !stderr[start + spec.len()..].starts_with(version_char)
        }) {
            (None, Some(crate::redaction::redact_string(stderr.trim())))
        } else {
            return None;
        };
        Some(DependencyToolVersionMismatch {
            declared: self.declared.clone(),
            declared_in: self.declared_in.clone(),
            found,
            stderr,
        })
    }
}

/// The version `manifest` declares for `program`, and the field it came from:
/// `devEngines.packageManager` (an object or array entry whose `name` matches),
/// then `packageManager` (`pnpm@x.y.z`, ignoring a `+sha` suffix), then
/// `engines.<program>`.
fn declared_package_manager_version(
    manifest: &serde_json::Value,
    program: &str,
) -> Option<(String, String)> {
    let dev_engines = &manifest["devEngines"]["packageManager"];
    let entries = match dev_engines {
        serde_json::Value::Array(entries) => entries.iter().collect::<Vec<_>>(),
        entry => vec![entry],
    };
    if let Some(version) = entries
        .into_iter()
        .filter(|entry| entry["name"].as_str() == Some(program))
        .find_map(|entry| entry["version"].as_str())
    {
        return Some((version.to_string(), "devEngines.packageManager".to_string()));
    }
    if let Some(version) = manifest["packageManager"]
        .as_str()
        .and_then(|spec| spec.strip_prefix(program)?.strip_prefix('@'))
    {
        let version = version.split('+').next().unwrap_or(version);
        return Some((version.to_string(), "packageManager".to_string()));
    }
    manifest["engines"][program]
        .as_str()
        .map(|version| (version.to_string(), format!("engines.{program}")))
}

/// Parse an npm-style range (`||` alternatives of space-separated
/// comparators, where a bare version is exact) into `semver` requirements.
/// Anything `semver` cannot read (hyphen ranges, tags) yields `None`.
fn parse_version_range(spec: &str) -> Option<Vec<semver::VersionReq>> {
    spec.split("||")
        .map(|alternative| {
            let mut comparators: Vec<String> = Vec::new();
            let mut pending_operator = String::new();
            for token in alternative.split_whitespace() {
                if token.chars().all(|character| "<>=~^".contains(character)) {
                    pending_operator.push_str(token);
                    continue;
                }
                let token = format!("{}{token}", std::mem::take(&mut pending_operator));
                let exact = token
                    .trim_start_matches('v')
                    .starts_with(|character: char| character.is_ascii_digit());
                comparators.push(if exact {
                    format!("={}", token.trim_start_matches('v'))
                } else {
                    token
                });
            }
            if !pending_operator.is_empty() || comparators.is_empty() {
                return None;
            }
            semver::VersionReq::parse(&comparators.join(", ")).ok()
        })
        .collect()
}

/// Corepack's shim only accepts exact versions in `packageManager`. For a
/// pnpm range, use the host's provisioned pnpm without that shim lookup.
/// Leave exact pins (including integrity suffixes) under Corepack control.
pub(crate) fn pnpm_uses_package_manager_range(root: &Path) -> bool {
    let Some(manifest) = std::fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
    else {
        return false;
    };
    manifest["packageManager"]
        .as_str()
        .and_then(|spec| spec.strip_prefix("pnpm@"))
        .is_some_and(|version| {
            semver::Version::parse(version).is_err() && parse_version_range(version).is_some()
        })
}

pub(crate) const PNPM_RANGE_COREPACK_OVERRIDE: &str = "COREPACK_ENABLE_PROJECT_SPEC=0 ";

/// The program an install command needs. Adapter commands are shell strings
/// run as `sh -c "<command>"` by contract, so the tool is the first word of
/// that string (`pnpm install --frozen-lockfile` → `pnpm`). Commands that
/// begin with shell syntax or an environment assignment are not guessed at;
/// gate setup still reports their failures in full.
pub(crate) fn required_program(program: &str, args: &[String]) -> Option<String> {
    let shell = matches!(program, "sh" | "bash" | "/bin/sh" | "/bin/bash");
    if !(shell && args.first().map(String::as_str) == Some("-c")) {
        return Some(program.to_string());
    }
    let script = args.get(1)?;
    let script = script
        .strip_prefix(PNPM_RANGE_COREPACK_OVERRIDE)
        .unwrap_or(script);
    let first = script.split_whitespace().next()?;
    let plain = first
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "._-/+".contains(character));
    // Shell builtins and keywords have no executable to find.
    const SHELL_BUILTINS: &[&str] = &[
        "cd", "exec", "export", "set", "test", "[", "true", "false", ":", ".", "source", "if",
        "for", "while", "case", "env", "command", "eval", "unset", "umask",
    ];
    (plain && !first.contains('=') && !SHELL_BUILTINS.contains(&first)).then(|| first.to_string())
}

/// Whether `dir` is its own Git repository (a submodule or a nested clone).
///
/// Gate setup does not walk into nested repositories. A nested repository
/// is owned by its own project: the superproject's
/// workspace consumes its packages (e.g. a pnpm workspace that lists
/// `subrouter/cli`), and its own lockfile is not part of this repository's
/// contract, so it must not be installed independently. Before submodules
/// were initialized in Cook checkouts (#15355) these directories were empty
/// and never hydrated; this preserves that behavior.
pub fn is_nested_repository(dir: &Path) -> bool {
    dir.join(".git").exists()
}

/// Whether `program` can be spawned: an explicit path that exists, or a bare
/// name found as an executable file on `PATH`.
pub(crate) fn program_is_available(program: &str, cwd: &Path) -> bool {
    if program.is_empty() {
        return false;
    }
    let candidate = Path::new(program);
    if candidate.components().count() > 1 {
        let resolved = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            cwd.join(candidate)
        };
        return is_executable_file(&resolved);
    }
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| is_executable_file(&dir.join(program)))
        })
        .unwrap_or(false)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_program_reads_the_tool_from_shell_commands() {
        let shell =
            |command: &str| required_program("sh", &["-c".to_string(), command.to_string()]);
        assert_eq!(
            shell("pnpm install --frozen-lockfile").as_deref(),
            Some("pnpm")
        );
        assert_eq!(shell("npm ci").as_deref(), Some("npm"));
        assert_eq!(
            shell("./scripts/deps.sh install").as_deref(),
            Some("./scripts/deps.sh")
        );
        assert_eq!(shell("CI=1 pnpm install"), None);
        assert_eq!(shell("cd sub && make"), None);
        assert_eq!(shell("env CI=1 pnpm install"), None);
        assert_eq!(shell("$(which pnpm) install"), None);
        assert_eq!(shell(""), None);
        assert_eq!(
            required_program("composer", &["install".to_string()]).as_deref(),
            Some("composer")
        );
    }

    #[test]
    fn package_manager_version_mismatch_preserves_spec_rejection() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("package.json"),
            r#"{"engines":{"pnpm":"^12.22.0"}}"#,
        )
        .unwrap();
        let check = PackageManagerVersionCheck::for_install(
            &["pnpm".into(), "install".into()],
            root.path(),
        )
        .unwrap();
        let stderr = "Invalid package manager specification in package.json (pnpm@^12.22.0); expected a semver version";
        let mismatch = check.mismatch(false, "", stderr).unwrap();
        assert_eq!(mismatch.found, None);
        assert!(mismatch.message("pnpm").contains(stderr));
        assert!(check.mismatch(false, "1.2.3", "unrelated error").is_none());
    }

    #[test]
    fn nested_repositories_are_not_dependency_roots() {
        let checkout = tempfile::tempdir().unwrap();
        let package = checkout.path().join("package");
        let submodule = checkout.path().join("vendor");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::create_dir_all(&submodule).unwrap();
        // Submodules carry a `.git` file pointing at the superproject's modules.
        std::fs::write(submodule.join(".git"), "gitdir: ../.git/modules/vendor\n").unwrap();
        assert!(is_nested_repository(&submodule));
        assert!(!is_nested_repository(&package));
    }

    #[test]
    fn program_availability_checks_path_and_explicit_paths() {
        let dir = tempfile::tempdir().unwrap();
        assert!(program_is_available("sh", dir.path()));
        assert!(!program_is_available(
            "homeboy-definitely-not-installed-15364",
            dir.path()
        ));
        assert!(!program_is_available("", dir.path()));

        let script = dir.path().join("tool.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        assert!(
            !program_is_available("./tool.sh", dir.path()),
            "not executable"
        );
        #[cfg(unix)]
        {
            homeboy_test_support::write_executable(&script, "#!/bin/sh\n", 0o755).unwrap();
        }
        assert!(program_is_available("./tool.sh", dir.path()));
        assert!(program_is_available(
            &script.display().to_string(),
            dir.path()
        ));
    }
}
