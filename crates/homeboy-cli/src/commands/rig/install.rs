//! `homeboy rig install`: install rig packages and manage the installed sources.

use clap::{Args, Subcommand};
use homeboy::rig;

use super::output::{
    RigInstallOutput, RigInstalledSummary, RigSourcesOutput, RigSourcesReport, RigUpdateOutput,
};
use super::RigCommandOutput;
use crate::commands::CmdResult;
use homeboy_engine_primitives::text::truncate_chars;
use std::fmt::Write;
use std::path::Path;

/// `rig install <source>` installs a package; its subcommands list, update, and
/// remove the installed source packages.
#[derive(Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub(super) struct RigInstallArgs {
    #[command(subcommand)]
    pub(super) command: Option<RigInstallCommand>,
    /// Git URL or local path containing rig.json or rigs/<id>/rig.json
    #[arg(required = true)]
    pub(super) source: Option<String>,
    /// Install a specific rig from a multi-rig package
    #[arg(long)]
    pub(super) id: Option<String>,
    /// Install every rig in the package
    #[arg(long)]
    pub(super) all: bool,
    /// Explicitly refresh an existing matching rig install. Refuses user-owned conflicts.
    #[arg(long)]
    reinstall: bool,
    /// Copy a local package into durable rig registry storage instead of linking it.
    #[arg(long)]
    copy_local_source: bool,
}

#[derive(Subcommand)]
pub(super) enum RigInstallCommand {
    /// List installed rig source packages
    List(RigSourcesListArgs),
    /// Update rigs installed from git-backed rig packages
    Update {
        /// Rig ID to update. Updates the source package that owns this rig.
        #[arg(conflicts_with_all = ["source", "all"])]
        rig_id: Option<String>,
        /// Source URL/path, package path, or package ID from `rig install list`
        #[arg(long, value_name = "ID-OR-PATH", conflicts_with = "all")]
        source: Option<String>,
        /// Update every installed git-backed rig source package
        #[arg(long)]
        all: bool,
    },
    /// Remove rigs installed from a source package
    Remove {
        /// Source URL/path, package path, or package ID from `rig install list`
        source: String,
    },
}

#[derive(Args, Default)]
pub(super) struct RigSourcesListArgs {
    /// Show only stale source packages
    #[arg(long)]
    stale: bool,
    /// Show records for this exact rig ID
    #[arg(long, value_name = "ID")]
    rig: Option<String>,
    /// Match a recorded source URL, path, or package ID
    #[arg(long, value_name = "ID-OR-PATH")]
    source: Option<String>,
    /// Write the full structured inventory to stdout
    #[arg(long)]
    pub(super) json: bool,
}

pub(super) fn run(args: RigInstallArgs) -> CmdResult<RigCommandOutput> {
    // Boundary: one `homeboy rig install` invocation is one unit of work (#7505).
    let roots = homeboy::core::paths::PathRoots::from_environment()?;
    let config_root = roots.config();
    match args.command {
        Some(RigInstallCommand::List(list_args)) => list(config_root, list_args),
        Some(RigInstallCommand::Update {
            rig_id,
            source,
            all,
        }) => update(config_root, rig_id.as_deref(), source.as_deref(), all),
        Some(RigInstallCommand::Remove { source }) => remove(config_root, &source),
        None => install(
            config_root,
            args.source.as_deref().unwrap_or_default(),
            args.id.as_deref(),
            args.all,
            args.copy_local_source,
        ),
    }
}

fn install(
    config_root: &Path,
    source: &str,
    id: Option<&str>,
    all: bool,
    copy_local_source: bool,
) -> CmdResult<RigCommandOutput> {
    let result =
        rig::install_with_local_source_copy(config_root, source, id, all, copy_local_source)?;
    Ok((
        RigCommandOutput::Install(RigInstallOutput {
            command: "rig.install",
            source: result.source,
            package_path: result.package_path.to_string_lossy().to_string(),
            linked: result.linked,
            source_revision: result.source_revision,
            source_dirty: result.source_dirty,
            source_content_hash: result.source_content_hash,
            installed: result
                .installed
                .into_iter()
                .map(|rig| RigInstalledSummary {
                    id: rig.id,
                    description: rig.description,
                    path: rig.path.to_string_lossy().to_string(),
                    spec_path: rig.spec_path.to_string_lossy().to_string(),
                    spec_sha256: rig.spec_sha256,
                    source_revision: rig.source_revision,
                })
                .collect(),
        }),
        0,
    ))
}

