use std::collections::HashSet;
use std::path::Path;

use homeboy_core::component::Component;
use homeboy_core::error::{Error, Result};
use homeboy_core::git;
use homeboy_core::plan::{PlanStep, PlanValues};
use semver::Version;

use super::context::{load_component, resolve_extensions};
use super::execution_dispatch::{
    execute_release_plan_step, failed_result, release_step_is_show_stopper, ReleaseExecutionContext,
};
use super::plan_steps::build_preflight_steps;
use super::types::{ReleaseOptions, ReleasePlan, ReleaseState, ReleaseStepResult};

pub(super) fn build_initial_preflight_plan(
    component_id: &str,
    options: &ReleaseOptions,
) -> ReleasePlan {
    let mut steps: Vec<PlanStep> = build_preflight_steps(options, None, &[])
        .into_iter()
        .filter(|step| initial_executable_preflight_ids().contains(&step.id.as_str()))
        .collect();

    if let Some(tag_step) = early_tag_availability_step(options, false) {
        // Tag availability is the cheapest gate and must fail before any other
        // preflight work, including the declared-test-secret gate that now
        // precedes dependency hydration.
        let insert_at = steps
            .iter()
            .position(|step| {
                step.id == "preflight.test_secret_env" || step.id == "preflight.dependencies"
            })
            .unwrap_or(steps.len());
        steps.insert(insert_at, tag_step);
    }

    ReleasePlan::new(component_id, true, steps, None, Vec::new(), Vec::new())
}

pub(super) fn build_dry_run_preflight_plan(
    component_id: &str,
    options: &ReleaseOptions,
) -> ReleasePlan {
    let mut steps: Vec<PlanStep> = build_preflight_steps(options, None, &[])
        .into_iter()
        .filter(|step| dry_run_executable_preflight_ids().contains(&step.id.as_str()))
        .collect();

    if let Some(tag_step) = early_tag_availability_step(options, true) {
        steps.push(tag_step);
    }

    ReleasePlan::new(component_id, true, steps, None, Vec::new(), Vec::new())
}

pub(super) fn initial_executable_preflight_ids() -> &'static [&'static str] {
    &[
        "preflight.default_branch",
        "preflight.git_identity",
        "preflight.working_tree",
        "preflight.head_identity",
        "preflight.recovery_artifacts",
        "preflight.remote_sync",
        "preflight.tag_availability",
        "preflight.test_secret_env",
        "preflight.dependencies",
        "preflight.lint",
        "preflight.test",
        "preflight.changelog_bootstrap",
    ]
}

fn dry_run_executable_preflight_ids() -> &'static [&'static str] {
    &["preflight.default_branch", "preflight.working_tree"]
}

fn early_tag_availability_step(options: &ReleaseOptions, dry_run: bool) -> Option<PlanStep> {
    if options.pipeline.head || options.bump_type == "none" {
        return None;
    }

    let needs = if dry_run {
        vec!["preflight.working_tree".to_string()]
    } else {
        vec!["preflight.remote_sync".to_string()]
    };

    Some(PlanStep::ready_labeled(
        "preflight.tag_availability",
        "preflight.tag_availability",
        "Check release tag is available",
        needs,
        PlanValues::new(),
    ))
}

pub(super) fn execute_plan_steps(
    roots: &homeboy_core::paths::PathRoots,
    steps: &[PlanStep],
    component_id: &str,
    options: &ReleaseOptions,
    results: &mut Vec<ReleaseStepResult>,
    skip_step_ids: &HashSet<&'static str>,
) -> Result<bool> {
    execute_plan_steps_at_source(
        roots,
        steps,
        component_id,
        options,
        results,
        skip_step_ids,
        None,
    )
}

