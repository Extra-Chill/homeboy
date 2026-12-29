//! In-memory setup owned by one synchronous list of candidate gates. A job
//! borrows ownership by taking the setup out of the list; only a verified,
//! settled job can return it. Unwinding and early returns use normal workspace
//! cleanup and reconciliation, just like a standalone gate.

use std::cell::RefCell;
use std::path::Path;

use homeboy_agents::agent_task_gate::placement::{
    lab_gate_dependency_plan, LabGateDependencyPlans, LabGateRequest,
};
use homeboy_agents::agent_task_gate::{AgentTaskGateBaseRef, AgentTaskGateEnvironmentPolicy};
use homeboy_agents::agent_task_promotion::AgentTaskPromotionCandidate;
use homeboy_control_plane_contract::cook_summary::GateWorkspaceReuse;
use homeboy_core::deps::{self, DependencyInstallPlanStep};
use homeboy_core::error::posix_quote_arg;
use homeboy_core::{Error, Result};

use super::{GateResources, GateWorkspace};

thread_local! {
    static SETUP: RefCell<Option<AttemptSetup>> = const { RefCell::new(None) };
}

#[derive(Default)]
pub(super) struct AttemptSetup {
    pub(super) resources: Option<GateResources>,
    pub(super) candidate: Option<SharedCandidate>,
    pub(super) rejection: Option<&'static str>,
    dependency_plans: Vec<AttemptDependencyPlans>,
}

struct AttemptDependencyPlans {
    candidate: AgentTaskPromotionCandidate,
    runner_id: String,
    checkout: std::path::PathBuf,
    environment: AgentTaskGateEnvironmentPolicy,
    roots: LabGateDependencyPlans,
}

struct SetupScope(Option<AttemptSetup>);

impl Drop for SetupScope {
    fn drop(&mut self) {
        SETUP.with(|slot| drop(slot.replace(self.0.take())));
    }
}

pub(super) fn scope() -> Box<dyn std::any::Any> {
    Box::new(SetupScope(
        SETUP.with(|slot| slot.replace(Some(AttemptSetup::default()))),
    ))
}

impl AttemptSetup {
    pub(super) fn take(request: &LabGateRequest) -> Option<Self> {
        if request.preflight_only {
            return None;
        }
        SETUP.with(|slot| slot.borrow_mut().as_mut().map(std::mem::take))
    }

    pub(super) fn settle_candidate(
        &mut self,
        request: &LabGateRequest,
        mut candidate: SharedCandidate,
        receipt: &super::LabGateReceipt,
        plan: Option<Vec<DependencyInstallPlanStep>>,
        skip_hydration: bool,
    ) {
        // An incompatible gate ran in a disposable checkout, not the one
        // parked in the attempt. It cannot replace or invalidate that setup.
        if self.candidate.is_some() {
            return;
        }
        use homeboy_agents::agent_task_gate::{AgentTaskGateStatus, AgentTaskGateTermination};
        let completed = matches!(
            receipt.report.status,
            AgentTaskGateStatus::Succeeded | AgentTaskGateStatus::Failed
        ) && receipt.report.termination == AgentTaskGateTermination::Completed;
        if !completed
            || receipt
                .setup
                .iter()
                .any(|step| step.status == deps::DependencyHydrationStatus::Failed)
        {
            self.rejection = Some("previous_setup_failed");
            self.resources = None;
            return;
        }
        if request.environment.hydrate_dependencies
            && !skip_hydration
            && !candidate.remember_hydration(request, plan, receipt)
        {
            self.rejection = Some("dependency_plan_unavailable");
            return;
        }
        candidate.exclusive = None;
        self.candidate = Some(candidate);
        self.rejection = None;
    }

    pub(super) fn should_capture_setup_paths(
        &self,
        request: &LabGateRequest,
        reused: bool,
        skip_hydration: bool,
    ) -> bool {
        self.candidate.is_none()
            && matches!(request.candidate, AgentTaskPromotionCandidate::Git { .. })
            && (!reused || (request.environment.hydrate_dependencies && !skip_hydration))
    }

