//! Lab gates run in the agent stage's workspace when it still holds exactly
//! the candidate (#20749).
//!
//! An agent stage on a Lab runner has already materialized the repository and
//! hydrated its dependencies there. A gate for the candidate it produced on the
//! same runner runs in that workspace instead of transferring, preparing and
//! hydrating a fresh one. Reuse never weakens candidate integrity: the
//! workspace must be a live registered runner workspace whose repository root
//! HEAD is the candidate commit, whose HEAD tree is the candidate tree, and
//! whose worktree has no tracked or untracked (non-ignored) changes. Ignored
//! hydration outputs are the only extra content allowed, and nothing is ever
//! committed from the workspace. The runner verifies the candidate again
//! before the gate command runs.
//!
//! When the gate hydrates dependencies, the stage's hydration must still be
//! valid for the candidate: every provider declares its lockfile inputs and
//! outputs, the candidate did not change those inputs since the workspace was
//! hydrated, and the outputs are present.
//!
//! Anything else falls back to a fresh materialization, and the decision is
//! recorded as `gate.workspace_reuse` (`reused` or `rejected` with its reason).

use std::path::Path;

use homeboy_agents::agent_task_gate::placement::LabGateRequest;
use homeboy_agents::agent_task_promotion::AgentTaskPromotionCandidate;
use homeboy_control_plane_contract::cook_summary::GateWorkspaceReuse;
use homeboy_core::error::posix_quote_arg;
use homeboy_core::{Error, Result};

/// The runner workspace an agent stage produced its candidate in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AgentStageWorkspace {
    pub(super) runner_id: String,
    pub(super) remote_path: String,
}

impl AgentStageWorkspace {
    /// The current Cook attempt's agent-stage workspace, from its run record.
    pub(super) fn of_current_attempt() -> Option<Self> {
        let (_, run_id) = homeboy_core::observation::phase_context::current()?;
        let record = homeboy_agents::agent_task_lifecycle::status(&run_id).ok()?;
        let remote_path = record
            .metadata()
            .get("remote_workspace")?
            .as_str()?
            .trim()
            .to_string();
        if !remote_path.starts_with('/') {
            return None;
        }
        Some(Self {
            runner_id: record.runner_id()?.to_string(),
            remote_path,
        })
    }
}

/// A verified agent-stage workspace a gate runs in. The agent stage owns its
/// lifecycle, so the gate never reaps it. The lock keeps a second gate on this
/// controller from running in it at the same time.
pub(super) struct ReusedWorkspace {
    pub(super) workspace_ref: String,
    pub(super) snapshot_identity: String,
    _exclusive: std::fs::File,
}

/// The candidate workspace a gate job runs in.
pub(super) enum CandidateWorkspace {
    Materialized(Box<super::GateWorkspace>),
    Reused(ReusedWorkspace),
}

impl CandidateWorkspace {
    pub(super) fn workspace_ref(&self) -> &str {
        match self {
            Self::Materialized(workspace) => &workspace.sync.workspace_ref,
            Self::Reused(workspace) => &workspace.workspace_ref,
        }
    }

    pub(super) fn evidence(&self) -> (String, String) {
        match self {
            Self::Materialized(workspace) => (
                workspace.sync.snapshot_identity.clone(),
                workspace.sync.workspace_cleanliness.clone(),
            ),
            Self::Reused(workspace) => (
                workspace.snapshot_identity.clone(),
                "agent_workspace_reused".to_string(),
            ),
        }
    }

    pub(super) fn is_reused(&self) -> bool {
        matches!(self, Self::Reused(_))
    }

    pub(super) fn admitted(&mut self, job_id: &str, daemon_generation: Option<&str>) {
        if let Self::Materialized(workspace) = self {
            workspace.admitted(job_id, daemon_generation);
        }
    }

    pub(super) fn terminal(&mut self, outcome: crate::WorkspaceTerminalOutcome) {
        if let Self::Materialized(workspace) = self {
            workspace.terminal(outcome);
        }
    }

    pub(super) fn settled_setup(
        &mut self,
        setup: &[homeboy_agents::agent_task_gate::AgentTaskGateSetupEvidence],
    ) {
        if let Self::Materialized(workspace) = self {
            workspace.settled_setup(setup);
        }
    }
}