/// Walk planned release steps against roots resolved by the caller.
///
/// A release runs this twice — once for executable preflight, once for the
/// rebuilt mutation plan — and both phases must address the same home. Taking
/// roots rather than resolving them here is what makes that guarantee
/// structural instead of incidental (#7505).
pub(super) fn execute_plan_steps_at_source(
    roots: &homeboy_core::paths::PathRoots,
    steps: &[PlanStep],
    component_id: &str,
    options: &ReleaseOptions,
    results: &mut Vec<ReleaseStepResult>,
    skip_step_ids: &HashSet<&'static str>,
    staging_source_sha: Option<&str>,
) -> Result<bool> {
    if steps.is_empty() {
        return Ok(false);
    }

    let component = load_component(component_id, options)?;
    let extensions = resolve_extensions(&component)?;
    // Every step that touches Homeboy state — package artifacts, the
    // failed-attempt ownership record, the deploy recovery checkpoint — now
    // reads the caller's roots off the context instead of consulting the
    // environment again, so a repoint mid-plan cannot split a single release
    // across two homes (#7505).
    let mut context = ReleaseExecutionContext {
        component: &component,
        extensions: &extensions,
        component_id,
        options,
        roots: roots.clone(),
        state: initial_release_state(&component, component_id, options)?,
        publish_failed: false,
    };

    // Supplied bytes cannot be replayed after a concurrent branch advance.
    let supplied_branch = if options.pipeline.from_artifacts.is_some()
        && steps.iter().any(|step| step.kind == "artifacts.inventory")
    {
        let branch = super::planning_git::default_branch(&component);
        let commit =
            git::remote_branch_commit(&component.local_path, &branch)?.ok_or_else(|| {
                Error::invalid_argument("from-artifacts", format!("Cannot resolve remote {branch}"))
            })?;
        Some((branch, commit))
    } else {
        None
    };
    let mut tag_result = None;
    let mut replayed = Vec::new();
    let run = homeboy_core::execution::execute_plan_steps_filtered(
        steps,
        |step| skip_step_ids.contains(step.id.as_str()),
        |step| {
            if let Some((branch, commit)) = supplied_branch.as_ref().filter(|_| {
                matches!(
                    step.kind.as_str(),
                    "git.push" | "git.subtree.publish" | "github.release" | "deploy"
                ) || step.kind.starts_with("publish.")
            }) {
                if git::remote_branch_commit(&component.local_path, branch)?.as_ref()
                    != Some(commit)
                {
                    return Ok(Some(super::executor::step_failed(
                        &step.id, "artifacts.inventory", None,
                        Some(format!("Remote {branch} changed during release; supplied artifacts cannot be rebuilt")),
                        Vec::new(),
                    )));
                }
            }
            if step.id == "preflight.remote_sync" {
                Ok(Some(super::execution_dispatch::run_remote_sync_preflight(
                    step,
                    &context,
                    staging_source_sha,
                )))
            } else if step.kind == "git.push"
                && step.inputs.get("tags").and_then(|value| value.as_bool()) != Some(false)
                && step
                    .inputs
                    .get("tag_only")
                    .and_then(|value| value.as_bool())
                    != Some(true)
            {
                let branch = step.inputs.get("branch").and_then(|value| value.as_str());
                let prefix = &steps[..steps
                    .iter()
                    .position(|candidate| std::ptr::eq(candidate, step))
                    .expect("dispatched plan step")];
                super::executor::run_git_push(
                    &component,
                    component_id,
                    branch,
                    context.state.tag.clone().as_deref(),
                    options.pipeline.from_artifacts.is_some(),
                    || {
                        replay_rebased_release(
                            prefix,
                            &mut context,
                            tag_result.as_ref(),
                            &mut replayed,
                        )
                    },
                )
                .map(Some)
            } else {
                let result = execute_release_plan_step(step, &mut context)?;
                if step.kind == "git.tag" {
                    tag_result.clone_from(&result);
                }
                Ok(result)
            }
        },
        release_step_is_show_stopper,
    )?;
    results.extend(run.results.into_iter().map(|result| {
        replayed
            .iter()
            .find(|replacement| replacement.id == result.id)
            .cloned()
            .unwrap_or(result)
    }));

    Ok(run.stopped)
}

/// Replay only the artifact boundary and tag from the original plan, in order.
fn replay_rebased_release(
    prefix: &[PlanStep],
    context: &mut ReleaseExecutionContext,
    tag_result: Option<&ReleaseStepResult>,
    replayed: &mut Vec<ReleaseStepResult>,
) -> Result<()> {
    if let Some(tag_result) = tag_result {
        let data = tag_result
            .data
            .as_ref()
            .ok_or_else(|| Error::internal_unexpected("release tag result missing data"))?;
        let tag = data["tag"]
            .as_str()
            .ok_or_else(|| Error::internal_unexpected("release tag result missing name"))?;
        if data["skipped"].as_bool() == Some(true) {
            return Err(Error::invalid_argument(
                "tag",
                format!("Refusing to replace existing release tag {tag}"),
            ));
        }
        let deleted = git::delete_local_tag(&context.component.local_path, tag)?;
        if !deleted.success {
            return Err(Error::git_command_failed(deleted.stderr));
        }
    }
    super::executor::run_cleanup(context.roots.data(), context.component, &context.state)?;
    context.state.artifacts.clear();
    context.state.artifact_commit = None;
    context.state.package_owned_paths.clear();
    context.state.notes = read_current_release_notes(context.component)?;

    let run = homeboy_core::execution::execute_plan_steps_filtered(
        prefix,
        |step| {
            !matches!(
                step.kind.as_str(),
                "package" | "artifacts.authority" | "release.gate" | "git.tag"
            )
        },
        |step| {
            Ok(execute_release_plan_step(step, context)
                .unwrap_or_else(|error| Some(failed_result(&step.id, &step.kind, error))))
        },
        release_step_is_show_stopper,
    )?;
    let failed = run.results.last().filter(|_| run.stopped).map(|result| {
        Error::invalid_argument(
            "release",
            format!(
                "{} failed after rebase: {}",
                result.id,
                result.error.as_deref().unwrap_or("unknown error")
            ),
        )
    });
    *replayed = run.results;
    failed.map_or(Ok(()), Err)
}

