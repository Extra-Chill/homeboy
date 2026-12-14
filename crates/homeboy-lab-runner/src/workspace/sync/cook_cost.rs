//! Plan-only inventory and sizing for Cook's controller-routed Git source.

use super::protocol::{child_output, io, write_json, PlanRequest, PlanResponse, CONTRACT};
use super::protocol_controller::invoke;
use super::*;
use serde::{Deserialize, Serialize};
use std::process::Command;

use super::super::git::{
    bundle_prerequisites, git_object_cache_path, source_refs_covered_by_head,
    GIT_OBJECT_CACHE_REF_LIMIT,
};

#[derive(Serialize, Deserialize)]
pub(super) struct CookSourceProbe {
    object_cache: String,
    head: String,
    base: String,
    origin: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct CookSourceInventory {
    head_cached: bool,
    base_cached: bool,
    origin_advertises_base: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct CookMaterializationEstimate {
    pub runner: String,
    pub base_sha: Option<String>,
    pub base_cached: Option<bool>,
    pub origin_advertises_base: Option<bool>,
    pub transfer: &'static str,
    pub estimated_bytes: u64,
    pub estimated_seconds: u64,
    pub bytes_per_second: u64,
    pub throughput_source: &'static str,
}

pub(super) fn plan_cook_source(
    probe: CookSourceProbe,
    control: &WorkspaceControl,
) -> Result<serde_json::Value> {
    let cache = Path::new(&probe.object_cache);
    let cached = |reference: &str, sha: &str| {
        valid_sha(sha)
            && control
                .output_exact(
                    homeboy_core::git::git_command(
                        cache,
                        &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
                        &[],
                    )
                    .env("GIT_NO_LAZY_FETCH", "1"),
                    "check Cook object cache",
                )
                .is_ok_and(|output| {
                    output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == sha
                })
    };
    // The install fast path can only fetch a retained HEAD ref.
    let head_cached = cached(&format!("refs/homeboy/{}", probe.head), &probe.head);
    let base_cached = cached(&probe.base, &probe.base);
    let tips = control
        .read_git_evidence(
            Path::new(&probe.object_cache),
            &[
                "for-each-ref",
                "--sort=-committerdate",
                &format!("--count={GIT_OBJECT_CACHE_REF_LIMIT}"),
                "--format=%(objectname)",
                "refs/homeboy/",
            ],
        )
        .unwrap_or_default();
    // An advertised exact tip is positive fetch evidence; absence does not
    // establish that an unadvertised ancestor is fetchable by SHA.
    let origin_advertises_base = probe.origin.as_deref().and_then(|origin| {
        if !valid_sha(&probe.base) || !origin_probe_allowed(origin) {
            return None;
        }
        let origin_control =
            WorkspaceControl::before(Some(Instant::now() + Duration::from_secs(3)));
        let output = origin_control.output(
            Command::new("git")
                .args([
                    "-c",
                    "protocol.allow=never",
                    "-c",
                    "protocol.https.allow=always",
                    "-c",
                    "protocol.ssh.allow=always",
                    "ls-remote",
                    "--refs",
                    "--",
                    origin,
                ])
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes"),
            "probe Cook origin refs",
        );
        let output = output.ok()?;
        Some(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).lines().any(|line| {
                    line.split_once('\t')
                        .is_some_and(|(sha, _)| sha == probe.base)
                }),
        )
    });
    serde_json::to_value(PlanResponse {
        lab_contract_version: CONTRACT,
        available_bytes: 0,
        available_inodes: 0,
        total_bytes: 0,
        tips: vec![tips
            .lines()
            .filter(|tip| valid_sha(tip))
            .map(str::to_owned)
            .collect()],
        missing: Vec::new(),
        gate_tree_supported: true,
        cached_git_install_supported: true,
        cook_probe: Some(CookSourceInventory {
            head_cached,
            base_cached,
            origin_advertises_base,
        }),
    })
    .map_err(io)
}

fn valid_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn origin_probe_allowed(origin: &str) -> bool {
    (origin.starts_with("https://") || origin.starts_with("ssh://") || origin.starts_with("git@"))
        && crate::source_materialization::validate_sanitized_git_remote(origin).is_ok()
        && !crate::source_materialization::requires_controller_routed_workspace_sync(origin)
}

/// No checkout, object fetch, bundle build, or dependency setup. Git's packed
/// on-disk sizes approximate the bundle/delta without recompressing objects.
pub fn estimate_cook_materialization(
    runner_id: &str,
    source: &Path,
    base: Option<&str>,
) -> Result<CookMaterializationEstimate> {
    let control = WorkspaceControl::before(Some(Instant::now() + Duration::from_secs(12)));
    let runner = load(runner_id)?;
    let root = runner
        .workspace_root
        .as_deref()
        .ok_or_else(|| io("runner has no workspace root"))?;
    validate_absolute_path("workspace_root", root)?;
    let head = control.read_git_evidence(source, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let resolved_base = match base {
        None => control
            .read_git_evidence(source, &["rev-parse", "--verify", "origin/HEAD^{commit}"])
            .ok()
            .or_else(|| Some(head.clone())),
        Some(base) => [format!("origin/{base}"), base.to_owned()]
            .into_iter()
            .find_map(|name| {
                control
                    .read_git_evidence(
                        source,
                        &[
                            "rev-parse",
                            "--verify",
                            "--end-of-options",
                            &format!("{name}^{{commit}}"),
                        ],
                    )
                    .ok()
            }),
    };
    let base = resolved_base.as_ref().unwrap_or(&head);
    let origin = control
        .read_git_evidence(source, &["config", "--get", "remote.origin.url"])
        .ok();
    let remote_path = deterministic_remote_path(root, source, &head, None);
    let scratch = tempfile::tempdir().map_err(io)?;
    write_json(
        &scratch.path().join("plan.json"),
        &PlanRequest {
            lab_contract_version: CONTRACT,
            roots: Vec::new(),
            gate_seed_runner_id: None,
            cook_probe: Some(CookSourceProbe {
                object_cache: git_object_cache_path(
                    &remote_path,
                    origin.as_deref().unwrap_or("homeboy-controller-bundle"),
                ),
                head: head.clone(),
                base: resolved_base.clone().unwrap_or_default(),
                origin: origin.filter(|origin| origin_probe_allowed(origin)),
            }),
        },
    )?;
    let plan_control = WorkspaceControl::before(Some(Instant::now() + Duration::from_secs(6)));
    let response: Option<PlanResponse> = invoke(&runner, scratch.path(), None, &plan_control)
        .ok()
        .and_then(|value| serde_json::from_value(value).ok())
        .filter(|response: &PlanResponse| response.lab_contract_version == CONTRACT);
    let mut tips = response
        .as_ref()
        .and_then(|plan| plan.tips.first())
        .cloned()
        .unwrap_or_default();
    let inventory = response.and_then(|plan| plan.cook_probe);
    let base_cached = resolved_base
        .as_ref()
        .and(inventory.as_ref())
        .map(|inventory| inventory.base_cached);
    tips.retain(|tip| valid_sha(tip));
    let head_cached = inventory
        .as_ref()
        .is_some_and(|inventory| inventory.head_cached)
        && tips.contains(&head);
    // Cook's source staging is controller-routed. Origin evidence is reported
    // separately and does not erase the cost of that transport.
    let (transfer, estimated_bytes) = if head_cached
        && base_cached == Some(true)
        && source_refs_covered_by_head(source, &head, std::slice::from_ref(base), &control)
    {
        ("runner_cache", 0)
    } else {
        let prerequisites = bundle_prerequisites(source, &head, &tips, &control)?;
        let mut args = vec![
            "rev-list",
            "--disk-usage",
            "--objects",
            "--missing=error",
            &head,
            base,
        ];
        if !prerequisites.is_empty() {
            args.push("--not");
            args.extend(prerequisites.iter().map(String::as_str));
        }
        let output = control.output_exact(
            homeboy_core::git::git_command(source, &args, &[]).env("GIT_NO_LAZY_FETCH", "1"),
            "estimate Cook Git closure size",
        )?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        child_output(output, "estimate Cook Git closure size")?;
        let bytes = stdout.parse::<u64>().map_err(io)?;
        (
            if prerequisites.is_empty() {
                "bundle"
            } else {
                "delta"
            },
            bytes,
        )
    };
    let observed = super::super::git::observed_bundle_throughput(runner_id);
    let bytes_per_second = observed.unwrap_or(1_000_000);
    Ok(CookMaterializationEstimate {
        runner: runner_id.into(),
        base_sha: resolved_base,
        base_cached,
        origin_advertises_base: inventory.and_then(|inventory| inventory.origin_advertises_base),
        transfer,
        estimated_bytes,
        estimated_seconds: estimated_bytes.div_ceil(bytes_per_second),
        bytes_per_second,
        throughput_source: if observed.is_some() {
            "observed_bundle_transfer_and_apply"
        } else {
            "baseline"
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cook_inventory_plan_reads_cache_without_creating_a_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache.git");
        let plan = temp.path().join("plan.json");
        let control = WorkspaceControl::default();
        let sha = "a".repeat(40);
        let request = |head: &str| PlanRequest {
            lab_contract_version: CONTRACT,
            roots: Vec::new(),
            gate_seed_runner_id: None,
            cook_probe: Some(CookSourceProbe {
                object_cache: cache.display().to_string(),
                head: head.to_owned(),
                base: head.to_owned(),
                origin: None,
            }),
        };
        let inspect = |head| {
            write_json(&plan, &request(head)).unwrap();
            let response =
                super::super::protocol::materialization_plan_controlled(&plan, &control).unwrap();
            serde_json::from_value::<PlanResponse>(response).unwrap()
        };
        let cold = inspect(&sha).cook_probe.unwrap();
        assert!(!cold.head_cached && !cold.base_cached);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);

        fs::create_dir(&cache).unwrap();
        let git = |args: &[&str]| {
            homeboy_core::git::run_git(&cache, args, "prepare Cook cache fixture").unwrap()
        };
        git(&["init"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit",
            "--allow-empty",
            "-m",
            "base",
        ]);
        let sha = git(&["rev-parse", "HEAD"]).trim().to_owned();
        git(&["update-ref", &format!("refs/homeboy/{sha}"), &sha]);
        let warm = inspect(&sha);
        let inventory = warm.cook_probe.unwrap();
        assert!(inventory.head_cached && inventory.base_cached);
        assert_eq!(warm.tips, vec![vec![sha]]);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
    }
}
