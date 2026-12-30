//! Runner-side source inventory and controller transfer estimates for Cook.

use super::origin::{self, valid_sha, FetchInventory};

use super::protocol::{child_output, io, write_json, PlanRequest, PlanResponse, CONTRACT};
use super::protocol_controller::invoke;
use super::*;
use serde::{Deserialize, Serialize};
use std::io::BufWriter;

use super::super::git::{
    bundle_prerequisites, cached_commits, git_object_cache_path, source_refs_covered_by_head,
};

#[derive(Serialize, Deserialize)]
pub(super) struct CookSourceProbe {
    object_cache: String,
    head: String,
    base: String,
    origin: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fetch_pins: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct CookSourceInventory {
    head_cached: bool,
    base_cached: bool,
    origin_advertises_base: Option<bool>,
    #[serde(default)]
    fetch: Option<FetchInventory>,
    #[serde(default)]
    origin_tips: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct CookMaterializationEstimate {
    pub runner: String,
    pub base_sha: Option<String>,
    pub base_cached: Option<bool>,
    pub origin_advertises_base: Option<bool>,
    pub transfer: &'static str,
    pub estimated_bytes: Option<u64>,
    pub estimated_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub bytes_per_second: u64,
    pub throughput_source: &'static str,
}

pub(super) fn plan_cook_source(
    probe: CookSourceProbe,
    control: &WorkspaceControl,
) -> Result<serde_json::Value> {
    validate_absolute_path("object_cache", &probe.object_cache)?;
    let cache = Path::new(&probe.object_cache);
    let fetch = if probe.fetch_pins.is_empty() {
        None
    } else {
        Some(origin::fetch(
            cache,
            probe.origin.as_deref().unwrap_or_default(),
            &probe.fetch_pins,
            control,
        )?)
    };
    let tips = cached_commits(None, &probe.object_cache, control)?;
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
    // An advertised exact tip is positive fetch evidence; absence does not
    // establish that an unadvertised ancestor is fetchable by SHA.
    let origin_tips = probe
        .origin
        .as_deref()
        .filter(|_| fetch.is_none())
        .and_then(|origin| {
            if !origin::allowed(origin) {
                return None;
            }
            let origin_control =
                WorkspaceControl::before(Some(Instant::now() + Duration::from_secs(3)));
            let output = origin_control.output(
                origin::command().args(["ls-remote", "--", origin]),
                "probe Cook origin refs",
            );
            let output = output.ok()?;
            output.status.success().then(|| {
                let mut tips: Vec<_> = String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .filter_map(|line| line.split_once('\t').map(|(sha, _)| sha))
                    .filter(|sha| valid_sha(sha))
                    .map(str::to_owned)
                    .collect();
                tips.sort_unstable();
                tips.dedup();
                tips
            })
        });
    let origin_advertises_base = origin_tips.as_ref().map(|tips| tips.contains(&probe.base));
    serde_json::to_value(PlanResponse {
        lab_contract_version: CONTRACT,
        available_bytes: 0,
        available_inodes: 0,
        total_bytes: 0,
        tips: vec![tips],
        missing: Vec::new(),
        gate_tree_supported: true,
        gate_head_patch_supported: true,
        cached_git_install_supported: true,
        cook_probe: Some(CookSourceInventory {
            head_cached,
            base_cached,
            origin_advertises_base,
            origin_tips: origin_tips.unwrap_or_default(),
            fetch,
        }),
    })
    .map_err(io)
}

pub(super) fn fetch_cook_source(
    runner: &Runner,
    cache: &str,
    origin: &str,
    pins: Vec<String>,
    control: &WorkspaceControl,
) -> Result<FetchInventory> {
    let scratch = tempfile::tempdir().map_err(io)?;
    write_json(
        &scratch.path().join("plan.json"),
        &PlanRequest {
            lab_contract_version: CONTRACT,
            roots: Vec::new(),
            cook_probe: Some(CookSourceProbe {
                object_cache: cache.to_owned(),
                head: pins.last().cloned().unwrap_or_default(),
                base: String::new(),
                origin: Some(origin.to_owned()),
                fetch_pins: pins,
            }),
        },
    )?;
    let response: PlanResponse =
        serde_json::from_value(invoke(runner, scratch.path(), None, control)?).map_err(io)?;
    response
        .cook_probe
        .and_then(|probe| probe.fetch)
        .ok_or_else(|| io("runner does not support exact origin fetch"))
}

pub(super) fn source_pins(
    source: &Path,
    head: &str,
    required: &[String],
    control: &WorkspaceControl,
) -> Vec<String> {
    let mut pins = required.to_vec();
    pins.push(head.to_owned());
    // A local HEAD may be unpublished. Fetch a published baseline before packing it.
    for reference in ["@{upstream}", "refs/remotes/origin/HEAD"] {
        if let Ok(sha) = control.read_git_evidence(
            source,
            &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
        ) {
            if !pins.contains(&sha) {
                pins.push(sha);
            }
        }
    }
    pins
}

pub(super) fn materialize_source(
    runner: &Runner,
    request: super::super::git::ControllerGitBundleMaterializationRequest<'_>,
    force_controller: bool,
    plan: &mut RunnerWorkspaceMaterializationPlan,
    control: &WorkspaceControl,
) -> Result<Option<super::super::types::ControllerGitBundleProvenance>> {
    use super::super::git::*;
    let mut verified = Vec::new();
    let mut fetched = false;
    if !force_controller
        && !source_materialization::controller_routes_source(runner, request.remote_url)
    {
        if origin::allowed(request.remote_url) {
            let refs =
                controller_bundle_refs("HEAD", request.changed_since_base, request.git_fetch_refs);
            let required = bundled_ref_commits(request.local_path, &refs, control)?;
            let pins = source_pins(request.local_path, request.head, &required, control);
            let cache = git_object_cache_path(request.remote_path, request.remote_url);
            let inventory = super::super::control::materialization_step(
                "stage.lab.source_materialization.runner_fetch",
                false,
                || fetch_cook_source(runner, &cache, request.remote_url, pins, control),
            );
            control.checkpoint()?;
            match inventory {
                Ok(inventory) => {
                    verified = inventory.verified;
                    fetched = inventory.fetched;
                    plan.fallback_reason = inventory.failure.map(|failure| failure.as_str().into());
                    if verified.contains(&request.head.to_owned())
                        && required.iter().all(|sha| verified.contains(sha))
                    {
                        match install_from_object_cache(
                            runner, &request, &cache, &required, control,
                        ) {
                            Ok(()) => {
                                plan.bundle_bytes = Some(0);
                                plan.actual_materialization_mode = Some(
                                    if fetched {
                                        GitMaterializationMode::RunnerOriginFetch
                                    } else {
                                        GitMaterializationMode::RunnerObjectCache
                                    }
                                    .as_str()
                                    .into(),
                                );
                                return Ok(None);
                            }
                            Err(error) if control.checkpoint().is_err() => return Err(error),
                            Err(_) => {
                                plan.fallback_reason = Some("runner_cache_install_failed".into())
                            }
                        }
                    }
                }
                Err(_) => plan.fallback_reason = Some("runner_origin_fetch_unavailable".into()),
            }
        } else {
            plan.fallback_reason = Some("origin_transport_unsupported".into());
        }
    }
    let (bundle, bytes) = materialize_git_bundle_with_origin(runner, request, &verified, control)?;
    plan.bundle_bytes = Some(bytes);
    plan.actual_materialization_mode = Some(
        if bytes == 0 {
            GitMaterializationMode::RunnerObjectCache
        } else if fetched && plan.fallback_reason.is_none() && !bundle.prerequisites.is_empty() {
            GitMaterializationMode::RunnerOriginFetch
        } else {
            GitMaterializationMode::ControllerBundle
        }
        .as_str()
        .into(),
    );
    Ok(Some(bundle))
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
            cook_probe: Some(CookSourceProbe {
                object_cache: git_object_cache_path(
                    &remote_path,
                    origin.as_deref().unwrap_or("homeboy-controller-bundle"),
                ),
                head: head.clone(),
                base: resolved_base.clone().unwrap_or_default(),
                origin: origin.filter(|origin| {
                    origin::allowed(origin)
                        && !source_materialization::controller_routes_source(&runner, origin)
                }),
                fetch_pins: Vec::new(),
            }),
        },
    )?;
    let plan_control = WorkspaceControl::before(Some(Instant::now() + Duration::from_secs(6)));
    let response = (|| -> Result<_> {
        let plan: PlanResponse =
            serde_json::from_value(invoke(&runner, scratch.path(), None, &plan_control)?)
                .map_err(io)?;
        if plan.lab_contract_version != CONTRACT {
            return Err(io(format!(
                "runner inventory contract mismatch: expected {CONTRACT}, got {}",
                plan.lab_contract_version
            )));
        }
        let inventory = plan
            .cook_probe
            .ok_or_else(|| io("missing Cook inventory"))?;
        let tips = plan
            .tips
            .into_iter()
            .next()
            .ok_or_else(|| io("missing Cook cache tips"))?;
        Ok((inventory, tips))
    })();
    let observed = super::super::git::observed_bundle_throughput(runner_id);
    let bytes_per_second = observed.unwrap_or(1_000_000);
    let mut estimate = CookMaterializationEstimate {
        runner: runner_id.into(),
        base_sha: resolved_base.clone(),
        base_cached: None,
        origin_advertises_base: None,
        transfer: "unknown",
        estimated_bytes: None,
        estimated_seconds: None,
        reason: None,
        bytes_per_second,
        throughput_source: if observed.is_some() {
            "observed_bundle_transfer_and_apply"
        } else {
            "baseline"
        },
    };
    let (inventory, mut tips) = match response {
        Ok(response) => response,
        Err(error) => {
            estimate.reason = Some(format!(
                "runner_inventory_unavailable: {}",
                homeboy_core::redaction::redact_string(&error.attributed_message())
            ));
            return Ok(estimate);
        }
    };
    estimate.base_cached = resolved_base.as_ref().map(|_| inventory.base_cached);
    estimate.origin_advertises_base = inventory.origin_advertises_base;
    tips.retain(|tip| valid_sha(tip));
    let head_cached = inventory.head_cached && tips.contains(&head);
    let origin_tips = &inventory.origin_tips;
    let (transfer, estimated_bytes) = if head_cached
        && estimate.base_cached == Some(true)
        && source_refs_covered_by_head(source, &head, std::slice::from_ref(base), &control)
    {
        ("runner_cache", 0)
    } else {
        let prerequisites = bundle_prerequisites(source, &head, &tips, &control)?;
        let exclusions: Vec<_> = prerequisites
            .iter()
            .cloned()
            .chain(
                // Only locally known advertised tips can bound the closure.
                known_origin_tips(source, origin_tips, &control)?,
            )
            .collect();
        let mut args = vec![
            "rev-list",
            "--disk-usage",
            "--objects",
            "--missing=error",
            &head,
            base,
        ];
        if !exclusions.is_empty() {
            args.push("--not");
            args.extend(exclusions.iter().map(String::as_str));
        }
        let output = control.output_exact(
            homeboy_core::git::git_command(source, &args, &[]).env("GIT_NO_LAZY_FETCH", "1"),
            "estimate Cook Git closure size",
        )?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        child_output(output, "estimate Cook Git closure size")?;
        let bytes = stdout.parse::<u64>().map_err(io)?;
        (
            if !origin_tips.is_empty() && bytes == 0 {
                "runner_origin_fetch"
            } else if exclusions.is_empty() {
                "bundle"
            } else {
                "delta"
            },
            bytes,
        )
    };
    estimate.transfer = transfer;
    estimate.estimated_bytes = Some(estimated_bytes);
    estimate.estimated_seconds = Some(estimated_bytes.div_ceil(bytes_per_second));
    Ok(estimate)
}

