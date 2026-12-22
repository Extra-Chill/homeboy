use super::builders::{disabled_step, string_array_config, string_config, StepConfig};
use super::changelog::build_changelog_steps;
use super::hints::{github_release_applies, push_publish_vs_github_release_hints};
use crate::release::context::ReleaseExtension;
use crate::release::pipeline_capabilities::{
    get_publish_targets, has_package_capability, has_prepare_capability,
};
use crate::release::scope::ReleaseScope;
use crate::release::types::{ReleaseChangelogPlan, ReleaseOptions};
use homeboy_core::component::Component;
use homeboy_core::plan::PlanStep;
use homeboy_core::Result;
use homeboy_extension_contract::ExtensionCapability;

pub(in crate::release) fn build_release_steps_with_reconciliation(
    component: &Component,
    extensions: &[ReleaseExtension],
    current_version: &str,
    new_version: &str,
    changelog_plan: &ReleaseChangelogPlan,
    options: &ReleaseOptions,
    release_scope: &ReleaseScope,
    warnings: &mut Vec<String>,
    hints: &mut Vec<String>,
    reconcile_from: Option<&str>,
) -> Result<Vec<PlanStep>> {
    if options.pipeline.protected_branch_resume {
        return Ok(build_prepared_release_pr_resume_steps(
            component,
            release_scope.tag_name(current_version),
        ));
    }
    let mut steps = Vec::new();
    let publish_targets = get_publish_targets(extensions);
    let registry_publish_enabled = component.release.publish_enabled();

    push_publish_vs_github_release_hints(component, options, &publish_targets, hints);

    add_release_extension_diagnostics(component, extensions, &publish_targets, options, warnings);

    if options.pipeline.head {
        return build_head_release_steps(
            component,
            extensions,
            new_version,
            options,
            release_scope,
            &publish_targets,
            warnings,
        );
    }

    if registry_publish_enabled
        && !publish_targets.is_empty()
        && !has_package_capability(extensions)
    {
        warnings.push(
            "Publish targets derived from extensions but no extension provides 'release.package'. \
             Add an extension that provides packaging."
                .to_string(),
        );
    }

    let github_release_needed = github_release_needed(component, options);
    let package_step_needed = package_step_needed(
        component,
        extensions,
        &publish_targets,
        options,
        github_release_needed,
    );

    let package_preflight_step_id = add_package_preflight_step(
        &mut steps,
        component,
        extensions,
        &publish_targets,
        options,
        github_release_needed,
        "preflight.changelog_bootstrap",
    );

    let tag_name = release_scope.tag_name(new_version);

    let tag_preflight_needs = package_preflight_step_id
        .as_deref()
        .unwrap_or("preflight.changelog_bootstrap");
    steps.push(homeboy_core::plan::PlanStep::ready_labeled(
        "preflight.tag_availability",
        "preflight.tag_availability",
        format!("Check release tag {} is available", tag_name),
        vec![tag_preflight_needs.to_string()],
        string_config("name", tag_name.clone()),
    ));

    let changelog_need = if let Some(source_version) = reconcile_from {
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "version.reconcile",
            "version.reconcile",
            format!(
                "Reconcile version targets {} → {} from reachable release tag",
                source_version, current_version
            ),
            vec!["preflight.tag_availability".to_string()],
            StepConfig::new()
                .string("from", source_version)
                .string("to", current_version),
        ));
        "version.reconcile"
    } else {
        "preflight.tag_availability"
    };

    steps.extend(build_changelog_steps(
        changelog_plan,
        current_version,
        new_version,
        changelog_need,
    ));

    let version_config = StepConfig::new()
        .string("bump", options.bump_type.clone())
        .string("from", current_version)
        .string("to", new_version);
    steps.push(homeboy_core::plan::PlanStep::ready_labeled(
        "version",
        "version",
        format!(
            "Bump version {} → {} ({})",
            current_version, new_version, options.bump_type
        ),
        vec!["changelog.finalize".to_string()],
        version_config,
    ));

    let package_needs = if has_prepare_capability(extensions) {
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "release.prepare",
            "release.prepare",
            "Prepare release files",
            vec!["version".to_string()],
            StepConfig::new(),
        ));
        vec!["release.prepare".to_string()]
    } else {
        vec!["version".to_string()]
    };

    steps.push(homeboy_core::plan::PlanStep::ready_labeled(
        "git.commit",
        "git.commit",
        format!(
            "Commit {}",
            homeboy_core::git::release_commit_subject(new_version, release_scope.tag_prefix())
        ),
        package_needs,
        StepConfig::new(),
    ));

    // The package is built from the release commit, so anything it records
    // about its source (version, commit) names the commit the tag points at.
    // A package failure here is still before tag and push, and the release
    // checkout guard rolls the unpushed commit back.
    //
    // `--head` packages from the pushed tag, so a prepare-only run packages
    // here only when declared gates need an artifact to block the tag.
    let package_step_needed = package_step_needed
        && (!options.pipeline.prepare_only || !component.release.gates.is_empty());
    let artifact_need = if package_step_needed {
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "package",
            "package",
            "Package release artifacts",
            vec!["git.commit".to_string()],
            StepConfig::new(),
        ));
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "artifacts.authority",
            "artifacts.authority",
            "Establish authoritative release assets",
            vec!["package".to_string()],
            StepConfig::new(),
        ));
        "artifacts.authority".to_string()
    } else {
        "git.commit".to_string()
    };

    if options.pipeline.protected_branch {
        let branch = format!("release/{tag_name}");
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "git.push",
            "git.push",
            format!("Push release branch {}", branch),
            vec![artifact_need],
            StepConfig::new()
                .bool("tags", false)
                .string("branch", branch.clone()),
        ));
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "github.release_pr",
            "github.release_pr",
            format!("Open release pull request for {}", tag_name),
            vec!["git.push".to_string()],
            StepConfig::new()
                .string(
                    "base",
                    super::super::planning_git::default_branch(component),
                )
                .string("head", branch)
                .string("title", format!("release: {}", tag_name)),
        ));
        return Ok(steps);
    }

    // Declared release gates run against the packaged artifact after the
    // release commit and before the tag: a failing gate blocks the tag the way
    // a failing test does (#16165).
    let gate_step = add_release_gate_steps(
        &mut steps,
        component,
        &artifact_need,
        package_step_needed,
        warnings,
    )?;
    let tag_needs = gate_step.unwrap_or(artifact_need);

    steps.push(homeboy_core::plan::PlanStep::ready_labeled(
        "git.tag",
        "git.tag",
        format!("Tag {}", tag_name),
        vec![tag_needs],
        string_config("name", tag_name),
    ));

    if options.pipeline.prepare_only {
        if package_step_needed {
            steps.push(homeboy_core::plan::PlanStep::ready_labeled(
                "cleanup",
                "cleanup",
                "Clean up release artifacts",
                vec!["git.tag".to_string()],
                StepConfig::new(),
            ));
        }
        return Ok(steps);
    }

    // A non-git component has no history to check; planning still names the
    // default branch so the plan stays renderable.
    let push_branch = if homeboy_core::git::is_git_repo(&component.local_path) {
        super::super::planning_git::check_default_branch(
            component,
            super::super::planning_git::DefaultBranchRequirement::AtTip,
        )?
    } else {
        super::super::planning_git::default_branch(component)
    };
    steps.push(homeboy_core::plan::PlanStep::ready_labeled(
        "git.push",
        "git.push",
        format!("Push to remote {}", push_branch),
        vec!["git.tag".to_string()],
        StepConfig::new()
            .bool("tags", true)
            .string("branch", push_branch),
    ));

    let publication_step = add_subtree_publication_step(&mut steps, component, "git.push", options);
    let publication_need = publication_step.as_deref().unwrap_or("git.push");

    if github_release_needed {
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "github.release",
            "github.release",
            "Create GitHub Release",
            vec![publication_need.to_string()],
            StepConfig::new(),
        ));
    }

    let mut publish_step_ids: Vec<String> = Vec::new();
    if !publish_targets.is_empty() && !options.pipeline.skip_publish && registry_publish_enabled {
        for target in &publish_targets {
            let step_id = format!("publish.{}", target);
            publish_step_ids.push(step_id.clone());
            steps.push(homeboy_core::plan::PlanStep::ready_labeled(
                &step_id,
                &step_id,
                format!("Publish to {}", target),
                vec![publication_need.to_string()],
                StepConfig::new(),
            ));
        }
    } else if !publish_targets.is_empty() && !registry_publish_enabled {
        add_disabled_publish_steps(&mut steps, &publish_targets);
    } else if options.pipeline.skip_publish && !publish_targets.is_empty() {
        homeboy_core::log_status!(
            "release",
            "Skipping registry/package publishing (--skip-publish); GitHub Release is unaffected"
        );
    }

    if package_step_needed && !options.pipeline.deploy {
        let cleanup_needs = if !publish_step_ids.is_empty() {
            publish_step_ids.clone()
        } else if github_release_needed {
            vec!["github.release".to_string()]
        } else {
            vec![publication_need.to_string()]
        };
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "cleanup",
            "cleanup",
            "Clean up release artifacts",
            cleanup_needs,
            StepConfig::new(),
        ));
    }

    let mut post_release_hooks = extensions
        .iter()
        .flat_map(|extension| extension.post_release_hooks.iter().cloned())
        .collect::<Vec<_>>();
    if let Some(component_hooks) = component
        .hooks
        .get(&homeboy_extension_contract::HookEvent::PostRelease)
    {
        post_release_hooks.extend(component_hooks.clone());
    }
    if !post_release_hooks.is_empty() {
        let post_release_needs = if package_step_needed && !options.pipeline.deploy {
            vec!["cleanup".to_string()]
        } else if !options.pipeline.skip_publish
            && registry_publish_enabled
            && !publish_targets.is_empty()
        {
            if options.pipeline.deploy {
                publish_step_ids.clone()
            } else {
                vec!["git.push".to_string()]
            }
        } else {
            vec![publication_need.to_string()]
        };

        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "post_release",
            "post_release",
            "Run post-release hooks",
            post_release_needs,
            string_array_config("commands", &post_release_hooks),
        ));
    }

    if options.pipeline.deploy {
        let deploy_needs = if !post_release_hooks.is_empty() {
            vec!["post_release".to_string()]
        } else if !options.pipeline.skip_publish
            && registry_publish_enabled
            && !publish_step_ids.is_empty()
        {
            publish_step_ids
        } else {
            vec!["git.push".to_string()]
        };

        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "deploy",
            "deploy",
            "Deploy released component",
            deploy_needs,
            string_config("execution", "release_plan"),
        ));
    }

    Ok(steps)
}

