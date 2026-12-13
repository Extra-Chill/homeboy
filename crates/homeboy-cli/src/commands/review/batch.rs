use clap::Args;
use homeboy::core::Error;
use homeboy_review::review::batch::{self, BatchReport, GateRun};

use super::{
    load_component_with_deadline, run_umbrella, CmdResult, ReviewArgs, ReviewPreflightDeadline,
};
use crate::command_contract::LabCommandContract;
use crate::commands::utils::args::{ExtensionOverrideArgs, PositionalComponentArgs};
use homeboy_core::lab_contract::LabWorkspaceModePolicy;

#[derive(Args)]
pub struct BatchArgs {
    #[command(flatten)]
    pub comp: PositionalComponentArgs,

    /// Comma-separated pull request numbers from the same remote, in merge order
    #[arg(long, value_delimiter = ',', required = true)]
    prs: Vec<u64>,

    /// Remote target branch (defaults to the remote's HEAD)
    #[arg(long)]
    target: Option<String>,

    /// Git remote advertising refs/pull/<number>/head
    #[arg(long, default_value = "origin")]
    remote: String,

    #[command(flatten)]
    pub extension_override: ExtensionOverrideArgs,
}

impl BatchArgs {
    pub(super) fn lab_contract(&self) -> LabCommandContract {
        let mut contract = LabCommandContract::portable("review batch", None, true, &["git"]);
        // Batch needs a real repository with an origin, even without a
        // --changed-since flag. All probes must run against the same pinned refs.
        contract.workspace_mode_policy = LabWorkspaceModePolicy::GitCheckoutRequired;
        contract
    }
}

pub(super) fn run(child: BatchArgs, parent: ReviewArgs) -> CmdResult<BatchReport> {
    let component = load_component_with_deadline(&child.comp, ReviewPreflightDeadline::start())?;
    let report = batch::run(
        &component,
        &child.remote,
        child.target.as_deref(),
        &child.prs,
        |path| {
            let (review, code) = run_umbrella(ReviewArgs {
                command: None,
                run_id: None,
                comp: PositionalComponentArgs {
                    component: Some(component.id.clone()),
                    path: Some(path.to_string_lossy().into_owned()),
                },
                extension_override: child.extension_override.clone(),
                changed: Default::default(),
                summary: true,
                ci_profile: None,
                ai: false,
                ai_timeout_seconds: parent.ai_timeout_seconds,
                report: None,
                banner: Vec::new(),
                baseline_args: parent.baseline_args.clone(),
            })?;
            if code >= 2
                || (code == 0
                    && !review
                        .test
                        .output
                        .as_ref()
                        .is_some_and(|test| test.status == "passed"))
            {
                return Err(Error::validation_invalid_argument(
                    "review batch",
                    "component review did not produce a conclusive gate result",
                    None,
                    None,
                ));
            }
            Ok(GateRun {
                passed: code == 0,
                evidence: vec![serde_json::to_value(review.artifact)
                    .map_err(|err| Error::internal_unexpected(err.to_string()))?],
            })
        },
    )?;
    let exit = i32::from(report.status != "passed");
    Ok((report, exit))
}