/// Choose the gate's candidate workspace: the verified agent-stage workspace,
/// else a fresh materialization. Returns the recorded reuse decision, if the
/// gate was eligible for one.
pub(super) fn select_candidate_workspace(
    request: &LabGateRequest,
    cwd: &Path,
    run_id: &str,
    control: &crate::WorkspaceControl,
    agent: Option<AgentStageWorkspace>,
) -> Result<(CandidateWorkspace, Option<GateWorkspaceReuse>)> {
    // Readiness probes run no gate and non-Git candidates are refused by the
    // materializer; neither has a reuse decision to record.
    let eligible = !request.preflight_only
        && matches!(request.candidate, AgentTaskPromotionCandidate::Git { .. });
    let mut decision = None;
    if eligible {
        let phase = super::gate_materialize_phase(request);
        let verified = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .time_ok(format!("{phase}.workspace_reuse"), || {
                verify_agent_workspace(request, cwd, agent.as_ref())
            });
        let record = GateWorkspaceReuse {
            gate: request.label.clone(),
            outcome: if verified.is_ok() {
                "reused"
            } else {
                "rejected"
            }
            .to_string(),
            reason: verified.as_ref().err().map(|reason| reason.to_string()),
        };
        homeboy_core::observation::phase_context::record_gate_workspace_reuse(&record);
        decision = Some(record);
        if let Ok(workspace) = verified {
            return Ok((CandidateWorkspace::Reused(workspace), decision));
        }
    }
    let workspace = super::materialize_gate_candidate(request, cwd, run_id, control)?;
    Ok((
        CandidateWorkspace::Materialized(Box::new(workspace)),
        decision,
    ))
}

/// Why a gate did not reuse the agent-stage workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Rejection {
    NoAgentWorkspace,
    DifferentRunner,
    WorkspaceMissing,
    WorkspaceUnavailable(String),
    WorkspaceBusy,
    NotRepositoryRoot,
    HeadMismatch,
    TreeMismatch,
    Dirty,
    DependencyPlanUnavailable,
    DependencyInputsUndeclared,
    DependencyInputsChanged,
    DependencyOutputsMissing,
    ProbeFailed,
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            Self::NoAgentWorkspace => "no_agent_workspace",
            Self::DifferentRunner => "different_runner",
            Self::WorkspaceMissing => "workspace_missing",
            Self::WorkspaceUnavailable(reason) => return f.write_str(reason),
            Self::WorkspaceBusy => "workspace_busy",
            Self::NotRepositoryRoot => "not_repository_root",
            Self::HeadMismatch => "head_mismatch",
            Self::TreeMismatch => "tree_mismatch",
            Self::Dirty => "dirty",
            Self::DependencyPlanUnavailable => "dependency_plan_unavailable",
            Self::DependencyInputsUndeclared => "dependency_inputs_undeclared",
            Self::DependencyInputsChanged => "dependency_inputs_changed",
            Self::DependencyOutputsMissing => "dependency_outputs_missing",
            Self::ProbeFailed => "probe_failed",
        };
        f.write_str(reason)
    }
}

