use clap::{Args, Subcommand};
use homeboy::rig;

use super::output::{RigSourcesOutput, RigSourcesReport};
use super::RigCommandOutput;
use crate::commands::CmdResult;
use homeboy_engine_primitives::text::truncate_chars;
use std::fmt::Write;
use std::path::Path;

#[derive(Subcommand)]
pub(super) enum RigSourcesCommand {
    /// List installed rig source packages
    List(RigSourcesListArgs),
    /// Remove rigs installed from a source package
    Remove {
        /// Source URL/path, package path, or package ID from `rig sources list`
        source: String,
    },
    /// Refresh rigs installed from recorded source package paths
    Refresh {
        /// Source URL/path, package path, or package ID from `rig sources list`.
        /// Omit to refresh every installed git-backed source package.
        source: Option<String>,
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

pub(super) fn run(command: Option<RigSourcesCommand>) -> CmdResult<RigCommandOutput> {
    // Boundary: one `homeboy rig sources` invocation is one unit of work (#7505).
    let roots = homeboy::core::paths::PathRoots::from_environment()?;
    let config_root = roots.config();
    match command {
        None => list(config_root, RigSourcesListArgs::default()),
        Some(RigSourcesCommand::List(args)) => list(config_root, args),
        Some(RigSourcesCommand::Remove { source }) => remove(config_root, &source),
        Some(RigSourcesCommand::Refresh { source }) => refresh(config_root, source.as_deref()),
    }
}

fn list(config_root: &Path, args: RigSourcesListArgs) -> CmdResult<RigCommandOutput> {
    let report = rig::list_sources(config_root)?.select(
        args.stale,
        args.rig.as_deref(),
        args.source.as_deref(),
    );
    Ok((
        RigCommandOutput::Sources(RigSourcesOutput {
            command: "rig.sources.list",
            report: RigSourcesReport::List(report),
        }),
        0,
    ))
}

fn remove(config_root: &Path, source: &str) -> CmdResult<RigCommandOutput> {
    Ok((
        RigCommandOutput::Sources(RigSourcesOutput {
            command: "rig.sources.remove",
            report: RigSourcesReport::Remove(Box::new(rig::remove_source(config_root, source)?)),
        }),
        0,
    ))
}

fn refresh(config_root: &Path, source: Option<&str>) -> CmdResult<RigCommandOutput> {
    Ok((
        RigCommandOutput::Sources(RigSourcesOutput {
            command: "rig.sources.refresh",
            report: RigSourcesReport::Refresh(rig::update_source(config_root, source)?),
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
    fn sources_without_subcommand_defaults_to_list() {
        crate::test_support::with_isolated_home(|_| {
            let (output, exit_code) = run(None).expect("sources default should list");

            assert_eq!(exit_code, 0);
            let RigCommandOutput::Sources(RigSourcesOutput { command, report }) = output else {
                panic!("expected sources output");
            };
            assert_eq!(command, "rig.sources.list");
            let RigSourcesReport::List(result) = report else {
                panic!("expected list report");
            };
            assert!(result.sources.is_empty());
        });
    }
}