    pub(super) fn dependency_plan(
        &mut self,
        cwd: &Path,
        request: &LabGateRequest,
    ) -> Result<Vec<DependencyInstallPlanStep>> {
        let phase = super::gate_materialize_phase(request);
        homeboy_engine_primitives::phase_timing::PhaseTimer::current().time_ok(
            format!("{phase}.dependency_plan"),
            || {
                let root = homeboy_core::git::repo_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
                let checkout = request.gate_cwd(&root)?;
                // The non-Git disposition does not pin a content tree.
                if !matches!(request.candidate, AgentTaskPromotionCandidate::Git { .. }) {
                    return lab_gate_dependency_plan(&checkout, request, &mut Default::default());
                }
                let environment = hydration_environment(request);
                let index =
                    self.dependency_plans
                        .iter()
                        .position(|entry| {
                            entry.checkout == checkout
                        && entry.runner_id == request.runner_id
                        && entry.environment == environment
                        && homeboy_agents::agent_task_promotion::candidate_identity_differences(
                            &entry.candidate, &request.candidate,
                        ).is_empty()
                        })
                        .unwrap_or_else(|| {
                            let index = self.dependency_plans.len();
                            self.dependency_plans.push(AttemptDependencyPlans {
                                candidate: request.candidate.clone(),
                                runner_id: request.runner_id.clone(),
                                checkout: checkout.clone(),
                                environment,
                                roots: Default::default(),
                            });
                            index
                        });
                lab_gate_dependency_plan(
                    &checkout,
                    request,
                    &mut self.dependency_plans[index].roots,
                )
            },
        )
    }

    pub(super) fn put(self) {
        SETUP.with(|slot| *slot.borrow_mut() = Some(self));
    }
}

pub(super) struct SharedCandidate {
    pub(super) workspace: GateWorkspace,
    candidate: AgentTaskPromotionCandidate,
    base_ref: Option<AgentTaskGateBaseRef>,
    hydration: Option<Hydration>,
    exclusive: Option<std::fs::File>,
}

struct Hydration {
    environment: AgentTaskGateEnvironmentPolicy,
    plan: Vec<DependencyInstallPlanStep>,
}

impl SharedCandidate {
    pub(super) fn workspace_ref(&self) -> &str {
        &self.workspace.sync.workspace_ref
    }

    pub(super) fn prepared_dependency_roots(&self) -> Result<deps::DependencyHydrationRoots> {
        let hydration = self
            .hydration
            .as_ref()
            .expect("verified hydration to reuse");
        let workspace = Path::new(&self.workspace.sync.remote_path);
        hydration
            .plan
            .iter()
            .map(|step| {
                let cwd = deps::dependency_install_step_workspace_root(workspace, step)?;
                Ok((cwd, step.provider_id.clone()))
            })
            .collect()
    }

    pub(super) fn remember_hydration(
        &mut self,
        request: &LabGateRequest,
        plan: Option<Vec<DependencyInstallPlanStep>>,
        receipt: &super::LabGateReceipt,
    ) -> bool {
        // A controller-side plan alone does not prove that these installs ran
        // on the executing runner (which resolves its own provider manifests).
        let Some(plan) = plan else { return false };
        let root = Path::new(&self.workspace.sync.remote_path);
        if plan.len() != receipt.setup.len()
            || plan.iter().any(|step| {
                let Ok(cwd) = deps::dependency_install_step_workspace_root(root, step) else {
                    return true;
                };
                !receipt.setup.iter().any(|outcome| {
                    outcome.provider_id == step.provider_id && Path::new(&outcome.cwd) == cwd
                })
            })
        {
            return false;
        }
        self.hydration = Some(Hydration {
            environment: reuse_hydration_environment(request),
            plan,
        });
        true
    }
}

fn hydration_environment(request: &LabGateRequest) -> AgentTaskGateEnvironmentPolicy {
    let mut environment = request.environment.clone();
    environment.hydrate_dependencies = true;
    environment.timeout_source = None;
    environment.cpu_weights.clear();
    environment.lab_priority = None;
    environment
}

fn reuse_hydration_environment(request: &LabGateRequest) -> AgentTaskGateEnvironmentPolicy {
    let mut environment = hydration_environment(request);
    // These revisions tell the runner what to provision when an extension is
    // missing, not what prepared this checkout. Keep them in the plan memo key
    // so a new revision still triggers fresh plan resolution.
    for source in &mut environment.extension_sources {
        source.revision = None;
    }
    environment
}