fn verify_agent_workspace(
    request: &LabGateRequest,
    cwd: &Path,
    agent: Option<&AgentStageWorkspace>,
) -> std::result::Result<ReusedWorkspace, Rejection> {
    let AgentTaskPromotionCandidate::Git { fingerprint } = &request.candidate else {
        unreachable!("only Git candidates are eligible for workspace reuse");
    };
    let agent = agent.ok_or(Rejection::NoAgentWorkspace)?;
    if agent.runner_id != request.runner_id {
        return Err(Rejection::DifferentRunner);
    }
    let snapshot =
        crate::workspace::workspace_snapshot_at_path(&agent.runner_id, &agent.remote_path)
            .map_err(|_| Rejection::ProbeFailed)?
            .ok_or(Rejection::WorkspaceMissing)?;
    let lease = snapshot
        .workspace_lease
        .as_deref()
        .ok_or_else(|| Rejection::WorkspaceUnavailable("workspace_unregistered".into()))?;
    // The same resolution the runner applies to the gate job's workspace ref:
    // a reaped, expired or terminal workspace is refused here, not mid-gate.
    let resolved = crate::resolve_workspace_ref(&agent.runner_id, lease).map_err(|error| {
        match error.details["reason"].as_str() {
            Some("workspace_ref_missing") => Rejection::WorkspaceMissing,
            Some(reason) => {
                Rejection::WorkspaceUnavailable(reason.replacen("workspace_ref_", "workspace_", 1))
            }
            None => Rejection::ProbeFailed,
        }
    })?;
    let exclusive = exclusive_use(&agent.runner_id, &resolved.remote_path)?;
    let dependencies = if request.environment.hydrate_dependencies {
        Some(dependency_checks(cwd, &resolved.remote_path)?)
    } else {
        None
    };
    let facts = probe(
        &agent.runner_id,
        &resolved.remote_path,
        snapshot.source_commit.as_deref(),
        dependencies.as_ref(),
    )
    .map_err(|_| Rejection::ProbeFailed)?;
    if facts.top != resolved.remote_path {
        return Err(Rejection::NotRepositoryRoot);
    }
    if facts.head != fingerprint.head {
        return Err(Rejection::HeadMismatch);
    }
    if facts.tree != fingerprint.tree {
        return Err(Rejection::TreeMismatch);
    }
    if facts.dirty {
        return Err(Rejection::Dirty);
    }
    if dependencies.is_some() {
        match facts.inputs_unchanged {
            Some(true) => {}
            Some(false) => return Err(Rejection::DependencyInputsChanged),
            None => return Err(Rejection::DependencyInputsUndeclared),
        }
        if !facts.outputs_present {
            return Err(Rejection::DependencyOutputsMissing);
        }
    }
    Ok(ReusedWorkspace {
        workspace_ref: resolved.workspace_ref,
        snapshot_identity: snapshot.snapshot_identity,
        _exclusive: exclusive,
    })
}

/// Hold a controller-local lock on the workspace for this gate's lifetime. A
/// workspace another gate is using is not shared; this gate materializes its
/// own.
fn exclusive_use(
    runner_id: &str,
    remote_path: &str,
) -> std::result::Result<std::fs::File, Rejection> {
    let directory = std::env::temp_dir().join("homeboy-gate-workspace-reuse");
    std::fs::create_dir_all(&directory).map_err(|_| Rejection::ProbeFailed)?;
    let key = homeboy_engine_primitives::content_hash::sha256_hex(
        format!("{runner_id}\0{remote_path}").as_bytes(),
    );
    let file = std::fs::File::create(directory.join(format!("{key}.lock")))
        .map_err(|_| Rejection::ProbeFailed)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(Rejection::WorkspaceBusy),
        Err(std::fs::TryLockError::Error(_)) => Err(Rejection::ProbeFailed),
    }
}

/// Dependency inputs (repository-relative lockfile paths) and output checks
/// the provider plan declares for this repository.
struct DependencyChecks {
    inputs: Vec<String>,
    output_checks: Vec<String>,
}

fn dependency_checks(
    cwd: &Path,
    remote_path: &str,
) -> std::result::Result<DependencyChecks, Rejection> {
    let plan = homeboy_core::deps::dependency_install_plan(cwd)
        .map_err(|_| Rejection::DependencyPlanUnavailable)?;
    let mut inputs = Vec::new();
    for step in &plan {
        if step.cache_key_files.is_empty() {
            return Err(Rejection::DependencyInputsUndeclared);
        }
        for file in &step.cache_key_files {
            let path = Path::new(&step.workspace_relative_root).join(file);
            inputs.push(path.display().to_string());
        }
    }
    let output_checks =
        crate::lab::offload::declared_output_checks_for_complete_plan(remote_path, &plan)
            .map_err(|_| Rejection::DependencyPlanUnavailable)?
            .ok_or(Rejection::DependencyInputsUndeclared)?;
    Ok(DependencyChecks {
        inputs,
        output_checks,
    })
}

