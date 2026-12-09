use clap::{Args, Subcommand};
use serde::Serialize;

use crate::commands::CmdResult;
use homeboy_release::release::changelog::{self, ShowOutput, ShowRangeOutput};

#[derive(Args)]
pub struct ChangelogArgs {
    #[command(subcommand)]
    pub command: Option<ChangelogCommand>,
}

#[derive(Subcommand)]
pub enum ChangelogCommand {
    /// Show Homeboy's changelog, or a component changelog when an ID is provided
    Show {
        /// Component ID to show changelog for
        component_id: Option<String>,
        /// Return structured entries for versions after this one (exclusive)
        #[arg(long, requires = "component_id")]
        since: Option<String>,
        /// Upper bound of the version range (inclusive); defaults to the newest section
        #[arg(long, requires = "since")]
        until: Option<String>,
    },
}

#[derive(Serialize)]

pub struct ChangelogShowOutput {
    pub topic_label: String,
    pub content: String,
}

#[derive(Serialize)]
#[serde(tag = "command")]
pub enum ChangelogOutput {
    Show(ChangelogShowOutput),

    ShowComponent(ShowOutput),

    ShowRange(ShowRangeOutput),
}

pub(crate) fn run_markdown(args: ChangelogArgs) -> CmdResult<String> {
    match &args.command {
        None => show_homeboy_markdown(),
        Some(ChangelogCommand::Show {
            component_id: None, ..
        }) => show_homeboy_markdown(),
        Some(ChangelogCommand::Show {
            component_id: Some(id),
            since: None,
            ..
        }) => {
            let output = changelog::show(id)?;
            Ok((output.content, 0))
        }
        Some(ChangelogCommand::Show {
            component_id: Some(id),
            since: Some(since),
            until,
        }) => {
            let output = changelog::show_range(id, since, until.as_deref())?;
            Ok((output.markdown, 0))
        }
    }
}

/// Whole-file `show` prints raw markdown. A `--since` range returns structured
/// entries as JSON, and its markdown rendering under `--human`.
pub(crate) fn is_show_markdown(args: &ChangelogArgs) -> bool {
    match &args.command {
        None => true,
        Some(ChangelogCommand::Show { since: None, .. }) => true,
        Some(ChangelogCommand::Show { since: Some(_), .. }) => {
            crate::commands::utils::response::human_output()
        }
    }
}

pub fn run(args: ChangelogArgs) -> CmdResult<ChangelogOutput> {
    match &args.command {
        None => {
            let (out, code) = show_homeboy_json()?;
            Ok((ChangelogOutput::Show(out), code))
        }
        Some(ChangelogCommand::Show {
            component_id: None, ..
        }) => {
            let (out, code) = show_homeboy_json()?;
            Ok((ChangelogOutput::Show(out), code))
        }
        Some(ChangelogCommand::Show {
            component_id: Some(id),
            since: None,
            ..
        }) => {
            let output = changelog::show(id)?;
            Ok((ChangelogOutput::ShowComponent(output), 0))
        }
        Some(ChangelogCommand::Show {
            component_id: Some(id),
            since: Some(since),
            until,
        }) => {
            let output = changelog::show_range(id, since, until.as_deref())?;
            Ok((ChangelogOutput::ShowRange(output), 0))
        }
    }
}

// Homeboy's own changelog is embedded separately from the docs system
// to avoid collision with command docs.
const HOMEBOY_CHANGELOG: &str = include_str!("../../../../../CHANGELOG.md");

fn show_homeboy_markdown() -> CmdResult<String> {
    Ok((HOMEBOY_CHANGELOG.to_string(), 0))
}

fn show_homeboy_json() -> CmdResult<ChangelogShowOutput> {
    Ok((
        ChangelogShowOutput {
            topic_label: "changelog".to_string(),
            content: HOMEBOY_CHANGELOG.to_string(),
        },
        0,
    ))
}