pub(super) fn select_candidate_workspace(
    request: &LabGateRequest,
    cwd: &Path,
    run_id: &str,
    control: &crate::WorkspaceControl,
    setup: Option<&mut AttemptSetup>,
) -> Result<(SharedCandidate, bool, bool)> {
    if !request.preflight_only
        && matches!(request.candidate, AgentTaskPromotionCandidate::Git { .. })
    {
        let mut previous = setup
            .as_ref()
            .and_then(|s| s.rejection)
            .unwrap_or("no_shared_workspace");
        let mut verified = None;
        if let Some(setup) = setup {
            if let Some(mut candidate) = setup.candidate.take() {
                let phase = super::gate_materialize_phase(request);
                match homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                    .time_ok(format!("{phase}.workspace_reuse"), || {
                        verify_workspace(request, cwd, &mut candidate, setup)
                    }) {
                    Ok(()) => verified = Some(candidate),
                    Err(reason) => {
                        previous = reason;
                        if matches!(
                            reason,
                            "different_candidate"
                                | "different_sync_options"
                                | "different_runner"
                                | "dependency_plan_changed"
                        ) {
                            candidate.exclusive = None;
                            setup.candidate = Some(candidate);
                        }
                    }
                }
            }
        }
        homeboy_core::observation::phase_context::record_gate_workspace_reuse(
            &GateWorkspaceReuse {
                gate: request.label.clone(),
                outcome: if verified.is_some() {
                    "reused"
                } else {
                    "rejected"
                }
                .into(),
                reason: verified.is_none().then(|| previous.to_string()),
            },
        );
        if let Some(candidate) = verified {
            let skip_hydration =
                request.environment.hydrate_dependencies && candidate.hydration.is_some();
            return Ok((candidate, true, skip_hydration));
        }
    }
    let workspace = super::materialize_gate_candidate(request, cwd, run_id, control)?;
    Ok((
        SharedCandidate {
            workspace,
            candidate: request.candidate.clone(),
            base_ref: request.environment.base_ref.clone(),
            hydration: None,
            exclusive: None,
        },
        false,
        false,
    ))
}

pub(super) fn live_workspace(workspace: &GateWorkspace) -> std::result::Result<(), &'static str> {
    let sync = &workspace.sync;
    let resolved =
        crate::resolve_workspace_ref(&sync.runner_id, &sync.workspace_ref).map_err(|error| {
            match error.details["reason"].as_str() {
                Some("workspace_ref_missing") => "workspace_missing",
                Some("workspace_ref_expired") => "workspace_expired",
                Some("workspace_ref_refused") => "workspace_refused",
                _ => "probe_failed",
            }
        })?;
    if resolved.remote_path != sync.remote_path
        || resolved
            .source_snapshot
            .workspace_snapshot_identity
            .as_deref()
            != Some(&sync.snapshot_identity)
    {
        return Err("workspace_refused");
    }
    Ok(())
}