/// Preserve ordinary tagged-HEAD finalization. If the version-derived tag is
/// missing locally, the only supported tag creation path is a verified release
/// PR merge. A tag already pointing elsewhere is not a missing tag.
pub(super) fn infer_protected_head(
    component: &Component,
    component_id: &str,
    options: &mut ReleaseOptions,
) -> Result<()> {
    if options.pipeline.head && !options.pipeline.protected_branch {
        let version = super::version::read_component_version(component)?.version;
        let scope = super::scope::ReleaseScope::resolve(component, component_id)?;
        options.pipeline.protected_branch =
            !git::tag_exists_locally(&component.local_path, &scope.tag_name(&version))?;
    }
    Ok(())
}

fn initial_release_state(
    component: &Component,
    component_id: &str,
    options: &ReleaseOptions,
) -> Result<ReleaseState> {
    if !options.pipeline.head {
        return Ok(ReleaseState::default());
    }

    let version_info = super::version::read_component_version(component)?;
    let release_scope = super::scope::ReleaseScope::resolve(component, component_id)?;
    let expected_tag = release_scope.tag_name(&version_info.version);

    // Protected-branch finalization tags only after the release PR is merged,
    // so the expected tag intentionally does not exist when this phase starts.
    if options.pipeline.protected_branch {
        let branch = format!("release/{expected_tag}");
        super::executor::require_merged_release_pr(
            component,
            &super::planning_git::default_branch(component),
            &branch,
        )?;
        return Ok(ReleaseState {
            version: Some(version_info.version),
            tag: Some(expected_tag),
            notes: read_current_release_notes(component)?,
            ..ReleaseState::default()
        });
    }

    let (tag, version) = resolve_head_release(
        &component.local_path,
        &expected_tag,
        release_scope.tag_prefix(),
        component_id,
    )?;
    let notes = read_current_release_notes(component)?;

    Ok(ReleaseState {
        version: Some(version),
        tag: Some(tag),
        notes,
        ..ReleaseState::default()
    })
}

fn resolve_head_release(
    local_path: &str,
    expected_tag: &str,
    tag_prefix: Option<&str>,
    component_id: &str,
) -> Result<(String, String)> {
    let head_commit = git::get_head_commit(local_path)?;
    let tags = git::tags_pointing_at_commit(local_path, &head_commit)?;

    if tags.iter().any(|tag| tag == expected_tag) {
        return Ok((
            expected_tag.to_string(),
            git::extract_version_from_tag(expected_tag).unwrap_or_default(),
        ));
    }

    let latest_local = git::get_latest_tag_any_with_prefix(local_path, tag_prefix).unwrap_or(None);
    let latest_remote = latest_remote_release_tag(local_path, tag_prefix).unwrap_or(None);
    let latest_known = latest_remote.as_ref().or(latest_local.as_ref());
    let checkout_hint = latest_known.map(|tag| {
        format!(
            "Fetch tags and check out the release commit before retrying: `git fetch origin --tags && git checkout {}`; then run `homeboy release {} --head --no-github-release --apply` (add `--from-artifacts <artifact-dir>` when reusing existing artifacts).",
            tag, component_id
        )
    });

    let mut hints = vec![
        "`--head` finalizes the release tag that points at the current checkout. Check out the tagged release commit, not the pre-release branch state.".to_string(),
    ];
    if let Some(hint) = checkout_hint {
        hints.push(hint);
    } else {
        hints.push(
            "Inspect local and remote refs: `git tag --points-at HEAD` and `git ls-remote --tags origin`.".to_string(),
        );
    }

    Err(Error::validation_invalid_argument(
        "head",
        format!(
            "--head requires a release tag at the resolved HEAD commit. Expected '{}'; resolved HEAD commit: {}; tags at that commit: {}; latest local release tag: {}; latest origin release tag: {}",
            expected_tag,
            head_commit,
            if tags.is_empty() {
                "none".to_string()
            } else {
                tags.join(", ")
            },
            latest_local.as_deref().unwrap_or("none"),
            latest_remote.as_deref().unwrap_or("none"),
        ),
        Some(expected_tag.to_string()),
        Some(hints),
    ))
}

/// Parse the semver version carried by a release tag.
///
/// Strips the optional component tag prefix (`<prefix>-v1.2.3`) and the
/// conventional `v`, then defers to `semver::Version::parse`. Prerelease and
/// build metadata are preserved (`v1.2.3-beta.1`, `v1.2.3+build.5`) instead of
/// being rejected — the previous hand-rolled `split('.')` demanded exactly
/// three all-ASCII-digit parts, so no prerelease tag was ever recognised as a
/// release tag.
///
/// Returns `None` when the tag does not carry a valid semver version. A tag
/// that fails to parse is never silently coerced into a version.
fn release_tag_version(tag: &str, tag_prefix: Option<&str>) -> Option<Version> {
    let tag = match tag_prefix {
        Some(prefix) => tag.strip_prefix(&format!("{}-", prefix))?,
        None => tag,
    };
    let version = tag.strip_prefix('v').unwrap_or(tag);
    Version::parse(version).ok()
}