/// What the runner observed in the workspace.
#[derive(Debug)]
struct ProbeFacts {
    top: String,
    head: String,
    tree: String,
    dirty: bool,
    /// `None` when the hydrated base is unknown or the inputs cannot be diffed.
    inputs_unchanged: Option<bool>,
    outputs_present: bool,
}

/// Observe the workspace with one runner-side script. `$1` is the commit the
/// workspace was materialized (and hydrated) at; later arguments are the
/// dependency input paths.
const PROBE_SCRIPT: &str = r#"
top=$(git rev-parse --show-toplevel) || exit 3
head=$(git rev-parse --verify HEAD) || exit 3
tree=$(git rev-parse --verify 'HEAD^{tree}') || exit 3
printf 'top=%s\nhead=%s\ntree=%s\n' "$top" "$head" "$tree"
if [ -n "$(git status --porcelain=v1 --untracked-files=all)" ]; then echo dirty=1; else echo dirty=0; fi
base=$1
shift
if [ -z "$base" ]; then
  echo inputs=unknown
elif git diff --quiet "$base" HEAD -- "$@" 2>/dev/null; then
  echo inputs=unchanged
elif [ $? -eq 1 ]; then
  echo inputs=changed
else
  echo inputs=unknown
fi
"#;

fn probe(
    runner_id: &str,
    remote_path: &str,
    hydrated_at: Option<&str>,
    dependencies: Option<&DependencyChecks>,
) -> Result<ProbeFacts> {
    let output_checks = dependencies
        .map(|checks| checks.output_checks.join(" && "))
        .filter(|checks| !checks.is_empty())
        .unwrap_or_else(|| "true".to_string());
    let script = format!(
        "{PROBE_SCRIPT}if {{ {output_checks}; }} >/dev/null 2>&1; then echo outputs=1; else echo outputs=0; fi\n"
    );
    let mut args = vec![hydrated_at.unwrap_or_default().to_string()];
    if let Some(dependencies) = dependencies {
        // No inputs means no provider: nothing the candidate could change.
        if dependencies.inputs.is_empty() {
            args = vec![String::new()];
        } else {
            args.extend(dependencies.inputs.iter().cloned());
        }
    }
    let stdout = run_on_runner(runner_id, remote_path, &script, &args)?;
    let field = |name: &str| {
        stdout
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name}=")))
            .map(str::to_string)
            .ok_or_else(|| {
                Error::internal_unexpected(format!("workspace probe did not report `{name}`"))
            })
    };
    let inputs = field("inputs")?;
    Ok(ProbeFacts {
        top: field("top")?,
        head: field("head")?,
        tree: field("tree")?,
        dirty: field("dirty")? != "0",
        inputs_unchanged: match inputs.as_str() {
            "unchanged" => Some(true),
            "changed" => Some(false),
            _ => dependencies
                .is_some_and(|checks| checks.inputs.is_empty())
                .then_some(true),
        },
        outputs_present: field("outputs")? == "1",
    })
}

fn run_on_runner(
    runner_id: &str,
    remote_path: &str,
    script: &str,
    args: &[String],
) -> Result<String> {
    let runner = crate::load(runner_id)?;
    match runner.kind {
        crate::RunnerKind::Local => {
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(script)
                .arg("sh")
                .args(args)
                .current_dir(remote_path)
                .output()
                .map_err(|error| {
                    Error::internal_io(error.to_string(), Some("probe gate workspace".into()))
                })?;
            if !output.status.success() {
                return Err(Error::internal_unexpected(
                    "gate workspace probe failed".to_string(),
                ));
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        crate::RunnerKind::Ssh => {
            let (_server, mut client) = crate::workspace::ssh_client_for_runner(&runner)?;
            client.env.extend(runner.env.clone());
            let command = format!(
                "cd {} && sh -c {} sh {}",
                posix_quote_arg(remote_path),
                posix_quote_arg(script),
                args.iter()
                    .map(|arg| posix_quote_arg(arg))
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            let output = client.execute_with_timeout(&command, std::time::Duration::from_secs(60));
            if !output.success {
                return Err(Error::internal_unexpected(format!(
                    "gate workspace probe failed: {}",
                    output.stderr.trim()
                )));
            }
            Ok(output.stdout)
        }
    }
}
