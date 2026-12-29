use super::builders::{disabled_step, string_config, StepConfig};
use crate::release::context::ReleaseExtension;
use crate::release::types::{ReleaseOptions, ReleaseSemverRecommendation};
use homeboy_core::plan::PlanStep;
use homeboy_core::quality::{
    build_quality_steps as build_shared_quality_steps, QualityPlanOptions,
};

pub(in crate::release) fn build_preflight_steps(
    options: &ReleaseOptions,
    semver_recommendation: Option<&ReleaseSemverRecommendation>,
    extensions: &[ReleaseExtension],
) -> Vec<PlanStep> {
    let default_branch_step = if options.pipeline.head || options.pipeline.protected_branch_resume {
        disabled_step(
            "preflight.default_branch",
            "preflight.default_branch",
            "Validate default branch",
            string_config(
                "reason",
                if options.pipeline.head {
                    "head-release"
                } else {
                    "prepared-release-pr-resume"
                },
            ),
        )
    } else {
        homeboy_core::plan::PlanStep::ready_labeled(
            "preflight.default_branch",
            "preflight.default_branch",
            "Validate default branch",
            vec![],
            StepConfig::new(),
        )
    };
    let working_tree_step = if options.pipeline.head && options.pipeline.from_artifacts.is_some() {
        disabled_step(
            "preflight.working_tree",
            "preflight.working_tree",
            "Validate working tree",
            string_config("reason", "head-release-artifacts"),
        )
    } else {
        homeboy_core::plan::PlanStep::ready_labeled(
            "preflight.working_tree",
            "preflight.working_tree",
            "Validate working tree",
            vec!["preflight.git_identity".to_string()],
            StepConfig::new(),
        )
    };
    let head_identity_step = if options.pipeline.head {
        homeboy_core::plan::PlanStep::ready_labeled(
            "preflight.head_identity",
            "preflight.head_identity",
            "Validate release identity at HEAD",
            vec!["preflight.working_tree".to_string()],
            StepConfig::new(),
        )
    } else {
        disabled_step(
            "preflight.head_identity",
            "preflight.head_identity",
            "Validate release identity at HEAD",
            string_config("reason", "not-head-release"),
        )
    };
    let recovery_artifacts_step =
        if options.pipeline.head && options.pipeline.from_artifacts.is_some() {
            homeboy_core::plan::PlanStep::ready_labeled(
                "preflight.recovery_artifacts",
                "preflight.recovery_artifacts",
                "Validate recovery artifact manifest",
                vec!["preflight.head_identity".to_string()],
                StepConfig::new(),
            )
        } else {
            disabled_step(
                "preflight.recovery_artifacts",
                "preflight.recovery_artifacts",
                "Validate recovery artifact manifest",
                string_config("reason", "not-head-release-artifacts"),
            )
        };
    let remote_sync_needs = if options.pipeline.head && options.pipeline.from_artifacts.is_some() {
        vec!["preflight.recovery_artifacts".to_string()]
    } else if options.pipeline.head {
        vec!["preflight.head_identity".to_string()]
    } else {
        vec!["preflight.working_tree".to_string()]
    };

    // Earlier components' unpushed release commits are ahead of the remote, so
    // syncing here would fail as soon as the remote moves.
    let remote_sync_step = if options.pipeline.prepare_only && !options.pipeline.exact {
        disabled_step(
            "preflight.remote_sync",
            "preflight.remote_sync",
            "Validate remote sync",
            string_config("reason", "single-push-synced"),
        )
    } else {
        homeboy_core::plan::PlanStep::ready_labeled(
            "preflight.remote_sync",
            "preflight.remote_sync",
            "Validate remote sync",
            remote_sync_needs,
            StepConfig::new(),
        )
    };

    let mut steps = vec![
        default_branch_step,
        working_tree_step,
        head_identity_step,
        recovery_artifacts_step,
        remote_sync_step,
        build_bump_policy_step(options, semver_recommendation),
    ];

    steps.extend(build_extension_release_preflight_steps(extensions));

    // The test gate resolves its declared secret identities immediately before
    // spawning the extension child. Resolving them here instead means a missing
    // runner/service credential is diagnosed as the configuration failure it is,
    // before dependency hydration spends time on a release that cannot pass its
    // test gate. (#10402)
    steps.push(build_test_secret_env_step(options));

    let dependencies_step = if options.pipeline.head {
        disabled_step(
            "preflight.dependencies",
            "preflight.dependencies",
            "Hydrate release dependencies",
            string_config("reason", "tagged-head-recovery"),
        )
    } else if options.skip_deps_hydration {
        disabled_step(
            "preflight.dependencies",
            "preflight.dependencies",
            "Hydrate release dependencies",
            string_config("reason", "--skip-deps-hydration"),
        )
    } else {
        homeboy_core::plan::PlanStep::ready_labeled(
            "preflight.dependencies",
            "preflight.dependencies",
            "Hydrate release dependencies",
            vec!["preflight.test_secret_env".to_string()],
            StepConfig::new(),
        )
    };
    steps.push(dependencies_step);

    if let Some(identity) = options.git_identity.as_ref() {
        steps.insert(
            1,
            homeboy_core::plan::PlanStep::ready_labeled(
                "preflight.git_identity",
                "preflight.git_identity",
                "Configure git identity",
                vec!["preflight.default_branch".to_string()],
                string_config("identity", identity.as_str()),
            ),
        );
    } else {
        steps.insert(
            1,
            disabled_step(
                "preflight.git_identity",
                "preflight.git_identity",
                "Configure git identity",
                string_config("reason", "not-requested"),
            ),
        );
    }

    steps.extend(build_quality_steps(options));

    if !options.pipeline.head {
        steps.push(homeboy_core::plan::PlanStep::ready_labeled(
            "preflight.changelog_bootstrap",
            "preflight.changelog_bootstrap",
            "Ensure changelog exists",
            vec!["preflight.test".to_string()],
            StepConfig::new().bool("dry_run", options.dry_run),
        ));
    }

    steps
}