fn list(config_root: &Path, args: RigSourcesListArgs) -> CmdResult<RigCommandOutput> {
    let report = rig::list_sources(config_root)?.select(
        args.stale,
        args.rig.as_deref(),
        args.source.as_deref(),
    );
    Ok((
        RigCommandOutput::Sources(RigSourcesOutput {
            command: "rig.install.list",
            report: RigSourcesReport::List(report),
        }),
        0,
    ))
}

fn remove(config_root: &Path, source: &str) -> CmdResult<RigCommandOutput> {
    Ok((
        RigCommandOutput::Sources(RigSourcesOutput {
            command: "rig.install.remove",
            report: RigSourcesReport::Remove(Box::new(rig::remove_source(config_root, source)?)),
        }),
        0,
    ))
}

fn update(
    config_root: &Path,
    rig_id: Option<&str>,
    source: Option<&str>,
    all: bool,
) -> CmdResult<RigCommandOutput> {
    let report = match (rig_id, source, all) {
        (Some(id), None, false) => rig::update_source_for_rig(config_root, id)?,
        (None, Some(selector), false) => rig::update_source(config_root, selector)?,
        (None, None, true) => rig::update_all_sources(config_root)?,
        _ => {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "rig_id",
                "Pass exactly one of a rig ID, --source, or --all",
                rig_id.map(str::to_string),
                None,
            ))
        }
    };
    Ok((
        RigCommandOutput::Update(RigUpdateOutput {
            command: "rig.install.update",
            report,
        }),
        0,
    ))
}

const MAX_SOURCE_ROWS: usize = 8;
const MAX_RIG_IDS: usize = 5;
const MAX_ACTION_BYTES: usize = 768;

pub(super) fn render_list(result: &rig::RigSourceListResult) -> String {
    let counts = &result.counts;
    let mut text = format!(
        "Rig sources: {} active, {} stale | Rigs: {} active, {} stale | Invalid metadata: {}\n",
        counts.active_source_count,
        counts.stale_source_count,
        counts.active_rig_count,
        counts.stale_rig_count,
        result.invalid.len(),
    );
    // Keep the active inventory visible even when historical rows dominate.
    // Reserve space for a stale example when both states are present.
    let active_limit = MAX_SOURCE_ROWS - usize::from(counts.stale_source_count > 0);
    let active = result
        .sources
        .iter()
        .filter(|source| source.stale_reason.is_none());
    let stale = result
        .sources
        .iter()
        .filter(|source| source.stale_reason.is_some());
    let rows = active.take(active_limit).chain(stale).take(MAX_SOURCE_ROWS);
    for source in rows {
        let state = if source.stale_reason.is_some() {
            "stale"
        } else {
            "present"
        };
        let rigs = source
            .rigs
            .iter()
            .take(MAX_RIG_IDS)
            .map(|rig| display_field(&rig.id, 48))
            .collect::<Vec<_>>()
            .join(", ");
        let more_rigs = source.rigs.len().saturating_sub(MAX_RIG_IDS);
        let _ = write!(
            text,
            "{state} | {} ({}) | rigs: {rigs}",
            display_field(&source.package_id, 48),
            display_field(&source.package_path, 144)
        );
        if more_rigs > 0 {
            let _ = write!(text, " (+{more_rigs} more)");
        }
        let action = match source.next_action.as_deref() {
            Some(command)
                if command.len() <= MAX_ACTION_BYTES && !command.chars().any(char::is_control) =>
            {
                command
            }
            Some(_) => "see --json for the exact cleanup command",
            None => "none",
        };
        let _ = writeln!(text, " | next: {action}");
    }
    let omitted = result.sources.len().saturating_sub(MAX_SOURCE_ROWS);
    if omitted > 0 {
        let _ = writeln!(text, "{omitted} more sources not shown.");
    }
    text.push_str("Narrow with --stale, --rig <id>, or --source <id-or-path>; use --json or --output <file> for full records.\n");
    text
}

fn display_field(value: &str, limit: usize) -> String {
    let single_line = value.replace(char::is_control, "?");
    truncate_chars(&single_line, limit, "…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_requires_exactly_one_selector() {
        crate::test_support::with_isolated_home(|home| {
            let error = match update(home.path(), None, None, false) {
                Ok(_) => panic!("update without a selector must fail"),
                Err(error) => error,
            };
            assert_eq!(error.code.as_str(), "validation.invalid_argument");
            assert!(error.message.contains("exactly one"));
        });
    }
}
