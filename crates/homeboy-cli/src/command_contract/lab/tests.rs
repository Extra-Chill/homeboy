//! Guards for the Lab help-visibility path table (#11141).
//!
//! `LAB_VISIBLE_COMMAND_PATHS` decides which subcommands advertise the Lab
//! placement/runner flags in `--help`. That is a second source of truth for "is
//! this path Lab-portable", parallel to each command's `lab_contract()`, and
//! until now NOTHING asserted the two agreed — the table was a `matches!` arm
//! chain, so it could not even be enumerated.
//!
//! Drift between the two is not cosmetic. A path missing from the table hides
//! `--placement`/`--runner` on a command that honours them, so the capability
//! is undiscoverable; a path present in the table with no contract advertises
//! flags that silently do nothing. The comparable class of bug in the safety
//! registry (#10313) was a declared path spelling clap does not expose, which
//! is likewise unobservable here without a test.

use super::{lab_cli_arguments_are_visible_for_path, LAB_VISIBLE_COMMAND_PATHS};
use crate::cli_surface::{current_command_surface, Cli, CommandSurfaceEntry};
use clap::{CommandFactory, FromArgMatches, Parser};

fn cook_command(command: clap::Command) -> clap::Command {
    command
        .find_subcommand("agent-task")
        .expect("agent-task command")
        .find_subcommand("cook")
        .expect("cook command")
        .clone()
}

#[test]
fn cook_help_snapshot_is_task_first_and_full_help_retains_advanced_controls() {
    let mut compact = cook_command(Cli::command_with_scoped_lab_args());
    let compact = compact.render_help().to_string();
    let mut full = cook_command(Cli::command_with_scoped_lab_args());
    let full = full.render_long_help().to_string();

    assert!(compact.contains("Quick start:"), "{compact}");
    assert!(compact.contains("--repo <REPO>"), "{compact}");
    assert!(compact.contains("--task-url <URL>"), "{compact}");
    assert!(compact.contains("--backend <BACKEND>"), "{compact}");
    assert!(compact.contains("--preview"), "{compact}");
    assert!(!compact.contains("--detach"), "{compact}");
    assert!(compact.contains("--help-full"), "{compact}");
    // Resource admission directs operators to this explicit local override, so
    // it must remain discoverable in the compact task-dispatch help.
    assert!(compact.contains("--placement <PLACEMENT>"), "{compact}");
    assert!(compact.contains("`auto` (default)"), "{compact}");
    assert!(
        compact.contains("`local` is an explicit authorized override"),
        "{compact}"
    );
    assert!(!compact.contains("--runner <RUNNER_ID>"), "{compact}");
    assert!(!compact.contains("--base <"), "{compact}");
    assert!(!compact.contains("--head <"), "{compact}");
    assert!(full.contains("--provider-argv"), "{full}");
    assert!(full.contains("--selector <PROVIDER_ID>"), "{full}");
    for advanced in [
        "--placement",
        "--private-verify",
        "--gate-env",
        "--provider-config",
        "--require-acceptance",
        "--base",
        "--head",
    ] {
        assert!(full.contains(advanced), "missing {advanced}:\n{full}");
    }

    // The routine path stays readable while the complete reference remains
    // deliberately available through `--help-full`.
    assert!(
        compact.len() <= 6_100,
        "compact Cook help is {} bytes",
        compact.len()
    );
    assert!(
        full.len() > compact.len() * 2,
        "full Cook help is not materially larger"
    );
}

/// #19701: `recover --regate` places its gates by `--placement`, so recover
/// help names it without advertising the Lab offload flags recover never uses.
#[test]
fn recover_help_lists_placement_but_not_lab_offload_flags() {
    let mut recover = Cli::command_with_scoped_lab_args()
        .find_subcommand("agent-task")
        .expect("agent-task command")
        .find_subcommand("recover")
        .expect("recover command")
        .clone();
    let help = recover.render_long_help().to_string();
    let public_help = Cli::command_with_scoped_lab_args()
        .try_get_matches_from(["homeboy", "agent-task", "recover", "--help"])
        .unwrap_err()
        .to_string();
    assert_eq!(
        public_help
            .lines()
            .filter(|line| line.starts_with("      --"))
            .count(),
        65, // Includes the inline and file must-pass gate options.
        "{public_help}"
    );
    assert!(public_help.contains("      --detach"), "{public_help}");
    assert!(public_help.contains("      --publish\n"), "{public_help}");
    for flag in [
        "--verify-require-pass <COMMAND>",
        "--verify-require-pass-file <PATH>",
    ] {
        assert!(public_help.contains(flag), "missing {flag}:\n{public_help}");
    }
    assert!(help.contains("--wait[=<DURATION>]"), "{help}");
    assert!(help.contains("--placement <PLACEMENT>"), "{help}");
    assert!(help.contains("--placement local"), "{help}");
    assert!(!help.contains("--runner <RUNNER_ID>"), "{help}");
    assert!(!help.contains("--allow-dirty-lab-workspace"), "{help}");

    let cli = Cli::command_with_scoped_lab_args()
        .try_get_matches_from([
            "homeboy",
            "agent-task",
            "recover",
            "cook-1",
            "--regate",
            "--placement",
            "local",
        ])
        .expect("recover accepts --placement after its subcommand");
    let cli = Cli::from_arg_matches(&cli).expect("typed recover");
    assert_eq!(cli.placement, crate::cli_surface::Placement::Local);
}