/// Build the declared-test-secret gate.
///
/// Disabled whenever the test gate itself is skipped: a release that never runs
/// tests never resolves their secret declarations, so requiring them would block
/// releases that are explicitly opting out of the gate. The skip decision is
/// read back out of the shared quality planner rather than re-derived here, so
/// this gate can never disagree with whether `preflight.test` actually runs.
fn build_test_secret_env_step(options: &ReleaseOptions) -> PlanStep {
    let quality = quality_plan_options(options);
    let skip_reason = if quality.skip_checks {
        Some(quality.skip_reason)
    } else if quality.skip_test {
        Some(quality.granular_skip_reason)
    } else {
        None
    };

    match skip_reason {
        Some(reason) => disabled_step(
            "preflight.test_secret_env",
            "preflight.test_secret_env",
            "Validate declared test secret environment",
            string_config("reason", reason),
        ),
        None => homeboy_core::plan::PlanStep::ready_labeled(
            "preflight.test_secret_env",
            "preflight.test_secret_env",
            "Validate declared test secret environment",
            vec!["preflight.bump_policy".to_string()],
            StepConfig::new(),
        ),
    }
}

fn quality_plan_options(options: &ReleaseOptions) -> QualityPlanOptions {
    let mut quality = QualityPlanOptions::release_preflight(
        "release",
        options.skip_checks || options.pipeline.head,
    );
    if options.pipeline.head && !options.skip_checks {
        quality.skip_reason = "tagged-head-recovery".to_string();
    }
    quality.with_granular_skips(&options.skip_checks_granular)
}

fn build_extension_release_preflight_steps(extensions: &[ReleaseExtension]) -> Vec<PlanStep> {
    extensions
        .iter()
        .flat_map(|extension| {
            extension.release_preflights.iter().map(|preflight| {
                let step_id = format!("preflight.extension.{}.{}", extension.id, preflight.id);
                homeboy_core::plan::PlanStep::ready_labeled(
                    &step_id,
                    &step_id,
                    preflight.label.clone(),
                    preflight.needs.clone(),
                    StepConfig::new()
                        .string("extension", extension.id.clone())
                        .string("action", preflight.action.clone())
                        .string("preflight", preflight.id.clone()),
                )
            })
        })
        .collect()
}

fn build_quality_steps(options: &ReleaseOptions) -> Vec<PlanStep> {
    let mut quality_options = quality_plan_options(options);
    quality_options.lint_needs = vec![if options.skip_deps_hydration || options.pipeline.head {
        "preflight.bump_policy".to_string()
    } else {
        "preflight.dependencies".to_string()
    }];
    build_shared_quality_steps(&quality_options)
}

fn build_bump_policy_step(
    options: &ReleaseOptions,
    semver_recommendation: Option<&ReleaseSemverRecommendation>,
) -> PlanStep {
    let Some(recommendation) = semver_recommendation else {
        return disabled_step(
            "preflight.bump_policy",
            "preflight.bump_policy",
            "Validate bump policy",
            string_config("reason", "no-releasable-commits"),
        );
    };

    let mut config = StepConfig::new()
        .string("requested", recommendation.requested_bump.clone())
        .bool("underbump", recommendation.is_underbump)
        .bool("force_lower_bump", options.bump_policy.force_lower_bump);
    if let Some(recommended) = recommendation.recommended_bump.as_ref() {
        config = config.string("recommended", recommended.clone());
    }

    if recommendation.is_underbump {
        config = config.string(
            "policy",
            if options.dry_run {
                "preview-lower-bump".to_string()
            } else if options.bump_policy.force_lower_bump {
                "forced-lower-bump".to_string()
            } else {
                "requires-force-lower-bump".to_string()
            },
        );
    }

    homeboy_core::plan::PlanStep::ready_labeled(
        "preflight.bump_policy",
        "preflight.bump_policy",
        "Validate bump policy",
        vec!["preflight.remote_sync".to_string()],
        config,
    )
}