fn latest_remote_release_tag(local_path: &str, tag_prefix: Option<&str>) -> Result<Option<String>> {
    let remote = git::resolve_default_remote(std::path::Path::new(local_path));
    let output = git::execute_git_for_release(local_path, &["ls-remote", "--tags", &remote])
        .map_err(|e| {
            Error::internal_io(
                format!("Failed to inspect remote release tags: {}", e),
                Some(format!("git ls-remote --tags {remote}")),
            )
        })?;

    if !output.status.success() {
        return Ok(None);
    }

    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once("refs/tags/"))
        .map(|(_, tag)| tag.trim_end_matches("^{}"))
        .filter_map(|tag| {
            release_tag_version(tag, tag_prefix).map(|version| (tag.to_string(), version))
        })
        .max_by(|(_, a), (_, b)| a.cmp(b))
        .map(|(tag, _)| tag))
}

fn read_current_release_notes(component: &Component) -> Result<Option<String>> {
    let changelog = component
        .changelog_target
        .as_deref()
        .unwrap_or("CHANGELOG.md");
    let path = Path::new(&component.local_path).join(changelog);
    if !path.exists() {
        return Ok(None);
    }

    let content = std::fs::read_to_string(&path).map_err(|e| {
        Error::internal_io(
            format!("Failed to read changelog release notes: {}", e),
            Some(path.display().to_string()),
        )
    })?;

    Ok(super::utils::extract_latest_notes(&content))
}

#[cfg(test)]
mod tests {
    /// The isolated home each test below installs, named as roots.
    ///
    /// These tests call the plan executor directly, so they occupy the
    /// position `orchestrator::run_with_plan` holds in production: resolve
    /// once, then hand the result down (#7505).
    fn test_roots() -> homeboy_core::paths::PathRoots {
        homeboy_core::paths::PathRoots::from_environment().expect("path roots")
    }

    use super::{
        build_dry_run_preflight_plan, build_initial_preflight_plan, execute_plan_steps,
        release_tag_version, resolve_head_release,
    };
    use crate::release::types::{ReleaseOptions, ReleasePipelineOptions, ReleaseStepStatus};
    use homeboy_core::plan::PlanStepStatus;
    use std::collections::HashSet;
    use std::path::Path;

    /// Release-tag resolution must see prerelease and build-metadata tags
    /// (#10321) and reject malformed tags outright: the old hand-rolled parser
    /// read `v1.x.3` as `1.0.3`, letting it win a `max_by` against real tags.
    #[test]
    fn release_tag_version_parses_semver_tags_and_rejects_malformed_ones() {
        for (tag, prefix, expected) in [
            ("v1.2.3", None, Some("1.2.3")),
            ("1.2.3", None, Some("1.2.3")),
            ("wordpress-v1.2.3", Some("wordpress"), Some("1.2.3")),
            // A prefixed component tag must not match when the prefix is absent.
            ("v1.2.3", Some("wordpress"), None),
            ("v1.2.3-beta.1", None, Some("1.2.3-beta.1")),
            ("v1.2.3+build.5", None, Some("1.2.3+build.5")),
            ("v1.2.3-rc.1+build.5", None, Some("1.2.3-rc.1+build.5")),
            ("v1.x.3", None, None),
            ("v1.2", None, None),
            ("v1.2.3.4", None, None),
            ("release", None, None),
            ("v", None, None),
            ("v1..3", None, None),
            ("", None, None),
        ] {
            assert_eq!(
                release_tag_version(tag, prefix).map(|version| version.to_string()),
                expected.map(str::to_string),
                "tag '{tag}' with prefix {prefix:?}"
            );
        }
    }

    #[test]
    fn initial_preflight_plan_checks_tag_availability_before_quality_gates() {
        let options = ReleaseOptions {
            bump_type: "patch".to_string(),
            ..Default::default()
        };
        let plan = super::build_initial_preflight_plan("fixture", &options);
        let steps = plan.plan.steps;
        let tag = steps
            .iter()
            .position(|step| step.id == "preflight.tag_availability")
            .expect("tag preflight");
        let lint = steps
            .iter()
            .position(|step| step.id == "preflight.lint")
            .expect("lint preflight");
        let test = steps
            .iter()
            .position(|step| step.id == "preflight.test")
            .expect("test preflight");

        let secret_env = steps
            .iter()
            .position(|step| step.id == "preflight.test_secret_env")
            .expect("declared test secret preflight");

        assert!(tag < lint, "tag availability must fail before lint runs");
        assert!(tag < test, "tag availability must fail before tests run");
        assert!(
            tag < secret_env,
            "tag availability must fail before the declared-test-secret gate runs"
        );
        assert_eq!(steps[tag].needs, vec!["preflight.remote_sync"]);
    }

    #[test]
    fn tagged_head_recovery_initial_preflight_never_schedules_mutable_quality_gates() {
        for from_artifacts in [None, Some("artifacts".to_string())] {
            let options = ReleaseOptions {
                bump_type: "head".to_string(),
                pipeline: ReleasePipelineOptions {
                    head: true,
                    from_artifacts,
                    ..Default::default()
                },
                ..Default::default()
            };
            let plan = build_initial_preflight_plan("fixture", &options);

            for step_id in [
                "preflight.test_secret_env",
                "preflight.dependencies",
                "preflight.lint",
                "preflight.test",
            ] {
                let step = plan
                    .plan
                    .steps
                    .iter()
                    .find(|step| step.id == step_id)
                    .expect("mutable recovery preflight step");
                assert_eq!(
                    step.status,
                    PlanStepStatus::Disabled,
                    "{step_id} must not execute before release reconciliation"
                );
            }
        }
    }