fn verify_workspace(
    request: &LabGateRequest,
    cwd: &Path,
    candidate: &mut SharedCandidate,
    setup: &mut AttemptSetup,
) -> std::result::Result<(), &'static str> {
    let AgentTaskPromotionCandidate::Git { fingerprint } = &request.candidate else {
        unreachable!("only Git candidates are eligible for workspace reuse");
    };
    let sync = &candidate.workspace.sync;
    if sync.runner_id != request.runner_id {
        return Err("different_runner");
    }
    let differences = homeboy_agents::agent_task_promotion::candidate_identity_differences(
        &candidate.candidate,
        &request.candidate,
    );
    if !differences.is_empty() {
        return Err("different_candidate");
    }
    if candidate.base_ref != request.environment.base_ref {
        return Err("different_sync_options");
    }
    if let Some(hydration) = &candidate.hydration {
        if request.environment.hydrate_dependencies
            && (hydration.environment != reuse_hydration_environment(request)
                || setup
                    .dependency_plan(cwd, request)
                    .map_err(|_| "dependency_plan_unavailable")?
                    != hydration.plan)
        {
            return Err("dependency_plan_changed");
        }
    }
    live_workspace(&candidate.workspace)?;
    let path = &sync.remote_path;
    candidate.exclusive = Some(exclusive_use(&sync.runner_id, path)?);
    let required_base = crate::workspace::gate_checkout_base(request)
        .filter(|base| base.required)
        .map(|base| base.revision.to_owned());
    let facts = run_on_runner(
        &sync.runner_id,
        path,
        PROBE_SCRIPT,
        required_base.as_slice(),
    )
    .map_err(|_| "probe_failed")?;
    let mut lines = facts.lines();
    if lines.next() != Some(path) {
        return Err("not_repository_root");
    }
    if lines.next() != Some(&fingerprint.head) {
        return Err("head_mismatch");
    }
    if lines.next() != Some(&fingerprint.tree) {
        return Err("tree_mismatch");
    }
    let base_available = match lines.next() {
        Some("base_ready") => true,
        Some("base_missing") => false,
        _ => return Err("probe_failed"),
    };
    if lines.next().is_some() {
        return Err("dirty");
    }
    if !base_available {
        return Err("different_sync_options");
    }
    if let Some(hydration) = &candidate.hydration {
        let mut args = Vec::new();
        // The verified clean HEAD/tree is the same tree the install ran on.
        // Require the declared inputs to actually be tracked by that tree.
        for step in &hydration.plan {
            if step.cache_key_files.is_empty() {
                return Err("dependency_inputs_undeclared");
            }
            for file in &step.cache_key_files {
                args.push(
                    Path::new(&step.workspace_relative_root)
                        .join(file)
                        .display()
                        .to_string(),
                );
            }
        }
        if !args.is_empty() {
            run_on_runner(
                &sync.runner_id,
                path,
                "for file do git cat-file -e \"HEAD:$file\" || exit 1; done",
                &args,
            )
            .map_err(|_| "dependency_inputs_changed")?;
        }
        let checks =
            crate::lab::offload::declared_output_checks_for_complete_plan(path, &hydration.plan)
                .map_err(|_| "dependency_plan_unavailable")?
                .ok_or("dependency_outputs_undeclared")?;
        if !checks.is_empty() {
            run_on_runner(&sync.runner_id, path, &checks.join(" && "), &[])
                .map_err(|_| "dependency_outputs_missing")?;
        }
    }
    use homeboy_agents::agent_task_gate::placement::{
        lab_gate_setup_paths_file, LAB_GATE_SETUP_PATHS_SCRIPT,
    };
    let result = run_on_runner(
        &sync.runner_id,
        path,
        "exec python3 -I -c \"$@\"",
        &[
            LAB_GATE_SETUP_PATHS_SCRIPT.to_string(),
            "clean".to_string(),
            if candidate.hydration.is_some() {
                "hydrated"
            } else {
                "empty"
            }
            .to_string(),
            lab_gate_setup_paths_file(path),
        ],
    )
    .map_err(|_| "cleanup_failed")?;
    match result.trim() {
        "ready" => Ok(()),
        "setup_paths_unavailable" => Err("setup_paths_unavailable"),
        "setup_paths_missing" => Err("setup_paths_missing"),
        "setup_paths_changed" => Err("setup_paths_changed"),
        _ => Err("cleanup_failed"),
    }
}

const PROBE_SCRIPT: &str = r#"
set -e
export GIT_OPTIONAL_LOCKS=0
git rev-parse --show-toplevel
git rev-parse --verify HEAD
git rev-parse --verify 'HEAD^{tree}'
if [ "$#" -eq 0 ] || GIT_NO_LAZY_FETCH=1 git rev-parse --verify --quiet --end-of-options "$1^{commit}" >/dev/null; then
    printf 'base_ready\n'
else
    printf 'base_missing\n'
fi
git status --porcelain=v1 --untracked-files=all
"#;

fn exclusive_use(
    runner_id: &str,
    remote_path: &str,
) -> std::result::Result<std::fs::File, &'static str> {
    let directory = std::env::temp_dir().join("homeboy-gate-workspace-reuse");
    std::fs::create_dir_all(&directory).map_err(|_| "probe_failed")?;
    let key = homeboy_engine_primitives::content_hash::sha256_hex(
        format!("{runner_id}\0{remote_path}").as_bytes(),
    );
    let file =
        std::fs::File::create(directory.join(format!("{key}.lock"))).map_err(|_| "probe_failed")?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err("workspace_busy"),
        Err(std::fs::TryLockError::Error(_)) => Err("probe_failed"),
    }
}

pub(super) fn run_on_runner(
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
                    .join(" ")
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