/// Retry only the remote branch/PR boundary after a prepared release branch
/// was verified locally and against its remote ref. Versioning and tagging are
/// intentionally absent: the immutable tag belongs to merged-head finalization.
pub(in crate::release) fn build_prepared_release_pr_resume_steps(
    component: &Component,
    tag_name: String,
) -> Vec<PlanStep> {
    let branch = format!("release/{tag_name}");
    vec![
        homeboy_core::plan::PlanStep::ready_labeled(
            "git.push",
            "git.push",
            format!("Confirm prepared release branch {}", branch),
            vec!["preflight.remote_sync".to_string()],
            StepConfig::new()
                .bool("tags", false)
                .string("branch", branch.clone()),
        ),
        homeboy_core::plan::PlanStep::ready_labeled(
            "github.release_pr",
            "github.release_pr",
            format!("Open release pull request for {}", tag_name),
            vec!["git.push".to_string()],
            StepConfig::new()
                .string(
                    "base",
                    super::super::planning_git::default_branch(component),
                )
                .string("head", branch)
                .string("title", format!("release: {}", tag_name)),
        ),
    ]
}

fn build_head_release_steps(
    component: &Component,
    extensions: &[ReleaseExtension],
    version: &str,
    options: &ReleaseOptions,
    release_scope: &ReleaseScope,
    publish_targets: &[String],
    warnings: &mut Vec<String>,
) -> Result<Vec<PlanStep>> {
    let mut steps = Vec::new();
    let mut artifact_need = "preflight.head_identity".to_string();
    let registry_publish_enabled = component.release.publish_enabled();
    let package_step_needed = options.pipeline.from_artifacts.is_none()
        && head_package_step_needed(component, extensions, publish_targets, options);

    if options.pipeline.protected_branch {
        let tag_name = release_scope.tag_name(version);
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "git.tag",
            "git.tag",
            format!("Tag merged release {}", tag_name),
            vec![artifact_need.clone()],
            string_config("name", tag_name.clone()),
        ));
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "git.push",
            "git.push",
            format!("Push release tag {}", tag_name),
            vec!["git.tag".to_string()],
            StepConfig::new()
                .bool("tag_only", true)
                .string("tag", tag_name),
        ));
        artifact_need = "git.push".to_string();
    }

    let publication_step =
        add_subtree_publication_step(&mut steps, component, &artifact_need, options);
    if let Some(step_id) = publication_step {
        artifact_need = step_id;
    }

    if registry_publish_enabled
        && !publish_targets.is_empty()
        && !options.pipeline.skip_publish
        && options.pipeline.from_artifacts.is_none()
        && !has_package_capability(extensions)
    {
        warnings.push(
            "Publish targets derived from extensions but no extension provides 'release.package'. \
             Add an extension that provides packaging or use --from-artifacts."
                .to_string(),
        );
    }

    if let Some(dir) = options.pipeline.from_artifacts.as_ref() {
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "artifacts.inventory",
            "artifacts.inventory",
            "Inventory existing release artifacts",
            vec![artifact_need.clone()],
            string_config("dir", dir),
        ));
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "artifacts.authority",
            "artifacts.authority",
            "Establish authoritative release assets",
            vec!["artifacts.inventory".to_string()],
            StepConfig::new(),
        ));
        artifact_need = "artifacts.authority".to_string();
    } else if package_step_needed {
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "package",
            "package",
            "Package release artifacts",
            vec![artifact_need.clone()],
            StepConfig::new(),
        ));
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "artifacts.authority",
            "artifacts.authority",
            "Establish authoritative release assets",
            vec!["package".to_string()],
            StepConfig::new(),
        ));
        artifact_need = "artifacts.authority".to_string();
    }

    // Declared release gates run against the packaged (or inventoried)
    // artifacts before any publication step (#16165).
    let gates_have_artifacts = package_step_needed || options.pipeline.from_artifacts.is_some();
    if let Some(gate_step) = add_release_gate_steps(
        &mut steps,
        component,
        &artifact_need,
        gates_have_artifacts,
        warnings,
    )? {
        artifact_need = gate_step;
    }

    if options.pipeline.skip_publish && !publish_targets.is_empty() {
        homeboy_core::log_status!(
            "release",
            "Skipping registry/package publishing (--skip-publish); GitHub Release is unaffected"
        );
    }

    if github_release_needed(component, options) {
        let tag_name = release_scope.tag_name(version);
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "github.release",
            "github.release",
            "Create GitHub Release",
            vec![artifact_need.clone()],
            string_config("tag", tag_name),
        ));
    }

    let mut publish_step_ids: Vec<String> = Vec::new();
    if !publish_targets.is_empty() && !options.pipeline.skip_publish && registry_publish_enabled {
        for target in publish_targets {
            let step_id = format!("publish.{}", target);
            publish_step_ids.push(step_id.clone());
            steps.push(homeboy_core::plan::PlanStep::ready_labeled(
                &step_id,
                &step_id,
                format!("Publish to {}", target),
                vec![artifact_need.clone()],
                StepConfig::new(),
            ));
        }
    } else if !publish_targets.is_empty() && !registry_publish_enabled {
        add_disabled_publish_steps(&mut steps, publish_targets);
    }

    if package_step_needed && !options.pipeline.deploy {
        let cleanup_needs = if !publish_step_ids.is_empty() {
            publish_step_ids.clone()
        } else if github_release_needed(component, options) {
            vec!["github.release".to_string()]
        } else {
            vec![artifact_need.clone()]
        };
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "cleanup",
            "cleanup",
            "Clean up release artifacts",
            cleanup_needs,
            StepConfig::new(),
        ));
    }

    let mut post_release_hooks = extensions
        .iter()
        .flat_map(|extension| extension.post_release_hooks.iter().cloned())
        .collect::<Vec<_>>();
    if let Some(component_hooks) = component
        .hooks
        .get(&homeboy_extension_contract::HookEvent::PostRelease)
    {
        post_release_hooks.extend(component_hooks.clone());
    }
    if !post_release_hooks.is_empty() {
        let post_release_needs = if package_step_needed && !options.pipeline.deploy {
            vec!["cleanup".to_string()]
        } else if !options.pipeline.skip_publish
            && registry_publish_enabled
            && !publish_targets.is_empty()
        {
            if options.pipeline.deploy {
                publish_step_ids.clone()
            } else {
                vec![artifact_need.clone()]
            }
        } else if github_release_needed(component, options) {
            vec!["github.release".to_string()]
        } else {
            vec![artifact_need.clone()]
        };

        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "post_release",
            "post_release",
            "Run post-release hooks",
            post_release_needs,
            string_array_config("commands", &post_release_hooks),
        ));
    }

    if options.pipeline.deploy {
        let deploy_needs = if !post_release_hooks.is_empty() {
            vec!["post_release".to_string()]
        } else if !options.pipeline.skip_publish
            && registry_publish_enabled
            && !publish_step_ids.is_empty()
        {
            publish_step_ids
        } else if github_release_needed(component, options) {
            vec!["github.release".to_string()]
        } else {
            vec![artifact_need]
        };

        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "deploy",
            "deploy",
            "Deploy released component",
            deploy_needs,
            string_config("execution", "release_plan"),
        ));
    }

    Ok(steps)
}