    #[test]
    fn initial_preflight_plan_orders_guards_before_hydration_and_quality_gates() {
        let options = ReleaseOptions {
            bump_type: "none".to_string(),
            ..Default::default()
        };

        let plan = super::build_initial_preflight_plan(
            "missing-component-is-not-loaded-without-tag-check",
            &options,
        );
        let ids: Vec<&str> = plan
            .plan
            .steps
            .iter()
            .map(|step| step.id.as_str())
            .collect();

        assert_eq!(
            ids,
            vec![
                "preflight.default_branch",
                "preflight.git_identity",
                "preflight.working_tree",
                "preflight.head_identity",
                "preflight.recovery_artifacts",
                "preflight.remote_sync",
                "preflight.test_secret_env",
                "preflight.dependencies",
                "preflight.lint",
                "preflight.test",
                "preflight.changelog_bootstrap",
            ]
        );
        assert!(plan.semver_recommendation().is_none());
        assert!(plan
            .plan
            .steps
            .iter()
            .any(|step| step.id == "preflight.git_identity"
                && step.status == PlanStepStatus::Disabled));
        let needs = |id: &str| {
            plan.plan
                .steps
                .iter()
                .find(|step| step.id == id)
                .expect(id)
                .needs
                .clone()
        };
        // A missing runner/service credential must be diagnosed before
        // dependency hydration spends time on a release whose test gate cannot
        // pass (#10402), and dependencies hydrate before lint self-checks.
        assert_eq!(
            needs("preflight.dependencies"),
            ["preflight.test_secret_env"]
        );
        assert_eq!(needs("preflight.lint"), ["preflight.dependencies"]);
    }

    #[test]
    fn test_build_dry_run_preflight_plan_only_includes_non_mutating_guards() {
        let options = ReleaseOptions {
            bump_type: "none".to_string(),
            ..Default::default()
        };

        let plan = build_dry_run_preflight_plan(
            "missing-component-is-not-loaded-without-tag-check",
            &options,
        );
        let ids: Vec<&str> = plan
            .plan
            .steps
            .iter()
            .map(|step| step.id.as_str())
            .collect();

        assert_eq!(
            ids,
            vec!["preflight.default_branch", "preflight.working_tree"]
        );
    }

    #[test]
    fn dry_run_preflight_refuses_remote_existing_release_tag() {
        let (_remote, checkout) = release_repo_with_remote_tag("0.11.10", "v0.11.11");
        let options = ReleaseOptions {
            bump_type: "patch".to_string(),
            path_override: Some(checkout.path().to_string_lossy().to_string()),
            dry_run: true,
            ..Default::default()
        };

        let plan = build_dry_run_preflight_plan("fixture", &options);
        let mut results = Vec::new();
        let stopped = execute_plan_steps(
            &test_roots(),
            &plan.plan.steps,
            "fixture",
            &options,
            &mut results,
            &HashSet::new(),
        )
        .expect("dry-run preflights should execute");

        assert!(stopped, "existing remote tag must stop dry-run preflights");
        let tag_result = results
            .iter()
            .find(|result| result.id == "preflight.tag_availability")
            .expect("tag availability preflight should run");
        assert_eq!(tag_result.status, ReleaseStepStatus::Failed);
        assert!(
            tag_result
                .data
                .as_ref()
                .and_then(|data| data.get("remote_tag"))
                .and_then(serde_json::Value::as_str)
                .is_some(),
            "remote tag commit should be reported in structured data"
        );
        assert!(
            tag_result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("Release tag v0.11.11 already exists"),
            "expected existing tag failure, got: {:?}",
            tag_result.error
        );
    }

    #[test]
    fn head_release_rejects_a_different_release_tag_at_head() {
        let (_remote, checkout) = release_repo_with_remote_tag("0.11.10", "v0.11.11");
        homeboy_test_support::git::run(checkout.path(), &["tag", "v0.11.11"]);

        let error = resolve_head_release(
            checkout.path().to_str().expect("checkout path"),
            "v0.11.10",
            None,
            "fixture",
        )
        .expect_err("a tag for another version must not satisfy --head");

        assert!(error.message.contains("Expected 'v0.11.10'"));
        assert!(error.message.contains("tags at that commit: v0.11.11"));
    }

    #[test]
    fn head_release_uses_package_tag_namespace() {
        let (_remote, checkout) = release_repo_with_remote_tag("3.22.1", "wordpress-v3.22.1");
        homeboy_test_support::git::run(checkout.path(), &["tag", "v2.10.0"]);
        homeboy_test_support::git::run(checkout.path(), &["tag", "nodejs-v2.2.0"]);
        homeboy_test_support::git::run(checkout.path(), &["tag", "wordpress-v3.22.1"]);

        let (tag, version) = resolve_head_release(
            checkout.path().to_str().expect("checkout path"),
            "wordpress-v3.22.1",
            Some("wordpress"),
            "wordpress",
        )
        .expect("package release tag at HEAD should be used");

        assert_eq!(tag, "wordpress-v3.22.1");
        assert_eq!(version, "3.22.1");
    }