fn known_origin_tips(
    source: &Path,
    tips: &[String],
    control: &WorkspaceControl,
) -> Result<Vec<String>> {
    let mut tips = tips.iter().filter(|tip| valid_sha(tip)).peekable();
    if tips.peek().is_none() {
        return Ok(Vec::new());
    }
    control.checkpoint()?;
    // Spool stdin before spawning Git, so it cannot block the writer on unread output.
    let input = crate::staging_temp::file().map_err(io)?;
    {
        let mut writer = BufWriter::new(input.as_file());
        for tip in tips {
            control.checkpoint()?;
            writeln!(writer, "{tip}").map_err(io)?;
        }
        writer.flush().map_err(io)?;
    }
    let args = ["rev-list", "--no-walk", "--ignore-missing", "--stdin"];
    let output = control.output_exact_with_stdin(
        homeboy_core::git::git_command(source, &args, &[]).env("GIT_NO_LAZY_FETCH", "1"),
        input.reopen().map_err(io)?,
        "find locally known origin tips",
    )?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|sha| valid_sha(sha))
        .map(str::to_owned)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_origin_tips_uses_one_process_for_many_refs() {
        crate::test_support::with_isolated_home(|home| {
            let source = home.path();
            let control = WorkspaceControl::default();
            control
                .run_git(source, &["init", "-q"], "init fixture")
                .unwrap();
            let mut input = tempfile::NamedTempFile::new().unwrap();
            for i in 0..2_200 {
                write!(input, "commit refs/heads/main\ncommitter Fixture <fixture@example.test> {i} +0000\ndata 0\n\n").unwrap();
            }
            let output = control
                .output_with_stdin(
                    &mut homeboy_core::git::git_command(source, &["fast-import", "--quiet"], &[]),
                    input.reopen().unwrap(),
                    "import fixture commits",
                )
                .unwrap();
            child_output(output, "import fixture commits").unwrap();
            let mut expected: Vec<_> = control
                .run_git(source, &["rev-list", "--all"], "list fixture commits")
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect();
            assert_eq!(expected.len(), 2_200);
            let mut tips = expected.clone();
            tips.extend(["a".repeat(40), "b".repeat(40), "--all".into()]);

            let trace = source.join("git-trace.jsonl");
            std::env::set_var("GIT_TRACE2_EVENT", &trace);
            let control = WorkspaceControl::before(Some(Instant::now() + Duration::from_secs(12)));
            let mut actual = known_origin_tips(source, &tips, &control).unwrap();
            actual.sort_unstable();
            expected.sort_unstable();
            assert_eq!(actual, expected);
            let launches = fs::read_to_string(trace)
                .unwrap()
                .lines()
                .filter(|line| {
                    serde_json::from_str::<serde_json::Value>(line).unwrap()["event"] == "start"
                })
                .count();
            assert_eq!(launches, 1);
        });
    }

    #[test]
    fn cook_source_transport_provenance_default_opt_in_and_fallback() {
        use std::os::unix::fs::PermissionsExt;

        crate::test_support::with_isolated_home(|home| {
            let source = home.path().join("source");
            let upstream = home.path().join("upstream.git");
            fs::create_dir(&source).unwrap();
            let git = |args: &[&str]| homeboy_core::git::run_git_trimmed(&source, args).unwrap();
            git(&["init", "-b", "main"]);
            git(&["config", "user.name", "Cook Fixture"]);
            git(&["config", "user.email", "fixture@example.test"]);
            fs::write(source.join("base"), "published").unwrap();
            git(&["add", "."]);
            git(&["commit", "-m", "base"]);
            let base = git(&["rev-parse", "HEAD"]);
            git(&["clone", "--bare", ".", upstream.to_str().unwrap()]);
            let origin = "git@cook.example:repo.git";
            git(&["remote", "add", "origin", origin]);
            let fake_bin = home.path().join("bin");
            fs::create_dir(&fake_bin).unwrap();
            let fake_ssh = fake_bin.join("ssh");
            let trace = home.path().join("trace");
            fs::write(
                &fake_ssh,
                r#"#!/bin/sh
set -eu
[ "$1" = -o ] && [ "$2" = BatchMode=yes ] && [ "$GIT_TERMINAL_PROMPT" = 0 ]
printf '%s\n' "$3" >> "$COOK_TRACE"
if [ "$3" = git@blocked.example ]; then
    echo 'Permission denied (publickey).' >&2
    exit 255
fi
exec git upload-pack "$COOK_UPSTREAM"
"#,
            )
            .unwrap();
            fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o700)).unwrap();
            let path = std::env::var_os("PATH").unwrap();
            std::env::set_var(
                "PATH",
                std::env::join_paths(std::iter::once(fake_bin).chain(std::env::split_paths(&path)))
                    .unwrap(),
            );
            std::env::set_var("GIT_SSH_VARIANT", "simple");
            std::env::set_var("COOK_TRACE", &trace);
            std::env::set_var("COOK_UPSTREAM", &upstream);
            let runner = |id: &str, policy| {
                crate::create(&serde_json::json!({"id":id, "kind":"local", "workspace_root":home.path().join(id), "policy":policy}).to_string(), false).unwrap();
            };
            runner("direct", serde_json::json!({}));
            runner(
                "opt-in",
                serde_json::json!({"source_transport":"controller"}),
            );
            runner(
                "host-opt-in",
                serde_json::json!({"controller_routed_hosts":["cook.example"]}),
            );
            runner("fallback", serde_json::json!({}));
            let estimate = |id| estimate_cook_materialization(id, &source, Some(&base)).unwrap();
            let sync = |id: &str, token: &str, expected: &str| {
                let (output, _) = sync_workspace(
                    id,
                    RunnerWorkspaceSyncOptions {
                        path: source.display().to_string(),
                        mode: RunnerWorkspaceSyncMode::Git,
                        changed_since_base: Some(base.clone()),
                        run_isolation_token: Some(token.into()),
                        ..Default::default()
                    },
                    &WorkspaceControl::default(),
                )
                .unwrap();
                assert_eq!(
                    homeboy_core::git::run_git_trimmed(
                        Path::new(&output.remote_path),
                        &["rev-parse", "--verify", "HEAD^{commit}"]
                    )
                    .unwrap(),
                    expected
                );
                let remote = Path::new(&output.remote_path);
                let snapshot = crate::lab::offload::workspace_stage::snapshot_for_workspace_stage(
                    id,
                    &source,
                    &output,
                    &output.remote_path,
                )
                .unwrap();
                let (manifest, hash) = output.content.as_ref().unwrap();
                let policy = WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY;
                let lab = serde_json::json!({
                    "status": "offloaded",
                    "runner_id": id,
                    "remote_workspace": output.remote_path,
                    "sync_mode": output.materialization_plan.actual_materialization_mode,
                    "source_snapshot": snapshot,
                    "workspace_verification": {
                        "schema": "homeboy/lab-workspace-verification/v2",
                        "identity": output.snapshot_identity,
                        "permission_policy": policy,
                        "content_hash_algorithm": crate::workspace_content_hash_algorithm(policy).unwrap(),
                        "content_hash": hash,
                        "content_manifest": manifest,
                        "sync_excludes": snapshot.sync_excludes,
                        "source_snapshot": snapshot,
                        "primary_workspace": output.materialization_plan,
                    },
                });
                let provenance = crate::workspace::verify_lab_workspace(
                    &output.remote_path,
                    remote,
                    snapshot,
                    lab,
                )
                .expect("staged source must pass harvest provenance verification");
                crate::workspace::verify_lab_workspace_git_root(remote, &provenance)
                    .expect("staged source must pass harvest Git checkout verification");
                output
            };
            assert_eq!(estimate("direct").estimated_bytes, Some(0));
            assert!(estimate("opt-in").estimated_bytes.unwrap() > 0);
            assert!(estimate("host-opt-in").estimated_bytes.unwrap() > 0);
            let direct = sync("direct", "published", &base);
            assert_eq!(
                direct
                    .materialization_plan
                    .actual_materialization_mode
                    .as_deref(),
                Some("runner_origin_fetch")
            );
            assert!(direct.materialization_plan.controller_git_bundle.is_none());
            let count = fs::read_to_string(&trace).unwrap().lines().count();
            let warm = sync("direct", "warm", &base).materialization_plan;
            assert_eq!(
                warm.actual_materialization_mode.as_deref(),
                Some("runner_object_cache")
            );
            save_prepared_source_cache("direct", direct.local_path.as_str(), &direct.remote_path)
                .expect("cache the staged checkout");
            let prepared = sync("direct", "prepared", &base).materialization_plan;
            assert_eq!(
                prepared.actual_materialization_mode.as_deref(),
                Some("prepared_source_view")
            );
            for id in ["opt-in", "host-opt-in"] {
                let opted = sync(id, "opted", &base).materialization_plan;
                assert_eq!(
                    opted.actual_materialization_mode.as_deref(),
                    Some("controller_bundle")
                );
                assert!(opted
                    .controller_git_bundle
                    .unwrap()
                    .prerequisites
                    .is_empty());
                assert!(opted.fallback_reason.is_none());
            }
            assert_eq!(fs::read_to_string(&trace).unwrap().lines().count(), count);

            fs::write(source.join("unpublished"), "controller only").unwrap();
            git(&["add", "."]);
            git(&["commit", "-m", "local work"]);
            let head = git(&["rev-parse", "HEAD"]);
            runner("thin", serde_json::json!({}));
            let thin = sync("thin", "thin", &head).materialization_plan;
            assert_eq!(
                thin.actual_materialization_mode.as_deref(),
                Some("runner_origin_fetch")
            );
            assert_eq!(
                thin.controller_git_bundle.unwrap().prerequisites,
                [base.clone()]
            );
            assert!(thin.fallback_reason.is_none());

            git(&[
                "remote",
                "set-url",
                "origin",
                "git@blocked.example:repo.git",
            ]);
            let fallback = sync("fallback", "fallback", &head).materialization_plan;
            assert_eq!(
                fallback.actual_materialization_mode.as_deref(),
                Some("controller_bundle")
            );
            assert_eq!(fallback.fallback_reason.as_deref(), Some("auth_denied"));
            assert!(fallback
                .controller_git_bundle
                .unwrap()
                .prerequisites
                .is_empty());
        });
    }

    #[test]
    fn failed_runner_inventory_is_an_unknown_transfer_not_a_full_bundle() {
        crate::test_support::with_isolated_home(|home| {
            let source = home.path().join("source");
            let root = home.path().join("runner");
            fs::create_dir(&source).unwrap();
            let git = |args: &[&str]| homeboy_core::git::run_git_trimmed(&source, args).unwrap();
            git(&["init", "-b", "main"]);
            git(&["config", "user.name", "Cook Fixture"]);
            git(&["config", "user.email", "fixture@example.test"]);
            fs::write(source.join("base"), "base content".repeat(4096)).unwrap();
            git(&["add", "base"]);
            git(&["commit", "-m", "base"]);
            let base = git(&["rev-parse", "HEAD"]);
            git(&["commit", "--allow-empty", "-m", "head"]);
            let head = git(&["rev-parse", "HEAD"]);
            crate::create(
                &serde_json::json!({"id":"fixture", "kind":"local", "workspace_root":root})
                    .to_string(),
                false,
            )
            .unwrap();
            let remote = deterministic_remote_path(root.to_str().unwrap(), &source, &head, None);
            let cache = git_object_cache_path(&remote, "homeboy-controller-bundle");
            let estimate =
                || estimate_cook_materialization("fixture", &source, Some(&base)).unwrap();

            fs::create_dir_all(&cache).unwrap(); // Exists, but Git cannot list it.
            let unknown = serde_json::to_value(estimate()).unwrap();
            assert_eq!(unknown["transfer"], "unknown");
            assert!(unknown.get("estimated_bytes").unwrap().is_null());
            assert!(unknown.get("estimated_seconds").unwrap().is_null());
            let reason = unknown["reason"].as_str().unwrap();
            assert!(
                reason.starts_with("runner_inventory_unavailable:"),
                "{reason}"
            );
            assert!(reason.contains("not a git repository"), "{reason}");

            fs::remove_dir(&cache).unwrap();
            let cold = estimate();
            assert_eq!(cold.transfer, "bundle");
            assert!(cold.estimated_bytes.unwrap() > 0);
            assert!(cold.reason.is_none());

            git(&["clone", "--bare", ".", &cache]);
            git(&[
                "--git-dir",
                &cache,
                "update-ref",
                &format!("refs/homeboy/{base}"),
                &base,
            ]);
            let warm = estimate();
            assert_eq!(warm.transfer, "delta");
            assert!(warm.estimated_bytes.unwrap() < cold.estimated_bytes.unwrap());
        });
    }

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
            cook_probe: Some(CookSourceProbe {
                object_cache: cache.display().to_string(),
                head: head.to_owned(),
                base: head.to_owned(),
                origin: None,
                fetch_pins: Vec::new(),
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
        git(&["init", "--bare"]);
        let tree = git(&["mktree"]);
        let sha = git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit-tree",
            tree.trim(),
            "-m",
            "base",
        ])
        .trim()
        .to_owned();
        git(&["update-ref", &format!("refs/homeboy/{sha}"), &sha]);
        let warm = inspect(&sha);
        let inventory = warm.cook_probe.unwrap();
        assert!(inventory.head_cached && inventory.base_cached);
        assert_eq!(warm.tips, vec![vec![sha]]);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
    }
}