/// Append one plan step per declared release gate, chained in declaration
/// order so execution is fail-fast. Returns the final gate's step id when any
/// gates were planned.
///
/// Gates require packaged artifacts; when the release plans no packaging the
/// gates are skipped with a warning instead of failing against nothing.
fn add_release_gate_steps(
    steps: &mut Vec<PlanStep>,
    component: &Component,
    needs: &str,
    artifacts_available: bool,
    warnings: &mut Vec<String>,
) -> Result<Option<String>> {
    if component.release.gates.is_empty() {
        return Ok(None);
    }
    component.release.validate_gates()?;

    if !artifacts_available {
        warnings.push(
            "Declared release gates were skipped: this release plans no packaged artifact to run them against."
                .to_string(),
        );
        return Ok(None);
    }

    let mut need = needs.to_string();
    for gate in &component.release.gates {
        let step_id = crate::release::executor::gate::release_gate_step_id(&gate.id);
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            &step_id,
            crate::release::executor::gate::RELEASE_GATE_STEP_KIND,
            format!("Run release gate {} against the packaged artifact", gate.id),
            vec![need],
            StepConfig::new().json("gate", gate),
        ));
        need = step_id;
    }
    Ok(Some(need))
}

fn add_package_preflight_step(
    steps: &mut Vec<PlanStep>,
    component: &Component,
    extensions: &[ReleaseExtension],
    publish_targets: &[String],
    options: &ReleaseOptions,
    github_release_needed: bool,
    needs: &str,
) -> Option<String> {
    if !package_step_needed(
        component,
        extensions,
        publish_targets,
        options,
        github_release_needed,
    ) {
        return None;
    }

    let step_id = "preflight.package".to_string();
    steps.push(homeboy_core::plan::PlanStep::ready_labeled(
        &step_id,
        "preflight.package",
        "Validate package guards",
        vec![needs.to_string()],
        StepConfig::new(),
    ));
    Some(step_id)
}

