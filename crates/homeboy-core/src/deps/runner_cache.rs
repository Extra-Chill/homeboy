//! Shared runner dependency output archive protocol.

use super as deps;
use crate::error::posix_quote_arg;
use crate::{Error, Result};

/// The workspace family containing a verified runner materialization.
pub fn workspace_family(workspace: &std::path::Path) -> Option<std::path::PathBuf> {
    let parent = workspace.parent()?;
    if parent.file_name()? != "_lab_workspaces" || !workspace.is_absolute() {
        return None;
    }
    parent.parent().map(std::path::Path::to_path_buf)
}

pub(super) fn install_command(
    root: &std::path::Path,
    plan: &super::provider::DependencyProviderHydrationPlan,
) -> Result<Option<super::provider::DependencyProviderCommand>> {
    // The archive identity uses the same portable step as staging. No
    // repository-relative cwd correction is needed for a root install; for
    // nested installs retain the path relative to the materialized Git root.
    let workspace = deps::dependency_install_workspace_root(&plan.install.cwd)?;
    let step = deps::portable_install_step(&workspace, plan.clone())?;
    let deps::DependencyInstallInvocation::Argv { argv } = &step.invocation else {
        return Ok(None);
    };
    Ok(
        cache_command(root.to_str(), &step, argv, false)?.map(|command| {
            let mut command = command.into_iter();
            super::provider::DependencyProviderCommand {
                program: command.next().expect("cache wrapper has a program"),
                args: command.collect(),
                cwd: plan.install.cwd.clone(),
            }
        }),
    )
}

pub const CACHE_HIT_MARKER: &str = "homeboy_dependency_cache event=hit";

pub fn cache_command(
    workspace_root: Option<&str>,
    step: &deps::DependencyInstallPlanStep,
    command: &[String],
    offline: bool,
) -> Result<Option<Vec<String>>> {
    let Some(root) = workspace_root else {
        return Ok(None);
    };
    let download_env = step.download_cache_env.as_deref().filter(|env| {
        !env.is_empty()
            && env
                .bytes()
                .enumerate()
                .all(|(i, c)| c.is_ascii_alphabetic() || c == b'_' || (i > 0 && c.is_ascii_digit()))
    });
    // Custom entrypoints and workspace installs may have undeclared outputs.
    let cacheable = !step.cache_key_files.is_empty()
        && !step.outputs.is_empty()
        && matches!(
            step.invocation,
            deps::DependencyInstallInvocation::Argv { .. }
        );
    if !(cacheable || !offline && download_env.is_some()) {
        return Ok(None);
    }
    let root = format!("{}/_dependency_cache", root.trim_end_matches('/'));
    let provider = homeboy_engine_primitives::content_hash::sha256_hex(step.provider_id.as_bytes());
    let mut script = format!(
        "mode={}; cache={}; download_env={}; download_dir={}; hit_marker={}; ttl_minutes=10080; identity=;\n",
        if offline { "offline" } else { "online" },
        posix_quote_arg(&format!("{root}/hydration-v2")),
        posix_quote_arg(if offline { "" } else { download_env.unwrap_or_default() }),
        posix_quote_arg(&format!("{root}/downloads/{provider}")),
        posix_quote_arg(CACHE_HIT_MARKER),
    );
    if cacheable {
        use std::fmt::Write as _;
        let identity = serde_json::to_vec(step)
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
        let identity = homeboy_engine_primitives::content_hash::sha256_hex(&identity);
        // Use the actual runner's runtime as well as the package manager version.
        let tool = posix_quote_arg(&step.provider_id);
        let (runtime, config) = match step.provider_id.as_str() {
            "npm" | "pnpm" | "yarn" => (
                "node --version",
                "./.npmrc ./.pnpmfile.cjs ./.yarnrc ./.yarnrc.yml",
            ),
            "composer" => ("php --version", ""),
            _ => ("true", ""),
        };
        let key_files = step
            .cache_key_files
            .iter()
            .map(|path| posix_quote_arg(&format!("./{}", path.display())))
            .collect::<Vec<_>>()
            .join(" ");
        writeln!(script, "identity={identity}; fingerprint() {{ inputs=$(command -v {tool} && {tool} --version && uname -sm && {runtime} && shasum -a 256 -- {key_files}) || return 1; for config in {config}; do if [ -f \"$config\" ]; then digest=$(shasum -a 256 -- \"$config\") || return 1; inputs=\"$inputs $digest\"; fi; done; printf '%s\\n' \"$identity\" \"$inputs\" | shasum -a 256 | awk '{{print $1}}'; }}").unwrap();
        let mut here = step.clone();
        here.workspace_relative_root.clear();
        let checks = declared_output_checks(".", &[here])?.join(" && ");
        let mut outputs: Vec<_> = step
            .outputs
            .iter()
            .map(|output| std::path::Path::new(&output.path))
            .collect();
        outputs.sort_unstable();
        outputs.dedup();
        // If a directory and one of its files were both declared, move only
        // the directory. Restrict moves to top-level dependency trees/files.
        let roots = outputs
            .iter()
            .filter(|path| {
                !outputs
                    .iter()
                    .any(|other| path != &other && path.starts_with(other))
            })
            .collect::<Vec<_>>();
        if roots.iter().any(|path| {
            path.components().count() != 1
                || !matches!(
                    path.components().next(),
                    Some(std::path::Component::Normal(_))
                )
        }) {
            script.push_str("identity=;\n");
        }
        let args = roots
            .iter()
            .map(|path| posix_quote_arg(&format!("./{}", path.display())))
            .collect::<Vec<_>>()
            .join(" ");
        writeln!(script, "outputs_ready() {{ {checks}; }}").unwrap();
        writeln!(script, "outputs_absent() {{ for path in {args}; do [ ! -L \"$path\" ] || return 1; if [ -e \"$path\" ]; then rmdir -- \"$path\" 2>/dev/null || return 1; fi; done; }}").unwrap();
        writeln!(script, "move_outputs() {{ for path in {args}; do mv -- \"$stage/$path\" \"$path\" || return 1; done; }}").unwrap();
        writeln!(script, "pack_outputs() {{ tar -cf \"$tmp\" -- {args}; }}").unwrap();
    }
    script.push_str(include_str!("hydration_cache.sh"));
    Ok(Some(
        [
            vec![
                "sh".into(),
                "-c".into(),
                script,
                "homeboy-dependency-cache".into(),
            ],
            command.to_vec(),
        ]
        .concat(),
    ))
}

pub fn declared_output_checks(
    remote_path: &str,
    plan: &[deps::DependencyInstallPlanStep],
) -> Result<Vec<String>> {
    let mut checks = Vec::new();
    for step in plan {
        for output in &step.outputs {
            let path = deps::dependency_install_step_output_path(
                std::path::Path::new(remote_path),
                step,
                output,
            )?
            .display()
            .to_string();
            let predicate = match output.kind {
                deps::DependencyInstallOutputKind::Path => "-e",
                deps::DependencyInstallOutputKind::File => "-f",
                deps::DependencyInstallOutputKind::Directory => "-d",
            };
            checks.push(format!("test {predicate} {}", posix_quote_arg(&path)));
            // An existing but empty dependency directory is not evidence of
            // an installed dependency tree (prepared-source snapshots can
            // retain the directory while excluding its contents).
            if output.kind == deps::DependencyInstallOutputKind::Directory {
                checks.push(format!("test -n \"$(ls -A {})\"", posix_quote_arg(&path)));
            }
        }
    }
    Ok(checks)
}