    #[test]
    fn head_release_reports_remote_partial_release_tag_when_head_has_none() {
        let (_remote, checkout) = release_repo_with_remote_tag("0.11.10", "v0.11.11");

        let err = resolve_head_release(
            checkout.path().to_str().expect("checkout path"),
            "v0.11.10",
            None,
            "fixture",
        )
        .expect_err("missing tag at HEAD should fail with recovery diagnostic");

        assert!(err.message.contains("Expected 'v0.11.10'"));
        assert!(err.message.contains("resolved HEAD commit:"), "{err:?}");
        assert!(err.message.contains("tags at that commit: none"));
        assert!(err.message.contains("latest origin release tag: v0.11.11"));
        let tried = err
            .details
            .get("tried")
            .and_then(serde_json::Value::as_array)
            .expect("tried hints");
        assert!(tried.iter().any(|hint| hint
            .as_str()
            .unwrap_or_default()
            .contains("git fetch origin --tags && git checkout v0.11.11")));
        assert!(tried.iter().any(|hint| hint
            .as_str()
            .unwrap_or_default()
            .contains("homeboy release fixture --head")));
    }

    #[test]
    fn invalid_head_identity_never_invokes_project_scripts_or_creates_source_outputs() {
        for case in [
            "missing tag",
            "wrong version tag at head",
            "expected tag away from head",
        ] {
            let remote_tag = if case == "expected tag away from head" {
                "v0.11.10"
            } else {
                "v0.11.11"
            };
            let (_remote, checkout) = release_repo_with_remote_tag("0.11.10", remote_tag);
            match case {
                "wrong version tag at head" => {
                    homeboy_test_support::git::run(checkout.path(), &["tag", "v0.11.11"])
                }
                "expected tag away from head" => {
                    std::fs::write(checkout.path().join("README.md"), "later commit\n")
                        .expect("write commit");
                    homeboy_test_support::git::run(checkout.path(), &["add", "README.md"]);
                    homeboy_test_support::git::run(
                        checkout.path(),
                        &["commit", "-q", "-m", "fix: later change"],
                    );
                }
                _ => {}
            }

            assert_invalid_head_identity_has_no_project_side_effects(checkout.path());
        }
    }