fn github_release_needed(component: &Component, options: &ReleaseOptions) -> bool {
    !options.skip_github_release && github_release_applies(component)
}

fn package_step_needed(
    component: &Component,
    extensions: &[ReleaseExtension],
    publish_targets: &[String],
    options: &ReleaseOptions,
    github_release_needed: bool,
) -> bool {
    (has_package_capability(extensions) || has_component_package_contract(component))
        && ((component.release.publish_enabled()
            && !publish_targets.is_empty()
            && !options.pipeline.skip_publish)
            || github_release_needed)
}

fn head_package_step_needed(
    component: &Component,
    extensions: &[ReleaseExtension],
    publish_targets: &[String],
    options: &ReleaseOptions,
) -> bool {
    (has_package_capability(extensions) || has_component_package_contract(component))
        && ((component.release.publish_enabled()
            && !publish_targets.is_empty()
            && !options.pipeline.skip_publish)
            || github_release_needed(component, options))
}

fn has_component_package_contract(component: &Component) -> bool {
    component
        .build_artifact
        .as_deref()
        .is_some_and(|path| !path.trim().is_empty())
        && component.has_script(ExtensionCapability::Build)
}

fn add_disabled_publish_steps(steps: &mut Vec<PlanStep>, publish_targets: &[String]) {
    for target in publish_targets {
        let step_id = format!("publish.{}", target);
        steps.push(disabled_step(
            &step_id,
            &step_id,
            format!("Publish to {} (disabled)", target),
            string_config("reason", "component release.publish=false"),
        ));
    }
}

