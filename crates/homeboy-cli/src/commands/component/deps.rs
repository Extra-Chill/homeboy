use clap::{Args, Subcommand};

#[derive(Args)]
pub struct DepsArgs {
    #[command(subcommand)]
    command: DepsCommand,
}

#[derive(Subcommand)]
enum DepsCommand {
    /// Inspect dependency constraints and locked package versions
    Status {
        /// Component ID. When omitted, auto-detected from CWD.
        component: Option<String>,

        /// Limit output to one package.
        #[arg(long, value_name = "PACKAGE")]
        package: Option<String>,

        /// Workspace path to operate on directly.
        #[arg(long, value_name = "PATH")]
        path: Option<String>,
    },
    /// Install a component's dependencies through its detected providers
    Install {
        /// Component ID. When omitted, auto-detected from CWD.
        component: Option<String>,

        /// Workspace path to operate on directly.
        #[arg(long, value_name = "PATH")]
        path: Option<String>,
    },
    /// Prepare a checkout's dependencies, restoring from the lockfile-keyed output cache
    ///
    /// Restores each provider's declared outputs (node_modules/, vendor/) from
    /// the cache when the lockfile key matches; otherwise runs the provider
    /// install and saves its outputs to the cache. Use this to prepare a dev
    /// worktree instead of symlinking another checkout's outputs.
    Hydrate {
        /// Component ID. When omitted, auto-detected from CWD.
        component: Option<String>,

        /// Workspace path to operate on directly.
        #[arg(long, value_name = "PATH")]
        path: Option<String>,
    },
    /// Update one package through its dependency provider
    Update {
        /// Package name, e.g. example-org/block-format-bridge.
        package: String,

        /// Component ID. When omitted, auto-detected from CWD.
        component: Option<String>,

        /// New manifest constraint, e.g. ^0.4.
        #[arg(long, value_name = "CONSTRAINT")]
        to: Option<String>,

        /// Workspace path to operate on directly.
        #[arg(long, value_name = "PATH")]
        path: Option<String>,

        /// Skip provider-owned install/lockfile refresh after the manifest update.
        #[arg(long)]
        no_install: bool,

        /// Rebuild the component through its generic build capability after updating.
        #[arg(long)]
        rebuild: bool,
    },
    /// Work with declared downstream dependency stacks
    Stack {
        #[command(subcommand)]
        command: DepsStackCommand,
    },
}

#[derive(Subcommand)]
enum DepsStackCommand {
    /// List declared dependency stack edges
    Status,
    /// Plan downstream updates for an upstream component/repo
    Plan {
        /// Upstream component or repository identifier from dependency_stack[].upstream.
        upstream: String,
    },
    /// Run downstream update commands for an upstream component/repo
    Apply {
        /// Upstream component or repository identifier from dependency_stack[].upstream.
        upstream: String,

        /// New manifest constraint to pass to provider-backed default update steps.
        #[arg(long, value_name = "CONSTRAINT")]
        to: Option<String>,

        /// Print the command plan without running commands.
        #[arg(long)]
        dry_run: bool,

        /// Skip provider-owned install/lockfile refresh after each manifest update.
        #[arg(long)]
        no_install: bool,

        /// Rebuild each downstream component through its generic build capability.
        #[arg(long)]
        rebuild: bool,
    },
    /// Report declared edges against each source's newest release
    ///
    /// Exit status gates on the result: 0 when every edge is current, 1 when
    /// at least one edge is behind, 2 when at least one edge is unresolvable
    /// and none are behind. An unresolvable edge never reads as current.
    Outdated {
        /// Component ID. When omitted, auto-detected from CWD.
        component: Option<String>,
    },
    /// Roll declared edges forward to each source's newest release
    ///
    /// Runs the outdated evaluation, then applies each behind edge through
    /// its existing update path. Does not commit, push, or open PRs. Exit
    /// status gates on the result: 0 when nothing is behind or everything
    /// behind updated cleanly, 1 when at least one edge failed to update,
    /// 2 when at least one edge was unresolvable and none failed.
    Refresh {
        /// Component ID. When omitted, auto-detected from CWD.
        component: Option<String>,

        /// Downstream checkout path to operate on directly.
        #[arg(long, value_name = "PATH")]
        path: Option<String>,

        /// Print the refresh plan without changing anything.
        #[arg(long)]
        dry_run: bool,

        /// Skip provider-owned install/lockfile refresh after each manifest update.
        #[arg(long)]
        no_install: bool,
    },
}

impl DepsArgs {
    pub(crate) fn run(self) -> homeboy::core::Result<(serde_json::Value, i32)> {
        match self.command {
            DepsCommand::Status {
                component,
                package,
                path,
            } => {
                let output = homeboy::core::deps::status_value(
                    component.as_deref(),
                    path.as_deref(),
                    package.as_deref(),
                )?;
                Ok((output, 0))
            }
            DepsCommand::Install { component, path } => {
                let output =
                    homeboy::core::deps::install_value(component.as_deref(), path.as_deref())?;
                Ok((output, 0))
            }
            DepsCommand::Hydrate { component, path } => {
                let output =
                    homeboy::core::deps::hydrate_value(component.as_deref(), path.as_deref())?;
                Ok((output, 0))
            }
            DepsCommand::Update {
                package,
                component,
                to,
                path,
                no_install,
                rebuild,
            } => {
                let output = homeboy::core::deps::update_value(
                    component.as_deref(),
                    path.as_deref(),
                    &package,
                    to.as_deref(),
                    !no_install,
                    rebuild,
                )?;
                Ok((output, 0))
            }
            DepsCommand::Stack { command } => match command {
                DepsStackCommand::Status => {
                    let output = homeboy::core::deps::stack_status_value()?;
                    Ok((output, 0))
                }
                DepsStackCommand::Plan { upstream } => {
                    let output = homeboy::core::deps::stack_plan_value(&upstream)?;
                    Ok((output, 0))
                }
                DepsStackCommand::Apply {
                    upstream,
                    to,
                    dry_run,
                    no_install,
                    rebuild,
                } => {
                    let output = homeboy::core::deps::stack_apply_value(
                        &upstream,
                        to.as_deref(),
                        dry_run,
                        !no_install,
                        rebuild,
                    )?;
                    Ok((output, 0))
                }
                DepsStackCommand::Outdated { component } => {
                    let (output, exit_code) =
                        homeboy::core::deps::stack_outdated_value_with_exit_code(
                            component.as_deref(),
                        )?;
                    Ok((output, exit_code))
                }
                DepsStackCommand::Refresh {
                    component,
                    path,
                    dry_run,
                    no_install,
                } => {
                    let (output, exit_code) =
                        homeboy::core::deps::stack_refresh_value_with_exit_code(
                            component.as_deref(),
                            path.as_deref(),
                            dry_run,
                            !no_install,
                        )?;
                    Ok((output, exit_code))
                }
            },
        }
    }
}