#[test]
fn scoped_command_tree_has_valid_argument_relationships() {
    Cli::command_with_scoped_lab_args().debug_assert();
}

/// A parseable invocation at each Lab-visible path.
///
/// Help visibility is per-PATH; a Lab contract is resolved per-INVOCATION.
/// Several commands only carry a contract for a particular argument shape
/// (`retry --run`,
/// a subcommand whose portability is flag-dependent), which is precisely why the flags are
/// advertised on the path: the operator needs them discoverable in order to
/// reach that shape. So the claim under test is "there exists an invocation at
/// this path with a Lab contract", and these are those invocations.
///
/// Required arguments below are the ones clap actually demands; a path whose
/// required arguments change fails here loudly rather than skipping silently.
const REPRESENTATIVE_INVOCATIONS: &[&[&str]] = &[
    &["agent-task", "cook", "--to-worktree", "repo@slug"],
    &["agent-task", "run-plan", "--plan", "-"],
    &["agent-task", "run", "run-1"],
    &["agent-task", "status", "run-1"],
    &["runs", "logs", "run-1"],
    // Only Cook ids route to Lab; observation runs stay controller-local.
    &["runs", "artifacts", "agent-task-run-1"],
    &["runs", "evidence", "agent-task-run-1"],
    &["agent-task", "review", "run-1"],
    // Only `--run` executes; the bare form is local retry bookkeeping.
    &["agent-task", "retry", "run-1", "--run"],
    &["agent-task", "providers"],
    &[
        "agent-task",
        "fanout",
        "cook-batch",
        "--repo",
        "owner/repo",
        "https://example.test/issues/1",
    ],
    &["agent-task", "auth", "status"],
    // Listing is local metadata discovery until a runner is queried.
    &["review"],
    &["review", "lint"],
    &["review", "test"],
    &["workload", "run", "--kind", "example"],
    &["rig", "check", "target"],
    &["worktree", "cleanup"],
    &["extension", "update"],
    &["extension", "refresh", "source"],
    &[
        "extension",
        "dev-run",
        "--source",
        "source",
        "--runner",
        "runner-1",
        "extension-1",
        "command",
    ],
    // Manifest/cached-readiness inspection remains controller-local. The
    // explicit live probe is the only `extension show` shape that uses Lab.
    &["extension", "show", "extension-1", "--live-readiness"],
];

fn owned(path: &[&str]) -> Vec<String> {
    path.iter().map(|segment| segment.to_string()).collect()
}

/// The declared table is what `lab_cli_arguments_are_visible_for_path` answers
/// with. Without this the tests below could pass against a table the help
/// surface never consults.
#[test]
fn every_declared_path_is_visible_and_undeclared_paths_are_not() {
    for path in LAB_VISIBLE_COMMAND_PATHS {
        assert!(
            lab_cli_arguments_are_visible_for_path(&owned(path)),
            "declared Lab-visible path `{}` is not visible",
            path.join(" ")
        );
    }

    // The root has no path, and `contract manifest` is the non-portable
    // subcommand a previous refactor wrongly advertised these flags on.
    for path in [
        vec![],
        vec!["extension", "contract"],
        vec!["extension", "contract", "manifest"],
    ] {
        assert!(
            !lab_cli_arguments_are_visible_for_path(&owned(&path)),
            "`{}` must not advertise Lab placement flags",
            path.join(" ")
        );
    }
}

/// Every Lab-visible path must resolve to a real node in the clap-derived
/// command surface.
///
/// This is the #10313 guard applied to help visibility: a declared path that
/// clap does not expose can never match, so the placement flags are hidden
/// forever on a command that supports them, with no error anywhere.
#[test]
fn every_lab_visible_path_resolves_to_a_clap_surface_node() {
    fn resolves(entries: &[CommandSurfaceEntry], path: &[&str]) -> bool {
        let Some((first, rest)) = path.split_first() else {
            return true;
        };

        entries
            .iter()
            .find(|entry| entry.name == *first)
            .is_some_and(|entry| resolves(&entry.subcommands, rest))
    }

    let surface = current_command_surface();

    for path in LAB_VISIBLE_COMMAND_PATHS {
        assert!(
            resolves(&surface.commands, path),
            "Lab-visible path `{}` is not a path in the clap command surface",
            path.join(" ")
        );
    }
}