    #[test]
    fn invalid_recovery_manifest_never_invokes_project_scripts_or_creates_source_outputs() {
        let (_remote, checkout) = release_repo_with_remote_tag("0.11.10", "v0.11.10");
        homeboy_test_support::git::run(checkout.path(), &["tag", "v0.11.10"]);
        let artifacts = tempfile::tempdir().expect("artifact tempdir");
        std::fs::write(
            artifacts.path().join("manifest.json"),
            r#"{"schema":"homeboy.package-recovery"}"#,
        )
        .expect("write malformed manifest");
        let options = ReleaseOptions {
            bump_type: "head".to_string(),
            path_override: Some(checkout.path().to_string_lossy().to_string()),
            pipeline: crate::release::types::ReleasePipelineOptions {
                head: true,
                from_artifacts: Some(artifacts.path().to_string_lossy().to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let plan = build_initial_preflight_plan("fixture", &options);
        let mut results = Vec::new();

        let stopped = execute_plan_steps(
            &test_roots(),
            &plan.plan.steps,
            "fixture",
            &options,
            &mut results,
            &HashSet::new(),
        )
        .expect("manifest validation is reported as a failed preflight");

        assert!(
            stopped,
            "invalid manifest must stop before dependency hydration"
        );
        assert!(results.iter().any(|result| {
            result.id == "preflight.recovery_artifacts"
                && result.status == ReleaseStepStatus::Failed
        }));
        assert_project_scripts_were_not_invoked(checkout.path());
    }

    #[test]
    fn head_release_resolves_its_tag_after_main_advances() {
        for (tag_kind, detach) in [("annotated", false), ("lightweight", true)] {
            let repo = tagged_release_repo(tag_kind);
            if detach {
                homeboy_test_support::git::run(repo.path(), &["switch", "--detach", "v1.2.3"]);
            }
            let path = repo.path().to_str().expect("checkout path");

            let (tag, version) = resolve_head_release(path, "v1.2.3", None, "fixture")
                .expect("release checkout must resolve its tag");

            assert_eq!(
                (tag.as_str(), version.as_str()),
                ("v1.2.3", "1.2.3"),
                "{tag_kind}"
            );
        }
    }

    #[test]
    fn head_release_rejects_tag_on_another_commit_from_attached_and_detached_checkouts() {
        let repo = tagged_release_repo("annotated");
        let path = repo.path().to_str().expect("checkout path");
        homeboy_test_support::git::run(
            repo.path(),
            &["commit", "--allow-empty", "-m", "after release"],
        );

        for checkout in ["attached", "detached"] {
            if checkout == "detached" {
                homeboy_test_support::git::run(repo.path(), &["switch", "--detach", "HEAD"]);
            }

            let err = resolve_head_release(path, "v1.2.3", None, "fixture")
                .expect_err("tag on another commit must fail closed");
            assert!(err.message.contains("resolved HEAD commit:"), "{err:?}");
            assert!(err.message.contains("tags at that commit: none"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn head_release_tags_the_exact_release_pr_merge_or_squash_commit() {
        use crate::release::types::ReleaseCommandInput;
        use homeboy_core::test_support::{with_isolated_home, EnvVarGuard};
        use std::os::unix::fs::PermissionsExt;

        with_isolated_home(|home| {
            let gh = home.path().join("gh");
            std::fs::write(
                &gh,
                "#!/bin/sh\n[ \"$1 $2\" = 'pr list' ] || exit 1\ncat .git/release-pr.json\n",
            )
            .expect("write gh fixture");
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755))
                .expect("make gh executable");
            let path = std::env::var_os("PATH").expect("PATH");
            let path = std::env::join_paths(
                std::iter::once(home.path().to_path_buf()).chain(std::env::split_paths(&path)),
            )
            .expect("fixture PATH");
            let _path = EnvVarGuard::set("PATH", path);

            for merge_method in ["--no-ff", "--squash"] {
                let (remote, checkout) = release_repo_with_remote_tag("1.2.2", "v1.2.2");
                let dir = checkout.path();
                homeboy_test_support::git::run(dir, &["switch", "-c", "release/v1.2.3"]);
                std::fs::write(dir.join("plugin.php"), "<?php\n/*\nVersion: 1.2.3\n*/\n")
                    .expect("write bumped version");
                homeboy_test_support::git::run(dir, &["commit", "-am", "release: v1.2.3"]);
                homeboy_test_support::git::run(dir, &["switch", "main"]);
                homeboy_test_support::git::run(
                    dir,
                    &["merge", merge_method, "--no-commit", "release/v1.2.3"],
                );
                homeboy_test_support::git::run(dir, &["commit", "-m", "Merge release PR"]);
                let path = dir.to_str().expect("checkout path");
                let merged = homeboy_core::git::get_head_commit(path).expect("merge commit");
                homeboy_test_support::git::run(
                    dir,
                    &["commit", "--allow-empty", "-m", "main advanced"],
                );
                homeboy_test_support::git::run(dir, &["push", "origin", "main"]);
                let advanced = homeboy_core::git::get_head_commit(path).expect("advanced commit");
                homeboy_test_support::git::run(dir, &["branch", "-D", "release/v1.2.3"]);
                std::fs::write(
                    dir.join(".git/release-pr.json"),
                    serde_json::json!([{
                        "state": "MERGED",
                        "baseRefName": "main",
                        "headRefName": "release/v1.2.3",
                        "isCrossRepository": false,
                        "mergeCommit": { "oid": merged },
                    }])
                    .to_string(),
                )
                .expect("write PR fixture");

                let input = ReleaseCommandInput {
                    component_id: "fixture".to_string(),
                    path_override: Some(path.to_string()),
                    skip_checks: true,
                    skip_github_release: true,
                    pipeline: ReleasePipelineOptions {
                        head: true,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let tag_commit = || homeboy_core::git::remote_tag_commit(path, "v1.2.3").unwrap();
                let err = crate::release::workflow::run_command(input.clone())
                    .expect_err("a later commit with the same version must not be tagged");
                assert!(err.message.contains("is not the merged commit"), "{err:?}");
                assert_eq!(tag_commit(), None);

                // Keep the checkout attached and behind origin/main: finalization
                // must not fast-forward away from the verified merge commit.
                homeboy_test_support::git::run(dir, &["reset", "--hard", &merged]);
                let (preview, exit) = crate::release::workflow::run_command(ReleaseCommandInput {
                    dry_run: true,
                    ..input.clone()
                })
                .expect("preview finalization");
                assert_eq!(exit, 0, "{merge_method}: {preview:?}");
                assert!(preview
                    .plan
                    .unwrap()
                    .plan
                    .steps
                    .iter()
                    .any(|step| step.id == "git.tag"));
                assert!(!homeboy_core::git::tag_exists_locally(path, "v1.2.3").unwrap());
                assert_eq!(tag_commit(), None);

                // The first run tags the merge; a retry uses the tagged-HEAD
                // path and must still finalize the same commit.
                for _ in 0..2 {
                    let (result, exit) = crate::release::workflow::run_command(input.clone())
                        .unwrap_or_else(|err| panic!("{merge_method}: {err:?}"));
                    assert_eq!(exit, 0, "{merge_method}: {result:?}");
                    assert_eq!(result.status, "released");
                    assert_eq!(tag_commit().as_deref(), Some(merged.as_str()));
                }
                assert_eq!(homeboy_core::git::get_head_commit(path).unwrap(), merged);
                assert_eq!(
                    homeboy_core::git::run_git(
                        remote.path(),
                        &["rev-parse", "refs/heads/main"],
                        "remote main"
                    )
                    .unwrap()
                    .trim(),
                    advanced,
                );
            }
        });
    }

    fn release_repo_with_remote_tag(
        version: &str,
        tag: &str,
    ) -> (tempfile::TempDir, tempfile::TempDir) {
        let remote = tempfile::tempdir().expect("remote tempdir");
        let checkout = tempfile::tempdir().expect("checkout tempdir");
        homeboy_test_support::git::run(remote.path(), &["init", "--bare", "-b", "main", "-q"]);
        homeboy_test_support::git::run(
            checkout.path(),
            &[
                "clone",
                "-q",
                remote.path().to_str().expect("remote path"),
                ".",
            ],
        );
        homeboy_test_support::git::run(checkout.path(), &["config", "user.email", "t@example.com"]);
        homeboy_test_support::git::run(checkout.path(), &["config", "user.name", "T"]);
        homeboy_test_support::git::run(checkout.path(), &["config", "commit.gpgsign", "false"]);

        std::fs::write(
            checkout.path().join("plugin.php"),
            format!("<?php\n/*\nVersion: {}\n*/\n", version),
        )
        .expect("write plugin file");
        std::fs::write(
            checkout.path().join("homeboy.json"),
            r#"{
                "id": "fixture",
                "changelog_target": "CHANGELOG.md",
                "scripts": {
                    "lint": ["sh -c 'printf lint >> .preflight-scripts; touch generated-by-script'"],
                    "test": ["sh -c 'printf test >> .preflight-scripts; touch generated-by-script'"],
                    "build": ["sh -c 'printf build >> .preflight-scripts; touch generated-by-script'"]
                },
                "version_targets": [
                    {"file": "plugin.php", "pattern": "(?m)^Version:\\s*([0-9.]+)"}
                ]
            }"#,
        )
        .expect("write homeboy config");
        std::fs::write(
            checkout.path().join("CHANGELOG.md"),
            format!("## [{version}]\n\n- Fixture release\n"),
        )
        .expect("write changelog");
        homeboy_test_support::git::run(checkout.path(), &["add", "."]);
        homeboy_test_support::git::run(checkout.path(), &["commit", "-q", "-m", "feat: fixture"]);
        homeboy_test_support::git::run(checkout.path(), &["push", "-q", "origin", "main"]);
        homeboy_test_support::git::run(checkout.path(), &["tag", tag]);
        homeboy_test_support::git::run(checkout.path(), &["push", "-q", "origin", tag]);
        homeboy_test_support::git::run(checkout.path(), &["tag", "-d", tag]);

        (remote, checkout)
    }

    fn assert_project_scripts_were_not_invoked(checkout: &Path) {
        let invocations = checkout.join(".preflight-scripts");
        let count = std::fs::read_to_string(&invocations)
            .map(|contents| contents.lines().count())
            .unwrap_or(0);
        assert_eq!(
            count, 0,
            "invalid recovery must invoke zero project scripts"
        );
        assert!(
            !checkout.join("generated-by-script").exists(),
            "invalid recovery must not create project source outputs"
        );
    }

    fn assert_invalid_head_identity_has_no_project_side_effects(checkout: &Path) {
        let options = ReleaseOptions {
            bump_type: "head".to_string(),
            path_override: Some(checkout.to_string_lossy().to_string()),
            pipeline: crate::release::types::ReleasePipelineOptions {
                head: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let plan = build_initial_preflight_plan("fixture", &options);
        let mut results = Vec::new();

        let error = execute_plan_steps(
            &test_roots(),
            &plan.plan.steps,
            "fixture",
            &options,
            &mut results,
            &HashSet::new(),
        )
        .expect_err("invalid --head identity must fail before project scripts run");

        assert!(error
            .message
            .contains("--head requires a release tag at the resolved HEAD commit"));
        assert_project_scripts_were_not_invoked(checkout);
    }

    fn tagged_release_repo(tag_kind: &str) -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("repo");
        homeboy_test_support::git::run(repo.path(), &["init", "-b", "main", "-q"]);
        homeboy_test_support::git::run(repo.path(), &["config", "user.email", "test@example.com"]);
        homeboy_test_support::git::run(repo.path(), &["config", "user.name", "Homeboy Test"]);
        homeboy_test_support::git::run(repo.path(), &["commit", "--allow-empty", "-m", "base"]);
        homeboy_test_support::git::run(repo.path(), &["switch", "-c", "release/1.2.3"]);
        homeboy_test_support::git::run(
            repo.path(),
            &["commit", "--allow-empty", "-m", "release: v1.2.3"],
        );
        match tag_kind {
            "annotated" => homeboy_test_support::git::run(
                repo.path(),
                &["tag", "-a", "v1.2.3", "-m", "v1.2.3"],
            ),
            "lightweight" => homeboy_test_support::git::run(repo.path(), &["tag", "v1.2.3"]),
            other => panic!("unknown tag kind {other}"),
        }
        homeboy_test_support::git::run(repo.path(), &["switch", "main"]);
        homeboy_test_support::git::run(
            repo.path(),
            &["commit", "--allow-empty", "-m", "main advanced"],
        );
        homeboy_test_support::git::run(repo.path(), &["switch", "release/1.2.3"]);
        repo
    }
}