fn add_subtree_publication_step(
    steps: &mut Vec<PlanStep>,
    component: &Component,
    needs: &str,
    options: &ReleaseOptions,
) -> Option<String> {
    if component.release.subtree.is_empty() || options.pipeline.skip_publish {
        return None;
    }
    let id = "git.subtree.publish";
    steps.push(homeboy_core::plan::PlanStep::ready_labeled(
        id,
        id,
        "Publish configured Git subtrees",
        vec![needs.to_string()],
        StepConfig::new()
            .json("publications", &component.release.subtree)
            .bool("preview", options.dry_run),
    ));
    Some(id.to_string())
}

fn add_release_extension_diagnostics(
    component: &Component,
    extensions: &[ReleaseExtension],
    publish_targets: &[String],
    options: &ReleaseOptions,
    warnings: &mut Vec<String>,
) {
    if options.pipeline.skip_publish || !publish_targets.is_empty() {
        return;
    }

    let Some(configured) = component.extensions.as_ref() else {
        return;
    };
    if configured.is_empty() {
        return;
    }

    let mut configured_ids: Vec<String> = configured.keys().cloned().collect();
    configured_ids.sort();
    if !configured_extension_has_release_actions(&configured_ids, extensions)
        && !has_package_capability(extensions)
    {
        return;
    }

    let loaded = extensions
        .iter()
        .map(|extension| {
            let mut action_ids = ["release.prepare", "release.package", "release.publish"]
                .into_iter()
                .filter(|action| extension.provides_action(action))
                .collect::<Vec<_>>();
            action_ids.sort_unstable();
            format!("{} [{}]", extension.id, action_ids.join(", "))
        })
        .collect::<Vec<_>>();

    warnings.push(format!(
        "Release publish planning found configured extensions ({}) but no extension provides \
         'release.publish'. Loaded extension actions: {}.",
        configured_ids.join(", "),
        if loaded.is_empty() {
            "none".to_string()
        } else {
            loaded.join("; ")
        }
    ));
}

fn configured_extension_has_release_actions(
    configured_ids: &[String],
    extensions: &[ReleaseExtension],
) -> bool {
    extensions.iter().any(|extension| {
        configured_ids.iter().any(|id| id == &extension.id)
            && ["release.prepare", "release.package", "release.publish"]
                .into_iter()
                .any(|action| extension.provides_action(action))
    })
}