/// The path table may only refine the registry, never contradict it.
///
/// `CommandSpec.lab_supported` is the declared answer to "does this command
/// family route to Lab at all". A Lab-visible path under a command the registry
/// does not declare Lab-supported is one table disagreeing with another — the
/// exact shape of #8025/#9375/#9428/#9763, where a private copy of one
/// workload's taxonomy drifted from the copy that governed behavior.
#[test]
fn lab_visible_paths_stay_within_the_registry_lab_supported_commands() {
    let declared = LAB_VISIBLE_COMMAND_PATHS
        .iter()
        .filter_map(|path| path.first().copied())
        .collect::<std::collections::BTreeSet<_>>();
    let registered = crate::command_contract::COMMAND_SPECS
        .iter()
        .filter(|spec| spec.lab_supported)
        .map(|spec| spec.name)
        .collect::<std::collections::BTreeSet<_>>();

    assert_eq!(
        declared, registered,
        "the Lab help-visibility table and `CommandSpec.lab_supported` must describe the same command families"
    );
}

/// The agreement the issue says nothing asserts (#11141).
///
/// Help visibility is per-path; a Lab contract is per-invocation. The honest
/// claim is that SOME invocation at each Lab-visible path carries a Lab
/// contract — if none does, the flags are pure noise in `--help`.
#[test]
fn every_lab_visible_path_has_an_invocation_with_a_lab_contract() {
    assert_eq!(
        REPRESENTATIVE_INVOCATIONS.len(),
        LAB_VISIBLE_COMMAND_PATHS.len(),
        "every Lab-visible path needs a representative invocation"
    );

    for (path, invocation) in LAB_VISIBLE_COMMAND_PATHS
        .iter()
        .zip(REPRESENTATIVE_INVOCATIONS)
    {
        assert!(
            invocation.starts_with(path),
            "representative invocation `{}` is not an invocation of `{}`",
            invocation.join(" "),
            path.join(" ")
        );

        let argv = std::iter::once("homeboy")
            .chain(invocation.iter().copied())
            .collect::<Vec<_>>();
        let matches = Cli::command()
            .try_get_matches_from(&argv)
            .unwrap_or_else(|error| panic!("`{}` should parse: {error}", argv.join(" ")));
        let command = Cli::from_arg_matches(&matches)
            .expect("validated arguments should parse")
            .command;

        let route = command.lab_route().expect("built-in route resolves");
        assert!(
            route.lab_contract().is_some(),
            "`{}` advertises the Lab placement flags in --help but `{}` resolves no Lab contract",
            path.join(" "),
            argv.join(" ")
        );
    }
}

/// `extension update` / `converge` / a Git-sourced `extension refresh` act on
/// the runner's installed extension, so a Lab handoff must not snapshot or
/// upload the invocation cwd (#19405). A refresh from an existing local path
/// still ships that path.
#[test]
fn installed_extension_lab_handoffs_are_workspace_less() {
    use crate::command_contract::{LabSourcePathMode, LabWorkspaceModePolicy};

    let contract_for = |args: &[&str]| {
        Cli::try_parse_from(args)
            .expect("CLI args should parse")
            .command
            .lab_contract()
            .unwrap_or_else(|| panic!("{args:?} must carry a Lab contract"))
    };

    for (args, label) in [
        (
            ["homeboy", "extension", "update", "wordpress"].as_slice(),
            crate::command_contract::spec::EXTENSION_UPDATE_LAB_LABEL,
        ),
        (
            ["homeboy", "extension", "update", "--all"].as_slice(),
            crate::command_contract::spec::EXTENSION_UPDATE_LAB_LABEL,
        ),
        (
            ["homeboy", "extension", "converge"].as_slice(),
            crate::command_contract::spec::EXTENSION_UPDATE_LAB_LABEL,
        ),
        (
            [
                "homeboy",
                "extension",
                "refresh",
                "https://github.com/Extra-Chill/homeboy-extensions.git",
            ]
            .as_slice(),
            crate::command_contract::spec::EXTENSION_REFRESH_LAB_LABEL,
        ),
    ] {
        let contract = contract_for(args);
        assert_eq!(contract.hot_label, label, "{args:?}");
        assert_eq!(
            contract.source_path_mode,
            LabSourcePathMode::RunnerResident,
            "{args:?} must not materialize the invocation cwd"
        );
        assert_eq!(
            contract.workspace_mode_policy,
            LabWorkspaceModePolicy::RunnerResident,
            "{args:?} must not snapshot the invocation cwd"
        );
        assert!(!contract.routing_policy.default_lab_offload, "{args:?}");
    }

    let local_source = tempfile::tempdir().expect("local extension source");
    let local_source = local_source.path().to_str().expect("utf-8 path");
    let contract = contract_for(&["homeboy", "extension", "refresh", local_source]);
    assert_eq!(contract.source_path_mode, LabSourcePathMode::CwdOrPathFlag);
    assert_ne!(
        contract.workspace_mode_policy,
        LabWorkspaceModePolicy::RunnerResident,
        "a local-path refresh still ships its source workspace"
    );
}
